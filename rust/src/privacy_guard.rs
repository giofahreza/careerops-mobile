//! Fail-closed privacy checks for request text sent to external language models.
//!
//! The migration uses this module at the final request boundary. An absent
//! `config/privacy.yml` keeps automatic pattern checks off, matching the
//! documented local-first default; a present but unreadable or malformed file
//! stops the request.

use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use serde_yaml_ng::{Mapping, Value as YamlValue};
use url::Url;

use crate::storage::decode_utf8_lossy;

static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[a-z0-9._%+-]+@[a-z0-9-]+(?:\.[a-z0-9-]+)*\.[a-z]{2,}")
        .expect("valid email pattern")
});
static PHONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:\+\d{1,3}[\s.-]?)?(?:\(\d{2,4}\)|\d{2,4})[\s.-]\d{3,4}[\s.-]\d{3,4}|(?:\+\d{1,3}[\s.-]?)\d{6,11}",
    )
    .expect("valid phone pattern")
});
static PROFILE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)https?://(?:[a-z0-9-]+\.)?(?:linkedin\.com/(?:in|pub)/[\w%.-]+|github\.com/[\w.-]+|gitlab\.com/[\w.-]+|twitter\.com/[\w.-]+|x\.com/[\w.-]+|medium\.com/@[\w.-]+|behance\.net/[\w.-]+|dribbble\.com/[\w.-]+)",
    )
    .expect("valid profile URL pattern")
});

#[derive(Clone, Debug, Default)]
struct Guard {
    enabled: bool,
    text_values: Vec<(String, String)>,
    digit_strings: Vec<(String, String)>,
    digit_runs: Vec<(String, String)>,
    auto_email: bool,
    auto_phone: bool,
    auto_profile_url: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PrivacyGuardError {
    pub(crate) code: &'static str,
    message: String,
}

impl PrivacyGuardError {
    fn config(message: impl Into<String>) -> Self {
        Self {
            code: "PRIVACY_GUARD_CONFIG",
            message: message.into(),
        }
    }

