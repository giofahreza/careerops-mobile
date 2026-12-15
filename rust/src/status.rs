use std::{
    collections::HashMap,
    env, fs,
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{Local, NaiveDate};
use regex::Regex;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::{
    AppState,
    followups_log::{FollowupsLockError, js_string, js_trim, with_tracker_lock},
    posting_urls::read_tracker_url,
    profile::parse_yaml,
    storage::{atomic_write_durable, decode_utf8_lossy},
    tracker,
};

const LEGACY_STATES: &str = include_str!("../../career-ops-1.41.0/templates/states.yml");
const TRACKER_LOCK_PREFIX: &str = "career-ops-merge-tracker-";
const FALLBACK_COLUMNS: [(&str, usize); 9] = [
    ("num", 1),
    ("date", 2),
    ("company", 3),
    ("role", 4),
    ("score", 5),
    ("status", 6),
    ("pdf", 7),
    ("report", 8),
    ("notes", 9),
];

#[derive(Clone)]
struct StateLabel {
    id: String,
    label: String,
    aliases: Vec<String>,
}

#[derive(Clone)]
struct TrackerRow {
    num: u64,
    line_index: usize,
    date: String,
    company: String,
    role: String,
    score: String,
    status: String,
    pdf: String,
    report: String,
    notes: String,
    url: String,
    location: Option<String>,
    via: Option<String>,
}

struct MutationResult {
    changed: bool,
    status_changed: bool,
    status_logged: bool,
    new_status: String,
    row: TrackerRow,
    seed_notes: String,
    seed_status_date: String,
}

struct MutationRequest<'a> {
    data_root: &'a Path,
    code_root: &'a Path,
    row_number: u64,
    requested_status: Option<&'a str>,
    undo: bool,
    expected_status: Option<&'a str>,
    expected_identity: Option<&'a str>,
    note: Option<&'a str>,
    event_date: Option<&'a str>,
    states: &'a [StateLabel],
}

struct StatusFailure {
    status: StatusCode,
    message: String,
    code: Option<&'static str>,
    retry_after: bool,
}

pub(crate) struct PdfReadyMark {
    pub changed: bool,
    pub num: u64,
    pub company: String,
    pub role: String,
    pub report_num: u64,
    pub tracker: String,
}

pub(crate) struct PdfReadyFailure {
    pub status: StatusCode,
    pub message: String,
    pub code: &'static str,
}

pub(crate) async fn mark_pdf_ready_for_report(
    tracker_file: &Path,
    data_root: &Path,
    code_root: &Path,
    report_num: u64,
) -> Result<PdfReadyMark, PdfReadyFailure> {
    if !tracker_file.exists() {
        return Err(PdfReadyFailure {
            status: StatusCode::NOT_FOUND,
            message: format!("No tracker found at {}", tracker_file.display()),
            code: "no-tracker",
        });
    }
    let lock_dir = tracker_lock_directory(tracker_file).map_err(|error| PdfReadyFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("Cannot acquire tracker lock: {error}"),
        code: "lock-error",
    })?;
    let result = with_tracker_lock(tracker_file, lock_dir, || {
        mark_pdf_ready_locked(tracker_file, data_root, code_root, report_num)
    })
    .await;
    match result {
        Ok(result) => result,
        Err(FollowupsLockError::Busy) => Err(PdfReadyFailure {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "Tracker lock is busy; retry the PDF update".to_owned(),
            code: "lock-timeout",
        }),
        Err(FollowupsLockError::Io(error)) => Err(PdfReadyFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("Cannot acquire tracker lock: {error}"),
            code: "lock-error",
        }),
    }
}

fn mark_pdf_ready_locked(
    tracker_file: &Path,
    data_root: &Path,
    code_root: &Path,
    report_num: u64,
) -> Result<PdfReadyMark, PdfReadyFailure> {
    let content = read_tracker(tracker_file).map_err(|error| PdfReadyFailure {
        status: StatusCode::NOT_FOUND,
        message: format!("Cannot read tracker at {}: {error}", tracker_file.display()),
        code: "read-failure",
    })?;
    let columns = resolve_columns(&content, data_root, code_root);
    let Some(pdf_column) = columns.pdf else {
        return Err(PdfReadyFailure {
            status: StatusCode::BAD_REQUEST,
            message: "Tracker has no PDF column — cannot mark a PDF ready".to_owned(),
            code: "no-pdf-column",
        });
    };
    let rows = parse_rows(&content, &columns);
    if rows.is_empty() {
        return Err(PdfReadyFailure {
            status: StatusCode::NOT_FOUND,
            message: format!("Tracker at {} has no data rows", tracker_file.display()),
            code: "empty-tracker",
        });
    }
    let matches = rows
        .iter()
        .filter(|row| row_report_numbers(&row.report, &row.notes).contains(&report_num))
        .collect::<Vec<_>>();
    if matches.is_empty() {
        return Err(PdfReadyFailure {
            status: StatusCode::NOT_FOUND,
            message: format!("No tracker row links report #{report_num}"),
            code: "not-found",
        });
    }
    if matches.len() > 1 {
        let candidates = matches
            .iter()
            .map(|row| format!("#{}\t{}\t{}", row.num, row.company, row.role))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(PdfReadyFailure {
            status: StatusCode::CONFLICT,
            message: format!(
                "Report #{report_num} is linked by {} tracker rows — repair the Report cells:\n{candidates}",
                matches.len(),
            ),
            code: "ambiguous",
        });
    }

    let target = matches[0];
    let changed = target.pdf.trim() != "✅";
    if changed {
        let mut lines = content.split('\n').map(str::to_owned).collect::<Vec<_>>();
        let mut parts = lines[target.line_index]
            .split('|')
            .map(|part| part.trim().to_owned())
            .collect::<Vec<_>>();
        while parts.len() <= pdf_column {
            parts.push(String::new());
        }
        parts[pdf_column] = "✅".to_owned();
        let mut cells = parts.into_iter().skip(1).collect::<Vec<_>>();
        if cells.last().is_some_and(String::is_empty) {
            cells.pop();
        }
        let line_ending = if lines[target.line_index].ends_with('\r') {
            "\r"
        } else {
            ""
        };
        lines[target.line_index] = format!("| {} |{line_ending}", cells.join(" | "));
        atomic_write_durable(tracker_file, lines.join("\n").as_bytes()).map_err(|error| {
            PdfReadyFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!(
                    "Cannot write tracker at {}: {error}",
                    tracker_file.display()
                ),
                code: "write-failure",
            }
        })?;
    }

    Ok(PdfReadyMark {
        changed,
        num: target.num,
        company: target.company.clone(),
        role: target.role.clone(),
        report_num,
        tracker: tracker_file.display().to_string(),
    })
}

