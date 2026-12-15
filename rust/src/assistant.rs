use std::{convert::Infallible, path::Path, process::Stdio, time::Duration};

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
    process::{Child, ChildStderr, ChildStdout, Command},
    sync::mpsc,
    time::{Instant, sleep_until},
};
use tokio_stream::wrappers::ReceiverStream;

use crate::{AppState, answer_planner, clis, doctor, followups_log, memory, pipeline, run};

const RUN_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_KIMI_PENDING_UNITS: usize = 4096;
const NO_OUTPUT: &str = "_(no output — is the CLI authenticated?)_";
const SYSTEM_PREAMBLE: &str = include_str!("assistant_preamble.md");

static GENERIC_STDERR_FAILURE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?i)error|not found|denied|fatal").unwrap());
static KIMI_AUTH_FAILURE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(
        r"(?i)unauthorized|forbidden|not authenticated|please log in|sign[ -]?in required|credential.*missing|invalid authentication|api key appears to be invalid|insufficient (account )?balance|balance is insufficient|reached your (?:[\w-]+ )+usage limit",
    )
    .unwrap()
});
static KIMI_QUOTA_FAILURE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?i)quota|rate limit").unwrap());
static KIMI_RETRYING: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?i)retrying|retry\s+in\b|will\s+retry").unwrap());

struct StreamInput {
    child: Child,
    process_tree: run::ProcessTreeGuard,
    cli_id: &'static str,
    cli_name: String,
    sender: mpsc::Sender<Result<Bytes, Infallible>>,
    notice: Option<String>,
    substitution: Option<String>,
    spill: Option<answer_planner::PromptSpill>,
}

enum PipeEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    StdoutEof,
    StderrEof,
}

pub(crate) async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match followups_log::read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let message_value = body.get("message");
    let requested_cli_value = body.get("cliId");
    if !message_value.is_some_and(js_truthy) || !requested_cli_value.is_some_and(js_truthy) {
        return api_error(StatusCode::BAD_REQUEST, "message and cliId required");
    }
    let message = message_value.map(js_string).unwrap_or_default();
    let requested_cli = requested_cli_value
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(data_root) = state.data_root.as_deref() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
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

    let conversation = match build_conversation_context(body.get("history")) {
        Ok(context) => context,
        Err(()) => return api_error(StatusCode::BAD_REQUEST, "Invalid conversation history"),
    };
    let page_context = body.get("pageContext").filter(|value| js_truthy(value));
    let page_line = page_context.map_or_else(String::new, |value| {
        format!(
            "\n\nCURRENT PAGE (the user is looking at this right now): {}\nWhen the user's message is ambiguous (\"this\", \"it\", \"apply\", \"evaluate this\", \"draft it\"), assume it refers to what's on the current page.",
            js_string(value)
        )
    });

    let memory = match memory::read_memory(data_root) {
        Ok(memory) => memory,
        Err(_) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let structural = match pipeline::read_structural_data(data_root, code_root) {
        Ok(structural) => structural,
        Err(()) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    };
    let has_data = !structural.applications.is_empty()
        || structural.inbox.iter().any(|application| !application.done);
    let env = std::env::vars().collect();
    let setup = doctor::shape_setup(data_root, code_root, &env, has_data);
    let generic = crate::personalization::assistant_generic_sections(data_root, code_root).ok();
    let profile_ref = profile_ref(&state, data_root);
    let prompt = build_prompt(
        &message,
        &conversation,
        &page_line,
        &memory,
        &setup,
        generic.as_deref(),
        &profile_ref,
    );

    let spill = match answer_planner::maybe_spill_prompt(data_root, &prompt) {
        Ok(spill) => spill,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let cli_prompt = spill.as_ref().map_or_else(
        || prompt.clone(),
        |spill| answer_planner::prompt_file_reference(&spill.file),
    );
    if cli_id == "pi"
        && let Err(message) = run::verify_pi_version(&resolved.cli, data_root).await
    {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, &message);
    }
    let args = assistant_cli_args(cli_id, &cli_prompt);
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
        .current_dir(data_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    {
        command.creation_flags(0x0800_0000);
    }
    #[allow(unused_mut)]
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("failed to start the CLI: {error}"),
            );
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

    let (sender, receiver) = mpsc::channel(24);
    tokio::spawn(stream_cli(StreamInput {
        child,
        process_tree,
        cli_id,
        cli_name,
        sender,
        notice: fencing_notice(cli_id, clis::cli_name(cli_id).unwrap_or(cli_id)),
        substitution,
        spill,
    }));
    stream_response(receiver)
}

