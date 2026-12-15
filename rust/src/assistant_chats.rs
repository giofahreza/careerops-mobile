use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderValue, Request, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    followups_log::{NonwaitingLockError, with_nonwaiting_directory_lock},
    prep_progress::{
        SurrogateMarkers, parse_json_preserving_surrogates,
        parse_json_preserving_surrogates_avoiding, serialize_json_with_surrogates,
    },
    storage::replace_file,
};

const MAX_CHAT_BYTES: usize = 1_000_000;
const MAX_REQUEST_BYTES: usize = MAX_CHAT_BYTES + 1_000;
const CHAT_LOCK_STALE: Duration = Duration::from_secs(30);
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let root = match data_root(&state) {
        Ok(root) => root,
        Err(error) => return failure(error),
    };
    let id = query_param(&request, "id");
    if id.as_deref().is_none_or(str::is_empty) {
        return match list_chats(&root) {
            Ok((chats, markers)) => json_response(&chats, &markers),
            Err(error) => failure(error),
        };
    }
    let id = id.unwrap_or_default();
    match read_chat(&root, &id, &Default::default()) {
        Ok(Some((chat, markers))) => json_response(&chat, &markers),
        Ok(None) => failure(Failure::Chat(ChatError::new(
            StatusCode::NOT_FOUND,
            "Conversation not found",
        ))),
        Err(error) => failure(error),
    }
}

pub async fn put(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return failure(Failure::Chat(ChatError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Conversation is too large to save",
            )));
        }
    };
    if bytes.len() > MAX_REQUEST_BYTES {
        return failure(Failure::Chat(ChatError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Conversation is too large to save",
        )));
    }
    let raw = String::from_utf8_lossy(&bytes);
    if raw.len() > MAX_REQUEST_BYTES {
        return failure(Failure::Chat(ChatError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Conversation is too large to save",
        )));
    }
    let (input, markers) = match parse_json_preserving_surrogates(&raw) {
        Ok(parsed) => parsed,
        Err(_) => {
            return failure(Failure::Chat(ChatError::new(
                StatusCode::BAD_REQUEST,
                "Invalid JSON",
            )));
        }
    };
    let root = match data_root(&state) {
        Ok(root) => root,
        Err(error) => return failure(error),
    };
    match save_chat(&root, &input, markers).await {
        Ok((chat, markers)) => json_response(&chat, &markers),
        Err(error) => failure(error),
    }
}

pub async fn delete(State(state): State<AppState>, request: Request<Body>) -> Response {
    let root = match data_root(&state) {
        Ok(root) => root,
        Err(error) => return failure(error),
    };
    let id = query_param(&request, "id");
    let expected_revision =
        query_param(&request, "revision").map_or(0.0, |value| js_number(&value));
    match delete_chat(&root, id.as_deref(), expected_revision).await {
        Ok(value) => axum::Json(value).into_response(),
        Err(error) => failure(error),
    }
}