fn row_report_numbers(report_cell: &str, notes_cell: &str) -> Vec<u64> {
    let report = report_cell.trim();
    if report.is_empty() || matches!(report, "-" | "—") {
        return note_report_numbers(notes_cell);
    }

    let links = crate::posting_urls::markdown_link_pairs(report);
    let targets = if links.is_empty() {
        vec![report.to_owned()]
    } else {
        links.iter().map(|(_, target)| target.clone()).collect()
    };
    let mut numbers = Vec::new();
    for (label, target) in &links {
        let label = label.trim();
        if report_number_from_target(target).is_some()
            && !label.is_empty()
            && label.bytes().all(|byte| byte.is_ascii_digit())
            && let Some(number) = label.parse::<u64>().ok()
            && number > 0
            && !numbers.contains(&number)
        {
            numbers.push(number);
        }
    }
    for target in targets {
        if let Some(number) = report_number_from_target(&target)
            && !numbers.contains(&number)
        {
            numbers.push(number);
        }
    }
    if numbers.is_empty() {
        note_report_numbers(notes_cell)
    } else {
        numbers
    }
}

fn note_report_numbers(notes: &str) -> Vec<u64> {
    let mut numbers = Vec::new();
    for target in crate::posting_urls::markdown_link_targets(notes) {
        if let Some(number) = report_number_from_reports_path(&target)
            && !numbers.contains(&number)
        {
            numbers.push(number);
        }
    }
    numbers
}

fn report_number_from_target(raw_target: &str) -> Option<u64> {
    let target = raw_target.trim().trim_matches(['<', '>']);
    if target.starts_with("//") || has_uri_scheme(target) {
        return None;
    }
    let path = target.split(['?', '#']).next().unwrap_or_default();
    if let Some(captures) = report_path_regex().captures(path) {
        return captures
            .get(1)
            .and_then(|number| number.as_str().parse::<u64>().ok())
            .filter(|number| *number > 0);
    }
    report_filename_regex()
        .captures(path)
        .and_then(|captures| captures.get(1))
        .and_then(|number| number.as_str().parse::<u64>().ok())
        .filter(|number| *number > 0)
}

fn report_number_from_reports_path(raw_target: &str) -> Option<u64> {
    let target = raw_target.trim().trim_matches(['<', '>']);
    if target.starts_with("//") || has_uri_scheme(target) {
        return None;
    }
    let path = target.split(['?', '#']).next().unwrap_or_default();
    report_path_regex()
        .captures(path)
        .and_then(|captures| captures.get(1))
        .and_then(|number| number.as_str().parse::<u64>().ok())
        .filter(|number| *number > 0)
}

fn has_uri_scheme(value: &str) -> bool {
    value.find(':').is_some_and(|colon| {
        colon > 0
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value[..colon]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
    })
}

fn report_path_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[\\/])reports[\\/]0*(\d+)-").unwrap())
}