fn build_prompt(
    message: &str,
    conversation: &str,
    page_line: &str,
    memory: &str,
    setup: &doctor::ShapeSetup,
    generic: Option<&[String]>,
    profile_ref: &str,
) -> String {
    let preamble = SYSTEM_PREAMBLE.replace("{profile}", profile_ref);
    let memory = trim_js_whitespace(memory);
    let memory_line = if memory.is_empty() {
        "\n\n(No persistent memory about the user yet — learn and use <<remember:>> as you go.)"
            .to_owned()
    } else {
        format!(
            "\n\nWHAT YOU KNOW ABOUT THE USER (persistent memory — carries across sessions and CLIs):\n{}",
            memory
        )
    };
    let personalization_line = match generic {
        None => "\n- Personalization: could not be read right now — do NOT emit setPersonalization and do NOT say it is complete; if the user asks, tell them the personalization file could not be read".to_owned(),
        Some(sections) if !sections.is_empty() => format!(
            "\n- Personalization still on the template (ask about these, then setPersonalization): {}",
            sections.join(", ")
        ),
        Some(_) => "\n- Personalization: filled".to_owned(),
    };
    let onboarding_needed = setup.phase != "established";
    let setup_line = if onboarding_needed
        || generic.is_none()
        || generic.is_some_and(|items| !items.is_empty())
    {
        format!(
            "\n\nSETUP STATE (authoritative — the SAME signal the home screen uses; trust it over guessing, and do NOT re-ask for anything already on file):\n- CV on file (cv.md): {}\n- Still missing: {}{}\nWhen onboarding, START at the first item actually missing. If the CV is already on file, SKIP step 1 entirely and go straight to the next missing prerequisite (usually the profile — target roles, comp, location), then the personalization sections still on the template.",
            if setup.has_cv {
                "YES — do NOT ask for it again; read it to be concrete"
            } else {
                "NO — this is the first thing to collect"
            },
            if setup.missing.is_empty() {
                "nothing".to_owned()
            } else {
                setup.missing.join(", ")
            },
            personalization_line
        )
    } else {
        "\n\nSETUP STATE: this user is fully set up (CV + profile + scanner + personalization all on file). Do NOT run onboarding or ask for a CV — just help them with what they actually asked.".to_owned()
    };
    format!(
        "{preamble}{setup_line}{memory_line}{page_line}\n\n--- Conversation ---\n{conversation}\nUser: {message}\nAssistant:",
        page_line = page_line,
    )
}

