use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::OnceLock,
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
use serde_yaml_ng::{Mapping, Value as YamlValue};

use crate::{
    AppState, profile,
    storage::{atomic_write_with_backup, decode_utf8_lossy, resolve_user_file_write_target},
};

const BASE_TEMPLATE: &str = "standard";
const BAD_JSON: &str = "bad json";
const PROFILE_MISSING: &str =
    "There is no config/profile.yml yet. Finish setup first, then choose a template.";
const PROFILE_READ_FAILED: &str = "config/profile.yml could not be read.";
const PROFILE_COMMENT_REFUSAL: &str = "config/profile.yml has comments and a layout this edit cannot place without dropping them (for example cv written as { template: ... }). Set the template in the file by hand, or write that section as an indented block.";
static USER_TEMPLATE_PLACEHOLDERS: OnceLock<Regex> = OnceLock::new();

pub(crate) fn doctor_user_template_warning(data_root: &Path, code_root: &Path) -> Option<String> {
    let checkout_templates = code_root.join("templates");
    let system_dir = if checkout_templates.join("cv-template.html").exists() {
        checkout_templates
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../career-ops-1.41.0/templates")
    };
    let user_dir = data_root.join("data/templates");
    let (count, fixes) = match audit_user_templates(&system_dir, &user_dir) {
        Ok(result) => result,
        Err(error) => {
            return Some(format!("data/templates: could not be audited ({error})"));
        }
    };
    if count == 0 {
        return None;
    }
    let label = format!(
        "data/templates: {count} template{} need{} attention",
        if count == 1 { "" } else { "s" },
        if count == 1 { "s" } else { "" },
    );
    Some(format!("{label}\n→ {}", fixes.join("\n  ")))
}

fn audit_user_templates(
    system_dir: &Path,
    user_dir: &Path,
) -> Result<(usize, Vec<String>), String> {
    let mut count = 0;
    let mut fixes = Vec::new();
    for (kind, prefix, kind_label) in [
        ("cv", "cv-template", "CV"),
        ("cover", "cover-letter-template", "cover-letter"),
    ] {
        let system = discover_layer(system_dir, prefix, "system")?;
        let core = core_template_slots(&system)?;
        let user = discover_layer(user_dir, prefix, "user")?;
        let mut entries = user.into_values().collect::<Vec<_>>();
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        for entry in entries {
            let filename = entry.path.file_name().unwrap_or_default().to_string_lossy();
            let normalized = kebab(&entry.name);
            let mut problems = Vec::new();
            if normalized != entry.name {
                problems.push(format!(
                    "{filename}: no name selects this file: names are normalized to \"{normalized}\". Rename it to {prefix}.{normalized}.html"
                ));
            } else if let Err(detail) = validate_selectable_template(&entry.path, kind) {
                problems.push(format!("{filename}: {detail}"));
            }
            if let Some(core) = &core {
                let have = template_placeholders(&entry.path)?;
                let mut missing = core.difference(&have).cloned().collect::<Vec<_>>();
                missing.sort();
                if !missing.is_empty() {
                    let slots = missing
                        .iter()
                        .map(|slot| format!("{{{{{slot}}}}}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    problems.push(format!(
                        "{filename}: lacks {slots}, which every shipped {kind_label} variant keeps"
                    ));
                }
            }
            if !problems.is_empty() {
                count += 1;
                fixes.extend(problems);
            }
        }
    }
    Ok((count, fixes))
}

fn core_template_slots(
    system: &HashMap<String, Template>,
) -> Result<Option<HashSet<String>>, String> {
    let Some(base) = system.get(BASE_TEMPLATE) else {
        return Ok(None);
    };
    let variants = system
        .values()
        .filter(|template| template.name != BASE_TEMPLATE)
        .collect::<Vec<_>>();
    if variants.is_empty() {
        return Ok(None);
    }
    let mut core = template_placeholders(&base.path)?;
    for variant in variants {
        let slots = template_placeholders(&variant.path)?;
        core.retain(|slot| slots.contains(slot));
    }
    Ok(Some(core))
}

