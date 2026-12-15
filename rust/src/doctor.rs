use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::Request,
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde::Serialize;
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value as YamlValue;

use crate::AppState;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoctorReport {
    available: bool,
    onboarding_needed: bool,
    missing: Vec<String>,
    unpersonalized: Vec<Unpersonalized>,
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugins: Option<Vec<DoctorPlugin>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin_config_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title_filter_conflicts: Option<Vec<crate::scan_feeds::TitleFilterConflict>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_cli: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cli_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    playwright_mcp: Option<std::collections::BTreeMap<String, bool>>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Unpersonalized {
    path: String,
    reason: String,
    impact: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoctorPlugin {
    id: String,
    hooks: Vec<String>,
    enabled: bool,
    missing_env: Vec<String>,
}

#[derive(Clone, Debug)]
struct PluginManifestSummary {
    id: String,
    hooks: Vec<String>,
    required_env: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShapeSetup {
    pub phase: &'static str,
    pub missing: Vec<String>,
    pub has_cv: bool,
    pub has_data: bool,
}

const EMPTY_YAML_REASON: &str = "has no settings (empty or only comments)";
static TEMPLATE_PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{[^{}\n]{2,60}\}").expect("valid template placeholder expression")
});

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    if let Some(message) = state.data_root_refusal.as_deref() {
        return Json(unsafe_root_report(message)).into_response();
    }
    let Some(data_root) = state.data_root.as_deref() else {
        return Json(DoctorReport::unavailable()).into_response();
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let env: HashMap<String, String> = std::env::vars().collect();
    let cli_override = request.uri().query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "cli")
            .map(|(_, value)| value.into_owned())
    });
    Json(report_with_portals_override(
        data_root,
        code_root,
        &env,
        state.portals_override.as_deref(),
        cli_override.as_deref(),
    ))
    .into_response()
}

impl DoctorReport {
    fn unavailable() -> Self {
        Self {
            available: false,
            ..Self::default()
        }
    }
}

fn unsafe_root_report(message: &str) -> DoctorReport {
    DoctorReport {
        available: true,
        onboarding_needed: true,
        missing: Vec::new(),
        unpersonalized: Vec::new(),
        warnings: vec![message.to_owned()],
        plugins: None,
        plugin_config_error: None,
        title_filter_conflicts: None,
        active_cli: None,
        cli_source: None,
        playwright_mcp: None,
    }
}

fn report(data_root: &Path, code_root: &Path, env: &HashMap<String, String>) -> DoctorReport {
    report_with_portals_override(data_root, code_root, env, None, None)
}

fn report_with_portals_override(
    data_root: &Path,
    code_root: &Path,
    env: &HashMap<String, String>,
    portals_override: Option<&Path>,
    cli_override: Option<&str>,
) -> DoctorReport {
    let profile = profile_path(data_root, env);
    let portals = portals_override
        .map(|path| {
            if path.is_absolute() {
                path.to_owned()
            } else {
                code_root.join(path)
            }
        })
        .unwrap_or_else(|| portals_path(data_root, code_root, env));
    let title_filter_conflicts = title_filter_conflicts(&portals);
    let prerequisites = [
        ("cv.md", data_root.join("cv.md"), false),
        ("config/profile.yml", profile, true),
        (
            "modes/_profile.md",
            data_root.join("modes/_profile.md"),
            false,
        ),
        ("portals.yml", portals, true),
    ];
    let mut missing = Vec::new();
    let mut empty_yaml = Vec::new();
    let doctor_mcp = crate::doctor_mcp::diagnose(data_root, code_root, env, cli_override);
    let mut warnings = doctor_mcp.warnings.clone();
    for (label, file, is_yaml) in prerequisites {
        if !file.exists() {
            missing.push(label.to_owned());
            continue;
        }
        if !is_yaml {
            continue;
        }
        match fs::read_to_string(&file) {
            Ok(contents) => match serde_yaml_ng::from_str::<YamlValue>(&contents) {
                Ok(YamlValue::Null) => empty_yaml.push(empty_yaml_row(label)),
                Ok(YamlValue::Mapping(mapping)) if mapping.is_empty() => {
                    empty_yaml.push(empty_yaml_row(label));
                }
                Ok(_) => {}
                Err(error) => {
                    let position = error
                        .location()
                        .map(|location| {
                            format!(" (line {}, column {})", location.line(), location.column())
                        })
                        .unwrap_or_default();
                    warnings.push(format!("{label}: invalid YAML{position}"));
                }
            },
            Err(_) => warnings.push(format!("{label}: YAML file could not be read")),
        }
    }
    warnings.extend(empty_yaml.iter().map(|row| {
        format!(
            "{} {} — {}\n→ Personalize it from cv.md before running evaluations.",
            row.path, row.reason, row.impact
        )
    }));
    if !title_filter_conflicts.is_empty() {
        warnings.push(title_filter_conflict_warning(&title_filter_conflicts));
    }
    let markdown_unpersonalized = unpersonalized_markdown_files(data_root, code_root);
    warnings.extend(
        markdown_unpersonalized
            .iter()
            .map(|row| format!("{} {} — {}", row.path, row.reason, row.impact)),
    );
    if let Some(warning) = cv_shape_warning(data_root) {
        warnings.push(warning);
    }
    if let Some(warning) =
        crate::template_catalog::doctor_user_template_warning(data_root, code_root)
    {
        warnings.push(warning);
    }
    let (plugins, plugin_config_error, plugin_warning) =
        plugin_diagnostics(data_root, code_root, env);
    if let Some(warning) = plugin_warning {
        warnings.push(warning);
    }
    let onboarding_needed = !missing.is_empty() || !empty_yaml.is_empty();
    let mut unpersonalized = empty_yaml;
    unpersonalized.extend(markdown_unpersonalized);
    DoctorReport {
        available: true,
        onboarding_needed,
        missing,
        unpersonalized,
        warnings,
        plugins: Some(plugins),
        plugin_config_error,
        title_filter_conflicts: (!title_filter_conflicts.is_empty())
            .then_some(title_filter_conflicts),
        active_cli: Some(doctor_mcp.active_cli),
        cli_source: Some(doctor_mcp.cli_source),
        playwright_mcp: Some(doctor_mcp.playwright_mcp),
    }
}

fn title_filter_conflicts(portals_path: &Path) -> Vec<crate::scan_feeds::TitleFilterConflict> {
    let Ok(source) = fs::read_to_string(portals_path) else {
        return Vec::new();
    };
    let Ok(config) = serde_yaml_ng::from_str::<YamlValue>(&source) else {
        return Vec::new();
    };
    let title_filter = config
        .as_mapping()
        .and_then(|config| config.get(YamlValue::String("title_filter".to_owned())));
    crate::scan_feeds::find_title_filter_conflicts(title_filter)
}

fn title_filter_conflict_warning(conflicts: &[crate::scan_feeds::TitleFilterConflict]) -> String {
    let count = conflicts.len();
    let plural = if count == 1 { "" } else { "s" };
    let mut fixes = Vec::with_capacity(count * 2);
    for conflict in conflicts {
        fixes.push(format!(
            "\"{}\" stands for \"{}\", which negative \"{}\" vetoes",
            conflict.positive, conflict.title, conflict.negative
        ));
        fixes.push(
            "ask your agent: \"which title_filter entries contradict each other?\"".to_owned(),
        );
    }
    format!(
        "title_filter: {count} positive{plural} never keeps a title\n→ {}",
        fixes.join("\n  ")
    )
}

