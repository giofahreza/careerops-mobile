use std::{fs, path::Path};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value as JsonValue, json};
use serde_yaml_ng::Value as YamlValue;

use crate::{
    AppState,
    profile::{first_profile_text, parse_yaml, patch_top_level_key, profile_path, serialize_yaml},
    storage::{atomic_write_with_backup, decode_utf8_lossy},
};

const PAGE_FORMATS: [&str; 2] = ["a4", "letter"];
const DEFAULT_PAGE_FORMAT: &str = "letter";
const KEY: &str = "page_format";
const BAD_JSON: &str = "bad json";
const INVALID_EXISTING: &str =
    "config/profile.yml exists but is not valid YAML. Refusing to overwrite it.";
const NON_MAPPING_EXISTING: &str = "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.";
const INVALID_TEMPLATE: &str =
    "config/profile.example.yml could not be read as a profile, so no profile was created.";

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
    let file = profile_path(data_root, state.profile_override.as_deref());
    let setting = read_setting(&file);
    Json(json!({
        "formats": PAGE_FORMATS,
        "default": DEFAULT_PAGE_FORMAT,
        "override": setting,
    }))
    .into_response()
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let payload = match serde_json::from_str::<JsonValue>(&decode_utf8_lossy(&bytes)) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let Some(raw) = payload.get(KEY) else {
        return error(StatusCode::BAD_REQUEST, "page_format is required");
    };
    let chosen = if raw.is_null() {
        None
    } else {
        match normalize_page_format(raw) {
            Some(value) => Some(value),
            None => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "page_format must be one of: a4, letter",
                );
            }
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
    let file = profile_path(data_root, state.profile_override.as_deref());
    if chosen.is_none() && !file.exists() {
        return Json(json!({ "ok": true, "override": null })).into_response();
    }

    let (source, mut base) = if !file.exists() {
        let code_root = state.code_root.as_deref().unwrap_or(data_root);
        let template = match fs::read(code_root.join("config").join("profile.example.yml")) {
            Ok(template) => decode_utf8_lossy(&template),
            Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, INVALID_TEMPLATE),
        };
        let source = first_profile_text(&template);
        let base = match parse_yaml(&source) {
            Ok(YamlValue::Mapping(mapping)) => YamlValue::Mapping(mapping),
            _ => return error(StatusCode::INTERNAL_SERVER_ERROR, INVALID_TEMPLATE),
        };
        (source, base)
    } else {
        let bytes = match fs::read(&file) {
            Ok(bytes) => bytes,
            Err(_) => return error(StatusCode::CONFLICT, INVALID_EXISTING),
        };
        let source = decode_utf8_lossy(&bytes);
        let base = match parse_yaml(&source) {
            Ok(value) => value,
            Err(_) => return error(StatusCode::CONFLICT, INVALID_EXISTING),
        };
        let YamlValue::Mapping(_) = &base else {
            return error(StatusCode::CONFLICT, NON_MAPPING_EXISTING);
        };
        (source, base)
    };

    let YamlValue::Mapping(settings) = &mut base else {
        return error(StatusCode::CONFLICT, NON_MAPPING_EXISTING);
    };
    let key = YamlValue::String(KEY.to_owned());
    if chosen.is_none() && !settings.contains_key(&key) {
        return Json(json!({ "ok": true, "override": null })).into_response();
    }
    match chosen {
        Some(value) => {
            settings.insert(key, YamlValue::String(value.to_owned()));
        }
        None => {
            settings.remove(&key);
        }
    }

    let text = match patch_top_level_key(&source, KEY, chosen, &base) {
        Some(text) => text,
        None => match serialize_yaml(&base) {
            Ok(text) => text,
            Err(serialization_error) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serialization_error.to_string(),
                );
            }
        },
    };
    if let Err(write_error) = atomic_write_with_backup(&file, text.as_bytes()) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, &write_error.to_string());
    }
    Json(json!({ "ok": true, "override": chosen })).into_response()
}

fn read_setting(file: &Path) -> Option<&'static str> {
    let bytes = fs::read(file).ok()?;
    let parsed = parse_yaml(&decode_utf8_lossy(&bytes)).ok()?;
    let YamlValue::Mapping(mapping) = parsed else {
        return None;
    };
    let value = mapping.get(YamlValue::String(KEY.to_owned()))?;
    let raw = value.as_str()?.trim();
    if raw.eq_ignore_ascii_case("auto") {
        return Some("auto");
    }
    normalize_page_format(&JsonValue::String(raw.to_owned()))
}

fn normalize_page_format(value: &JsonValue) -> Option<&'static str> {
    let value = value.as_str()?.trim();
    if value.eq_ignore_ascii_case("a4") {
        Some("a4")
    } else if value.eq_ignore_ascii_case("letter") {
        Some("letter")
    } else {
        None
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