fn template_placeholders(path: &Path) -> Result<HashSet<String>, String> {
    let source = decode_utf8_lossy(&fs::read(path).map_err(|error| error.to_string())?);
    let expression = USER_TEMPLATE_PLACEHOLDERS
        .get_or_init(|| Regex::new(r"\{\{([A-Z_]+)\}\}").expect("valid placeholder regex"));
    Ok(expression
        .captures_iter(&source)
        .filter_map(|capture| capture.get(1).map(|name| name.as_str().to_owned()))
        .collect())
}

#[derive(Clone, Debug)]
pub(super) struct Template {
    pub(super) name: String,
    pub(super) display_name: String,
    pub(super) layer: &'static str,
    pub(super) path: PathBuf,
}

pub async fn get(
    State(state): State<AppState>,
    request: axum::http::Request<axum::body::Body>,
) -> Response {
    let kind = request
        .uri()
        .query()
        .map(|query| url::form_urlencoded::parse(query.as_bytes()))
        .into_iter()
        .flatten()
        .find_map(|(key, value)| (key == "kind").then(|| value.into_owned()))
        .unwrap_or_else(|| "cv".to_owned());
    let prefix = match kind.as_str() {
        "cv" => "cv-template",
        "cover" => "cover-letter-template",
        _ => return error(StatusCode::BAD_REQUEST, "kind must be cv or cover"),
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
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let system_dir = code_root.join("templates");
    let user_dir = data_root.join("data/templates");
    let mut templates = match discover_layer(&system_dir, prefix, "system") {
        Ok(templates) => templates,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    };
    if user_dir != system_dir {
        match discover_layer(&user_dir, prefix, "user") {
            Ok(user_templates) => templates.extend(user_templates),
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, &message),
        }
    }

    let profile_file = profile::profile_path(data_root, state.profile_override.as_deref());
    let section = if kind == "cv" { "cv" } else { "cover_letter" };
    let wanted = load_profile_default(&profile_file, section)
        .map(|name| kebab(&name))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| BASE_TEMPLATE.to_owned());
    let default_name = if templates.contains_key(&wanted) {
        wanted
    } else {
        BASE_TEMPLATE.to_owned()
    };

    let collator = crate::documents::default_collator();
    let mut templates = templates.into_values().collect::<Vec<_>>();
    templates.sort_by(|left, right| collator.compare(&left.name, &right.name));
    let result = templates
        .into_iter()
        .map(|template| {
            json!({
                "name": template.name,
                "displayName": template.display_name,
                "layer": template.layer,
                "isDefault": template.name == default_name,
            })
        })
        .collect::<Vec<_>>();
    Json(json!({"templates": result, "defaultName": default_name})).into_response()
}

