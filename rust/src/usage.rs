use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, DirBuilder},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use chrono::DateTime;
use serde::Serialize;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
    process::Command,
    sync::Mutex,
    time::timeout,
};

use crate::{AppState, answer_planner, clis};

const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;
const CHUNK_BYTES: usize = 1 << 20;
const USAGE_CACHE_TTL: Duration = Duration::from_secs(60);
const PLAN_TTL: Duration = Duration::from_secs(5 * 60);
const PLAN_RETRY_TTL: Duration = Duration::from_secs(30);
const PLAN_GRACE: Duration = Duration::from_millis(1500);
const PLAN_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PLAN_OUTPUT: usize = 1 << 20;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub struct UsageService {
    inner: Arc<UsageInner>,
}

struct UsageInner {
    projects_root: PathBuf,
    home: PathBuf,
    fixed_candidates: Option<Vec<PathBuf>>,
    scan: Mutex<ScanState>,
    plan_cache: Mutex<Option<CachedPlan>>,
    plan_refresh: Arc<Mutex<()>>,
}

#[derive(Default)]
struct ScanState {
    files: HashMap<PathBuf, FileEntry>,
    cached: Option<(Instant, UsageTotals)>,
}

#[derive(Clone, Debug, Default)]
struct FileEntry {
    offset: u64,
    size: u64,
    mtime_ns: Option<i128>,
    identity: Option<u128>,
    events: Vec<UsageEvent>,
}

