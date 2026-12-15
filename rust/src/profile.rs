use std::{
    fs,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map as JsonMap, Value as JsonValue, json};
use serde_yaml_ng::{Mapping, Value as YamlValue};

use crate::{
    AppState,
    storage::{atomic_write_with_backup, decode_utf8_lossy, resolve_user_file_write_target},
};

const BAD_JSON: &str = "bad json";
const INVALID_EXISTING: &str =
    "config/profile.yml exists but is not valid YAML — refusing to overwrite it.";
const NON_MAPPING_EXISTING: &str = "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.";

#[derive(Default)]
struct ProfilePatch {
    name: Option<String>,
    email: Option<String>,
    location: Option<String>,
    roles: Vec<String>,
    comp_min: Option<f64>,
    comp_max: Option<f64>,
    currency: Option<String>,
    remote: Option<String>,
}

impl ProfilePatch {
    fn has_writes(&self) -> bool {
        [
            self.name.as_deref(),
            self.email.as_deref(),
            self.location.as_deref(),
            self.currency.as_deref(),
            self.remote.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| !value.is_empty())
            || !self.roles.is_empty()
            || (self.comp_min.is_some() && self.comp_max.is_some())
    }

    fn proposed(&self) -> YamlValue {
        let mut proposed = Mapping::new();
        let mut candidate = Mapping::new();
        insert_nonempty(&mut candidate, "full_name", self.name.as_deref());
        insert_nonempty(&mut candidate, "email", self.email.as_deref());
        insert_nonempty(&mut candidate, "location", self.location.as_deref());
        if !candidate.is_empty() {
            proposed.insert(string("candidate"), YamlValue::Mapping(candidate));
        }

        if !self.roles.is_empty() {
            let mut roles = Mapping::new();
            roles.insert(
                string("primary"),
                YamlValue::Sequence(
                    self.roles
                        .iter()
                        .take(6)
                        .cloned()
                        .map(YamlValue::String)
                        .collect(),
                ),
            );
            proposed.insert(string("target_roles"), YamlValue::Mapping(roles));
        }

        let mut compensation = Mapping::new();
        if let (Some(minimum), Some(maximum)) = (self.comp_min, self.comp_max) {
            compensation.insert(
                string("target_range"),
                YamlValue::String(format!(
                    "{}-{}",
                    js_number_string(minimum),
                    js_number_string(maximum)
                )),
            );
        }
        insert_nonempty(&mut compensation, "currency", self.currency.as_deref());
        insert_nonempty(
            &mut compensation,
            "location_flexibility",
            self.remote.as_deref(),
        );
        if !compensation.is_empty() {
            proposed.insert(string("compensation"), YamlValue::Mapping(compensation));
        }
        YamlValue::Mapping(proposed)
    }
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let raw = decode_utf8_lossy(&bytes);
    let payload = match serde_json::from_str::<JsonValue>(&raw) {
        Ok(value) => value,
        Err(parse_error) => {
            if parse_error.to_string().contains("number out of range")
                && let Some(value) = parse_json_with_non_finite_numbers(&raw)
            {
                value
            } else {
                return error(StatusCode::BAD_REQUEST, BAD_JSON);
            }
        }
    };
    let patch = match validate_payload(&payload) {
        Ok(patch) => patch,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    if !patch.has_writes() {
        return error(StatusCode::BAD_REQUEST, "nothing to write");
    }
    let proposed = patch.proposed();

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
    let mut base;
    let mut source;
    let seeded;

    if !file.exists() {
        let code_root = state.code_root.as_deref().unwrap_or(data_root);
        match fs::read(code_root.join("config").join("profile.example.yml")) {
            Ok(template) => {
                let template = decode_utf8_lossy(&template);
                source = first_profile_text(&template);
                match parse_yaml(&source) {
                    Ok(value) => {
                        base = value;
                        seeded = yaml_object_keys_nonempty(&base);
                    }
                    Err(_) => {
                        source.clear();
                        base = YamlValue::Mapping(Mapping::new());
                        seeded = false;
                    }
                }
            }
            Err(_) => {
                source = String::new();
                base = YamlValue::Mapping(Mapping::new());
                seeded = false;
            }
        }
        if !matches!(base, YamlValue::Mapping(_)) {
            base = YamlValue::Mapping(Mapping::new());
        }
    } else {
        let bytes = match fs::read(&file) {
            Ok(bytes) => bytes,
            Err(_) => return error(StatusCode::CONFLICT, INVALID_EXISTING),
        };
        source = decode_utf8_lossy(&bytes);
        base = match parse_yaml(&source) {
            Ok(value) => value,
            Err(_) => return error(StatusCode::CONFLICT, INVALID_EXISTING),
        };
        if !matches!(base, YamlValue::Mapping(_)) {
            return error(StatusCode::CONFLICT, NON_MAPPING_EXISTING);
        }
        seeded = false;
    }

    let merged = deep_merge(base, proposed.clone());
    let text = match patch_profile_text(&source, &proposed, &merged) {
        Some(text) => text,
        None => match serialize_yaml(&merged) {
            Ok(text) => text,
            Err(serialization_error) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serialization_error.to_string(),
                );
            }
        },
    };
    let target = match resolve_user_file_write_target(&file) {
        Ok(target) => target,
        Err(write_error) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, &write_error.to_string());
        }
    };
    if let Err(write_error) = atomic_write_with_backup(&target, text.as_bytes()) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, &write_error.to_string());
    }
    Json(json!({ "ok": true, "seeded": seeded })).into_response()
}