fn report_filename_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[\\/])0*(\d+)-[^\\/]*\.md$").unwrap())
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match crate::followups_log::read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };

    let expected_status = match body.get("expectStatus") {
        None => None,
        Some(Value::String(value))
            if !js_trim(value).is_empty() && !js_trim(value).starts_with("--") =>
        {
            Some(js_trim(value).to_owned())
        }
        Some(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "expectStatus must be the displayed status",
                None,
            );
        }
    };
    let expected_report = match body.get("expectReport") {
        None => None,
        Some(Value::String(value)) if sole_markdown_link_target(value).is_some() => {
            Some(js_trim(value).to_owned())
        }
        Some(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "expectReport must be the displayed Report link",
                None,
            );
        }
    };

    let undo = body.get("undo") == Some(&Value::Bool(true));
    let requested_status = if undo {
        None
    } else {
        match body.get("status") {
            Some(Value::String(value)) if !js_trim(value).is_empty() => Some(value.clone()),
            _ if !js_truthy(body.get("n")) => {
                return error(StatusCode::BAD_REQUEST, "n and status required", None);
            }
            _ => return error(StatusCode::BAD_REQUEST, "n and status required", None),
        }
    };

    if !undo && (!js_truthy(body.get("n")) || requested_status.is_none()) {
        return error(StatusCode::BAD_REQUEST, "n and status required", None);
    }

    if let Some(raw_status) = requested_status.as_deref()
        && raw_status.contains(['|', '\r', '\n', '*'])
    {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid status (table-breaking characters)",
            None,
        );
    }
    let data_root = match state.data_root.as_deref() {
        Some(root) => root,
        None => {
            return error(
                StatusCode::BAD_REQUEST,
                state
                    .data_root_refusal
                    .as_deref()
                    .unwrap_or("data root refused"),
                None,
            );
        }
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let states = read_states(code_root);
    let canonical_status = match requested_status.as_deref() {
        Some(raw) => match canonical_label(raw, &states) {
            Some(label) => Some(label),
            None => {
                let raw = js_trim(raw);
                return error(
                    StatusCode::BAD_REQUEST,
                    &format!("not a canonical status: {raw}"),
                    None,
                );
            }
        },
        None => None,
    };

    let Some(row_number) = tracker_row_arg(body.get("n")) else {
        return error(
            StatusCode::BAD_REQUEST,
            "n must be a tracker row number",
            None,
        );
    };
    let Some(row_number) = parse_row_number(&row_number) else {
        return error(
            StatusCode::BAD_REQUEST,
            "n must be a tracker row number",
            None,
        );
    };

    let expected_identity = if let Some(expected_report) = expected_report.as_deref() {
        match read_tracker(&tracker_file) {
            Ok(content) => {
                let columns = resolve_columns(&content, data_root, code_root);
                let rows = parse_rows(&content, &columns);
                let matches: Vec<_> = rows.iter().filter(|row| row.num == row_number).collect();
                if matches.len() != 1 || matches[0].report != expected_report {
                    return error(
                        StatusCode::CONFLICT,
                        "The tracker row changed. Reload and choose again.",
                        Some("row-changed"),
                    );
                }
                Some(row_identity(matches[0]))
            }
            Err(file_error) if file_error.kind() == ErrorKind::NotFound => {
                return error(
                    StatusCode::CONFLICT,
                    "The tracker row changed. Reload and choose again.",
                    Some("row-changed"),
                );
            }
            Err(_) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not verify the tracker row",
                    None,
                );
            }
        }
    } else {
        None
    };

    if expected_identity.is_none() && !tracker_file.exists() {
        return error(
            StatusCode::NOT_FOUND,
            &format!(
                "No tracker found at {}. The tracker is created when you evaluate your first offer.",
                tracker_file.display()
            ),
            Some("no-tracker"),
        );
    }

    let lock_dir = match tracker_lock_directory(&tracker_file) {
        Ok(path) => path,
        Err(lock_error) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &lock_error.to_string(),
                Some("lock-error"),
            );
        }
    };
    let mutation = with_tracker_lock(&tracker_file, lock_dir, || {
        mutate_tracker(
            &tracker_file,
            MutationRequest {
                data_root,
                code_root,
                row_number,
                requested_status: canonical_status.as_deref(),
                undo,
                expected_status: expected_status.as_deref(),
                expected_identity: expected_identity.as_deref(),
                note: None,
                event_date: None,
                states: &states,
            },
        )
    })
    .await;

    let mutation = match mutation {
        Ok(Ok(result)) => result,
        Ok(Err(failure)) => return failure.into_response(),
        Err(FollowupsLockError::Busy) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Tracker lock is busy; retry the status update",
                Some("lock-timeout"),
            )
            .with_retry_after();
        }
        Err(FollowupsLockError::Io(lock_error)) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Cannot acquire tracker lock: {lock_error}"),
                Some("lock-error"),
            );
        }
    };

    let followup_seeded = if mutation.status_changed && !undo && mutation.new_status == "Applied" {
        Some(
            crate::followups_seed::seed_after_status(
                &state,
                mutation.row.num,
                &mutation.seed_notes,
                mutation.seed_status_date.clone(),
            )
            .await,
        )
    } else {
        None
    };
    if mutation.status_changed && !undo && mutation.new_status == "Interview" {
        crate::jd_archive::archive_after_interview(
            &tracker_file,
            &mutation.row.report,
            &mutation.row.company,
            &mutation.row.role,
            &mutation.row.url,
        );
    }

    let mut payload = json!({
        "ok": true,
        "status": mutation.new_status.clone(),
        "changed": mutation.changed,
        "statusLogged": mutation.status_logged,
    });
    if let Some(seed) = followup_seeded {
        let mut projection = json!({
            "seeded": seed.get("seeded").and_then(Value::as_bool) == Some(true),
            "nextDate": seed.get("nextDate").and_then(Value::as_str),
        });
        if let Some(reason) = seed.get("reason").and_then(Value::as_str) {
            projection["reason"] = Value::String(reason.to_owned());
        }
        payload["followupSeeded"] = projection;
    }
    axum::Json(payload).into_response()
}

/// Apply the same tracker transition used by `set-status` when an application
/// kit is saved, including its marker note, status ledger entry and follow-up
/// seed. The caller already owns the per-kit lock.
pub(crate) async fn apply_application_kit(
    state: &AppState,
    row_number: u64,
    event_date: &str,
    marker: &str,
) -> Result<Value, String> {
    let Some(date) = NaiveDate::parse_from_str(event_date, "%Y-%m-%d").ok() else {
        return Err(format!(
            "--on expects a real date as YYYY-MM-DD, got \"{event_date}\""
        ));
    };
    if date > Local::now().date_naive() {
        return Err(format!("--on date is in the future: \"{event_date}\""));
    }
    let data_root = state.data_root.as_deref().ok_or_else(|| {
        state
            .data_root_refusal
            .clone()
            .unwrap_or_else(|| "data root refused".to_owned())
    })?;
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let lock_dir = tracker_lock_directory(&tracker_file).map_err(|error| error.to_string())?;
    let states = read_states(code_root);
    let status = canonical_label("Applied", &states)
        .ok_or_else(|| "not a canonical status: Applied".to_owned())?;
    let mutation = with_tracker_lock(&tracker_file, lock_dir, || {
        mutate_tracker(
            &tracker_file,
            MutationRequest {
                data_root,
                code_root,
                row_number,
                requested_status: Some(&status),
                undo: false,
                expected_status: None,
                expected_identity: None,
                note: Some(marker),
                event_date: Some(event_date),
                states: &states,
            },
        )
    })
    .await
    .map_err(|error| match error {
        FollowupsLockError::Busy => "Tracker lock is busy; retry the status update".to_owned(),
        FollowupsLockError::Io(error) => format!("Cannot acquire tracker lock: {error}"),
    })?
    .map_err(|failure| failure.message)?;

    if mutation.status_changed && mutation.new_status == "Applied" {
        let _ = crate::followups_seed::seed_after_status(
            state,
            mutation.row.num,
            &mutation.seed_notes,
            mutation.seed_status_date.clone(),
        )
        .await;
    }

    Ok(json!({
        "rowNum": mutation.row.num,
        "reportLink": mutation.row.report,
    }))
}

