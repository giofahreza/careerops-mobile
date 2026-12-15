use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::AppState;

#[derive(Clone, Debug, PartialEq, Serialize)]
struct CliEntry {
    id: &'static str,
    name: &'static str,
    run: &'static str,
    url: &'static str,
    installed: bool,
    path: Option<String>,
}

#[derive(Clone, Copy)]
struct CliSpec {
    id: &'static str,
    name: &'static str,
    bin: &'static str,
    run: &'static str,
    url: &'static str,
}

pub(crate) struct ResolvedCli {
    pub(crate) id: &'static str,
    pub(crate) path: PathBuf,
}

pub(crate) struct CliResolution {
    pub(crate) cli: ResolvedCli,
    pub(crate) substituted_from: Option<String>,
}

const KNOWN: &[CliSpec] = &[
    CliSpec {
        id: "claude",
        name: "Claude Code",
        bin: "claude",
        run: "claude -p",
        url: "https://claude.ai/code",
    },
    CliSpec {
        id: "codex",
        name: "Codex",
        bin: "codex",
        run: "codex exec",
        url: "https://github.com/openai/codex",
    },
    CliSpec {
        id: "gemini",
        name: "Gemini CLI",
        bin: "gemini",
        run: "gemini -p",
        url: "https://github.com/google-gemini/gemini-cli",
    },
    CliSpec {
        id: "kimi",
        name: "Kimi Code CLI",
        bin: "kimi",
        run: "kimi -p",
        url: "https://www.kimi.com/code/docs/en/",
    },
    CliSpec {
        id: "opencode",
        name: "OpenCode",
        bin: "opencode",
        run: "opencode run",
        url: "https://opencode.ai",
    },
    CliSpec {
        id: "pi",
        name: "Pi",
        bin: "pi",
        run: "pi -p",
        url: "https://github.com/earendil-works/pi",
    },
    CliSpec {
        id: "copilot",
        name: "GitHub Copilot CLI",
        bin: "copilot",
        run: "copilot -p",
        url: "https://docs.github.com/en/copilot/github-copilot-in-the-cli",
    },
    CliSpec {
        id: "qwen",
        name: "Qwen CLI",
        bin: "qwen",
        run: "qwen -p",
        url: "https://qwen.ai/qwencode",
    },
    CliSpec {
        id: "antigravity",
        name: "Antigravity CLI",
        bin: "agy",
        run: "agy -p",
        url: "https://antigravity.google",
    },
    CliSpec {
        id: "grok",
        name: "Grok Build CLI",
        bin: "grok",
        run: "grok -p",
        url: "https://docs.x.ai/build/overview",
    },
    CliSpec {
        id: "hermes",
        name: "Hermes Agent",
        bin: "hermes",
        run: "hermes chat",
        url: "https://github.com/NousResearch/hermes-agent",
    },
    CliSpec {
        id: "omp",
        name: "Oh My Pi",
        bin: "omp",
        run: "omp -p",
        url: "https://github.com/can1357/oh-my-pi",
    },
];

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";
const DOCTOR_CLI_ORDER: [&str; 12] = [
    "claude",
    "codex",
    "opencode",
    "pi",
    "antigravity",
    "grok",
    "qwen",
    "kimi",
    "copilot",
    "gemini",
    "hermes",
    "omp",
];

pub async fn get(State(state): State<AppState>) -> Response {
    let env: HashMap<String, String> = env::vars().collect();
    let home = home_path(&env, cfg!(windows));
    let clis = detect_clis(&env, &home, cfg!(windows));
    let remembered = state
        .data_root
        .as_deref()
        .and_then(|root| read_remembered_cli(root, &env));
    Json(serde_json::json!({ "clis": clis, "remembered": remembered })).into_response()
}

fn detect_clis(env: &HashMap<String, String>, home: &Path, windows: bool) -> Vec<CliEntry> {
    let search_dirs = search_dirs(env, home, windows);
    let pathext = pathext(env, windows);
    KNOWN
        .iter()
        .map(|spec| {
            let path = find_bin(spec.bin, &search_dirs, windows, pathext);
            CliEntry {
                id: spec.id,
                name: spec.name,
                run: spec.run,
                url: spec.url,
                installed: path.is_some(),
                path: path.map(|path| path.to_string_lossy().into_owned()),
            }
        })
        .collect()
}