fn validate_payload(value: &JsonValue) -> Result<ProfilePatch, String> {
    let Some(object) = value.as_object() else {
        return Err("profile update must be an object".to_owned());
    };
    let mut patch = ProfilePatch {
        name: string_field(object, "name")?,
        email: string_field(object, "email")?,
        location: string_field(object, "location")?,
        currency: string_field(object, "currency")?,
        remote: string_field(object, "remote")?,
        ..ProfilePatch::default()
    };

    if let Some(roles) = object.get("roles") {
        let Some(roles) = roles.as_array() else {
            return Err("roles must be an array of strings".to_owned());
        };
        for role in roles {
            let Some(role) = role.as_str() else {
                return Err("roles must be an array of strings".to_owned());
            };
            patch.roles.push(role.to_owned());
        }
    }

    patch.comp_min = number_field(object, "compMin")?;
    patch.comp_max = number_field(object, "compMax")?;
    if let (Some(minimum), Some(maximum)) = (patch.comp_min, patch.comp_max)
        && minimum > maximum
    {
        return Err("compMin must not exceed compMax".to_owned());
    }
    Ok(patch)
}

fn string_field(
    object: &JsonMap<String, JsonValue>,
    field: &str,
) -> Result<Option<String>, String> {
    match object.get(field) {
        None => Ok(None),
        Some(JsonValue::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("{field} must be a string")),
    }
}

fn number_field(object: &JsonMap<String, JsonValue>, field: &str) -> Result<Option<f64>, String> {
    match object.get(field) {
        None => Ok(None),
        Some(JsonValue::Number(number)) => {
            let value = number.as_f64().unwrap_or(f64::NAN);
            if value.is_finite() && value > 0.0 {
                Ok(Some(value))
            } else {
                Err(format!("{field} must be a positive finite number"))
            }
        }
        Some(_) => Err(format!("{field} must be a positive finite number")),
    }
}

fn parse_json_with_non_finite_numbers(raw: &str) -> Option<JsonValue> {
    let bytes = raw.as_bytes();
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            index += 1;
            while index < bytes.len() {
                match bytes[index] {
                    b'\\' => index = (index + 2).min(bytes.len()),
                    b'"' => {
                        index += 1;
                        break;
                    }
                    _ => index += 1,
                }
            }
            continue;
        }
        if bytes[index] == b'-' || bytes[index].is_ascii_digit() {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_digit()
                    || matches!(bytes[index], b'-' | b'+' | b'.' | b'e' | b'E'))
            {
                index += 1;
            }
            let token = &raw[start..index];
            if is_json_number(token) && token.parse::<f64>().is_ok_and(|number| !number.is_finite())
            {
                ranges.push((start, index));
            }
            continue;
        }
        index += 1;
    }
    if ranges.is_empty() {
        return None;
    }
    let mut sanitized = raw.to_owned();
    for (start, end) in ranges.into_iter().rev() {
        sanitized.replace_range(start..end, "0");
    }
    serde_json::from_str(&sanitized).ok()
}

