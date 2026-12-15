use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::{
    fs::{DirBuilderExt, MetadataExt},
    process::CommandExt,
};

use axum::{
    Json,
    body::{Body, Bytes},
    extract::State,
    http::{Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde_json::{Value, json};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    AppState, answer_planner, clis, followups_log, memory, pipeline, posting_urls, run,
    storage::decode_utf8_lossy,
};

const RUN_TIMEOUT: Duration = Duration::from_secs(480);
const CODEX_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CODEX_HELP_LIMIT: usize = 64_000;
const CODEX_STDERR_LIMIT: usize = 16_000;
const OFFER_OPEN: &str = "<<offer:";
const OFFER_CLOSE: &str = ">>";
const CODEX_ISOLATION_FLAGS: &[&str] = &[
    "--strict-config",
    "--ignore-user-config",
    "--ephemeral",
    "--skip-git-repo-check",
];
const CLAUDE_ALLOWED_TOOLS: &str = "Read,WebFetch,WebSearch,Glob,Grep";
const CLAUDE_DISALLOWED_TOOLS: &str = "Write,Edit,MultiEdit,NotebookEdit,Bash,Task";
const CODEX_GLOBAL_FLAGS: &[&str] = &["--ask-for-approval", "--search", "--config"];
const CODEX_EXEC_FLAGS: &[&str] = &[
    "--config",
    "--sandbox",
    "--strict-config",
    "--ignore-user-config",
    "--ephemeral",
    "--skip-git-repo-check",
    "--output-last-message",
];

static NEXT_CODEX_WORKSPACE: AtomicU64 = AtomicU64::new(0);
static CODEX_PROBE_CACHE: LazyLock<Mutex<HashMap<PathBuf, (CodexFileIdentity, bool)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static OPTION_FLAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^--?[A-Za-z0-9?][A-Za-z0-9?-]*$").expect("valid option token regex")
});
static KIMI_AUTH_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)unauthorized|forbidden|not authenticated|please log in|sign[ -]?in required|credential.*missing|invalid authentication|api key appears to be invalid|insufficient (account )?balance|balance is insufficient|reached your (?:[\w-]+ )+usage limit")
        .expect("valid Kimi auth regex")
});
static QUOTA_FAILURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)quota|rate limit").expect("valid quota regex"));
static RETRYING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)retrying|retry\s+in\b|will\s+retry").expect("valid retry regex")
});
static GENERIC_STDERR_FAILURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)error|not found|denied|fatal").expect("valid stderr regex"));

struct DedupContext {
    urls: HashSet<String>,
    lines: Vec<String>,
}

struct TempWorkspace {
    path: PathBuf,
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct StreamInput {
    child: Child,
    process_tree: run::ProcessTreeGuard,
    cli_id: &'static str,
    cli_name: String,
    sender: mpsc::Sender<Result<Bytes, Infallible>>,
    notice: Option<String>,
    substitution: Option<String>,
    codex_result: Option<PathBuf>,
    known_urls: HashSet<String>,
    spill: Option<answer_planner::PromptSpill>,
    _workspace: Option<TempWorkspace>,
}

pub(crate) async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match followups_log::read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let query = body
        .get("query")
        .and_then(Value::as_str)
        .map(trim_js_whitespace)
        .unwrap_or_default();
    let requested_cli = body
        .get("cliId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if query.is_empty() || requested_cli.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "query and cliId required");
    }

    let Some(data_root) = state.data_root.as_deref() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let resolved = match clis::resolve_cli_or_fallback(data_root, requested_cli) {
        Some(resolved) => resolved,
        None => return cli_unavailable(requested_cli),
    };
    let cli_id = resolved.cli.id;
    let cli_name = clis::cli_name(cli_id).unwrap_or(cli_id).to_owned();
    let substitution = resolved.substituted_from.map(|old| {
        format!(
            "Saved CLI '{old}' is not installed — using {cli_name} instead. Pick one in Config to make this permanent."
        )
    });