/// Resolve one installed CLI without falling back to another saved or installed
/// runtime. Callers that execute a model must keep the requested identity tied to
/// the permissions they apply.
pub(crate) fn resolve_cli(id: &str) -> Option<ResolvedCli> {
    let env: HashMap<String, String> = env::vars().collect();
    let home = home_path(&env, cfg!(windows));
    let search_dirs = search_dirs(&env, &home, cfg!(windows));
    let pathext = pathext(&env, cfg!(windows));
    let spec = KNOWN.iter().find(|spec| spec.id == id)?;
    let path = find_bin(spec.bin, &search_dirs, cfg!(windows), pathext)?;
    Some(ResolvedCli { id: spec.id, path })
}

/// Resolve the requested CLI, then apply the run page's saved-selection fallback:
/// a remembered installed CLI, or the sole installed CLI when the selection is stale.
pub(crate) fn resolve_cli_or_fallback(root: &Path, id: &str) -> Option<CliResolution> {
    if let Some(cli) = resolve_cli(id) {
        return Some(CliResolution {
            cli,
            substituted_from: None,
        });
    }

    let env: HashMap<String, String> = env::vars().collect();
    let home = home_path(&env, cfg!(windows));
    let search_dirs = search_dirs(&env, &home, cfg!(windows));
    let pathext = pathext(&env, cfg!(windows));
    let installed = KNOWN
        .iter()
        .filter_map(|spec| {
            let path = find_bin(spec.bin, &search_dirs, cfg!(windows), pathext)?;
            Some(ResolvedCli { id: spec.id, path })
        })
        .collect::<Vec<_>>();
    let remembered = read_remembered_cli(root, &env);
    let selected = remembered
        .as_deref()
        .and_then(|remembered| installed.iter().position(|cli| cli.id == remembered))
        .or_else(|| (installed.len() == 1).then_some(0))?;
    let cli = installed.into_iter().nth(selected)?;
    Some(CliResolution {
        cli,
        substituted_from: Some(id.to_owned()),
    })
}

pub(crate) fn installed_cli_ids() -> Vec<&'static str> {
    let env: HashMap<String, String> = env::vars().collect();
    let home = home_path(&env, cfg!(windows));
    let search_dirs = search_dirs(&env, &home, cfg!(windows));
    let pathext = pathext(&env, cfg!(windows));
    KNOWN
        .iter()
        .filter(|spec| find_bin(spec.bin, &search_dirs, cfg!(windows), pathext).is_some())
        .map(|spec| spec.id)
        .collect()
}

/// Return known CLIs that are executable on the literal PATH, in the order
/// used by `doctor.mjs`. The doctor intentionally does not search the extra
/// install directories that `/api/clis` checks.
pub(crate) fn doctor_path_cli_ids(
    env: &HashMap<String, String>,
    windows: bool,
) -> Vec<&'static str> {
    let Some(path) = env_value(env, "PATH", windows).filter(|path| !path.is_empty()) else {
        return Vec::new();
    };
    let separator = if windows { ';' } else { ':' };
    let dirs = path
        .split(separator)
        .filter_map(|dir| {
            if dir.is_empty() {
                (!windows).then(|| PathBuf::from("."))
            } else {
                Some(PathBuf::from(dir))
            }
        })
        .collect::<Vec<_>>();
    let extensions = pathext(env, windows);
    DOCTOR_CLI_ORDER
        .iter()
        .filter_map(|id| {
            let spec = KNOWN.iter().find(|spec| spec.id == *id)?;
            dirs.iter()
                .any(|dir| {
                    find_bin(spec.bin, std::slice::from_ref(dir), windows, extensions).is_some()
                })
                .then_some(spec.id)
        })
        .collect()
}

pub(crate) fn cli_name(id: &str) -> Option<&'static str> {
    KNOWN
        .iter()
        .find(|spec| spec.id == id)
        .map(|spec| spec.name)
}