fn is_json_number(token: &str) -> bool {
    let bytes = token.as_bytes();
    let mut index = 0;
    if bytes.get(index) == Some(&b'-') {
        index += 1;
    }
    match bytes.get(index).copied() {
        Some(b'0') => {
            index += 1;
            if bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
                return false;
            }
        }
        Some(b'1'..=b'9') => {
            index += 1;
            while bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
                index += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let digits = index;
        while bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
            index += 1;
        }
        if digits == index {
            return false;
        }
    }
    if matches!(bytes.get(index).copied(), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index).copied(), Some(b'+' | b'-')) {
            index += 1;
        }
        let digits = index;
        while bytes.get(index).is_some_and(|byte| byte.is_ascii_digit()) {
            index += 1;
        }
        if digits == index {
            return false;
        }
    }
    index == bytes.len()
}

pub(crate) fn profile_path(data_root: &Path, override_path: Option<&Path>) -> PathBuf {
    match override_path.filter(|value| !value.as_os_str().is_empty()) {
        Some(path) if path.is_absolute() => path.to_owned(),
        Some(path) => data_root.join(path),
        None => data_root.join("config").join("profile.yml"),
    }
}

pub(crate) fn parse_yaml(source: &str) -> Result<YamlValue, serde_yaml_ng::Error> {
    serde_yaml_ng::from_str(source)
}

pub(crate) fn first_profile_text(template: &str) -> String {
    const PERSONAL: [(&str, &[&str]); 5] = [
        (
            "candidate",
            &[
                "full_name",
                "email",
                "phone",
                "location",
                "linkedin",
                "portfolio_url",
                "github",
                "twitter",
            ],
        ),
        ("target_roles", &["primary", "archetypes"]),
        (
            "narrative",
            &["headline", "exit_story", "superpowers", "proof_points"],
        ),
        (
            "compensation",
            &["target_range", "minimum", "location_flexibility"],
        ),
        (
            "location",
            &[
                "country",
                "city",
                "timezone",
                "visa_status",
                "authorized_in",
            ],
        ),
    ];

    let Ok(mut expected) = parse_yaml(template) else {
        return template.to_owned();
    };
    let YamlValue::Mapping(root) = &mut expected else {
        return template.to_owned();
    };
    let mut patch = Mapping::new();
    for (section, keys) in PERSONAL {
        let section_key = string(section);
        let Some(YamlValue::Mapping(settings)) = root.get_mut(&section_key) else {
            continue;
        };
        let mut changes = Mapping::new();
        for key in keys {
            let key_value = string(key);
            let Some(previous) = settings.get(&key_value) else {
                continue;
            };
            let value = if matches!(previous, YamlValue::Sequence(_)) {
                YamlValue::Sequence(Vec::new())
            } else {
                YamlValue::String(String::new())
            };
            settings.insert(key_value.clone(), value.clone());
            changes.insert(key_value, value);
        }
        if !changes.is_empty() {
            patch.insert(section_key, YamlValue::Mapping(changes));
        }
    }

    if patch.is_empty() {
        return template.to_owned();
    }
    let patch = YamlValue::Mapping(patch);
    patch_profile_text(template, &patch, &expected)
        .or_else(|| serialize_yaml(&expected).ok())
        .unwrap_or_else(|| template.to_owned())
}

fn deep_merge(base: YamlValue, proposed: YamlValue) -> YamlValue {
    let source = match proposed {
        YamlValue::Mapping(source) => source,
        other => return other,
    };
    let mut destination = match base {
        YamlValue::Mapping(mapping) => mapping,
        _ => Mapping::new(),
    };
    for (key, value) in source {
        if matches!(value, YamlValue::Mapping(_)) {
            let previous = destination.remove(&key).unwrap_or(YamlValue::Null);
            destination.insert(key, deep_merge(previous, value));
        } else {
            destination.insert(key, value);
        }
    }
    YamlValue::Mapping(destination)
}

pub(crate) fn patch_profile_text(
    source: &str,
    patch: &YamlValue,
    expected: &YamlValue,
) -> Option<String> {
    let YamlValue::Mapping(sections) = patch else {
        return None;
    };
    let eol = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines = source
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect::<Vec<_>>();
    for (section, values) in sections {
        let (YamlValue::String(section), YamlValue::Mapping(values)) = (section, values) else {
            return None;
        };
        if !set_section(&mut lines, section, values) {
            return None;
        }
    }
    if lines.last().is_some_and(|line| !line.is_empty()) {
        lines.push(String::new());
    }
    let text = lines.join(eol);
    match parse_yaml(&text) {
        Ok(actual) if &actual == expected => Some(text),
        _ => None,
    }
}

