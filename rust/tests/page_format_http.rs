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
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-page-format-{}-{}",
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

fn app_for(data_root: &TempRoot, code_root: &TempRoot) -> axum::Router {
    app_with_roots_and_profile_override(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: code_root.0.clone(),
            data_root: data_root.0.clone(),
        }),
        None,
    )
}

async fn request(
    data_root: &TempRoot,
    code_root: &TempRoot,
    method: Method,
    raw: Option<&str>,
) -> (u16, Vec<u8>) {
    let response = app_for(data_root, code_root)
        .oneshot(
            Request::builder()
                .method(method)
                .uri("/api/page-format")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(raw.map_or_else(Body::empty, |raw| Body::from(raw.to_owned())))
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

async fn get(data_root: &TempRoot, code_root: &TempRoot) -> (u16, Vec<u8>) {
    request(data_root, code_root, Method::GET, None).await
}

async fn post(data_root: &TempRoot, code_root: &TempRoot, body: &Value) -> (u16, Vec<u8>) {
    request(data_root, code_root, Method::POST, Some(&body.to_string())).await
}

async fn request_with_env_override(
    data_root: &TempRoot,
    code_root: &TempRoot,
    override_path: &Path,
    method: Method,
    raw: Option<&str>,
) -> (u16, Vec<u8>) {
    let previous = std::env::var_os("CAREER_OPS_PROFILE");
    let override_value = override_path.to_string_lossy().to_string();
    unsafe { std::env::set_var("CAREER_OPS_PROFILE", &override_value) };
    let app = app_with_roots(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: code_root.0.clone(),
            data_root: data_root.0.clone(),
        }),
    );
    match previous {
        Some(value) => unsafe { std::env::set_var("CAREER_OPS_PROFILE", value) },
        None => unsafe { std::env::remove_var("CAREER_OPS_PROFILE") },
    }
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri("/api/page-format")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(raw.map_or_else(Body::empty, |raw| Body::from(raw.to_owned())))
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

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn yaml_file(file: &Path) -> YamlValue {
    serde_yaml_ng::from_slice(&fs::read(file).unwrap()).unwrap()
}

#[tokio::test]
async fn ac_032_reads_page_format_setting_and_defaults() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.config()).unwrap();
    fs::write(
        data.profile(),
        "candidate:\n  full_name: Fixture\npage_format: ' Letter '\n",
    )
    .unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&body),
        json!({"formats":["a4","letter"], "default":"letter", "override":"letter"})
    );

    for (source, expected) in [
        ("page_format: auto\n", Some("auto")),
        ("page_format: ' AUTO '\n", Some("auto")),
        ("page_format: A4\n", Some("a4")),
        ("page_format: legal\n", None),
        ("page_format: 4\n", None),
        ("candidate: [broken\n", None),
        ("- a\n", None),
    ] {
        fs::write(data.profile(), source).unwrap();
        let (status, body) = get(&data, &code).await;
        assert_eq!(status, 200, "{source}");
        assert_eq!(
            json_body(&body)["override"],
            expected.map_or(Value::Null, |v| json!(v))
        );
    }
    fs::remove_file(data.profile()).unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["override"], Value::Null);

    fs::create_dir(data.profile()).unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["override"], Value::Null);
}

