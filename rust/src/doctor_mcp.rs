use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;
use serde_yaml_ng::Value as YamlValue;

use crate::clis;

const KNOWN_CLIS: &str =
    "claude, codex, opencode, pi, antigravity, grok, qwen, kimi, copilot, gemini, hermes, omp";
const MCP_CLIS: &[&str] = &["claude", "opencode", "omp", "antigravity"];

#[derive(Clone, Debug, Default)]
pub(crate) struct Diagnostics {
    pub active_cli: String,
    pub cli_source: String,
    pub playwright_mcp: BTreeMap<String, bool>,
    pub warnings: Vec<String>,
}

struct CliSelection {
    id: String,
    source: String,
    warning: Option<String>,
}

pub(crate) fn diagnose(
    data_root: &Path,
    code_root: &Path,
    env: &std::collections::HashMap<String, String>,
    cli_override: Option<&str>,
) -> Diagnostics {
    let selection = resolve_cli(data_root, code_root, env, cli_override);
    let config_env = config_env_with_dotenv(data_root, env);
    let mut diagnostics = Diagnostics {
        active_cli: selection.id.clone(),
        cli_source: selection.source,
        ..Diagnostics::default()
    };
    if let Some(warning) = selection.warning {
        diagnostics.warnings.push(warning);
    }

    if selection.id == "unknown" || selection.id == "unset" {
        return diagnostics;
    }
    if !MCP_CLIS.contains(&selection.id.as_str()) {
        diagnostics.warnings.push(format!(
            "Playwright MCP check skipped for CLI: {}\n→ doctor doesn't scan MCP configs for \"{}\". Verify your Playwright MCP setup manually for that CLI.\n  CLIs with scanning today: {}.",
            selection.id,
            selection.id,
            MCP_CLIS.join(", ")
        ));
        return diagnostics;
    }

    let (configured, omp_server) = match selection.id.as_str() {
        "claude" => (claude_playwright_configured(code_root, &config_env), None),
        "opencode" => (opencode_playwright_configured(code_root, &config_env), None),
        "antigravity" => (antigravity_playwright_configured(&config_env), None),
        "omp" => {
            let server = omp_effective_playwright(code_root, &config_env);
            let usable = server.is_some() && omp_browser_disabled(code_root, &config_env);
            (usable, server)
        }
        _ => unreachable!("MCP_CLIS contains only handled CLIs"),
    };
    diagnostics
        .playwright_mcp
        .insert(selection.id.clone(), configured);

    if configured {
        return diagnostics;
    }
    if selection.id == "omp"
        && let Some(server) = omp_server
    {
        diagnostics.warnings.push(format!(
            "Playwright MCP server defined in {}, but filtered by OMP native browser\n→ OMP drops browser MCP servers by default when its native browser is active.\n  To use Playwright MCP in OMP, disable the built-in browser by setting \"browser\": {{ \"enabled\": false }} in .omp/settings.json or .omp/config.yml (or run \"omp config set browser.enabled false\").",
            server.source
        ));
        return diagnostics;
    }

    let first_fix = match selection.id.as_str() {
        "antigravity" => {
            "No enabled Playwright MCP server was found in ~/.gemini/config/mcp_config.json (the file `agy mcp add` writes).".to_owned()
        }
        "claude" => format!(
            "No project-level MCP config, no server in .claude.json (~/.claude.json, or $CLAUDE_CONFIG_DIR/.claude.json when set), and no enabled plugin providing one, was detected for {}.",
            selection.id
        ),
        _ => format!(
            "No project-level MCP config was detected for {}.",
            selection.id
        ),
    };
    let second_fix = match selection.id.as_str() {
        "opencode" => "Add the Playwright MCP server to opencode.json (project; see opencode.example.json) or to the global ~/.config/opencode/opencode.json[c] (or $OPENCODE_CONFIG), or pass `?cli=<name>` if you actually run a different CLI.".to_owned(),
        "antigravity" => "Add it with: agy mcp add playwright -- npx @playwright/mcp@latest (add --browser msedge to use Edge), or pass `?cli=<name>` if you actually run a different CLI.".to_owned(),
        "omp" => "Add the Playwright MCP server to .omp/mcp.json, or pass `?cli=<name>` if you actually run a different CLI.".to_owned(),
        _ => format!(
            "Add the Playwright MCP server to your {} config, or install a plugin that provides it (e.g. /plugin install playwright@claude-plugins-official).",
            selection.id
        ),
    };
    diagnostics.warnings.push(format!(
        "Playwright MCP tools not detected (active CLI: {})\n→ {first_fix}\n  {second_fix}",
        selection.id
    ));
    diagnostics
}

