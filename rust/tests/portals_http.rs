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
    app_with_roots_and_file_overrides, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-portals-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn config(&self) -> PathBuf {
        self.0.join("portals.yml")
    }

    fn template(&self) -> PathBuf {
        self.0.join("templates").join("portals.example.yml")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn app(
    data_root: &TempRoot,
    code_root: &TempRoot,
    portals_override: Option<PathBuf>,
) -> axum::Router {
    app_with_roots_and_file_overrides(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: code_root.0.clone(),
            data_root: data_root.0.clone(),
        }),
        None,
        portals_override,
    )
}

async fn request(
    data_root: &TempRoot,
    code_root: &TempRoot,
    override_path: Option<PathBuf>,
    body: &str,
) -> (u16, Vec<u8>) {
    let response = app(data_root, code_root, override_path)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/portals")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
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

async fn post(data_root: &TempRoot, code_root: &TempRoot, body: &Value) -> (u16, Vec<u8>) {
    request(data_root, code_root, None, &body.to_string()).await
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn write_template(code_root: &TempRoot, source: &str) {
    fs::create_dir_all(code_root.template().parent().unwrap()).unwrap();
    fs::write(code_root.template(), source).unwrap();
}

fn code_root_with_shipped_template() -> TempRoot {
    let root = TempRoot::new();
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../career-ops-1.41.0/templates/portals.example.yml");
    fs::create_dir_all(root.template().parent().unwrap()).unwrap();
    fs::copy(shipped, root.template()).unwrap();
    root
}

fn parse_yaml(path: &Path) -> YamlValue {
    serde_yaml_ng::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test]
async fn ac_044_rejects_bad_json_and_missing_roles_without_writing() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    write_template(&code, "title_filter:\n  positive: [Template]\n");

    for raw in ["{", "null", "[]", "false"] {
        let (status, body) = request(&data, &code, None, raw).await;
        assert_eq!(status, 400, "{raw}");
        assert_eq!(json_body(&body), json!({"error":"bad json"}));
    }
    for payload in [
        json!({}),
        json!({"roles":[]}),
        json!({"roles":[" ", ""]}),
        json!({"roles":"Engineer"}),
    ] {
        let (status, body) = post(&data, &code, &payload).await;
        assert_eq!(status, 400);
        assert_eq!(json_body(&body), json!({"error":"no roles"}));
    }
    assert!(!data.config().exists());

    let data = TempRoot::new();
    let code = TempRoot::new();
    write_template(&code, "title_filter:\n  positive: [Template]\n");
    let roles = (0..30)
        .map(|index| format!("Role {index}"))
        .collect::<Vec<_>>();
    let (status, body) = post(&data, &code, &json!({"roles":roles,"location":"ignored"})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["roles"], 24);
    let parsed = parse_yaml(&data.config());
    let mapping = parsed.as_mapping().unwrap();
    let title_filter = mapping.get("title_filter").unwrap().as_mapping().unwrap();
    assert_eq!(
        title_filter
            .get("positive")
            .unwrap()
            .as_sequence()
            .unwrap()
            .len(),
        24
    );
    assert!(!mapping.contains_key(YamlValue::String("location_filter".into())));
}

#[tokio::test]
async fn ac_045_seeds_from_code_root_and_coerces_role_values() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    write_template(
        &code,
        concat!(
            "# User guidance stays here\n",
            "title_filter:\n",
            "  positive:\n",
            "    - Old Role\n",
            "  negative: [Intern] # keep this\n",
            "location_filter:\n",
            "  allow: [Berlin]\n",
            "  block: [Moon]\n",
            "tracked_companies:\n",
            "  # - name: Optional Co\n",
            "  - name: Acme\n",
            "sources:\n",
            "  custom: true\n",
        ),
    );
    let payload = json!({
        "roles": [4, true, null, {"kind":"object"}, ["Nested", "Role"]],
        "location": [" Jakarta ", "  Remote  "]
    });
    let (status, body) = post(&data, &code, &payload).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true,"roles":5}));

    let saved = fs::read_to_string(data.config()).unwrap();
    assert!(saved.contains("# User guidance stays here"));
    assert!(saved.contains("# keep this"));
    assert!(saved.contains("# - name: Optional Co"));
    assert_eq!(saved.matches("#").count(), 3);
    let parsed = parse_yaml(&data.config());
    let mapping = parsed.as_mapping().unwrap();
    let title_filter = mapping.get("title_filter").unwrap().as_mapping().unwrap();
    assert_eq!(
        title_filter.get("positive").unwrap(),
        &YamlValue::Sequence(vec![
            YamlValue::String("4".into()),
            YamlValue::String("true".into()),
            YamlValue::String("null".into()),
            YamlValue::String("[object Object]".into()),
            YamlValue::String("Nested,Role".into()),
        ])
    );
    assert_eq!(
        title_filter.get("negative").unwrap(),
        &YamlValue::Sequence(vec![YamlValue::String("Intern".into())])
    );
    let location_filter = mapping
        .get("location_filter")
        .unwrap()
        .as_mapping()
        .unwrap();
    assert_eq!(
        location_filter.get("allow").unwrap(),
        &YamlValue::Sequence(vec![
            YamlValue::String("Jakarta".into()),
            YamlValue::String("Remote".into())
        ])
    );
    assert_eq!(
        location_filter.get("block").unwrap(),
        &YamlValue::Sequence(vec![YamlValue::String("Moon".into())])
    );
    assert!(
        mapping
            .get("tracked_companies")
            .unwrap()
            .as_sequence()
            .is_some()
    );
    assert_eq!(
        mapping
            .get("sources")
            .unwrap()
            .as_mapping()
            .unwrap()
            .get("custom")
            .unwrap(),
        &YamlValue::Bool(true)
    );
    assert_eq!(fs::read_dir(&data.0).unwrap().count(), 1);
}