    fn blocked(category: &str, hits: usize, origins: &[String], categories: &[String]) -> Self {
        let suffix = if hits > 1 {
            format!(" ({hits} matches)")
        } else {
            String::new()
        };
        let origins = origins.join(", ");
        let categories = categories.join(", ");
        let detail = if origins.is_empty() {
            String::new()
        } else {
            format!(" Found: {categories} ({origins}).")
        };
        Self {
            code: "PRIVACY_GUARD_BLOCKED",
            message: format!(
                "Privacy guard blocked an outbound LLM request: it contains a {category}{suffix}.{detail} Nothing was sent. Remove or generalize the value, or adjust config/privacy.yml."
            ),
        }
    }
}

impl std::fmt::Display for PrivacyGuardError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PrivacyGuardError {}

/// Inspect the complete content handed to Gemini immediately before sending it.
pub(crate) fn assert_google_request_allowed(
    data_root: &Path,
    system_instruction: &str,
    prompt: &str,
) -> Result<(), PrivacyGuardError> {
    let guard = load_guard(data_root)?;
    if !guard.enabled {
        return Ok(());
    }
    let request_text = format!("{system_instruction}\n{prompt}");
    let findings = guard.inspect(&request_text);
    if findings.is_empty() {
        return Ok(());
    }

    let mut categories = Vec::new();
    let mut origins = Vec::new();
    for (category, origin) in &findings {
        if !categories.contains(category) {
            categories.push(category.clone());
        }
        if let Some(origin) = origin
            && !origins.contains(origin)
        {
            origins.push(origin.clone());
        }
    }
    let mut counts = Vec::<(String, usize)>::new();
    for (category, _) in &findings {
        if let Some((_, count)) = counts.iter_mut().find(|(name, _)| name == category) {
            *count += 1;
        } else {
            counts.push((category.clone(), 1));
        }
    }
    counts.sort_by_key(|count| std::cmp::Reverse(count.1));
    let (category, hits) = &counts[0];
    Err(PrivacyGuardError::blocked(
        category,
        *hits,
        &origins,
        &categories,
    ))
}

impl Guard {
    fn inspect(&self, text: &str) -> Vec<(String, Option<String>)> {
        let mut findings = Vec::new();
        let lower = text.to_lowercase();
        for (needle, origin) in &self.text_values {
            if lower.contains(needle) {
                findings.push((
                    "configured protected value".to_owned(),
                    Some(origin.clone()),
                ));
            }
        }

        let digits = digits_of(text);
        for (needle, origin) in &self.digit_strings {
            if digits.contains(needle) {
                findings.push((
                    "configured protected number".to_owned(),
                    Some(origin.clone()),
                ));
            }
        }
        if !self.digit_runs.is_empty() {
            let runs = number_runs(text);
            for (needle, origin) in &self.digit_runs {
                if runs.contains(needle) {
                    findings.push((
                        "configured protected number".to_owned(),
                        Some(origin.clone()),
                    ));
                }
            }
        }

        if self.auto_email {
            findings.extend(
                EMAIL
                    .find_iter(text)
                    .map(|_| ("email address".to_owned(), None)),
            );
        }
        if self.auto_phone {
            findings.extend(
                PHONE
                    .find_iter(text)
                    .map(|_| ("phone number".to_owned(), None)),
            );
        }
        if self.auto_profile_url {
            findings.extend(
                PROFILE_URL
                    .find_iter(text)
                    .map(|_| ("personal profile URL".to_owned(), None)),
            );
        }
        findings
    }
}

fn load_guard(data_root: &Path) -> Result<Guard, PrivacyGuardError> {
    if bypass_requested() {
        return Ok(Guard {
            enabled: false,
            ..Guard::default()
        });
    }

    let path = privacy_config_path(data_root);
    let source = match fs::read(&path) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Guard::default());
        }
        Err(_) => {
            return Err(PrivacyGuardError::config(format!(
                "privacy: could not read {}. The request was not sent.",
                path.display()
            )));
        }
    };
    let parsed = serde_yaml_ng::from_str::<YamlValue>(&source).map_err(|_| {
        PrivacyGuardError::config(format!(
            "privacy: could not parse {}. The request was not sent.",
            path.display()
        ))
    })?;
    let Some(mapping) = parsed.as_mapping() else {
        if parsed.is_null() {
            return Ok(Guard {
                enabled: true,
                ..Guard::default()
            });
        }
        return Err(PrivacyGuardError::config(format!(
            "privacy: {} must contain a YAML mapping. The request was not sent.",
            path.display()
        )));
    };
    if mapping.is_empty() {
        return Ok(Guard {
            enabled: true,
            ..Guard::default()
        });
    }

    let protected = mapping.get(key("protected"));
    let mut values = Vec::new();
    if let Some(protected) = protected {
        match protected {
            YamlValue::Mapping(protected) => {
                if protected.contains_key(key("workspace_files")) {
                    return Err(PrivacyGuardError::config(format!(
                        "privacy: {} workspace_files belongs at the top level, not under protected:. The request was not sent.",
                        path.display()
                    )));
                }
                collect_values(protected, "protected", &mut values);
            }
            YamlValue::Sequence(protected) => {
                for (index, item) in protected.iter().enumerate() {
                    collect_value(item, &format!("protected[{index}]"), &mut values);
                }
            }
            _ => {
                return Err(PrivacyGuardError::config(format!(
                    "privacy: {} protected section must be a mapping or list. The request was not sent.",
                    path.display()
                )));
            }
        }
    } else {
        let ignored = ["workspace_files"].into_iter().collect::<HashSet<_>>();
        for (name, value) in mapping {
            if let Some(name) = name.as_str()
                && !ignored.contains(name)
            {
                collect_value(value, name, &mut values);
            }
        }
    }

    if let Some(workspace_files) = mapping.get(key("workspace_files"))
        && !workspace_files.as_sequence().is_some_and(|paths| {
            paths
                .iter()
                .all(|path| matches!(path, YamlValue::String(_)))
        })
    {
        return Err(PrivacyGuardError::config(format!(
            "privacy: {} workspace_files must be a list of paths. The request was not sent.",
            path.display()
        )));
    }

    let enabled = mapping.get(key("enabled")) != Some(&YamlValue::Bool(false));
    if !enabled {
        return Ok(Guard {
            enabled: false,
            ..Guard::default()
        });
    }

    let auto_detect = mapping
        .get(key("auto_detect"))
        .and_then(YamlValue::as_mapping);
    let auto = |name| {
        auto_detect
            .and_then(|values| values.get(key(name)))
            .and_then(YamlValue::as_bool)
            == Some(true)
    };
    let mut guard = Guard {
        enabled: true,
        auto_email: auto("email"),
        auto_phone: auto("phone"),
        auto_profile_url: auto("profile_url"),
        ..Guard::default()
    };

    for (value, origin) in values {
        add_guarded_value(&mut guard, &value, &origin);
    }
    Ok(guard)
}

