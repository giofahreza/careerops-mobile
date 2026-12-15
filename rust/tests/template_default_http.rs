use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::path::Path;

use axum::{body::Body, http::Request};
use career_ops_server::{
    app_with_roots_and_profile_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    base: PathBuf,
    code: PathBuf,
    data: PathBuf,
    profile: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-template-default-{}-{id}",
            std::process::id()
        ));
        let code = base.join("code-root");
        let data = base.join("data-root");
        let profile = data.join("config/profile.yml");
        fs::create_dir_all(code.join("templates")).unwrap();
        fs::create_dir_all(profile.parent().unwrap()).unwrap();
        Self {
            base,
            code,
            data,
            profile,
        }
    }

    fn write_template(&self, name: &str, content: &str) {
        fs::write(self.code.join("templates").join(name), content.as_bytes()).unwrap();
    }

    fn seed_templates(&self) {
        self.write_template(
            "cv-template.html",
            "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
        );
        self.write_template(
            "cv-template.modern.html",
            "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
        );
        self.write_template(
            "cover-letter-template.html",
            "<html>{{NAME}} {{ROLE_TITLE}} {{OPENING}}</html>",
        );
        self.write_template(
            "cover-letter-template.direct.html",
            "<html>{{NAME}} {{ROLE_TITLE}} {{OPENING}}</html>",
        );
        self.write_template("cv-template.incomplete.html", "<html>{{NAME}}</html>");
        self.write_template(
            "cv-template.broken-sections.html",
            "<!-- career-ops-template\nsections: experience\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
        );
    }

    async fn post(&self, uri: &str, body: &str, profile: Option<PathBuf>) -> (u16, Value) {
        let app = app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
            profile,
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("host", "127.0.0.1:3000")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn backup_with_bytes(&self, bytes: &[u8]) -> bool {
        let Some(parent) = self.profile.parent() else {
            return false;
        };
        fs::read_dir(parent).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("profile.yml.bak-")
                && fs::read(entry.path()).is_ok_and(|content| content == bytes)
        })
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[tokio::test]
async fn ac_271_updates_cv_and_cover_defaults_preserving_profile_and_backup() {
    let root = Root::new();
    root.seed_templates();
    root.write_template("cv-template.modern.html", "<html>{{NAME}}</html>");
    let user_template = root.data.join("data/templates/cv-template.modern.html");
    fs::create_dir_all(user_template.parent().unwrap()).unwrap();
    fs::write(
        user_template,
        "<!-- user copy -->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    )
    .unwrap();
    let original = concat!(
        "# personal settings\r\n",
        "cv:\r\n",
        "  template: standard # current CV\r\n",
        "  style: teal\r\n",
        "cover_letter:\r\n",
        "  template: standard\r\n",
    );
    fs::write(&root.profile, original).unwrap();

    let (status, cv) = root
        .post("/api/templates/default", r#"{"name":"modern"}"#, None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(cv["ok"], true);
    assert_eq!(cv["defaultName"], "modern");
    let updated = fs::read_to_string(&root.profile).unwrap();
    assert!(updated.contains("# personal settings"));
    assert!(updated.contains("template: \"modern\" # current CV"));
    assert!(updated.contains("style: teal"));
    assert!(updated.contains("cover_letter:\r\n  template: standard"));
    assert!(updated.contains("\r\n"));
    assert!(root.backup_with_bytes(original.as_bytes()));

    let (status, cover) = root
        .post(
            "/api/templates/default",
            r#"{"name":"direct","kind":"cover"}"#,
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(cover["defaultName"], "direct");
    let updated = fs::read_to_string(&root.profile).unwrap();
    assert!(updated.contains("cover_letter:\r\n  template: \"direct\""));
}

#[tokio::test]
async fn ac_271_rejects_bad_requests_and_unusable_templates_without_writes() {
    let root = Root::new();
    root.seed_templates();
    fs::write(&root.profile, "cv:\n  template: standard\n").unwrap();
    let before = fs::read(&root.profile).unwrap();

    let (status, invalid_json) = root.post("/api/templates/default", "{", None).await;
    assert_eq!(status, 400);
    assert_eq!(invalid_json["error"], "bad json");

    for (body, expected) in [
        (r#"{"name":"modern","kind":"resume"}"#, 400),
        (r#"{"name":"modern","kind":7}"#, 400),
        (r#"{"name":"missing"}"#, 422),
        (r#"{"name":"incomplete"}"#, 422),
        (r#"{"name":"broken-sections"}"#, 422),
    ] {
        let (status, response) = root.post("/api/templates/default", body, None).await;
        assert_eq!(status, expected, "body={body}; response={response}");
        assert!(response["error"].is_string());
    }
    assert_eq!(fs::read(&root.profile).unwrap(), before);
    assert!(!root.backup_with_bytes(&before));
}

#[tokio::test]
async fn ac_271_handles_profile_conflicts_and_selected_paths() {
    let root = Root::new();
    root.seed_templates();

    let missing = root.base.join("missing-profile.yml");
    let (status, missing_response) = root
        .post(
            "/api/templates/default",
            r#"{"name":"modern"}"#,
            Some(missing.clone()),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(
        missing_response["error"],
        "There is no config/profile.yml yet. Finish setup first, then choose a template."
    );
    assert!(!missing.exists());

    let selected = root.data.join("config/alternate.yml");
    fs::write(&selected, "cv:\n  template: standard\n").unwrap();
    let (status, response) = root
        .post(
            "/api/templates/default",
            r#"{"name":"modern"}"#,
            Some(PathBuf::from("config/alternate.yml")),
        )
        .await;
    assert_eq!(status, 200, "{response}");
    assert!(
        fs::read_to_string(selected)
            .unwrap()
            .contains("template: \"modern\"")
    );

    fs::write(&root.profile, "cv: [unterminated\n").unwrap();
    let invalid_before = fs::read(&root.profile).unwrap();
    let (status, malformed) = root
        .post("/api/templates/default", r#"{"name":"modern"}"#, None)
        .await;
    assert_eq!(status, 409);
    assert!(malformed["error"].is_string());
    assert_eq!(fs::read(&root.profile).unwrap(), invalid_before);

    for invalid_profile in ["- setting\n", "cv: 3\n"] {
        fs::write(&root.profile, invalid_profile).unwrap();
        let invalid_before = fs::read(&root.profile).unwrap();
        let (status, response) = root
            .post("/api/templates/default", r#"{"name":"modern"}"#, None)
            .await;
        assert_eq!(
            status, 409,
            "profile={invalid_profile:?}; response={response}"
        );
        assert_eq!(fs::read(&root.profile).unwrap(), invalid_before);
    }

    let commented_flow = "# keep this comment\ncv: { template: standard }\n";
    fs::write(&root.profile, commented_flow).unwrap();
    let (status, response) = root
        .post("/api/templates/default", r#"{"name":"modern"}"#, None)
        .await;
    assert_eq!(status, 409);
    assert!(response["error"].as_str().unwrap().contains("comments"));
    assert_eq!(fs::read_to_string(&root.profile).unwrap(), commented_flow);

    for (index, null_profile) in ["", "null\n"].into_iter().enumerate() {
        let selected = root.data.join(format!("config/empty-{index}.yml"));
        fs::write(&selected, null_profile).unwrap();
        let override_path = format!("config/empty-{index}.yml");
        let (status, response) = root
            .post(
                "/api/templates/default",
                r#"{"name":"modern"}"#,
                Some(PathBuf::from(override_path)),
            )
            .await;
        assert_eq!(status, 200, "profile={null_profile:?}; response={response}");
        let updated = fs::read_to_string(selected).unwrap();
        assert!(
            updated.contains("template: modern") || updated.contains("template: \"modern\""),
            "profile={null_profile:?}; updated={updated:?}"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let target = root.data.join("profiles/target.yml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "cv:\n  template: standard\n").unwrap();
        fs::remove_file(&root.profile).unwrap();
        symlink(Path::new("../profiles/target.yml"), &root.profile).unwrap();
        let (status, response) = root
            .post("/api/templates/default", r#"{"name":"modern"}"#, None)
            .await;
        assert_eq!(status, 200, "{response}");
        assert!(
            fs::symlink_metadata(&root.profile)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::read_to_string(target)
                .unwrap()
                .contains("template: \"modern\"")
        );
    }
}