fn set_section(lines: &mut Vec<String>, section: &str, values: &Mapping) -> bool {
    let found = match find_section(lines, section) {
        Ok(found) => found,
        Err(()) => return false,
    };
    let (start, mut end) = match found {
        Some(found) => found,
        None => {
            if lines.last().is_some_and(String::is_empty) {
                lines.pop();
            }
            if lines.last().is_some_and(|line| !line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(format!("{section}:"));
            lines.push(String::new());
            return set_section(lines, section, values);
        }
    };

    let indent = lines[start + 1..end]
        .iter()
        .find(|line| !blank_or_comment(line))
        .map(|line| indent_of(line).to_owned())
        .unwrap_or_else(|| "  ".to_owned());

    for (key_value, value) in values {
        let YamlValue::String(key) = key_value else {
            return false;
        };
        let prefix = format!("{indent}{key}:");
        let at = (start + 1..end).find(|index| lines[*index].starts_with(&prefix));
        match value {
            YamlValue::Sequence(items) => {
                if items
                    .iter()
                    .any(|item| !matches!(item, YamlValue::String(_)))
                {
                    return false;
                }
                let rendered = items
                    .iter()
                    .map(|item| quote_string(item.as_str().unwrap_or_default()))
                    .collect::<Vec<_>>();
                if let Some(at) = at {
                    let rest = &lines[at][prefix.len()..];
                    let comment = trailing_comment(rest);
                    let without_comment = &rest[..rest.len() - comment.len()];
                    if without_comment.trim().is_empty() {
                        let (last, kept, item_indent) = list_items(lines, at, end, &indent);
                        let mut replacement = Vec::new();
                        if rendered.is_empty() {
                            replacement.push(format!("{prefix} []{comment}"));
                            replacement.extend(kept);
                        } else {
                            replacement.push(format!("{prefix}{comment}"));
                            replacement.extend(kept);
                            replacement.extend(
                                rendered.iter().map(|item| format!("{item_indent}- {item}")),
                            );
                        }
                        let removed = last - at + 1;
                        lines.splice(at..=last, replacement.iter().cloned());
                        end = end - removed + replacement.len();
                    } else {
                        lines[at] = format!("{prefix} [{}]{comment}", rendered.join(", "));
                    }
                } else {
                    let mut block = Vec::new();
                    if rendered.is_empty() {
                        block.push(format!("{prefix} []"));
                    } else {
                        block.push(prefix.clone());
                        block.extend(rendered.iter().map(|item| format!("{indent}  - {item}")));
                    }
                    let insert = section_insert(lines, start, end);
                    let count = block.len();
                    lines.splice(insert..insert, block);
                    end += count;
                }
            }
            YamlValue::String(value) => {
                set_section_scalar(lines, start, &mut end, &prefix, at, &quote_string(value))
            }
            YamlValue::Number(value) => {
                set_section_scalar(lines, start, &mut end, &prefix, at, &value.to_string())
            }
            YamlValue::Bool(value) => {
                set_section_scalar(lines, start, &mut end, &prefix, at, &value.to_string())
            }
            _ => return false,
        }
    }
    true
}

fn set_section_scalar(
    lines: &mut Vec<String>,
    start: usize,
    end: &mut usize,
    prefix: &str,
    at: Option<usize>,
    rendered: &str,
) {
    if let Some(at) = at {
        let rest = &lines[at][prefix.len()..];
        let comment = trailing_comment(rest);
        lines[at] = format!("{prefix} {rendered}{comment}");
    } else {
        let insert = section_insert(lines, start, *end);
        lines.insert(insert, format!("{prefix} {rendered}"));
        *end += 1;
    }
}

fn find_section(lines: &[String], section: &str) -> Result<Option<(usize, usize)>, ()> {
    let prefix = format!("{section}:");
    let headers = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.starts_with(&prefix).then_some(index))
        .collect::<Vec<_>>();
    if headers.is_empty() {
        return Ok(None);
    }
    if headers.len() != 1 {
        return Err(());
    }
    let start = headers[0];
    let tail = lines[start][prefix.len()..].trim();
    if !tail.is_empty() && !tail.starts_with('#') {
        return Err(());
    }
    let mut end = start + 1;
    while end < lines.len()
        && (blank_or_comment(&lines[end]) || lines[end].starts_with(char::is_whitespace))
    {
        end += 1;
    }
    while end > start + 1 && (lines[end - 1].trim().is_empty() || lines[end - 1].starts_with('#')) {
        end -= 1;
    }
    Ok(Some((start, end)))
}

