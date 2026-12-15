use std::{
    collections::HashSet,
    env, fs,
    fs::OpenOptions,
    future::Future,
    io::{self, ErrorKind, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{Local, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::{
    AppState,
    storage::{atomic_write, decode_utf8_lossy, resolve_user_file_write_target},
};

const TABLE_HEADER: &str = "| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n";
const LOCK_PREFIX: &str = "career-ops-followups-";
const LOCK_TIMEOUT_MS: f64 = 5_000.0;
const LOCK_RETRY_MS: f64 = 75.0;
const LOCK_STALE_MS: f64 = 600_000.0;
const OWNERLESS_GRACE_MS: f64 = 1_000.0;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

static MUTATION_QUEUE: OnceLock<AsyncMutex<()>> = OnceLock::new();
static PIPELINE_MUTATION_QUEUE: OnceLock<AsyncMutex<()>> = OnceLock::new();
static ACTIVE_TOKENS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };

    let raw_id = body
        .get("appNum")
        .filter(|value| !value.is_null())
        .or_else(|| body.get("num"));
    let Some(app_num) = raw_id.and_then(parse_followup_id) else {
        return error(StatusCode::BAD_REQUEST, "appNum (application #) required");
    };

    let company = cell(body.get("company"), Some(80));
    if company.is_empty() {
        return error(StatusCode::BAD_REQUEST, "company required");
    }

    if body
        .get("date")
        .is_some_and(|value| !value.is_null() && !value.is_string())
    {
        return error(StatusCode::BAD_REQUEST, "date must be a string");
    }
    let date = body
        .get("date")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(local_date);
    let date = js_trim(&date).to_owned();
    if !is_real_iso_date(&date) {
        return error(
            StatusCode::BAD_REQUEST,
            "date must be a real calendar date (YYYY-MM-DD)",
        );
    }

    if body
        .get("channel")
        .is_some_and(|value| !value.is_null() && !value.is_string())
    {
        return error(StatusCode::BAD_REQUEST, "channel must be a string");
    }
    let raw_channel = body
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("Other");
    let Some(channel) = ["Email", "LinkedIn", "Phone", "Other"]
        .into_iter()
        .find(|channel| channel.eq_ignore_ascii_case(js_trim(raw_channel)))
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "channel must be one of: Email, LinkedIn, Phone, Other",
        );
    };

    let role = cell(body.get("role"), Some(80));
    let contact = cell(body.get("contact"), Some(120));
    let notes = cell(
        body.get("notes")
            .filter(|value| !value.is_null())
            .or_else(|| body.get("note")),
        None,
    );
    let file = match followups_file(&state) {
        Ok(file) => file,
        Err(response) => return response,
    };

    let row = NewLog {
        app_num,
        date: &date,
        company: &company,
        role: &role,
        channel,
        contact: &contact,
        notes: &notes,
    };
    match with_followups_write(&file, || append_row(&file, &row).map_err(WriteError::Io)).await {
        Ok(num) => axum::Json(json!({
            "ok": true,
            "num": number_json(num),
            "appNum": app_num,
            "date": date,
            "channel": channel,
        }))
        .into_response(),
        Err(WriteError::Busy) => busy_response(),
        Err(WriteError::Io(io_error)) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &io_error.to_string())
        }
        Err(WriteError::NotFound(message)) => error(StatusCode::NOT_FOUND, &message),
    }
}

pub async fn delete(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(num) = body.get("num").and_then(parse_followup_id) else {
        return error(StatusCode::BAD_REQUEST, "num required");
    };
    let file = match followups_file(&state) {
        Ok(file) => file,
        Err(response) => return response,
    };
    if !file.exists() {
        return error(StatusCode::NOT_FOUND, "no follow-up log");
    }

    match with_followups_write(&file, || delete_row(&file, num)).await {
        Ok(()) => axum::Json(json!({"ok": true, "num": num})).into_response(),
        Err(WriteError::Busy) => busy_response(),
        Err(WriteError::Io(io_error)) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &io_error.to_string())
        }
        Err(WriteError::NotFound(message)) => error(StatusCode::NOT_FOUND, &message),
    }
}

pub(crate) async fn read_object(request: Request<Body>) -> Result<Map<String, Value>, Response> {
    let bytes = to_bytes(request.into_body(), usize::MAX)
        .await
        .map_err(|_| error(StatusCode::BAD_REQUEST, "bad json"))?;
    let decoded = decode_utf8_lossy(&bytes);
    match serde_json::from_str::<Value>(&decoded) {
        Ok(Value::Object(body)) => Ok(body),
        _ => Err(error(StatusCode::BAD_REQUEST, "bad json")),
    }
}