#[tokio::test]
async fn ac_045_updates_the_shipped_template_without_losing_comments() {
    let data = TempRoot::new();
    let code = code_root_with_shipped_template();
    let original = fs::read_to_string(code.template()).unwrap();
    let original_comments = original
        .lines()
        .filter(|line| line.trim_start().starts_with('#'))
        .collect::<Vec<_>>();

    let (status, body) = post(
        &data,
        &code,
        &json!({"roles":["Data Engineer"],"location":["Remote"]}),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["roles"], 1);
    let saved = fs::read_to_string(data.config()).unwrap();
    let saved_comments = saved
        .lines()
        .filter(|line| line.trim_start().starts_with('#'))
        .collect::<Vec<_>>();
    assert_eq!(saved_comments, original_comments);
    let mapping = parse_yaml(&data.config());
    let mapping = mapping.as_mapping().unwrap();
    let title_filter = mapping.get("title_filter").unwrap().as_mapping().unwrap();
    assert_eq!(
        title_filter.get("positive").unwrap(),
        &YamlValue::Sequence(vec![YamlValue::String("Data Engineer".into())])
    );
    assert!(
        mapping
            .get("tracked_companies")
            .unwrap()
            .as_sequence()
            .is_some()
    );
    assert_eq!(fs::read_dir(&data.0).unwrap().count(), 1);
}

