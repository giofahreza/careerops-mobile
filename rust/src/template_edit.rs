use std::{
    fs::{self, DirBuilder, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde_json::{Value as JsonValue, json};
use serde_yaml_ng::Value as YamlValue;
use sha2::{Digest, Sha256};

use crate::{
    AppState, profile,
    storage::{atomic_write_with_backup, decode_utf8_lossy},
    template_catalog::{self, Template},
};

const MAX_TEMPLATE_BYTES: usize = 512 * 1024;
const BAD_JSON: &str = "bad json";
const NOT_FOUND: &str = "Template not found";
const SHIPPED_REFUSAL: &str = "Only your own templates can be edited. Duplicate this one first.";
const FILE_LINK_REFUSAL: &str =
    "This template is a link to another file, so it is changed where that file lives, not here.";
const FOLDER_LINK_REFUSAL: &str =
    "This template is in a linked folder, so it is changed where it lives, not here.";
const STALE_REFUSAL: &str =
    "This template changed since you opened it. Reload it, then apply your edit again.";
const DEFAULT_UNKNOWN: &str = "Your profile could not be read, so the default template is unknown. Fix the profile and try again.";
static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let query = request
        .uri()
        .query()
        .map(|query| url::form_urlencoded::parse(query.as_bytes()))
        .into_iter()
        .flatten();
    let mut kind = None;
    let mut name = None;
    for (key, value) in query {
        if key == "kind" && kind.is_none() {
            kind = Some(value.into_owned());
        } else if key == "name" && name.is_none() {
            name = Some(value.into_owned());
        }
    }
    let kind = match kind.as_deref().unwrap_or("cv") {
        "cv" => "cv",
        "cover" => "cover",
        _ => return error(StatusCode::BAD_REQUEST, "kind must be cv or cover"),
    };
    let name = name.unwrap_or_default();
    let (data_root, code_root) = match roots(&state) {
        Ok(roots) => roots,
        Err(response) => return response,
    };
    let template = match find_template(data_root, code_root, kind, &name) {
        Ok(template) => template,
        Err(failure) => return failure.into_response(),
    };
    if template.layer != "user" {
        return refusal(SHIPPED_REFUSAL, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let bytes = match fs::read(&template.path) {
        Ok(bytes) => bytes,
        Err(_) => return generic_failure(),
    };
    let text = decode_utf8_lossy(&bytes);
    Json(json!({"text": text, "version": version_of(&text)})).into_response()
}

pub async fn put(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let payload = match serde_json::from_slice::<JsonValue>(&bytes) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let kind = match payload.get("kind") {
        None | Some(JsonValue::Null) => "cv",
        Some(JsonValue::String(kind)) if kind == "cv" => "cv",
        Some(JsonValue::String(kind)) if kind == "cover" => "cover",
        _ => return error(StatusCode::BAD_REQUEST, "kind must be cv or cover"),
    };
    let name = payload
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let text = payload
        .get("text")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let version = payload
        .get("version")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();

    if text.len() > MAX_TEMPLATE_BYTES {
        return refusal(
            &format!(
                "The template is too large (limit {} KB).",
                MAX_TEMPLATE_BYTES / 1024
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }
    if text.contains('\0') {
        return refusal(
            "The template contains a NUL byte; it looks binary, not HTML.",
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }

    let (data_root, code_root) = match roots(&state) {
        Ok(roots) => roots,
        Err(response) => return response,
    };
    let template = match find_template(data_root, code_root, kind, name) {
        Ok(template) => template,
        Err(failure) => return failure.into_response(),
    };
    if template.layer != "user" {
        return refusal(SHIPPED_REFUSAL, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let user_dir = data_root.join("data/templates");
    match assert_owned_template(&template, &user_dir, true) {
        Ok(()) => {}
        Err(OwnershipError::Refusal(message)) => {
            return refusal(&message, StatusCode::UNPROCESSABLE_ENTITY);
        }
        Err(OwnershipError::Io) => return generic_failure(),
    }
    let current = match fs::read(&template.path) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(_) => return generic_failure(),
    };
    if version_of(&current) != version {
        return refusal(STALE_REFUSAL, StatusCode::CONFLICT);
    }

    let scratch = match Scratch::create() {
        Ok(scratch) => scratch,
        Err(_) => return generic_failure(),
    };
    let scratch_template = scratch
        .path
        .join(template.path.file_name().unwrap_or_default());
    if fs::write(&scratch_template, text).is_err() {
        return generic_failure();
    }
    let sections = template
        .path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sections");
    let scratch_sections = scratch.path.join("sections");
    match fs::symlink_metadata(&sections) {
        Ok(_) => {
            if copy_entry(&sections, &scratch_sections).is_err() {
                return generic_failure();
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return generic_failure(),
    }
    if let Err(message) = template_catalog::validate_selectable_template(&scratch_template, kind) {
        return refusal(&message, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // The source resolver and scratch validation above perform asynchronous filesystem work.
    // Recheck synchronously immediately before the atomic replacement so two saves using the
    // same version cannot both overwrite one another.
    let latest = match fs::read(&template.path) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(_) => return generic_failure(),
    };
    if version_of(&latest) != version {
        return refusal(STALE_REFUSAL, StatusCode::CONFLICT);
    }
    if atomic_write_with_backup(&template.path, text.as_bytes()).is_err() {
        return generic_failure();
    }
    Json(json!({"ok": true, "version": version_of(text)})).into_response()
}

pub async fn duplicate(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let payload = match serde_json::from_slice::<JsonValue>(&bytes) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let kind = match payload.get("kind") {
        None | Some(JsonValue::Null) => "cv",
        Some(JsonValue::String(kind)) if kind == "cv" => "cv",
        Some(JsonValue::String(kind)) if kind == "cover" => "cover",
        _ => return error(StatusCode::BAD_REQUEST, "kind must be cv or cover"),
    };
    let from = payload
        .get("from")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let name = payload
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    if !valid_template_name(name) {
        return refusal(
            "Template name must be lowercase letters and digits joined by single hyphens, at most 40 characters, and not \"standard\".",
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }
    let (data_root, code_root) = match roots(&state) {
        Ok(roots) => roots,
        Err(response) => return response,
    };
    let templates = match template_catalog::discover_templates(data_root, code_root, kind) {
        Ok(templates) => templates,
        Err(_) => return generic_failure(),
    };
    let Some(source) = templates.get(from).cloned() else {
        return error(StatusCode::NOT_FOUND, &missing_message(from));
    };
    let source_text = match fs::read(&source.path) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(_) => return generic_failure(),
    };
    if let Err(message) = template_catalog::validate_selectable_template(&source.path, kind) {
        return refusal(
            &format!("That template cannot be copied because it does not resolve: {message}"),
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }
    if templates.contains_key(name) {
        return refusal(
            &format!("A template named \"{name}\" already exists."),
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }

    let prefix = if kind == "cv" {
        "cv-template"
    } else {
        "cover-letter-template"
    };
    let filename = format!("{prefix}.{name}.html");
    let text = retitle_manifest_name(&source_text, from, name);
    let user_dir = data_root.join("data/templates");
    if fs::create_dir_all(&user_dir).is_err() {
        return generic_failure();
    }
    let system_dir = code_root.join("templates");
    let source_layer_dir = if source.layer == "user" {
        &user_dir
    } else {
        &system_dir
    };
    let is_pack = source.path.parent() != Some(source_layer_dir.as_path());
    if is_pack {
        let destination = user_dir.join(name);
        match fs::create_dir(&destination) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return refusal(
                    &format!("A folder named \"{name}\" already exists in your templates."),
                    StatusCode::UNPROCESSABLE_ENTITY,
                );
            }
            Err(_) => return generic_failure(),
        }
        let result = (|| {
            write_new_file(&destination.join(&filename), text.as_bytes())?;
            let sections = source
                .path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("sections");
            match fs::symlink_metadata(&sections) {
                Ok(_) => copy_entry(&sections, &destination.join("sections"))?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            Ok::<(), io::Error>(())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&destination);
            return generic_failure();
        }
    } else {
        let destination = user_dir.join(filename);
        if write_new_file(&destination, text.as_bytes()).is_err() {
            return generic_failure();
        }
    }
    Json(json!({"ok": true, "name": name})).into_response()
}

pub async fn delete(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let payload = match serde_json::from_slice::<JsonValue>(&bytes) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let kind = match payload.get("kind") {
        None | Some(JsonValue::Null) => "cv",
        Some(JsonValue::String(kind)) if kind == "cv" => "cv",
        Some(JsonValue::String(kind)) if kind == "cover" => "cover",
        _ => return error(StatusCode::BAD_REQUEST, "kind must be cv or cover"),
    };
    let name = payload
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let (data_root, code_root) = match roots(&state) {
        Ok(roots) => roots,
        Err(response) => return response,
    };
    let template = match find_template(data_root, code_root, kind, name) {
        Ok(template) => template,
        Err(failure) => return failure.into_response(),
    };
    if template.layer != "user" {
        return refusal(SHIPPED_REFUSAL, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let user_dir = data_root.join("data/templates");
    match assert_owned_template(&template, &user_dir, false) {
        Ok(()) => {}
        Err(OwnershipError::Refusal(message)) => {
            return refusal(&message, StatusCode::UNPROCESSABLE_ENTITY);
        }
        Err(OwnershipError::Io) => return generic_failure(),
    }
    let default_name =
        match profile_default_name(data_root, state.profile_override.as_deref(), kind) {
            Ok(default_name) => default_name,
            Err(()) => return refusal(DEFAULT_UNKNOWN, StatusCode::CONFLICT),
        };
    if default_name.as_deref().unwrap_or("standard") == name {
        return refusal(
            "This is your default template. Make another one the default first.",
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }

    let system_dir = code_root.join("templates");
    let source_layer_dir = if template.layer == "user" {
        &user_dir
    } else {
        &system_dir
    };
    let is_pack = template.path.parent() != Some(source_layer_dir.as_path());
    if fs::remove_file(&template.path).is_err() {
        return generic_failure();
    }
    let parent = template.path.parent().unwrap_or_else(|| Path::new("."));
    if is_pack && parent != user_dir {
        let entries = match fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(_) => return generic_failure(),
        };
        let has_other_template = entries.flatten().any(|entry| {
            let filename = entry.file_name().to_string_lossy().into_owned();
            filename == "cv-template"
                || filename == "cover-letter-template"
                || filename.starts_with("cv-template.")
                || filename.starts_with("cover-letter-template.")
        });
        if !has_other_template {
            if remove_path_force(&parent.join("sections")).is_err() {
                return generic_failure();
            }
            if let Err(error) = fs::remove_dir(parent)
                && !matches!(
                    error.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                )
            {
                return generic_failure();
            }
        }
    }
    Json(json!({"ok": true})).into_response()
}

pub async fn rename(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let payload = match serde_json::from_slice::<JsonValue>(&bytes) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let kind = match payload.get("kind") {
        None | Some(JsonValue::Null) => "cv",
        Some(JsonValue::String(kind)) if kind == "cv" => "cv",
        Some(JsonValue::String(kind)) if kind == "cover" => "cover",
        _ => return error(StatusCode::BAD_REQUEST, "kind must be cv or cover"),
    };
    let name = payload
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let to = payload
        .get("to")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    if !valid_template_name(to) {
        return refusal(
            "Template name must be lowercase letters and digits joined by single hyphens, at most 40 characters, and not \"standard\".",
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    }
    let (data_root, code_root) = match roots(&state) {
        Ok(roots) => roots,
        Err(response) => return response,
    };
    // The legacy route reads the strict default before moving anything, so an
    // unreadable or malformed profile cannot strand a renamed default.
    let default_name =
        match profile_default_name(data_root, state.profile_override.as_deref(), kind) {
            Ok(default_name) => default_name,
            Err(()) => return refusal(DEFAULT_UNKNOWN, StatusCode::CONFLICT),
        };
    let was_default = default_name.as_deref().unwrap_or("standard") == name;
    if let Err(failure) = move_template(data_root, code_root, kind, name, to) {
        return failure.into_response();
    }
    if was_default
        && update_profile_default(data_root, state.profile_override.as_deref(), kind, to).is_err()
    {
        if move_template(data_root, code_root, kind, to, name).is_err() {
            return refusal(
                &format!(
                    "Renamed to \"{to}\", but the profile still names \"{name}\" and the file could not be put back."
                ),
                StatusCode::CONFLICT,
            );
        }
        return refusal(
            "Nothing was renamed: the profile could not be updated.",
            StatusCode::CONFLICT,
        );
    }
    Json(json!({"ok": true, "name": to, "wasDefault": was_default})).into_response()
}

fn move_template(
    data_root: &Path,
    code_root: &Path,
    kind: &str,
    from: &str,
    to: &str,
) -> Result<(), EditFailure> {
    if !valid_template_name(to) {
        return Err(EditFailure::Refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Template name must be lowercase letters and digits joined by single hyphens, at most 40 characters, and not \"standard\".".to_owned(),
        ));
    }
    let templates = template_catalog::discover_templates(data_root, code_root, kind)
        .map_err(|_| EditFailure::Internal)?;
    let template = templates
        .get(from)
        .cloned()
        .ok_or_else(|| EditFailure::Refusal(StatusCode::NOT_FOUND, missing_message(from)))?;
    if template.layer != "user" {
        return Err(EditFailure::Refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            SHIPPED_REFUSAL.to_owned(),
        ));
    }
    let user_dir = data_root.join("data/templates");
    match assert_owned_template(&template, &user_dir, false) {
        Ok(()) => {}
        Err(OwnershipError::Refusal(message)) => {
            return Err(EditFailure::Refusal(
                StatusCode::UNPROCESSABLE_ENTITY,
                message,
            ));
        }
        Err(OwnershipError::Io) => return Err(EditFailure::Internal),
    }
    if templates.contains_key(to) {
        return Err(EditFailure::Refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("A template named \"{to}\" already exists."),
        ));
    }
    let bytes = fs::read(&template.path).map_err(|_| EditFailure::Internal)?;
    let text = retitle_manifest_name(&decode_utf8_lossy(&bytes), from, to);
    let prefix = if kind == "cv" {
        "cv-template"
    } else {
        "cover-letter-template"
    };
    let next = template
        .path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{prefix}.{to}.html"));
    write_new_file(&next, text.as_bytes()).map_err(|_| EditFailure::Internal)?;
    fs::remove_file(&template.path).map_err(|_| EditFailure::Internal)?;
    Ok(())
}

fn update_profile_default(
    data_root: &Path,
    profile_override: Option<&Path>,
    kind: &str,
    name: &str,
) -> Result<(), ()> {
    let path = profile::profile_path(data_root, profile_override);
    let bytes = fs::read(&path).map_err(|_| ())?;
    let source = decode_utf8_lossy(&bytes);
    let section = if kind == "cv" { "cv" } else { "cover_letter" };
    let updated =
        template_catalog::profile_with_template(&source, section, name).map_err(|_| ())?;
    let target = crate::storage::resolve_user_file_write_target(&path).map_err(|_| ())?;
    atomic_write_with_backup(&target, updated.as_bytes()).map_err(|_| ())?;
    Ok(())
}

fn roots(state: &AppState) -> Result<(&Path, &Path), Response> {
    let Some(data_root) = state.data_root.as_deref() else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        ));
    };
    Ok((data_root, state.code_root.as_deref().unwrap_or(data_root)))
}

fn find_template(
    data_root: &Path,
    code_root: &Path,
    kind: &str,
    name: &str,
) -> Result<Template, EditFailure> {
    let templates = template_catalog::discover_templates(data_root, code_root, kind)
        .map_err(|_| EditFailure::Internal)?;
    templates
        .get(name)
        .cloned()
        .ok_or_else(|| EditFailure::Refusal(StatusCode::NOT_FOUND, missing_message(name)))
}

fn missing_message(name: &str) -> String {
    format!("{NOT_FOUND}: {}", name.chars().take(80).collect::<String>())
}

fn version_of(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn assert_owned_template(
    template: &Template,
    user_dir: &Path,
    file: bool,
) -> Result<(), OwnershipError> {
    if file {
        let metadata = fs::symlink_metadata(&template.path).map_err(|_| OwnershipError::Io)?;
        if metadata.file_type().is_symlink() {
            return Err(OwnershipError::Refusal(FILE_LINK_REFUSAL.to_owned()));
        }
    }
    let root = fs::canonicalize(user_dir).map_err(|_| OwnershipError::Io)?;
    let target = if file {
        fs::canonicalize(&template.path).map_err(|_| OwnershipError::Io)?
    } else {
        fs::canonicalize(template.path.parent().unwrap_or_else(|| Path::new(".")))
            .map_err(|_| OwnershipError::Io)?
    };
    if !target.starts_with(&root) {
        return Err(OwnershipError::Refusal(FOLDER_LINK_REFUSAL.to_owned()));
    }
    Ok(())
}

fn copy_entry(source: &Path, destination: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return copy_symlink(source, destination);
    }
    if file_type.is_dir() {
        fs::create_dir(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_entry(&entry.path(), &destination.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if file_type.is_file() {
        fs::copy(source, destination)?;
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "template partial is not a regular file or directory",
    ))
}

fn write_new_file(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    use std::io::Write;
    file.write_all(content)
}

fn valid_template_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 40 || name == "standard" {
        return false;
    }
    let mut previous_hyphen = true;
    for byte in name.bytes() {
        if byte == b'-' {
            if previous_hyphen {
                return false;
            }
            previous_hyphen = true;
        } else if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            previous_hyphen = false;
        } else {
            return false;
        }
    }
    !previous_hyphen
}

fn retitle_manifest_name(source: &str, from: &str, to: &str) -> String {
    static META_NAME: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let regex = META_NAME.get_or_init(|| {
        Regex::new(r"(?ms)(<!--\s*career-ops-template[\s\S]*?^name:[ \t]*)([^\r\n]*)")
            .expect("valid template retitle regex")
    });
    let Some(captures) = regex.captures(source) else {
        return source.to_owned();
    };
    let Some(shown) = captures.get(2) else {
        return source.to_owned();
    };
    if shown.as_str().trim() != prettify_template_name(from) {
        return source.to_owned();
    }
    let mut result = source.to_owned();
    result.replace_range(shown.start()..shown.end(), &prettify_template_name(to));
    result
}

fn prettify_template_name(name: &str) -> String {
    name.split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn profile_default_name(
    data_root: &Path,
    profile_override: Option<&Path>,
    kind: &str,
) -> Result<Option<String>, ()> {
    let file = profile::profile_path(data_root, profile_override);
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let source = decode_utf8_lossy(&bytes);
    let parsed = profile::parse_yaml(&source).map_err(|_| ())?;
    let section = if kind == "cv" { "cv" } else { "cover_letter" };
    let Some(value) = parsed
        .as_mapping()
        .and_then(|mapping| mapping.get(YamlValue::String(section.to_owned())))
        .and_then(|value| value.as_mapping())
        .and_then(|mapping| mapping.get(YamlValue::String("template".to_owned())))
        .and_then(YamlValue::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(template_catalog::kebab(value)))
}

fn remove_path_force(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(unix)]
fn copy_symlink(source: &Path, destination: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(source)?, destination)
}

#[cfg(windows)]
fn copy_symlink(source: &Path, destination: &Path) -> io::Result<()> {
    let target = fs::read_link(source)?;
    let absolute = if target.is_absolute() {
        target.clone()
    } else {
        source
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(&target)
    };
    if fs::metadata(absolute).is_ok_and(|metadata| metadata.is_dir()) {
        std::os::windows::fs::symlink_dir(target, destination)
    } else {
        std::os::windows::fs::symlink_file(target, destination)
    }
}

#[cfg(not(any(unix, windows)))]
fn copy_symlink(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symlinks are unsupported on this target",
    ))
}

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn create() -> io::Result<Self> {
        let root = std::env::temp_dir();
        for _ in 0..8 {
            let id = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!("template-edit-{}-{id}", std::process::id()));
            let result = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    let mut builder = DirBuilder::new();
                    builder.mode(0o700);
                    builder.create(&path)
                }
                #[cfg(not(unix))]
                {
                    DirBuilder::new().create(&path)
                }
            };
            match result {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not reserve a template validation directory",
        ))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug)]
enum OwnershipError {
    Refusal(String),
    Io,
}

#[derive(Debug)]
enum EditFailure {
    Refusal(StatusCode, String),
    Internal,
}

impl EditFailure {
    fn into_response(self) -> Response {
        match self {
            Self::Refusal(status, message) => error(status, &message),
            Self::Internal => generic_failure(),
        }
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn refusal(message: &str, status: StatusCode) -> Response {
    error(status, message)
}

fn generic_failure() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not complete that.",
    )
}