pub async fn set_default(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let payload = match serde_json::from_slice::<JsonValue>(&bytes) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let name = payload
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let kind = match payload.get("kind") {
        None | Some(JsonValue::Null) => "cv",
        Some(JsonValue::String(kind)) => kind,
        Some(_) => "",
    };
    let (prefix, section, required) = match kind {
        "cv" => ("cv-template", "cv", ["NAME", "EXPERIENCE", "EDUCATION"]),
        "cover" => (
            "cover-letter-template",
            "cover_letter",
            ["NAME", "ROLE_TITLE", "OPENING"],
        ),
        _ => return error(StatusCode::BAD_REQUEST, "kind must be cv or cover"),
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
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let system_dir = code_root.join("templates");
    let user_dir = data_root.join("data/templates");
    let mut templates = match discover_layer(&system_dir, prefix, "system") {
        Ok(templates) => templates,
        Err(message) => return error(StatusCode::UNPROCESSABLE_ENTITY, &message),
    };
    if user_dir != system_dir {
        match discover_layer(&user_dir, prefix, "user") {
            Ok(user_templates) => templates.extend(user_templates),
            Err(message) => return error(StatusCode::UNPROCESSABLE_ENTITY, &message),
        }
    }
    let Some(template) = templates.get(name) else {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("Template not found: {}", truncate_chars(name, 80)),
        );
    };
    let source = match fs::read(&template.path) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(read_error) => {
            return error(StatusCode::UNPROCESSABLE_ENTITY, &format!("{}", read_error));
        }
    };
    let missing = required
        .iter()
        .filter(|placeholder| !source.contains(&format!("{{{{{placeholder}}}}}")))
        .map(|placeholder| format!("{{{{{placeholder}}}}}"))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!(
                "Template {} missing required placeholders: {}",
                template
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy(),
                missing.join(", ")
            ),
        );
    }
    if let Err(message) = validate_declared_sections(&template.path) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, &message);
    }

    let file = profile::profile_path(data_root, state.profile_override.as_deref());
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
            return error(StatusCode::CONFLICT, PROFILE_MISSING);
        }
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, PROFILE_READ_FAILED),
    };
    let source = decode_utf8_lossy(&bytes);
    let updated = match profile_with_template(&source, section, name) {
        Ok(updated) => updated,
        Err(message) => return error(StatusCode::CONFLICT, &message),
    };
    let target = match resolve_user_file_write_target(&file) {
        Ok(target) => target,
        Err(write_error) => return error(StatusCode::CONFLICT, &write_error.to_string()),
    };
    if let Err(write_error) = atomic_write_with_backup(&target, updated.as_bytes()) {
        return error(StatusCode::CONFLICT, &write_error.to_string());
    }
    Json(json!({"ok": true, "defaultName": name})).into_response()
}

pub(super) fn profile_with_template(
    source: &str,
    section: &str,
    name: &str,
) -> Result<String, String> {
    let parsed = profile::parse_yaml(source).map_err(|error| error.to_string())?;
    let mut profile = if parsed.is_null() {
        YamlValue::Mapping(Mapping::new())
    } else {
        parsed
    };
    let YamlValue::Mapping(settings) = &mut profile else {
        return Err(
            "config/profile.yml is not a mapping of settings; refusing to rewrite it.".to_owned(),
        );
    };
    let section_key = YamlValue::String(section.to_owned());
    let current = settings.remove(&section_key).unwrap_or(YamlValue::Null);
    let mut section_values = match current {
        YamlValue::Null => Mapping::new(),
        YamlValue::Mapping(mapping) => mapping,
        _ => {
            return Err(format!(
                "config/profile.yml has a {section} entry that is not a mapping; refusing to rewrite it."
            ));
        }
    };
    section_values.insert(
        YamlValue::String("template".to_owned()),
        YamlValue::String(name.to_owned()),
    );
    let mut patch_section = Mapping::new();
    patch_section.insert(
        YamlValue::String("template".to_owned()),
        YamlValue::String(name.to_owned()),
    );
    settings.insert(section_key.clone(), YamlValue::Mapping(section_values));
    let expected = profile.clone();
    let mut patch = Mapping::new();
    patch.insert(section_key, YamlValue::Mapping(patch_section));
    let patch = YamlValue::Mapping(patch);
    if let Some(text) = profile::patch_profile_text(source, &patch, &expected) {
        return Ok(text);
    }
    static COMMENT: OnceLock<Regex> = OnceLock::new();
    let comment = COMMENT.get_or_init(|| Regex::new(r"(?m)(^|\s)#").expect("valid regex"));
    if comment.is_match(source) {
        return Err(PROFILE_COMMENT_REFUSAL.to_owned());
    }
    profile::serialize_yaml(&expected).map_err(|error| error.to_string())
}