async fn save_chat(
    root: &Path,
    input: &Value,
    markers: SurrogateMarkers,
) -> Result<(Value, SurrogateMarkers), Failure> {
    let object = input.as_object();
    let Some(revision) = object
        .and_then(|object| object.get("revision"))
        .and_then(safe_integer)
    else {
        return Err(ChatError::bad("Conversation revision required").into());
    };

    let messages =
        clean_messages(object.and_then(|object| object.get("messages"))).map_err(ChatError::bad)?;
    if !messages
        .iter()
        .any(|message| message.get("role").and_then(Value::as_str) == Some("user"))
    {
        return Err(ChatError::bad("Empty conversations are not saved").into());
    }

    let supplied_title = match object.and_then(|object| object.get("title")) {
        None => None,
        Some(Value::String(title))
            if !js_trim(title).is_empty() && title.encode_utf16().count() <= 100 =>
        {
            Some(js_trim(title).to_owned())
        }
        Some(_) => {
            return Err(ChatError::bad("Title must contain 1–100 characters").into());
        }
    };

    let messages_value = Value::Array(messages.clone());
    let serialized_messages = serialize_json_with_surrogates(&messages_value, &markers, false)
        .map_err(|_| Failure::Io(io::Error::other("JSON serialization failed")))?;
    if serialized_messages.len() > MAX_CHAT_BYTES {
        return Err(ChatError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Conversation is too large to save",
        )
        .into());
    }

    let writer = match object.and_then(|object| object.get("writer")) {
        None => None,
        Some(Value::String(writer)) if valid_writer(writer) => Some(writer.clone()),
        Some(_) => return Err(ChatError::bad("Invalid writer").into()),
    };
    let sequence = match object.and_then(|object| object.get("seq")) {
        None => None,
        Some(value) => match safe_integer(value) {
            Some(sequence) if sequence > 0 => Some(sequence),
            _ => return Err(ChatError::bad("Invalid save sequence").into()),
        },
    };
    if object.is_some_and(|object| object.contains_key("writer")) && sequence.is_none() {
        return Err(ChatError::bad("Save sequence required with writer").into());
    }

    let id = object
        .and_then(|object| object.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| ChatError::bad("Invalid conversation id"))?;
    let file = chat_file(root, id)?;
    let chat_dir = file.parent().unwrap_or(root);
    fs::create_dir_all(chat_dir).map_err(Failure::Io)?;
    let lock_dir = append_suffix(&file, ".lock");
    let mut reserved = markers.reserved_markers();
    value_characters(input, &mut reserved);
    with_nonwaiting_directory_lock(lock_dir, &file, CHAT_LOCK_STALE, || {
        save_chat_locked(
            root,
            &file,
            SaveRequest {
                id,
                revision,
                supplied_title,
                writer,
                sequence,
                messages,
                markers,
                original_input: input,
                reserved,
            },
        )
    })
    .await
    .map_err(lock_failure)?
}

fn save_chat_locked(
    root: &Path,
    file: &Path,
    request: SaveRequest<'_>,
) -> Result<(Value, SurrogateMarkers), Failure> {
    let SaveRequest {
        id,
        revision,
        supplied_title,
        writer,
        sequence,
        messages,
        mut markers,
        original_input,
        reserved,
    } = request;
    let prior = read_chat(root, id, &reserved)?;
    let (prior, prior_markers) = prior
        .map(|(chat, markers)| (Some(chat), markers))
        .unwrap_or_else(|| (None, SurrogateMarkers::default()));
    let prior_markers_for_retry = prior_markers.clone();
    markers.extend(prior_markers.clone());
    let prior_revision = prior
        .as_ref()
        .and_then(|prior| prior.get("revision"))
        .and_then(safe_integer)
        .unwrap_or(0);
    let own_lost_save = writer.as_ref().is_some_and(|writer| {
        prior
            .as_ref()
            .and_then(|prior| prior.get("writer"))
            .and_then(Value::as_str)
            == Some(writer.as_str())
            && sequence.unwrap_or(0)
                > prior
                    .as_ref()
                    .and_then(|prior| prior.get("seq"))
                    .and_then(safe_integer)
                    .unwrap_or(0)
    });
    let messages_value = Value::Array(messages.clone());
    let same_messages =
        if let Some(prior_messages) = prior.as_ref().and_then(|prior| prior.get("messages")) {
            let prior_json = serialize_json_with_surrogates(prior_messages, &prior_markers, false)
                .map_err(|_| Failure::Io(io::Error::other("JSON serialization failed")))?;
            let current_json = serialize_json_with_surrogates(&messages_value, &markers, false)
                .map_err(|_| Failure::Io(io::Error::other("JSON serialization failed")))?;
            prior_json == current_json
        } else {
            false
        };
    let title_is_same = if let Some(title) = supplied_title.as_ref() {
        prior
            .as_ref()
            .and_then(|prior| prior.get("title"))
            .and_then(Value::as_str)
            .is_some_and(|prior_title| {
                serialized_string(prior_title, &markers)
                    .zip(serialized_string(title, &markers))
                    .is_some_and(|(prior, current)| prior == current)
            })
    } else {
        true
    };

    if revision == 0 && prior.is_some() && !own_lost_save && same_messages && title_is_same {
        return Ok((prior.unwrap_or(Value::Null), prior_markers_for_retry));
    }
    if prior_revision != revision && !own_lost_save {
        return Err(ChatError::new(
            StatusCode::CONFLICT,
            "Conversation changed in another tab. Reload before editing; your unsaved text is still visible.",
        )
        .into());
    }

    let prior_title = prior
        .as_ref()
        .and_then(|prior| prior.get("title"))
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    let title = if let Some(title) = supplied_title {
        title
    } else if let Some(title) = prior_title {
        title
    } else {
        conversation_title(&messages, &mut markers, original_input)?
    };
    let next_revision = prior_revision + 1;
    let updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut chat = Map::new();
    chat.insert("version".to_owned(), json!(1));
    chat.insert("id".to_owned(), json!(id));
    chat.insert("revision".to_owned(), json!(next_revision));
    chat.insert("title".to_owned(), json!(title));
    chat.insert("updatedAt".to_owned(), json!(updated_at));
    if let Some(writer) = writer {
        chat.insert("writer".to_owned(), json!(writer));
        chat.insert("seq".to_owned(), json!(sequence));
    }
    chat.insert("messages".to_owned(), messages_value);
    let chat = Value::Object(chat);
    let serialized = serialize_json_with_surrogates(&chat, &markers, false)
        .map_err(|_| Failure::Io(io::Error::other("JSON serialization failed")))?;
    write_chat_atomic(file, &serialized).map_err(Failure::Io)?;
    Ok((chat, markers))
}