fn section_insert(lines: &[String], start: usize, end: usize) -> usize {
    let mut insert = start + 1;
    for (index, line) in lines.iter().enumerate().take(end).skip(start + 1) {
        if line.chars().next().is_some_and(char::is_whitespace) && !line.trim().is_empty() {
            insert = index + 1;
        }
    }
    insert
}

fn list_items(
    lines: &[String],
    at: usize,
    end: usize,
    indent: &str,
) -> (usize, Vec<String>, String) {
    let mut last = at;
    let mut dash_indent = None;
    for (index, line) in lines.iter().enumerate().take(end).skip(at + 1) {
        if blank_or_comment(line) {
            continue;
        }
        let width = indent_of(line).len();
        if line.trim_start().starts_with("- ") && width >= indent.len() {
            last = index;
            dash_indent.get_or_insert(width);
        } else if dash_indent.is_some_and(|dash| width > dash) {
            last = index;
        } else {
            break;
        }
    }
    let item_indent = lines
        .iter()
        .take(last + 1)
        .skip(at + 1)
        .find(|line| line.trim_start().starts_with("- "))
        .map(|line| indent_of(line).to_owned())
        .unwrap_or_else(|| format!("{indent}  "));
    let mut kept = Vec::new();
    for line in lines.iter().take(last + 1).skip(at + 1) {
        if line.trim_start().starts_with('#') {
            kept.push(line.clone());
            continue;
        }
        let comment = trailing_comment(list_line_value(line));
        if !comment.is_empty() {
            kept.push(format!("{item_indent}{}", comment.trim()));
        }
    }
    (last, kept, item_indent)
}

fn list_line_value(line: &str) -> &str {
    let line = line
        .trim_start()
        .strip_prefix("- ")
        .unwrap_or(line.trim_start());
    if let Some((_, value)) = line.split_once(':')
        && (value.is_empty() || value.starts_with(char::is_whitespace))
    {
        value
    } else {
        line
    }
}

fn trailing_comment(value: &str) -> &str {
    let chars = value.char_indices().collect::<Vec<_>>();
    let trimmed = value.trim_start();
    let flow = trimmed.starts_with('[') || trimmed.starts_with('{');
    let mut quote = None;
    let mut closed_at = None;
    let mut scalar_start = true;
    let mut index = 0;
    while index < chars.len() {
        let (_, character) = chars[index];
        if let Some(open) = quote {
            if open == '"' && character == '\\' {
                index += 2;
                continue;
            }
            if open == '\'' && character == '\'' {
                if chars.get(index + 1).is_some_and(|(_, next)| *next == '\'') {
                    index += 2;
                    continue;
                }
                quote = None;
                closed_at = Some(index);
            } else if open == '"' && character == '"' {
                quote = None;
                closed_at = Some(index);
            }
        } else if character.is_whitespace() {
            // Whitespace does not change where a flow scalar may begin.
        } else if matches!(character, '\'' | '"') && scalar_start {
            quote = Some(character);
            scalar_start = false;
        } else if character == '#' && index > 0 && chars[index - 1].1.is_whitespace() {
            let mut start = index;
            while start > 0 && chars[start - 1].1.is_whitespace() {
                start -= 1;
            }
            return &value[chars[start].0..];
        } else {
            let next = chars.get(index + 1).map(|(_, next)| *next);
            let mapping_colon = character == ':'
                && (closed_at == Some(index.saturating_sub(1))
                    || next.is_none_or(|next| {
                        next.is_whitespace() || matches!(next, ',' | '[' | ']' | '{' | '}')
                    }));
            scalar_start = flow && (matches!(character, '[' | '{' | ',') || mapping_colon);
        }
        index += 1;
    }
    ""
}