pub(crate) fn followups_file(state: &AppState) -> Result<PathBuf, Response> {
    if let Some(override_path) = state.followups_override.as_deref() {
        let path = if override_path.is_absolute() {
            override_path.to_owned()
        } else {
            state
                .code_root
                .as_deref()
                .or(state.data_root.as_deref())
                .unwrap_or_else(|| Path::new("."))
                .join(override_path)
        };
        return Ok(lexical_absolute(path));
    }
    let Some(data_root) = state.data_root.as_deref() else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        ));
    };
    Ok(data_root.join("data").join("follow-ups.md"))
}

pub(crate) fn parse_followup_id(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => {
            if let Some(value) = number.as_u64() {
                return (value > 0 && value <= MAX_SAFE_INTEGER).then_some(value);
            }
            let value = number.as_f64()?;
            (value.is_finite()
                && value.fract() == 0.0
                && value > 0.0
                && value <= MAX_SAFE_INTEGER as f64)
                .then_some(value as u64)
        }
        Value::String(value) => {
            let trimmed = js_trim(value);
            if trimmed.is_empty()
                || !trimmed.as_bytes().iter().all(u8::is_ascii_digit)
                || trimmed.as_bytes()[0] == b'0'
            {
                return None;
            }
            let parsed = trimmed.parse::<u64>().ok()?;
            (parsed <= MAX_SAFE_INTEGER).then_some(parsed)
        }
        _ => None,
    }
}

fn cell(value: Option<&Value>, max_utf16: Option<usize>) -> String {
    let text = js_string(value).replace('|', "/");
    let mut single_line = String::with_capacity(text.len());
    let mut in_newline = false;
    for character in text.chars() {
        if matches!(character, '\r' | '\n') {
            if !in_newline {
                single_line.push(' ');
                in_newline = true;
            }
        } else {
            single_line.push(character);
            in_newline = false;
        }
    }
    let trimmed = js_trim(&single_line);
    match max_utf16 {
        Some(max) => truncate_utf16(trimmed, max),
        None => trimmed.to_owned(),
    }
}

