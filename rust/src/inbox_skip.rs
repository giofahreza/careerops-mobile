use std::{env, fs, path::Path, sync::OnceLock, time::Duration};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::{
    AppState,
    followups_log::{FollowupsLockError, read_object, with_pipeline_lock},
    storage::{atomic_write_durable, decode_utf8_lossy},
};

const MAX_URL_LEN: usize = 2_048;
const MAX_JD_NAME_LEN: usize = 240;
const DEFAULT_LOCK_TIMEOUT_MS: f64 = 5_000.0;
const LOCK_RETRY_MS: u64 = 50;
const CHECKBOX_PATTERN: &str = r"^(\s*-\s*)\[([ xX])\](.*)$";

const SECTION_PAIRS: &[(&str, &str)] = &[
    ("Pending", "Processed"),
    ("Pendientes", "Procesadas"),
    ("Pendentes", "Processadas"),
    ("Offen", "Verarbeitet"),
    ("En attente", "Traitees"),
    ("In attesa", "Elaborati"),
    ("In afwachting", "Verwerkt"),
    ("Afventer", "Behandlede"),
    ("Venter", "Behandlet"),
    ("Oczekujące", "Przetworzone"),
    ("Bekleyenler", "İşlenenler"),
    ("Menunggu", "Diproses"),
    ("Ожидающие", "Обработанные"),
    ("Очікуючі", "Оброблені"),
    ("लंबित", "संसाधित"),
    ("대기", "처리 완료"),
];

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };

    let raw_url = body.get("url").and_then(Value::as_str).unwrap_or_default();
    let done = match body.get("done") {
        None => true,
        Some(Value::Bool(done)) => *done,
        Some(_) => return error(StatusCode::BAD_REQUEST, "done must be a boolean"),
    };
    let Some(target) = inbox_row_target(raw_url) else {
        return coded_error(
            StatusCode::BAD_REQUEST,
            "url must be an http(s) posting URL",
            "invalid-url",
        );
    };

    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let file = data_root.join("data/pipeline.md");
    let timeout = lock_timeout();
    let result = with_pipeline_lock(&file, timeout, Duration::from_millis(LOCK_RETRY_MS), || {
        set_inbox_skip(&file, &target, done)
    })
    .await;

    match result {
        Ok(Ok(update)) => Json(json!({
            "ok": true,
            "done": done,
            "matched": update.matched,
            "changed": update.changed,
        }))
        .into_response(),
        Ok(Err(UpdateError::NotFound)) => {
            coded_error(StatusCode::NOT_FOUND, "pipeline.md not found", "not-found")
        }
        Ok(Err(UpdateError::Unmatched)) => coded_error(
            StatusCode::NOT_FOUND,
            "no pipeline row for that URL",
            "unmatched",
        ),
        Ok(Err(UpdateError::Io)) | Err(FollowupsLockError::Io(_)) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, "write failed")
        }
        Err(FollowupsLockError::Busy) => (
            StatusCode::CONFLICT,
            [(RETRY_AFTER, "5")],
            Json(json!({
                "error": "The pipeline is being written right now (CLI or another tab). Try again.",
                "code": "busy",
            })),
        )
            .into_response(),
    }
}

/// Mark a URL or saved local-JD reference complete using the same lock and
/// byte-preserving checkbox writer as `POST /api/inbox/skip`.
pub(crate) async fn mark_completed(file: &Path, target: &str, done: bool) -> Result<(), String> {
    let Some(target) = inbox_row_target(target) else {
        return Err("invalid-url".to_owned());
    };
    let result = with_pipeline_lock(
        file,
        lock_timeout(),
        Duration::from_millis(LOCK_RETRY_MS),
        || set_inbox_skip(file, &target, done),
    )
    .await;
    match result {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(UpdateError::NotFound)) => Err("not-found".to_owned()),
        Ok(Err(UpdateError::Unmatched)) => Err("unmatched".to_owned()),
        Ok(Err(UpdateError::Io)) | Err(FollowupsLockError::Io(_)) => Err("write-failed".to_owned()),
        Err(FollowupsLockError::Busy) => Err("busy".to_owned()),
    }
}

#[derive(Debug)]
enum UpdateError {
    NotFound,
    Unmatched,
    Io,
}

struct Update {
    matched: usize,
    changed: usize,
}

fn set_inbox_skip(file: &Path, target: &str, done: bool) -> Result<Update, UpdateError> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(UpdateError::NotFound);
        }
        Err(_) => return Err(UpdateError::Io),
    };
    let text = decode_utf8_lossy(&bytes);
    let update = apply_inbox_skip(&text, target, done).ok_or(UpdateError::Unmatched)?;
    if update.changed > 0 {
        atomic_write_durable(file, update.text.as_bytes()).map_err(|_| UpdateError::Io)?;
    }
    Ok(Update {
        matched: update.matched,
        changed: update.changed,
    })
}

struct MarkdownUpdate {
    text: String,
    matched: usize,
    changed: usize,
}