#[tokio::test]
async fn ac_033_validates_page_format_updates() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.config()).unwrap();
    let original = "candidate:\n  full_name: Fixture\n";
    fs::write(data.profile(), original).unwrap();

    for (raw, expected) in [
        ("{", "bad json"),
        ("null", "bad json"),
        ("[]", "bad json"),
        ("42", "bad json"),
        (r#""a4""#, "bad json"),
        ("{}", "page_format is required"),
        (r#"{"format":"a4"}"#, "page_format is required"),
        (
            r#"{"page_format":"auto"}"#,
            "page_format must be one of: a4, letter",
        ),
        (
            r#"{"page_format":"legal"}"#,
            "page_format must be one of: a4, letter",
        ),
        (
            r#"{"page_format":4}"#,
            "page_format must be one of: a4, letter",
        ),
        (
            r#"{"page_format":true}"#,
            "page_format must be one of: a4, letter",
        ),
        (
            r#"{"page_format":[]}"#,
            "page_format must be one of: a4, letter",
        ),
        (
            r#"{"page_format":{}}"#,
            "page_format must be one of: a4, letter",
        ),
    ] {
        let (status, body) = request(&data, &code, Method::POST, Some(raw)).await;
        assert_eq!(status, 400, "{raw}");
        assert_eq!(json_body(&body), json!({"error":expected}), "{raw}");
        assert_eq!(fs::read(data.profile()).unwrap(), original.as_bytes());
        assert_eq!(fs::read_dir(data.config()).unwrap().count(), 1);
    }

    for (candidate, normalized) in [
        ("a4", "a4"),
        ("A4", "a4"),
        (" letter ", "letter"),
        ("LETTER", "letter"),
        ("Letter", "letter"),
    ] {
        let (status, body) = post(&data, &code, &json!({"page_format":candidate})).await;
        assert_eq!(status, 200, "{candidate}");
        assert_eq!(json_body(&body), json!({"ok":true, "override":normalized}));
        assert_eq!(yaml_file(&data.profile())["page_format"], normalized);
    }
}

#[tokio::test]
async fn ac_034_sets_and_removes_page_format_without_rewriting_unrelated_lines() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.config()).unwrap();
    let source = "# profile\r\ncandidate:\r\n  full_name: Fixture   # not a real name\r\n\r\n# Paper size for every PDF\r\npage_format: letter   # US recipients\r\n\r\ncompensation:\r\n  target_range: 100-120\r\n";
    fs::write(data.profile(), source).unwrap();

    let (status, body) = post(&data, &code, &json!({"page_format":"a4"})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true, "override":"a4"}));
    let expected = source.replace("page_format: letter", "page_format: \"a4\"");
    assert_eq!(fs::read_to_string(data.profile()).unwrap(), expected);
    let backups = fs::read_dir(data.config())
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
    assert_eq!(fs::read(backups[0].path()).unwrap(), source.as_bytes());

    let (status, body) = post(&data, &code, &json!({"page_format":null})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true, "override":null}));
    assert_eq!(
        fs::read_to_string(data.profile()).unwrap(),
        expected.replace("page_format: \"a4\"   # US recipients\r\n", "")
    );

    let no_key = TempRoot::new();
    fs::create_dir_all(no_key.config()).unwrap();
    let no_key_source = "candidate:\n  full_name: Fixture\n";
    fs::write(no_key.profile(), no_key_source).unwrap();
    let (status, body) = post(&no_key, &code, &json!({"page_format":null})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true, "override":null}));
    assert_eq!(fs::read_to_string(no_key.profile()).unwrap(), no_key_source);
    assert_eq!(fs::read_dir(no_key.config()).unwrap().count(), 1);

    let absent = TempRoot::new();
    fs::create_dir_all(absent.config()).unwrap();
    let (status, body) = post(&absent, &code, &json!({"page_format":null})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true, "override":null}));
    assert!(!absent.profile().exists());
    assert_eq!(fs::read_dir(absent.config()).unwrap().count(), 0);
}