fn plugin_diagnostics(
    data_root: &Path,
    code_root: &Path,
    env: &HashMap<String, String>,
) -> (Vec<DoctorPlugin>, Option<String>, Option<String>) {
    let manifests = discover_plugin_manifests(code_root, data_root);
    let config_path = data_root.join("config/plugins.yml");
    let (config, config_error) = match fs::read_to_string(&config_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (YamlValue::Null, None),
        Err(error) => (YamlValue::Null, Some(error.to_string())),
        Ok(source) => match serde_yaml_ng::from_str::<YamlValue>(&source) {
            Ok(config) => (config, None),
            Err(error) => (
                YamlValue::Null,
                Some(
                    error
                        .to_string()
                        .lines()
                        .next()
                        .unwrap_or("invalid YAML")
                        .to_owned(),
                ),
            ),
        },
    };
    let dotenv = |name: &str| crate::clis::read_dotenv_value(data_root, name);
    let plugins = manifests
        .iter()
        .map(|manifest| {
            let missing_env = manifest
                .required_env
                .iter()
                .filter(|name| {
                    !crate::clis::env_value(env, name, cfg!(windows))
                        .is_some_and(|value| !value.is_empty())
                        && !dotenv(name).is_some_and(|value| !value.is_empty())
                })
                .cloned()
                .collect::<Vec<_>>();
            let configured = plugin_enabled(&config, &manifest.id);
            DoctorPlugin {
                id: manifest.id.clone(),
                hooks: manifest.hooks.clone(),
                enabled: configured && missing_env.is_empty(),
                missing_env,
            }
        })
        .collect::<Vec<_>>();

    let warning = if let Some(error) = &config_error {
        (!manifests.is_empty()).then(|| {
            format!(
                "Plugins: config/plugins.yml did not parse ({error}) — every plugin below reads as off\n→ Fix the YAML in config/plugins.yml. Until then `plugins.mjs enable/disable` will refuse to write to it."
            )
        })
    } else {
        let mut lines = Vec::new();
        let mut fixes = Vec::new();
        for (manifest, status) in manifests.iter().zip(&plugins) {
            let configured = plugin_enabled(&config, &manifest.id);
            let state = if status.enabled {
                "enabled".to_owned()
            } else if configured {
                format!("missing {}", status.missing_env.join(", "))
            } else {
                "off".to_owned()
            };
            lines.push(format!("{} ({state})", manifest.id));
            if configured && !status.missing_env.is_empty() {
                if manifest.id == "gmail" {
                    fixes.push("gmail: You can skip Google setup. Paste the LinkedIn alert email on the dashboard, or run node linkedin-import.mjs.".to_owned());
                }
                fixes.push(format!(
                    "{}: add {} to .env",
                    manifest.id,
                    status.missing_env.join(", ")
                ));
            }
        }
        if fixes.is_empty() {
            None
        } else {
            Some(format!(
                "Plugins: {}\n→ {}",
                lines.join(", "),
                fixes.join("\n  ")
            ))
        }
    };
    (plugins, config_error, warning)
}

fn plugin_enabled(config: &YamlValue, id: &str) -> bool {
    let key = |value: &str| YamlValue::String(value.to_owned());
    config
        .as_mapping()
        .and_then(|mapping| mapping.get(key("plugins")))
        .and_then(YamlValue::as_mapping)
        .and_then(|plugins| plugins.get(key(id)))
        .and_then(YamlValue::as_mapping)
        .and_then(|plugin| plugin.get(key("enabled")))
        .and_then(YamlValue::as_bool)
        == Some(true)
}

fn discover_plugin_manifests(code_root: &Path, data_root: &Path) -> Vec<PluginManifestSummary> {
    let successor_ids = approved_plugin_successor_ids(code_root, data_root);
    let roots = [code_root.join("plugins"), data_root.join("plugins.local")];
    let mut found_ids = HashMap::<String, usize>::new();
    let mut manifests = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('_') || name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let is_directory = entry.file_type().is_ok_and(|kind| {
                kind.is_dir()
                    || (kind.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_dir()))
            });
            if !is_directory {
                continue;
            }
            let manifest_path = path.join("manifest.json");
            let Ok(source) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<JsonValue>(&source) else {
                continue;
            };
            let Some(manifest) = validate_plugin_manifest(&value, &path, &name) else {
                continue;
            };
            if let Some(index) = found_ids.get(&manifest.id).copied() {
                if successor_ids.contains(&manifest.id) {
                    manifests[index] = manifest;
                }
                continue;
            }
            found_ids.insert(manifest.id.clone(), manifests.len());
            manifests.push(manifest);
        }
    }
    manifests
}

fn approved_plugin_successor_ids(code_root: &Path, data_root: &Path) -> HashSet<String> {
    let registry_root = if code_root.join("plugins-registry").exists()
        || code_root.join("plugins-registry.json").exists()
    {
        code_root.to_path_buf()
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")))
            .to_path_buf()
    };
    let registry = load_plugin_registry(&registry_root);
    if registry.is_empty() {
        return HashSet::new();
    }
    let Some(lock) = read_plugin_lock(data_root, code_root) else {
        return HashSet::new();
    };
    let Some(installed) = lock.get("plugins").and_then(JsonValue::as_object) else {
        return HashSet::new();
    };

    registry
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str()?;
            if entry.get("supersedesBundled").and_then(JsonValue::as_bool) != Some(true)
                || !data_root
                    .join("plugins.local")
                    .join(id)
                    .join("manifest.json")
                    .exists()
            {
                return None;
            }
            let approved_sha = entry.get("sha")?.as_str()?;
            let installed_sha = installed
                .get(id)
                .and_then(JsonValue::as_object)
                .and_then(|plugin| plugin.get("sha"))
                .and_then(JsonValue::as_str)?;
            (installed_sha == approved_sha).then(|| id.to_owned())
        })
        .collect()
}

fn load_plugin_registry(root: &Path) -> Vec<JsonValue> {
    let directory = root.join("plugins-registry");
    if directory.exists() {
        let Ok(entries) = fs::read_dir(directory) else {
            return Vec::new();
        };
        let mut files = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect::<Vec<_>>();
        files.sort();
        return files
            .iter()
            .filter_map(|path| fs::read_to_string(path).ok())
            .filter_map(|source| serde_json::from_str::<JsonValue>(&source).ok())
            .filter(JsonValue::is_object)
            .collect();
    }

    fs::read_to_string(root.join("plugins-registry.json"))
        .ok()
        .and_then(|source| serde_json::from_str::<JsonValue>(&source).ok())
        .and_then(|registry| registry.get("plugins")?.as_array().cloned())
        .into_iter()
        .flatten()
        .filter(JsonValue::is_object)
        .collect()
}

fn read_plugin_lock(data_root: &Path, code_root: &Path) -> Option<JsonValue> {
    let data_lock = data_root.join("plugins.lock");
    let lock_path = match fs::metadata(&data_lock) {
        Ok(_) => data_lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && code_root != data_root => {
            let legacy_lock = code_root.join("plugins.lock");
            fs::metadata(&legacy_lock).ok()?;
            legacy_lock
        }
        Err(_) => return None,
    };
    let source = fs::read_to_string(lock_path).ok()?;
    let lock = serde_json::from_str::<JsonValue>(&source).ok()?;
    lock.get("plugins")?.as_object()?;
    Some(lock)
}