fn config_env_with_dotenv(
    data_root: &Path,
    env: &std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, String> {
    let mut effective = env.clone();
    for key in [
        "HOME",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "CLAUDE_CONFIG_DIR",
        "XDG_CONFIG_HOME",
        "OPENCODE_CONFIG_DIR",
        "OPENCODE_CONFIG",
        "OMP_PROFILE",
        "PI_PROFILE",
        "PI_CONFIG_DIR",
        "PI_CODING_AGENT_DIR",
    ] {
        if clis::env_value(&effective, key, cfg!(windows)).is_none()
            && let Some(value) = clis::read_dotenv_value(data_root, key)
        {
            effective.insert(key.to_owned(), value);
        }
    }
    effective
}

fn resolve_cli(
    data_root: &Path,
    code_root: &Path,
    env: &std::collections::HashMap<String, String>,
    cli_override: Option<&str>,
) -> CliSelection {
    if let Some(value) = cli_override {
        return select_explicit(
            value,
            "query",
            format!("Unknown cli \"{value}\". Valid: {KNOWN_CLIS}."),
        );
    }

    let shell_value = clis::env_value(env, "CAREER_OPS_CLI", cfg!(windows));
    if let Some(value) = shell_value.filter(|value| !value.is_empty()) {
        return select_explicit(
            value,
            "env",
            format!("CAREER_OPS_CLI=\"{value}\" is not a recognized CLI. Valid: {KNOWN_CLIS}."),
        );
    }
    if shell_value.is_none()
        && let Some(value) = clis::read_dotenv_value(data_root, "CAREER_OPS_CLI")
    {
        let warning =
            format!("CAREER_OPS_CLI in .env is not a recognized CLI. Valid: {KNOWN_CLIS}.");
        return select_explicit(&value, ".env", warning);
    }

    let mut effective_env = env.clone();
    for key in ["PATH", "PATHEXT", "OPENCODE"] {
        if clis::env_value(&effective_env, key, cfg!(windows)).is_none()
            && let Some(value) = clis::read_dotenv_value(data_root, key)
        {
            effective_env.insert(key.to_owned(), value);
        }
    }
    if clis::env_value(&effective_env, "OPENCODE", cfg!(windows)) == Some("1") {
        return CliSelection {
            id: "opencode".to_owned(),
            source: "auto".to_owned(),
            warning: None,
        };
    }

    let has_opencode_config = ["opencode.json", "opencode.jsonc"]
        .iter()
        .any(|name| code_root.join(name).exists());
    let has_claude_config = [
        ".mcp.json",
        ".claude/settings.json",
        ".claude/settings.local.json",
    ]
    .iter()
    .any(|name| code_root.join(name).exists());
    if has_opencode_config && !has_claude_config {
        return CliSelection {
            id: "opencode".to_owned(),
            source: "auto".to_owned(),
            warning: None,
        };
    }

    let installed = clis::doctor_path_cli_ids(&effective_env, cfg!(windows));
    if installed.is_empty() || installed.contains(&"claude") {
        return CliSelection {
            id: "claude".to_owned(),
            source: "default".to_owned(),
            warning: None,
        };
    }
    if installed.len() == 1 {
        return CliSelection {
            id: installed[0].to_owned(),
            source: "path".to_owned(),
            warning: None,
        };
    }
    CliSelection {
        id: "unset".to_owned(),
        source: "path".to_owned(),
        warning: Some(format!(
            "Several agent CLIs are on PATH ({}) and none is selected. Pick one with `node remember-cli.mjs <cli>`.",
            installed.join(", ")
        )),
    }
}

fn select_explicit(value: &str, source: &str, invalid_warning: String) -> CliSelection {
    match clis::cli_name(value) {
        Some(_) => CliSelection {
            id: value.to_owned(),
            source: source.to_owned(),
            warning: None,
        },
        None => CliSelection {
            id: "unknown".to_owned(),
            source: source.to_owned(),
            warning: Some(invalid_warning),
        },
    }
}

fn parse_json_file(path: &Path) -> Option<Value> {
    let source = fs::read_to_string(path).ok()?;
    parse_json_config(path, &source)
}

fn parse_json_config(path: &Path, source: &str) -> Option<Value> {
    let extension = path.extension()?.to_string_lossy();
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    if extension.eq_ignore_ascii_case("jsonc") {
        let without_jsonc = strip_jsonc_syntax(source)?;
        serde_json::from_str(&without_jsonc).ok()
    } else {
        serde_json::from_str(source).ok()
    }
}

fn strip_jsonc_syntax(source: &str) -> Option<String> {
    let mut output = Vec::with_capacity(source.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut comment = None;
    let characters = source.chars().collect::<Vec<_>>();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        let next = characters.get(index + 1).copied();
        match comment {
            Some(Comment::Line) => {
                if character == '\n' {
                    comment = None;
                    output.push(character);
                }
                index += 1;
                continue;
            }
            Some(Comment::Block) => {
                if matches!(character, '\n' | '\r') {
                    output.push(character);
                }
                if character == '*' && next == Some('/') {
                    comment = None;
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
            None => {}
        }

        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if character == '"' {
            in_string = true;
            output.push(character);
            index += 1;
            continue;
        }
        if character == '/' && next == Some('/') {
            comment = Some(Comment::Line);
            index += 2;
            continue;
        }
        if character == '/' && next == Some('*') {
            comment = Some(Comment::Block);
            index += 2;
            continue;
        }
        if matches!(character, '}' | ']') {
            let mut back = output.len();
            while back > 0 && output[back - 1].is_whitespace() {
                back -= 1;
            }
            if back > 0 && output[back - 1] == ',' {
                output.remove(back - 1);
            }
        }
        output.push(character);
        index += 1;
    }
    (comment.is_none() && !in_string).then(|| output.into_iter().collect())
}

#[derive(Clone, Copy)]
enum Comment {
    Line,
    Block,
}

fn read_omp_config(path: &Path) -> Option<Value> {
    let source = fs::read_to_string(path).ok()?;
    parse_json_config(path, &source).or_else(|| {
        let yaml = serde_yaml_ng::from_str::<YamlValue>(&source).ok()?;
        serde_json::to_value(yaml).ok()
    })
}

fn is_playwright_server(server: &Value, allow_disabled: bool) -> bool {
    let Some(server) = server.as_object() else {
        return false;
    };
    if !allow_disabled && explicitly_false(server.get("enabled")) {
        return false;
    }
    let blob = serde_json::to_string(server)
        .unwrap_or_default()
        .to_lowercase();
    blob.contains("@playwright/mcp") || blob.contains("mcp-server-playwright")
}

fn explicitly_false(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(false)))
        || matches!(value, Some(Value::String(value)) if value == "false")
}

fn has_playwright_in(config: &Value, bare: bool) -> bool {
    let Some(config) = config.as_object() else {
        return false;
    };
    let mut buckets = Vec::new();
    if let Some(bucket) = config.get("mcpServers").and_then(Value::as_object) {
        buckets.push(bucket);
    }
    if let Some(bucket) = config.get("mcp").and_then(Value::as_object) {
        buckets.push(bucket);
    }
    if bare {
        buckets.push(config);
    }
    buckets.into_iter().any(|bucket| {
        bucket
            .values()
            .any(|server| is_playwright_server(server, false))
    })
}

fn claude_config_dir(env: &std::collections::HashMap<String, String>) -> PathBuf {
    clis::env_value(env, "CLAUDE_CONFIG_DIR", cfg!(windows))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| clis::home_path(env, cfg!(windows)).join(".claude"))
}