fn apply_inbox_skip(text: &str, target: &str, done: bool) -> Option<MarkdownUpdate> {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let ended_with_newline = text.ends_with('\n');
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut lines = raw_lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if index + 1 < raw_lines.len() {
                line.strip_suffix('\r').unwrap_or(line).to_owned()
            } else {
                (*line).to_owned()
            }
        })
        .collect::<Vec<_>>();
    if ended_with_newline && lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }

    let candidates = candidate_lines(&lines);
    let checkbox = checkbox_regex();
    let mut matched = 0;
    let mut changed = 0;
    let wanted = if done { 'x' } else { ' ' };

    for (index, line) in lines.iter_mut().enumerate() {
        if !candidates[index] {
            continue;
        }
        let Some(captures) = checkbox.captures(line) else {
            continue;
        };
        let rest = captures.get(3).map_or("", |value| value.as_str());
        let cell = rest.split('|').next().unwrap_or_default();
        if inbox_row_target(cell).as_deref() != Some(target) {
            continue;
        }
        matched += 1;
        let current = captures
            .get(2)
            .map(|value| value.as_str())
            .unwrap_or_default();
        let currently_done = current.eq_ignore_ascii_case("x");
        if currently_done == done {
            continue;
        }
        let prefix = captures.get(1).map_or("", |value| value.as_str());
        *line = format!("{prefix}[{wanted}]{rest}");
        changed += 1;
    }

    if matched == 0 {
        return None;
    }
    let mut output = lines.join(newline);
    if ended_with_newline {
        output.push_str(newline);
    }
    Some(MarkdownUpdate {
        text: output,
        matched,
        changed,
    })
}

fn candidate_lines(lines: &[String]) -> Vec<bool> {
    let heads = lines.iter().map(|line| line.trim()).collect::<Vec<_>>();
    let pending = heads
        .iter()
        .position(|line| section_kind(line) == Some(SectionKind::Pending));
    let mut candidates = vec![false; lines.len()];
    if let Some(pending) = pending {
        for (index, line) in heads.iter().enumerate().skip(pending + 1) {
            if is_section_heading(line) {
                break;
            }
            candidates[index] = true;
        }
        return candidates;
    }

    let mut under_processed = false;
    for (index, line) in heads.iter().enumerate() {
        if is_section_heading(line) {
            under_processed = section_kind(line) == Some(SectionKind::Processed);
        } else {
            candidates[index] = !under_processed;
        }
    }
    candidates
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum SectionKind {
    Pending,
    Processed,
}

pub(crate) fn section_kind(line: &str) -> Option<SectionKind> {
    let rest = line.trim().strip_prefix("##")?;
    let first = rest.chars().next()?;
    if first != ' ' && first != '\t' {
        return None;
    }
    let name = rest.trim_matches([' ', '\t']);
    if name.is_empty() {
        return None;
    }
    let folded = fold_heading(name);
    for (pending, processed) in SECTION_PAIRS {
        if folded == fold_heading(pending) {
            return Some(SectionKind::Pending);
        }
        if folded == fold_heading(processed) {
            return Some(SectionKind::Processed);
        }
    }
    None
}

fn fold_heading(value: &str) -> String {
    value
        .nfd()
        .filter(|character| !('\u{0300}'..='\u{036f}').contains(character))
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn is_section_heading(line: &str) -> bool {
    line.strip_prefix("##")
        .and_then(|rest| rest.chars().next())
        .is_some_and(char::is_whitespace)
}

fn inbox_row_target(raw: &str) -> Option<String> {
    posting_url(raw).or_else(|| jd_reference(raw))
}

fn posting_url(raw: &str) -> Option<String> {
    let trimmed = js_trim(raw);
    if trimmed.is_empty()
        || utf16_len(trimmed) > MAX_URL_LEN
        || trimmed
            .chars()
            .any(|character| matches!(character, '\0' | '\r' | '\n'))
    {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some_and(|password| !password.is_empty())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn jd_reference(raw: &str) -> Option<String> {
    let trimmed = js_trim(raw);
    let name = trimmed.strip_prefix("local:jds/")?;
    if utf16_len(name) > MAX_JD_NAME_LEN || name.contains("..") || !jd_name_regex().is_match(name) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn checkbox_regex() -> &'static Regex {
    static CHECKBOX: OnceLock<Regex> = OnceLock::new();
    CHECKBOX.get_or_init(|| Regex::new(CHECKBOX_PATTERN).expect("valid checkbox regex"))
}

fn jd_name_regex() -> &'static Regex {
    static JD_NAME: OnceLock<Regex> = OnceLock::new();
    JD_NAME.get_or_init(|| {
        Regex::new(r"^[\p{L}\p{N}][\p{L}\p{M}\p{N}._-]*\.(?:md|txt)$")
            .expect("valid JD reference regex")
    })
}

fn lock_timeout() -> Duration {
    let configured = env::var("CAREER_OPS_WEB_LOCK_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0);
    let milliseconds = if configured == 0.0 {
        DEFAULT_LOCK_TIMEOUT_MS
    } else {
        configured
    };
    Duration::try_from_secs_f64(milliseconds.max(0.0) / 1_000.0).unwrap_or(Duration::MAX)
}

fn coded_error(status: StatusCode, message: &str, code: &str) -> Response {
    (status, Json(json!({"error":message,"code":code}))).into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}