    let mode_path = code_root.join("modes/discover.md");
    let mode = match fs::read(&mode_path) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "code":"MODE_MISSING",
                    "error":"AI search needs a newer career-ops — update to enable it."
                })),
            )
                .into_response();
        }
    };
    let context = match assemble_dedup_context(data_root, code_root) {
        Ok(context) => context,
        Err(()) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read the user's pipeline data",
            );
        }
    };
    let memory = match memory::read_memory(data_root) {
        Ok(memory) => memory,
        Err(_) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read user memory",
            );
        }
    };
    let prompt = build_prompt(&mode, &memory, &context, query);
    let known_urls = context.urls;

    if cli_id == "pi"
        && let Err(message) = run::verify_pi_version(&resolved.cli, data_root).await
    {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, &message);
    }

    if cli_id == "codex" && !codex_fencing_supported(&resolved.cli.path).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "code":"CODEX_UNSUPPORTED",
                "error":"Codex CLI does not support the required read-only execution flags. Update Codex and try again."
            })),
        )
            .into_response();
    }

    let workspace = if cli_id == "codex" {
        match create_codex_workspace() {
            Ok(workspace) => Some(workspace),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "code":"CODEX_TEMP_DIR_FAILED",
                        "error":"AI search could not create an isolated Codex workspace."
                    })),
                )
                    .into_response();
            }
        }
    } else {
        None
    };
    let child_root = workspace
        .as_ref()
        .map_or(data_root, |workspace| workspace.path.as_path());
    let spill = match answer_planner::maybe_spill_prompt_under(child_root, &prompt) {
        Ok(spill) => spill,
        Err(error) => {
            return api_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
        }
    };
    let cli_prompt = spill.as_ref().map_or_else(
        || prompt.clone(),
        |spill| answer_planner::prompt_file_reference(&spill.file),
    );
    let codex_result = workspace
        .as_ref()
        .map(|workspace| workspace.path.join("final-response.txt"));
    let capabilities = run::capabilities_for("research");
    let args = match cli_args(
        cli_id,
        &cli_prompt,
        capabilities,
        data_root,
        code_root,
        codex_result.as_deref(),
    ) {
        Ok(args) => args,
        Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
    };
    let launch = match answer_planner::prepare_cli_launch(&resolved.cli.path, args) {
        Ok(launch) => launch,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };

    let mut process_tree = match run::ProcessTreeGuard::new() {
        Ok(tree) => tree,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let mut command = Command::new(&launch.command);
    command
        .args(&launch.args)
        .current_dir(child_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .kill_on_drop(true);
    #[cfg(unix)]
    command.as_std_mut().process_group(0);
    #[allow(unused_mut)]
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let (sender, receiver) = mpsc::channel(1);
            let _ = send_text(&sender, &format!("\n[error launching {cli_name}: {error}]")).await;
            drop(sender);
            return stream_response(receiver);
        }
    };
    process_tree.set_pid(child.id());
    #[cfg(windows)]
    if let Some(handle) = child.raw_handle() {
        if let Err(error) = process_tree.assign(handle) {
            let _ = child.start_kill();
            return api_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
        }
    } else {
        let _ = child.start_kill();
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not get the CLI process handle",
        );
    }

    let notice = fencing_notice(cli_id, &cli_name);
    let (sender, receiver) = mpsc::channel::<Result<Bytes, Infallible>>(24);
    tokio::spawn(stream_cli(StreamInput {
        child,
        process_tree,
        cli_id,
        cli_name,
        sender,
        notice,
        substitution,
        codex_result,
        known_urls,
        spill,
        _workspace: workspace,
    }));
    stream_response(receiver)
}

fn assemble_dedup_context(data_root: &Path, code_root: &Path) -> Result<DedupContext, ()> {
    let structural = pipeline::read_structural_data(data_root, code_root)?;
    let mut urls = read_scan_history_urls(data_root);
    let mut companies = Vec::new();
    let mut company_set = HashSet::new();
    let mut roles = Vec::new();
    let mut role_set = HashSet::new();
    for job in &structural.inbox {
        add_unique(&mut companies, &mut company_set, &job.company);
        add_known_url(&mut urls, &job.url);
    }
    for application in &structural.applications {
        add_unique(&mut companies, &mut company_set, &application.company);
        add_unique(&mut roles, &mut role_set, &application.role);
    }

    let mut lines = Vec::new();
    let company_list = companies.into_iter().take(120).collect::<Vec<_>>();
    if !company_list.is_empty() {
        lines.push(format!(
            "Companies already in the user's pipeline/tracker (don't re-propose these): {}.",
            company_list.join(", ")
        ));
    }
    let role_list = roles.into_iter().take(60).collect::<Vec<_>>();
    if !role_list.is_empty() {
        lines.push(format!("Roles already tracked: {}.", role_list.join(", ")));
    }
    lines.push(format!(
        "({} posting URLs are already known and will be auto-filtered, so don't worry about matching exact URLs — just skip the companies above.)",
        urls.len()
    ));
    Ok(DedupContext { urls, lines })
}

