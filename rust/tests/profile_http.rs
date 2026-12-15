use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use career_ops_server::{
    app_with_roots, app_with_roots_and_profile_override, data_root::DataRoots,
    origin_guard::AccessPolicy,
};
use serde_json::{Value as JsonValue, json};
use serde_yaml_ng::Value as YamlValue;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-profile-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn config(&self) -> PathBuf {
        self.0.join("config")
    }

    fn profile(&self) -> PathBuf {
        self.config().join("profile.yml")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(root: &TempRoot, method: Method, body: Option<&str>) -> (u16, Vec<u8>) {
    let response = app_with_roots_and_profile_override(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: root.0.clone(),
            data_root: root.0.clone(),
        }),
        None,
    )
    .oneshot(
        Request::builder()
            .method(method)
            .uri("/api/profile")
            .header("host", "127.0.0.1:3000")
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))
            .unwrap(),
    )
    .await
    .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn post(root: &TempRoot, body: &JsonValue) -> (u16, Vec<u8>) {
    request(root, Method::POST, Some(&body.to_string())).await
}

async fn post_with_override(
    root: &TempRoot,
    override_path: PathBuf,
    body: &JsonValue,
) -> (u16, Vec<u8>) {
    let response = app_with_roots_and_profile_override(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: root.0.clone(),
            data_root: root.0.clone(),
        }),
        Some(override_path),
    )
    .oneshot(
        Request::builder()
            .method(Method::POST)
            .uri("/api/profile")
            .header("host", "127.0.0.1:3000")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
    .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn post_with_env_override(
    root: &TempRoot,
    override_path: &str,
    body: &JsonValue,
) -> (u16, Vec<u8>) {
    let previous = std::env::var_os("CAREER_OPS_PROFILE");
    unsafe { std::env::set_var("CAREER_OPS_PROFILE", override_path) };
    let app = app_with_roots(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: root.0.clone(),
            data_root: root.0.clone(),
        }),
    );
    match previous {
        Some(value) => unsafe { std::env::set_var("CAREER_OPS_PROFILE", value) },
        None => unsafe { std::env::remove_var("CAREER_OPS_PROFILE") },
    }
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/profile")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

fn json_body(body: &[u8]) -> JsonValue {
    serde_json::from_slice(body).unwrap()
}

fn yaml_file(file: &Path) -> YamlValue {
    serde_yaml_ng::from_slice(&fs::read(file).unwrap()).unwrap()
}

fn symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

