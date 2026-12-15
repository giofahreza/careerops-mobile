use std::fs;

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map as JsonMap, Value as JsonValue, json};
use serde_yaml_ng::{Mapping, Value as YamlValue};
use sha2::{Digest, Sha256};

use crate::{
    AppState,
    profile::{first_profile_text, parse_yaml, patch_profile_text, profile_path, serialize_yaml},
    storage::{atomic_write_with_backup, decode_utf8_lossy, resolve_user_file_write_target},
};

const CADENCE_KEYS: [&str; 6] = [
    "applied_first_days",
    "applied_subsequent_days",
    "applied_max_followups",
    "responded_initial_days",
    "responded_subsequent_days",
    "interview_thankyou_days",
];

// These values are DEFAULT_CADENCE in followup-cadence.mjs. They are static
// core defaults, so the Rust server can expose the same values without
// launching the retired Node runtime.
const DEFAULT_CADENCE: [(&str, u64); 6] = [
    ("applied_first_days", 7),
    ("applied_subsequent_days", 7),
    ("applied_max_followups", 2),
    ("responded_initial_days", 1),
    ("responded_subsequent_days", 3),
    ("interview_thankyou_days", 1),
];

const ABSENT_REVISION: &str = "absent";
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const BAD_JSON: &str = "bad json";
const PROFILE_UNREADABLE: &str = "config/profile.yml could not be read.";
const PROFILE_INVALID_YAML: &str = "config/profile.yml could not be read as YAML.";
const PROFILE_NOT_MAPPING: &str =
    "config/profile.yml must contain named settings, not a list or single value.";
const EXISTING_INVALID: &str =
    "config/profile.yml exists but could not be read as YAML — refusing to overwrite it.";
const EXISTING_NOT_MAPPING: &str = "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.";
const STALE_REVISION: &str =
    "These cadence settings changed in another tab. The saved values were kept.";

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
    let mut revision = ABSENT_REVISION.to_owned();
    let mut overrides = JsonMap::new();
    let mut enabled = true;

    match fs::read(&file) {
        Ok(bytes) => {
            let source = decode_utf8_lossy(&bytes);
            revision = text_revision(&source);
            let profile = match parse_yaml(&source) {
                Ok(YamlValue::Mapping(mapping)) => YamlValue::Mapping(mapping),
                Ok(_) => return error(StatusCode::CONFLICT, PROFILE_NOT_MAPPING),
                Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, PROFILE_INVALID_YAML),
            };
            enabled = !mapping_get(&profile, "follow_ups")
                .and_then(|section| mapping_get(section, "enabled"))
                .is_some_and(|value| matches!(value, YamlValue::Bool(false)));

            if let Some(cadence) = mapping_get(&profile, "followup_cadence") {
                for key in CADENCE_KEYS {
                    if let Some(number) = mapping_get(cadence, key).and_then(whole_cadence_number) {
                        overrides.insert(key.to_owned(), JsonValue::from(number));
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, PROFILE_UNREADABLE),
    }

    let defaults = defaults_json();
    let mut effective = defaults.as_object().cloned().unwrap_or_else(JsonMap::new);
    effective.extend(overrides.clone());
    Json(json!({
        "defaults": defaults,
        "defaultsAvailable": true,
        "overrides": overrides,
        "effective": effective,
        "enabled": enabled,
        "revision": revision,
    }))
    .into_response()
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let body = match serde_json::from_str::<JsonValue>(&decode_utf8_lossy(&bytes)) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };

    let mut cadence = Vec::new();
    for key in CADENCE_KEYS {
        let Some(raw) = body.get(key) else {
            continue;
        };
        if raw.is_null() {
            continue;
        }
        let Some(value) = whole_json_cadence_number(raw) else {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("{key} must be a non-negative integer"),
            );
        };
        cadence.push((key, value));
    }

    let enabled = match body.get("enabled") {
        None => None,
        Some(JsonValue::Bool(value)) => Some(*value),
        Some(_) => {
            return error(StatusCode::BAD_REQUEST, "enabled must be true or false");
        }
    };
    if cadence.is_empty() && enabled.is_none() {
        return error(StatusCode::BAD_REQUEST, "nothing to write");
    }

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
    let (source, mut base, current_revision) = match fs::read(&file) {
        Ok(bytes) => {
            let source = decode_utf8_lossy(&bytes);
            let revision = text_revision(&source);
            let parsed = match parse_yaml(&source) {
                Ok(value) => value,
                Err(_) => return error(StatusCode::CONFLICT, EXISTING_INVALID),
            };
            let YamlValue::Mapping(_) = parsed else {
                return error(StatusCode::CONFLICT, EXISTING_NOT_MAPPING);
            };
            (source, parsed, revision)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let code_root = state.code_root.as_deref().unwrap_or(data_root);
            let template = fs::read(code_root.join("config").join("profile.example.yml"))
                .ok()
                .map(|bytes| decode_utf8_lossy(&bytes));
            let mut source = String::new();
            let mut base = empty_mapping();
            if let Some(template) = template {
                source = first_profile_text(&template);
                match parse_yaml(&source) {
                    Ok(YamlValue::Mapping(mapping)) => base = YamlValue::Mapping(mapping),
                    Ok(_) => base = empty_mapping(),
                    Err(_) => {
                        // The legacy route catches a missing or unusable seed and
                        // continues from an empty profile rather than blocking save.
                        source.clear();
                    }
                }
            }
            (source, base, ABSENT_REVISION.to_owned())
        }
        Err(_) => return error(StatusCode::CONFLICT, EXISTING_INVALID),
    };

    if let Some(JsonValue::String(expected)) = body.get("revision")
        && expected != &current_revision
    {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": STALE_REVISION, "revision": current_revision})),
        )
            .into_response();
    }

    let YamlValue::Mapping(ref mut settings) = base else {
        return error(StatusCode::CONFLICT, EXISTING_NOT_MAPPING);
    };
    let mut patch_sections = Mapping::new();

    if !cadence.is_empty() {
        let key = yaml_string("followup_cadence");
        let mut section = match settings.get(&key) {
            Some(YamlValue::Mapping(mapping)) => mapping.clone(),
            _ => Mapping::new(),
        };
        let mut section_patch = Mapping::new();
        for (field, value) in cadence {
            let value = YamlValue::Number(value.into());
            section.insert(yaml_string(field), value.clone());
            section_patch.insert(yaml_string(field), value);
        }
        settings.insert(key.clone(), YamlValue::Mapping(section));
        patch_sections.insert(key, YamlValue::Mapping(section_patch));
    }

    if let Some(enabled) = enabled {
        let key = yaml_string("follow_ups");
        let mut section = match settings.get(&key) {
            Some(YamlValue::Mapping(mapping)) => mapping.clone(),
            _ => Mapping::new(),
        };
        section.insert(yaml_string("enabled"), YamlValue::Bool(enabled));
        let mut section_patch = Mapping::new();
        section_patch.insert(yaml_string("enabled"), YamlValue::Bool(enabled));
        settings.insert(key.clone(), YamlValue::Mapping(section));
        patch_sections.insert(key, YamlValue::Mapping(section_patch));
    }

    let expected = base;
    let patch = YamlValue::Mapping(patch_sections);
    let text = match patch_profile_text(&source, &patch, &expected)
        .or_else(|| serialize_yaml(&expected).ok())
    {
        Some(text) => text,
        None => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not serialize profile",
            );
        }
    };
    let write_target = match resolve_user_file_write_target(&file) {
        Ok(path) => path,
        Err(write_error) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, &write_error.to_string());
        }
    };
    if let Err(write_error) = atomic_write_with_backup(&write_target, text.as_bytes()) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, &write_error.to_string());
    }

    let YamlValue::Mapping(result) = &expected else {
        unreachable!("merged cadence profile remains a mapping");
    };
    let mut response = JsonMap::new();
    response.insert("ok".to_owned(), JsonValue::Bool(true));
    response.insert(
        "revision".to_owned(),
        JsonValue::String(text_revision(&text)),
    );
    if let Some(value) = result.get(yaml_string("followup_cadence")) {
        response.insert("followup_cadence".to_owned(), yaml_to_json(value));
    }
    if let Some(value) = result.get(yaml_string("follow_ups")) {
        response.insert("follow_ups".to_owned(), yaml_to_json(value));
    }
    Json(JsonValue::Object(response)).into_response()
}

