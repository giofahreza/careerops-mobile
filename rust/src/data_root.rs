use std::{
    collections::HashMap,
    env, fs,
    path::{Component, Path, PathBuf},
};

const PLUGIN_COPY_SUBDIRS: [&str; 3] = ["cache", "marketplaces", "synced"];

#[derive(Clone, Debug)]
pub struct DataRoots {
    pub code_root: PathBuf,
    pub data_root: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnsafeDataRootError {
    pub root: PathBuf,
    pub source: String,
    pub message: String,
}

impl std::fmt::Display for UnsafeDataRootError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for UnsafeDataRootError {}

impl DataRoots {
    pub fn from_env() -> Result<Self, UnsafeDataRootError> {
        let values: HashMap<String, String> = env::vars().collect();
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let code_root = non_blank(&values, "CAREER_OPS_CODE_ROOT")
            .map(|value| resolve_path(&cwd, value))
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        let home = non_blank(&values, "HOME")
            .or_else(|| non_blank(&values, "USERPROFILE"))
            .map(|value| resolve_path(&cwd, value))
            .unwrap_or_else(|| cwd.clone());
        Self::resolve(code_root, &values, &home)
    }

    pub fn resolve(
        code_root: impl AsRef<Path>,
        env: &HashMap<String, String>,
        home: impl AsRef<Path>,
    ) -> Result<Self, UnsafeDataRootError> {
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let code_root = resolve_path(&cwd, &code_root.as_ref().to_string_lossy());
        let home = resolve_path(&cwd, &home.as_ref().to_string_lossy());

        let env_name = if non_blank(env, "CAREER_OPS_ROOT").is_some() {
            Some("CAREER_OPS_ROOT")
        } else if non_blank(env, "CAREER_OPS_DATA_DIR").is_some() {
            Some("CAREER_OPS_DATA_DIR")
        } else {
            None
        };

        let explicit = env_name.and_then(|name| non_blank(env, name).map(|value| (name, value)));
        if let Some((name, value)) = explicit {
            let root = resolve_path(&code_root, value);
            refuse_plugin_copy(&root, name, env, &home, &cwd)?;
            return Ok(Self {
                code_root,
                data_root: root,
            });
        }

        let marker_path = code_root.join(".career-ops-data");
        if let Ok(marker) = fs::read_to_string(marker_path) {
            let value = marker.trim();
            if !value.is_empty() {
                let root = resolve_path(&code_root, value);
                refuse_plugin_copy(&root, "The .career-ops-data marker", env, &home, &cwd)?;
                return Ok(Self {
                    code_root,
                    data_root: root,
                });
            }
        }

        let data_root = if is_plugin_install_copy(&code_root, env, &home, &cwd) {
            home.join("career-ops-data")
        } else {
            code_root.clone()
        };
        Ok(Self {
            code_root,
            data_root,
        })
    }
}

fn non_blank<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_path(base: &Path, value: &str) -> PathBuf {
    let path = Path::new(value);
    lexical_absolute(if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    })
}

fn lexical_absolute(path: PathBuf) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() && !result.has_root() {
                    result.push(component.as_os_str());
                }
            }
            Component::Normal(value) => result.push(value),
        }
    }
    result
}

fn plugin_roots(env: &HashMap<String, String>, home: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(value) = non_blank(env, "CLAUDE_CODE_PLUGIN_CACHE_DIR") {
        roots.push(resolve_path(cwd, value));
    }
    let config_root = non_blank(env, "CLAUDE_CONFIG_DIR")
        .map(|value| resolve_path(cwd, value))
        .unwrap_or_else(|| home.join(".claude"));
    roots.push(config_root.join("plugins"));
    roots
}

fn refuse_plugin_copy(
    root: &Path,
    source: &str,
    env: &HashMap<String, String>,
    home: &Path,
    cwd: &Path,
) -> Result<(), UnsafeDataRootError> {
    if is_plugin_install_copy(root, env, home, cwd) {
        let root = lexical_absolute(root.to_owned());
        let home_data = home.join("career-ops-data");
        return Err(UnsafeDataRootError {
            message: format!(
                "{source} points inside a Claude Code plugin install ({}), which Claude Code replaces on every plugin update. Set it to a folder outside ~/.claude/plugins, or remove it to use {}.",
                root.display(),
                home_data.display()
            ),
            root,
            source: source.to_owned(),
        });
    }
    Ok(())
}

fn is_plugin_install_copy(
    directory: &Path,
    env: &HashMap<String, String>,
    home: &Path,
    cwd: &Path,
) -> bool {
    let candidates = path_spellings(directory);
    plugin_roots(env, home, cwd).iter().any(|root| {
        PLUGIN_COPY_SUBDIRS.iter().any(|subdir| {
            let parents = path_spellings(&root.join(subdir));
            candidates
                .iter()
                .any(|candidate| parents.iter().any(|parent| is_within(candidate, parent)))
        })
    })
}