async fn delete_chat(
    root: &Path,
    id: Option<&str>,
    expected_revision: f64,
) -> Result<Value, Failure> {
    let id = id.ok_or_else(|| ChatError::bad("Invalid conversation id"))?;
    let file = chat_file(root, id)?;
    let chat_dir = file.parent().unwrap_or(root);
    fs::create_dir_all(chat_dir).map_err(Failure::Io)?;
    let lock_dir = append_suffix(&file, ".lock");
    with_nonwaiting_directory_lock(lock_dir, &file, CHAT_LOCK_STALE, || {
        let prior = read_chat(root, id, &Default::default())?;
        let Some((prior, _markers)) = prior else {
            return Ok(json!({"ok":true}));
        };
        let prior_revision = prior
            .get("revision")
            .and_then(Value::as_f64)
            .unwrap_or(f64::NAN);
        if prior_revision != expected_revision {
            return Err(ChatError::new(
                StatusCode::CONFLICT,
                "Conversation changed in another tab; reload before deleting",
            )
            .into());
        }
        fs::remove_file(&file).map_err(Failure::Io)?;
        Ok(json!({"ok":true}))
    })
    .await
    .map_err(lock_failure)?
}

fn read_chat(
    root: &Path,
    id: &str,
    reserved: &std::collections::HashSet<char>,
) -> Result<Option<(Value, SurrogateMarkers)>, Failure> {
    let file = chat_file(root, id)?;
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Failure::Io(error)),
    };
    let raw = String::from_utf8_lossy(&bytes);
    let (mut chat, markers) =
        parse_json_preserving_surrogates_avoiding(&raw, reserved).map_err(|_| damaged_chat(id))?;
    let Some(object) = chat.as_object_mut() else {
        return Err(damaged_chat(id));
    };
    let schema_valid = object.get("id").and_then(Value::as_str) == Some(id)
        && object.get("version").and_then(value_as_number) == Some(1.0)
        && object
            .get("revision")
            .and_then(safe_integer)
            .is_some_and(|revision| revision >= 1)
        && object.get("title").is_some_and(Value::is_string)
        && object.get("updatedAt").is_some_and(Value::is_string);
    if !schema_valid {
        return Err(damaged_chat(id));
    }
    let messages = clean_messages(object.get("messages")).map_err(|_| damaged_chat(id))?;
    object.insert("messages".to_owned(), Value::Array(messages));
    Ok(Some((chat, markers)))
}