fn defaults_json() -> JsonValue {
    let mut defaults = JsonMap::new();
    for (key, value) in DEFAULT_CADENCE {
        defaults.insert(key.to_owned(), JsonValue::from(value));
    }
    JsonValue::Object(defaults)
}

fn text_revision(source: &str) -> String {
    let digest = Sha256::digest(source.as_bytes());
    format!("{digest:x}")[..16].to_owned()
}

fn whole_json_cadence_number(value: &JsonValue) -> Option<u64> {
    match value {
        JsonValue::Number(number) => {
            if let Some(value) = number.as_u64() {
                return (value <= MAX_SAFE_INTEGER).then_some(value);
            }
            let value = number.as_f64()?;
            (value.is_finite()
                && value >= 0.0
                && value.fract() == 0.0
                && value <= MAX_SAFE_INTEGER as f64)
                .then_some(value as u64)
        }
        JsonValue::String(value) => parse_whole_number_string(value),
        _ => None,
    }
}

fn whole_cadence_number(value: &YamlValue) -> Option<u64> {
    match value {
        YamlValue::Number(number) => {
            if let Some(value) = number.as_u64() {
                return (value <= MAX_SAFE_INTEGER).then_some(value);
            }
            if let Some(value) = number.as_i64() {
                return (value >= 0 && value as u64 <= MAX_SAFE_INTEGER).then_some(value as u64);
            }
            let value = number.as_f64()?;
            (value.is_finite()
                && value >= 0.0
                && value.fract() == 0.0
                && value <= MAX_SAFE_INTEGER as f64)
                .then_some(value as u64)
        }
        YamlValue::String(value) => parse_whole_number_string(value),
        _ => None,
    }
}

fn parse_whole_number_string(value: &str) -> Option<u64> {
    let value =
        value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}');
    let digits = value.strip_prefix('+').unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number = digits.parse::<u64>().ok()?;
    (number <= MAX_SAFE_INTEGER).then_some(number)
}

fn mapping_get<'a>(value: &'a YamlValue, key: &str) -> Option<&'a YamlValue> {
    let YamlValue::Mapping(mapping) = value else {
        return None;
    };
    mapping.get(yaml_string(key))
}

fn yaml_string(value: &str) -> YamlValue {
    YamlValue::String(value.to_owned())
}

fn empty_mapping() -> YamlValue {
    YamlValue::Mapping(Mapping::new())
}

fn yaml_to_json(value: &YamlValue) -> JsonValue {
    serde_json::to_value(value).unwrap_or(JsonValue::Null)
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