fn claude_playwright_configured(
    code_root: &Path,
    env: &std::collections::HashMap<String, String>,
) -> bool {
    for relative in [
        ".mcp.json",
        ".claude/settings.json",
        ".claude/settings.local.json",
    ] {
        if let Some(config) = parse_json_file(&code_root.join(relative))
            && has_playwright_in(&config, false)
        {
            return true;
        }
    }
    is_playwright_mcp_from_claude_json(code_root, env)
        || is_playwright_mcp_from_plugin(code_root, env)
}

fn is_playwright_mcp_from_claude_json(
    code_root: &Path,
    env: &std::collections::HashMap<String, String>,
) -> bool {
    let home = clis::home_path(env, cfg!(windows));
    let path = clis::env_value(env, "CLAUDE_CONFIG_DIR", cfg!(windows))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or(home)
        .join(".claude.json");
    let Some(config) = parse_json_file(&path) else {
        return false;
    };
    if has_playwright_in(&config, false) {
        return true;
    }
    let Some(projects) = config.get("projects").and_then(Value::as_object) else {
        return false;
    };
    let target = normalized_path(code_root);
    projects.iter().any(|(path, project)| {
        normalized_path(Path::new(path)) == target && has_playwright_in(project, false)
    })
}

fn normalized_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

fn is_playwright_mcp_from_plugin(
    code_root: &Path,
    env: &std::collections::HashMap<String, String>,
) -> bool {
    let config_dir = claude_config_dir(env);
    let mut enabled = BTreeMap::<String, Value>::new();
    let settings_paths = [
        config_dir.join("settings.json"),
        code_root.join(".claude/settings.json"),
        code_root.join(".claude/settings.local.json"),
    ];
    for path in settings_paths {
        if let Some(settings) = parse_json_file(&path)
            && let Some(entries) = settings.get("enabledPlugins").and_then(Value::as_object)
        {
            for (key, value) in entries {
                enabled.insert(key.clone(), value.clone());
            }
        }
    }
    if enabled.is_empty() {
        return false;
    }

    let Some(installed) = parse_json_file(&config_dir.join("plugins/installed_plugins.json"))
        .and_then(|config| config.get("plugins").cloned())
        .and_then(|plugins| plugins.as_object().cloned())
    else {
        return false;
    };
    enabled.iter().any(|(key, value)| {
        if value != &Value::Bool(true) {
            return false;
        }
        installed
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.get("installPath").and_then(Value::as_str))
            .filter(|path| !path.is_empty())
            .any(|path| {
                parse_json_file(&PathBuf::from(path).join(".mcp.json"))
                    .is_some_and(|config| has_playwright_in(&config, true))
            })
    })
}