fn read_scan_history_urls(data_root: &Path) -> HashSet<String> {
    let mut urls = HashSet::new();
    let Ok(bytes) = fs::read(data_root.join("data/scan-history.tsv")) else {
        return urls;
    };
    let text = decode_utf8_lossy(&bytes);
    for (index, line) in text.lines().enumerate() {
        let line = if index == 0 {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line
        };
        if index == 0 {
            continue;
        }
        let raw = line.split('\t').next().unwrap_or_default().trim();
        add_known_url(&mut urls, raw);
    }
    urls
}

fn add_known_url(urls: &mut HashSet<String>, raw: &str) {
    let lower = raw.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return;
    }
    if let Some(key) = posting_urls::normalize_url(raw) {
        urls.insert(key);
    }
}

fn add_unique(values: &mut Vec<String>, seen: &mut HashSet<String>, value: &str) {
    let value = trim_js_whitespace(value);
    if !value.is_empty() && seen.insert(value.to_owned()) {
        values.push(value.to_owned());
    }
}

fn build_prompt(mode: &str, memory: &str, context: &DedupContext, query: &str) -> String {
    let memory = trim_js_whitespace(memory);
    let memory_line = if memory.is_empty() {
        String::new()
    } else {
        format!("\n\nWHAT YOU KNOW ABOUT THE USER (persistent memory):\n{memory}")
    };
    let known_block = if context.lines.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n--- ALREADY KNOWN (dedup — do NOT propose these) ---\n{}",
            context.lines.join("\n")
        )
    };
    format!("{mode}{OUTPUT_CONTRACT}{memory_line}{known_block}\n\n--- USER INTENT ---\n{query}\n")
}

const OUTPUT_CONTRACT: &str = r#"

--- OUTPUT CONTRACT (the career-ops WEB is parsing your stream) ---
Follow modes/discover.md exactly. You are running headless for the web:
- You are a PROPOSER — never write a file (Write/Edit/Bash are disabled).
- Emit each candidate as ONE line, never inside a code fence:
  <<offer:{"url":"…","title":"…","company":"…","location":"…","source":"ai-search","why":"…","postedHint":"…","ats":"…","verification":"unconfirmed"}>>
  Valid JSON, one per line, the moment you're confident — stream them as you go.
- Between envelopes, narrate briefly (plain text) what you're searching — shown live as your reasoning.
- Be frugal (~3–6 searches, stop at a strong set). EVERY candidate is UNVERIFIED.
- Be a GENEROUS FINDER, not a judge: when a constraint (location, seniority, stage) can't be confirmed from the shallow signal, INCLUDE + flag the uncertainty in "why" — don't discard. NEVER score or judge fit; the A–F evaluation does that later, with the full JD.
- DEDUP: skip anything already known below; don't re-propose the user's existing companies.
"#;

fn cli_args(
    cli_id: &str,
    prompt: &str,
    capabilities: run::Capabilities,
    data_root: &Path,
    code_root: &Path,
    codex_result: Option<&Path>,
) -> Result<Vec<String>, String> {
    if cli_id == "claude" {
        return Ok(vec![
            "-p".to_owned(),
            prompt.to_owned(),
            "--output-format".to_owned(),
            "stream-json".to_owned(),
            "--verbose".to_owned(),
            "--include-partial-messages".to_owned(),
            "--permission-mode".to_owned(),
            "acceptEdits".to_owned(),
            "--strict-mcp-config".to_owned(),
            "--allowedTools".to_owned(),
            CLAUDE_ALLOWED_TOOLS.to_owned(),
            "--disallowedTools".to_owned(),
            CLAUDE_DISALLOWED_TOOLS.to_owned(),
        ]);
    }
    if cli_id == "codex" {
        let result =
            codex_result.ok_or_else(|| "Codex response file was not prepared".to_owned())?;
        let mut args = vec![
            "--ask-for-approval".to_owned(),
            "never".to_owned(),
            "--search".to_owned(),
            "exec".to_owned(),
            "-c".to_owned(),
            "sandbox_mode=read-only".to_owned(),
        ];
        args.extend(CODEX_ISOLATION_FLAGS.iter().map(|flag| (*flag).to_owned()));
        args.extend([
            "--output-last-message".to_owned(),
            result.to_string_lossy().into_owned(),
            prompt.to_owned(),
        ]);
        return Ok(args);
    }
    if matches!(cli_id, "kimi" | "grok") {
        return Ok(vec!["-p".to_owned(), prompt.to_owned()]);
    }
    run::cli_args(
        cli_id,
        "research",
        prompt,
        capabilities,
        data_root,
        code_root,
    )
}

