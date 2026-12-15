use std::{
    fs,
    io::{self, ErrorKind},
    path::Path,
};

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{
    AppState,
    followups_log::{
        FollowupsLockError, busy_response, error, followups_file, is_real_iso_date, js_trim,
        local_date, parse_followup_id, read_object, with_followups_lock,
    },
    storage::{atomic_write, decode_utf8_lossy},
};

const FOLLOWUPS_HEADER: &str = "# Follow-ups\n\n| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|";

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(app_num) = body.get("appNum").and_then(parse_followup_id) else {
        return error(StatusCode::BAD_REQUEST, "appNum (application #) required");
    };
    let date = match body.get("date") {
        Some(Value::String(value)) => js_trim(value).to_owned(),
        None | Some(Value::Null) => String::new(),
        Some(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "date must be a real calendar date (YYYY-MM-DD)",
            );
        }
    };
    if !is_real_iso_date(&date) {
        return error(
            StatusCode::BAD_REQUEST,
            "date must be a real calendar date (YYYY-MM-DD)",
        );
    }
    let file = match followups_file(&state) {
        Ok(file) => file,
        Err(response) => return response,
    };

    match with_followups_lock(&file, || replace_pin(&file, app_num, &date)).await {
        Ok(Ok(())) => axum::Json(json!({"ok":true,"appNum":app_num,"date":date})).into_response(),
        Ok(Err(io_error)) => error(StatusCode::INTERNAL_SERVER_ERROR, &io_error.to_string()),
        Err(FollowupsLockError::Busy) => busy_response(),
        Err(FollowupsLockError::Io(io_error)) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &io_error.to_string())
        }
    }
}

pub async fn delete(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(app_num) = body.get("appNum").and_then(parse_followup_id) else {
        return error(StatusCode::BAD_REQUEST, "appNum (application #) required");
    };
    let file = match followups_file(&state) {
        Ok(file) => file,
        Err(response) => return response,
    };
    if !file.exists() {
        return error(StatusCode::NOT_FOUND, "no follow-up log");
    }

    match with_followups_lock(&file, || clear_pin(&file, app_num)).await {
        Ok(Ok(true)) => axum::Json(json!({"ok":true,"appNum":app_num})).into_response(),
        Ok(Ok(false)) => error(
            StatusCode::NOT_FOUND,
            &format!("no pinned next-date for application #{app_num}"),
        ),
        Ok(Err(io_error)) => error(StatusCode::INTERNAL_SERVER_ERROR, &io_error.to_string()),
        Err(FollowupsLockError::Busy) => busy_response(),
        Err(FollowupsLockError::Io(io_error)) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &io_error.to_string())
        }
    }
}

fn replace_pin(file: &Path, app_num: u64, date: &str) -> io::Result<()> {
    let existing = match fs::read(file) {
        Ok(bytes) => Some(decode_utf8_lossy(&bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(content) = existing.as_deref()
        && last_pin(content, app_num).is_some_and(|pin| pin.date == date && pin.why.is_empty())
    {
        return Ok(());
    }

    let set_date = local_date();
    let line = format!("- next #{app_num} {date} (set {set_date})");
    let base = match existing.as_deref() {
        Some(content) => without_pins(content, app_num),
        None => format!("{FOLLOWUPS_HEADER}\n"),
    };
    let eol = line_ending(existing.as_deref());
    let mut next = base;
    if !next.ends_with('\n') {
        next.push_str(eol);
    }
    next.push_str(&line);
    next.push_str(eol);
    atomic_write(file, next.as_bytes())
}

fn clear_pin(file: &Path, app_num: u64) -> io::Result<bool> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let existing = decode_utf8_lossy(&bytes);
    let next = without_pins(&existing, app_num);
    if next == existing {
        return Ok(false);
    }
    atomic_write(file, next.as_bytes())?;
    Ok(true)
}

#[derive(Debug)]
struct ParsedPin<'a> {
    app_num: u64,
    date: &'a str,
    why: String,
}

fn last_pin(content: &str, app_num: u64) -> Option<ParsedPin<'_>> {
    content
        .split('\n')
        .filter_map(parse_pin_line)
        .rfind(|pin| pin.app_num == app_num)
}