impl StatusFailure {
    fn into_response(self) -> Response {
        let response = error(self.status, &self.message, self.code);
        if self.retry_after {
            response.with_retry_after()
        } else {
            response
        }
    }
}

trait RetryAfterResponse {
    fn with_retry_after(self) -> Response;
}

impl RetryAfterResponse for Response {
    fn with_retry_after(mut self) -> Response {
        self.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("5"),
        );
        self
    }
}

fn mutate_tracker(
    tracker_file: &Path,
    request: MutationRequest<'_>,
) -> Result<MutationResult, StatusFailure> {
    let MutationRequest {
        data_root,
        code_root,
        row_number,
        requested_status,
        undo,
        expected_status,
        expected_identity,
        note,
        event_date,
        states,
    } = request;
    let content = match read_tracker(tracker_file) {
        Ok(content) => content,
        Err(read_error) if read_error.kind() == ErrorKind::NotFound => {
            return Err(StatusFailure {
                status: StatusCode::NOT_FOUND,
                message: format!(
                    "No tracker found at {}. The tracker is created when you evaluate your first offer.",
                    tracker::resolve_tracker_path(data_root, code_root).display()
                ),
                code: Some("no-tracker"),
                retry_after: false,
            });
        }
        Err(read_error) => {
            return Err(StatusFailure {
                status: StatusCode::NOT_FOUND,
                message: format!(
                    "Cannot read tracker at {}: {read_error}",
                    tracker_file.display()
                ),
                code: Some("read-failure"),
                retry_after: false,
            });
        }
    };
    let mut lines: Vec<String> = content.split('\n').map(str::to_owned).collect();
    let columns = resolve_columns(&content, data_root, code_root);
    let rows = parse_rows(&content, &columns);
    if rows.is_empty() {
        return Err(StatusFailure {
            status: StatusCode::NOT_FOUND,
            message: format!("Tracker at {} has no data rows", tracker_file.display()),
            code: Some("empty-tracker"),
            retry_after: false,
        });
    }
    let matches: Vec<_> = rows.iter().filter(|row| row.num == row_number).collect();
    if matches.is_empty() {
        return Err(StatusFailure {
            status: StatusCode::NOT_FOUND,
            message: format!("No tracker row with #{row_number}"),
            code: Some("not-found"),
            retry_after: false,
        });
    }
    if matches.len() > 1 {
        let candidates = matches
            .iter()
            .map(|row| format!("#{}\t{}\t{}", row.num, row.company, row.role))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(StatusFailure {
            status: StatusCode::CONFLICT,
            message: format!(
                "#{row_number} is a duplicate tracker number shared by {} rows (see #1704) — pass --role to disambiguate, or use the company name instead:\n{candidates}",
                matches.len()
            ),
            code: Some("ambiguous"),
            retry_after: false,
        });
    }
    let row = (*matches[0]).clone();
    if let Some(expected_identity) = expected_identity
        && row_identity(&row) != expected_identity
    {
        return Err(StatusFailure {
            status: StatusCode::CONFLICT,
            message: format!(
                "Tracker #{row_number} changed since review; review it again before retrying"
            ),
            code: Some("row-changed"),
            retry_after: false,
        });
    }

    let old_status = row.status.clone();
    let mut new_status = requested_status.unwrap_or_default().to_owned();
    let mut retraction = None;
    if undo {
        let log_file = tracker_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("status-log.tsv");
        let log = match fs::read(&log_file) {
            Ok(bytes) => decode_utf8_lossy(&bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(StatusFailure {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: format!("Cannot read status log: {error}"),
                    code: Some("read-failure"),
                    retry_after: false,
                });
            }
        };
        let Some(last) = replay_status_log(&log, row_number, states).pop() else {
            return Err(StatusFailure {
                status: StatusCode::NOT_FOUND,
                message: format!("#{row_number} has no logged status change to undo"),
                code: Some("nothing-to-undo"),
                retry_after: false,
            });
        };
        if status_key(&old_status, states) != last.to {
            return Err(StatusFailure {
                status: StatusCode::CONFLICT,
                message: format!(
                    "#{row_number} is {old_status}, but its last logged change was to {}. Set the status you want instead.",
                    last.to
                ),
                code: Some("undo-stale"),
                retry_after: false,
            });
        }
        let Some(previous) = last.from.clone() else {
            return Err(StatusFailure {
                status: StatusCode::BAD_REQUEST,
                message: format!(
                    "#{row_number}'s last logged change (to {}) has no recorded prior status. Set the status you want instead.",
                    last.to
                ),
                code: Some("undo-unknown-prior"),
                retry_after: false,
            });
        };
        retraction = Some(last);
        new_status = previous;
    }

    if let Some(expected_status) = expected_status
        && status_key(&old_status, states) != new_status
        && status_key(&old_status, states) != status_key(expected_status, states)
    {
        return Err(StatusFailure {
            status: StatusCode::CONFLICT,
            message: format!(
                "Tracker #{row_number} is now {old_status}, not {expected_status}; review it again before retrying"
            ),
            code: Some("status-changed"),
            retry_after: false,
        });
    }

    let raw_line = lines[row.line_index].clone();
    let mut parts = split_tracker_cells(&raw_line);
    let highest_column = columns
        .notes
        .filter(|_| note.is_some())
        .map_or(columns.status, |index| index.max(columns.status));
    while parts.len() <= highest_column {
        parts.push(String::new());
    }
    let status_changed = parts[columns.status].trim() != new_status;
    let mut note_changed = false;
    let mut moved_status = None;
    if status_changed {
        replace_cell(&mut parts[columns.status], &new_status);
        if let Some(notes_index) = columns.notes
            && status_text_after_date(&old_status).is_some()
        {
            while parts.len() <= notes_index {
                parts.push(String::new());
            }
            let existing = parts[notes_index].trim().to_owned();
            if !has_note_entry(&existing, &old_status) {
                replace_cell(
                    &mut parts[notes_index],
                    &prepend_note(&existing, &old_status),
                );
                moved_status = Some(old_status.clone());
            }
        }
    }
    if let Some(note) = note {
        let Some(notes_index) = columns.notes else {
            return Err(StatusFailure {
                status: StatusCode::BAD_REQUEST,
                message: "Tracker has no Notes column — cannot apply --note".to_owned(),
                code: Some("no-notes-column"),
                retry_after: false,
            });
        };
        let note = tracker_note_cell(note);
        let existing = parts[notes_index].trim().to_owned();
        if !has_note_entry(&existing, &note) {
            let updated = if existing.is_empty() || matches!(existing.as_str(), "—" | "-") {
                note
            } else {
                format!("{existing}; {note}")
            };
            replace_cell(&mut parts[notes_index], &updated);
            note_changed = true;
        }
    }
    if status_changed || note_changed {
        lines[row.line_index] = rebuild_line(&raw_line, &parts);
    }
    let notes_after = columns
        .notes
        .and_then(|index| parts.get(index))
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    let seed_notes = moved_status
        .as_deref()
        .map(|entry| drop_leading_note(&notes_after, entry))
        .unwrap_or(notes_after);
    let seed_status_date = if new_status == "Applied"
        && canonical_label(&strip_status_decoration(&old_status), states).as_deref()
            == Some("Applied")
    {
        status_date_in_cell(&old_status)
            .filter(|date| is_real_date(date))
            .or_else(|| event_date.map(str::to_owned))
            .unwrap_or_else(local_today)
    } else if new_status == "Applied" {
        event_date.map(str::to_owned).unwrap_or_else(local_today)
    } else {
        local_today()
    };
    let changed = status_changed || note_changed;
    let status_logged = if retraction.is_some() {
        true
    } else {
        status_changed
    };
    if changed {
        atomic_write_durable(tracker_file, lines.join("\n").as_bytes()).map_err(|error| {
            StatusFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!(
                    "Cannot write tracker at {}: {error}",
                    tracker_file.display()
                ),
                code: Some("write-failure"),
                retry_after: false,
            }
        })?;
    }

    if status_logged {
        let from = if let Some(last) = retraction.as_ref() {
            let _ = last;
            "-".to_owned()
        } else {
            ledger_state(&old_status, states).unwrap_or_else(|| "-".to_owned())
        };
        let to = if retraction.is_some() {
            "-".to_owned()
        } else {
            new_status.clone()
        };
        let note = retraction.as_ref().map_or_else(
            || {
                moved_status
                    .as_deref()
                    .filter(|value| !value.contains(['\t', '\r', '\n']))
                    .map(|value| format!("moved-status:{value}"))
                    .unwrap_or_default()
            },
            |last| format!("undo {} → {}", last.from.as_deref().unwrap_or("-"), last.to),
        );
        let log_file = tracker_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("status-log.tsv");
        if let Err(append_error) =
            append_status_log(&log_file, row_number, &from, &to, "web", &note, event_date)
        {
            if changed {
                let mut rollback = lines;
                rollback[row.line_index] = raw_line;
                if let Err(rollback_error) =
                    atomic_write_durable(tracker_file, rollback.join("\n").as_bytes())
                {
                    return Err(StatusFailure {
                        status: StatusCode::INTERNAL_SERVER_ERROR,
                        message: format!(
                            "Could not write the status log for #{row_number} ({append_error}) and could not put it back to {old_status} ({rollback_error}); it now reads {new_status}"
                        ),
                        code: Some("status-not-logged"),
                        retry_after: false,
                    });
                }
            }
            return Err(StatusFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!(
                    "Could not write the status log for #{row_number}, so it stays {old_status}: {append_error}"
                ),
                code: Some(if retraction.is_some() {
                    "undo-not-logged"
                } else {
                    "status-not-logged"
                }),
                retry_after: false,
            });
        }
    }

    Ok(MutationResult {
        changed,
        status_changed,
        status_logged,
        new_status,
        row,
        seed_notes,
        seed_status_date,
    })
}