fn validate_declared_sections(template_path: &Path) -> Result<(), String> {
    const PARTIAL_SECTIONS: [&str; 7] = [
        "competencies",
        "experience",
        "projects",
        "education",
        "certifications",
        "awards",
        "skills",
    ];
    static MANIFEST: OnceLock<Regex> = OnceLock::new();
    static LINE: OnceLock<Regex> = OnceLock::new();
    let manifest = MANIFEST.get_or_init(|| {
        Regex::new(r"(?s)<!--\s*career-ops-template\s*(.*?)-->")
            .expect("valid template manifest regex")
    });
    let line = LINE.get_or_init(|| {
        Regex::new(r"(?i)^\s*([a-zA-Z_]+)\s*:\s*(.*?)\s*$")
            .expect("valid template manifest line regex")
    });
    let source = decode_utf8_lossy(&fs::read(template_path).map_err(|error| error.to_string())?);
    let Some(content) = manifest
        .captures(&source)
        .and_then(|captures| captures.get(1))
    else {
        return Ok(());
    };
    let mut declared: Option<String> = None;
    for raw_line in content.as_str().split('\n') {
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(captures) = line.captures(raw_line)
            && captures
                .get(1)
                .is_some_and(|key| key.as_str().eq_ignore_ascii_case("sections"))
        {
            declared = captures.get(2).map(|value| value.as_str().to_owned());
        }
    }
    let Some(raw) = declared else {
        return Ok(());
    };
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("all") {
        return check_partials(template_path, &PARTIAL_SECTIONS);
    }
    let sections = raw
        .split(|character: char| character.is_whitespace() || character == ',')
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();
    if sections.is_empty() {
        return Err(
            "manifest key \"sections\" is empty — write \"all\" or a list of section names"
                .to_owned(),
        );
    }
    let unknown = sections
        .iter()
        .filter(|name| !PARTIAL_SECTIONS.contains(&name.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if !unknown.is_empty() {
        return Err(format!(
            "manifest key \"sections\" names unknown section{}: {} (known: {}, or \"all\")",
            if unknown.len() == 1 { "" } else { "s" },
            unknown.join(", "),
            PARTIAL_SECTIONS.join(", ")
        ));
    }
    let selected = PARTIAL_SECTIONS
        .iter()
        .copied()
        .filter(|name| sections.iter().any(|section| section == name))
        .collect::<Vec<_>>();
    check_partials(template_path, &selected)
}

fn check_partials(template_path: &Path, sections: &[&str]) -> Result<(), String> {
    let directory = template_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sections");
    let missing = sections
        .iter()
        .filter(|name| !directory.join(format!("{name}.html")).exists())
        .map(|name| format!("sections/{name}.html"))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Template {} declares sections it does not ship: {}. A declared section must have a partial — add the file, or drop it from the manifest's \"sections\" list.",
        template_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        missing.join(", ")
    ))
}

pub(super) fn discover_templates(
    data_root: &Path,
    code_root: &Path,
    kind: &str,
) -> Result<HashMap<String, Template>, String> {
    let prefix = match kind {
        "cv" => "cv-template",
        "cover" => "cover-letter-template",
        _ => return Err("kind must be cv or cover".to_owned()),
    };
    let system_dir = code_root.join("templates");
    let user_dir = data_root.join("data/templates");
    let mut templates = discover_layer(&system_dir, prefix, "system")?;
    if user_dir != system_dir {
        templates.extend(discover_layer(&user_dir, prefix, "user")?);
    }
    Ok(templates)
}

pub(super) fn validate_selectable_template(path: &Path, kind: &str) -> Result<(), String> {
    let required = match kind {
        "cv" => ["NAME", "EXPERIENCE", "EDUCATION"],
        "cover" => ["NAME", "ROLE_TITLE", "OPENING"],
        _ => return Err("kind must be cv or cover".to_owned()),
    };
    let source = decode_utf8_lossy(&fs::read(path).map_err(|error| error.to_string())?);
    let missing = required
        .iter()
        .filter(|placeholder| !source.contains(&format!("{{{{{placeholder}}}}}")))
        .map(|placeholder| format!("{{{{{placeholder}}}}}"))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(format!(
            "Template {} missing required placeholders: {}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            missing.join(", ")
        ));
    }
    validate_declared_sections(path)
}

fn truncate_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

