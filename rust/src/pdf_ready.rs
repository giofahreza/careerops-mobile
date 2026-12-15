use axum::{
    Json,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    followups_log::{self, js_string, js_trim},
    status, tracker,
};

pub async fn post(State(state): State<AppState>, request: Request<axum::body::Body>) -> Response {
    let body = match followups_log::read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(report_num) = report_number(body.get("report")) else {
        return error(
            StatusCode::BAD_REQUEST,
            "report must be a report number",
            None,
        );
    };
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
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);

    match status::mark_pdf_ready_for_report(&tracker_file, data_root, code_root, report_num).await {
        Ok(result) => Json(json!({
            "changed": result.changed,
            "num": result.num,
            "company": result.company,
            "role": result.role,
            "reportNum": result.report_num,
            "tracker": result.tracker,
        }))
        .into_response(),
        Err(failure) => error(failure.status, &failure.message, Some(failure.code)),
    }
}

fn report_number(value: Option<&Value>) -> Option<u64> {
    if !matches!(value?, Value::String(_) | Value::Number(_)) {
        return None;
    }
    let value = js_trim(&js_string(value)).to_owned();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn error(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    let mut body = Map::new();
    body.insert("error".to_owned(), Value::String(message.to_owned()));
    if let Some(code) = code {
        body.insert("code".to_owned(), Value::String(code.to_owned()));
    }
    (status, Json(Value::Object(body))).into_response()
}