#[derive(Clone, Debug)]
struct UsageEvent {
    timestamp: i64,
    tokens: u64,
    key: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct UsageWindow {
    tokens: u64,
    messages: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct UsageTotals {
    #[serde(rename = "window5h")]
    window_5h: UsageWindow,
    #[serde(rename = "window7d")]
    window_7d: UsageWindow,
    #[serde(rename = "computedAt")]
    computed_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct PlanUsage {
    rows: Vec<PlanRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct PlanRow {
    label: String,
    percent: f64,
    resets: Option<String>,
}

#[derive(Clone)]
struct CachedPlan {
    at: Instant,
    plan: Option<PlanUsage>,
    ok: bool,
}

#[derive(Serialize)]
struct UsageResponse {
    #[serde(flatten)]
    totals: UsageTotals,
    plan: Option<PlanUsage>,
}

impl UsageService {
    /// Builds the production meter using the selected home directory.
    pub fn from_environment() -> Self {
        let home = home_directory();
        Self::new(home.join(".claude").join("projects"), home)
    }

    /// Builds a meter for an explicit home and transcript directory.
    pub fn new(projects_root: PathBuf, home: PathBuf) -> Self {
        Self::with_candidates(projects_root, home, None)
    }

    /// Builds a meter with fixed CLI candidates, useful for embedders and tests.
    pub fn with_plan_candidates(
        projects_root: PathBuf,
        home: PathBuf,
        candidates: Vec<PathBuf>,
    ) -> Self {
        Self::with_candidates(projects_root, home, Some(candidates))
    }

    fn with_candidates(
        projects_root: PathBuf,
        home: PathBuf,
        fixed_candidates: Option<Vec<PathBuf>>,
    ) -> Self {
        Self {
            inner: Arc::new(UsageInner {
                projects_root,
                home,
                fixed_candidates,
                scan: Mutex::new(ScanState::default()),
                plan_cache: Mutex::new(None),
                plan_refresh: Arc::new(Mutex::new(())),
            }),
        }
    }

    async fn totals(&self) -> UsageTotals {
        let mut scan = self.inner.scan.lock().await;
        if let Some((at, totals)) = &scan.cached
            && at.elapsed() < USAGE_CACHE_TTL
        {
            return totals.clone();
        }

        let now = now_ms();
        let totals = scan_transcripts(&self.inner.projects_root, &mut scan.files, now).await;
        scan.cached = Some((Instant::now(), totals.clone()));
        totals
    }

    async fn plan(&self) -> Option<PlanUsage> {
        {
            let cache = self.inner.plan_cache.lock().await;
            if let Some(cache) = cache.as_ref() {
                let ttl = if cache.ok { PLAN_TTL } else { PLAN_RETRY_TTL };
                if cache.at.elapsed() < ttl {
                    return cache.plan.clone();
                }
            }
        }

        if let Ok(guard) = Arc::clone(&self.inner.plan_refresh).try_lock_owned() {
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                let _guard = guard;
                let fresh = refresh_plan(&inner).await;
                let mut cache = inner.plan_cache.lock().await;
                let ok = fresh.is_some();
                let retained =
                    fresh.or_else(|| cache.as_ref().and_then(|previous| previous.plan.clone()));
                *cache = Some(CachedPlan {
                    at: Instant::now(),
                    plan: retained,
                    ok,
                });
            });
        }

        if let Ok(guard) = timeout(
            PLAN_GRACE,
            Arc::clone(&self.inner.plan_refresh).lock_owned(),
        )
        .await
        {
            drop(guard);
        }
        self.inner
            .plan_cache
            .lock()
            .await
            .as_ref()
            .and_then(|cache| cache.plan.clone())
    }

    async fn response(&self) -> UsageResponse {
        let totals = self.totals().await;
        let plan = self.plan().await;
        UsageResponse { totals, plan }
    }
}

impl Default for UsageService {
    fn default() -> Self {
        Self::from_environment()
    }
}

pub async fn get(State(state): State<AppState>) -> Response {
    Json(state.usage.response().await).into_response()
}

async fn refresh_plan(inner: &UsageInner) -> Option<PlanUsage> {
    let candidates = match &inner.fixed_candidates {
        Some(candidates) => candidates.clone(),
        None => discover_candidates(&inner.home).await,
    };
    read_plan_usage(&candidates).await
}

async fn discover_candidates(home: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(cli) = clis::resolve_cli("claude") {
        candidates.push(cli.path);
    }
    candidates.extend(desktop_binaries(home).await);
    candidates
}

async fn desktop_binaries(home: &Path) -> Vec<PathBuf> {
    let base = home.join("Library/Application Support/Claude/claude-code");
    let Ok(mut versions) = tokio::fs::read_dir(base).await else {
        return Vec::new();
    };
    let mut version_names = Vec::new();
    while let Ok(Some(entry)) = versions.next_entry().await {
        version_names.push(entry.file_name());
    }
    version_names
        .sort_by(|left, right| natural_cmp(&right.to_string_lossy(), &left.to_string_lossy()));

    let mut out = Vec::new();
    for version in version_names {
        let version_dir = home
            .join("Library/Application Support/Claude/claude-code")
            .join(version);
        let Ok(mut hashes) = tokio::fs::read_dir(version_dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = hashes.next_entry().await {
            let binary = entry.path().join("claude.app/Contents/MacOS/claude");
            if tokio::fs::metadata(&binary).await.is_ok() {
                out.push(binary);
            }
        }
    }
    out
}

fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let mut a = left.chars().peekable();
    let mut b = right.chars().peekable();
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, _) => return std::cmp::Ordering::Less,
            (_, None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut an = String::new();
                let mut bn = String::new();
                while a.peek().is_some_and(char::is_ascii_digit) {
                    an.push(a.next().unwrap());
                }
                while b.peek().is_some_and(char::is_ascii_digit) {
                    bn.push(b.next().unwrap());
                }
                let an_trimmed = an.trim_start_matches('0');
                let bn_trimmed = bn.trim_start_matches('0');
                let order = an_trimmed
                    .len()
                    .cmp(&bn_trimmed.len())
                    .then_with(|| an_trimmed.cmp(bn_trimmed))
                    .then_with(|| an.len().cmp(&bn.len()));
                if order != std::cmp::Ordering::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                let order = x.to_lowercase().cmp(y.to_lowercase());
                a.next();
                b.next();
                if order != std::cmp::Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

async fn read_plan_usage(candidates: &[PathBuf]) -> Option<PlanUsage> {
    for binary in candidates {
        let arguments = vec![
            "-p".to_owned(),
            "/usage".to_owned(),
            "--output-format".to_owned(),
            "json".to_owned(),
            "--setting-sources".to_owned(),
            "user".to_owned(),
            "--settings".to_owned(),
            r#"{"disableAllHooks":true}"#.to_owned(),
        ];
        let Ok(launch) = answer_planner::prepare_cli_launch(binary, arguments) else {
            continue;
        };
        let Ok(cwd) = PrivateUsageDirectory::create() else {
            continue;
        };
        let Some(stdout) = run_plan_cli(&launch.command, &launch.args, &cwd.0).await else {
            continue;
        };
        let text = String::from_utf8_lossy(&stdout);
        let Ok(output) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(result) = output.get("result").and_then(Value::as_str) else {
            continue;
        };
        if let Some(plan) = parse_plan_usage(result) {
            return Some(plan);
        }
    }
    None
}

async fn run_plan_cli(binary: &Path, args: &[String], cwd: &Path) -> Option<Vec<u8>> {
    let mut command = Command::new(binary);
    command
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }

    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let read_task = tokio::spawn(async move {
        let mut captured = Vec::new();
        let mut buffer = [0; 8192];
        let mut too_large = false;
        loop {
            let read = stdout.read(&mut buffer).await.ok()?;
            if read == 0 {
                break;
            }
            let remaining = MAX_PLAN_OUTPUT.saturating_sub(captured.len());
            let kept = read.min(remaining);
            captured.extend_from_slice(&buffer[..kept]);
            too_large |= kept < read;
        }
        Some((captured, too_large))
    });
    let status = match timeout(PLAN_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => status,
        _ => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = read_task.await;
            return None;
        }
    };
    let (captured, too_large) = read_task.await.ok()??;
    if status.success() && !too_large {
        Some(captured)
    } else {
        None
    }
}

struct PrivateUsageDirectory(PathBuf);

impl PrivateUsageDirectory {
    fn create() -> io::Result<Self> {
        let base = env::temp_dir();
        for _ in 0..100 {
            let id = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("career-ops-usage-{}-{id}", std::process::id()));
            #[allow(unused_mut)]
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a private usage working directory",
        ))
    }
}

