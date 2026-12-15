use std::{fs, path::PathBuf};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{AppState, followups_log};

const GATE_REASONS: [&str; 3] = ["dealbreaker", "agency_confirmation", "needs_confirmation"];

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match followups_log::read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };

    let raw_id = body
        .get("id")
        .filter(|value| !value.is_null())
        .map_or_else(String::new, |value| followups_log::js_string(Some(value)));
    let safe_id = raw_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        .collect::<String>();
    if safe_id.is_empty() {
        return error(StatusCode::BAD_REQUEST, "id required");
    }

    let status = match body.get("status") {
        None => None,
        Some(Value::String(value)) if matches!(value.as_str(), "done" | "gated") => {
            Some(value.as_str())
        }
        Some(_) => return error(StatusCode::BAD_REQUEST, "invalid status"),
    };

    let gate = if status == Some("gated") {
        match validate_gate(&body) {
            Some(gate) => Some(gate),
            None => return error(StatusCode::BAD_REQUEST, "invalid evaluation stop"),
        }
    } else {
        None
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
    let directory = data_root.join(".career-ops-web/runs");
    if fs::create_dir_all(&directory).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "mkdir failed");
    }

    let steps = render_steps(body.get("steps"));
    let verdict = render_verdict(body.get("result"));
    let title = if truthy(body.get("title")) {
        js_interpolation(body.get("title"))
    } else {
        js_interpolation(body.get("id"))
    };
    let page = if truthy(body.get("page")) {
        js_interpolation(body.get("page"))
    } else {
        "-".to_owned()
    };
    let input = if truthy(body.get("input")) {
        js_interpolation(body.get("input"))
    } else {
        "-".to_owned()
    };
    let status_line = status.map_or_else(String::new, |status| format!("- status: {status}\n"));
    let gate_section = gate.as_ref().map_or_else(String::new, |gate| {
        format!(
            "\n## Evaluation stop\n- reason: {}\n- confirmation required: {}\n\n{}\n",
            gate.reason,
            if gate.confirmation_required {
                "yes"
            } else {
                "no"
            },
            gate.message
        )
    });
    let output = if truthy(body.get("output")) {
        js_interpolation(body.get("output"))
    } else {
        String::new()
    };
    let markdown = format!(
        "# Web run · {title}\n\n- id: {}\n- page: {page}\n- input: {input}\n{status_line}- verdict: {verdict}\n{gate_section}\n## Steps\n{steps}\n\n## Output\n{output}\n",
        js_interpolation(body.get("id")),
    );
    let file = run_file(&directory, &safe_id);
    if fs::write(file, markdown).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "write failed");
    }
    Json(json!({"ok": true})).into_response()
}

struct EvaluationGate {
    reason: String,
    message: String,
    confirmation_required: bool,
}

fn validate_gate(body: &Map<String, Value>) -> Option<EvaluationGate> {
    let gate = body.get("gate")?.as_object()?;
    let reason = gate.get("reason")?.as_str()?;
    if !GATE_REASONS.contains(&reason) {
        return None;
    }
    let message = gate.get("message")?.as_str()?.trim();
    if message.is_empty() || message.encode_utf16().count() > 1200 {
        return None;
    }
    let confirmation_required = gate.get("confirmationRequired")?.as_bool()?;
    if body
        .get("result")
        .and_then(Value::as_object)
        .and_then(|result| result.get("score"))
        .is_some_and(|score| !score.is_null())
    {
        return None;
    }
    Some(EvaluationGate {
        reason: reason.to_owned(),
        message: message.to_owned(),
        confirmation_required,
    })
}

fn render_steps(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_array)
        .map(|steps| {
            steps
                .iter()
                .map(|step| {
                    let object = step.as_object();
                    let kind = object
                        .and_then(|step| step.get("kind"))
                        .and_then(Value::as_str);
                    let label = object.and_then(|step| step.get("label"));
                    if kind == Some("tool") {
                        format!("- 🔧 {}", js_interpolation(label))
                    } else if label.is_none_or(Value::is_null) {
                        String::new()
                    } else {
                        js_interpolation(label)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn render_verdict(value: Option<&Value>) -> String {
    let result = value.and_then(Value::as_object);
    let Some(score) = result
        .and_then(|result| result.get("score"))
        .filter(|score| !score.is_null())
    else {
        return "—".to_owned();
    };
    let summary = result.and_then(|result| result.get("summary"));
    let summary = if truthy(summary) {
        js_interpolation(summary)
    } else {
        String::new()
    };
    format!("{}/5 — {summary}", js_interpolation(Some(score)))
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn js_interpolation(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(value) => followups_log::js_string(Some(value)),
    }
}

fn run_file(directory: &std::path::Path, safe_id: &str) -> PathBuf {
    directory.join(format!("{safe_id}.md"))
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