#[tokio::test]
async fn ac_035_seeds_from_code_root_and_refuses_unusable_templates() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.config()).unwrap();
    fs::create_dir_all(code.config()).unwrap();
    let template = "# preserve this\ncandidate:\n  full_name: Example Person\n  email: example@example.invalid\n  photo_style: rounded\ncompensation:\n  currency: USD\nlanguage:\n  output: en\n";
    fs::write(code.config().join("profile.example.yml"), template).unwrap();
    let (status, body) = post(&data, &code, &json!({"page_format":"letter"})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true, "override":"letter"}));
    let saved = yaml_file(&data.profile());
    assert_eq!(saved["candidate"]["full_name"], "");
    assert_eq!(saved["candidate"]["email"], "");
    assert_eq!(saved["candidate"]["photo_style"], "rounded");
    assert_eq!(saved["compensation"]["currency"], "USD");
    assert_eq!(saved["language"]["output"], "en");
    assert_eq!(saved["page_format"], "letter");
    assert!(
        fs::read_to_string(data.profile())
            .unwrap()
            .contains("# preserve this")
    );
    assert_eq!(fs::read_dir(data.config()).unwrap().count(), 1);

    for template in [
        None,
        Some("candidate: [broken\n"),
        Some("- candidate\n"),
        Some("# only comments\n"),
    ] {
        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.config()).unwrap();
        fs::create_dir_all(code.config()).unwrap();
        if let Some(template) = template {
            fs::write(code.config().join("profile.example.yml"), template).unwrap();
        }
        let (status, body) = post(&data, &code, &json!({"page_format":"a4"})).await;
        assert_eq!(status, 500);
        assert_eq!(
            json_body(&body),
            json!({"error":"config/profile.example.yml could not be read as a profile, so no profile was created."})
        );
        assert!(!data.profile().exists());
        assert_eq!(fs::read_dir(data.config()).unwrap().count(), 0);
    }

    let no_preference = TempRoot::new();
    let no_template = TempRoot::new();
    fs::create_dir_all(no_preference.config()).unwrap();
    let (status, body) = post(&no_preference, &no_template, &json!({"page_format":null})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true, "override":null}));
    assert!(!no_preference.profile().exists());
}

#[tokio::test]
async fn ac_036_protects_existing_damaged_profiles() {
    for (source, expected) in [
        (
            "candidate: [broken\n",
            "config/profile.yml exists but is not valid YAML. Refusing to overwrite it.",
        ),
        (
            "- candidate\n",
            "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.",
        ),
        (
            "42\n",
            "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.",
        ),
        (
            "null\n",
            "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.",
        ),
        (
            "# only comments\n",
            "config/profile.yml must contain named settings, not a list or single value. Refusing to overwrite it.",
        ),
    ] {
        let data = TempRoot::new();
        let code = TempRoot::new();
        fs::create_dir_all(data.config()).unwrap();
        fs::write(data.profile(), source).unwrap();
        let (status, body) = post(&data, &code, &json!({"page_format":"a4"})).await;
        assert_eq!(status, 409, "{source}");
        assert_eq!(json_body(&body), json!({"error":expected}), "{source}");
        assert_eq!(fs::read(data.profile()).unwrap(), source.as_bytes());
        assert_eq!(fs::read_dir(data.config()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn ac_037_honors_selected_profile_path() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.config()).unwrap();
    let selected = data.0.join("elsewhere").join("me.yml");
    fs::create_dir_all(selected.parent().unwrap()).unwrap();
    fs::write(data.profile(), "page_format: letter\n").unwrap();
    fs::write(&selected, "page_format: a4\n").unwrap();

    let (status, body) = request_with_env_override(
        &data,
        &code,
        Path::new("elsewhere/me.yml"),
        Method::GET,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["override"], "a4");
    let (status, body) = request_with_env_override(
        &data,
        &code,
        Path::new("elsewhere/me.yml"),
        Method::POST,
        Some(r#"{"page_format":"letter"}"#),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true, "override":"letter"}));
    assert_eq!(yaml_file(&selected)["page_format"], "letter");
    assert_eq!(yaml_file(&data.profile())["page_format"], "letter");

    let absolute = data.0.join("absolute-profile.yml");
    fs::write(&absolute, "candidate:\n  full_name: Selected\n").unwrap();
    let (status, body) = request_with_env_override(
        &data,
        &code,
        &absolute,
        Method::POST,
        Some(r#"{"page_format":"a4"}"#),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true, "override":"a4"}));
    assert_eq!(yaml_file(&absolute)["page_format"], "a4");
}