impl Drop for PrivateUsageDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn parse_plan_usage(text: &str) -> Option<PlanUsage> {
    let pattern = regex::Regex::new(
        r"(?i)^\s*(Current (?:session|week)[^:]*):\s*(\d+(?:\.\d+)?)%\s*used(?:\s*·\s*resets\s+(.+?))?\s*$",
    )
    .expect("the plan-usage pattern is valid");
    let rows = text
        .lines()
        .filter_map(|line| {
            let captures = pattern.captures(line)?;
            Some(PlanRow {
                label: captures.get(1)?.as_str().trim().to_owned(),
                percent: captures.get(2)?.as_str().parse().ok()?,
                resets: captures.get(3).map(|value| value.as_str().to_owned()),
            })
        })
        .collect::<Vec<_>>();
    (!rows.is_empty()).then_some(PlanUsage { rows })
}

fn home_directory() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

async fn scan_transcripts(
    root: &Path,
    files: &mut HashMap<PathBuf, FileEntry>,
    now: i64,
) -> UsageTotals {
    let window_5h_start = now.saturating_sub(5 * HOUR_MS);
    let window_7d_start = now.saturating_sub(7 * DAY_MS);
    let cutoff_mtime = window_7d_start.saturating_sub(HOUR_MS);
    let mut present = HashSet::new();

    for path in walk_jsonl(root).await {
        let Ok(path_metadata) = tokio::fs::metadata(&path).await else {
            continue;
        };
        let path_mtime = modified_ns(&path_metadata);
        if path_mtime.is_some_and(|mtime| mtime / 1_000_000 < i128::from(cutoff_mtime)) {
            continue;
        }
        present.insert(path.clone());

        let size = path_metadata.len();
        let identity = file_identity(&path_metadata);
        let cached = files.get(&path);
        if cached.is_some_and(|entry| {
            entry.identity == identity && entry.size == size && entry.mtime_ns == path_mtime
        }) {
            continue;
        }

        let Ok(mut file) = tokio::fs::File::open(&path).await else {
            continue;
        };
        let Ok(opened_metadata) = file.metadata().await else {
            continue;
        };
        let opened_size = opened_metadata.len();
        let opened_identity = file_identity(&opened_metadata);
        let opened_mtime = modified_ns(&opened_metadata);
        let entry = files.entry(path).or_default();
        let rewritten = entry.offset == 0 && entry.size == 0 && entry.events.is_empty()
            || entry.identity != opened_identity
            || opened_size < entry.offset
            || (opened_size == entry.size && opened_mtime != entry.mtime_ns);
        if rewritten {
            *entry = FileEntry {
                identity: opened_identity,
                ..FileEntry::default()
            };
        }
        if file.seek(SeekFrom::Start(entry.offset)).await.is_err() {
            continue;
        }
        entry.size = read_appended(&mut file, entry, opened_size).await;
        entry.identity = opened_identity;
        entry.mtime_ns = opened_mtime;
    }

    files.retain(|path, _| present.contains(path));
    let mut by_7d: HashMap<String, UsageEvent> = HashMap::new();
    let mut by_5h: HashMap<String, UsageEvent> = HashMap::new();
    let mut totals = UsageTotals {
        computed_at: now,
        ..UsageTotals::default()
    };
    for entry in files.values_mut() {
        entry
            .events
            .retain(|event| event.timestamp >= window_7d_start);
        for event in &entry.events {
            if let Some(key) = &event.key {
                keep_largest(&mut by_7d, key, event);
                if event.timestamp >= window_5h_start {
                    keep_largest(&mut by_5h, key, event);
                }
            } else {
                add_event(&mut totals.window_7d, event);
                if event.timestamp >= window_5h_start {
                    add_event(&mut totals.window_5h, event);
                }
            }
        }
    }
    for event in by_7d.values() {
        add_event(&mut totals.window_7d, event);
    }
    for event in by_5h.values() {
        add_event(&mut totals.window_5h, event);
    }
    totals
}