pub(crate) fn js_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(value)) => {
            if let Some(integer) = value.as_i64() {
                integer.to_string()
            } else if let Some(integer) = value.as_u64() {
                integer.to_string()
            } else {
                let number = value.as_f64().unwrap_or_default();
                if number == 0.0 {
                    "0".to_owned()
                } else if number.fract() == 0.0 && number.abs() < 1e21 {
                    format!("{number:.0}")
                } else {
                    number.to_string()
                }
            }
        }
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| match value {
                Value::Null => String::new(),
                value => js_string(Some(value)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

pub(crate) fn js_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
}

fn truncate_utf16(value: &str, max: usize) -> String {
    let units: Vec<u16> = value.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

pub(crate) fn local_date() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub(crate) fn is_real_iso_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes
            .iter()
            .enumerate()
            .any(|(index, byte)| !matches!(index, 4 | 7) && !byte.is_ascii_digit())
    {
        return false;
    }
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

async fn with_followups_write<T>(
    file: &Path,
    operation: impl FnOnce() -> Result<T, WriteError>,
) -> Result<T, WriteError> {
    with_followups_lock(file, operation)
        .await
        .map_err(WriteError::from)?
}

pub(crate) enum FollowupsLockError {
    Busy,
    Io(io::Error),
}

pub(crate) async fn with_followups_lock<T>(
    file: &Path,
    operation: impl FnOnce() -> T,
) -> Result<T, FollowupsLockError> {
    with_followups_lock_inner(file, None, operation).await
}

pub(crate) async fn with_followups_lock_timeout<T>(
    file: &Path,
    timeout: Duration,
    operation: impl FnOnce() -> T,
) -> Result<T, FollowupsLockError> {
    with_followups_lock_inner(file, Some(timeout), operation).await
}

/// Run a tracker mutation under the lock shared with the legacy tracker
/// writers. The status route supplies the legacy hash-based lock directory;
/// the acquisition and stale-owner protocol are shared with the other Rust
/// file writers here.
pub(crate) async fn with_tracker_lock<T>(
    file: &Path,
    lock_dir: PathBuf,
    operation: impl FnOnce() -> T,
) -> Result<T, FollowupsLockError> {
    let timeout = env_number("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS", 60_000.0);
    let retry = env_number("CAREER_OPS_TRACKER_LOCK_RETRY_MS", 75.0);
    let stale = env_number("CAREER_OPS_TRACKER_LOCK_STALE_MS", 600_000.0);
    let timeout = duration_from_millis(if timeout == 0.0 { 60_000.0 } else { timeout });
    let lock = acquire_directory_lock(lock_dir, file, timeout, retry, stale, "tracker")
        .await
        .map_err(FollowupsLockError::from)?;
    let result = operation();
    drop(lock);
    Ok(result)
}

/// Run a report mutation under the same adjacent `<report>.lock` directory
/// used by `application-answers.mjs`. The legacy writer is intentionally
/// nonblocking: a live owner returns a save error rather than queuing.
pub(crate) async fn with_report_lock<T, E>(
    file: &Path,
    operation: impl FnOnce() -> Result<T, E>,
) -> Result<Result<T, E>, FollowupsLockError> {
    let lock_dir = lock_path_with_suffix(file, ".lock");
    let lock = acquire_directory_lock(
        lock_dir,
        file,
        Duration::ZERO,
        LOCK_RETRY_MS,
        30_000.0,
        "report",
    )
    .await
    .map_err(|error| match error {
        WriteError::Busy => FollowupsLockError::Busy,
        WriteError::Io(error) => FollowupsLockError::Io(error),
        WriteError::NotFound(message) => FollowupsLockError::Io(io::Error::other(message)),
    })?;
    let result = operation();
    drop(lock);
    Ok(result)
}

/// Serialize an application-kit update with the legacy per-kit lock. The route
/// holds this while it updates the saved JSON and synchronizes the tracker.
pub(crate) async fn with_application_kit_lock<T, F, Fut>(
    file: &Path,
    operation: F,
) -> Result<T, FollowupsLockError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    let lock = acquire_directory_lock(
        lock_path_with_suffix(file, ".lock"),
        file,
        Duration::from_secs(30),
        100.0,
        60_000.0,
        "",
    )
    .await
    .map_err(FollowupsLockError::from)?;
    let result = operation().await;
    drop(lock);
    Ok(result)
}

/// Run a pipeline mutation under the canonical adjacent lock used by
/// `pipeline-lock.mjs`. The lock directory and owner stamp are shared with the
/// legacy Node writers, so Rust and JavaScript serialize the same file.
pub(crate) async fn with_pipeline_lock<T>(
    file: &Path,
    timeout: Duration,
    retry: Duration,
    operation: impl FnOnce() -> T,
) -> Result<T, FollowupsLockError> {
    let queue = PIPELINE_MUTATION_QUEUE.get_or_init(|| AsyncMutex::new(()));
    let _queued = queue.lock().await;
    let lock_dir = pipeline_lock_directory(file).map_err(FollowupsLockError::Io)?;
    let stale = env_number("CAREER_OPS_PIPELINE_LOCK_STALE_MS", 30_000.0);
    let _lock = acquire_pipeline_directory_lock(
        lock_dir,
        file,
        timeout,
        retry.as_secs_f64() * 1_000.0,
        stale,
    )
    .await
    .map_err(FollowupsLockError::from)?;
    Ok(operation())
}

pub(crate) fn pipeline_lock_directory(file: &Path) -> io::Result<PathBuf> {
    let canonical = resolve_user_file_write_target(file)?;
    Ok(lock_path_with_suffix(&canonical, ".lock"))
}

async fn with_followups_lock_inner<T>(
    file: &Path,
    timeout: Option<Duration>,
    operation: impl FnOnce() -> T,
) -> Result<T, FollowupsLockError> {
    let queue = MUTATION_QUEUE.get_or_init(|| AsyncMutex::new(()));
    let _queued = queue.lock().await;
    let _lock = acquire_followups_lock(file, timeout)
        .await
        .map_err(FollowupsLockError::from)?;
    Ok(operation())
}

struct NewLog<'a> {
    app_num: u64,
    date: &'a str,
    company: &'a str,
    role: &'a str,
    channel: &'a str,
    contact: &'a str,
    notes: &'a str,
}

fn append_row(file: &Path, row: &NewLog<'_>) -> io::Result<f64> {
    let parent = file.parent().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            "follow-ups path has no parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;

    let (existing, exists) = match fs::read(file) {
        Ok(bytes) => (decode_utf8_lossy(&bytes), true),
        Err(error) if error.kind() == ErrorKind::NotFound => (String::new(), false),
        Err(error) => return Err(error),
    };

    if !exists {
        fs::write(file, "# Follow-ups\n\n")?;
    }

    let mut max_num = 0.0_f64;
    let mut has_header = false;
    for line in existing.split('\n') {
        if !line.starts_with('|') {
            continue;
        }
        let first = line.split('|').nth(1).map(str::trim).unwrap_or_default();
        if first.eq_ignore_ascii_case("num") || first == "#" {
            has_header = true;
        }
        if let Some(number) = parse_int_prefix(first)
            && number.is_finite()
            && number.fract() == 0.0
            && number > max_num
        {
            max_num = number;
        }
    }
    let num = max_num + 1.0;

    let mut output = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        output.push('\n');
    }
    if !has_header {
        output.push_str(TABLE_HEADER);
    }
    output.push_str(&format!(
        "| {} | {} | {} | {} | {} | {} | {} | {} |\n",
        number_string(num),
        row.app_num,
        row.date,
        row.company,
        row.role,
        row.channel,
        row.contact,
        row.notes,
    ));
    let mut handle = OpenOptions::new().append(true).create(true).open(file)?;
    handle.write_all(output.as_bytes())?;
    Ok(num)
}