fn privacy_config_path(data_root: &Path) -> PathBuf {
    if let Some(raw) = env::var("CAREER_OPS_PRIVACY")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        let path = PathBuf::from(raw);
        return if path.is_absolute() {
            path
        } else {
            data_root.join(path)
        };
    }
    data_root.join("config/privacy.yml")
}

fn bypass_requested() -> bool {
    let mode = env::var("PRIVACY_GUARD")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(mode.as_str(), "off" | "disabled" | "0")
        && env::var("PRIVACY_BYPASS_TOKEN")
            .ok()
            .is_some_and(|token| !token.trim().is_empty())
}

fn collect_values(mapping: &Mapping, prefix: &str, output: &mut Vec<(String, String)>) {
    for (name, value) in mapping {
        let name = match name {
            YamlValue::String(name) => name.clone(),
            _ => continue,
        };
        collect_value(value, &format!("{prefix}.{name}"), output);
    }
}

fn collect_value(value: &YamlValue, origin: &str, output: &mut Vec<(String, String)>) {
    match value {
        YamlValue::Sequence(values) => {
            for (index, value) in values.iter().enumerate() {
                collect_value(value, &format!("{origin}[{index}]"), output);
            }
        }
        YamlValue::Mapping(values) => collect_values(values, origin, output),
        YamlValue::String(value) => output.push((value.clone(), origin.to_owned())),
        YamlValue::Number(value) => output.push((value.to_string(), origin.to_owned())),
        YamlValue::Null | YamlValue::Bool(_) | YamlValue::Tagged(_) => {}
    }
}

fn add_guarded_value(guard: &mut Guard, raw: &str, origin: &str) {
    let raw = raw.trim();
    if raw.is_empty() {
        return;
    }
    let digits = digits_of(raw);
    let non_space = raw
        .chars()
        .filter(|character| !character.is_whitespace())
        .count();
    let numeric = !digits.is_empty()
        && (raw.chars().all(|character| character.is_ascii_digit())
            || digits.chars().count() * 10 >= non_space * 6);
    if numeric {
        match digits.chars().count() {
            0..=4 => {}
            5..=6 => guard.digit_runs.push((digits, origin.to_owned())),
            _ => {
                guard
                    .digit_strings
                    .push((digits.clone(), origin.to_owned()));
                if digits.len() > 10 {
                    guard
                        .digit_strings
                        .push((digits[digits.len() - 10..].to_owned(), origin.to_owned()));
                }
            }
        }
        return;
    }

    if raw.chars().count() >= 5 {
        let key = raw.to_lowercase();
        guard.text_values.push((key, origin.to_owned()));
        for derived in derived_keys(raw) {
            guard.text_values.push((derived, origin.to_owned()));
        }
    }
}

