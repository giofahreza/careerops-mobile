use std::{fs, io, path::Path};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{
    AppState,
    storage::{
        atomic_write, atomic_write_with_backup, decode_utf8_lossy, resolve_user_file_write_target,
    },
};

const MAX_CV_BYTES: usize = 200_000;
const BAD_JSON: &str = "bad json";
const CV_CONFLICT: &str = "cv.md changed somewhere else. Your text is still in this tab.";

pub async fn get(State(state): State<AppState>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    match read_cv(&data_root.join("cv.md")) {
        Ok((content, exists)) => {
            Json(json!({ "content": content, "exists": exists })).into_response()
        }
        Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "Couldn't read cv.md."),
    }
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let body = match serde_json::from_str::<Value>(&decode_utf8_lossy(&bytes)) {
        Ok(Value::Object(body)) => Value::Object(body),
        _ => return api_error(StatusCode::BAD_REQUEST, BAD_JSON),
    };

    let Some(data_root) = state.data_root.as_deref() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let target = match resolve_user_file_write_target(&data_root.join("cv.md")) {
        Ok(target) => target,
        Err(_) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "write failed"),
    };
    let (disk_content, disk_exists) = match read_cv(&target) {
        Ok(disk) => disk,
        Err(_) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "write failed"),
    };

    let Some(content) = body.get("content").and_then(Value::as_str) else {
        return api_error(StatusCode::BAD_REQUEST, "content required");
    };
    if content.len() > MAX_CV_BYTES {
        return api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "CV is too large (over 200KB)",
        );
    }

    let Some(expected) = body.get("expected").and_then(Value::as_object) else {
        return api_error(StatusCode::CONFLICT, CV_CONFLICT);
    };
    let expected_matches = expected
        .get("content")
        .and_then(Value::as_str)
        .zip(expected.get("exists").and_then(Value::as_bool))
        .is_some_and(|(expected_content, expected_exists)| {
            expected_exists == disk_exists && (!disk_exists || expected_content == disk_content)
        });
    if !expected_matches {
        return api_error(StatusCode::CONFLICT, CV_CONFLICT);
    }

    let backup = body.get("backup") != Some(&Value::Bool(false));
    let write = if backup {
        atomic_write_with_backup(&target, content.as_bytes())
    } else {
        atomic_write(&target, content.as_bytes()).map(|()| false)
    };
    match write {
        Ok(backed_up) => Json(json!({ "ok": true, "backedUp": backed_up })).into_response(),
        Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "write failed"),
    }
}

fn read_cv(file: &Path) -> io::Result<(String, bool)> {
    match fs::read(file) {
        Ok(bytes) => Ok((decode_utf8_lossy(&bytes), true)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((String::new(), false)),
        Err(error) => Err(error),
    }
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