pub(super) fn discover_layer(
    directory: &Path,
    prefix: &str,
    layer: &'static str,
) -> Result<HashMap<String, Template>, String> {
    let top = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error.to_string()),
    };
    let top = top
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let mut templates = HashMap::new();
    for entry in &top {
        let filename = entry.file_name().to_string_lossy().into_owned();
        if let Some(name) = parse_filename(prefix, &filename) {
            claim_template(
                &mut templates,
                directory,
                name,
                directory.join(&filename),
                layer,
            )?;
        }
    }
    for entry in top {
        let pack_name = entry.file_name().to_string_lossy().into_owned();
        let pack_path = directory.join(&pack_name);
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        let is_pack = if file_type.is_dir() {
            true
        } else if file_type.is_symlink() {
            fs::metadata(&pack_path).is_ok_and(|metadata| metadata.is_dir())
        } else {
            false
        };
        if !is_pack {
            continue;
        }
        let inner = match fs::read_dir(&pack_path) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for file in inner.flatten() {
            let filename = file.file_name().to_string_lossy().into_owned();
            if let Some(name) = parse_filename(prefix, &filename) {
                claim_template(
                    &mut templates,
                    directory,
                    name,
                    pack_path.join(filename),
                    layer,
                )?;
            }
        }
    }
    Ok(templates)
}

fn claim_template(
    templates: &mut HashMap<String, Template>,
    layer_root: &Path,
    name: String,
    path: PathBuf,
    layer: &'static str,
) -> Result<(), String> {
    if let Some(previous) = templates.get(&name) {
        let relative = |path: &Path| {
            path.strip_prefix(layer_root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        };
        let mut paths = [relative(&previous.path), relative(&path)];
        paths.sort();
        return Err(format!(
            "Template name \"{name}\" is claimed by two files: {} and {}. A name must resolve to one template — rename one, or remove the one you no longer use.",
            paths[0], paths[1]
        ));
    }
    let display_name = read_display_name(&path).unwrap_or_else(|| prettify(&name));
    templates.insert(
        name.clone(),
        Template {
            name,
            display_name,
            layer,
            path,
        },
    );
    Ok(())
}

fn parse_filename(prefix: &str, filename: &str) -> Option<String> {
    if filename == format!("{prefix}.html") {
        return Some(BASE_TEMPLATE.to_owned());
    }
    let stem = filename.strip_prefix(prefix)?.strip_suffix(".html")?;
    let name = stem.strip_prefix('.')?;
    if !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        Some(name.to_owned())
    } else {
        None
    }
}

fn read_display_name(path: &Path) -> Option<String> {
    static META_BLOCK: OnceLock<Regex> = OnceLock::new();
    static META_LINE: OnceLock<Regex> = OnceLock::new();
    let block = META_BLOCK.get_or_init(|| {
        Regex::new(r"(?s)<!--\s*career-ops-template\s*(.*?)-->")
            .expect("valid template manifest block regex")
    });
    let line = META_LINE.get_or_init(|| {
        Regex::new(r"^\s*([a-zA-Z_]+)\s*:\s*(.*?)\s*$").expect("valid template manifest line regex")
    });
    let source = decode_utf8_lossy(&fs::read(path).ok()?);
    let content = block.captures(&source)?.get(1)?.as_str();
    for raw_line in content.split('\n') {
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let Some(captures) = line.captures(raw_line) else {
            continue;
        };
        if captures
            .get(1)
            .is_some_and(|key| key.as_str().eq_ignore_ascii_case("name"))
        {
            let value = captures
                .get(2)
                .map(|value| value.as_str().trim())
                .unwrap_or_default();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn prettify(name: &str) -> String {
    name.split('-')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn kebab(value: &str) -> String {
    let mut result = String::new();
    let mut separator = false;
    for character in value.trim().chars() {
        for lower in character.to_lowercase() {
            if lower.is_ascii_alphanumeric() {
                if separator && !result.is_empty() {
                    result.push('-');
                }
                result.push(lower);
                separator = false;
            } else {
                separator = true;
            }
        }
    }
    result
}

fn load_profile_default(profile_file: &Path, section: &str) -> Option<String> {
    let source = decode_utf8_lossy(&fs::read(profile_file).ok()?);
    let profile = profile::parse_yaml(&source).ok()?;
    let value = profile.get(section)?.get("template")?.as_str()?.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
