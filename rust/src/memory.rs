use std::{fs, path::Path};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Number, Value, json};

use crate::{
    AppState,
    prep_progress::parse_json_preserving_surrogates,
    storage::{atomic_write, decode_utf8_lossy},
};

const NOTES_START: &str = "<!-- co-web-notes:start -->";
const NOTES_END: &str = "<!-- co-web-notes:end -->";
const BAD_JSON: &str = "bad json";
const FACT_REQUIRED: &str = "fact required";
const SAVE_ERROR: &str = "could not read or write modes/_profile.md — the fact was not saved and the file was left as it is";
const MEMORY_READ_ERROR: &str = "Internal Server Error";

pub async fn get(State(state): State<AppState>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .unwrap_or_else(|| "data root refused".to_owned()),
        )
            .into_response();
    };
    match read_memory(data_root) {
        Ok(memory) => Json(json!({ "memory": memory })).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, MEMORY_READ_ERROR).into_response(),
    }
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let (body, markers) = match parse_json_preserving_surrogates(&decode_utf8_lossy(&bytes)) {
        Ok((value, markers)) if value.is_object() => (value, markers),
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };

    let fact = body
        .get("fact")
        .map(js_string)
        .map(|fact| markers.replace_lone_surrogates_with_replacement(&fact))
        .unwrap_or_default();
    if fact.chars().all(is_js_whitespace) {
        return error(StatusCode::BAD_REQUEST, FACT_REQUIRED);
    }

    let Some(data_root) = state.data_root.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .unwrap_or_else(|| "data root refused".to_owned()),
        )
            .into_response();
    };
    match remember_fact(data_root, &fact) {
        Remembered::Saved => Json(json!({ "ok": true, "deduped": false })).into_response(),
        Remembered::Deduped => Json(json!({ "ok": true, "deduped": true })).into_response(),
        Remembered::Error => error(StatusCode::INTERNAL_SERVER_ERROR, SAVE_ERROR),
    }
}

enum Remembered {
    Saved,
    Deduped,
    Error,
}

pub(crate) fn read_memory(data_root: &Path) -> std::io::Result<String> {
    let profile = read_optional_text(&data_root.join("modes").join("_profile.md"))?;
    let legacy = read_optional_text(&data_root.join(".career-ops-web").join("memory.md"))?;
    Ok([profile, legacy]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

fn read_optional_text(file: &Path) -> std::io::Result<String> {
    match fs::read(file) {
        Ok(bytes) => Ok(trim_js(&decode_utf8_lossy(&bytes)).to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

fn remember_fact(data_root: &Path, fact: &str) -> Remembered {
    let fact = normalize_memory_fact(fact);
    if fact.is_empty() {
        return Remembered::Deduped;
    }
    let file = data_root.join("modes").join("_profile.md");
    let Some(parent) = file.parent() else {
        return Remembered::Error;
    };
    if fs::create_dir_all(parent).is_err() {
        return Remembered::Error;
    }

    let profile = match fs::read(&file) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return Remembered::Error,
    };

    let start = profile.find(NOTES_START);
    let end = profile.find(NOTES_END);
    if let (Some(start), Some(end)) = (start, end)
        && end > start
    {
        if profile[start..end].contains(&fact) {
            return Remembered::Deduped;
        }
        let updated = format!("{}- {fact}\n{}", &profile[..end], &profile[end..]);
        return write_profile(&file, updated);
    }

    if profile.contains(&fact) {
        return Remembered::Deduped;
    }
    let base = if trim_js(&profile).is_empty() {
        "# Profile customization\n".to_owned()
    } else {
        format!("{}\n", profile.trim_end_matches('\n'))
    };
    let updated = format!(
        "{base}\n\n## Notes from the web assistant\n{NOTES_START}\n- {fact}\n{NOTES_END}\n"
    );
    write_profile(&file, updated)
}

fn write_profile(file: &Path, updated: String) -> Remembered {
    if atomic_write(file, updated.as_bytes()).is_ok() {
        Remembered::Saved
    } else {
        Remembered::Error
    }
}

fn normalize_memory_fact(fact: &str) -> String {
    let mut collapsed = String::new();
    let mut whitespace_pending = false;
    for ch in fact.chars() {
        if is_js_whitespace(ch) {
            whitespace_pending = !collapsed.is_empty();
        } else {
            if whitespace_pending {
                collapsed.push(' ');
                whitespace_pending = false;
            }
            collapsed.push(ch);
        }
    }
    truncate_utf16(&collapsed, 300)
}

fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000a}'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn trim_js(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

fn truncate_utf16(value: &str, max_units: usize) -> String {
    let mut units = 0;
    let mut truncated = String::new();
    for (index, ch) in value.char_indices() {
        let next = units + ch.len_utf16();
        if next > max_units {
            truncated.push_str(&value[..index]);
            if ch.len_utf16() == 2 && units + 1 == max_units {
                // JavaScript slicing retains half of a surrogate pair. The
                // following UTF-8 file write converts that lone surrogate to
                // U+FFFD, which is the byte-level result kept here.
                truncated.push('\u{fffd}');
            }
            return truncated;
        }
        units = next;
    }
    value.to_owned()
}

fn js_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => js_number(value),
        Value::String(value) => value.clone(),
        Value::Array(values) => values
            .iter()
            .map(|value| match value {
                Value::Null => String::new(),
                _ => js_string(value),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn js_number(value: &Number) -> String {
    if let Some(integer) = value.as_i64() {
        return integer.to_string();
    }
    if let Some(integer) = value.as_u64() {
        return integer.to_string();
    }
    let Some(value) = value.as_f64() else {
        return value.to_string();
    };
    if value == 0.0 {
        return "0".to_owned();
    }

    let scientific = format!("{value:e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let mantissa = mantissa.strip_suffix(".0").unwrap_or(mantissa);
    let exponent = exponent.parse::<i32>().unwrap_or_default();
    if (-6..21).contains(&exponent) {
        expand_scientific(mantissa, exponent)
    } else if exponent >= 0 {
        format!("{mantissa}e+{exponent}")
    } else {
        format!("{mantissa}e{exponent}")
    }
}

fn expand_scientific(mantissa: &str, exponent: i32) -> String {
    let negative = mantissa.starts_with('-');
    let unsigned = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let decimal_position = unsigned.find('.').unwrap_or(unsigned.len()) as i32;
    let digits = unsigned.replace('.', "");
    let point = decimal_position + exponent;
    let mut expanded = String::new();
    if negative {
        expanded.push('-');
    }
    if point <= 0 {
        expanded.push_str("0.");
        expanded.extend(std::iter::repeat_n('0', (-point) as usize));
        expanded.push_str(&digits);
    } else if point as usize >= digits.len() {
        expanded.push_str(&digits);
        expanded.extend(std::iter::repeat_n('0', point as usize - digits.len()));
    } else {
        let point = point as usize;
        expanded.push_str(&digits[..point]);
        expanded.push('.');
        expanded.push_str(&digits[point..]);
    }
    expanded
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