fn fencing_notice(cli_id: &str, cli_name: &str) -> Option<String> {
    match cli_id {
        "claude" | "codex" => None,
        "pi" => Some(format!(
            "{cli_name} is only partly restricted: it has no web tool of its own, so this worker reaches the web through its shell, which can also change files"
        )),
        _ => Some(format!(
            "{cli_name} cannot be permission-restricted — this agent runs with its default access"
        )),
    }
}

fn create_codex_workspace() -> io::Result<TempWorkspace> {
    let temp = std::env::temp_dir();
    for _ in 0..32 {
        let id = NEXT_CODEX_WORKSPACE.fetch_add(1, Ordering::Relaxed);
        let path = temp.join(format!("career-ops-codex-{}-{id}", std::process::id()));
        #[allow(unused_mut)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(&path) {
            Ok(()) => return Ok(TempWorkspace { path }),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a private Codex workspace",
    ))
}

async fn codex_fencing_supported(path: &Path) -> bool {
    let Ok(identity) = codex_file_identity(path) else {
        return false;
    };
    if let Ok(cache) = CODEX_PROBE_CACHE.lock()
        && let Some((cached_identity, supported)) = cache.get(path)
        && cached_identity == &identity
    {
        return *supported;
    }
    let (global, exec) = tokio::join!(
        codex_help(path, &["--help"]),
        codex_help(path, &["exec", "--help"])
    );
    let (Some(global), Some(exec)) = (global, exec) else {
        return false;
    };
    let supported = CODEX_GLOBAL_FLAGS
        .iter()
        .all(|flag| help_declares_flag(&global, flag))
        && CODEX_EXEC_FLAGS
            .iter()
            .all(|flag| help_declares_flag(&exec, flag))
        && help_has_value(&exec, "--sandbox", "read-only")
        && help_has_value(&exec, "--sandbox", "workspace-write");
    if let Ok(mut cache) = CODEX_PROBE_CACHE.lock() {
        cache.insert(path.to_owned(), (identity, supported));
    }
    supported
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CodexFileIdentity {
    length: u64,
    modified: Option<(u64, u32)>,
    created: Option<(u64, u32)>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed_seconds: i64,
    #[cfg(unix)]
    changed_nanoseconds: i64,
}

fn codex_file_identity(path: &Path) -> io::Result<CodexFileIdentity> {
    let metadata = fs::metadata(path)?;
    let timestamp = |value: io::Result<std::time::SystemTime>| {
        value
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|value| (value.as_secs(), value.subsec_nanos()))
    };
    Ok(CodexFileIdentity {
        length: metadata.len(),
        modified: timestamp(metadata.modified()),
        created: timestamp(metadata.created()),
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(unix)]
        changed_seconds: metadata.ctime(),
        #[cfg(unix)]
        changed_nanoseconds: metadata.ctime_nsec(),
    })
}

async fn codex_help(path: &Path, args: &[&str]) -> Option<String> {
    let args = args.iter().map(|arg| (*arg).to_owned()).collect();
    let launch = answer_planner::prepare_cli_launch(path, args).ok()?;
    let mut process_tree = run::ProcessTreeGuard::new().ok()?;
    let mut command = Command::new(&launch.command);
    command
        .args(&launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .kill_on_drop(true);
    #[cfg(unix)]
    command.as_std_mut().process_group(0);
    let mut child = command.spawn().ok()?;
    process_tree.set_pid(child.id());
    #[cfg(windows)]
    if let Some(handle) = child.raw_handle() {
        if process_tree.assign(handle).is_err() {
            let _ = child.start_kill();
            return None;
        }
    } else {
        let _ = child.start_kill();
        return None;
    }
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let stdout_task = tokio::spawn(read_limited(stdout, CODEX_HELP_LIMIT));
    let stderr_task = tokio::spawn(read_limited(stderr, CODEX_HELP_LIMIT));
    match timeout(CODEX_PROBE_TIMEOUT, child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(_)) | Err(_) => {
            run::terminate_child(&mut child, &mut process_tree).await;
            stdout_task.abort();
            stderr_task.abort();
            return None;
        }
    }
    let stdout = stdout_task.await.ok()?;
    let stderr = stderr_task.await.ok()?;
    let help = format!(
        "{}\n{}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    (!help.trim().is_empty()).then_some(help)
}

async fn read_limited<R: tokio::io::AsyncRead + Unpin>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 8192];
    while let Ok(size) = reader.read(&mut buffer).await {
        if size == 0 {
            break;
        }
        let remaining = limit.saturating_sub(output.len());
        output.extend_from_slice(&buffer[..size.min(remaining)]);
    }
    output
}