fn build_conversation_context(history: Option<&Value>) -> Result<String, ()> {
    let Some(history) = history.filter(|value| !value.is_null()) else {
        return Ok(String::new());
    };
    let Some(messages) = history.as_array() else {
        return Err(());
    };
    if messages.len() > 2000 {
        return Err(());
    }
    let mut parsed = Vec::with_capacity(messages.len());
    for message in messages {
        let Some(object) = message.as_object() else {
            return Err(());
        };
        let Some(role) = object.get("role").and_then(Value::as_str) else {
            return Err(());
        };
        let Some(content) = object.get("content").and_then(Value::as_str) else {
            return Err(());
        };
        if !matches!(role, "user" | "assistant") {
            return Err(());
        }
        parsed.push((role, content));
    }

    let split = parsed.len().saturating_sub(24);
    let excerpts = parsed[..split]
        .iter()
        .filter(|(role, _)| *role == "user")
        .map(|(_, content)| format!("User excerpt: {}", js_slice(content, 0, 400)))
        .collect::<Vec<_>>()
        .join("\n");
    let excerpts = js_slice(&excerpts, 0, 8000);

    let mut remaining = 24_000_i64;
    let mut tail = Vec::new();
    for (role, content) in parsed[split..].iter().rev() {
        let label = if *role == "user" { "User" } else { "Assistant" };
        let line = format!("{label}: {content}");
        if utf16_len(&line) as i64 > remaining {
            if remaining > 40 {
                tail.push(format!(
                    "{} [excerpt]",
                    js_slice(&line, 0, (remaining - 20) as usize)
                ));
            }
            break;
        }
        tail.push(line);
        remaining -= utf16_len(&tail[tail.len() - 1]) as i64 + 1;
    }
    tail.reverse();
    let tail = tail.join("\n");
    let excerpt_block = if excerpts.is_empty() {
        String::new()
    } else {
        format!("Earlier user statements (excerpts; not verified profile facts):\n{excerpts}")
    };
    Ok([excerpt_block, tail]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

fn js_slice(value: &str, start: usize, end: usize) -> String {
    let units = value
        .encode_utf16()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect::<Vec<_>>();
    String::from_utf16_lossy(&units)
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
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

fn profile_ref(state: &AppState, data_root: &Path) -> String {
    match state.profile_override.as_deref() {
        Some(override_path) => crate::profile::profile_path(data_root, Some(override_path))
            .to_string_lossy()
            .into_owned(),
        None => "config/profile.yml".to_owned(),
    }
}

fn assistant_cli_args(cli_id: &str, prompt: &str) -> Vec<String> {
    match cli_id {
        "claude" => vec![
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
            "Read,WebFetch,Glob,Grep".to_owned(),
            "--disallowedTools".to_owned(),
            "Write,Edit,MultiEdit,NotebookEdit,Bash,WebSearch,Task".to_owned(),
        ],
        "codex" => vec![
            "--ask-for-approval".to_owned(),
            "never".to_owned(),
            "--search".to_owned(),
            "exec".to_owned(),
            "-c".to_owned(),
            "sandbox_mode=workspace-write".to_owned(),
            "-c".to_owned(),
            "sandbox_workspace_write.network_access=true".to_owned(),
            prompt.to_owned(),
        ],
        "pi" => vec![
            "--tools".to_owned(),
            "read,bash,grep,find,ls".to_owned(),
            "--exclude-tools".to_owned(),
            "mcp__*".to_owned(),
            "--no-approve".to_owned(),
            "--no-session".to_owned(),
            "-p".to_owned(),
            prompt.to_owned(),
        ],
        "gemini" | "kimi" | "copilot" | "qwen" | "antigravity" | "omp" => {
            vec!["-p".to_owned(), prompt.to_owned()]
        }
        "opencode" => vec!["run".to_owned(), prompt.to_owned()],
        "grok" => vec!["-p".to_owned(), prompt.to_owned()],
        "hermes" => vec![
            "chat".to_owned(),
            "-q".to_owned(),
            prompt.to_owned(),
            "--oneshot".to_owned(),
            "-Q".to_owned(),
            "--no-restore-cwd".to_owned(),
        ],
        _ => vec!["-p".to_owned(), prompt.to_owned()],
    }
}

fn fencing_notice(cli_id: &str, cli_name: &str) -> Option<String> {
    match cli_id {
        "claude" => None,
        "codex" => Some(format!(
            "{cli_name} is only partly restricted: this worker has to open urls it is handed, which its sandbox only allows alongside write access — its writes are confined to the project folder, not blocked"
        )),
        "pi" => Some(format!(
            "{cli_name} is only partly restricted: it has no web tool of its own, so this worker reaches the web through its shell, which can also change files"
        )),
        _ => Some(format!(
            "{cli_name} cannot be permission-restricted — this agent runs with its default access"
        )),
    }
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
            .expect("valid cache control"),
    );
    response.headers_mut().insert(
        "x-accel-buffering",
        "no".parse().expect("valid proxy buffering header"),
    );
    response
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
        spill,
    } = input;
    let Some(stdout) = child.stdout.take() else {
        run::terminate_child(&mut child, &mut process_tree).await;
        let _ = send_text(
            &sender,
            &format!("\n[error launching {cli_name}: missing stdout pipe]"),
        )
        .await;
        return;
    };
    let Some(stderr) = child.stderr.take() else {
        run::terminate_child(&mut child, &mut process_tree).await;
        let _ = send_text(
            &sender,
            &format!("\n[error launching {cli_name}: missing stderr pipe]"),
        )
        .await;
        return;
    };

    let (pipe_sender, mut pipe_receiver) = mpsc::channel(24);
    let stdout_reader = tokio::spawn(read_stdout(stdout, pipe_sender.clone()));
    let stderr_reader = tokio::spawn(read_stderr(stderr, pipe_sender));
    if let Some(notice) = notice
        && !send_text(&sender, &format!("⚠️ {notice}\n\n")).await
    {
        run::terminate_child(&mut child, &mut process_tree).await;
        stdout_reader.abort();
        stderr_reader.abort();
        drop(spill);
        return;
    }
    if let Some(substitution) = substitution
        && !send_text(&sender, &format!("⚠️ {substitution}\n\n")).await
    {
        run::terminate_child(&mut child, &mut process_tree).await;
        stdout_reader.abort();
        stderr_reader.abort();
        drop(spill);
        return;
    }

    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut child_exited = false;
    let mut stdout_carry = Vec::new();
    let mut stderr_carry = Vec::new();
    let mut claude_pending = String::new();
    let mut kimi_pending = String::new();
    let mut emitted_stdout = false;
    let deadline = sleep_until(Instant::now() + RUN_TIMEOUT);
    tokio::pin!(deadline);
    let mut cancel = false;
    loop {
        if child_exited && stdout_eof && stderr_eof {
            break;
        }
        tokio::select! {
            _ = sender.closed() => {
                cancel = true;
                break;
            }
            _ = &mut deadline => break,
            _ = child.wait(), if !child_exited => {
                child_exited = true;
            }
            event = pipe_receiver.recv() => {
                let Some(event) = event else {
                    stdout_eof = true;
                    stderr_eof = true;
                    continue;
                };
                let sent = match event {
                    PipeEvent::Stdout(bytes) => {
                        if cli_id == "claude" {
                            let text = run::decode_utf8(&mut stdout_carry, &bytes, false);
                            claude_pending.push_str(&text);
                            let mut open = true;
                            while let Some(newline) = claude_pending.find('\n') {
                                let line = claude_pending[..newline].trim().to_owned();
                                claude_pending = claude_pending[newline + 1..].to_owned();
                                if let Some(delta) = claude_delta(&line)
                                    && !delta.is_empty()
                                {
                                    emitted_stdout = true;
                                    if !send_text(&sender, &delta).await {
                                        open = false;
                                        break;
                                    }
                                }
                            }
                            open
                        } else {
                            if !bytes.is_empty() {
                                emitted_stdout = true;
                            }
                            send_bytes(&sender, &bytes).await
                        }
                    }
                    PipeEvent::Stderr(bytes) => {
                        let text = run::decode_utf8(&mut stderr_carry, &bytes, false);
                        process_stderr(
                            cli_id,
                            &cli_name,
                            &text,
                            false,
                            &mut kimi_pending,
                            &sender,
                        ).await
                    }
                    PipeEvent::StdoutEof => {
                        stdout_eof = true;
                        let tail = run::decode_utf8(&mut stdout_carry, &[], true);
                        if cli_id == "claude" {
                            claude_pending.push_str(&tail);
                            true
                        } else if !tail.is_empty() {
                            emitted_stdout = true;
                            send_text(&sender, &tail).await
                        } else {
                            true
                        }
                    }
                    PipeEvent::StderrEof => {
                        stderr_eof = true;
                        let tail = run::decode_utf8(&mut stderr_carry, &[], true);
                        process_stderr(
                            cli_id,
                            &cli_name,
                            &tail,
                            true,
                            &mut kimi_pending,
                            &sender,
                        ).await
                    }
                };
                if !sent {
                    cancel = true;
                    break;
                }
            }
        }
    }

    if cancel || !child_exited || !stdout_eof || !stderr_eof {
        run::terminate_child(&mut child, &mut process_tree).await;
    }
    stdout_reader.abort();
    stderr_reader.abort();
    if !cancel && !emitted_stdout {
        let _ = send_text(&sender, NO_OUTPUT).await;
    }
    drop(spill);
}

async fn read_stdout(mut stdout: ChildStdout, sender: mpsc::Sender<PipeEvent>) {
    read_pipe(
        &mut stdout,
        PipeEvent::Stdout,
        || PipeEvent::StdoutEof,
        sender,
    )
    .await;
}

async fn read_stderr(mut stderr: ChildStderr, sender: mpsc::Sender<PipeEvent>) {
    read_pipe(
        &mut stderr,
        PipeEvent::Stderr,
        || PipeEvent::StderrEof,
        sender,
    )
    .await;
}

async fn read_pipe<R, F, E>(reader: &mut R, mut chunk: F, eof: E, sender: mpsc::Sender<PipeEvent>)
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnMut(Vec<u8>) -> PipeEvent,
    E: FnOnce() -> PipeEvent,
{
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(size) => {
                if sender.send(chunk(buffer[..size].to_vec())).await.is_err() {
                    return;
                }
            }
        }
    }
    let _ = sender.send(eof()).await;
}