fn validate_plugin_manifest(
    value: &JsonValue,
    directory: &Path,
    directory_name: &str,
) -> Option<PluginManifestSummary> {
    let object = value.as_object()?;
    let id = object.get("id")?.as_str()?;
    if id != directory_name || !valid_plugin_id(id) {
        return None;
    }
    let api_version = object.get("apiVersion")?;
    if api_version.as_i64() != Some(1) && api_version.as_f64() != Some(1.0) {
        return None;
    }
    let description = object.get("description")?.as_str()?;
    if description.trim().is_empty() || description.contains(['\n', '\r']) {
        return None;
    }
    if object.get("humanInTheLoop")?.as_bool() != Some(true) {
        return None;
    }
    let hooks = object.get("hooks")?.as_array()?;
    if hooks.is_empty() {
        return None;
    }
    let hooks = hooks
        .iter()
        .map(JsonValue::as_str)
        .collect::<Option<Vec<_>>>()?;
    if hooks
        .iter()
        .any(|hook| !["provider", "ingest", "search", "notify", "export"].contains(hook))
    {
        return None;
    }
    let required_env = manifest_env_names(object.get("requiredEnv"))?;
    let optional_env = manifest_env_names(object.get("optionalEnv"))?;
    if required_env
        .iter()
        .chain(&optional_env)
        .any(|name| reserved_plugin_env(name))
    {
        return None;
    }
    let allowed_hosts = match object.get("allowedHosts") {
        None => Vec::new(),
        Some(JsonValue::Array(hosts)) => hosts
            .iter()
            .map(JsonValue::as_str)
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    if !required_env.is_empty() && allowed_hosts.is_empty() {
        return None;
    }
    let allows_localhost = object.get("allowsLocalhost").and_then(JsonValue::as_bool) == Some(true);
    if allows_localhost && allowed_hosts.is_empty() {
        return None;
    }
    if allowed_hosts
        .iter()
        .any(|host| unsafe_plugin_host(host, allows_localhost))
    {
        return None;
    }
    if object
        .get("jobPostings")
        .is_some_and(|value| !value.is_boolean())
    {
        return None;
    }
    let entry = object
        .get("entry")
        .and_then(JsonValue::as_str)
        .filter(|entry| !entry.trim().is_empty())
        .unwrap_or("index.mjs");
    if !entry.ends_with(".mjs") || !safe_plugin_child(directory, entry) {
        return None;
    }
    if let Some(skill) = object.get("skill") {
        let skill = skill.as_str()?;
        if !skill.ends_with(".md") || !safe_plugin_child(directory, skill) {
            return None;
        }
        if !directory.join(skill).exists() {
            return None;
        }
    }
    Some(PluginManifestSummary {
        id: id.to_owned(),
        hooks: hooks.into_iter().map(str::to_owned).collect(),
        required_env,
    })
}

fn manifest_env_names(value: Option<&JsonValue>) -> Option<Vec<String>> {
    match value {
        None => Some(Vec::new()),
        Some(JsonValue::Array(values)) => values
            .iter()
            .map(|value| value.as_str().map(str::to_owned))
            .collect(),
        _ => None,
    }
}

fn valid_plugin_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn reserved_plugin_env(value: &str) -> bool {
    matches!(
        value,
        "GEMINI_API_KEY"
            | "GEMINI_MODEL"
            | "OPENROUTER_API_KEY"
            | "CAREER_OPS_MODEL"
            | "OPENAI_API_KEY"
            | "OPENAI_BASE_URL"
            | "OPENAI_MODEL"
            | "ANTHROPIC_API_KEY"
            | "CAREER_OPS_PORTALS"
            | "CAREER_OPS_PROFILE"
            | "PATH"
            | "HOME"
            | "NODE_OPTIONS"
            | "LD_PRELOAD"
            | "NODE_EXTRA_CA_CERTS"
    ) || value.starts_with("AWS_")
}

fn unsafe_plugin_host(host: &str, allows_localhost: bool) -> bool {
    let lower = host.to_ascii_lowercase();
    let loopback = matches!(lower.as_str(), "localhost" | "::1" | "[::1]")
        || lower.strip_prefix("127.").is_some_and(|rest| {
            rest.split('.').count() == 3 && rest.split('.').all(|part| part.parse::<u8>().is_ok())
        });
    let ip_literal = host.parse::<std::net::IpAddr>().is_ok();
    (ip_literal && !(allows_localhost && loopback))
        || lower.starts_with("169.254.")
        || lower == "metadata.google.internal"
        || lower.ends_with(".internal")
        || (loopback && !allows_localhost)
}

fn safe_plugin_child(root: &Path, child: &str) -> bool {
    let child = Path::new(child);
    if child.is_absolute() {
        return false;
    }
    let Ok(root_real) = fs::canonicalize(root) else {
        return false;
    };
    let mut candidate = root.join(child);
    while !candidate.exists() {
        if !candidate.pop() {
            return false;
        }
    }
    fs::canonicalize(candidate).is_ok_and(|resolved| resolved.starts_with(root_real))
}

const EXPERIENCE_HEADING_NAMES: &[&str] = &[
    "Experience",
    "Work Experience",
    "Professional Experience",
    "Employment History",
    "Work History",
    "Experiencia",
    "Experiencia Laboral",
    "Experiencia Profesional",
    "工作经历",
    "工作经验",
    "专业经历",
    "工作經歷",
    "工作經驗",
    "專業經歷",
    "Doświadczenie",
    "Doświadczenie zawodowe",
    "Przebieg kariery",
    "Experiência",
    "Experiência Profissional",
    "Experiências Profissionais",
    "Histórico Profissional",
    "Esperienza",
    "Esperienza professionale",
    "Esperienze professionali",
    "Esperienza lavorativa",
    "Esperienze lavorative",
    "Percorso professionale",
];

const CV_ENTRY_FIX: &str = "Start each job with \"### Company — Location\", then a bold **Title** line, then a dates line (see examples/cv-example.md)";

fn cv_shape_warning(data_root: &Path) -> Option<String> {
    let path = data_root.join("cv.md");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => return Some(format!("cv.md could not be read ({error})")),
    };
    let source = crate::storage::decode_utf8_lossy(&bytes);
    let (has_experience_section, entries) = crate::cv_structure::experience_shape(&source);
    if entries > 0 {
        return None;
    }
    let (label, fixes) = if has_experience_section {
        (
            "cv.md: Experience section has no \"### Company — Location\" entries — title and structure checks will not run".to_owned(),
            vec![CV_ENTRY_FIX.to_owned()],
        )
    } else {
        let headings = EXPERIENCE_HEADING_NAMES
            .iter()
            .map(|name| format!("\"## {name}\""))
            .collect::<Vec<_>>()
            .join(", ");
        (
            "cv.md: no Experience section the CV checks recognize — title and structure checks will not run".to_owned(),
            vec![format!("Name the section {headings}"), CV_ENTRY_FIX.to_owned()],
        )
    };
    Some(format!("{label}\n→ {}", fixes.join("\n  ")))
}

fn unpersonalized_markdown_files(data_root: &Path, code_root: &Path) -> Vec<Unpersonalized> {
    let checks = [
        (
            "modes/_profile.md",
            "modes/_profile.template.md",
            "evaluations have no archetypes or targeting from your modes/_profile.md",
        ),
        (
            "modes/_brief.md",
            "modes/_brief.template.md",
            "triage has none of your archetypes",
        ),
    ];
    checks
        .into_iter()
        .filter_map(|(path, template, impact)| {
            let target_path = data_root.join(path);
            if !target_path.exists() {
                return None;
            }
            let checkout_template = code_root.join(template);
            let template_path = if checkout_template.exists() {
                checkout_template
            } else {
                data_root.join(template)
            };
            let target = fs::read_to_string(target_path).ok()?;
            let template = fs::read_to_string(template_path).ok()?;
            if crate::personalization::trim_js(&target).is_empty() {
                return Some(Unpersonalized {
                    path: path.to_owned(),
                    reason: "is empty".to_owned(),
                    impact: impact.to_owned(),
                });
            }
            if path == "modes/_profile.md" {
                let Some(unfilled) =
                    crate::personalization::unfilled_profile_sections(&target, &template)
                else {
                    return template_placeholder_warning(path, impact, &target, &template);
                };
                if unfilled.is_empty() {
                    return None;
                }
                let template_count = unfilled
                    .iter()
                    .filter(|section| section.state == "template")
                    .count();
                let missing_count = unfilled
                    .iter()
                    .filter(|section| section.state == "missing")
                    .count();
                let ids = unfilled
                    .iter()
                    .map(|section| section.id)
                    .collect::<Vec<_>>()
                    .join(", ");
                let count = unfilled.len();
                return Some(Unpersonalized {
                    path: path.to_owned(),
                    reason: format!(
                        "still has {count} unfilled section{}: {template_count} on template, {missing_count} missing ({ids})",
                        if count == 1 { "" } else { "s" }
                    ),
                    impact: impact.to_owned(),
                });
            }
            if target == template {
                return Some(Unpersonalized {
                    path: path.to_owned(),
                    reason: "still identical to the shipped template".to_owned(),
                    impact: impact.to_owned(),
                });
            }
            template_placeholder_warning(path, impact, &target, &template)
        })
        .collect()
}