fn help_declares_flag(help: &str, wanted: &str) -> bool {
    let mut current = Vec::new();
    for line in help.lines() {
        let trimmed = line.trim();
        let declaration = declaration_column(trimmed);
        if let Some(column) = declaration {
            let column = strip_possible_values(column).0;
            let options = column
                .split_ascii_whitespace()
                .map(|token| token.trim_end_matches(','))
                .collect::<Vec<_>>();
            let parsed = options
                .iter()
                .take_while(|token| OPTION_FLAGS.is_match(token))
                .map(|token| (*token).to_owned())
                .collect::<Vec<_>>();
            let rest_is_metavar = options
                .iter()
                .skip(parsed.len())
                .all(|token| token.starts_with('<') && token.ends_with('>'));
            if !parsed.is_empty() && rest_is_metavar {
                current = parsed;
                if current.iter().any(|flag| flag == wanted) {
                    return true;
                }
            } else {
                current.clear();
            }
        }
        let (_, values) = strip_possible_values(trimmed);
        if let Some(values) = values
            && current.iter().any(|flag| flag == wanted)
            && values.split(',').any(|value| value.trim() == wanted)
        {
            return true;
        }
    }
    false
}

fn help_has_value(help: &str, flag: &str, wanted: &str) -> bool {
    let mut current = Vec::new();
    for line in help.lines() {
        let trimmed = line.trim();
        if let Some(column) = declaration_column(trimmed) {
            let column = strip_possible_values(column).0;
            let tokens = column
                .split_ascii_whitespace()
                .map(|token| token.trim_end_matches(','))
                .collect::<Vec<_>>();
            let parsed = tokens
                .iter()
                .take_while(|token| OPTION_FLAGS.is_match(token))
                .map(|token| (*token).to_owned())
                .collect::<Vec<_>>();
            let rest_is_metavar = tokens
                .iter()
                .skip(parsed.len())
                .all(|token| token.starts_with('<') && token.ends_with('>'));
            current = if !parsed.is_empty() && rest_is_metavar {
                parsed
            } else {
                Vec::new()
            };
        }
        if current.iter().any(|item| item == flag)
            && let Some(values) = strip_possible_values(trimmed).1
            && values.split(',').any(|value| value.trim() == wanted)
        {
            return true;
        }
    }
    false
}

fn declaration_column(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b' ' && bytes[index + 1] == b' ' {
            let start = index;
            while index < bytes.len() && bytes[index] == b' ' {
                index += 1;
            }
            if !line[index..].starts_with("[possible values:") {
                return Some(line[..start].trim_end());
            }
        } else {
            index += 1;
        }
    }
    if line.starts_with('-') && !line.contains("  ") {
        let (column, _) = strip_possible_values(line);
        return Some(column.trim_end());
    }
    None
}

fn strip_possible_values(line: &str) -> (&str, Option<&str>) {
    let lower = line.to_ascii_lowercase();
    let Some(start) = lower.find("[possible values:") else {
        return (line, None);
    };
    let values_start = start + "[possible values:".len();
    let Some(relative_end) = line[values_start..].find(']') else {
        return (line, None);
    };
    let end = values_start + relative_end;
    (&line[..start], Some(line[values_start..end].trim()))
}

struct KnownOfferFilter {
    known: HashSet<String>,
    buffer: String,
}

impl KnownOfferFilter {
    fn new(known: HashSet<String>) -> Self {
        Self {
            known,
            buffer: String::new(),
        }
    }

    fn feed(&mut self, delta: &str) -> String {
        self.buffer.push_str(delta);
        let mut output = String::new();
        loop {
            let Some(open) = self.buffer.find(OFFER_OPEN) else {
                let hold = pending_opener_len(&self.buffer);
                let flush_end = self.buffer.len().saturating_sub(hold);
                output.push_str(&self.buffer[..flush_end]);
                self.buffer = self.buffer[flush_end..].to_owned();
                return output;
            };
            output.push_str(&self.buffer[..open]);
            let content_start = open + OFFER_OPEN.len();
            let Some(relative_close) = self.buffer[content_start..].find(OFFER_CLOSE) else {
                self.buffer = self.buffer[open..].to_owned();
                return output;
            };
            let close = content_start + relative_close;
            let end = close + OFFER_CLOSE.len();
            let envelope = self.buffer[open..end].to_owned();
            let payload = self.buffer[content_start..close].to_owned();
            self.buffer = self.buffer[end..].to_owned();
            if !self.is_known_offer(&payload) {
                output.push_str(&envelope);
            }
        }
    }