/// Resolve a helper executable such as `node` from the same search locations
/// used by `/api/clis`.
#[cfg(windows)]
pub(crate) fn resolve_binary(bin: &str) -> Option<PathBuf> {
    let env: HashMap<String, String> = env::vars().collect();
    let home = home_path(&env, cfg!(windows));
    let search_dirs = search_dirs(&env, &home, cfg!(windows));
    let pathext = pathext(&env, cfg!(windows));
    find_bin(bin, &search_dirs, cfg!(windows), pathext)
}

fn search_dirs(env: &HashMap<String, String>, home: &Path, windows: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = env_value(env, "PATH", windows) {
        dirs.extend(split_search_path(path, windows));
    }
    let mut extra = vec![
        home.join(".local/bin"),
        home.join(".grok/bin"),
        home.join(".npm-global/bin"),
        home.join(".bun/bin"),
        home.join(".deno/bin"),
        home.join(".kimi-code/bin"),
        home.join(".opencode/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
    ];
    if windows {
        let local_app_data = env_value(env, "LOCALAPPDATA", windows)
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Local"));
        let app_data = env_value(env, "APPDATA", windows)
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"));
        extra.extend([
            local_app_data.join("agy/bin"),
            local_app_data.join("grok/bin"),
            local_app_data.join("Microsoft/WindowsApps"),
            app_data.join("npm"),
        ]);
    }
    dirs.extend(extra);
    let mut seen = HashSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

pub(crate) fn env_value<'a>(
    env: &'a HashMap<String, String>,
    key: &str,
    windows: bool,
) -> Option<&'a str> {
    if windows {
        env.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    } else {
        env.get(key).map(String::as_str)
    }
}

fn pathext(env: &HashMap<String, String>, windows: bool) -> &str {
    env_value(env, "PATHEXT", windows)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PATHEXT)
}

fn split_search_path(value: &str, windows: bool) -> Vec<PathBuf> {
    let separator = if windows { ';' } else { ':' };
    value
        .split(separator)
        .filter(|item| !item.is_empty())
        .map(PathBuf::from)
        .collect()
}