fn parse_pin_line(line: &str) -> Option<ParsedPin<'_>> {
    let line = line.trim_end_matches(|character: char| is_js_whitespace(character));
    let rest = line.strip_prefix('-')?;
    let (leading_space, mut rest) = split_whitespace_prefix(rest);
    if leading_space.is_empty() {
        return None;
    }
    if rest.get(..4)?.eq_ignore_ascii_case("next") {
        rest = &rest[4..];
    } else {
        return None;
    }
    let (space, after_next) = split_whitespace_prefix(rest);
    if space.is_empty() {
        return None;
    }
    rest = after_next.strip_prefix('#')?;
    let digit_end = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digit_end == 0 {
        return None;
    }
    let app_num = parse_pin_app_num(&rest[..digit_end])?;
    rest = &rest[digit_end..];
    let (space, after_number) = split_whitespace_prefix(rest);
    if space.is_empty() {
        return None;
    }
    let date = after_number.get(..10)?;
    if !date_shape_is_valid(date) {
        return None;
    }
    rest = &after_number[10..];

    let before_set = rest;
    let (space, after_space) = split_whitespace_prefix(rest);
    if !space.is_empty()
        && after_space.starts_with('(')
        && after_space
            .get(1..4)
            .is_some_and(|part| part.eq_ignore_ascii_case("set"))
    {
        let after_set_name = &after_space[4..];
        let (set_space, after_set_space) = split_whitespace_prefix(after_set_name);
        if !set_space.is_empty()
            && after_set_space.get(..10).is_some_and(date_shape_is_valid)
            && after_set_space.get(10..11) == Some(")")
        {
            rest = &after_set_space[11..];
        } else {
            rest = before_set;
        }
    }

    let (_, after_leading_space) = split_whitespace_prefix(rest);
    let separator = rest.len() - after_leading_space.len();
    let (why, remainder) = if let Some(separator) = after_leading_space
        .chars()
        .next()
        .filter(|character| matches!(character, '—' | '–' | '-'))
    {
        let separator_len = separator.len_utf8();
        let after_separator = &after_leading_space[separator_len..];
        let (_, note) = split_whitespace_prefix(after_separator);
        (js_trim(note).to_owned(), "")
    } else {
        (String::new(), &rest[separator..])
    };
    if !js_trim(remainder).is_empty() {
        return None;
    }
    Some(ParsedPin { app_num, date, why })
}

fn without_pins(content: &str, app_num: u64) -> String {
    content
        .split('\n')
        .filter(|line| !has_pin_prefix(line, app_num))
        .collect::<Vec<_>>()
        .join("\n")
}

fn has_pin_prefix(line: &str, app_num: u64) -> bool {
    let Some(rest) = line.strip_prefix('-') else {
        return false;
    };
    let (space, mut rest) = split_whitespace_prefix(rest);
    if space.is_empty() || rest.len() == line.len() - 1 {
        return false;
    }
    if !rest
        .get(..4)
        .is_some_and(|word| word.eq_ignore_ascii_case("next"))
    {
        return false;
    }
    rest = &rest[4..];
    let (space, after_next) = split_whitespace_prefix(rest);
    if space.is_empty() {
        return false;
    }
    let Some(after_hash) = after_next.strip_prefix('#') else {
        return false;
    };
    let digit_end = after_hash.bytes().take_while(u8::is_ascii_digit).count();
    if digit_end == 0 || after_hash[..digit_end] != app_num.to_string() {
        return false;
    }
    let (space, _) = split_whitespace_prefix(&after_hash[digit_end..]);
    !space.is_empty()
}

fn parse_pin_app_num(digits: &str) -> Option<u64> {
    let normalized = digits.trim_start_matches('0');
    if normalized.is_empty() {
        Some(0)
    } else {
        normalized.parse::<u64>().ok()
    }
}

fn split_whitespace_prefix(value: &str) -> (&str, &str) {
    let end = value
        .char_indices()
        .take_while(|(_, character)| is_js_whitespace(*character))
        .map(|(index, character)| index + character.len_utf8())
        .last()
        .unwrap_or(0);
    value.split_at(end)
}

fn is_js_whitespace(character: char) -> bool {
    character.is_whitespace() || character == '\u{feff}'
}

fn date_shape_is_valid(date: &str) -> bool {
    let bytes = date.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
}

fn line_ending(content: Option<&str>) -> &'static str {
    if content.is_some_and(|content| content.contains("\r\n")) {
        "\r\n"
    } else {
        "\n"
    }
}