    fn flush(&mut self) -> String {
        std::mem::take(&mut self.buffer)
    }

    fn is_known_offer(&self, payload: &str) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            return false;
        };
        let Some(url) = value
            .get("url")
            .and_then(Value::as_str)
            .map(trim_js_whitespace)
            .filter(|url| {
                let lower = url.to_ascii_lowercase();
                lower.starts_with("http://") || lower.starts_with("https://")
            })
        else {
            return false;
        };
        posting_urls::normalize_url(url).is_some_and(|key| self.known.contains(&key))
    }
}

fn pending_opener_len(buffer: &str) -> usize {
    (1..OFFER_OPEN.len())
        .rev()
        .find(|length| buffer.ends_with(&OFFER_OPEN[..*length]))
        .unwrap_or_default()
}

async fn stream_cli(input: StreamInput) {
    let StreamInput {
        mut child,
        mut process_tree,
        cli_id,
        cli_name,
        sender,
        notice,
        substitution,
        codex_result,
        known_urls,
        spill: _spill,
        _workspace,
    } = input;
    let Some(mut stdout) = child.stdout.take() else {
        run::terminate_child(&mut child, &mut process_tree).await;
        let _ = send_text(
            &sender,
            &format!("\n[error launching {cli_name}: missing stdout pipe]"),
        )
        .await;
        return;
    };
    let stderr_task = child.stderr.take().map(|stderr| {
        tokio::spawn(stream_stderr(
            stderr,
            cli_id,
            cli_name.clone(),
            sender.clone(),
        ))
    });
    if let Some(notice) = notice {
        let _ = send_text(&sender, &format!("⚠️ {notice}\n\n")).await;
    }
    if let Some(substitution) = substitution {
        let _ = send_text(&sender, &format!("⚠️ {substitution}\n\n")).await;
    }

    let mut filter = KnownOfferFilter::new(known_urls);
    let deadline = Instant::now() + RUN_TIMEOUT;
    let timer = sleep_until(deadline);
    tokio::pin!(timer);
    let mut read_buffer = [0_u8; 8192];
    let mut structured_buffer = Vec::new();
    let mut utf8_carry = Vec::new();
    let mut emitted = false;
    let mut timed_out = false;
    let mut failed = false;
    loop {
        let result = tokio::select! {
            _ = sender.closed() => {
                run::terminate_child(&mut child, &mut process_tree).await;
                if let Some(task) = stderr_task { task.abort(); }
                return;
            }
            _ = &mut timer => {
                timed_out = true;
                run::terminate_child(&mut child, &mut process_tree).await;
                break;
            }
            result = stdout.read(&mut read_buffer) => result,
        };
        match result {
            Ok(0) => break,
            Ok(size) if cli_id == "claude" => {
                let text = run::decode_utf8(&mut utf8_carry, &read_buffer[..size], false);
                structured_buffer.extend_from_slice(text.as_bytes());
                while let Some(newline) = structured_buffer.iter().position(|byte| *byte == b'\n') {
                    let line = structured_buffer.drain(..=newline).collect::<Vec<_>>();
                    let line = String::from_utf8_lossy(&line[..line.len().saturating_sub(1)])
                        .trim()
                        .to_owned();
                    if let Some(text) =
                        run::parse_cli_event(cli_id, &line).and_then(|event| event.text)
                    {
                        emitted = true;
                        if !emit_ai(&sender, &mut filter, &text).await {
                            run::terminate_child(&mut child, &mut process_tree).await;
                            if let Some(task) = stderr_task {
                                task.abort();
                            }
                            return;
                        }
                    }
                }
            }
            Ok(size) if cli_id == "codex" => {
                // Codex stdout includes its transcript and complete prompt. Drain it but never expose it.
                let _ = &read_buffer[..size];
            }
            Ok(size) => {
                let text = run::decode_utf8(&mut utf8_carry, &read_buffer[..size], false);
                if !text.is_empty() {
                    emitted = true;
                    if !emit_ai(&sender, &mut filter, &text).await {
                        run::terminate_child(&mut child, &mut process_tree).await;
                        if let Some(task) = stderr_task {
                            task.abort();
                        }
                        return;
                    }
                }
            }
            Err(_) => {
                failed = true;
                run::terminate_child(&mut child, &mut process_tree).await;
                break;
            }
        }
    }

    if cli_id != "claude" && cli_id != "codex" {
        let text = run::decode_utf8(&mut utf8_carry, &[], true);
        if !text.is_empty() {
            emitted = true;
            let _ = emit_ai(&sender, &mut filter, &text).await;
        }
    }
    let status = if timed_out || failed {
        None
    } else {
        match timeout(
            deadline.saturating_duration_since(Instant::now()),
            child.wait(),
        )
        .await
        {
            Ok(Ok(status)) => Some(status),
            Ok(Err(_)) => None,
            Err(_) => {
                run::terminate_child(&mut child, &mut process_tree).await;
                None
            }
        }
    };
    let codex_stderr = match stderr_task {
        Some(task) => task.await.unwrap_or_default(),
        None => String::new(),
    };
    if sender.is_closed() {
        return;
    }
    if cli_id == "codex" {
        let final_text = codex_result
            .as_deref()
            .and_then(|path| fs::read(path).ok())
            .map(|bytes| trim_js_whitespace(&decode_utf8_lossy(&bytes)).to_owned())
            .unwrap_or_default();
        if !final_text.is_empty() {
            let _ = emit_ai(&sender, &mut filter, &final_text).await;
            let remaining = filter.flush();
            let _ = send_text(&sender, &remaining).await;
        } else if status.is_none_or(|status| !status.success()) {
            let code = status
                .and_then(|status| status.code())
                .map_or_else(|| "unknown".to_owned(), |code| code.to_string());
            let diagnostic = !codex_stderr.trim().is_empty();
            let suffix = if diagnostic {
                "; diagnostic output captured"
            } else {
                ""
            };
            let _ = send_text(
                &sender,
                &format!("\n[Codex exited with code {code}{suffix}]\n"),
            )
            .await;
        } else if !emitted {
            let _ = send_text(&sender, "_(no final output from Codex)_").await;
        }
        return;
    }

    let remaining = filter.flush();
    if !remaining.is_empty() {
        let _ = send_text(&sender, &remaining).await;
    }
    if !emitted {
        let _ = send_text(&sender, "_(no output — is the CLI authenticated?)_").await;
    }
}

