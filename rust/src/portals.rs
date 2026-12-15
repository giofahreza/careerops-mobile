use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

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
    followups_log::{self, FollowupsLockError},
    profile::{parse_yaml, serialize_yaml},
    storage::{atomic_write_with_backup, decode_utf8_lossy, resolve_user_file_write_target},
};

const BAD_JSON: &str = "bad json";

#[derive(Debug)]
struct ConfigError {
    message: String,
    invalid_user_config: bool,
}

impl ConfigError {
    fn read_failed(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            invalid_user_config: false,
        }
    }

    fn invalid_user(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            invalid_user_config: true,
        }
    }
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let body = match serde_json::from_slice::<JsonValue>(&bytes) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let roles = body
        .get("roles")
        .and_then(JsonValue::as_array)
        .map(|values| {
            values
                .iter()
                .map(js_string)
                .map(|value| trim_js(&value).to_owned())
                .filter(|value| !value.is_empty())
                .take(24)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if roles.is_empty() {
        return error(StatusCode::BAD_REQUEST, "no roles");
    }
    let locations = body
        .get("location")
        .and_then(JsonValue::as_array)
        .map(|values| {
            values
                .iter()
                .map(js_string)
                .map(|value| trim_js(&value).to_owned())
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
        });

    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let file = portals_config_path(data_root, state.portals_override.as_deref());
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let template = code_root.join("templates").join("portals.example.yml");
    let write = followups_log::with_followups_lock(&file, || {
        let (doc, source) = load_portals_document(&file, &template)?;
        let merged = merge_portal_filters(&doc, &roles, locations.as_deref());
        let text = patch_portal_filters_text(&source, &merged, &roles, locations.as_deref())
            .or_else(|| serialize_yaml(&merged).ok())
            .ok_or_else(|| ConfigError::read_failed("could not serialize portals.yml"))?;
        let target = resolve_user_file_write_target(&file)
            .map_err(|error| ConfigError::read_failed(&error.to_string()))?;
        atomic_write_with_backup(&target, text.as_bytes())
            .map_err(|error| ConfigError::read_failed(&error.to_string()))?;
        Ok::<(), ConfigError>(())
    })
    .await;
    match write {
        Ok(Ok(())) => Json(json!({"ok": true, "roles": roles.len()})).into_response(),
        Ok(Err(problem)) => {
            let status = if problem.invalid_user_config {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            error(status, &problem.message)
        }
        Err(FollowupsLockError::Busy) => error(
            StatusCode::CONFLICT,
            "portals.yml is being updated; retry the request.",
        ),
        Err(FollowupsLockError::Io(problem)) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &problem.to_string())
        }
    }
}

fn load_portals_document(file: &Path, template: &Path) -> Result<(YamlValue, String), ConfigError> {
    let (source, seeded) = match fs::read(file) {
        Ok(bytes) => (decode_utf8_lossy(&bytes), false),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let bytes = fs::read(template)
                .map_err(|_| ConfigError::read_failed("could not read portals template"))?;
            (decode_utf8_lossy(&bytes), true)
        }
        Err(_) => return Err(ConfigError::read_failed("could not read portals.yml")),
    };
    let parsed = parse_yaml(&source).map_err(|_| {
        if seeded {
            ConfigError::read_failed("portals template contains invalid YAML")
        } else {
            ConfigError::invalid_user("portals.yml contains invalid YAML")
        }
    })?;
    if !matches!(parsed, YamlValue::Mapping(_)) {
        return Err(if seeded {
            ConfigError::read_failed("portals template must contain a YAML mapping")
        } else {
            ConfigError::invalid_user("portals.yml must contain a YAML mapping")
        });
    }
    Ok((parsed, source))
}

fn merge_portal_filters(
    document: &YamlValue,
    roles: &[String],
    locations: Option<&[String]>,
) -> YamlValue {
    let YamlValue::Mapping(source) = document else {
        return document.clone();
    };
    let mut merged = source.clone();
    let title_key = string_key("title_filter");
    let positive_key = string_key("positive");
    let mut title_filter = source
        .get(&title_key)
        .and_then(YamlValue::as_mapping)
        .cloned()
        .unwrap_or_default();
    title_filter.insert(
        positive_key,
        YamlValue::Sequence(roles.iter().cloned().map(YamlValue::String).collect()),
    );
    merged.insert(title_key, YamlValue::Mapping(title_filter));

    if let Some(locations) = locations.filter(|values| !values.is_empty()) {
        let location_key = string_key("location_filter");
        let allow_key = string_key("allow");
        let mut location_filter = source
            .get(&location_key)
            .and_then(YamlValue::as_mapping)
            .cloned()
            .unwrap_or_default();
        location_filter.insert(
            allow_key,
            YamlValue::Sequence(locations.iter().cloned().map(YamlValue::String).collect()),
        );
        merged.insert(location_key, YamlValue::Mapping(location_filter));
    }
    YamlValue::Mapping(merged)
}

fn patch_portal_filters_text(
    source: &str,
    expected: &YamlValue,
    roles: &[String],
    locations: Option<&[String]>,
) -> Option<String> {
    let eol = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines = source
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect::<Vec<_>>();
    if !set_list_in_text(&mut lines, "title_filter", "positive", roles) {
        return None;
    }
    if locations.is_some_and(|items| !items.is_empty())
        && !set_list_in_text(
            &mut lines,
            "location_filter",
            "allow",
            locations.unwrap_or_default(),
        )
    {
        return None;
    }
    let text = lines.join(eol);
    let actual = parse_yaml(&text).ok()?;
    // YAML mapping equality ignores source ordering while preserving scalar values.
    (actual == *expected).then_some(text)
}