async fn walk_jsonl(root: &Path) -> Vec<PathBuf> {
    let mut stack = vec![root.to_owned()];
    let mut files = Vec::new();
    while let Some(directory) = stack.pop() {
        let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
            {
                files.push(entry.path());
            }
        }
    }
    files
}

async fn read_appended(file: &mut tokio::fs::File, entry: &mut FileEntry, size: u64) -> u64 {
    let mut pos = entry.offset;
    let mut carry = Vec::new();
    let mut buffer = vec![0; CHUNK_BYTES];
    while pos < size {
        let want = (size - pos).min(CHUNK_BYTES as u64) as usize;
        let mut got = 0;
        while got < want {
            match file.read(&mut buffer[got..want]).await {
                Ok(0) | Err(_) => break,
                Ok(read) => got += read,
            }
        }
        if got == 0 {
            break;
        }
        pos += got as u64;
        carry.extend_from_slice(&buffer[..got]);
        if let Some(end) = carry.iter().rposition(|byte| *byte == b'\n') {
            parse_lines(entry, &carry[..end]);
            entry.offset = entry.offset.saturating_add(end as u64 + 1);
            carry.drain(..=end);
        }
        if got < want {
            break;
        }
    }
    pos
}

fn parse_lines(entry: &mut FileEntry, bytes: &[u8]) {
    for line in bytes.split(|byte| *byte == b'\n') {
        if !line
            .windows(b"\"usage\"".len())
            .any(|part| part == b"\"usage\"")
        {
            continue;
        }
        let line = String::from_utf8_lossy(line);
        let Ok(document) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(usage) = document
            .get("message")
            .and_then(|message| message.get("usage"))
        else {
            continue;
        };
        let Some(timestamp) = document.get("timestamp").and_then(Value::as_str) else {
            continue;
        };
        let Ok(timestamp) = DateTime::parse_from_rfc3339(timestamp) else {
            continue;
        };
        let tokens = [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .into_iter()
        .fold(0_u64, |total, key| {
            total.saturating_add(safe_positive_integer(usage.get(key)))
        });
        let message = document.get("message");
        let id = message.and_then(|message| message.get("id"));
        let key = id.filter(|value| js_truthy(value)).map(|id| {
            let request = document
                .get("requestId")
                .filter(|value| !value.is_null())
                .map(js_string)
                .unwrap_or_default();
            format!("{}:{request}", js_string(id))
        });
        entry.events.push(UsageEvent {
            timestamp: timestamp.timestamp_millis(),
            tokens,
            key,
        });
    }
}

fn safe_positive_integer(value: Option<&Value>) -> u64 {
    let Some(value) = value else { return 0 };
    if let Some(integer) = value.as_u64() {
        return if integer <= MAX_SAFE_INTEGER {
            integer
        } else {
            0
        };
    }
    let Some(number) = value.as_f64() else {
        return 0;
    };
    if number.is_finite()
        && number > 0.0
        && number.fract() == 0.0
        && number <= MAX_SAFE_INTEGER as f64
    {
        number as u64
    } else {
        0
    }
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    js_string(value)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn keep_largest(events: &mut HashMap<String, UsageEvent>, key: &str, event: &UsageEvent) {
    let replace = events
        .get(key)
        .is_none_or(|previous| event.tokens > previous.tokens);
    if replace {
        events.insert(key.to_owned(), event.clone());
    }
}

fn add_event(window: &mut UsageWindow, event: &UsageEvent) {
    window.tokens = window.tokens.saturating_add(event.tokens);
    window.messages = window.messages.saturating_add(1);
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

fn modified_ns(metadata: &fs::Metadata) -> Option<i128> {
    metadata
        .modified()
        .ok()
        .map(|modified| match modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos().min(i128::MAX as u128) as i128,
            Err(error) => -(error.duration().as_nanos().min(i128::MAX as u128) as i128),
        })
}

#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata) -> Option<u128> {
    use std::os::unix::fs::MetadataExt;
    Some(u128::from(metadata.ino()))
}

#[cfg(windows)]
fn file_identity(metadata: &fs::Metadata) -> Option<u128> {
    use std::os::windows::fs::MetadataExt;
    Some(u128::from(metadata.creation_time()))
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_metadata: &fs::Metadata) -> Option<u128> {
    None
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File, FileTimes, OpenOptions},
        io::Write,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant, SystemTime},
    };

    use super::{
        FileEntry, USAGE_CACHE_TTL, UsageService, desktop_binaries, parse_plan_usage,
        scan_transcripts,
    };
    #[cfg(unix)]
    use super::{PLAN_TTL, PrivateUsageDirectory};

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "career-ops-rust-usage-{}-{}",
                std::process::id(),
                NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn line(hours_ago: f64, id: Option<&str>, request: &str, usage: &str) -> String {
        let timestamp = 1_797_336_000_000_i64 - (hours_ago * 3_600_000.0) as i64;
        let timestamp = chrono::DateTime::from_timestamp_millis(timestamp)
            .unwrap()
            .to_rfc3339();
        let id = id.map(|id| format!(r#","id":"{id}""#)).unwrap_or_default();
        format!(
            r#"{{"timestamp":"{timestamp}","requestId":"{request}","message":{{"usage":{usage}{id}}}}}"#
        )
    }

    #[cfg(unix)]
    fn write_executable(path: &std::path::Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, contents).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn ac_169_plan_parser_matches_legacy_rows() {
        let text = "Current session: 33% used · resets Nov 5 at 8:30pm (America/New_York)\nCurrent week (all models): 15.5% used\nAPI key user";
        let plan = parse_plan_usage(text).unwrap();
        assert_eq!(plan.rows.len(), 2);
        assert_eq!(plan.rows[0].label, "Current session");
        assert_eq!(plan.rows[0].percent, 33.0);
        assert_eq!(
            plan.rows[0].resets.as_deref(),
            Some("Nov 5 at 8:30pm (America/New_York)")
        );
        assert_eq!(plan.rows[1].percent, 15.5);
        assert_eq!(plan.rows[1].resets, None);
        assert!(parse_plan_usage("You are using an API key").is_none());
    }

    #[tokio::test]
    async fn ac_167_counts_windows_and_deduplicates_streamed_message_copies() {
        let root = TempRoot::new();
        let project = root.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let now = 1_797_336_000_000_i64;
        let records = [
            line(
                1.0,
                Some("m1"),
                "r1",
                r#"{"input_tokens":10,"output_tokens":5}"#,
            ),
            line(
                1.0,
                Some("m1"),
                "r1",
                r#"{"input_tokens":10,"output_tokens":50}"#,
            ),
            line(
                6.0,
                None,
                "r2",
                r#"{"input_tokens":20,"cache_read_input_tokens":4}"#,
            ),
            line(6.0, Some("m2"), "r2", r#"{"input_tokens":100}"#),
            line(1.0, Some("m2"), "r2", r#"{"input_tokens":40}"#),
            line(24.0 * 8.0, None, "r3", r#"{"input_tokens":999}"#),
            r#"{"timestamp":"bad","message":{"usage":{"input_tokens":90}}}"#.to_owned(),
        ];
        fs::write(project.join("session.jsonl"), records.join("\n") + "\n").unwrap();
        fs::write(
            project.join("resumed-session.jsonl"),
            format!(
                "{}\n",
                line(
                    1.0,
                    Some("m1"),
                    "r1",
                    r#"{"input_tokens":10,"output_tokens":5}"#
                )
            ),
        )
        .unwrap();

        let mut files = std::collections::HashMap::<PathBuf, FileEntry>::new();
        let totals = scan_transcripts(&root.0, &mut files, now).await;
        assert_eq!(totals.window_5h.tokens, 100);
        assert_eq!(totals.window_5h.messages, 2);
        assert_eq!(totals.window_7d.tokens, 184);
        assert_eq!(totals.window_7d.messages, 3);
    }

    #[tokio::test]
    async fn ac_168_incremental_reads_rewrites_and_drops_deleted_files() {
        let root = TempRoot::new();
        let project = root.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let now = 1_797_336_000_000_i64;
        let file = project.join("session.jsonl");
        let first = line(1.0, None, "", r#"{"input_tokens":4}"#);
        let second = line(1.0, None, "", r#"{"input_tokens":7}"#);
        let partial_length = 20;
        fs::write(&file, format!("{}\n{}", first, &second[..partial_length])).unwrap();
        let mut files = std::collections::HashMap::<PathBuf, FileEntry>::new();
        assert_eq!(
            scan_transcripts(&root.0, &mut files, now)
                .await
                .window_5h
                .tokens,
            4
        );
        let mut output = OpenOptions::new().append(true).open(&file).unwrap();
        output
            .write_all(&second.as_bytes()[partial_length..])
            .unwrap();
        output.write_all(b"\n").unwrap();
        let total = scan_transcripts(&root.0, &mut files, now).await;
        assert_eq!(total.window_5h.tokens, 11);

        fs::write(
            &file,
            format!("{}\n", line(1.0, None, "", r#"{"input_tokens":3}"#)),
        )
        .unwrap();
        assert_eq!(
            scan_transcripts(&root.0, &mut files, now)
                .await
                .window_5h
                .tokens,
            3
        );
        fs::remove_file(file).unwrap();
        assert_eq!(
            scan_transcripts(&root.0, &mut files, now)
                .await
                .window_5h
                .tokens,
            0
        );
    }

    #[tokio::test]
    async fn ac_168_drops_transcripts_whose_mtime_is_outside_the_scan_window() {
        let root = TempRoot::new();
        let project = root.0.join("project");
        fs::create_dir_all(&project).unwrap();
        let now = 1_797_336_000_000_i64;
        let file = project.join("session.jsonl");
        fs::write(
            &file,
            format!("{}\n", line(1.0, None, "", r#"{"input_tokens":8}"#)),
        )
        .unwrap();
        let mut files = std::collections::HashMap::<PathBuf, FileEntry>::new();
        assert_eq!(
            scan_transcripts(&root.0, &mut files, now)
                .await
                .window_5h
                .tokens,
            8
        );

        File::open(&file)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        assert_eq!(
            scan_transcripts(&root.0, &mut files, now)
                .await
                .window_7d
                .tokens,
            0
        );
        assert!(files.is_empty());
    }

    #[tokio::test]
    async fn ac_168_cache_ttl_and_concurrent_callers_share_the_scan() {
        let root = TempRoot::new();
        let projects = root.0.join("projects");
        let project = projects.join("project");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("session.jsonl");
        fs::write(
            &file,
            format!("{}\n", line(1.0, None, "", r#"{"input_tokens":4}"#)),
        )
        .unwrap();
        let service = UsageService::with_plan_candidates(projects, root.0.clone(), Vec::new());

        let (first, shared) = tokio::join!(service.totals(), service.totals());
        assert_eq!(first, shared);
        assert_eq!(first.window_5h.tokens, 4);

        fs::write(
            &file,
            format!(
                "{}\n{}\n",
                line(1.0, None, "", r#"{"input_tokens":4}"#),
                line(1.0, None, "", r#"{"input_tokens":6}"#)
            ),
        )
        .unwrap();
        let cached = service.totals().await;
        assert_eq!(
            cached, first,
            "the route response remains cached for 60 seconds"
        );

        {
            let mut scan = service.inner.scan.lock().await;
            scan.cached.as_mut().unwrap().0 =
                Instant::now() - USAGE_CACHE_TTL - Duration::from_secs(1);
        }
        let refreshed = service.totals().await;
        assert_eq!(refreshed.window_5h.tokens, 10);
        assert!(refreshed.computed_at >= first.computed_at);
    }

    #[tokio::test]
    async fn ac_169_desktop_binaries_are_sorted_newest_first() {
        let root = TempRoot::new();
        for version in ["2.1.9", "2.1.317"] {
            let directory = root
                .0
                .join("Library/Application Support/Claude/claude-code")
                .join(version)
                .join("abc/claude.app/Contents/MacOS");
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("claude"), "").unwrap();
        }

        let candidates = desktop_binaries(&root.0).await;
        assert_eq!(candidates.len(), 2);
        assert!(candidates[0].to_string_lossy().contains("2.1.317"));
        assert!(candidates[1].to_string_lossy().contains("2.1.9"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ac_169_failed_plan_refresh_retains_last_good_and_retries_after_thirty_seconds() {
        let root = TempRoot::new();
        let binary = root.0.join("claude");
        let calls = root.0.join("calls");
        let fail = root.0.join("fail");
        write_executable(
            &binary,
            &format!(
                "#!/bin/sh\necho called >> '{}'\nif test -f '{}'; then exit 1; fi\nprintf '%s' '{{\"result\":\"Current session: 33% used\"}}'\n",
                calls.display(),
                fail.display()
            ),
        );
        let service = UsageService::with_plan_candidates(
            root.0.join("projects"),
            root.0.clone(),
            vec![binary],
        );

        let original = service.plan().await.unwrap();
        assert_eq!(original.rows[0].percent, 33.0);
        fs::write(&fail, "fail").unwrap();
        {
            let mut cache = service.inner.plan_cache.lock().await;
            cache.as_mut().unwrap().at =
                std::time::Instant::now() - PLAN_TTL - Duration::from_secs(1);
        }

        assert_eq!(service.plan().await, Some(original));
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 2);
        assert!(
            !service.inner.plan_cache.lock().await.as_ref().unwrap().ok,
            "a failed refresh sets the shorter retry interval"
        );
        assert!(service.plan().await.is_some());
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn ac_170_private_working_directory_uses_owner_only_permissions_and_is_removed() {
        use std::os::unix::fs::PermissionsExt;

        let directory = PrivateUsageDirectory::create().unwrap();
        let permissions = fs::metadata(&directory.0).unwrap().permissions();
        assert_eq!(permissions.mode() & 0o777, 0o700);
        let path = directory.0.clone();
        drop(directory);
        assert!(!path.exists());
    }
}
