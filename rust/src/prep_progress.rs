use std::{
    fs,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderValue, Request, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    storage::{atomic_write, decode_utf8_lossy},
};

const MAX_TICK_KEYS: usize = 5_000;
const MAX_TASK_COMPANIES: usize = 500;
const MAX_TASKS_PER_COMPANY: usize = 200;
const MAX_TASK_ID_UTF16: usize = 40;
const MAX_TASK_TEXT_UTF16: usize = 300;
const DAMAGED: &str = "data/prep-progress.json could not be read. Fix or delete it, then reload.";
const INVALID_BODY: &str = "Expected a JSON object.";
const LONG_TASK: &str = "A task is longer than 300 characters. Shorten it.";
const WRITE_ERROR: &str = "Could not write data/prep-progress.json.";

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

    let file = progress_file(data_root);
    let value = match fs::read(&file) {
        Ok(bytes) => match parse_json_preserving_surrogates(&decode_utf8_lossy(&bytes)) {
            Ok((value, markers)) => {
                let normalized = normalize_progress(&value);
                let serialized = match serialize_json_with_surrogates(&normalized, &markers, false)
                {
                    Ok(serialized) => serialized,
                    Err(()) => return error(StatusCode::INTERNAL_SERVER_ERROR, DAMAGED),
                };
                return json_response(serialized);
            }
            Err(()) => return error(StatusCode::INTERNAL_SERVER_ERROR, DAMAGED),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, DAMAGED),
    };

    Json(normalize_progress(&value)).into_response()
}

pub async fn put(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, INVALID_BODY),
    };
    let (body, markers) = match parse_json_preserving_surrogates(&decode_utf8_lossy(&bytes)) {
        Ok((value, markers)) if value.is_object() => (value, markers),
        _ => return error(StatusCode::BAD_REQUEST, INVALID_BODY),
    };
    if has_oversized_task(&body) {
        return error(StatusCode::BAD_REQUEST, LONG_TASK);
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

    let normalized = normalize_progress(&body);
    let serialized = match serialize_json_with_surrogates(&normalized, &markers, true) {
        Ok(serialized) => serialized,
        Err(()) => return error(StatusCode::INTERNAL_SERVER_ERROR, WRITE_ERROR),
    };
    if atomic_write(&progress_file(data_root), &serialized).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, WRITE_ERROR);
    }
    Json(json!({ "ok": true })).into_response()
}

fn progress_file(data_root: &Path) -> PathBuf {
    data_root.join("data").join("prep-progress.json")
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn json_response(body: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(body));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

#[derive(Clone, Default)]
pub(crate) struct SurrogateMarkers {
    by_code_unit: std::collections::HashMap<u16, char>,
    by_marker: std::collections::HashMap<char, u16>,
}

impl SurrogateMarkers {
    pub(crate) fn reserved_markers(&self) -> std::collections::HashSet<char> {
        self.by_marker.keys().copied().collect()
    }

    pub(crate) fn extend(&mut self, other: Self) {
        for (marker, code_unit) in other.by_marker {
            self.by_marker.insert(marker, code_unit);
            self.by_code_unit.entry(code_unit).or_insert(marker);
        }
    }

    pub(crate) fn replace_lone_surrogates_with_replacement(&self, value: &str) -> String {
        value
            .chars()
            .map(|character| {
                if self.by_marker.contains_key(&character) {
                    '\u{fffd}'
                } else {
                    character
                }
            })
            .collect()
    }

    pub(crate) fn marker_for_output(&mut self, code_unit: u16, value: &Value) -> Result<char, ()> {
        if let Some(marker) = self.by_code_unit.get(&code_unit) {
            return Ok(*marker);
        }
        let raw = serde_json::to_string(value).map_err(|_| ())?;
        let lowered = raw.to_ascii_lowercase();
        marker_for(
            code_unit,
            &raw,
            &lowered,
            &std::collections::HashSet::new(),
            self,
        )
    }
}

pub(crate) fn parse_json_preserving_surrogates(raw: &str) -> Result<(Value, SurrogateMarkers), ()> {
    parse_json_preserving_surrogates_avoiding(raw, &std::collections::HashSet::new())
}

pub(crate) fn parse_json_preserving_surrogates_avoiding(
    raw: &str,
    reserved: &std::collections::HashSet<char>,
) -> Result<(Value, SurrogateMarkers), ()> {
    let mut rewritten = String::with_capacity(raw.len());
    let mut markers = SurrogateMarkers::default();
    let lowered = raw.to_ascii_lowercase();
    let bytes = raw.as_bytes();
    let mut index = 0;
    let mut in_string = false;

    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                rewritten.push('"');
                in_string = !in_string;
                index += 1;
            }
            b'\\' if in_string => {
                if let Some((code_unit, width)) = unicode_escape_at(bytes, index) {
                    if (0xD800..=0xDBFF).contains(&code_unit)
                        && unicode_escape_at(bytes, index + width)
                            .is_some_and(|(next, _)| (0xDC00..=0xDFFF).contains(&next))
                    {
                        rewritten.push_str(&raw[index..index + width * 2]);
                        index += width * 2;
                    } else if (0xD800..=0xDFFF).contains(&code_unit) {
                        let marker = marker_for(code_unit, raw, &lowered, reserved, &mut markers)?;
                        rewritten.push(marker);
                        index += width;
                    } else {
                        rewritten.push_str(&raw[index..index + width]);
                        index += width;
                    }
                } else {
                    rewritten.push('\\');
                    index += 1;
                    if index < bytes.len() {
                        let character = raw[index..].chars().next().ok_or(())?;
                        rewritten.push(character);
                        index += character.len_utf8();
                    }
                }
            }
            _ => {
                let character = raw[index..].chars().next().ok_or(())?;
                rewritten.push(character);
                index += character.len_utf8();
            }
        }
    }

    let value = serde_json::from_str::<Value>(&rewritten).map_err(|_| ())?;
    Ok((value, markers))
}