fn path_spellings(path: &Path) -> Vec<PathBuf> {
    let lexical = lexical_absolute(path.to_owned());
    let mut out = vec![lexical.clone()];
    if let Some(real) = real_spelling(&lexical)
        && !out.contains(&real)
    {
        out.push(real);
    }
    out
}

fn real_spelling(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = path.canonicalize() {
        return Some(real);
    }
    let mut current = lexical_absolute(path.to_owned());
    let mut missing = Vec::new();
    loop {
        let name = current.file_name()?.to_owned();
        missing.push(name);
        current = current.parent()?.to_owned();
        if let Ok(real_parent) = current.canonicalize() {
            let mut result = real_parent;
            for component in missing.iter().rev() {
                result.push(component);
            }
            return Some(result);
        }
    }
}

fn is_within(child: &Path, parent: &Path) -> bool {
    let child = path_key(child);
    let parent = path_key(parent);
    let Ok(relative) = child.strip_prefix(&parent) else {
        return false;
    };
    !relative.as_os_str().is_empty()
}

fn path_key(path: &Path) -> PathBuf {
    let path = lexical_absolute(path.to_owned());
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::{DataRoots, UnsafeDataRootError};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "career-ops-rust-data-root-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn env(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn env_and_marker_precedence_matches_the_legacy_resolver() {
        let core = TempDir::new();
        let root = TempDir::new();
        let data_dir = TempDir::new();
        let marker = TempDir::new();

        let default = DataRoots::resolve(&core.0, &HashMap::new(), &root.0).unwrap();
        assert_eq!(default.data_root, core.0);

        let both = DataRoots::resolve(
            &core.0,
            &env(&[
                ("CAREER_OPS_ROOT", root.0.to_str().unwrap()),
                ("CAREER_OPS_DATA_DIR", data_dir.0.to_str().unwrap()),
            ]),
            &root.0,
        )
        .unwrap();
        assert_eq!(both.data_root, root.0);

        fs::write(
            core.0.join(".career-ops-data"),
            format!("{}\n", marker.0.display()),
        )
        .unwrap();
        let from_marker = DataRoots::resolve(&core.0, &HashMap::new(), &root.0).unwrap();
        assert_eq!(from_marker.data_root, marker.0);

        let env_wins = DataRoots::resolve(
            &core.0,
            &env(&[("CAREER_OPS_ROOT", root.0.to_str().unwrap())]),
            &root.0,
        )
        .unwrap();
        assert_eq!(env_wins.data_root, root.0);
    }

    #[test]
    fn relative_roots_resolve_from_the_code_root_and_empty_markers_fall_through() {
        let core = TempDir::new();
        let home = TempDir::new();
        fs::write(core.0.join(".career-ops-data"), "  \n").unwrap();
        let empty_marker = DataRoots::resolve(&core.0, &HashMap::new(), &home.0).unwrap();
        assert_eq!(empty_marker.data_root, core.0);

        let relative = DataRoots::resolve(
            &core.0,
            &env(&[("CAREER_OPS_DATA_DIR", "../shared-data")]),
            &home.0,
        )
        .unwrap();
        assert_eq!(
            relative.data_root,
            core.0.parent().unwrap().join("shared-data")
        );
    }

    #[test]
    fn plugin_copies_default_to_home_data_and_explicit_roots_inside_them_are_refused() {
        let home = TempDir::new();
        let core = home
            .0
            .join(".claude/plugins/cache/career-ops/career-ops/1.0.0");
        fs::create_dir_all(&core).unwrap();

        let default = DataRoots::resolve(&core, &env(&[]), &home.0).unwrap();
        assert_eq!(default.data_root, home.0.join("career-ops-data"));

        let explicit = core.join("data");
        let error = DataRoots::resolve(
            &home.0,
            &env(&[("CAREER_OPS_ROOT", explicit.to_str().unwrap())]),
            &home.0,
        )
        .unwrap_err();
        assert_eq!(error.source, "CAREER_OPS_ROOT");
        assert_eq!(error.root, explicit);
        assert!(error.message.contains("career-ops-data"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_paths_inside_plugin_copies_are_refused_even_before_creation() {
        use std::os::unix::fs::symlink;

        let home = TempDir::new();
        let core = home.0.join(".claude/plugins/cache/plugin/version");
        fs::create_dir_all(&core).unwrap();
        let link = home.0.join("plugin-link");
        symlink(&core, &link).unwrap();
        let unresolved = link.join("new-data");

        let error = DataRoots::resolve(
            &home.0,
            &env(&[("CAREER_OPS_ROOT", unresolved.to_str().unwrap())]),
            &home.0,
        )
        .unwrap_err();
        assert_eq!(error.root, unresolved);
    }

    #[test]
    fn unsafe_root_error_exposes_a_stable_code_and_source() {
        let error = UnsafeDataRootError {
            root: PathBuf::from("/tmp/plugin/data"),
            source: "CAREER_OPS_ROOT".into(),
            message: "refused".into(),
        };
        assert_eq!(error.source, "CAREER_OPS_ROOT");
        assert_eq!(error.to_string(), "refused");
    }
}