fn opencode_playwright_configured(
    code_root: &Path,
    env: &std::collections::HashMap<String, String>,
) -> bool {
    let mut files = opencode_user_config_files(env);
    files.extend([
        code_root.join("opencode.json"),
        code_root.join("opencode.jsonc"),
    ]);
    let configs = files
        .iter()
        .filter_map(|path| parse_json_file(path))
        .collect::<Vec<_>>();
    let mut effective = BTreeMap::<String, Value>::new();
    for config in configs {
        for (name, server) in opencode_server_map(&config) {
            effective.insert(name, server);
        }
    }
    effective.values().any(|server| {
        !matches!(server.get("enabled"), Some(Value::Bool(false)))
            && is_playwright_server(server, false)
    })
}

fn opencode_user_config_files(env: &std::collections::HashMap<String, String>) -> Vec<PathBuf> {
    let home = clis::home_path(env, cfg!(windows));
    let default_dir = clis::env_value(env, "XDG_CONFIG_HOME", cfg!(windows))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
        .join("opencode");
    let names = ["opencode.json", "opencode.jsonc"];
    let mut files = names
        .iter()
        .map(|name| default_dir.join(name))
        .collect::<Vec<_>>();
    if let Some(custom_dir) =
        clis::env_value(env, "OPENCODE_CONFIG_DIR", cfg!(windows)).filter(|value| !value.is_empty())
        && Path::new(custom_dir) != default_dir
    {
        files.extend(
            names
                .iter()
                .map(|name| PathBuf::from(custom_dir).join(name)),
        );
    }
    if let Some(config) =
        clis::env_value(env, "OPENCODE_CONFIG", cfg!(windows)).filter(|value| !value.is_empty())
    {
        files.push(PathBuf::from(config));
    }
    files
}

fn opencode_server_map(config: &Value) -> BTreeMap<String, Value> {
    let Some(config) = config.as_object() else {
        return BTreeMap::new();
    };
    let mut servers = BTreeMap::new();
    if let Some(bucket) = config.get("mcpServers").and_then(Value::as_object) {
        servers.extend(
            bucket
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
    }
    if let Some(mcp) = config.get("mcp").and_then(Value::as_object) {
        if let Some(bucket) = mcp.get("servers").and_then(Value::as_object) {
            servers.extend(
                bucket
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        }
        servers.extend(
            mcp.iter()
                .filter(|(name, _)| name.as_str() != "servers")
                .map(|(name, value)| (name.clone(), value.clone())),
        );
    }
    servers
}

fn antigravity_playwright_configured(env: &std::collections::HashMap<String, String>) -> bool {
    let path = clis::home_path(env, cfg!(windows)).join(".gemini/config/mcp_config.json");
    let Some(config) = parse_json_file(&path) else {
        return false;
    };
    let Some(servers) = config.get("mcpServers").and_then(Value::as_object) else {
        return false;
    };
    servers.values().any(|server| {
        let disabled = explicitly_true(server.get("disabled"));
        !disabled && is_playwright_server(server, true)
    })
}

fn explicitly_true(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(true)))
        || matches!(value, Some(Value::String(value)) if value == "true")
}

#[derive(Clone)]
struct OmpServer {
    name: String,
    definition: Value,
    source: String,
}

fn omp_effective_playwright(
    code_root: &Path,
    env: &std::collections::HashMap<String, String>,
) -> Option<OmpServer> {
    let project_enabled = omp_project_mcp_enabled(code_root, env);
    let claude_user_enabled = omp_claude_user_provider_enabled(code_root, env);
    let home = clis::home_path(env, cfg!(windows));
    let claude_home = clis::env_value(env, "CLAUDE_CONFIG_DIR", cfg!(windows))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.clone());
    let claude_config = clis::env_value(env, "CLAUDE_CONFIG_DIR", cfg!(windows))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));

    let mut sources = Vec::new();
    if claude_user_enabled {
        sources.push((
            claude_config.join("mcp.json"),
            "the Claude user mcp.json",
            false,
        ));
        sources.push((
            claude_home.join(".claude.json"),
            "the Claude user .claude.json",
            false,
        ));
    }
    if project_enabled {
        sources.push((code_root.join(".mcp.json"), ".mcp.json", false));
        sources.push((code_root.join("mcp.json"), "mcp.json", false));
        sources.push((
            code_root.join(".claude/.mcp.json"),
            ".claude/.mcp.json",
            false,
        ));
        sources.push((
            code_root.join(".claude/mcp.json"),
            ".claude/mcp.json",
            false,
        ));
    }
    let agent_dir = omp_agent_dir(env, code_root);
    sources.push((agent_dir.join(".mcp.json"), "the OMP user mcp.json", false));
    sources.push((agent_dir.join("mcp.json"), "the OMP user mcp.json", true));
    if project_enabled {
        sources.push((code_root.join(".omp/.mcp.json"), ".omp/.mcp.json", false));
        sources.push((code_root.join(".omp/mcp.json"), ".omp/mcp.json", false));
    }

    let mut disabled = HashSet::new();
    let mut forced_enabled = HashSet::new();
    let mut effective = Vec::<OmpServer>::new();
    for (path, source, user_overrides) in sources {
        let Some(config) = read_omp_config(&path) else {
            continue;
        };
        let Some(config) = config.as_object() else {
            continue;
        };
        if user_overrides {
            add_name_set(config.get("disabledServers"), &mut disabled);
            add_name_set(config.get("enabledServers"), &mut forced_enabled);
        }
        for key in ["mcpServers", "mcp"] {
            let Some(servers) = config.get(key).and_then(Value::as_object) else {
                continue;
            };
            for (name, definition) in servers {
                if !definition.is_object() {
                    continue;
                }
                let normalized = name.to_lowercase();
                let entry = OmpServer {
                    name: name.clone(),
                    definition: definition.clone(),
                    source: source.to_owned(),
                };
                if let Some(index) = effective
                    .iter()
                    .position(|existing| existing.name.to_lowercase() == normalized)
                {
                    effective[index] = entry;
                } else {
                    effective.push(entry);
                }
            }
        }
    }

    effective.into_iter().find(|entry| {
        let name = entry.name.to_lowercase();
        if disabled.contains(&name) {
            return false;
        }
        let forced = forced_enabled.contains(&name);
        if !forced && explicitly_false(entry.definition.get("enabled")) {
            return false;
        }
        is_playwright_server(&entry.definition, forced)
    })
}