#[tokio::test]
async fn ac_026_validates_payload_without_mutating_profile() {
    let root = TempRoot::new();
    fs::create_dir_all(root.config()).unwrap();
    let profile = root.profile();
    let original = "# keep this\ncandidate:\n  full_name: Existing\n";
    fs::write(&profile, original).unwrap();

    for (raw, expected) in [
        ("{", "bad json"),
        (r#"{"compMin":1e400,}"#, "bad json"),
        ("null", "profile update must be an object"),
        ("[]", "profile update must be an object"),
        (r#"{"name":42}"#, "name must be a string"),
        (r#"{"email":false}"#, "email must be a string"),
        (r#"{"location":[]}"#, "location must be a string"),
        (
            r#"{"roles":"Engineer"}"#,
            "roles must be an array of strings",
        ),
        (
            r#"{"roles":["Engineer",4]}"#,
            "roles must be an array of strings",
        ),
        (r#"{"currency":null}"#, "currency must be a string"),
        (r#"{"remote":{}}"#, "remote must be a string"),
        (
            r#"{"compMin":"100","compMax":200}"#,
            "compMin must be a positive finite number",
        ),
        (
            r#"{"compMin":-1,"compMax":200}"#,
            "compMin must be a positive finite number",
        ),
        (
            r#"{"compMin":1e400,"compMax":200}"#,
            "compMin must be a positive finite number",
        ),
        (
            r#"{"compMin":200,"compMax":100}"#,
            "compMin must not exceed compMax",
        ),
    ] {
        let (status, response_body) = request(&root, Method::POST, Some(raw)).await;
        assert_eq!(status, 400, "body {raw}");
        assert_eq!(
            json_body(&response_body),
            json!({"error": expected}),
            "body {raw}"
        );
        assert_eq!(fs::read(&profile).unwrap(), original.as_bytes());
        assert_eq!(fs::read_dir(root.config()).unwrap().count(), 1);
    }

    for body in [
        json!({}),
        json!({"name":""}),
        json!({"roles":[]}),
        json!({"compMin":100}),
    ] {
        let (status, body) = post(&root, &body).await;
        assert_eq!(status, 400);
        assert_eq!(json_body(&body), json!({"error": "nothing to write"}));
        assert_eq!(fs::read(&profile).unwrap(), original.as_bytes());
        assert_eq!(fs::read_dir(root.config()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn ac_027_merges_partial_profile_and_backs_up_original() {
    let root = TempRoot::new();
    fs::create_dir_all(root.config()).unwrap();
    let profile = root.profile();
    let original = "# Preserve this comment\ncandidate:\n  full_name: Old Name\n  email: old@example.invalid\n  phone: +1-555-0100\ntarget_roles:\n  primary:\n    - Old Role\ncompensation:\n  currency: USD\n  target_range: 80000-100000\n  minimum: 70000\ncv:\n  output_format: html\n";
    fs::write(&profile, original).unwrap();

    let (status, body) = post(
        &root,
        &json!({
            "name": "New Name",
            "email": "new@example.invalid",
            "location": "London",
            "roles": ["One", "Two", "Three", "Four", "Five", "Six", "Seven"],
            "compMin": 120000,
            "compMax": 200000,
            "currency": "GBP",
            "remote": "Hybrid"
        }),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "seeded": false}));
    let saved = yaml_file(&profile);
    assert_eq!(saved["candidate"]["full_name"], "New Name");
    assert_eq!(saved["candidate"]["email"], "new@example.invalid");
    assert_eq!(saved["candidate"]["phone"], "+1-555-0100");
    assert_eq!(saved["candidate"]["location"], "London");
    assert_eq!(saved["target_roles"]["primary"][0], "One");
    assert_eq!(
        saved["target_roles"]["primary"]
            .as_sequence()
            .unwrap()
            .len(),
        6
    );
    assert_eq!(saved["compensation"]["target_range"], "120000-200000");
    assert_eq!(saved["compensation"]["minimum"], 70000);
    assert_eq!(saved["compensation"]["currency"], "GBP");
    assert_eq!(saved["compensation"]["location_flexibility"], "Hybrid");
    assert_eq!(saved["cv"]["output_format"], "html");

    let backups = fs::read_dir(root.config())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("profile.yml.bak-")
        })
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read(backups[0].path()).unwrap(), original.as_bytes());

    let lone_bound = TempRoot::new();
    fs::create_dir_all(lone_bound.config()).unwrap();
    fs::write(lone_bound.profile(), original).unwrap();
    let (status, body) = post(&lone_bound, &json!({"name":"Changed", "compMax":100000})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "seeded": false}));
    let saved = yaml_file(&lone_bound.profile());
    assert_eq!(saved["candidate"]["full_name"], "Changed");
    assert_eq!(saved["compensation"]["target_range"], "80000-100000");
}

#[tokio::test]
async fn ac_028_seeds_first_profile_without_example_personal_data() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.config()).unwrap();
    fs::create_dir_all(code.config()).unwrap();
    let template = concat!(
        "# seed comments survive\n",
        "candidate:\n  full_name: Jane Smith\n  email: jane@example.invalid\n  phone: 555-0100\n  location: Example City\n  photo_style: rounded\n",
        "target_roles:\n  primary: [Example Role]\n  archetypes:\n    - name: Example Archetype\n",
        "narrative:\n  headline: Example headline\n  exit_story: Example exit\n  superpowers: [Example strength]\n  proof_points: [Example project]\n",
        "compensation:\n  target_range: 100-200\n  minimum: 90\n  currency: USD\n  location_flexibility: Example remote\n",
        "location:\n  country: Example Country\n  city: Example City\n  timezone: UTC\n  visa_status: Example visa\n  authorized_in: [Example Country]\n  needs_sponsorship: false\n",
        "language:\n  output: en\n"
    );
    fs::write(code.config().join("profile.example.yml"), template).unwrap();
    let roots = DataRoots {
        code_root: code.0.clone(),
        data_root: data.0.clone(),
    };

    let response = app_with_roots_and_profile_override(AccessPolicy::default(), Ok(roots), None)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/profile")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"name":"Ada Lovelace", "roles":["Analytical Engineer"]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();

    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "seeded": true}));
    let saved = yaml_file(&data.profile());
    assert_eq!(saved["candidate"]["full_name"], "Ada Lovelace");
    assert_eq!(saved["candidate"]["email"], "");
    assert_eq!(saved["candidate"]["phone"], "");
    assert_eq!(saved["candidate"]["photo_style"], "rounded");
    assert_eq!(saved["target_roles"]["primary"][0], "Analytical Engineer");
    assert_eq!(
        saved["target_roles"]["archetypes"]
            .as_sequence()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(saved["narrative"]["headline"], "");
    assert_eq!(saved["compensation"]["minimum"], "");
    assert_eq!(saved["compensation"]["currency"], "USD");
    assert_eq!(saved["location"]["country"], "");
    assert_eq!(
        saved["location"]["authorized_in"]
            .as_sequence()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(saved["location"]["needs_sponsorship"], false);
    assert_eq!(saved["language"]["output"], "en");
    let saved_text = fs::read_to_string(data.profile()).unwrap();
    assert!(saved_text.contains("# seed comments survive"));
    assert!(!saved_text.contains("Jane Smith"));
    assert!(!saved_text.contains("jane@example.invalid"));
    assert!(!saved_text.contains("Example headline"));
    assert_eq!(fs::read_dir(data.config()).unwrap().count(), 1);

    let shipped_data = TempRoot::new();
    fs::create_dir_all(shipped_data.config()).unwrap();
    let shipped_code = Path::new(env!("CARGO_MANIFEST_DIR")).join("../career-ops-1.41.0");
    let shipped_template =
        fs::read_to_string(shipped_code.join("config/profile.example.yml")).unwrap();
    let response = app_with_roots_and_profile_override(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: shipped_code,
            data_root: shipped_data.0.clone(),
        }),
        None,
    )
    .oneshot(
        Request::builder()
            .method(Method::POST)
            .uri("/api/profile")
            .header("host", "127.0.0.1:3000")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"name":"Fictional Candidate"}).to_string(),
            ))
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let written = fs::read_to_string(shipped_data.profile()).unwrap();
    let comments = |text: &str| {
        text.lines()
            .filter_map(|line| {
                line.char_indices()
                    .find(|(index, character)| {
                        *character == '#'
                            && (*index == 0
                                || line[..*index]
                                    .chars()
                                    .next_back()
                                    .is_some_and(char::is_whitespace))
                    })
                    .map(|(index, _)| line[index..].trim().to_owned())
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(comments(&written), comments(&shipped_template));
    let uncommented = written
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!uncommented.contains("Jane Smith"));
    assert!(!uncommented.contains("jane@example.com"));
}

#[tokio::test]
async fn ac_029_refuses_damaged_or_non_mapping_profiles() {
    for (name, original, expected) in [
        (
            "malformed",
            "candidate: [broken\n",
            "config/profile.yml exists but is not valid YAML — refusing to overwrite it.",
        ),
        (
            "list",
            "- candidate\n- compensation\n",
            "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.",
        ),
        (
            "scalar",
            "single value\n",
            "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.",
        ),
        (
            "null",
            "null\n",
            "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.",
        ),
        (
            "comments only",
            "# existing empty profile\n",
            "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.",
        ),
    ] {
        let root = TempRoot::new();
        fs::create_dir_all(root.config()).unwrap();
        fs::write(root.profile(), original).unwrap();
        let (status, body) = post(&root, &json!({"name":"Replacement"})).await;
        assert_eq!(status, 409, "{name}");
        assert_eq!(json_body(&body), json!({"error": expected}), "{name}");
        assert_eq!(
            fs::read(root.profile()).unwrap(),
            original.as_bytes(),
            "{name}"
        );
        assert_eq!(fs::read_dir(root.config()).unwrap().count(), 1, "{name}");
    }
}

#[tokio::test]
async fn ac_030_preserves_comments_and_falls_back_for_flow_sections() {
    let safe = TempRoot::new();
    fs::create_dir_all(safe.config()).unwrap();
    let original = "# Header stays\r\ncandidate:\r\n  # Name matters\r\n  full_name: O'Brien # inline note\r\n  email: old@example.invalid\r\ntarget_roles:\r\n  primary: [\"Role #1\"] # list note\r\n\r\n# Keep next section comment\r\nlanguage:\r\n  output: de\r\n";
    fs::write(safe.profile(), original).unwrap();
    let (status, _) = post(&safe, &json!({"name":"New Name", "roles":["New Role"]})).await;
    assert_eq!(status, 200);
    let text = fs::read_to_string(safe.profile()).unwrap();
    assert!(text.contains("# Header stays\r\n"));
    assert!(text.contains("  # Name matters\r\n"));
    assert!(text.contains("full_name: \"New Name\" # inline note\r\n"));
    assert!(text.contains("primary: [\"New Role\"] # list note\r\n"));
    assert!(text.contains("# Keep next section comment\r\n"));
    assert_eq!(yaml_file(&safe.profile())["language"]["output"], "de");

    let flow = TempRoot::new();
    fs::create_dir_all(flow.config()).unwrap();
    let source = "candidate: { full_name: Old Name, email: old@example.invalid }\nlanguage: { output: de }\n";
    fs::write(flow.profile(), source).unwrap();
    let (status, _) = post(&flow, &json!({"name":"New Name"})).await;
    assert_eq!(status, 200);
    let saved = yaml_file(&flow.profile());
    assert_eq!(saved["candidate"]["full_name"], "New Name");
    assert_eq!(saved["candidate"]["email"], "old@example.invalid");
    assert_eq!(saved["language"]["output"], "de");
}

#[tokio::test]
async fn ac_031_resolves_selected_profile_and_symlink_targets() {
    let root = TempRoot::new();
    fs::create_dir_all(root.config()).unwrap();
    let shared = root.0.join("shared");
    fs::create_dir_all(&shared).unwrap();
    let target = shared.join("profile.yml");
    let original = "candidate:\n  full_name: Shared Candidate\n  email: shared@example.invalid\n";
    fs::write(&target, original).unwrap();
    let selected_dir = root.0.join("selected");
    fs::create_dir_all(&selected_dir).unwrap();
    let link = selected_dir.join("active.yml");
    if !symlink(&target, &link) {
        panic!("could not create profile symlink in test environment");
    }

    let (status, body) = post_with_env_override(
        &root,
        "  selected/active.yml  ",
        &json!({"name":"Updated Shared Candidate"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "seeded": false}));
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        yaml_file(&target)["candidate"]["full_name"],
        "Updated Shared Candidate"
    );
    let backups = fs::read_dir(&shared)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("profile.yml.bak-")
        })
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read(backups[0].path()).unwrap(), original.as_bytes());

    let dangling = TempRoot::new();
    fs::create_dir_all(dangling.config()).unwrap();
    fs::write(
        dangling.config().join("profile.example.yml"),
        "candidate:\n  full_name: Example Person\n  photo_style: rounded\n",
    )
    .unwrap();
    let future = dangling.0.join("shared").join("profile.yml");
    fs::create_dir_all(future.parent().unwrap()).unwrap();
    if !symlink(&future, &dangling.profile()) {
        panic!("could not create dangling profile symlink in test environment");
    }
    let (status, body) = post_with_override(
        &dangling,
        dangling.profile(),
        &json!({"name":"First Candidate"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "seeded": true}));
    assert!(
        fs::symlink_metadata(dangling.profile())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        yaml_file(&future)["candidate"]["full_name"],
        "First Candidate"
    );
    assert_eq!(yaml_file(&future)["candidate"]["photo_style"], "rounded");
}