fn unicode_escape_at(bytes: &[u8], index: usize) -> Option<(u16, usize)> {
    let escape = bytes.get(index..index.checked_add(6)?)?;
    if escape[0] != b'\\' || escape[1] != b'u' {
        return None;
    }
    let mut value = 0_u16;
    for digit in &escape[2..6] {
        value = value.checked_mul(16)? + u16::from(hex_digit(*digit)?);
    }
    Some((value, 6))
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn marker_for(
    code_unit: u16,
    raw: &str,
    lowered: &str,
    reserved: &std::collections::HashSet<char>,
    markers: &mut SurrogateMarkers,
) -> Result<char, ()> {
    if let Some(marker) = markers.by_code_unit.get(&code_unit) {
        return Ok(*marker);
    }
    let candidates = (0xE000..=0xF8FF)
        .chain(0xFDD0..=0xFDEF)
        .chain(0x20..=0xD7FF)
        .chain(0xF900..=0xFDCF)
        .chain(0xFDF0..=0xFFFF);
    for point in candidates {
        let marker = char::from_u32(point).ok_or(())?;
        if marker.is_control() || matches!(marker, '"' | '\\') {
            continue;
        }
        let escaped = format!("\\u{point:04x}");
        if reserved.contains(&marker)
            || raw.contains(marker)
            || lowered.contains(&escaped)
            || markers.by_marker.contains_key(&marker)
        {
            continue;
        }
        markers.by_code_unit.insert(code_unit, marker);
        markers.by_marker.insert(marker, code_unit);
        return Ok(marker);
    }
    Err(())
}

pub(crate) fn serialize_json_with_surrogates(
    value: &Value,
    markers: &SurrogateMarkers,
    pretty: bool,
) -> Result<Vec<u8>, ()> {
    let mut serialized = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|_| ())?;
    for (marker, code_unit) in &markers.by_marker {
        serialized = serialized.replace(&marker.to_string(), &format!("\\u{code_unit:04x}"));
    }
    Ok(serialized.into_bytes())
}

fn has_oversized_task(raw: &Value) -> bool {
    let Some(tasks) = raw.get("tasks") else {
        return false;
    };
    let values = match tasks {
        Value::Object(object) => object.values().collect::<Vec<_>>(),
        Value::Array(values) => values.iter().collect::<Vec<_>>(),
        _ => return false,
    };

    values.into_iter().any(|company_tasks| {
        company_tasks.as_array().is_some_and(|list| {
            list.iter().any(|task| {
                task.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| utf16_len(text) > MAX_TASK_TEXT_UTF16)
            })
        })
    })
}

fn normalize_progress(raw: &Value) -> Value {
    let Some(raw) = raw.as_object() else {
        return json!({ "ticks": {}, "tasks": {} });
    };

    let mut ticks = Map::new();
    if let Some(raw_ticks) = raw.get("ticks").and_then(Value::as_object) {
        for (key, value) in raw_ticks.iter().take(MAX_TICK_KEYS) {
            if key != "__proto__" && value.is_boolean() {
                ticks.insert(key.clone(), value.clone());
            }
        }
    }

    let mut tasks = Map::new();
    if let Some(raw_tasks) = raw.get("tasks").and_then(Value::as_object) {
        for (company, value) in raw_tasks.iter().take(MAX_TASK_COMPANIES) {
            if company == "__proto__" {
                continue;
            }
            let Some(list) = value.as_array() else {
                continue;
            };
            let normalized = list
                .iter()
                .filter_map(normalize_task)
                .take(MAX_TASKS_PER_COMPANY)
                .collect::<Vec<_>>();
            tasks.insert(company.clone(), Value::Array(normalized));
        }
    }

    let mut progress = Map::new();
    progress.insert("ticks".to_owned(), Value::Object(ticks));
    progress.insert("tasks".to_owned(), Value::Object(tasks));
    Value::Object(progress)
}

fn normalize_task(raw: &Value) -> Option<Value> {
    let id = raw.get("id")?.as_str()?;
    let text = raw.get("text")?.as_str()?;
    let mut task = Map::new();
    task.insert(
        "id".to_owned(),
        Value::String(truncate_utf16(id, MAX_TASK_ID_UTF16)),
    );
    task.insert(
        "text".to_owned(),
        Value::String(truncate_utf16(text, MAX_TASK_TEXT_UTF16)),
    );
    task.insert(
        "done".to_owned(),
        Value::Bool(raw.get("done") == Some(&Value::Bool(true))),
    );
    Some(Value::Object(task))
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn truncate_utf16(value: &str, max_units: usize) -> String {
    let mut units = 0;
    let mut end = value.len();
    for (index, ch) in value.char_indices() {
        let next = units + ch.len_utf16();
        if next > max_units {
            end = index;
            break;
        }
        units = next;
    }
    value[..end].to_owned()
}