#[derive(Clone)]
struct LoggedTransition {
    from: Option<String>,
    to: String,
}

fn replay_status_log(
    content: &str,
    row_number: u64,
    states: &[StateLabel],
) -> Vec<LoggedTransition> {
    let mut timeline: Vec<LoggedTransition> = Vec::new();
    for raw in content.replace('\r', "").split('\n') {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cells: Vec<_> = line.split('\t').map(str::trim).collect();
        if cells.len() < 5
            || cells[0].parse::<u64>().ok() != Some(row_number)
            || cells[0] != row_number.to_string()
        {
            continue;
        }
        if !is_real_date(cells[1]) {
            continue;
        }
        let from = if cells[2] == "-" {
            None
        } else if let Some(label) = canonical_label(cells[2], states) {
            Some(label)
        } else {
            continue;
        };
        let to = if cells[3] == "-" {
            "-".to_owned()
        } else if let Some(label) = canonical_label(cells[3], states) {
            label
        } else {
            continue;
        };
        if to == "-" {
            timeline.pop();
        } else if cells[4] == "correction" {
            if let Some(index) = timeline.iter().rposition(|item| item.to == to) {
                timeline[index] = LoggedTransition { from, to };
            } else {
                timeline.push(LoggedTransition { from, to });
            }
        } else {
            timeline.push(LoggedTransition { from, to });
        }
    }
    timeline
}