fn list_chats(root: &Path) -> Result<(Value, SurrogateMarkers), Failure> {
    let directory = root.join(".career-ops-web/chats");
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((json!({"chats":[],"errors":[]}), SurrogateMarkers::default()));
        }
        Err(error) => return Err(Failure::Io(error)),
    };
    let mut chats = Vec::new();
    let mut errors = Vec::new();
    let mut markers = SurrogateMarkers::default();
    for entry in entries {
        let entry = entry.map_err(Failure::Io)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else {
            continue;
        };
        if !valid_id(id) {
            continue;
        }
        let mut reserved = markers.reserved_markers();
        value_characters(&Value::Array(chats.clone()), &mut reserved);
        match read_chat(root, id, &reserved) {
            Ok(Some((mut chat, chat_markers))) => {
                if let Some(object) = chat.as_object_mut() {
                    object.remove("messages");
                }
                markers.extend(chat_markers);
                value_characters(&chat, &mut reserved);
                reserved.extend(markers.reserved_markers());
                chats.push(chat);
            }
            Ok(None) => {}
            Err(Failure::Chat(error)) => errors.push(json!({"id":id,"error":error.message})),
            Err(Failure::Io(error)) => return Err(Failure::Io(error)),
        }
    }
    chats.sort_by(|left, right| {
        right
            .get("updatedAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .cmp(
                left.get("updatedAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
    });
    Ok((json!({"chats":chats,"errors":errors}), markers))
}

fn clean_messages(input: Option<&Value>) -> Result<Vec<Value>, String> {
    let Some(messages) = input.and_then(Value::as_array) else {
        return Err("Invalid conversation messages".to_owned());
    };
    if messages.len() > 2_000 {
        return Err("Invalid conversation messages".to_owned());
    }
    messages
        .iter()
        .map(|message| {
            let Some(message) = message.as_object() else {
                return Err("Invalid message role".to_owned());
            };
            let Some(role @ ("user" | "assistant")) = message.get("role").and_then(Value::as_str)
            else {
                return Err("Invalid message role".to_owned());
            };
            let parts = message
                .get("parts")
                .and_then(Value::as_array)
                .cloned()
                .or_else(|| {
                    message
                        .get("content")
                        .and_then(Value::as_str)
                        .map(|text| vec![json!({"type":"text","text":text})])
                })
                .ok_or_else(|| "Invalid message parts".to_owned())?;
            let mut cleaned = Vec::new();
            for part in parts {
                let Some(part) = part.as_object() else {
                    return Err("Invalid message part".to_owned());
                };
                let kind = part.get("type").and_then(Value::as_str);
                match kind {
                    Some("text" | "note") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            cleaned.push(json!({"type":kind,"text":text}));
                        } else {
                            return Err("Invalid message part".to_owned());
                        }
                    }
                    Some("card") => {
                        if let Some(job_id) = part.get("jobId").and_then(Value::as_str) {
                            cleaned.push(json!({"type":"card","jobId":job_id}));
                        } else {
                            return Err("Invalid message part".to_owned());
                        }
                    }
                    Some("batch") => {
                        let batch_id = part.get("batchId").and_then(Value::as_str);
                        let job_ids = part.get("jobIds").and_then(Value::as_array);
                        if let (Some(batch_id), Some(job_ids)) = (batch_id, job_ids)
                            && job_ids.iter().all(Value::is_string)
                        {
                            cleaned
                                .push(json!({"type":"batch","batchId":batch_id,"jobIds":job_ids}));
                        } else {
                            return Err("Invalid message part".to_owned());
                        }
                    }
                    Some("confirm") => {
                        clean_confirmation(part, &mut cleaned)?;
                    }
                    _ => return Err("Invalid message part".to_owned()),
                }
            }
            Ok(json!({"role":role,"parts":cleaned}))
        })
        .collect()
}