fn parse_int_prefix(value: &str) -> Option<f64> {
    let bytes = value.as_bytes();
    let mut end = 0;
    if bytes
        .first()
        .is_some_and(|byte| matches!(byte, b'+' | b'-'))
    {
        end = 1;
    }
    let digits_start = end;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if end == digits_start {
        return None;
    }
    value[..end].parse::<f64>().ok()
}

fn number_json(value: f64) -> Value {
    if value >= 0.0 && value.fract() == 0.0 && value <= u64::MAX as f64 {
        let integer = value as u64;
        if integer as f64 == value {
            return Value::from(integer);
        }
    }
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn number_string(value: f64) -> String {
    number_json(value).to_string()
}

fn delete_row(file: &Path, num: u64) -> Result<(), WriteError> {
    let bytes = fs::read(file).map_err(WriteError::Io)?;
    let content = decode_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = content.split('\n').collect();
    let selected = lines.iter().position(|line| {
        if !line.starts_with('|') {
            return false;
        }
        let first = line.split('|').nth(1).map(str::trim).unwrap_or_default();
        !first.is_empty()
            && first.as_bytes().iter().all(u8::is_ascii_digit)
            && first.parse::<f64>().is_ok_and(|value| value == num as f64)
    });
    let Some(selected) = selected else {
        return Err(WriteError::NotFound(format!("follow-up #{num} not found")));
    };
    lines.remove(selected);
    atomic_write(file, lines.join("\n").as_bytes()).map_err(WriteError::Io)
}

enum WriteError {
    Busy,
    Io(io::Error),
    NotFound(String),
}

impl From<FollowupsLockError> for WriteError {
    fn from(error: FollowupsLockError) -> Self {
        match error {
            FollowupsLockError::Busy => Self::Busy,
            FollowupsLockError::Io(error) => Self::Io(error),
        }
    }
}

impl From<WriteError> for FollowupsLockError {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Busy => Self::Busy,
            WriteError::Io(error) => Self::Io(error),
            WriteError::NotFound(_) => Self::Io(io::Error::other(
                "not-found operation error escaped the follow-ups lock",
            )),
        }
    }
}

pub(crate) fn busy_response() -> Response {
    (
        StatusCode::CONFLICT,
        [(axum::http::header::RETRY_AFTER, "1")],
        axum::Json(json!({"error":"follow-ups file is busy — try again in a moment"})),
    )
        .into_response()
}

pub(crate) fn error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({"error":message}))).into_response()
}

/// Run a short filesystem mutation under the shared directory-lock protocol
/// without waiting for another holder. Conversation saves use this same lock
/// shape as the web store, but at the legacy `<file>.lock` path.
pub(crate) async fn with_nonwaiting_directory_lock<T>(
    lock_dir: PathBuf,
    file: &Path,
    stale: Duration,
    operation: impl FnOnce() -> T,
) -> Result<T, NonwaitingLockError> {
    let guard = acquire_directory_lock(
        lock_dir,
        file,
        Duration::ZERO,
        0.0,
        stale.as_secs_f64() * 1000.0,
        "",
    )
    .await
    .map_err(|error| match error {
        WriteError::Busy => NonwaitingLockError::Busy,
        WriteError::Io(error) => NonwaitingLockError::Io(error),
        WriteError::NotFound(message) => {
            NonwaitingLockError::Io(io::Error::new(ErrorKind::NotFound, message))
        }
    })?;
    let result = operation();
    drop(guard);
    Ok(result)
}

/// Run a short filesystem mutation under the shared directory-lock protocol
/// with caller-selected wait and stale-owner limits.
pub(crate) async fn with_directory_lock_timeout<T, F, Fut>(
    lock_dir: PathBuf,
    file: &Path,
    timeout: Duration,
    retry: Duration,
    stale: Duration,
    operation: F,
) -> Result<T, NonwaitingLockError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    let guard = acquire_directory_lock(
        lock_dir,
        file,
        timeout,
        retry.as_secs_f64() * 1000.0,
        stale.as_secs_f64() * 1000.0,
        "",
    )
    .await
    .map_err(|error| match error {
        WriteError::Busy => NonwaitingLockError::Busy,
        WriteError::Io(error) => NonwaitingLockError::Io(error),
        WriteError::NotFound(message) => {
            NonwaitingLockError::Io(io::Error::new(ErrorKind::NotFound, message))
        }
    })?;
    let result = operation().await;
    drop(guard);
    Ok(result)
}

