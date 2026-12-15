use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{
    app_with_roots_and_profile_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    base: PathBuf,
    code: PathBuf,
    data: PathBuf,
    profile: PathBuf,
    user_templates: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-template-rename-{}-{id}",
            std::process::id()
        ));
        let code = base.join("code-root");
        let data = base.join("data-root");
        let profile = data.join("config/profile.yml");
        let user_templates = data.join("data/templates");
        fs::create_dir_all(code.join("templates")).unwrap();
        fs::create_dir_all(&user_templates).unwrap();
        fs::create_dir_all(profile.parent().unwrap()).unwrap();
        Self {
            base,
            code,
            data,
            profile,
            user_templates,
        }
    }

    fn write_system(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.code.join("templates").join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn write_user(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.user_templates.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    async fn rename(&self, body: &str) -> (u16, Value) {
        let app = app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
            None,
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/templates/rename")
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

    fn has_backup(&self, bytes: &[u8]) -> bool {
        let parent = self.profile.parent().unwrap();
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
async fn ac_275_renames_default_and_nondefault_templates() {
    let root = Root::new();
    let old_text = "<!-- career-ops-template\nname: Old\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>\n";
    let old = root.write_user("cv-template.old.html", old_text);
    let profile = "# profile\ncv:\n  template: old # selected\n  style: teal\n";
    fs::write(&root.profile, profile).unwrap();

    let (status, renamed) = root.rename(r#"{"name":"old","to":"new"}"#).await;
    assert_eq!(status, 200, "{renamed}");
    assert_eq!(renamed, json!({"ok":true,"name":"new","wasDefault":true}));
    assert!(!old.exists());
    let new = root.user_templates.join("cv-template.new.html");
    let new_text = fs::read_to_string(&new).unwrap();
    assert!(new_text.contains("name: New"));
    let updated = fs::read_to_string(&root.profile).unwrap();
    assert!(updated.contains("template: \"new\" # selected"));
    assert!(updated.contains("style: teal"));
    assert!(root.has_backup(profile.as_bytes()));

    let custom = root.write_user(
        "cv-template.custom.html",
        "<!-- career-ops-template\nname: Hand Chosen\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );
    let profile_before = fs::read(&root.profile).unwrap();
    let (status, response) = root
        .rename(r#"{"name":"custom","to":"custom-renamed"}"#)
        .await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["wasDefault"], false);
    assert!(!custom.exists());
    assert!(
        fs::read_to_string(root.user_templates.join("cv-template.custom-renamed.html"))
            .unwrap()
            .contains("name: Hand Chosen")
    );
    assert_eq!(fs::read(&root.profile).unwrap(), profile_before);
}

#[tokio::test]
async fn ac_275_rolls_back_when_default_profile_update_fails() {
    let root = Root::new();
    let original = "<!-- career-ops-template\nname: Old\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>\n";
    let old = root.write_user("cv-template.old.html", original);
    let profile = "# retain comments\ncv: { template: old }\n";
    fs::write(&root.profile, profile).unwrap();

    let (status, response) = root.rename(r#"{"name":"old","to":"new"}"#).await;
    assert_eq!(status, 409);
    assert_eq!(
        response["error"],
        "Nothing was renamed: the profile could not be updated."
    );
    assert_eq!(fs::read_to_string(&old).unwrap(), original);
    assert!(!root.user_templates.join("cv-template.new.html").exists());
    assert_eq!(fs::read_to_string(&root.profile).unwrap(), profile);
}

#[tokio::test]
async fn ac_275_rejects_bad_names_and_unowned_sources() {
    let root = Root::new();
    let html = "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>";
    let user = root.write_user("cv-template.user.html", html);
    let shipped = root.write_system("cv-template.shipped.html", html);
    let occupied = root.write_user("cv-template.occupied.html", html);
    fs::write(&root.profile, "cv:\n  template: standard\n").unwrap();

    let (status, bad_json) = root.rename("{").await;
    assert_eq!(status, 400);
    assert_eq!(bad_json["error"], "bad json");
    for (body, expected) in [
        (r#"{"name":"user","to":"Bad"}"#, 422),
        (r#"{"name":"user","to":"standard"}"#, 422),
        (r#"{"name":"user","to":"occupied"}"#, 422),
        (r#"{"name":"absent","to":"valid"}"#, 404),
        (r#"{"name":"shipped","to":"valid"}"#, 422),
        (r#"{"name":"user","to":"valid","kind":"resume"}"#, 400),
    ] {
        let (status, response) = root.rename(body).await;
        assert_eq!(status, expected, "body={body}; response={response}");
        assert!(response["error"].is_string());
    }
    assert!(user.exists());
    assert!(shipped.exists());
    assert!(occupied.exists());

    fs::write(&root.profile, "cv: [broken\n").unwrap();
    let (status, response) = root.rename(r#"{"name":"user","to":"valid"}"#).await;
    assert_eq!(status, 409);
    assert!(response["error"].as_str().unwrap().contains("profile"));
    assert!(user.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        fs::write(&root.profile, "cv:\n  template: standard\n").unwrap();
        let outside = root.base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let external = outside.join("cv-template.linked.html");
        fs::write(&external, html).unwrap();
        symlink(&outside, root.user_templates.join("linked-pack")).unwrap();

        let (status, response) = root.rename(r#"{"name":"linked","to":"renamed"}"#).await;
        assert_eq!(status, 422);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("linked folder")
        );
        assert!(external.exists());
        assert!(!outside.join("cv-template.renamed.html").exists());
    }
}