fn clean_confirmation(part: &Map<String, Value>, output: &mut Vec<Value>) -> Result<(), String> {
    let state = part.get("state").and_then(Value::as_str);
    let summary = part.get("summary").and_then(Value::as_str);
    if let (Some(status_change), Some(summary), Some(state)) = (
        part.get("statusChange").and_then(Value::as_object),
        summary,
        state,
    ) && let (Some(number), Some(status)) = (
        status_change.get("n").and_then(Value::as_str),
        status_change.get("status").and_then(Value::as_str),
    ) && ["saving", "failed", "unconfirmed", "done"].contains(&state)
    {
        let mapped_state = match state {
            "done" => "saved",
            "failed" => "failed",
            _ => "unconfirmed",
        };
        let detail = match state {
            "done" => String::new(),
            "failed" => {
                let message = part
                    .get("message")
                    .and_then(Value::as_str)
                    .map(strip_final_period)
                    .map(|message| format!(": {message}"))
                    .unwrap_or_default();
                format!("{message}; check current tracker status before a new request")
            }
            _ => "; check current tracker status before a new request".to_owned(),
        };
        output.push(json!({
            "type":"note",
            "text":format!("{summary} ({mapped_state}{detail}) [application #{number} → {status}]")
        }));
        return Ok(());
    }
    match state {
        Some("pending") => Ok(()),
        Some(state @ ("done" | "cancelled")) if summary.is_some() => {
            output.push(
                json!({"type":"note","text":format!("{} ({state})", summary.unwrap_or_default())}),
            );
            Ok(())
        }
        Some("not-started") if summary.is_some() => {
            output.push(json!({"type":"note","text":format!("{} (not started)", summary.unwrap_or_default())}));
            Ok(())
        }
        Some("saving") if summary.is_some() => {
            output.push(json!({"type":"note","text":format!("{} (unconfirmed: the write had not finished)", summary.unwrap_or_default())}));
            Ok(())
        }
        Some("failed") if summary.is_some() => {
            let detail = part
                .get("message")
                .and_then(Value::as_str)
                .map(strip_final_period)
                .map(|message| format!(": {message}"))
                .unwrap_or_default();
            output.push(json!({"type":"note","text":format!("{} (failed{detail})", summary.unwrap_or_default())}));
            Ok(())
        }
        _ => Err("Invalid message part".to_owned()),
    }
}

fn conversation_title(
    messages: &[Value],
    markers: &mut SurrogateMarkers,
    original_input: &Value,
) -> Result<String, Failure> {
    let text = messages
        .iter()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .and_then(|message| message.get("parts"))
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let title = take_utf16_units(js_trim(&text), 80, markers, original_input)?;
    if title.is_empty() {
        Ok("New chat".to_owned())
    } else {
        Ok(title)
    }
}

fn take_utf16_units(
    value: &str,
    max: usize,
    markers: &mut SurrogateMarkers,
    original_input: &Value,
) -> Result<String, Failure> {
    let mut units = 0;
    let mut output = String::new();
    for character in value.chars() {
        let width = character.len_utf16();
        if units + width > max {
            if units < max && width == 2 {
                let point = character as u32 - 0x1_0000;
                let high = 0xD800 + ((point >> 10) as u16);
                let marker = markers
                    .marker_for_output(high, original_input)
                    .map_err(|_| Failure::Io(io::Error::other("could not preserve chat title")))?;
                output.push(marker);
            }
            break;
        }
        units += width;
        output.push(character);
    }
    Ok(output)
}

fn valid_writer(writer: &str) -> bool {
    (1..=64).contains(&writer.len())
        && writer
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn safe_integer(value: &Value) -> Option<u64> {
    let number = value_as_number(value)?;
    if !number.is_finite() || number.fract() != 0.0 || !(0.0..=MAX_SAFE_INTEGER).contains(&number) {
        return None;
    }
    Some(number as u64)
}

fn value_as_number(value: &Value) -> Option<f64> {
    value.as_f64()
}

fn js_number(value: &str) -> f64 {
    let value = js_trim(value);
    if value.is_empty() {
        return 0.0;
    }
    match value {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(digits) = value.strip_prefix(prefix) {
            return u64::from_str_radix(digits, radix)
                .map(|number| number as f64)
                .unwrap_or(f64::NAN);
        }
    }
    value.parse().unwrap_or(f64::NAN)
}

fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23]
            .into_iter()
            .all(|index| bytes[index] == b'-')
        && bytes.iter().enumerate().all(|(index, byte)| {
            [8, 13, 18, 23].contains(&index)
                || byte.is_ascii_digit()
                || (b'a'..=b'f').contains(byte)
        })
}