fn template_placeholder_warning(
    path: &str,
    impact: &str,
    target: &str,
    template: &str,
) -> Option<Unpersonalized> {
    let mut seen = HashSet::new();
    let placeholders = TEMPLATE_PLACEHOLDER_RE
        .find_iter(template)
        .filter_map(|matched| {
            let value = matched.as_str();
            (target.contains(value) && seen.insert(value.to_owned())).then_some(value)
        })
        .collect::<Vec<_>>();
    if placeholders.is_empty() {
        return None;
    }
    let count = placeholders.len();
    Some(Unpersonalized {
        path: path.to_owned(),
        reason: format!(
            "still has {count} unfilled placeholder{} (e.g. {})",
            if count == 1 { "" } else { "s" },
            placeholders[0]
        ),
        impact: impact.to_owned(),
    })
}

pub(crate) fn shape_setup(
    data_root: &Path,
    code_root: &Path,
    env: &HashMap<String, String>,
    has_data: bool,
) -> ShapeSetup {
    let doctor = report(data_root, code_root, env);
    let has_cv = !doctor.missing.iter().any(|entry| entry == "cv.md");
    let onboarding_needed = doctor.onboarding_needed;
    let phase = if !has_cv && !has_data {
        "first-run"
    } else if onboarding_needed {
        "in-between"
    } else {
        "established"
    };
    ShapeSetup {
        phase,
        missing: doctor.missing,
        has_cv,
        has_data,
    }
}

fn empty_yaml_row(path: &str) -> Unpersonalized {
    Unpersonalized {
        path: path.to_owned(),
        reason: EMPTY_YAML_REASON.to_owned(),
        impact: match path {
            "config/profile.yml" => "evaluations and scans have none of your targeting",
            "portals.yml" => "scans have no companies or filters",
            _ => "",
        }
        .to_owned(),
    }
}

fn profile_path(data_root: &Path, env: &HashMap<String, String>) -> PathBuf {
    let Some(value) = non_blank(env, "CAREER_OPS_PROFILE") else {
        return data_root.join("config/profile.yml");
    };
    resolve_from(data_root, value)
}

fn portals_path(data_root: &Path, code_root: &Path, env: &HashMap<String, String>) -> PathBuf {
    let Some(value) = non_blank(env, "CAREER_OPS_PORTALS") else {
        return data_root.join("portals.yml");
    };
    resolve_from(code_root, value)
}

fn resolve_from(root: &Path, value: &str) -> PathBuf {
    let path = Path::new(value);
    if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    }
}

