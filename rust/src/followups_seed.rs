use std::{collections::HashSet, env, fs, io::ErrorKind, time::Duration};

use axum::{
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{Days, Local};
use serde_json::{Value, json};

use crate::{
    AppState,
    followups::{
        cadence_from_profile, has_seeded_activity, load_state_aliases, normalize_status,
        parse_applied_date_for_seed, parse_date, read_profile_best_effort,
    },
    followups_log::{
        FollowupsLockError, followups_file, followups_lock_directory, js_string, js_trim,
        read_object, with_followups_lock_timeout,
    },
    profile::profile_path,
    storage::{atomic_write, decode_utf8_lossy},
    tracker,
};

const FOLLOWUPS_HEADER: &str = "# Follow-ups\n\n| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|";
const DEFAULT_LOCK_WAIT_MS: f64 = 10_000.0;
const MAX_LOCK_WAIT_MS: f64 = 25_000.0;

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(raw_app_num) = tracker_row_arg(body.get("n")) else {
        return error(
            StatusCode::BAD_REQUEST,
            "n must be a tracker row number",
            None,
        );
    };
    let app_num = match parse_cli_app_num(&raw_app_num) {
        Ok(app_num) => app_num,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message, Some("USAGE")),
    };

    seed_application(&state, app_num, None, None).await
}

/// Seed the first follow-up after the status writer commits an Applied
/// transition. This runs outside the tracker lock and dates the pin from the
/// observed transition, after any explicit Applied date in the notes.
pub(crate) async fn seed_after_status(
    state: &AppState,
    app_num: u64,
    authored_notes: &str,
    status_change_date: String,
) -> Value {
    let response = seed_application(
        state,
        app_num,
        Some(status_change_date),
        Some(authored_notes),
    )
    .await;
    let status = response.status();
    let Ok(bytes) = to_bytes(response.into_body(), usize::MAX).await else {
        return json!({"seeded": false, "reason": "error"});
    };
    let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    if status.is_success() {
        value
    } else {
        json!({"seeded": false, "reason": "error"})
    }
}