fn add_name_set(value: Option<&Value>, output: &mut HashSet<String>) {
    for name in value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        output.insert(name.to_lowercase());
    }
}

fn omp_agent_dir(env: &std::collections::HashMap<String, String>, dotenv_root: &Path) -> PathBuf {
    let home = clis::home_path(env, cfg!(windows));
    let profile = env_or_dotenv(env, "OMP_PROFILE", dotenv_root);
    let profile = profile
        .or_else(|| env_or_dotenv(env, "PI_PROFILE", dotenv_root))
        .unwrap_or_default();
    let config_dir = env_or_dotenv(env, "PI_CONFIG_DIR", dotenv_root)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ".omp".to_owned());
    if !profile.trim().is_empty() && profile.trim() != "default" {
        return home
            .join(config_dir)
            .join("profiles")
            .join(profile.trim())
            .join("agent");
    }
    if let Some(value) =
        env_or_dotenv(env, "PI_CODING_AGENT_DIR", dotenv_root).filter(|value| !value.is_empty())
    {
        return PathBuf::from(value);
    }
    home.join(config_dir).join("agent")
}

fn omp_user_config_files(
    env: &std::collections::HashMap<String, String>,
    dotenv_root: &Path,
) -> Vec<PathBuf> {
    let dir = omp_agent_dir(env, dotenv_root);
    let yaml = dir.join("config.yml");
    let yaml_long = dir.join("config.yaml");
    if yaml.exists() {
        vec![yaml]
    } else if yaml_long.exists() {
        vec![yaml_long]
    } else {
        vec![dir.join("settings.json")]
    }
}

fn omp_project_config_files(root: &Path) -> [PathBuf; 2] {
    [
        root.join(".omp/config.yml"),
        root.join(".omp/settings.json"),
    ]
}

fn omp_project_mcp_enabled(root: &Path, env: &std::collections::HashMap<String, String>) -> bool {
    for path in omp_project_config_files(root)
        .into_iter()
        .chain(omp_user_config_files(env, root))
    {
        if let Some(state) =
            read_omp_config(&path).and_then(|config| omp_enable_project_state(&config))
        {
            return state;
        }
    }
    true
}

fn omp_enable_project_state(config: &Value) -> Option<bool> {
    let object = config.as_object()?;
    if let Some(value) = object.get("mcp.enableProjectConfig")
        && let Some(state) = explicit_switch(value)
    {
        return Some(state);
    }
    object
        .get("mcp")
        .and_then(Value::as_object)
        .and_then(|mcp| mcp.get("enableProjectConfig"))
        .and_then(explicit_switch)
}

fn omp_claude_user_provider_enabled(
    root: &Path,
    env: &std::collections::HashMap<String, String>,
) -> bool {
    let configs = omp_project_config_files(root)
        .into_iter()
        .chain(omp_user_config_files(env, root))
        .filter_map(|path| read_omp_config(&path))
        .collect::<Vec<_>>();
    let list_for = |key: &str| {
        configs
            .iter()
            .find_map(|config| config.get(key).and_then(Value::as_array))
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_lowercase)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    if list_for("disabledProviders")
        .iter()
        .any(|value| value == "claude")
    {
        return false;
    }
    if list_for("enabledProviders")
        .iter()
        .any(|value| value == "claude")
    {
        return true;
    }
    clis::env_value(env, "CLAUDE_CONFIG_DIR", cfg!(windows)).is_some_and(|value| !value.is_empty())
}