fn set_list_in_text(lines: &mut Vec<String>, section: &str, key: &str, items: &[String]) -> bool {
    let head = lines
        .iter()
        .position(|line| is_section_header(line, section));
    let Some(head) = head else {
        let prefix = format!("{section}:");
        if lines.iter().any(|line| line.starts_with(&prefix)) {
            return false;
        }
        while lines.last().is_some_and(|line| trim_js(line).is_empty()) {
            lines.pop();
        }
        lines.push(format!("{section}:"));
        lines.push(format!("  {key}:"));
        lines.extend(
            items
                .iter()
                .map(|item| format!("    - {}", quote_yaml_string(item))),
        );
        lines.push(String::new());
        return true;
    };

    let mut end = head + 1;
    while end < lines.len() && !is_top_level_key(&lines[end]) {
        end += 1;
    }
    let child = lines[head + 1..end].iter().find(|line| !is_note(line));
    let child_indent = child.map_or_else(|| "  ".to_owned(), |line| " ".repeat(indent_of(line)));
    let prefix = format!("{child_indent}{key}:");
    let at = (head + 1..end).find(|index| lines[*index].starts_with(&prefix));
    let Some(at) = at else {
        let mut inserted = vec![prefix];
        inserted.extend(
            items
                .iter()
                .map(|item| format!("{child_indent}  - {}", quote_yaml_string(item))),
        );
        lines.splice(head + 1..head + 1, inserted);
        return true;
    };

    let raw = &lines[at][prefix.len()..];
    let value = remove_inline_comment(raw);
    let value = trim_js(value);
    if !value.is_empty() && !(value.starts_with('[') && value.ends_with(']')) {
        return false;
    }

    let mut last = at;
    for (index, line) in lines.iter().enumerate().take(end).skip(at + 1) {
        if is_note(line) {
            continue;
        }
        let same_indent_item =
            indent_of(line) == child_indent.len() && trim_start_js(line).starts_with("- ");
        if indent_of(line) <= child_indent.len() && !same_indent_item {
            break;
        }
        last = index;
    }
    let body = lines[at + 1..last + 1].to_vec();
    let item_indent = body.iter().find(|line| !is_note(line)).map_or_else(
        || format!("{child_indent}  "),
        |line| " ".repeat(indent_of(line)),
    );
    let mut replacement = vec![prefix];
    replacement.extend(body.into_iter().filter(|line| is_note(line)));
    replacement.extend(
        items
            .iter()
            .map(|item| format!("{item_indent}- {}", quote_yaml_string(item))),
    );
    lines.splice(at..=last, replacement);
    true
}

fn is_section_header(line: &str, section: &str) -> bool {
    let Some(rest) = line
        .strip_prefix(section)
        .and_then(|tail| tail.strip_prefix(':'))
    else {
        return false;
    };
    let rest = trim_js(rest);
    rest.is_empty() || rest.starts_with('#')
}

fn is_top_level_key(line: &str) -> bool {
    line.chars().next().is_some_and(|character| {
        !is_js_whitespace(character) && character != '#' && character != '-'
    })
}

fn is_note(line: &str) -> bool {
    let line = trim_js(line);
    line.is_empty() || line.starts_with('#')
}

fn indent_of(line: &str) -> usize {
    line.len() - trim_start_js(line).len()
}

fn trim_start_js(value: &str) -> &str {
    let start = value
        .char_indices()
        .find(|(_, character)| !is_js_whitespace(*character))
        .map_or(value.len(), |(index, _)| index);
    &value[start..]
}

fn trim_js(value: &str) -> &str {
    let start = value
        .char_indices()
        .find(|(_, character)| !is_js_whitespace(*character))
        .map_or(value.len(), |(index, _)| index);
    let end = value
        .char_indices()
        .rev()
        .find(|(_, character)| !is_js_whitespace(*character))
        .map_or(start, |(index, character)| index + character.len_utf8());
    &value[start..end]
}

fn remove_inline_comment(value: &str) -> &str {
    for (index, character) in value.char_indices() {
        if character == '#' && index > 0 {
            let previous = value[..index].chars().next_back().unwrap_or('x');
            if is_js_whitespace(previous) {
                return &value[..index];
            }
        }
    }
    value
}

fn quote_yaml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

fn string_key(value: &str) -> YamlValue {
    YamlValue::String(value.to_owned())
}

fn js_string(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => "null".to_owned(),
        JsonValue::Bool(value) => value.to_string(),
        JsonValue::String(value) => value.clone(),
        JsonValue::Number(value) => js_number_string(value),
        JsonValue::Array(values) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    js_string(value)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        JsonValue::Object(_) => "[object Object]".to_owned(),
    }
}

fn js_number_string(value: &serde_json::Number) -> String {
    if let Some(value) = value.as_i64() {
        return value.to_string();
    }
    if let Some(value) = value.as_u64() {
        return value.to_string();
    }
    let mut rendered = value.to_string();
    if !rendered.contains('e') && !rendered.contains('E') && rendered.contains('.') {
        while rendered.ends_with('0') {
            rendered.pop();
        }
        if rendered.ends_with('.') {
            rendered.pop();
        }
    }
    rendered
}

fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'..='\u{000D}' | '\u{0020}' | '\u{00A0}' | '\u{1680}'
            | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}'
            | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

fn portals_config_path(data_root: &Path, override_path: Option<&Path>) -> PathBuf {
    match override_path {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path),
        None => data_root.join("portals.yml"),
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