#[tokio::test]
async fn ac_046_replaces_only_filter_lists_and_backs_up_original_bytes() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    write_template(&code, "title_filter:\n  positive: [Template]\n");
    let source = concat!(
        "# personal note\r\n",
        "title_filter:\r\n",
        "  positive:\r\n",
        "    - Old # prior role\r\n",
        "    # - Later\r\n",
        "  negative: [Intern]\r\n",
        "location_filter:\r\n",
        "  allow:\r\n",
        "    - Berlin\r\n",
        "  block: [Moon]\r\n",
        "  # trailing location note\r\n",
        "tracked_companies:\r\n",
        "  # - name: Paused Co\r\n",
        "  - name: Acme\r\n",
    );
    fs::write(data.config(), source).unwrap();

    let (status, body) = post(
        &data,
        &code,
        &json!({"roles":["New Role"],"location":["Lisbon"]}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true,"roles":1}));
    let saved = fs::read_to_string(data.config()).unwrap();
    assert!(
        saved
            .bytes()
            .enumerate()
            .all(|(index, byte)| byte != b'\n'
                || (index > 0 && saved.as_bytes()[index - 1] == b'\r'))
    );
    assert!(saved.contains("# personal note\r\n"));
    assert!(saved.contains("    # - Later\r\n"));
    assert!(saved.contains("  # trailing location note\r\n"));
    assert!(saved.contains("  # - name: Paused Co\r\n"));
    assert!(saved.contains("  negative: [Intern]\r\n"));
    assert!(saved.contains("  block: [Moon]\r\n"));
    assert!(saved.contains("  positive:\r\n    - \"New Role\"\r\n    # - Later\r\n"));
    assert!(saved.contains(
        "  allow:\r\n    - \"Lisbon\"\r\n  block: [Moon]\r\n  # trailing location note\r\n"
    ));
    let backups = fs::read_dir(&data.0)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("portals.yml.bak-")
        })
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read(backups[0].path()).unwrap(), source.as_bytes());

    let missing_key = TempRoot::new();
    let source = "# keep this note\ntitle_filter:\n  negative: [Intern]\n";
    fs::write(missing_key.config(), source).unwrap();
    let (status, _body) = post(&missing_key, &code, &json!({"roles":["Engineer"]})).await;
    assert_eq!(status, 200);
    let saved = fs::read_to_string(missing_key.config()).unwrap();
    assert!(saved.starts_with("# keep this note\ntitle_filter:\n  positive:"));
    let parsed = parse_yaml(&missing_key.config());
    let title_filter = parsed
        .as_mapping()
        .unwrap()
        .get("title_filter")
        .unwrap()
        .as_mapping()
        .unwrap();
    assert_eq!(
        title_filter.get("positive").unwrap(),
        &YamlValue::Sequence(vec![YamlValue::String("Engineer".into())])
    );
}

#[tokio::test]
async fn ac_047_refuses_invalid_user_yaml_and_unusable_templates() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    write_template(&code, "title_filter:\n  positive: [Template]\n");
    let malformed = "title_filter: [broken\n";
    fs::write(data.config(), malformed).unwrap();

    let (status, body) = post(&data, &code, &json!({"roles":["Engineer"]})).await;
    assert_eq!(status, 409);
    assert_eq!(
        json_body(&body),
        json!({"error":"portals.yml contains invalid YAML"})
    );
    assert_eq!(fs::read_to_string(data.config()).unwrap(), malformed);

    fs::remove_file(data.config()).unwrap();
    write_template(&code, "not a mapping\n");
    let (status, body) = post(&data, &code, &json!({"roles":["Engineer"]})).await;
    assert_eq!(status, 500);
    assert_eq!(
        json_body(&body),
        json!({"error":"portals template must contain a YAML mapping"})
    );
    assert!(!data.config().exists());
}

#[tokio::test]
async fn ac_048_falls_back_for_flow_sections_and_honors_selected_override() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    write_template(&code, "title_filter:\n  positive: [Template]\n");
    let base = "title_filter:\n  positive: [Base]\n";
    fs::write(data.config(), base).unwrap();

    let selected = data.0.join("selected-portals.yml");
    let selected_source =
        "title_filter: { positive: [Old], negative: [] }\ntracked_companies: []\n";
    fs::write(&selected, selected_source).unwrap();
    let (status, body) = request(
        &data,
        &code,
        Some(selected.clone()),
        &json!({"roles":["New"]}).to_string(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true,"roles":1}));
    assert_eq!(fs::read_to_string(data.config()).unwrap(), base);
    let parsed = parse_yaml(&selected);
    let mapping = parsed.as_mapping().unwrap();
    assert_eq!(
        mapping
            .get("title_filter")
            .unwrap()
            .as_mapping()
            .unwrap()
            .get("positive")
            .unwrap(),
        &YamlValue::Sequence(vec![YamlValue::String("New".into())])
    );
    assert_eq!(
        mapping
            .get("tracked_companies")
            .unwrap()
            .as_sequence()
            .unwrap()
            .len(),
        0
    );
}