fn omp_browser_disabled(root: &Path, env: &std::collections::HashMap<String, String>) -> bool {
    for path in omp_project_config_files(root)
        .into_iter()
        .chain(omp_user_config_files(env, root))
    {
        let Some(config) = read_omp_config(&path) else {
            continue;
        };
        if let Some(state) = omp_browser_state(&config) {
            return !state;
        }
    }
    false
}

fn omp_browser_state(config: &Value) -> Option<bool> {
    let object = config.as_object()?;
    for key in ["browser", "browser.enabled"] {
        if let Some(value) = object.get(key)
            && let Some(state) = explicit_switch(value)
        {
            return Some(state);
        }
    }
    object
        .get("browser")
        .and_then(Value::as_object)
        .and_then(|browser| browser.get("enabled"))
        .and_then(explicit_switch)
}

fn explicit_switch(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::String(value) => match value.trim().to_lowercase().as_str() {
            "false" | "off" | "disabled" | "no" => Some(false),
            "true" | "on" | "enabled" | "yes" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

fn env_or_dotenv(
    env: &std::collections::HashMap<String, String>,
    key: &str,
    data_root: &Path,
) -> Option<String> {
    clis::env_value(env, key, cfg!(windows))
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| clis::read_dotenv_value(data_root, key))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::{diagnose, parse_json_config};

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "career-ops-rust-doctor-mcp-{}-{}",
                std::process::id(),
                NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const PLAYWRIGHT: &str = "{\"command\":\"npx\",\"args\":[\"@playwright/mcp@latest\"]}";

    fn env_with_home(home: &std::path::Path) -> HashMap<String, String> {
        HashMap::from([
            ("HOME".to_owned(), home.to_string_lossy().into_owned()),
            (
                "USERPROFILE".to_owned(),
                home.to_string_lossy().into_owned(),
            ),
            ("PATH".to_owned(), String::new()),
        ])
    }

    #[test]
    fn ac_317_active_cli_precedence_and_sources_match_legacy() {
        let data = TempRoot::new();
        let code = TempRoot::new();
        let env = HashMap::from([
            ("CAREER_OPS_CLI".to_owned(), "claude".to_owned()),
            ("OPENCODE".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), String::new()),
        ]);
        let query = diagnose(&data.0, &code.0, &env, Some("opencode"));
        assert_eq!(query.active_cli, "opencode");
        assert_eq!(query.cli_source, "query");

        let explicit = diagnose(&data.0, &code.0, &env, None);
        assert_eq!(explicit.active_cli, "claude");
        assert_eq!(explicit.cli_source, "env");

        fs::write(data.0.join(".env"), "CAREER_OPS_CLI=opencode\n").unwrap();
        let dotenv = diagnose(
            &data.0,
            &code.0,
            &HashMap::from([("PATH".to_owned(), String::new())]),
            None,
        );
        assert_eq!(dotenv.active_cli, "opencode");
        assert_eq!(dotenv.cli_source, ".env");

        fs::remove_file(data.0.join(".env")).unwrap();
        let marker = diagnose(&data.0, &code.0, &env, None);
        assert_eq!(marker.active_cli, "claude");
        assert_eq!(marker.cli_source, "env");

        let marker_only = HashMap::from([
            ("OPENCODE".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), String::new()),
        ]);
        let runtime = diagnose(&data.0, &code.0, &marker_only, None);
        assert_eq!(runtime.active_cli, "opencode");
        assert_eq!(runtime.cli_source, "auto");

        fs::write(code.0.join("opencode.json"), "{}").unwrap();
        let hint = diagnose(
            &data.0,
            &code.0,
            &HashMap::from([("PATH".to_owned(), String::new())]),
            None,
        );
        assert_eq!(hint.active_cli, "opencode");
        assert_eq!(hint.cli_source, "auto");

        fs::remove_file(code.0.join("opencode.json")).unwrap();
        let default = diagnose(
            &data.0,
            &code.0,
            &HashMap::from([("PATH".to_owned(), String::new())]),
            None,
        );
        assert_eq!(default.active_cli, "claude");
        assert_eq!(default.cli_source, "default");
    }

    #[cfg(unix)]
    #[test]
    fn ac_317_single_path_cli_is_selected_without_spawning_it() {
        use std::os::unix::fs::PermissionsExt;

        let data = TempRoot::new();
        let code = TempRoot::new();
        let bin = TempRoot::new();
        let executable = bin.0.join("opencode");
        fs::write(&executable, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let env = HashMap::from([("PATH".to_owned(), bin.0.to_string_lossy().into_owned())]);

        let selection = diagnose(&data.0, &code.0, &env, None);
        assert_eq!(selection.active_cli, "opencode");
        assert_eq!(selection.cli_source, "path");
        assert!(
            selection
                .warnings
                .iter()
                .any(|warning| warning.contains("active CLI: opencode"))
        );
    }

    #[test]
    fn ac_317_claude_project_user_project_key_and_enabled_plugin_sources_are_read_only() {
        let data = TempRoot::new();
        let code = TempRoot::new();
        let home = TempRoot::new();
        let mut env = env_with_home(&home.0);
        env.insert(
            "CLAUDE_CONFIG_DIR".to_owned(),
            home.0.to_string_lossy().into_owned(),
        );

        let project_path = code.0.join(".claude/settings.json");
        fs::create_dir_all(project_path.parent().unwrap()).unwrap();
        fs::write(
            &project_path,
            format!("{{\"mcpServers\":{{\"playwright\":{PLAYWRIGHT}}}}}"),
        )
        .unwrap();
        assert!(diagnose(&data.0, &code.0, &env, Some("claude")).playwright_mcp["claude"]);
        fs::remove_file(&project_path).unwrap();

        let local_project = code.0.to_string_lossy().replace('/', "\\").to_uppercase();
        let claude_json = home.0.join(".claude.json");
        fs::write(
            &claude_json,
            serde_json::to_vec(&serde_json::json!({
                "mcpServers": {
                    "playwright": serde_json::from_str::<serde_json::Value>(PLAYWRIGHT).unwrap()
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(diagnose(&data.0, &code.0, &env, Some("claude")).playwright_mcp["claude"]);

        let playwright: serde_json::Value = serde_json::from_str(PLAYWRIGHT).unwrap();
        let mut project_servers = serde_json::Map::new();
        project_servers.insert("playwright".to_owned(), playwright);
        let project = serde_json::json!({"mcpServers": project_servers});
        let mut projects = serde_json::Map::new();
        projects.insert(local_project, project);
        fs::write(
            &claude_json,
            serde_json::to_vec(&serde_json::json!({"projects": projects})).unwrap(),
        )
        .unwrap();
        assert!(diagnose(&data.0, &code.0, &env, Some("claude")).playwright_mcp["claude"]);
        fs::remove_file(claude_json).unwrap();

        let install = home.0.join("plugins/cache/playwright");
        fs::create_dir_all(&install).unwrap();
        fs::write(
            home.0.join("settings.json"),
            "{\"enabledPlugins\":{\"playwright@official\":true}}",
        )
        .unwrap();
        fs::create_dir_all(home.0.join("plugins")).unwrap();
        fs::write(
            home.0.join("plugins/installed_plugins.json"),
            format!(
                "{{\"plugins\":{{\"playwright@official\":[{{\"installPath\":\"{}\"}}]}}}}",
                install.display()
            ),
        )
        .unwrap();
        fs::write(
            install.join(".mcp.json"),
            format!("{{\"playwright\":{PLAYWRIGHT}}}"),
        )
        .unwrap();
        assert!(diagnose(&data.0, &code.0, &env, Some("claude")).playwright_mcp["claude"]);

        fs::write(
            code.0.join(".claude/settings.local.json"),
            "{\"enabledPlugins\":{\"playwright@official\":false}}",
        )
        .unwrap();
        assert!(!diagnose(&data.0, &code.0, &env, Some("claude")).playwright_mcp["claude"]);
    }

    #[test]
    fn ac_317_opencode_merges_user_and_project_servers_and_parses_jsonc_only_by_extension() {
        let data = TempRoot::new();
        let code = TempRoot::new();
        let home = TempRoot::new();
        let mut env = env_with_home(&home.0);
        let global = home.0.join(".config/opencode/opencode.json");
        fs::create_dir_all(global.parent().unwrap()).unwrap();
        fs::write(
            &global,
            format!("{{\"mcp\":{{\"playwright\":{PLAYWRIGHT}}}}}"),
        )
        .unwrap();
        fs::write(
            code.0.join("opencode.json"),
            "{\"mcp\":{\"servers\":{\"playwright\":{\"enabled\":false}}}}",
        )
        .unwrap();
        let overridden = diagnose(&data.0, &code.0, &env, Some("opencode"));
        assert!(!overridden.playwright_mcp["opencode"]);
        assert!(
            overridden
                .warnings
                .iter()
                .any(|warning| warning.contains("active CLI: opencode"))
        );

        fs::write(
            code.0.join("opencode.json"),
            "{\"mcp\":{\"servers\":{\"playwright\":{\"command\":\"node\",\"args\":[\"unrelated\"]}}}}",
        )
        .unwrap();
        let replaced = diagnose(&data.0, &code.0, &env, Some("opencode"));
        assert!(!replaced.playwright_mcp["opencode"]);

        fs::remove_file(code.0.join("opencode.json")).unwrap();
        let inherited = diagnose(&data.0, &code.0, &env, Some("opencode"));
        assert!(inherited.playwright_mcp["opencode"]);

        let custom = home.0.join("custom-opencode");
        fs::create_dir_all(&custom).unwrap();
        fs::write(
            custom.join("opencode.json"),
            format!("{{\"mcp\":{{\"extra\":{PLAYWRIGHT}}}}}"),
        )
        .unwrap();
        env.insert(
            "OPENCODE_CONFIG_DIR".to_owned(),
            custom.to_string_lossy().into_owned(),
        );
        assert!(diagnose(&data.0, &code.0, &env, Some("opencode")).playwright_mcp["opencode"]);

        fs::remove_file(&global).unwrap();
        fs::remove_file(custom.join("opencode.json")).unwrap();
        fs::write(
            code.0.join("opencode.jsonc"),
            "{\n // Keep URLs such as https://example.test intact\n \"mcp\": {\"playwright\": {\"command\": [\"@playwright/mcp\",],},},\n}\n",
        )
        .unwrap();
        assert!(diagnose(&data.0, &code.0, &env, Some("opencode")).playwright_mcp["opencode"]);
        let malformed = "{\"a\": [ }";
        assert!(parse_json_config(&code.0.join("bad.jsonc"), malformed).is_none());
        assert!(parse_json_config(&code.0.join("bad.json"), malformed).is_none());

        let jsonc_source = fs::read_to_string(code.0.join("opencode.jsonc")).unwrap();
        assert!(parse_json_config(&code.0.join("same.jsonc"), &jsonc_source).is_some());
        assert!(parse_json_config(&code.0.join("same.json"), &jsonc_source).is_none());

        fs::remove_file(code.0.join("opencode.jsonc")).unwrap();
        let dotenv_config = home.0.join("dotenv-opencode.json");
        fs::write(
            &dotenv_config,
            format!("{{\"mcp\":{{\"playwright\":{PLAYWRIGHT}}}}}"),
        )
        .unwrap();
        fs::write(
            data.0.join(".env"),
            format!("OPENCODE_CONFIG={}\n", dotenv_config.display()),
        )
        .unwrap();
        let process_env = env_with_home(&home.0);
        assert!(
            diagnose(&data.0, &code.0, &process_env, Some("opencode")).playwright_mcp["opencode"]
        );
    }

    #[test]
    fn ac_317_omp_browser_gate_and_antigravity_disabled_flag_are_respected() {
        let data = TempRoot::new();
        let code = TempRoot::new();
        let home = TempRoot::new();
        let env = env_with_home(&home.0);
        fs::create_dir_all(code.0.join(".omp")).unwrap();
        fs::write(
            code.0.join(".omp/mcp.json"),
            format!("{{\"mcpServers\":{{\"playwright\":{PLAYWRIGHT}}}}}"),
        )
        .unwrap();
        fs::write(
            code.0.join(".omp/settings.json"),
            "{\"browser\":{\"enabled\":false}}",
        )
        .unwrap();
        let omp_enabled = diagnose(&data.0, &code.0, &env, Some("omp"));
        assert!(omp_enabled.playwright_mcp["omp"]);

        fs::write(
            code.0.join(".omp/settings.json"),
            "{\"browser\":{\"enabled\":true}}",
        )
        .unwrap();
        let omp_filtered = diagnose(&data.0, &code.0, &env, Some("omp"));
        assert!(!omp_filtered.playwright_mcp["omp"]);
        assert!(
            omp_filtered
                .warnings
                .iter()
                .any(|warning| warning.contains("filtered by OMP native browser"))
        );

        fs::write(
            code.0.join(".omp/settings.json"),
            "{\"browser\":{\"enabled\":false},\"mcp\":{\"enableProjectConfig\":false}}",
        )
        .unwrap();
        let project_config_disabled = diagnose(&data.0, &code.0, &env, Some("omp"));
        assert!(!project_config_disabled.playwright_mcp["omp"]);

        fs::remove_file(code.0.join(".omp/settings.json")).unwrap();
        let omp_user_settings = home.0.join(".omp/agent/settings.json");
        fs::create_dir_all(omp_user_settings.parent().unwrap()).unwrap();
        fs::write(
            &omp_user_settings,
            "{\"mcp\":{\"enableProjectConfig\":false}}",
        )
        .unwrap();
        let user_config_disabled = diagnose(&data.0, &code.0, &env, Some("omp"));
        assert!(!user_config_disabled.playwright_mcp["omp"]);

        let agy_config = home.0.join(".gemini/config/mcp_config.json");
        fs::create_dir_all(agy_config.parent().unwrap()).unwrap();
        fs::write(
            &agy_config,
            serde_json::to_vec(&serde_json::json!({
                "mcpServers": {
                    "playwright": {
                        "enabled": false,
                        "command": "npx",
                        "args": ["@playwright/mcp@latest"],
                        "disabled": false,
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            diagnose(&data.0, &code.0, &env, Some("antigravity")).playwright_mcp["antigravity"]
        );
        fs::write(
            &agy_config,
            serde_json::to_vec(&serde_json::json!({
                "mcpServers": {
                    "playwright": {
                        "command": "npx",
                        "args": ["@playwright/mcp@latest"],
                        "disabled": true,
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            !diagnose(&data.0, &code.0, &env, Some("antigravity")).playwright_mcp["antigravity"]
        );
    }
}