async fn emit_ai(
    sender: &mpsc::Sender<Result<Bytes, Infallible>>,
    filter: &mut KnownOfferFilter,
    text: &str,
) -> bool {
    if text.is_empty() {
        return true;
    }
    let visible = filter.feed(text);
    visible.is_empty() || send_text(sender, &visible).await
}

async fn stream_stderr<R: tokio::io::AsyncRead + Unpin>(
    mut stderr: R,
    cli_id: &'static str,
    cli_name: String,
    sender: mpsc::Sender<Result<Bytes, Infallible>>,
) -> String {
    let mut buffer = [0_u8; 8192];
    let mut utf8_carry = Vec::new();
    let mut kimi_pending = String::new();
    let mut codex_capture = Vec::new();
    while let Ok(size) = stderr.read(&mut buffer).await {
        if size == 0 {
            break;
        }
        let text = run::decode_utf8(&mut utf8_carry, &buffer[..size], false);
        if cli_id == "codex" {
            append_tail(&mut codex_capture, text.as_bytes(), CODEX_STDERR_LIMIT);
        } else if cli_id == "kimi" {
            kimi_pending.push_str(&text);
            while let Some(newline) = kimi_pending.find('\n') {
                let line = kimi_pending.drain(..=newline).collect::<String>();
                if is_fatal_kimi_line(line.trim()) {
                    let _ = send_text(&sender, &format!("\n[{cli_name}] {}\n", line.trim())).await;
                }
            }
            if kimi_pending.len() > 4096 {
                let keep_from = kimi_pending.len().saturating_sub(4096);
                let boundary = kimi_pending
                    .char_indices()
                    .find(|(index, _)| *index >= keep_from)
                    .map(|(index, _)| index)
                    .unwrap_or_default();
                kimi_pending.drain(..boundary);
            }
        } else if GENERIC_STDERR_FAILURE.is_match(&text) {
            let _ = send_text(&sender, &format!("\n[{cli_name}] {}\n", text.trim())).await;
        }
    }
    let tail = run::decode_utf8(&mut utf8_carry, &[], true);
    if cli_id == "codex" {
        append_tail(&mut codex_capture, tail.as_bytes(), CODEX_STDERR_LIMIT);
    } else if cli_id == "kimi" {
        kimi_pending.push_str(&tail);
        if !kimi_pending.trim().is_empty() && is_fatal_kimi_line(kimi_pending.trim()) {
            let _ = send_text(
                &sender,
                &format!("\n[{cli_name}] {}\n", kimi_pending.trim()),
            )
            .await;
        }
    } else if GENERIC_STDERR_FAILURE.is_match(&tail) {
        let _ = send_text(&sender, &format!("\n[{cli_name}] {}\n", tail.trim())).await;
    }
    String::from_utf8_lossy(&codex_capture).into_owned()
}

