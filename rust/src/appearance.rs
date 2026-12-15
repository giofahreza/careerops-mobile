use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::AppState;

pub const MAX_FONT_DATA: usize = 4 * 1024 * 1024;
pub const MAX_APPEARANCE_BYTES: usize = 24 * 1024 * 1024;
const MAX_FAMILY_CHARS: usize = 80;
const DAMAGED: &str = "config/ui-appearance.json could not be read. Fix or delete it, then reload.";
static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

const ROLE_IDS: [&str; 5] = ["ui", "heading", "preview", "previewHeading", "code"];

pub async fn get(State(state): State<AppState>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    match current(data_root) {
        Current::Missing => Json(Value::Null).into_response(),
        Current::Damaged => error(StatusCode::INTERNAL_SERVER_ERROR, DAMAGED),
        Current::Value(value) => Json(normalize_appearance(&value)).into_response(),
    }
}

pub async fn put(State(state): State<AppState>, request: Request<Body>) -> Response {
    if declared_length(request.headers()).is_some_and(|length| length > MAX_APPEARANCE_BYTES as u64)
    {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Appearance settings are too large.",
        );
    }

    let bytes = match to_bytes(request.into_body(), MAX_APPEARANCE_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "Expected a JSON object (and not an oversized one).",
            );
        }
    };
    let body: Value = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) if value.is_object() => value,
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "Expected a JSON object (and not an oversized one).",
            );
        }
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
    if matches!(current(data_root), Current::Damaged) {
        return error(StatusCode::CONFLICT, DAMAGED);
    }

    let normalized = normalize_appearance(&body);
    let serialized = match serde_json::to_string_pretty(&normalized) {
        Ok(serialized) => serialized,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not write config/ui-appearance.json.",
            );
        }
    };
    if atomic_write(&appearance_file(data_root), serialized.as_bytes()).is_err() {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not write config/ui-appearance.json.",
        );
    }
    Json(json!({ "ok": true })).into_response()
}

enum Current {
    Missing,
    Damaged,
    Value(Value),
}

fn current(root: &Path) -> Current {
    let file = appearance_file(root);
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Current::Missing,
        Err(_) => return Current::Damaged,
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) if value.is_object() => Current::Value(value),
        _ => Current::Damaged,
    }
}

fn appearance_file(root: &Path) -> PathBuf {
    root.join("config").join("ui-appearance.json")
}

fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn normalize_appearance(raw: &Value) -> Value {
    let mut out = Map::new();
    let mut fonts = Map::new();
    let object = raw.as_object();

    let ui_size = normalized_number(object.and_then(|value| value.get("uiSize")), 80.0, 140.0);
    let preview_size = normalized_number(
        object.and_then(|value| value.get("previewSize")),
        80.0,
        160.0,
    );
    let width = match object
        .and_then(|value| value.get("width"))
        .and_then(Value::as_str)
    {
        Some("small") => "small",
        Some("medium") => "medium",
        Some("full") => "full",
        _ => "small",
    };

    if let Some(raw_fonts) = object
        .and_then(|value| value.get("fonts"))
        .and_then(Value::as_object)
    {
        for id in ROLE_IDS {
            let Some(font) = raw_fonts.get(id).and_then(Value::as_object) else {
                continue;
            };
            let Some(kind) = font.get("kind").and_then(Value::as_str) else {
                continue;
            };
            if kind == "system" {
                let Some(family) = font.get("family").and_then(Value::as_str) else {
                    continue;
                };
                if valid_family(family) {
                    fonts.insert(id.to_owned(), json!({ "kind": "system", "family": family }));
                }
            } else if kind == "upload" {
                let Some(data) = font.get("data").and_then(Value::as_str) else {
                    continue;
                };
                if valid_font_data(data) {
                    fonts.insert(
                        id.to_owned(),
                        json!({
                            "kind": "upload",
                            "family": format!("UserFont-{id}"),
                            "data": data
                        }),
                    );
                }
            }
        }
    }

    out.insert("fonts".into(), Value::Object(fonts));
    out.insert("uiSize".into(), json!(ui_size));
    out.insert("previewSize".into(), json!(preview_size));
    out.insert("width".into(), json!(width));
    Value::Object(out)
}