async fn process_stderr(
    cli_id: &str,
    cli_name: &str,
    text: &str,
    final_chunk: bool,
    kimi_pending: &mut String,
    sender: &mpsc::Sender<Result<Bytes, Infallible>>,
) -> bool {
    if cli_id != "kimi" {
        if GENERIC_STDERR_FAILURE.is_match(text) {
            return send_text(sender, &format!("\n[{cli_name}] {}\n", text.trim())).await;
        }
        return true;
    }
    kimi_pending.push_str(text);
    let end = kimi_pending.rfind('\n').map(|index| index + 1);
    if let Some(end) = end {
        let complete = kimi_pending[..end].to_owned();
        *kimi_pending = kimi_pending[end..].to_owned();
        for line in complete
            .split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            if is_fatal_kimi_line(line)
                && !send_text(sender, &format!("\n[{cli_name}] {line}\n")).await
            {
                return false;
            }
        }
    }
    if utf16_len(kimi_pending) > MAX_KIMI_PENDING_UNITS {
        *kimi_pending = js_slice(
            kimi_pending,
            utf16_len(kimi_pending).saturating_sub(MAX_KIMI_PENDING_UNITS),
            utf16_len(kimi_pending),
        );
    }
    if final_chunk && !trim_js_whitespace(kimi_pending).is_empty() {
        let tail = trim_js_whitespace(kimi_pending).to_owned();
        kimi_pending.clear();
        if is_fatal_kimi_line(&tail) {
            return send_text(sender, &format!("\n[{cli_name}] {tail}\n")).await;
        }
    }
    true
}