fn indent_of(line: &str) -> &str {
    let end = line
        .char_indices()
        .take_while(|(_, character)| *character == ' ')
        .map(|(index, character)| index + character.len_utf8())
        .last()
        .unwrap_or(0);
    &line[..end]
}

fn blank_or_comment(line: &str) -> bool {
    line.trim().is_empty() || line.trim_start().starts_with('#')
}

fn quote_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

pub(crate) fn serialize_yaml(value: &YamlValue) -> Result<String, serde_yaml_ng::Error> {
    serde_yaml_ng::to_string(value)
}

pub(crate) fn patch_top_level_key(
    source: &str,
    key: &str,
    value: Option<&str>,
    expected: &YamlValue,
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
    let prefix = format!("{key}:");
    let at = lines.iter().position(|line| line.starts_with(&prefix));
    match (at, value) {
        (None, Some(value)) => {
            if lines.last().is_some_and(String::is_empty) {
                lines.pop();
            }
            if lines.last().is_some_and(|line| !line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(format!("{prefix} {}", quote_string(value)));
        }
        (Some(at), None) => {
            lines.remove(at);
        }
        (Some(at), Some(value)) => {
            let comment = trailing_comment(&lines[at][prefix.len()..]);
            lines[at] = format!("{prefix} {}{comment}", quote_string(value));
        }
        (None, None) => {}
    }
    if lines.last().is_some_and(|line| !line.is_empty()) {
        lines.push(String::new());
    }
    let text = lines.join(eol);
    match parse_yaml(&text) {
        Ok(actual) if &actual == expected => Some(text),
        _ => None,
    }
}

fn yaml_object_keys_nonempty(value: &YamlValue) -> bool {
    match value {
        YamlValue::Mapping(mapping) => !mapping.is_empty(),
        YamlValue::Sequence(sequence) => !sequence.is_empty(),
        YamlValue::String(string) => !string.is_empty(),
        _ => false,
    }
}

fn insert_nonempty(mapping: &mut Mapping, key: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        mapping.insert(string(key), YamlValue::String(value.to_owned()));
    }
}

fn string(value: &str) -> YamlValue {
    YamlValue::String(value.to_owned())
}

fn js_number_string(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let absolute = value.abs();
    if (1e-6..1e21).contains(&absolute) {
        if value.fract() == 0.0 {
            return format!("{value:.0}");
        }
        return value.to_string();
    }
    let scientific = format!("{value:e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent = exponent.parse::<i32>().unwrap_or_default();
    if exponent >= 0 {
        format!("{mantissa}e+{exponent}")
    } else {
        format!("{mantissa}e{exponent}")
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{first_profile_text, js_number_string, profile_path};
    use serde_yaml_ng::Value;

    #[test]
    fn ac_031_profile_override_resolves_against_data_root_or_absolute_path() {
        let root = Path::new("/tmp/career-ops-data");
        assert_eq!(
            profile_path(root, Some(Path::new("profiles/active.yml"))),
            root.join("profiles/active.yml")
        );
        assert_eq!(
            profile_path(root, Some(Path::new("/shared/profile.yml"))),
            Path::new("/shared/profile.yml")
        );
        assert_eq!(profile_path(root, None), root.join("config/profile.yml"));
    }

    #[test]
    fn first_profile_text_clears_personal_fields_and_keeps_settings() {
        let template = "# note\ncandidate:\n  full_name: Example\n  photo_style: rounded\ntarget_roles:\n  primary: [Example]\ncompensation:\n  currency: USD\n  target_range: 1-2\n";
        let seeded: Value = serde_yaml_ng::from_str(&first_profile_text(template)).unwrap();
        assert_eq!(seeded["candidate"]["full_name"], "");
        assert_eq!(seeded["candidate"]["photo_style"], "rounded");
        assert_eq!(
            seeded["target_roles"]["primary"]
                .as_sequence()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(seeded["compensation"]["currency"], "USD");
        assert_eq!(seeded["compensation"]["target_range"], "");
    }

    #[test]
    fn profile_compensation_numbers_use_javascript_string_boundaries() {
        assert_eq!(js_number_string(1.0), "1");
        assert_eq!(js_number_string(1e-6), "0.000001");
        assert_eq!(js_number_string(1e-7), "1e-7");
        assert_eq!(js_number_string(1e20), "100000000000000000000");
        assert_eq!(js_number_string(1e21), "1e+21");
    }
}