pub(crate) enum NonwaitingLockError {
    Busy,
    Io(io::Error),
}

async fn acquire_followups_lock(
    file: &Path,
    timeout_override: Option<Duration>,
) -> Result<FollowupsLock, WriteError> {
    let lock_dir = lock_directory_for(file).map_err(WriteError::Io)?;
    let timeout = timeout_override.unwrap_or_else(|| {
        let configured_timeout =
            env_number("CAREER_OPS_WEB_FOLLOWUPS_LOCK_TIMEOUT_MS", LOCK_TIMEOUT_MS);
        duration_from_millis(if configured_timeout == 0.0 {
            LOCK_TIMEOUT_MS
        } else {
            configured_timeout
        })
    });
    let retry = env_number("CAREER_OPS_FOLLOWUPS_LOCK_RETRY_MS", LOCK_RETRY_MS);
    let stale = env_number("CAREER_OPS_FOLLOWUPS_LOCK_STALE_MS", LOCK_STALE_MS);
    acquire_directory_lock(lock_dir, file, timeout, retry, stale, "followups").await
}

async fn acquire_directory_lock(
    lock_dir: PathBuf,
    file: &Path,
    timeout: Duration,
    retry_ms: f64,
    stale_ms: f64,
    owner_field: &str,
) -> Result<FollowupsLock, WriteError> {
    if let Some(parent) = lock_dir.parent() {
        fs::create_dir_all(parent).map_err(WriteError::Io)?;
    }
    let started = Instant::now();

    loop {
        match fs::create_dir(&lock_dir) {
            Ok(()) => return stamp_lock(lock_dir, file, owner_field),
            Err(error) if is_lock_contention(&error) => {
                if try_reclaim_stale(&lock_dir, stale_ms).map_err(WriteError::Io)? {
                    continue;
                }
            }
            Err(error) => return Err(WriteError::Io(error)),
        }

        if started.elapsed() >= timeout {
            return Err(WriteError::Busy);
        }
        let jitter = 0.5 + (NEXT_TOKEN.fetch_add(1, Ordering::Relaxed) % 100) as f64 / 100.0;
        let delay = duration_from_millis(retry_ms * jitter);
        tokio::time::sleep(delay.min(timeout.saturating_sub(started.elapsed()))).await;
    }
}

/// Pipeline locks extend the per-holder window when ownership changes, with a
/// bounded ten-window ceiling by default. This mirrors pipeline-lock.mjs so
/// contention between Rust and legacy CLI writers has the same wait policy.
async fn acquire_pipeline_directory_lock(
    lock_dir: PathBuf,
    file: &Path,
    timeout: Duration,
    retry_ms: f64,
    stale_ms: f64,
) -> Result<FollowupsLock, WriteError> {
    if let Some(parent) = lock_dir.parent() {
        fs::create_dir_all(parent).map_err(WriteError::Io)?;
    }
    let started = Instant::now();
    let hard_deadline = pipeline_hard_wait(timeout).and_then(|wait| started.checked_add(wait));
    let mut per_holder_deadline = started.checked_add(timeout).unwrap_or(started);
    let mut sampled_holder = false;
    let mut last_fingerprint = None;

    loop {
        let now = Instant::now();
        if hard_deadline.is_some_and(|deadline| now >= deadline) {
            return Err(WriteError::Busy);
        }

        match fs::create_dir(&lock_dir) {
            Ok(()) => return stamp_lock(lock_dir, file, "pipeline"),
            Err(error) if is_lock_contention(&error) => {
                if try_reclaim_stale(&lock_dir, stale_ms).map_err(WriteError::Io)? {
                    continue;
                }
            }
            Err(error) => return Err(WriteError::Io(error)),
        }

        if !sampled_holder {
            last_fingerprint = lock_fingerprint(&lock_dir);
            sampled_holder = true;
        }

        let now = Instant::now();
        if now >= per_holder_deadline {
            let current = lock_fingerprint(&lock_dir);
            if current.is_some() && current == last_fingerprint {
                return Err(WriteError::Busy);
            }
            last_fingerprint = current;
            per_holder_deadline = now.checked_add(timeout).unwrap_or(now);
        }

        let now = Instant::now();
        let deadline =
            hard_deadline.map_or(per_holder_deadline, |hard| hard.min(per_holder_deadline));
        if now >= deadline {
            continue;
        }
        let jitter = 0.5 + (NEXT_TOKEN.fetch_add(1, Ordering::Relaxed) % 100) as f64 / 100.0;
        let delay = duration_from_millis(retry_ms * jitter).min(deadline.duration_since(now));
        tokio::time::sleep(delay).await;
    }
}