fn append_tail(buffer: &mut Vec<u8>, bytes: &[u8], limit: usize) {
    buffer.extend_from_slice(bytes);
    if buffer.len() > limit {
        buffer.drain(..buffer.len() - limit);
    }
}

fn is_fatal_kimi_line(line: &str) -> bool {
    KIMI_AUTH_FAILURE.is_match(line) || (QUOTA_FAILURE.is_match(line) && !RETRYING.is_match(line))
}

fn trim_js_whitespace(value: &str) -> &str {
    value.trim_matches(|character: char| {
        matches!(
            character as u32,
            0x0009..=0x000d
                | 0x0020
                | 0x00a0
                | 0x1680
                | 0x2000..=0x200a
                | 0x2028..=0x2029
                | 0x202f
                | 0x205f
                | 0x3000
                | 0xfeff
        )
    })
}

async fn send_text(sender: &mpsc::Sender<Result<Bytes, Infallible>>, text: &str) -> bool {
    sender
        .send(Ok(Bytes::copy_from_slice(text.as_bytes())))
        .await
        .is_ok()
}

fn stream_response(receiver: mpsc::Receiver<Result<Bytes, Infallible>>) -> Response {
    let mut response = Response::new(Body::from_stream(ReceiverStream::new(receiver)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        "text/plain; charset=utf-8"
            .parse()
            .expect("valid content type"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-cache, no-transform"
            .parse()
            .expect("valid cache policy"),
    );
    response.headers_mut().insert(
        "x-accel-buffering",
        "no".parse().expect("valid header value"),
    );
    response
}

fn cli_unavailable(cli_id: &str) -> Response {
    let installed = clis::installed_cli_ids();
    let message = if installed.is_empty() {
        format!(
            "CLI '{cli_id}' not found on this machine, and no supported CLI is installed. Install one, then choose it in Config."
        )
    } else {
        format!(
            "CLI '{cli_id}' not found on this machine. Installed: {} — choose one in Config.",
            installed.join(", ")
        )
    };
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": message, "installed": installed})),
    )
        .into_response()
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_320_known_offer_filter_buffers_split_envelopes() {
        let known_url = "https://boards.greenhouse.io/acme/jobs/apply?gh_jid=4471829005";
        let key = posting_urls::normalize_url(known_url).unwrap();
        let mut filter = KnownOfferFilter::new(HashSet::from([key]));
        let known = format!(
            "<<offer:{}>>",
            json!({"url":format!("{known_url}&utm_source=mail"),"title":"Known"})
        );
        let unknown = format!(
            "<<offer:{}>>",
            json!({"url":"https://boards.greenhouse.io/acme/jobs/apply?gh_jid=9999999999","title":"New"})
        );
        assert_eq!(filter.feed(&format!("intro {}", &known[..9])), "intro ");
        assert_eq!(
            filter.feed(&format!("{} {unknown}", &known[9..])),
            format!(" {unknown}")
        );
        assert_eq!(filter.flush(), "");
    }

    #[test]
    fn ac_320_codex_probe_fails_closed_when_route_isolation_is_missing() {
        let global = "--ask-for-approval <POLICY>  Approval\n--search  Web search\n--config <KEY=VALUE>  Config";
        let complete = "--config <KEY=VALUE>  Config\n--sandbox <SANDBOX_MODE>  Sandbox\n  [possible values: read-only, workspace-write]\n--strict-config  Strict\n--ignore-user-config  Ignore\n--ephemeral  Temporary\n--skip-git-repo-check  Skip\n--output-last-message <FILE>  Output";
        assert!(
            CODEX_GLOBAL_FLAGS
                .iter()
                .all(|flag| help_declares_flag(global, flag))
        );
        assert!(
            CODEX_EXEC_FLAGS
                .iter()
                .all(|flag| help_declares_flag(complete, flag))
        );
        assert!(help_has_value(complete, "--sandbox", "read-only"));
        assert!(help_has_value(complete, "--sandbox", "workspace-write"));
        let incomplete = complete.replace("--ignore-user-config  Ignore\n", "");
        assert!(
            !CODEX_EXEC_FLAGS
                .iter()
                .all(|flag| help_declares_flag(&incomplete, flag))
        );
    }
}