fn append_status_log(
    path: &Path,
    row_number: u64,
    from: &str,
    to: &str,
    source: &str,
    note: &str,
    event_date: Option<&str>,
) -> io::Result<()> {
    let mut leading_newline = false;
    let mut old_len = 0;
    match fs::OpenOptions::new().read(true).open(path) {
        Ok(mut file) => {
            old_len = file.metadata()?.len();
            if old_len > 0 {
                file.seek(SeekFrom::End(-1))?;
                let mut last = [0u8; 1];
                file.read_exact(&mut last)?;
                leading_newline = last[0] != b'\n';
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let date = event_date.map(str::to_owned).unwrap_or_else(local_today);
    let row = format!(
        "{}{}\t{}\t{}\t{}\t{}\t{}\n",
        if leading_newline { "\n" } else { "" },
        row_number,
        date,
        from,
        to,
        source,
        note
    );
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if let Err(error) = file.write_all(row.as_bytes()) {
        drop(file);
        if let Err(rollback_error) = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|file| file.set_len(old_len))
        {
            return Err(io::Error::other(format!(
                "append failed ({error}) and the ledger could not be put back ({rollback_error})"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn read_tracker(path: &Path) -> io::Result<String> {
    fs::read(path).map(|bytes| decode_utf8_lossy(&bytes))
}

fn resolve_columns(content: &str, data_root: &Path, code_root: &Path) -> Columns {
    let aliases = tracker::load_header_aliases(data_root, code_root);
    for line in content.split('\n') {
        if !line.trim_start().starts_with('|') {
            continue;
        }
        let cells = split_tracker_cells(line);
        let mut mapped = HashMap::new();
        for (index, cell) in cells.iter().enumerate() {
            if let Some(field) = aliases.get(&cell.trim().to_lowercase()) {
                mapped.entry(field.clone()).or_insert(index);
            }
        }
        if ["num", "company", "role", "score", "status"]
            .iter()
            .all(|field| mapped.contains_key(*field))
        {
            return Columns {
                num: mapped["num"],
                date: mapped.get("date").copied(),
                company: mapped["company"],
                role: mapped["role"],
                score: mapped["score"],
                status: mapped["status"],
                pdf: mapped.get("pdf").copied(),
                report: mapped.get("report").copied(),
                notes: mapped.get("notes").copied(),
                url: mapped.get("url").copied(),
                location: mapped.get("location").copied(),
                via: mapped.get("via").copied(),
            };
        }
    }
    let fallback: HashMap<_, _> = FALLBACK_COLUMNS.into_iter().collect();
    Columns {
        num: fallback["num"],
        date: Some(fallback["date"]),
        company: fallback["company"],
        role: fallback["role"],
        score: fallback["score"],
        status: fallback["status"],
        pdf: Some(fallback["pdf"]),
        report: Some(fallback["report"]),
        notes: Some(fallback["notes"]),
        url: None,
        location: None,
        via: None,
    }
}

#[derive(Clone)]
struct Columns {
    num: usize,
    date: Option<usize>,
    company: usize,
    role: usize,
    score: usize,
    status: usize,
    pdf: Option<usize>,
    report: Option<usize>,
    notes: Option<usize>,
    url: Option<usize>,
    location: Option<usize>,
    via: Option<usize>,
}

fn parse_rows(content: &str, columns: &Columns) -> Vec<TrackerRow> {
    let mut rows = Vec::new();
    for (line_index, line) in content.split('\n').enumerate() {
        if !line.trim_start().starts_with('|') {
            continue;
        }
        let cells = split_tracker_cells(line);
        let width = [
            Some(columns.num),
            columns.date,
            Some(columns.company),
            Some(columns.role),
            Some(columns.score),
            Some(columns.status),
            columns.pdf,
            columns.report,
            columns.notes,
            columns.url,
            columns.location,
            columns.via,
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0)
            + if line.trim_end().ends_with('|') { 2 } else { 1 };
        if cells.len() < width {
            continue;
        }
        let Some(num) = cells
            .get(columns.num)
            .and_then(|value| parse_int_prefix(value.trim()))
        else {
            continue;
        };
        let at = |index: Option<usize>| {
            index
                .and_then(|index| cells.get(index))
                .map(|value| value.trim().to_owned())
                .unwrap_or_default()
        };
        let url_cell = at(columns.url);
        rows.push(TrackerRow {
            num,
            line_index,
            date: at(columns.date),
            company: at(Some(columns.company)),
            role: at(Some(columns.role)),
            score: at(Some(columns.score)),
            status: at(Some(columns.status)),
            pdf: at(columns.pdf),
            report: at(columns.report),
            notes: at(columns.notes),
            url: read_tracker_url(&url_cell),
            location: columns.location.map(|_| at(columns.location)),
            via: columns.via.map(|_| at(columns.via)),
        });
    }
    rows
}

fn split_tracker_cells(line: &str) -> Vec<String> {
    if line.contains('\t') && line.split('|').count() <= 3 {
        let opening = match line.find('|') {
            Some(opening) => opening,
            None => return line.split('|').map(str::to_owned).collect(),
        };
        let closing = if line.trim_end().ends_with('|') {
            line.rfind('|').filter(|closing| *closing > opening)
        } else {
            None
        };
        let body = &line[opening + 1..closing.unwrap_or(line.len())];
        let mut parts = vec![line[..opening].to_owned()];
        parts.extend(body.split('\t').map(str::to_owned));
        if let Some(closing) = closing {
            parts.push(line[closing..].to_owned());
        }
        parts
    } else {
        line.split('|').map(str::to_owned).collect()
    }
}

fn rebuild_line(raw: &str, parts: &[String]) -> String {
    if raw.contains('\t') && raw.split('|').count() <= 3 {
        let closing = raw.trim_end().ends_with('|');
        if closing && parts.len() >= 2 {
            format!(
                "{}|{}|{}",
                parts[0],
                parts[1..parts.len() - 1].join("\t"),
                parts.last().cloned().unwrap_or_default()
            )
        } else {
            format!("{}|{}", parts[0], parts[1..].join("\t"))
        }
    } else {
        parts.join("|")
    }
}

fn replace_cell(cell: &mut String, value: &str) {
    let trimmed = cell.trim();
    if !trimmed.is_empty() {
        if let Some(start) = cell.find(trimmed) {
            let end = start + trimmed.len();
            *cell = format!("{}{}{}", &cell[..start], value, &cell[end..]);
        }
    } else if cell.len() >= 2 {
        let split = cell.len() / 2;
        let split = (0..=split)
            .rev()
            .find(|index| cell.is_char_boundary(*index))
            .unwrap_or(0);
        *cell = format!("{}{}{}", &cell[..split], value, &cell[split..]);
    } else {
        *cell = format!(" {value} ");
    }
}

fn tracker_note_cell(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if matches!(character, '|' | '\r' | '\n' | '\t') {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn prepend_note(existing: &str, entry: &str) -> String {
    let existing = existing.trim();
    if existing.is_empty() || matches!(existing, "—" | "-") {
        entry.to_owned()
    } else {
        format!("{entry}; {existing}")
    }
}

fn has_note_entry(notes: &str, entry: &str) -> bool {
    let notes = notes.trim();
    notes == entry
        || notes.starts_with(&format!("{entry}; "))
        || notes.ends_with(&format!("; {entry}"))
        || notes.contains(&format!("; {entry}; "))
}

fn drop_leading_note(notes: &str, entry: &str) -> String {
    let notes = notes.trim();
    if notes == entry {
        String::new()
    } else {
        notes
            .strip_prefix(&format!("{entry}; "))
            .unwrap_or(notes)
            .to_owned()
    }
}

fn row_identity(row: &TrackerRow) -> String {
    let serialized = serde_json::to_vec(&json!([
        ["num", row.num],
        ["date", row.date],
        ["company", row.company],
        ["role", row.role],
        ["score", row.score],
        ["pdf", row.pdf],
        ["report", row.report],
        ["notes", row.notes],
        ["url", row.url],
        ["location", row.location],
        ["via", row.via],
    ]))
    .unwrap_or_default();
    Sha256::digest(serialized)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn read_states(code_root: &Path) -> Vec<StateLabel> {
    let source = fs::read(code_root.join("templates/states.yml"))
        .map(|bytes| decode_utf8_lossy(&bytes))
        .unwrap_or_else(|_| LEGACY_STATES.to_owned());
    let Ok(YamlValue::Mapping(root)) = parse_yaml(&source) else {
        return Vec::new();
    };
    let Some(YamlValue::Sequence(states)) = root.get(YamlValue::String("states".to_owned())) else {
        return Vec::new();
    };
    states
        .iter()
        .filter_map(|state| {
            let label = yaml_string(state, "label")?;
            let id = yaml_string(state, "id").unwrap_or_else(|| label.to_lowercase());
            let aliases = yaml_value(state, "aliases")
                .and_then(YamlValue::as_sequence)
                .into_iter()
                .flatten()
                .filter_map(YamlValue::as_str)
                .map(str::to_owned)
                .collect();
            Some(StateLabel { id, label, aliases })
        })
        .collect()
}

fn yaml_value<'a>(value: &'a YamlValue, key: &str) -> Option<&'a YamlValue> {
    value.as_mapping()?.get(YamlValue::String(key.to_owned()))
}

fn yaml_string(value: &YamlValue, key: &str) -> Option<String> {
    yaml_value(value, key)?.as_str().map(str::to_owned)
}

fn canonical_label(raw: &str, states: &[StateLabel]) -> Option<String> {
    let key = fold_status(raw);
    states
        .iter()
        .find(|state| {
            state.label.to_lowercase() == key
                || state.id.to_lowercase() == key
                || state
                    .aliases
                    .iter()
                    .any(|alias| alias.to_lowercase() == key)
        })
        .map(|state| state.label.clone())
}

fn status_key(raw: &str, states: &[StateLabel]) -> String {
    canonical_label(raw, states).unwrap_or_else(|| raw.trim().to_owned())
}

fn ledger_state(raw: &str, states: &[StateLabel]) -> Option<String> {
    canonical_label(&strip_status_decoration(raw), states)
}

fn fold_status(raw: &str) -> String {
    raw.replace("**", "")
        .nfkc()
        .collect::<String>()
        .trim()
        .to_lowercase()
        .replace('\u{0307}', "")
}

fn strip_status_decoration(raw: &str) -> String {
    let value = raw.replace("**", "");
    let mut value = value.trim().to_owned();
    if is_iso_date_syntax(value.get(..10).unwrap_or_default()) {
        value = value[10..]
            .trim_start_matches(|character: char| {
                character.is_whitespace() || matches!(character, '-' | '–' | '—' | ',' | ':')
            })
            .to_owned();
    }
    if let Some((index, _)) = status_date_range(&value) {
        value.truncate(index);
    }
    value.trim().to_owned()
}

fn status_text_after_date(raw: &str) -> Option<String> {
    let mut value = raw.replace("**", "");
    value = value.trim().to_owned();
    if is_iso_date_syntax(value.get(..10).unwrap_or_default()) {
        value = value[10..]
            .trim_start_matches(|character: char| {
                character.is_whitespace() || matches!(character, '-' | '–' | '—' | ',' | ':')
            })
            .to_owned();
    }
    let (_, end) = status_date_range(&value)?;
    let suffix = value[end..].trim();
    (!suffix.is_empty()).then(|| suffix.to_owned())
}

fn status_date_in_cell(raw: &str) -> Option<String> {
    let value = raw.replace("**", "");
    let value = value.trim();
    if is_iso_date_syntax(value.get(..10).unwrap_or_default()) {
        return Some(value[..10].to_owned());
    }
    let (start, _) = status_date_range(value)?;
    Some(value[start..start + 10].to_owned())
}

fn status_date_range(value: &str) -> Option<(usize, usize)> {
    for (index, _) in value.match_indices(|character: char| character.is_ascii_digit()) {
        let candidate = value.get(index..index + 10)?;
        if !is_iso_date_syntax(candidate) {
            continue;
        }
        let prefix = &value[..index];
        if index != 0
            && !prefix.ends_with([' ', '-', '–', '—', ',', ':', '/', '('])
            && !prefix.ends_with("on ")
        {
            continue;
        }
        let mut end = index + 10;
        if value[end..].starts_with(')') {
            end += 1;
        }
        return Some((index, end));
    }
    None
}

fn is_iso_date_syntax(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..].iter().all(u8::is_ascii_digit)
}

fn local_today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

fn is_real_date(value: &str) -> bool {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

fn parse_int_prefix(value: &str) -> Option<u64> {
    let digits = value.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    value[..digits].parse().ok()
}

fn parse_row_number(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn tracker_row_arg(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if !matches!(value, Value::String(_) | Value::Number(_)) {
        return None;
    }
    let row = js_trim(&js_string(Some(value))).to_owned();
    (!row.is_empty() && row.bytes().all(|byte| byte.is_ascii_digit())).then_some(row)
}

fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Bool(true)) | Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn sole_markdown_link_target(value: &str) -> Option<String> {
    let trimmed = js_trim(value);
    let rest = trimmed.strip_prefix('[')?;
    let label_end = rest.find("](")?;
    if label_end == 0 {
        return None;
    }
    let destination = &rest[label_end + 2..];
    let mut depth = 1usize;
    let mut escape = false;
    let mut end = None;
    for (index, character) in destination.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match character {
            '\\' => escape = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(index);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end?;
    if end + 1 != destination.len() || destination[..end].trim().is_empty() {
        return None;
    }
    Some(
        destination[..end]
            .trim()
            .trim_matches(['<', '>'])
            .to_owned(),
    )
}

pub(crate) fn tracker_lock_directory(file: &Path) -> io::Result<PathBuf> {
    let canonical = fs::canonicalize(file).or_else(|_| {
        let parent = file.parent().unwrap_or_else(|| Path::new("."));
        fs::canonicalize(parent).map(|parent| parent.join(file.file_name().unwrap_or_default()))
    })?;
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let key = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let temp_root = fs::canonicalize(env::temp_dir()).unwrap_or_else(|_| env::temp_dir());
    let fallback = temp_root.join(format!("{TRACKER_LOCK_PREFIX}{key}.lock"));
    let Some(configured) = env::var_os("CAREER_OPS_TRACKER_LOCK") else {
        return Ok(fallback);
    };
    let configured = PathBuf::from(configured);
    if !configured.is_absolute() {
        return Ok(fallback);
    }
    let candidate = lexical_absolute(configured);
    let Some(parent) = candidate.parent() else {
        return Ok(fallback);
    };
    let canonical_parent = if parent.exists() {
        fs::canonicalize(parent)?
    } else {
        lexical_absolute(parent.to_owned())
    };
    if !canonical_parent.starts_with(&temp_root)
        || !candidate
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(TRACKER_LOCK_PREFIX))
    {
        return Ok(fallback);
    }
    Ok(canonical_parent.join(candidate.file_name().unwrap_or_default()))
}

fn lexical_absolute(path: PathBuf) -> PathBuf {
    let path = if path.is_absolute() {
        path
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in path.components() {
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

fn error(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    let mut body = json!({ "error": message });
    if let Some(code) = code {
        body["code"] = Value::String(code.to_owned());
    }
    (status, axum::Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::{StateLabel, canonical_label, read_states, strip_status_decoration};

    #[test]
    fn status_states_load_from_embedded_legacy_template_when_root_has_no_templates() {
        let states = read_states(std::path::Path::new("/missing/career-ops"));
        assert_eq!(
            canonical_label("yanıt verildi", &states).as_deref(),
            Some("Responded")
        );
        assert_eq!(canonical_label("TEKLİF", &states).as_deref(), Some("Offer"));
    }

    #[test]
    fn status_decoration_is_removed_for_transition_history() {
        assert_eq!(
            strip_status_decoration("**Applied** 2026-02-01 via referral"),
            "Applied"
        );
        assert_eq!(strip_status_decoration("2026-02-01 Applied"), "Applied");
    }

    #[test]
    fn state_id_and_label_both_resolve() {
        let states = vec![StateLabel {
            id: "interview".to_owned(),
            label: "Interview".to_owned(),
            aliases: vec!["mülakat".to_owned()],
        }];
        assert_eq!(
            canonical_label("INTERVIEW", &states).as_deref(),
            Some("Interview")
        );
    }
}