fn non_blank<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use axum::{body::to_bytes, http::Request};
    use serde_json::Value;
    use tower::ServiceExt;

    use crate::{
        app_with_data_root, app_with_roots, app_with_roots_and_file_overrides,
        data_root::{DataRoots, UnsafeDataRootError},
        origin_guard::AccessPolicy,
    };

    use super::{report, shape_setup, unsafe_root_report};

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "career-ops-rust-doctor-{}-{}",
                std::process::id(),
                NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unsafe_root_report_matches_the_http_wrapper_contract() {
        let report = unsafe_root_report("unsafe data root");
        assert!(report.available);
        assert!(report.onboarding_needed);
        assert!(report.missing.is_empty());
        assert!(report.unpersonalized.is_empty());
        assert_eq!(report.warnings, ["unsafe data root"]);
    }

    #[test]
    fn fresh_root_reports_the_four_missing_prerequisites() {
        let root = TempRoot::new();
        let state = report(&root.0, &root.0, &HashMap::new());
        assert!(state.available);
        assert!(state.onboarding_needed);
        assert_eq!(
            state.missing,
            [
                "cv.md",
                "config/profile.yml",
                "modes/_profile.md",
                "portals.yml"
            ]
        );
    }

    #[test]
    fn empty_yaml_is_unpersonalized_and_blocks_onboarding_completion() {
        let root = TempRoot::new();
        fs::create_dir_all(root.0.join("config")).unwrap();
        fs::write(root.0.join("config/profile.yml"), "# targeting\n\n").unwrap();
        let state = report(&root.0, &root.0, &HashMap::new());
        assert!(state.onboarding_needed);
        assert_eq!(state.unpersonalized.len(), 1);
        assert_eq!(
            state.unpersonalized[0].reason,
            "has no settings (empty or only comments)"
        );
        assert!(
            state
                .warnings
                .iter()
                .any(|warning| warning.contains("config/profile.yml has no settings"))
        );
        assert!(
            state
                .warnings
                .iter()
                .any(|warning| warning.starts_with("Playwright MCP tools not detected"))
        );
    }

    #[test]
    fn ac_301_reports_unknown_shell_cli() {
        let root = TempRoot::new();
        let env = HashMap::from([("CAREER_OPS_CLI".to_owned(), "future-cli".to_owned())]);
        let state = report(&root.0, &root.0, &env);
        assert_eq!(
            state.warnings,
            [
                "CAREER_OPS_CLI=\"future-cli\" is not a recognized CLI. Valid: claude, codex, opencode, pi, antigravity, grok, qwen, kimi, copilot, gemini, hermes, omp."
            ]
        );
    }

    #[test]
    fn ac_301_reports_unknown_dotenv_cli() {
        let root = TempRoot::new();
        fs::write(root.0.join(".env"), "export CAREER_OPS_CLI='future-cli'\n").unwrap();
        let state = report(&root.0, &root.0, &HashMap::new());
        assert_eq!(
            state.warnings,
            [
                "CAREER_OPS_CLI in .env is not a recognized CLI. Valid: claude, codex, opencode, pi, antigravity, grok, qwen, kimi, copilot, gemini, hermes, omp."
            ]
        );
    }

    #[cfg(unix)]
    fn executable(file: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(file, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ac_301_warns_for_ambiguous_path_clis() {
        let root = TempRoot::new();
        let bin = root.0.join("bin");
        fs::create_dir_all(bin.join("pi")).unwrap();
        executable(&bin.join("codex"));
        executable(&bin.join("gemini"));
        let path = bin.to_string_lossy().into_owned();
        let env = HashMap::from([("PATH".to_owned(), path)]);
        let state = report(&root.0, &root.0, &env);
        assert_eq!(
            state.warnings,
            [
                "Several agent CLIs are on PATH (codex, gemini) and none is selected. Pick one with `node remember-cli.mjs <cli>`."
            ]
        );

        executable(&bin.join("claude"));
        let state = report(&root.0, &root.0, &env);
        assert_eq!(state.active_cli.as_deref(), Some("claude"));
        assert!(
            state
                .warnings
                .iter()
                .any(|warning| warning.starts_with("Playwright MCP tools not detected"))
        );

        let selected = HashMap::from([
            ("PATH".to_owned(), bin.to_string_lossy().into_owned()),
            ("CAREER_OPS_CLI".to_owned(), "gemini".to_owned()),
        ]);
        let state = report(&root.0, &root.0, &selected);
        assert_eq!(state.active_cli.as_deref(), Some("gemini"));
        assert!(
            state
                .warnings
                .iter()
                .any(|warning| warning.contains("Playwright MCP check skipped for CLI: gemini"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn ac_301_respects_opencode_selection() {
        let root = TempRoot::new();
        let bin = root.0.join("bin");
        fs::create_dir_all(&bin).unwrap();
        executable(&bin.join("codex"));
        executable(&bin.join("gemini"));
        let path = bin.to_string_lossy().into_owned();
        let marker = HashMap::from([
            ("PATH".to_owned(), path.clone()),
            ("OPENCODE".to_owned(), "1".to_owned()),
        ]);
        let marked = report(&root.0, &root.0, &marker);
        assert_eq!(marked.active_cli.as_deref(), Some("opencode"));
        assert!(
            marked
                .warnings
                .iter()
                .any(|warning| warning.starts_with("Playwright MCP tools not detected"))
        );

        fs::write(root.0.join("opencode.json"), "{}").unwrap();
        let config_hint = HashMap::from([("PATH".to_owned(), path)]);
        let hinted = report(&root.0, &root.0, &config_hint);
        assert_eq!(hinted.active_cli.as_deref(), Some("opencode"));
        assert!(
            hinted
                .warnings
                .iter()
                .any(|warning| warning.starts_with("Playwright MCP tools not detected"))
        );
    }

    #[tokio::test]
    async fn doctor_route_reports_unsafe_data_root_instead_of_404() {
        let response = app_with_roots(
            AccessPolicy::default(),
            Err(UnsafeDataRootError {
                root: PathBuf::from("/unsafe"),
                source: "CAREER_OPS_ROOT".into(),
                message: "unsafe data root".into(),
            }),
        )
        .oneshot(
            Request::builder()
                .uri("/api/doctor")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["available"], true);
        assert_eq!(value["onboardingNeeded"], true);
        assert_eq!(value["missing"], serde_json::json!([]));
        assert_eq!(value["warnings"][0], "unsafe data root");
    }

    #[tokio::test]
    async fn doctor_route_reports_fresh_setup_state() {
        let root = TempRoot::new();
        let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/doctor")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["available"], true);
        assert_eq!(value["onboardingNeeded"], true);
        assert_eq!(value["missing"].as_array().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn ac_312_empty_personalization_files_are_advisory() {
        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.0.join("modes")).unwrap();
        fs::create_dir_all(data.0.join("config")).unwrap();
        fs::create_dir_all(code.0.join("modes")).unwrap();
        fs::write(data.0.join("cv.md"), "# Jane Example\n").unwrap();
        fs::write(
            data.0.join("config/profile.yml"),
            "candidate:\n  full_name: Jane Example\n",
        )
        .unwrap();
        fs::write(data.0.join("modes/_profile.md"), " \n\t\n").unwrap();
        fs::write(data.0.join("modes/_brief.md"), "\n  \n").unwrap();
        fs::write(
            data.0.join("portals.yml"),
            "title_filter:\n  positive:\n    - Engineer\n",
        )
        .unwrap();
        fs::write(
            code.0.join("modes/_profile.template.md"),
            "Profile template\n",
        )
        .unwrap();
        fs::write(code.0.join("modes/_brief.template.md"), "Brief template\n").unwrap();

        let state = report(&data.0, &code.0, &HashMap::new());
        assert!(state.missing.is_empty());
        assert!(!state.onboarding_needed);
        assert_eq!(state.unpersonalized.len(), 2);
        for (path, impact) in [
            (
                "modes/_profile.md",
                "evaluations have no archetypes or targeting from your modes/_profile.md",
            ),
            ("modes/_brief.md", "triage has none of your archetypes"),
        ] {
            let row = state
                .unpersonalized
                .iter()
                .find(|row| row.path == path)
                .unwrap();
            assert_eq!(row.reason, "is empty");
            assert_eq!(row.impact, impact);
            assert!(state.warnings.iter().any(|warning| warning.contains(path)));
        }

        let setup = shape_setup(&data.0, &code.0, &HashMap::new(), false);
        assert_eq!(setup.phase, "established");

        let response = app_with_roots(
            AccessPolicy::default(),
            Ok(crate::data_root::DataRoots {
                data_root: data.0.clone(),
                code_root: code.0.clone(),
            }),
        )
        .oneshot(
            Request::builder()
                .uri("/api/doctor")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["onboardingNeeded"], false);
        assert_eq!(value["unpersonalized"].as_array().unwrap().len(), 2);

        let missing_code = TempRoot::new();
        let missing_template_data = TempRoot::new();
        fs::create_dir_all(missing_template_data.0.join("modes")).unwrap();
        fs::write(missing_template_data.0.join("modes/_profile.md"), " \n").unwrap();
        let without_template = report(&missing_template_data.0, &missing_code.0, &HashMap::new());
        assert!(
            without_template
                .unpersonalized
                .iter()
                .all(|row| row.path != "modes/_profile.md")
        );
    }

    #[test]
    fn ac_312_template_personalization_diagnostics_match_legacy() {
        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.0.join("modes")).unwrap();
        fs::create_dir_all(code.0.join("modes")).unwrap();
        let profile_template = [
            "## Your Target Roles\n\n{Target archetype}\n",
            "## Your Adaptive Framing\n\n{Adaptive framing}\n",
            "## Your Natural Level & Company-Stage Calibration\n\n{Company stage}\n",
            "## Your Exit Narrative\n\n{Exit narrative}\n",
            "## Your Cross-cutting Advantage\n\n{Cross-cutting advantage}\n",
            "## Your Portfolio / Demo\n\n{Portfolio demo}\n",
            "## Your Comp Targets\n\n{Comp target}\n",
            "## Your Negotiation Scripts\n\n{Negotiation script}\n",
            "## Your Location Policy\n\n{Location policy}\n",
        ]
        .join("\n");
        let brief_template =
            "# Triage brief\n\n## Identity\n{Candidate archetypes}\n\n{Minimum compensation}\n";
        fs::write(data.0.join("modes/_profile.md"), &profile_template).unwrap();
        fs::write(data.0.join("modes/_brief.md"), brief_template).unwrap();
        fs::write(data.0.join("modes/_custom.md"), "\n  \n").unwrap();
        fs::write(
            data.0.join("modes/_profile.template.md"),
            "# Stale profile\n",
        )
        .unwrap();
        fs::write(data.0.join("modes/_brief.template.md"), "# Stale brief\n").unwrap();
        fs::write(code.0.join("modes/_profile.template.md"), &profile_template).unwrap();
        fs::write(code.0.join("modes/_brief.template.md"), brief_template).unwrap();

        let state = report(&data.0, &code.0, &HashMap::new());
        let profile = state
            .unpersonalized
            .iter()
            .find(|row| row.path == "modes/_profile.md")
            .unwrap();
        assert!(
            profile
                .reason
                .contains("9 unfilled sections: 9 on template, 0 missing")
        );
        let brief = state
            .unpersonalized
            .iter()
            .find(|row| row.path == "modes/_brief.md")
            .unwrap();
        assert_eq!(brief.reason, "still identical to the shipped template");
        assert!(
            !state
                .unpersonalized
                .iter()
                .any(|row| row.path == "modes/_custom.md")
        );

        fs::write(
            data.0.join("modes/_brief.md"),
            "# Jane's brief\n\n{Candidate archetypes} / {Minimum compensation}\n",
        )
        .unwrap();
        let state = report(&data.0, &code.0, &HashMap::new());
        let brief = state
            .unpersonalized
            .iter()
            .find(|row| row.path == "modes/_brief.md")
            .unwrap();
        assert_eq!(
            brief.reason,
            "still has 2 unfilled placeholders (e.g. {Candidate archetypes})"
        );

        let half_filled = profile_template.replace("{Comp target}", "Targeting $160k–$190k base");
        fs::write(data.0.join("modes/_profile.md"), &half_filled).unwrap();
        fs::write(
            data.0.join("modes/_brief.md"),
            "# Jane's brief\n\n## Identity\nSenior engineer in the US.\n",
        )
        .unwrap();
        let state = report(&data.0, &code.0, &HashMap::new());
        let profile = state
            .unpersonalized
            .iter()
            .find(|row| row.path == "modes/_profile.md")
            .unwrap();
        assert!(
            profile
                .reason
                .contains("8 unfilled sections: 8 on template, 0 missing")
        );
        assert!(!profile.reason.contains("compTargets"));

        let pre_optional_section = [
            "## Your Target Roles",
            "## Your Adaptive Framing",
            "## Your Exit Narrative",
            "## Your Cross-cutting Advantage",
            "## Your Portfolio / Demo",
            "## Your Comp Targets",
            "## Your Negotiation Scripts",
            "## Your Location Policy",
        ]
        .iter()
        .map(|heading| format!("{heading}\nFilled in by Jane.\n"))
        .collect::<String>();
        fs::write(data.0.join("modes/_profile.md"), pre_optional_section).unwrap();
        let state = report(&data.0, &code.0, &HashMap::new());
        assert!(
            !state
                .unpersonalized
                .iter()
                .any(|row| row.path == "modes/_profile.md")
        );

        fs::write(
            data.0.join("modes/_profile.md"),
            "# Custom profile\n\n{Target archetype}\n",
        )
        .unwrap();
        let state = report(&data.0, &code.0, &HashMap::new());
        let profile = state
            .unpersonalized
            .iter()
            .find(|row| row.path == "modes/_profile.md")
            .unwrap();
        assert!(profile.reason.contains("1 unfilled placeholder"));

        fs::write(
            data.0.join("modes/_profile.md"),
            "# Custom profile\n\nJSON sample: {\"retries\": 3}; shell: ${HOME}.\n",
        )
        .unwrap();
        let state = report(&data.0, &code.0, &HashMap::new());
        assert!(
            !state
                .unpersonalized
                .iter()
                .any(|row| row.path == "modes/_profile.md")
        );
    }

    #[tokio::test]
    async fn ac_313_doctor_audits_user_templates_advisory() {
        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.0.join("config")).unwrap();
        fs::create_dir_all(data.0.join("modes")).unwrap();
        fs::create_dir_all(data.0.join("data/templates")).unwrap();
        fs::create_dir_all(code.0.join("templates")).unwrap();
        fs::write(data.0.join("cv.md"), "# Jane Example\n").unwrap();
        fs::write(
            data.0.join("config/profile.yml"),
            "candidate:\n  full_name: Jane Example\n",
        )
        .unwrap();
        fs::write(data.0.join("modes/_profile.md"), "# Target roles\n").unwrap();
        fs::write(
            data.0.join("portals.yml"),
            "title_filter:\n  positive:\n    - Engineer\n",
        )
        .unwrap();
        let shipped_base = "{{NAME}}{{EXPERIENCE}}{{EDUCATION}}{{SKILLS}}{{INTERESTS}}";
        fs::write(code.0.join("templates/cv-template.html"), shipped_base).unwrap();
        fs::write(
            code.0.join("templates/cv-template.modern.html"),
            "{{NAME}}{{EXPERIENCE}}{{EDUCATION}}{{SKILLS}}",
        )
        .unwrap();
        fs::write(
            code.0.join("templates/cv-template.compact.html"),
            "{{NAME}}{{EXPERIENCE}}{{EDUCATION}}{{SKILLS}}",
        )
        .unwrap();
        fs::write(
            code.0.join("templates/cover-letter-template.html"),
            "{{NAME}}{{ROLE_TITLE}}{{OPENING}}{{CLOSING_BLOCK}}",
        )
        .unwrap();
        fs::write(
            data.0.join("data/templates/cv-template.a--b.html"),
            "{{NAME}}{{EXPERIENCE}}{{EDUCATION}}{{SKILLS}}",
        )
        .unwrap();
        fs::write(
            data.0.join("data/templates/cv-template.old.html"),
            "{{NAME}}{{EXPERIENCE}}{{EDUCATION}}",
        )
        .unwrap();
        fs::write(
            data.0
                .join("data/templates/cover-letter-template.broken.html"),
            "{{NAME}}",
        )
        .unwrap();
        fs::write(
            data.0
                .join("data/templates/cover-letter-template.partial.html"),
            "<!-- career-ops-template\nsections: projects\n-->\n{{NAME}}{{ROLE_TITLE}}{{OPENING}}",
        )
        .unwrap();
        fs::write(
            data.0.join("data/templates/cv-template.healthy.html"),
            "{{NAME}}{{EXPERIENCE}}{{EDUCATION}}{{SKILLS}}",
        )
        .unwrap();

        let response = app_with_roots(
            AccessPolicy::default(),
            Ok(crate::data_root::DataRoots {
                data_root: data.0.clone(),
                code_root: code.0.clone(),
            }),
        )
        .oneshot(
            Request::builder()
                .uri("/api/doctor")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["missing"], serde_json::json!([]));
        assert_eq!(value["onboardingNeeded"], false);
        let warning = value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .find(|warning| warning.contains("data/templates:"))
            .expect("user-template audit warning");
        assert!(warning.contains("4 templates need attention"), "{warning}");
        assert!(warning.contains("cv-template.a--b.html: no name selects this file"));
        assert!(warning.contains(
            "cv-template.old.html: lacks {{SKILLS}}, which every shipped CV variant keeps"
        ));
        assert!(warning.contains(
            "cover-letter-template.broken.html: Template cover-letter-template.broken.html missing required placeholders: {{ROLE_TITLE}}, {{OPENING}}"
        ));
        assert!(warning.contains("cover-letter-template.partial.html: Template cover-letter-template.partial.html declares sections it does not ship: sections/projects.html"));
        assert!(!warning.contains("cv-template.healthy.html"));

        fs::remove_dir_all(data.0.join("data/templates")).unwrap();
        let state = report(&data.0, &code.0, &HashMap::new());
        assert!(
            state
                .warnings
                .iter()
                .all(|warning| !warning.contains("data/templates:"))
        );
    }

    #[tokio::test]
    async fn ac_314_doctor_reports_plugin_status_from_split_roots() {
        async fn doctor_json(data: &std::path::Path, code: &std::path::Path) -> Value {
            let response = app_with_roots(
                AccessPolicy::default(),
                Ok(crate::data_root::DataRoots {
                    data_root: data.to_path_buf(),
                    code_root: code.to_path_buf(),
                }),
            )
            .oneshot(
                Request::builder()
                    .uri("/api/doctor")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        const REQUIRED_ONE: &str = "CAREER_OPS_AC314_TOKEN";
        const REQUIRED_TWO: &str = "CAREER_OPS_AC314_PARENT";
        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.0.join("config")).unwrap();
        fs::create_dir_all(data.0.join("modes")).unwrap();
        fs::create_dir_all(code.0.join("plugins/notion")).unwrap();
        fs::create_dir_all(data.0.join("plugins.local/notion")).unwrap();
        fs::create_dir_all(data.0.join("plugins.local/z-local")).unwrap();
        fs::write(data.0.join("cv.md"), "# Jane Example\n").unwrap();
        fs::write(
            data.0.join("config/profile.yml"),
            "candidate:\n  full_name: Jane Example\n",
        )
        .unwrap();
        fs::write(data.0.join("modes/_profile.md"), "# Target roles\n").unwrap();
        fs::write(
            data.0.join("portals.yml"),
            "title_filter:\n  positive:\n    - Engineer\n",
        )
        .unwrap();
        fs::write(
            code.0.join("plugins/notion/manifest.json"),
            format!(
                "{{\"id\":\"notion\",\"apiVersion\":1,\"description\":\"Notion export\",\"hooks\":[\"export\"],\"requiredEnv\":[\"{REQUIRED_ONE}\",\"{REQUIRED_TWO}\"],\"allowedHosts\":[\"api.notion.com\"],\"humanInTheLoop\":true}}"
            ),
        )
        .unwrap();
        fs::write(
            data.0.join("plugins.local/notion/manifest.json"),
            "{\"id\":\"notion\",\"apiVersion\":1,\"description\":\"Local replacement\",\"hooks\":[\"search\"],\"humanInTheLoop\":true}",
        )
        .unwrap();
        fs::write(
            data.0.join("plugins.local/z-local/manifest.json"),
            "{\"id\":\"z-local\",\"apiVersion\":1,\"description\":\"Local plugin\",\"hooks\":[\"provider\"],\"humanInTheLoop\":true}",
        )
        .unwrap();
        fs::write(
            data.0.join("config/plugins.yml"),
            "plugins:\n  notion:\n    enabled: true\n",
        )
        .unwrap();

        let missing = doctor_json(&data.0, &code.0).await;
        assert_eq!(missing["onboardingNeeded"], false);
        assert_eq!(missing["plugins"].as_array().unwrap().len(), 2);
        assert_eq!(missing["plugins"][0]["id"], "notion");
        assert_eq!(
            missing["plugins"][0]["hooks"],
            serde_json::json!(["export"])
        );
        assert_eq!(missing["plugins"][0]["enabled"], false);
        assert_eq!(
            missing["plugins"][0]["missingEnv"],
            serde_json::json!([REQUIRED_ONE, REQUIRED_TWO])
        );
        assert_eq!(missing["plugins"][1]["id"], "z-local");
        assert!(missing.get("pluginConfigError").is_none());
        assert!(
            missing["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| {
                    warning.as_str().is_some_and(|warning| {
                        warning.contains(
                            "notion: add CAREER_OPS_AC314_TOKEN, CAREER_OPS_AC314_PARENT to .env",
                        )
                    })
                })
        );

        fs::write(
            data.0.join(".env"),
            format!("{REQUIRED_ONE}=fixture-token\n{REQUIRED_TWO}=fixture-parent\n"),
        )
        .unwrap();
        let configured = doctor_json(&data.0, &code.0).await;
        assert_eq!(configured["plugins"][0]["enabled"], true);
        assert_eq!(
            configured["plugins"][0]["missingEnv"],
            serde_json::json!([])
        );
        assert!(
            configured["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|warning| {
                    warning
                        .as_str()
                        .is_none_or(|warning| !warning.contains("Plugins: notion"))
                })
        );

        fs::remove_file(data.0.join(".env")).unwrap();
        fs::write(
            data.0.join("config/plugins.yml"),
            "plugins:\n  notion:\n    enabled: false\n",
        )
        .unwrap();
        let disabled = doctor_json(&data.0, &code.0).await;
        assert_eq!(disabled["plugins"][0]["enabled"], false);
        assert!(
            disabled["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|warning| {
                    warning
                        .as_str()
                        .is_none_or(|warning| !warning.contains("notion: add"))
                })
        );

        fs::write(data.0.join("config/plugins.yml"), "plugins: [\n").unwrap();
        let malformed = doctor_json(&data.0, &code.0).await;
        assert!(
            malformed["pluginConfigError"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        );
        assert!(
            malformed["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| {
                    warning.as_str().is_some_and(|warning| {
                        warning.contains("Plugins: config/plugins.yml did not parse")
                    })
                })
        );
        assert_eq!(malformed["onboardingNeeded"], false);
    }

    #[tokio::test]
    async fn ac_318_doctor_uses_only_exactly_pinned_approved_successor() {
        async fn doctor_json(data: &std::path::Path, code: &std::path::Path) -> Value {
            let response = app_with_roots(
                AccessPolicy::default(),
                Ok(DataRoots {
                    data_root: data.to_path_buf(),
                    code_root: code.to_path_buf(),
                }),
            )
            .oneshot(
                Request::builder()
                    .uri("/api/doctor")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        const APPROVED_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
        const OTHER_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";
        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.0.join("config")).unwrap();
        fs::create_dir_all(data.0.join("plugins.local/notion")).unwrap();
        fs::create_dir_all(code.0.join("plugins/notion")).unwrap();
        fs::create_dir_all(code.0.join("plugins-registry")).unwrap();
        fs::write(
            data.0.join("config/plugins.yml"),
            "plugins:\n  notion:\n    enabled: true\n",
        )
        .unwrap();
        fs::write(
            code.0.join("plugins/notion/manifest.json"),
            r#"{"id":"notion","apiVersion":1,"description":"Bundled reference","hooks":["export"],"humanInTheLoop":true}"#,
        )
        .unwrap();
        fs::write(
            data.0.join("plugins.local/notion/manifest.json"),
            r#"{"id":"notion","apiVersion":1,"description":"Maintained successor","hooks":["search"],"humanInTheLoop":true}"#,
        )
        .unwrap();
        fs::write(
            code.0.join("plugins-registry/notion.json"),
            format!("{{\"id\":\"notion\",\"sha\":\"{APPROVED_SHA}\",\"supersedesBundled\":true}}"),
        )
        .unwrap();
        fs::write(
            data.0.join("plugins.lock"),
            format!("{{\"plugins\":{{\"notion\":{{\"sha\":\"{APPROVED_SHA}\"}}}}}}"),
        )
        .unwrap();

        let approved = doctor_json(&data.0, &code.0).await;
        assert_eq!(
            approved["plugins"][0]["hooks"],
            serde_json::json!(["search"])
        );

        fs::write(
            data.0.join("plugins.lock"),
            format!("{{\"plugins\":{{\"notion\":{{\"sha\":\"{OTHER_SHA}\"}}}}}}"),
        )
        .unwrap();
        let off_registry = doctor_json(&data.0, &code.0).await;
        assert_eq!(
            off_registry["plugins"][0]["hooks"],
            serde_json::json!(["export"])
        );

        fs::remove_file(data.0.join("plugins.lock")).unwrap();
        fs::write(
            code.0.join("plugins.lock"),
            format!("{{\"plugins\":{{\"notion\":{{\"sha\":\"{APPROVED_SHA}\"}}}}}}"),
        )
        .unwrap();
        let legacy_lock = doctor_json(&data.0, &code.0).await;
        assert_eq!(
            legacy_lock["plugins"][0]["hooks"],
            serde_json::json!(["search"])
        );

        fs::remove_dir_all(code.0.join("plugins-registry")).unwrap();
        fs::write(
            code.0.join("plugins-registry.json"),
            format!(
                "{{\"plugins\":[{{\"id\":\"notion\",\"sha\":\"{APPROVED_SHA}\",\"supersedesBundled\":true}}]}}"
            ),
        )
        .unwrap();
        let legacy_registry = doctor_json(&data.0, &code.0).await;
        assert_eq!(
            legacy_registry["plugins"][0]["hooks"],
            serde_json::json!(["search"])
        );

        fs::remove_file(code.0.join("plugins-registry.json")).unwrap();
        fs::write(data.0.join("plugins.lock"), "not json").unwrap();
        let no_registry_entry = doctor_json(&data.0, &code.0).await;
        assert_eq!(
            no_registry_entry["plugins"][0]["hooks"],
            serde_json::json!(["export"])
        );

        fs::remove_file(data.0.join("plugins.lock")).unwrap();
        fs::remove_file(code.0.join("plugins.lock")).unwrap();
        let no_lock = doctor_json(&data.0, &code.0).await;
        assert_eq!(
            no_lock["plugins"][0]["hooks"],
            serde_json::json!(["export"])
        );
    }

    #[tokio::test]
    async fn ac_315_doctor_warns_on_unrecognized_cv_experience_shape() {
        async fn doctor_json(data: &std::path::Path, code: &std::path::Path) -> Value {
            let response = app_with_roots(
                AccessPolicy::default(),
                Ok(crate::data_root::DataRoots {
                    data_root: data.to_path_buf(),
                    code_root: code.to_path_buf(),
                }),
            )
            .oneshot(
                Request::builder()
                    .uri("/api/doctor")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.0.join("config")).unwrap();
        fs::create_dir_all(data.0.join("modes")).unwrap();
        fs::write(
            data.0.join("config/profile.yml"),
            "candidate:\n  full_name: Jane Example\n",
        )
        .unwrap();
        fs::write(data.0.join("modes/_profile.md"), "# Target roles\n").unwrap();
        fs::write(
            data.0.join("portals.yml"),
            "title_filter:\n  positive:\n    - Engineer\n",
        )
        .unwrap();

        fs::write(
            data.0.join("cv.md"),
            "# Casey Doe\n\n## Career\n\n### Globex — Remote\n**Data Analyst**\n2021 to present\n",
        )
        .unwrap();
        let missing_section = doctor_json(&data.0, &code.0).await;
        assert_eq!(missing_section["onboardingNeeded"], false);
        let warning = missing_section["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .find(|warning| warning.starts_with("cv.md:"))
            .expect("CV shape warning");
        assert!(warning.contains("no Experience section the CV checks recognize"));
        assert!(warning.contains("Name the section \"## Experience\""));
        assert!(warning.contains("Start each job with \"### Company — Location\""));

        fs::write(
            data.0.join("cv.md"),
            "# Casey Doe\n\n## Experience\n\n### Notes\nNo job entry here.\n",
        )
        .unwrap();
        let unshaped = doctor_json(&data.0, &code.0).await;
        let warning = unshaped["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .find(|warning| warning.starts_with("cv.md:"))
            .expect("unshaped CV warning");
        assert!(warning.contains("Experience section has no \"### Company — Location\" entries"));
        assert!(!warning.contains("Name the section"));

        fs::write(
            data.0.join("cv.md"),
            "# Casey Doe\n\n## Experience\n\n### Globex — Remote\n**Data Analyst**\n2021 to present\n",
        )
        .unwrap();
        let valid = doctor_json(&data.0, &code.0).await;
        assert!(valid["warnings"].as_array().unwrap().iter().all(|warning| {
            warning
                .as_str()
                .is_none_or(|warning| !warning.starts_with("cv.md:"))
        }));
        assert_eq!(valid["onboardingNeeded"], false);
    }

    #[tokio::test]
    async fn ac_316_title_filter_conflicts_use_scanner_matchers_and_selected_portals_path() {
        async fn doctor_json(
            data: &std::path::Path,
            code: &std::path::Path,
            portals_path: PathBuf,
        ) -> Value {
            let response = app_with_roots_and_file_overrides(
                AccessPolicy::default(),
                Ok(DataRoots {
                    data_root: data.to_path_buf(),
                    code_root: code.to_path_buf(),
                }),
                None,
                Some(portals_path),
            )
            .oneshot(
                Request::builder()
                    .uri("/api/doctor")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.0.join("config")).unwrap();
        fs::create_dir_all(data.0.join("modes")).unwrap();
        fs::write(
            data.0.join("config/profile.yml"),
            "candidate:\n  full_name: Jane Example\n",
        )
        .unwrap();
        fs::write(data.0.join("modes/_profile.md"), "# Target roles\n").unwrap();
        fs::write(
            data.0.join("cv.md"),
            "# Jane Example\n\n## Experience\n\n### Globex — Remote\nData Analyst\n",
        )
        .unwrap();

        let default_portals = data.0.join("portals.yml");
        let selected_portals = code.0.join("portals.override.yml");
        let conflicting = r#"
title_filter:
  positive:
    - "Software Engineer Intern"
    - "Internal Tools"
    - "director + engineering"
    - "Agent"
    - "Platform Manager"
    - "Platform Engineer"
    - "word:"
  negative:
    - "word:Intern"
    - "word:director"
    - "stem:agent"
    - "platform unless engineer"
"#;
        let coherent = "title_filter:\n  positive: [Engineer]\n  negative: [intern]\n";

        fs::write(&default_portals, conflicting).unwrap();
        let default_report = doctor_json(&data.0, &code.0, default_portals.clone()).await;
        assert_eq!(default_report["onboardingNeeded"], false);
        assert_eq!(
            default_report["titleFilterConflicts"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(
            default_report["titleFilterConflicts"][0],
            serde_json::json!({
                "positive": "software engineer intern",
                "negative": "word:intern",
                "title": "software engineer intern",
                "reason": "positive \"software engineer intern\" stands for the title \"software engineer intern\", which negative \"word:intern\" vetoes"
            })
        );
        let warnings = default_report["warnings"].as_array().unwrap();
        let conflict_warning = warnings
            .iter()
            .filter_map(Value::as_str)
            .find(|warning| warning.contains("title_filter:"))
            .expect("advisory title-filter warning");
        assert!(conflict_warning.contains("title_filter: 4 positives never keeps a title"));
        assert!(
            conflict_warning
                .contains("\"director + engineering\" stands for \"director engineering\"")
        );
        assert_eq!(default_report["onboardingNeeded"], false);

        fs::write(&selected_portals, coherent).unwrap();
        let selected_clean = doctor_json(&data.0, &code.0, selected_portals.clone()).await;
        assert!(selected_clean.get("titleFilterConflicts").is_none());
        assert!(
            selected_clean["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|warning| {
                    warning
                        .as_str()
                        .is_none_or(|warning| !warning.contains("title_filter:"))
                })
        );

        fs::write(
            &selected_portals,
            "title_filter:\n  positive: ['  Café   Engineer  ']\n  negative: [engineer]\n",
        )
        .unwrap();
        let normalized = doctor_json(&data.0, &code.0, selected_portals.clone()).await;
        assert_eq!(
            normalized["titleFilterConflicts"][0]["positive"],
            "cafe   engineer"
        );
        assert_eq!(
            normalized["titleFilterConflicts"][0]["title"],
            "cafe   engineer"
        );

        fs::write(&selected_portals, "title_filter: [\n").unwrap();
        let selected_malformed = doctor_json(&data.0, &code.0, selected_portals.clone()).await;
        assert!(selected_malformed.get("titleFilterConflicts").is_none());
        assert!(
            selected_malformed["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| {
                    warning
                        .as_str()
                        .is_some_and(|warning| warning.contains("portals.yml: invalid YAML"))
                })
        );

        fs::write(&default_portals, coherent).unwrap();
        fs::write(&selected_portals, conflicting).unwrap();
        let selected_conflicts = doctor_json(&data.0, &code.0, selected_portals).await;
        assert_eq!(
            selected_conflicts["titleFilterConflicts"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(selected_conflicts["onboardingNeeded"], false);
    }

    #[tokio::test]
    async fn ac_317_doctor_reports_playwright_mcp_for_requested_cli() {
        async fn doctor_json(data: &std::path::Path, code: &std::path::Path, uri: &str) -> Value {
            let response = app_with_roots_and_file_overrides(
                AccessPolicy::default(),
                Ok(DataRoots {
                    data_root: data.to_path_buf(),
                    code_root: code.to_path_buf(),
                }),
                None,
                None,
            )
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::write(
            code.0.join(".mcp.json"),
            r#"{"mcpServers":{"playwright":{"command":"npx","args":["@playwright/mcp@latest"]}}}"#,
        )
        .unwrap();
        let claude = doctor_json(&data.0, &code.0, "/api/doctor?cli=claude").await;
        assert_eq!(claude["activeCli"], "claude");
        assert_eq!(claude["cliSource"], "query");
        assert_eq!(claude["playwrightMcp"]["claude"], true);
        assert!(
            claude["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|warning| {
                    warning
                        .as_str()
                        .is_none_or(|warning| !warning.contains("Playwright MCP"))
                })
        );

        fs::write(
            code.0.join("opencode.jsonc"),
            "{\n // JSONC comment\n \"mcp\": {\n  \"playwright\": {\"command\": [\"npx\", \"@playwright/mcp\"]},\n },\n}\n",
        )
        .unwrap();
        let opencode = doctor_json(&data.0, &code.0, "/api/doctor?cli=opencode").await;
        assert_eq!(opencode["activeCli"], "opencode");
        assert_eq!(opencode["playwrightMcp"]["opencode"], true);
        assert!(
            opencode["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|warning| {
                    warning
                        .as_str()
                        .is_none_or(|warning| !warning.contains("Playwright MCP"))
                })
        );

        let unsupported = doctor_json(&data.0, &code.0, "/api/doctor?cli=codex").await;
        assert_eq!(unsupported["activeCli"], "codex");
        assert_eq!(unsupported["playwrightMcp"], serde_json::json!({}));
        assert!(
            unsupported["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| {
                    warning.as_str().is_some_and(|warning| {
                        warning.contains("Playwright MCP check skipped for CLI: codex")
                    })
                })
        );

        let unknown = doctor_json(&data.0, &code.0, "/api/doctor?cli=vim").await;
        assert_eq!(unknown["activeCli"], "unknown");
        assert_eq!(unknown["cliSource"], "query");
        assert_eq!(unknown["playwrightMcp"], serde_json::json!({}));
        assert!(
            unknown["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| {
                    warning
                        .as_str()
                        .is_some_and(|warning| warning.contains("Unknown cli \"vim\""))
                })
        );
        assert!(
            unknown["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|warning| {
                    warning
                        .as_str()
                        .is_none_or(|warning| !warning.contains("Playwright MCP"))
                })
        );
    }
}