fn normalized_number(value: Option<&Value>, min: f64, max: f64) -> u64 {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(|value| value.round().clamp(min, max) as u64)
        .unwrap_or(100)
}

fn valid_family(family: &str) -> bool {
    let length = family.chars().count();
    (1..=MAX_FAMILY_CHARS).contains(&length)
        && family.chars().all(|ch| {
            ch.is_alphanumeric()
                || matches!(
                    ch,
                    ' ' | '.' | ',' | '&' | '\'' | '(' | ')' | '+' | '_' | '-'
                )
        })
}

fn valid_font_data(data: &str) -> bool {
    if data.len() > MAX_FONT_DATA {
        return false;
    }
    let Some(rest) = data.strip_prefix("data:") else {
        return false;
    };
    let Some((mime, encoded)) = rest.split_once(";base64,") else {
        return false;
    };
    mime.len() <= 60
        && mime.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'/' | b'.' | b'+' | b'-')
        })
        && !encoded.is_empty()
        && encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
}

fn atomic_write(file: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = file.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path has no parent",
        )
    })?;
    fs::create_dir_all(parent)?;

    let file_name = file.file_name().unwrap_or_default().to_string_lossy();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut last_error = None;
    for _ in 0..8 {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(
            ".{file_name}.{}.{}.{}.tmp",
            std::process::id(),
            timestamp,
            sequence
        ));
        let mut handle = match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(handle) => handle,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        };

        if let Err(error) = handle.write_all(content) {
            drop(handle);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        drop(handle);
        if let Err(error) = fs::rename(&temp, file) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        return Ok(());
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate temp file",
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::{normalize_appearance, valid_family, valid_font_data};
    use serde_json::{Value, json};

    #[test]
    fn normalizes_sizes_widths_and_drops_unknown_fields() {
        let value = normalize_appearance(&json!({
            "uiSize": 9999,
            "previewSize": "large",
            "width": "huge",
            "extra": true
        }));
        assert_eq!(
            value,
            json!({ "fonts": {}, "uiSize": 140, "previewSize": 100, "width": "small" })
        );
        assert_eq!(normalize_appearance(&Value::Null)["width"], "small");
        assert_eq!(normalize_appearance(&json!([1]))["uiSize"], 100);
        assert_eq!(
            normalize_appearance(&json!({ "width": "full" }))["width"],
            "full"
        );
    }

    #[test]
    fn keeps_safe_system_fonts_and_drops_css_injection_attempts() {
        let value = normalize_appearance(&json!({
            "fonts": {
                "ui": { "kind": "system", "family": "Segoe UI" },
                "code": { "kind": "system", "family": "x\"}; body{display:none} /*" },
                "heading": { "kind": "system", "family": "A\\B" },
                "unknown": { "kind": "system", "family": "Arial" }
            }
        }));
        assert_eq!(
            value["fonts"],
            json!({ "ui": { "kind": "system", "family": "Segoe UI" } })
        );
    }

    #[test]
    fn accepts_base64_font_data_urls_and_replaces_the_supplied_family() {
        let data = "data:font/ttf;base64,AAEAAAAKAIAAAwAgT1MvMg==";
        let value = normalize_appearance(&json!({
            "fonts": {
                "ui": { "kind": "upload", "family": "Evil", "data": data },
                "code": { "kind": "upload", "family": "x", "data": "url(javascript:alert(1))" },
                "preview": { "kind": "upload", "family": "x", "data": "data:font/ttf;base64,AA);}body{x:y" }
            }
        }));
        assert_eq!(
            value["fonts"],
            json!({ "ui": { "kind": "upload", "family": "UserFont-ui", "data": data } })
        );
        assert!(valid_family("日本語 Sans"));
        assert!(!valid_family("font; color:red"));
        assert!(valid_font_data(data));
    }
}
