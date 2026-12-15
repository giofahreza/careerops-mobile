use std::{
    env, fs,
    io::ErrorKind,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    followups_log::{self, FollowupsLockError, js_trim, with_tracker_lock},
    status,
    storage::{atomic_write, decode_utf8_lossy},
    tracker, tracker_write_registry,
};

static DELETE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let number = followups_log::js_string(body.get("n"));
    let number = js_trim(&number);
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return error(
            StatusCode::BAD_REQUEST,
            "a numeric application number is required",
        );
    }
    if tracker_write_registry::is_tracker_writing() {
        return error(
            StatusCode::CONFLICT,
            "An evaluation is updating your tracker right now — try again in a moment.",
        );
    }
    let dry_run = body.get("dryRun").is_some_and(javascript_truthy);
    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);

    let _delete_guard = if dry_run {
        None
    } else {
        match DeleteGuard::acquire() {
            Some(guard) => Some(guard),
            None => {
                return error(
                    StatusCode::CONFLICT,
                    "Another delete is already in progress — try again in a moment.",
                );
            }
        }
    };

    if dry_run {
        return match read_and_remove(&tracker_file, data_root, code_root, number) {
            Ok(Some(preview)) => Json(json!({
                "ok": true,
                "dryRun": true,
                "orphanReport": preview.orphan_report,
            }))
            .into_response(),
            Ok(None) => error(
                StatusCode::NOT_FOUND,
                format!(
                    "No application numbered {number} in {}.",
                    tracker_file.display()
                ),
            ),
            Err(error_text) => error(StatusCode::BAD_REQUEST, error_text),
        };
    }

    let lock_dir = match status::tracker_lock_directory(&tracker_file) {
        Ok(lock_dir) => lock_dir,
        Err(lock_error) => return error(StatusCode::BAD_REQUEST, lock_error.to_string()),
    };
    let write = tokio::time::timeout(
        delete_timeout(),
        with_tracker_lock(&tracker_file, lock_dir, || {
            delete_locked(&tracker_file, data_root, code_root, number)
        }),
    )
    .await;

    match write {
        Err(_) => error(
            StatusCode::BAD_REQUEST,
            "Delete timed out after 30 seconds and was stopped.",
        ),
        Ok(Err(FollowupsLockError::Busy)) => error(
            StatusCode::BAD_REQUEST,
            "Delete timed out after 30 seconds and was stopped.",
        ),
        Ok(Err(FollowupsLockError::Io(lock_error))) => {
            error(StatusCode::BAD_REQUEST, lock_error.to_string())
        }
        Ok(Ok(Ok(Some(outcome)))) => Json(json!({
            "ok": true,
            "dryRun": false,
            "orphanReport": outcome.orphan_report,
        }))
        .into_response(),
        Ok(Ok(Ok(None))) => error(
            StatusCode::NOT_FOUND,
            format!(
                "No application numbered {number} in {}.",
                tracker_file.display()
            ),
        ),
        Ok(Ok(Err(error_text))) => error(StatusCode::BAD_REQUEST, error_text),
    }
}

async fn read_object(request: Request<Body>) -> Result<Map<String, Value>, Response> {
    let bytes = to_bytes(request.into_body(), usize::MAX)
        .await
        .map_err(|_| error(StatusCode::BAD_REQUEST, "bad json"))?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(error(StatusCode::BAD_REQUEST, "bad json")),
    }
}

struct DeleteGuard;