async fn seed_application(
    state: &AppState,
    app_num: u64,
    status_change_date: Option<String>,
    authored_notes: Option<&str>,
) -> Response {
    let raw_app_num = app_num.to_string();

    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
            None,
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let profile_file = profile_path(data_root, state.profile_override.as_deref());
    let profile = read_profile_best_effort(&profile_file);
    let (cadence, enabled) = cadence_from_profile(profile.as_ref());
    if !enabled {
        return axum::Json(json!({
            "seeded": false,
            "appNum": app_num,
            "pin": Value::Null,
            "nextDate": Value::Null,
            "reason": "disabled",
        }))
        .into_response();
    }

    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let tracker_text = match fs::read(&tracker_file) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(read_error) if read_error.kind() == ErrorKind::NotFound => {
            return error(
                StatusCode::NOT_FOUND,
                &format!("Tracker not found at {}", tracker_file.display()),
                Some("ROW_NOT_FOUND"),
            );
        }
        Err(read_error) => {
            return io_error_response(&read_error);
        }
    };
    let applications = tracker::parse_applications(&tracker_text, data_root, code_root);
    let app_num_i64 = match i64::try_from(app_num) {
        Ok(value) => value,
        Err(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("Invalid appNum: {raw_app_num}"),
                Some("USAGE"),
            );
        }
    };
    let Some(application) = applications
        .iter()
        .find(|application| application.n.parse::<i64>().ok() == Some(app_num_i64))
    else {
        return error(
            StatusCode::NOT_FOUND,
            &format!(
                "Application #{app_num} not found in {}",
                tracker_file.display()
            ),
            Some("ROW_NOT_FOUND"),
        );
    };

    let aliases = load_state_aliases(code_root);
    if normalize_status(&application.status, &aliases) != "applied" {
        return error(
            StatusCode::BAD_REQUEST,
            &format!(
                "Application #{app_num} is not Applied (status: \"{}\"); use --force to seed anyway",
                application.status.trim()
            ),
            Some("NOT_APPLIED"),
        );
    }

    let seed_notes = authored_notes.unwrap_or(&application.notes);
    let (applied_date, app_date_source) = if let Some(notes_date) =
        parse_applied_date_for_seed(seed_notes)
    {
        if parse_date(&notes_date).is_none() {
            return error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "Application #{app_num} notes carry an impossible \"Applied {notes_date}\" date; fix the notes or pass --date"
                ),
                Some("INVALID_DATE"),
            );
        }
        (notes_date, "notes")
    } else if let Some(status_date) = status_change_date.as_deref().and_then(parse_date) {
        (status_date.format("%Y-%m-%d").to_string(), "status-change")
    } else if let Some(date) = parse_date(application.date.trim()) {
        (date.format("%Y-%m-%d").to_string(), "evaluation-date")
    } else {
        (Local::now().format("%Y-%m-%d").to_string(), "today")
    };
    let Some(next_date) = parse_date(&applied_date)
        .and_then(|date| date.checked_add_days(Days::new(cadence.applied_first)))
        .map(|date| date.format("%Y-%m-%d").to_string())
    else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "application date plus cadence is outside the supported calendar range",
            Some("ERROR"),
        );
    };
    let set_date = Local::now().format("%Y-%m-%d").to_string();
    let pin = format!("- next #{app_num} {next_date} (set {set_date})");
    let seeded_result = json!({
        "seeded": true,
        "appNum": app_num,
        "pin": pin,
        "nextDate": next_date,
        "appliedDate": applied_date,
        "appDateSource": app_date_source,
        "setDate": set_date,
    });
    let live: HashSet<i64> = applications
        .iter()
        .filter_map(|application| application.n.parse::<i64>().ok())
        .collect();
    let file = match followups_file(state) {
        Ok(file) => file,
        Err(response) => return response,
    };
    let timeout = lock_wait_timeout();

    let write = with_followups_lock_timeout(&file, timeout, || {
        let existing = match fs::read(&file) {
            Ok(bytes) => Some(decode_utf8_lossy(&bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if existing
            .as_deref()
            .is_some_and(|content| has_seeded_activity(content, app_num_i64, &live))
        {
            return Ok(json!({
                "seeded": false,
                "appNum": app_num,
                "pin": Value::Null,
                "nextDate": next_date,
                "appliedDate": applied_date,
                "appDateSource": app_date_source,
                "setDate": set_date,
                "reason": "already-seeded",
            }));
        }
        let parent = file.parent().ok_or_else(|| {
            std::io::Error::new(
                ErrorKind::InvalidInput,
                "follow-ups path has no parent directory",
            )
        })?;
        fs::create_dir_all(parent)?;
        let output = append_pin(existing.as_deref(), &pin);
        atomic_write(&file, output.as_bytes())?;
        Ok(seeded_result)
    })
    .await;

    match write {
        Ok(Ok(result)) => axum::Json(result).into_response(),
        Ok(Err(write_error)) => io_error_response(&write_error),
        Err(FollowupsLockError::Busy) => lock_timeout_response(&file),
        Err(FollowupsLockError::Io(lock_error)) => io_error_response(&lock_error),
    }
}

fn tracker_row_arg(value: Option<&Value>) -> Option<String> {
    let value = value?;
    let value = match value {
        Value::String(value) => value.clone(),
        Value::Number(_) => js_string(Some(value)),
        _ => return None,
    };
    let trimmed = js_trim(&value);
    (!trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| trimmed.to_owned())
}

fn parse_cli_app_num(raw: &str) -> Result<u64, String> {
    let number = raw.parse::<f64>().ok();
    let Some(number) = number.filter(|number| number.is_finite() && *number > 0.0) else {
        return Err(format!("Invalid appNum: {raw}"));
    };
    let canonical = if number < 1e21 {
        format!("{number:.0}")
    } else {
        number.to_string()
    };
    if canonical != raw.trim() {
        return Err(format!("Invalid appNum: {raw}"));
    }
    let Some(app_num) = raw.parse::<u64>().ok() else {
        return Err(format!("Invalid appNum: {raw}"));
    };
    Ok(app_num)
}

fn append_pin(existing: Option<&str>, pin: &str) -> String {
    let Some(existing) = existing else {
        return format!("{FOLLOWUPS_HEADER}\n{pin}\n");
    };
    let eol = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut output = existing.to_owned();
    if !output.ends_with('\n') {
        output.push_str(eol);
    }
    output.push_str(pin);
    output.push_str(eol);
    output
}

fn lock_wait_timeout() -> Duration {
    let requested = env::var("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_LOCK_WAIT_MS)
        .min(MAX_LOCK_WAIT_MS);
    Duration::from_secs_f64(requested / 1_000.0)
}

fn lock_timeout_response(file: &std::path::Path) -> Response {
    let lock_dir = followups_lock_directory(file)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<follow-ups lock>".to_owned());
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        &format!("Timed out waiting for follow-ups lock at {lock_dir}"),
        Some("LOCK_TIMEOUT"),
    )
}

fn error(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    let mut body = json!({"error":message});
    if let Some(code) = code {
        body["code"] = json!(code);
    }
    (status, axum::Json(body)).into_response()
}

fn io_error_response(io_error: &std::io::Error) -> Response {
    let code = node_io_error_code(io_error);
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &io_error.to_string(),
        Some(&code),
    )
}

fn node_io_error_code(io_error: &std::io::Error) -> String {
    #[cfg(unix)]
    if let Some(code) = match io_error.raw_os_error() {
        Some(2) => Some("ENOENT"),
        Some(5) | Some(13) => Some("EACCES"),
        Some(17) => Some("EEXIST"),
        Some(20) => Some("ENOTDIR"),
        Some(21) => Some("EISDIR"),
        Some(22) => Some("EINVAL"),
        Some(28) => Some("ENOSPC"),
        Some(30) => Some("EROFS"),
        Some(36) => Some("ENAMETOOLONG"),
        _ => None,
    } {
        return code.to_owned();
    }
    match io_error.kind() {
        ErrorKind::NotFound => "ENOENT".to_owned(),
        ErrorKind::PermissionDenied => "EACCES".to_owned(),
        ErrorKind::AlreadyExists => "EEXIST".to_owned(),
        ErrorKind::InvalidInput => "EINVAL".to_owned(),
        _ => "ERROR".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use axum::{body::to_bytes, http::StatusCode};
    use serde_json::Value;

    use super::{FOLLOWUPS_HEADER, append_pin, lock_wait_timeout, parse_cli_app_num};
    use crate::followups_log::{
        FollowupsLockError, followups_lock_directory, with_followups_lock_timeout,
    };

    #[test]
    fn ac_075_cli_numbers_require_positive_canonical_decimal_values() {
        assert_eq!(parse_cli_app_num("1"), Ok(1));
        assert_eq!(
            parse_cli_app_num("9007199254740992"),
            Ok(9_007_199_254_740_992)
        );
        assert_eq!(parse_cli_app_num("0"), Err("Invalid appNum: 0".to_owned()));
        assert_eq!(
            parse_cli_app_num("0007"),
            Err("Invalid appNum: 0007".to_owned())
        );
        assert_eq!(
            parse_cli_app_num("9007199254740993"),
            Err("Invalid appNum: 9007199254740993".to_owned())
        );
    }

    #[test]
    fn ac_076_appends_canonical_header_and_keeps_existing_eol_style() {
        assert_eq!(
            append_pin(None, "- next #1 2030-01-08 (set 2030-01-01)"),
            format!("{FOLLOWUPS_HEADER}\n- next #1 2030-01-08 (set 2030-01-01)\n")
        );
        assert_eq!(
            append_pin(
                Some("existing\r\n"),
                "- next #1 2030-01-08 (set 2030-01-01)"
            ),
            "existing\r\n- next #1 2030-01-08 (set 2030-01-01)\r\n"
        );
    }

    #[tokio::test]
    async fn ac_080_seed_lock_timeout_maps_to_service_unavailable() {
        let base = std::env::temp_dir().join(format!(
            "career-ops-seed-lock-test-{}-{}",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        fs::create_dir_all(&base).unwrap();
        let file = base.join("follow-ups.md");
        let lock_dir = followups_lock_directory(&file).unwrap();
        fs::create_dir_all(&lock_dir).unwrap();
        let result = with_followups_lock_timeout(&file, Duration::from_millis(1), || ()).await;
        assert!(matches!(result, Err(FollowupsLockError::Busy)));
        let response = super::lock_timeout_response(&file);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], "LOCK_TIMEOUT");
        let _ = fs::remove_dir_all(lock_dir);
        let _ = fs::remove_dir_all(base);
        assert!(lock_wait_timeout() <= Duration::from_secs(25));
    }
}