fn chat_file(root: &Path, id: &str) -> Result<PathBuf, Failure> {
    if !valid_id(id) {
        return Err(ChatError::bad("Invalid conversation id").into());
    }
    Ok(root
        .join(".career-ops-web/chats")
        .join(format!("{id}.json")))
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

fn json_response(value: &Value, markers: &SurrogateMarkers) -> Response {
    match serialize_json_with_surrogates(value, markers, false) {
        Ok(body) => {
            let mut response = Response::new(Body::from(body));
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        }
        Err(_) => failure(Failure::Io(io::Error::other("JSON serialization failed"))),
    }
}

fn serialized_string(value: &str, markers: &SurrogateMarkers) -> Option<Vec<u8>> {
    serialize_json_with_surrogates(&Value::String(value.to_owned()), markers, false).ok()
}

fn value_characters(value: &Value, output: &mut std::collections::HashSet<char>) {
    match value {
        Value::String(value) => output.extend(value.chars()),
        Value::Array(values) => {
            for value in values {
                value_characters(value, output);
            }
        }
        Value::Object(object) => {
            for (key, value) in object {
                output.extend(key.chars());
                value_characters(value, output);
            }
        }
        _ => {}
    }
}

fn query_param(request: &Request<Body>, name: &str) -> Option<String> {
    url::form_urlencoded::parse(request.uri().query()?.as_bytes())
        .find_map(|(key, value)| (key == name).then(|| value.into_owned()))
}

fn data_root(state: &AppState) -> Result<PathBuf, Failure> {
    state.data_root.clone().ok_or_else(|| {
        ChatError::new(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        )
        .into()
    })
}

fn write_chat_atomic(file: &Path, content: &[u8]) -> io::Result<()> {
    let parent = file
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "chat path has no parent"))?;
    let file_name = file.file_name().unwrap_or_default().to_string_lossy();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(
        "{file_name}.{}.{}.{}.tmp",
        std::process::id(),
        timestamp,
        sequence
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut handle = options.open(&temp)?;
        handle.write_all(content)?;
        drop(handle);
        replace_file(&temp, file)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn strip_final_period(value: &str) -> &str {
    let trimmed_end = value
        .trim_end_matches(|character: char| character.is_whitespace() || character == '\u{feff}');
    if let Some(value) = trimmed_end.strip_suffix('.') {
        value
    } else {
        value
    }
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
}

fn damaged_chat(id: &str) -> Failure {
    ChatError::new(
        StatusCode::CONFLICT,
        format!("Conversation {id} is damaged; its file was not changed"),
    )
    .into()
}

fn lock_failure(error: NonwaitingLockError) -> Failure {
    match error {
        NonwaitingLockError::Busy => {
            ChatError::new(StatusCode::CONFLICT, "Conversation is busy; retry saving").into()
        }
        NonwaitingLockError::Io(error) => Failure::Io(error),
    }
}

fn failure(error: Failure) -> Response {
    match error {
        Failure::Chat(error) => {
            (error.status, axum::Json(json!({"error":error.message}))).into_response()
        }
        Failure::Io(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error":"Could not access conversation history"})),
        )
            .into_response(),
    }
}

struct ChatError {
    status: StatusCode,
    message: String,
}

impl ChatError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
}

enum Failure {
    Chat(ChatError),
    Io(io::Error),
}

struct SaveRequest<'a> {
    id: &'a str,
    revision: u64,
    supplied_title: Option<String>,
    writer: Option<String>,
    sequence: Option<u64>,
    messages: Vec<Value>,
    markers: SurrogateMarkers,
    original_input: &'a Value,
    reserved: std::collections::HashSet<char>,
}

impl From<ChatError> for Failure {
    fn from(error: ChatError) -> Self {
        Self::Chat(error)
    }
}