impl DeleteGuard {
    fn acquire() -> Option<Self> {
        DELETE_IN_PROGRESS
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for DeleteGuard {
    fn drop(&mut self) {
        DELETE_IN_PROGRESS.store(false, Ordering::Release);
    }
}

struct DeleteOutcome {
    orphan_report: Option<String>,
}

fn read_and_remove(
    tracker_file: &Path,
    data_root: &Path,
    code_root: &Path,
    number: &str,
) -> Result<Option<DeleteOutcome>, String> {
    let content = read_tracker(tracker_file)?;
    let result = remove_rows(&content, data_root, code_root, number);
    Ok(result.removed.then_some(DeleteOutcome {
        orphan_report: result.orphan_report,
    }))
}

fn delete_locked(
    tracker_file: &Path,
    data_root: &Path,
    code_root: &Path,
    number: &str,
) -> Result<Option<DeleteOutcome>, String> {
    let content = read_tracker(tracker_file)?;
    let result = remove_rows(&content, data_root, code_root, number);
    if !result.removed {
        return Ok(None);
    }

    let backup = tracker_file.with_file_name(format!(
        "{}.bak",
        tracker_file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    ));
    atomic_write(&backup, content.as_bytes())
        .map_err(|error| format!("Could not back up tracker: {error}"))?;
    atomic_write(tracker_file, result.content.as_bytes())
        .map_err(|error| format!("Could not write tracker: {error}"))?;
    tracker::invalidate_derived_index(tracker_file, code_root)?;

    Ok(Some(DeleteOutcome {
        orphan_report: result.orphan_report,
    }))
}

fn read_tracker(tracker_file: &Path) -> Result<String, String> {
    match fs::read(tracker_file) {
        Ok(bytes) => Ok(decode_utf8_lossy(&bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Err(format!(
            "Error: {} not found — nothing to delete.",
            tracker_file.display()
        )),
        Err(error) => Err(format!("Cannot read tracker: {error}")),
    }
}

struct RemovedRows {
    removed: bool,
    content: String,
    orphan_report: Option<String>,
}

fn remove_rows(content: &str, data_root: &Path, code_root: &Path, target: &str) -> RemovedRows {
    let aliases = tracker::load_header_aliases(data_root, code_root);
    let lines = content.split('\n').collect::<Vec<_>>();
    let (number_column, report_column) = header_columns(&lines, &aliases).unwrap_or((0, None));
    let mut kept = Vec::with_capacity(lines.len());
    let mut removed = false;
    let mut orphan_report = None;
    for line in lines {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            kept.push(line);
            continue;
        }
        let cells = pipe_cells(trimmed);
        let number = cells
            .get(number_column)
            .map(String::as_str)
            .unwrap_or_default();
        if number == "#" || is_separator_row(&cells) {
            kept.push(line);
            continue;
        }
        if number == target {
            removed = true;
            if orphan_report.is_none() {
                orphan_report = report_column
                    .and_then(|column| cells.get(column))
                    .filter(|value| !value.is_empty())
                    .map(|value| orphan_report_value(value));
            }
        } else {
            kept.push(line);
        }
    }
    RemovedRows {
        removed,
        content: kept.join("\n"),
        orphan_report,
    }
}

fn header_columns(
    lines: &[&str],
    aliases: &std::collections::HashMap<String, String>,
) -> Option<(usize, Option<usize>)> {
    for line in lines {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells = pipe_cells(trimmed);
        let mapped = cells
            .iter()
            .map(|cell| aliases.get(&cell.to_lowercase()).map(String::as_str))
            .collect::<Vec<_>>();
        if let Some(number) = mapped.iter().position(|field| *field == Some("num")) {
            let report = mapped.iter().position(|field| *field == Some("report"));
            return Some((number, report));
        }
    }
    None
}

fn pipe_cells(line: &str) -> Vec<String> {
    let parts = line.split('|').map(str::trim).collect::<Vec<_>>();
    let start = usize::from(line.starts_with('|'));
    let end = parts.len().saturating_sub(usize::from(line.ends_with('|')));
    parts[start..end]
        .iter()
        .map(|cell| (*cell).to_owned())
        .collect()
}

fn is_separator_row(cells: &[String]) -> bool {
    cells.iter().all(|cell| {
        cell.chars()
            .all(|character| matches!(character, '-' | ':' | ' '))
    })
}

fn orphan_report_value(value: &str) -> String {
    let value = value.trim();
    if let Some(link) = value.strip_prefix('[')
        && let Some((_, target)) = link.split_once("](")
        && let Some(target) = target.strip_suffix(')')
    {
        return strip_parent_directories(target.trim());
    }
    value.to_owned()
}

fn strip_parent_directories(path: &str) -> String {
    let mut path = path;
    while let Some(rest) = path.strip_prefix("../") {
        path = rest;
    }
    path.to_owned()
}

fn javascript_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn delete_timeout() -> Duration {
    let requested = env::var("CAREER_OPS_CHILD_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(30_000.0);
    Duration::from_secs_f64(requested.min(30_000.0) / 1000.0)
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ac_174_rejects_delete_while_an_evaluation_writes_the_tracker() {
        let _active_write = tracker_write_registry::register_tracker_write();
        let state = AppState {
            data_root: None,
            code_root: None,
            data_root_refusal: Some("data root refused".into()),
            profile_override: None,
            portals_override: None,
            followups_override: None,
            scheduled_jobs_override: None,
            jd_pdf_worker_executable: None,
            usage: crate::usage::UsageService::default(),
            apply_sessions: Default::default(),
        };
        let request = Request::builder()
            .method("POST")
            .body(Body::from(r#"{"n":"3"}"#))
            .unwrap();

        let response = post(State(state), request).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["error"],
            "An evaluation is updating your tracker right now — try again in a moment."
        );
    }
}