fn derived_keys(raw: &str) -> Vec<String> {
    let candidate = if raw.to_ascii_lowercase().starts_with("http://")
        || raw.to_ascii_lowercase().starts_with("https://")
    {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let Ok(url) = Url::parse(&candidate) else {
        return Vec::new();
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Vec::new();
    }
    let mut host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if let Some(stripped) = host.strip_prefix("www.") {
        host = stripped.to_owned();
    }
    if let Some(stripped) = host.strip_prefix("www.") {
        host = stripped.to_owned();
    }
    if host.ends_with(".linkedin.com") {
        let parts = host.split('.').collect::<Vec<_>>();
        if parts.len() == 3
            && (2..=3).contains(&parts[0].len())
            && parts[0].bytes().all(|b| b.is_ascii_lowercase())
        {
            host = "linkedin.com".to_owned();
        }
    }
    let profile_hosts = [
        "linkedin.com",
        "github.com",
        "gitlab.com",
        "twitter.com",
        "x.com",
        "medium.com",
        "behance.net",
        "dribbble.com",
        "instagram.com",
        "dev.to",
    ];
    if profile_hosts.contains(&host.as_str()) {
        let handle = url
            .path()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default();
        return (handle.chars().count() >= 5)
            .then(|| handle.to_lowercase())
            .into_iter()
            .collect();
    }
    (host.chars().count() >= 5)
        .then(|| host.to_owned())
        .into_iter()
        .collect()
}

fn digits_of(value: &str) -> String {
    value.chars().filter(char::is_ascii_digit).collect()
}

fn number_runs(text: &str) -> HashSet<String> {
    let mut runs = Regex::new(r"\d+")
        .expect("valid digits pattern")
        .find_iter(text)
        .map(|matched| matched.as_str().to_owned())
        .collect::<HashSet<_>>();
    let chars = text.chars().collect::<Vec<_>>();
    let mut normalized = String::new();
    for (index, character) in chars.iter().copied().enumerate() {
        let comma_is_thousands_separator = character == ','
            && index > 0
            && chars[index - 1].is_ascii_digit()
            && chars
                .get(index + 1..index + 4)
                .is_some_and(|group| group.len() == 3 && group.iter().all(char::is_ascii_digit))
            && chars
                .get(index + 4)
                .is_none_or(|next| !next.is_ascii_digit());
        if !comma_is_thousands_separator {
            normalized.push(character);
        }
    }
    runs.extend(
        Regex::new(r"\d+")
            .expect("valid digits pattern")
            .find_iter(&normalized)
            .map(|matched| matched.as_str().to_owned()),
    );
    runs
}

fn key(name: &str) -> YamlValue {
    YamlValue::String(name.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("career-ops-privacy-{}-{id}", std::process::id()));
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
    fn ac_391_privacy_configured_values_block_without_echoing_them() {
        let root = TempRoot::new();
        fs::create_dir_all(root.0.join("config")).unwrap();
        fs::write(
            root.0.join("config/privacy.yml"),
            "protected:\n  full_name: 'Nina Example Person'\n  phone: '+1 555 010 0199'\n",
        )
        .unwrap();
        let error = assert_google_request_allowed(
            &root.0,
            "Extract job data",
            "--- BEGIN UNTRUSTED DATA ---\nNINA EXAMPLE PERSON\n--- END UNTRUSTED DATA ---",
        )
        .unwrap_err();
        assert_eq!(error.code, "PRIVACY_GUARD_BLOCKED");
        assert!(error.to_string().contains("protected.full_name"));
        assert!(!error.to_string().contains("Nina Example Person"));
    }

    #[test]
    fn ac_391_privacy_auto_detection_is_opt_in_and_honors_config() {
        let root = TempRoot::new();
        assert!(assert_google_request_allowed(&root.0, "", "jobs@example.test").is_ok());
        fs::create_dir_all(root.0.join("config")).unwrap();
        fs::write(
            root.0.join("config/privacy.yml"),
            "auto_detect:\n  email: true\n",
        )
        .unwrap();
        let error = assert_google_request_allowed(&root.0, "", "jobs@example.test").unwrap_err();
        assert_eq!(error.code, "PRIVACY_GUARD_BLOCKED");
        assert!(error.to_string().contains("email address"));
        assert!(!error.to_string().contains("jobs@example.test"));
    }

    #[test]
    fn ac_391_privacy_malformed_config_fails_closed() {
        let root = TempRoot::new();
        fs::create_dir_all(root.0.join("config")).unwrap();
        fs::write(
            root.0.join("config/privacy.yml"),
            "protected: 'not a map'\n",
        )
        .unwrap();
        let error = assert_google_request_allowed(&root.0, "", "ordinary text").unwrap_err();
        assert_eq!(error.code, "PRIVACY_GUARD_CONFIG");
        assert!(error.to_string().contains("protected section"));
    }
}