fn pipeline_hard_wait(timeout: Duration) -> Option<Duration> {
    let default = || timeout.checked_mul(10);
    let Ok(configured) = env::var("CAREER_OPS_PIPELINE_LOCK_MAX_WAIT_MS") else {
        return default();
    };
    if configured.trim().is_empty() {
        return default();
    }
    let value = match configured.trim() {
        "Infinity" | "+Infinity" => f64::INFINITY,
        value => value.parse::<f64>().unwrap_or(f64::NAN),
    };
    if value == f64::INFINITY {
        return None;
    }
    if value.is_finite() && value >= 0.0 {
        Some(duration_from_millis(value))
    } else {
        default()
    }
}

fn lock_fingerprint(lock_dir: &Path) -> Option<String> {
    let metadata = fs::metadata(lock_dir).ok()?;
    let token = fs::read(lock_dir.join("owner.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|owner| {
            owner
                .get("token")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    Some(format!("{token}|{:?}", file_identity(&metadata)))
}

pub(crate) fn followups_lock_directory(file: &Path) -> io::Result<PathBuf> {
    lock_directory_for(file)
}

fn stamp_lock(
    lock_dir: PathBuf,
    file: &Path,
    owner_field: &str,
) -> Result<FollowupsLock, WriteError> {
    let identity = fs::metadata(&lock_dir)
        .map(|metadata| file_identity(&metadata))
        .map_err(WriteError::Io)?;
    let token = format!(
        "{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)
    );
    let mut owner = json!({
        "pid": std::process::id(),
        "token": token,
        "started_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    });
    if let Some(fields) = owner.as_object_mut()
        && !owner_field.is_empty()
    {
        fields.insert(
            owner_field.to_owned(),
            Value::String(file.to_string_lossy().into_owned()),
        );
    }
    let owner_file = lock_dir.join("owner.json");
    let write_result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&owner_file)
        .and_then(|mut handle| handle.write_all(owner.to_string().as_bytes()));
    if let Err(error) = write_result {
        let _ = remove_lock_artifact(&lock_dir);
        return Err(WriteError::Io(error));
    }
    let confirmed = fs::read(&owner_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| {
            value
                .get("token")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let current_identity = fs::metadata(&lock_dir)
        .ok()
        .map(|metadata| file_identity(&metadata));
    if confirmed.as_deref() != Some(&token) || current_identity != Some(identity) {
        return Err(WriteError::Busy);
    }
    active_tokens()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(token.clone());
    Ok(FollowupsLock {
        lock_dir,
        identity,
        token,
    })
}

struct FollowupsLock {
    lock_dir: PathBuf,
    identity: FileIdentity,
    token: String,
}

impl Drop for FollowupsLock {
    fn drop(&mut self) {
        let owner = fs::read(self.lock_dir.join("owner.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| {
                value
                    .get("token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let identity = fs::metadata(&self.lock_dir)
            .ok()
            .map(|metadata| file_identity(&metadata));
        if owner.as_deref() == Some(&self.token) && identity == Some(self.identity) {
            let _ = remove_lock_artifact(&self.lock_dir);
        }
        active_tokens()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.token);
    }
}

fn try_reclaim_stale(lock_dir: &Path, stale_ms: f64) -> io::Result<bool> {
    let RecoveryVerdict::Stale(identity) = recovery_verdict(lock_dir, stale_ms) else {
        return Ok(false);
    };
    let guard = lock_path_with_suffix(lock_dir, ".recover");
    match fs::create_dir(&guard) {
        Ok(()) => {}
        Err(error) if is_lock_contention(&error) => {
            if let RecoveryVerdict::Stale(identity) = recovery_verdict(&guard, stale_ms) {
                let _ = remove_if_same(&guard, identity);
            }
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    let guard_identity = match fs::metadata(&guard) {
        Ok(metadata) => file_identity(&metadata),
        Err(error) => {
            let _ = remove_lock_artifact(&guard);
            return Err(error);
        }
    };

    let result = match recovery_verdict(lock_dir, stale_ms) {
        RecoveryVerdict::Stale(current) if current == identity => remove_lock_artifact(lock_dir),
        _ => Ok(()),
    };
    let _ = remove_if_same(&guard, guard_identity);
    result.map(|()| true)
}

fn remove_if_same(path: &Path, identity: FileIdentity) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(metadata) if file_identity(&metadata) == identity => remove_lock_artifact(path),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

enum RecoveryVerdict {
    Stale(FileIdentity),
    Vanished,
    Live,
}

pub(crate) fn directory_lock_is_live(lock_dir: &Path, stale: Duration) -> bool {
    matches!(
        recovery_verdict(lock_dir, stale.as_secs_f64() * 1000.0),
        RecoveryVerdict::Live
    )
}

fn recovery_verdict(lock_dir: &Path, stale_ms: f64) -> RecoveryVerdict {
    let metadata = match fs::metadata(lock_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return RecoveryVerdict::Vanished,
        Err(_) => return RecoveryVerdict::Live,
    };
    let identity = file_identity(&metadata);
    let owner_path = lock_dir.join("owner.json");
    let (inspected, owner) = match fs::read(&owner_path) {
        Ok(bytes) => (true, serde_json::from_slice::<Value>(&bytes).ok()),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            (true, None)
        }
        Err(_) => (false, None),
    };
    if !inspected {
        return RecoveryVerdict::Live;
    }
    if let Some(owner) = owner.as_ref()
        && let Some(pid_value) = owner.get("pid").filter(|value| js_truthy(value))
    {
        let pid = pid_value.as_u64().and_then(|pid| u32::try_from(pid).ok());
        if !pid.is_some_and(process_is_alive) {
            return RecoveryVerdict::Stale(identity);
        }
        let pid = pid.unwrap_or_default();
        let token = owner
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let active = active_tokens()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(token);
        if pid != std::process::id() || active {
            return RecoveryVerdict::Live;
        }
    }
    let configured_grace = env_number("CAREER_OPS_OWNERLESS_GRACE_MS", OWNERLESS_GRACE_MS);
    let grace = if configured_grace > 0.0 {
        configured_grace
    } else {
        OWNERLESS_GRACE_MS
    };
    let age_limit = stale_ms.max(grace);
    let age = metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .unwrap_or_default();
    if age.as_secs_f64() * 1000.0 > age_limit {
        RecoveryVerdict::Stale(identity)
    } else {
        RecoveryVerdict::Live
    }
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: kill(pid, 0) only probes process existence and sends no signal.
        let result = unsafe { libc::kill(pid, 0) };
        result == 0 || io::Error::last_os_error().kind() == ErrorKind::PermissionDenied
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const ERROR_ACCESS_DENIED: u32 = 5;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn CloseHandle(handle: *mut c_void) -> i32;
            fn GetLastError() -> u32;
        }
        // SAFETY: the handle returned by OpenProcess is closed before return.
        unsafe {
            let handle = OpenProcess(SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            CloseHandle(handle);
            return true;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        pid == std::process::id()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity(u64, u64);

#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    FileIdentity(metadata.dev(), metadata.ino())
}

#[cfg(windows)]
fn file_identity(metadata: &fs::Metadata) -> FileIdentity {
    use std::os::windows::fs::MetadataExt;
    FileIdentity(metadata.creation_time(), metadata.file_attributes() as u64)
}

#[cfg(not(any(unix, windows)))]
fn file_identity(metadata: &fs::Metadata) -> FileIdentity {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|time| time.as_nanos() as u64)
        .unwrap_or_default();
    FileIdentity(modified, metadata.len())
}

fn remove_lock_artifact(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn is_lock_contention(error: &io::Error) -> bool {
    error.kind() == ErrorKind::AlreadyExists || error.kind() == ErrorKind::PermissionDenied
}

fn lock_path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}

fn lock_directory_for(file: &Path) -> io::Result<PathBuf> {
    let canonical_parent = canonicalize_missing(file.parent().unwrap_or_else(|| Path::new(".")))?;
    let canonical_file = canonical_parent.join(file.file_name().unwrap_or_default());
    let digest = Sha256::digest(canonical_file.to_string_lossy().as_bytes());
    let key = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let temp_root = fs::canonicalize(env::temp_dir()).unwrap_or_else(|_| env::temp_dir());
    let fallback = temp_root.join(format!("{LOCK_PREFIX}{key}.lock"));
    let Some(configured) = env::var_os("CAREER_OPS_FOLLOWUPS_LOCK") else {
        return Ok(fallback);
    };
    let configured = PathBuf::from(configured);
    if !configured.is_absolute() {
        return Ok(fallback);
    }
    let candidate = lexical_absolute(configured);
    let parent = candidate.parent().unwrap_or_else(|| Path::new("."));
    let canonical_candidate_parent = canonicalize_missing(parent)?;
    let Some(name) = candidate.file_name() else {
        return Ok(fallback);
    };
    let name = name.to_string_lossy();
    let relative = canonical_candidate_parent.strip_prefix(&temp_root).ok();
    let inside_temp = relative.is_some() || canonical_candidate_parent == temp_root;
    if !inside_temp || !name.starts_with(LOCK_PREFIX) {
        return Ok(fallback);
    }
    Ok(canonical_candidate_parent.join(name.as_ref()))
}

fn canonicalize_missing(path: &Path) -> io::Result<PathBuf> {
    let absolute = lexical_absolute(path.to_owned());
    let mut existing = absolute.clone();
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(&existing) {
            Ok(real) => {
                let mut result = real;
                for component in missing.iter().rev() {
                    result.push(component);
                }
                return Ok(result);
            }
            Err(error) => {
                let Some(name) = existing.file_name() else {
                    return Err(error);
                };
                missing.push(name.to_owned());
                let Some(parent) = existing.parent() else {
                    return Err(error);
                };
                if parent == existing {
                    return Ok(absolute);
                }
                existing = parent.to_owned();
            }
        }
    }
}

fn duration_from_millis(milliseconds: f64) -> Duration {
    Duration::try_from_secs_f64(milliseconds.max(0.0) / 1000.0).unwrap_or(Duration::MAX)
}

fn lexical_absolute(path: PathBuf) -> PathBuf {
    let absolute = if path.is_absolute() {
        path
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn env_number(name: &str, fallback: f64) -> f64 {
    env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(fallback)
}

fn active_tokens() -> &'static Mutex<HashSet<String>> {
    ACTIVE_TOKENS.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::file_identity;
    use super::{
        RecoveryVerdict, acquire_pipeline_directory_lock, active_tokens, recovery_verdict,
        remove_lock_artifact, try_reclaim_stale,
    };
    use serde_json::json;
    use std::{
        fs::{self, File, FileTimes},
        io::Write,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, SystemTime},
    };

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "career-ops-followups-lock-{}-{}",
                std::process::id(),
                NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ac_061_reclaims_stale_locks_and_keeps_live_owners() {
        let root = TempRoot::new();
        let lock = root.0.join("followups.lock");
        fs::create_dir(&lock).unwrap();
        fs::write(
            lock.join("owner.json"),
            json!({"pid":i32::MAX,"token":"dead-owner","started_at":"old"}).to_string(),
        )
        .unwrap();
        assert!(try_reclaim_stale(&lock, 600_000.0).unwrap());
        assert!(!lock.exists());

        fs::create_dir(&lock).unwrap();
        let token = "live-test-owner";
        File::create(lock.join("owner.json"))
            .unwrap()
            .write_all(
                json!({"pid":std::process::id(),"token":token,"started_at":"old"})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        active_tokens().lock().unwrap().insert(token.to_owned());
        let old = FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(700));
        File::open(&lock).unwrap().set_times(old).unwrap();
        assert!(matches!(
            recovery_verdict(&lock, 600_000.0),
            RecoveryVerdict::Live
        ));
        assert!(!try_reclaim_stale(&lock, 600_000.0).unwrap());
        assert!(lock.exists());
        active_tokens().lock().unwrap().remove(token);
        remove_lock_artifact(&lock).unwrap();
    }

    #[tokio::test]
    async fn ac_086_pipeline_wait_rearms_when_lock_changes_hands() {
        let root = TempRoot::new();
        let file = root.0.join("pipeline.md");
        fs::write(&file, "pipeline").unwrap();
        let lock = root.0.join("pipeline.md.lock");
        fs::create_dir(&lock).unwrap();
        fs::write(
            lock.join("owner.json"),
            json!({
                "pid": std::process::id(),
                "token": "handoff-first",
                "started_at": "2026-12-09T00:00:00.000Z",
                "pipeline": file.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let next_lock = lock.clone();
        let next_file = file.clone();
        let holder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            remove_lock_artifact(&next_lock).unwrap();
            fs::create_dir(&next_lock).unwrap();
            fs::write(
                next_lock.join("owner.json"),
                json!({
                    "pid": std::process::id(),
                    "token": "handoff-second",
                    "started_at": "2026-12-09T00:00:00.150Z",
                    "pipeline": next_file.to_string_lossy(),
                })
                .to_string(),
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            remove_lock_artifact(&next_lock).unwrap();
        });

        let acquired = acquire_pipeline_directory_lock(
            lock.clone(),
            &file,
            Duration::from_millis(200),
            5.0,
            30_000.0,
        )
        .await;
        let guard = match acquired {
            Ok(guard) => guard,
            Err(_) => panic!("the lock wait should extend after the owner changes"),
        };
        holder.await.unwrap();
        assert!(
            lock.exists(),
            "Rust acquired and now holds the directory lock"
        );
        drop(guard);
        assert!(!lock.exists(), "the Rust owner releases the shared lock");
    }

    #[cfg(unix)]
    #[test]
    fn ac_061_reclaims_old_ownerless_lock_only_after_grace() {
        let root = TempRoot::new();
        let lock = root.0.join("ownerless.lock");
        fs::create_dir(&lock).unwrap();
        let old = FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(700));
        File::open(&lock).unwrap().set_times(old).unwrap();
        let identity = file_identity(&fs::metadata(&lock).unwrap());
        assert!(matches!(
            recovery_verdict(&lock, 600_000.0),
            RecoveryVerdict::Stale(current) if current == identity
        ));
        assert!(try_reclaim_stale(&lock, 600_000.0).unwrap());
        assert!(!lock.exists());
    }
}