fn is_fatal_kimi_line(line: &str) -> bool {
    KIMI_AUTH_FAILURE.is_match(line)
        || (KIMI_QUOTA_FAILURE.is_match(line) && !KIMI_RETRYING.is_match(line))
}

fn claude_delta(line: &str) -> Option<String> {
    let event = serde_json::from_str::<Value>(line).ok()?;
    if event.get("type").and_then(Value::as_str) != Some("stream_event")
        || event.pointer("/event/type").and_then(Value::as_str) != Some("content_block_delta")
    {
        return None;
    }
    event
        .pointer("/event/delta/text")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn send_text(sender: &mpsc::Sender<Result<Bytes, Infallible>>, text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    send_bytes(sender, text.as_bytes()).await
}

async fn send_bytes(sender: &mpsc::Sender<Result<Bytes, Infallible>>, bytes: &[u8]) -> bool {
    sender.send(Ok(Bytes::copy_from_slice(bytes))).await.is_ok()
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
        Json(json!({"error":message,"installed":installed})),
    )
        .into_response()
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_321_history_context_preserves_early_user_excerpts_and_utf16_limits() {
        let history = Value::Array(
            (0..80)
                .map(|index| {
                    json!({
                        "role": if index % 2 == 0 { "user" } else { "assistant" },
                        "content": if index == 0 {
                            "I only want remote jobs".to_owned()
                        } else {
                            format!("turn {index}: {}", "x".repeat(1_000))
                        }
                    })
                })
                .collect(),
        );
        let context = build_conversation_context(Some(&history)).unwrap();
        assert!(context.contains("I only want remote jobs"));
        assert!(context.contains("Earlier user statements (excerpts; not verified profile facts)"));
        assert!(context.contains("Assistant: turn 79"));
        assert!(utf16_len(&context) < 32_200);

        let emoji = "a".repeat(399) + "😀" + "tail";
        let sliced = js_slice(&emoji, 0, 400);
        assert_eq!(utf16_len(&sliced), 400);
        assert!(sliced.ends_with('�'));
    }

    #[test]
    fn ac_321_preamble_uses_the_selected_profile_and_keeps_confirm_gated_actions() {
        let preamble = SYSTEM_PREAMBLE.replace("{profile}", "/selected/profile.yml");
        assert!(preamble.contains("(cv.md, /selected/profile.yml, reports/"));
        assert!(preamble.contains("NEVER write a profile they didn't approve"));
        assert!(!preamble.contains("${profile}"));
    }

    #[test]
    fn ac_321_unreadable_personalization_stays_unknown_in_the_setup_prompt() {
        let setup = doctor::ShapeSetup {
            phase: "established",
            missing: Vec::new(),
            has_cv: true,
            has_data: true,
        };
        let prompt = build_prompt("hello", "", "", "", &setup, None, "config/profile.yml");
        assert!(prompt.contains("could not be read right now — do NOT emit setPersonalization"));
        assert!(!prompt.contains("- Personalization: filled"));
        assert!(prompt.contains("SETUP STATE (authoritative"));
    }

    #[test]
    fn ac_321_cli_invocations_keep_provider_stream_contracts_and_fences() {
        let claude = assistant_cli_args("claude", "prompt");
        assert!(
            claude
                .windows(2)
                .any(|pair| pair == ["--output-format", "stream-json"])
        );
        assert!(claude.contains(&"--strict-mcp-config".to_owned()));
        assert!(
            claude.contains(&"Write,Edit,MultiEdit,NotebookEdit,Bash,WebSearch,Task".to_owned())
        );
        assert_eq!(assistant_cli_args("kimi", "prompt"), ["-p", "prompt"]);
        let codex = assistant_cli_args("codex", "prompt");
        assert!(
            codex
                .windows(2)
                .any(|pair| pair == ["sandbox_mode=workspace-write", "-c"])
        );
        assert!(assistant_cli_args("pi", "prompt").contains(&"--exclude-tools".to_owned()));
    }
}