pub(crate) fn home_path(env: &HashMap<String, String>, windows: bool) -> PathBuf {
    let user_profile = || {
        env_value(env, "USERPROFILE", windows)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = || {
        env_value(env, "HOME", windows)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let drive_home = || {
        let drive = env_value(env, "HOMEDRIVE", windows)?;
        let path = env_value(env, "HOMEPATH", windows)?;
        Some(PathBuf::from(format!("{drive}{path}")))
    };
    if windows {
        user_profile()
            .or_else(drive_home)
            .or_else(home)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        home()
            .or_else(user_profile)
            .or_else(drive_home)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

fn find_bin(bin: &str, dirs: &[PathBuf], windows: bool, pathext: &str) -> Option<PathBuf> {
    let extensions: Vec<&str> = if windows {
        let pathext = if pathext.is_empty() {
            DEFAULT_PATHEXT
        } else {
            pathext
        };
        pathext
            .split(';')
            .map(str::trim)
            .filter(|extension| {
                [".com", ".exe", ".bat", ".cmd"]
                    .iter()
                    .any(|supported| extension.eq_ignore_ascii_case(supported))
            })
            .collect()
    } else {
        Vec::new()
    };
    for dir in dirs {
        if executable_candidate(&dir.join(bin), windows) {
            return Some(dir.join(bin));
        }
        for extension in &extensions {
            let candidate = dir.join(format!("{bin}{extension}"));
            if executable_candidate(&candidate, windows) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(unix)]
fn executable_candidate(path: &Path, _windows: bool) -> bool {
    if !fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // Match Node's fs.accessSync(path, X_OK), including the current user's
    // effective permissions and symlink resolution.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(windows)]
fn executable_candidate(path: &Path, _windows: bool) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

#[cfg(not(any(unix, windows)))]
fn executable_candidate(path: &Path, _windows: bool) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn read_remembered_cli(root: &Path, env: &HashMap<String, String>) -> Option<String> {
    if let Some(value) = env.get("CAREER_OPS_CLI").filter(|value| !value.is_empty()) {
        return Some(value.clone());
    }
    read_dotenv_value(root, "CAREER_OPS_CLI")
}

pub(crate) fn read_dotenv_value(root: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(root.join(".env")).ok()?;
    let mut value = None;
    for line in text.lines() {
        let line = line.trim();
        let line = if let Some(rest) = line.strip_prefix("export") {
            if rest.chars().next().is_some_and(char::is_whitespace) {
                rest.trim_start()
            } else {
                line
            }
        } else {
            line
        };
        let Some((line_key, raw)) = line.split_once('=') else {
            continue;
        };
        if !line_key.trim().eq(key) {
            continue;
        }
        let parsed = unquote(raw.trim());
        if !parsed.is_empty() {
            value = Some(parsed);
        } else {
            value = None;
        }
    }
    value
}

fn unquote(raw: &str) -> String {
    if let Some(quote) = raw
        .chars()
        .next()
        .filter(|quote| matches!(quote, '\'' | '"' | '`'))
        && let Some((inner, _)) = raw[quote.len_utf8()..].split_once(quote)
    {
        return inner.to_owned();
    }
    raw.split('#').next().unwrap_or_default().trim().to_owned()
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

    use crate::{app_with_data_root, origin_guard::AccessPolicy};

    use super::{detect_clis, doctor_path_cli_ids, find_bin, home_path, read_remembered_cli};

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "career-ops-rust-clis-{}-{}",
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

    #[cfg(unix)]
    fn executable(file: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(file, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(windows)]
    fn executable(file: &std::path::Path) {
        fs::write(file, "stub").unwrap();
    }

    #[test]
    fn detects_only_executable_binaries_in_search_order() {
        let root = TempRoot::new();
        let path_dir = root.0.join("path");
        let user_dir = root.0.join("home/.local/bin");
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&user_dir).unwrap();
        executable(&path_dir.join("codex"));
        executable(&user_dir.join("claude"));
        fs::write(path_dir.join("gemini"), "not executable").unwrap();

        let env = HashMap::from([
            ("PATH".to_owned(), path_dir.to_string_lossy().into_owned()),
            (
                "HOME".to_owned(),
                root.0.join("home").to_string_lossy().into_owned(),
            ),
        ]);
        let clis = detect_clis(&env, &root.0.join("home"), false);
        let claude = clis.iter().find(|cli| cli.id == "claude").unwrap();
        let codex = clis.iter().find(|cli| cli.id == "codex").unwrap();
        let gemini = clis.iter().find(|cli| cli.id == "gemini").unwrap();
        assert_eq!(
            claude.path.as_deref(),
            Some(user_dir.join("claude").to_str().unwrap())
        );
        assert_eq!(
            codex.path.as_deref(),
            Some(path_dir.join("codex").to_str().unwrap())
        );
        assert!(!gemini.installed);
        assert!(gemini.path.is_none());
    }

    #[test]
    fn ac_301_doctor_path_scan_uses_windows_path_keys_and_pathext() {
        let root = TempRoot::new();
        let dir = root.0.join("bin");
        fs::create_dir_all(&dir).unwrap();
        executable(&dir.join("codex.EXE"));
        executable(&dir.join("gemini.CMD"));
        let env = HashMap::from([
            ("path".to_owned(), dir.to_string_lossy().into_owned()),
            ("pathext".to_owned(), ".EXE;.CMD".to_owned()),
        ]);
        assert_eq!(doctor_path_cli_ids(&env, true), ["codex", "gemini"]);
    }

    #[test]
    fn windows_candidates_follow_supported_pathext_order() {
        let root = TempRoot::new();
        let dir = root.0.join("bin");
        fs::create_dir_all(&dir).unwrap();
        let cmd = dir.join("claude.cmd");
        let exe = dir.join("claude.exe");
        let msi = dir.join("claude.msi");
        executable(&cmd);
        executable(&exe);
        executable(&msi);
        assert_eq!(
            find_bin("claude", std::slice::from_ref(&dir), true, ".msi;.exe"),
            Some(exe)
        );
        assert_eq!(
            find_bin("claude", std::slice::from_ref(&dir), true, ".cmd;.exe"),
            Some(cmd)
        );
    }

    #[test]
    fn windows_path_and_environment_match_node_resolution() {
        let root = TempRoot::new();
        let first = root.0.join("first");
        let second = root.0.join("second");
        let profile = root.0.join("profile");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::create_dir_all(profile.join(".local/bin")).unwrap();
        let first_cmd = first.join("claude.cmd");
        let second_exe = second.join("claude.exe");
        let profile_codex = profile.join(".local/bin/codex.exe");
        executable(&first_cmd);
        executable(&second_exe);
        executable(&profile_codex);

        let env = HashMap::from([
            (
                "Path".to_owned(),
                format!("{};{}", first.display(), second.display()),
            ),
            ("pathext".to_owned(), ".cmd;.exe".to_owned()),
            (
                "UserProfile".to_owned(),
                profile.to_string_lossy().into_owned(),
            ),
            (
                "HOME".to_owned(),
                root.0.join("wrong-home").to_string_lossy().into_owned(),
            ),
        ]);
        let home = home_path(&env, true);
        let clis = detect_clis(&env, &home, true);

        assert_eq!(home, profile);
        assert_eq!(
            clis.iter()
                .find(|cli| cli.id == "claude")
                .unwrap()
                .path
                .as_deref(),
            Some(first_cmd.to_str().unwrap()),
            "PATH uses the Windows separator and checks each directory in order"
        );
        assert_eq!(
            clis.iter()
                .find(|cli| cli.id == "codex")
                .unwrap()
                .path
                .as_deref(),
            Some(profile_codex.to_str().unwrap()),
            "Windows environment variable names are case insensitive"
        );
    }

    #[test]
    fn windows_home_uses_drive_and_path_before_posix_home_fallback() {
        let env = HashMap::from([
            ("HOME".to_owned(), "/wrong/home".to_owned()),
            ("HOMEDRIVE".to_owned(), "C:".to_owned()),
            ("HOMEPATH".to_owned(), "\\Users\\Candidate".to_owned()),
        ]);

        assert_eq!(home_path(&env, true), PathBuf::from("C:\\Users\\Candidate"));
    }

    #[test]
    fn empty_windows_pathext_uses_the_node_default_and_bare_shims_win() {
        let root = TempRoot::new();
        let dir = root.0.join("bin");
        fs::create_dir_all(&dir).unwrap();
        let bare = dir.join("claude");
        let exe = dir.join("claude.EXE");
        executable(&bare);
        executable(&exe);

        assert_eq!(
            find_bin("claude", std::slice::from_ref(&dir), true, ""),
            Some(bare)
        );

        fs::remove_file(dir.join("claude")).unwrap();
        assert_eq!(
            find_bin("claude", std::slice::from_ref(&dir), true, ""),
            Some(exe)
        );
    }

    #[test]
    fn remembered_cli_prefers_environment_then_reads_dotenv() {
        let root = TempRoot::new();
        fs::write(
            root.0.join(".env"),
            "CAREER_OPS_CLI=claude # old\nexport CAREER_OPS_CLI='codex'\nCAREER_OPS_CLI=\"grok\"\n",
        )
        .unwrap();
        assert_eq!(
            read_remembered_cli(&root.0, &HashMap::new()).as_deref(),
            Some("grok")
        );
        assert_eq!(
            read_remembered_cli(
                &root.0,
                &HashMap::from([("CAREER_OPS_CLI".into(), "pi".into())])
            )
            .as_deref(),
            Some("pi")
        );
    }

    #[tokio::test]
    async fn clis_route_returns_specs_and_remembered_selection() {
        let root = TempRoot::new();
        let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/clis")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["clis"].as_array().unwrap().len(), 12);
        assert_eq!(value["clis"][0]["id"], "claude");
        assert_eq!(value["clis"][0]["name"], "Claude Code");
        assert!(value["clis"][0]["installed"].is_boolean());
        assert!(value["clis"][0].get("path").is_some());
        assert!(value.get("remembered").is_some());
    }
}
