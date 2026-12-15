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
            "career-ops-template-delete-{}-{id}",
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

    async fn delete(&self, body: &str, profile_override: Option<PathBuf>) -> (u16, Value) {
        let app = app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
            profile_override,
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/templates/delete")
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
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[tokio::test]
async fn ac_274_deletes_owned_templates_and_refuses_shipped_or_default() {
    let root = Root::new();
    let html = "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>";
    let shipped = root.write_system("cv-template.shipped.html", html);
    let user = root.write_user("cv-template.owned.html", html);
    fs::write(&root.profile, "cv:\n  template: standard\n").unwrap();

    let (status, shipped_error) = root.delete(r#"{"name":"shipped"}"#, None).await;
    assert_eq!(status, 422);
    assert!(
        shipped_error["error"]
            .as_str()
            .unwrap()
            .contains("Only your own")
    );
    assert!(shipped.exists());

    let (status, deleted) = root.delete(r#"{"name":"owned"}"#, None).await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted, json!({"ok":true}));
    assert!(!user.exists());

    let selected = root.write_user("cv-template.selected.html", html);
    fs::write(&root.profile, "cv:\n  template: selected\n").unwrap();
    let (status, selected_error) = root.delete(r#"{"name":"selected"}"#, None).await;
    assert_eq!(status, 422);
    assert!(
        selected_error["error"]
            .as_str()
            .unwrap()
            .contains("default")
    );
    assert!(selected.exists());
}

#[tokio::test]
async fn ac_274_cleans_pack_contents_without_removing_unowned_files() {
    let root = Root::new();
    let html = "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>";

    let only = root.write_user("only/cv-template.only.html", html);
    let only_sections = only.parent().unwrap().join("sections");
    fs::create_dir_all(&only_sections).unwrap();
    fs::write(
        only_sections.join("experience.html"),
        "<p>owned partial</p>",
    )
    .unwrap();
    let (status, response) = root.delete(r#"{"name":"only"}"#, None).await;
    assert_eq!(status, 200, "{response}");
    assert!(!only.parent().unwrap().exists());

    let shared_a = root.write_user("shared/cv-template.shared-a.html", html);
    let shared_b = root.write_user("shared/cv-template.shared-b.html", html);
    let shared_sections = shared_a.parent().unwrap().join("sections");
    fs::create_dir_all(&shared_sections).unwrap();
    fs::write(shared_sections.join("experience.html"), "<p>keep for b</p>").unwrap();
    let (status, response) = root.delete(r#"{"name":"shared-a"}"#, None).await;
    assert_eq!(status, 200, "{response}");
    assert!(shared_b.exists());
    assert!(shared_sections.join("experience.html").exists());

    let notes_template = root.write_user("notes/cv-template.notes.html", html);
    let notes_dir = notes_template.parent().unwrap();
    let notes_sections = notes_dir.join("sections");
    fs::create_dir_all(&notes_sections).unwrap();
    fs::write(
        notes_sections.join("experience.html"),
        "<p>remove owned partial</p>",
    )
    .unwrap();
    fs::write(notes_dir.join("README.md"), "user-owned note").unwrap();
    let (status, response) = root.delete(r#"{"name":"notes"}"#, None).await;
    assert_eq!(status, 200, "{response}");
    assert!(notes_dir.join("README.md").is_file());
    assert!(!notes_sections.exists());
}

#[tokio::test]
async fn ac_274_handles_profile_errors_and_linked_packs() {
    let root = Root::new();
    let html = "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>";
    let invalid_profile_template = root.write_user("cv-template.keep.html", html);
    fs::write(&root.profile, "cv: [bad\n").unwrap();
    let before = fs::read(&invalid_profile_template).unwrap();
    let (status, malformed) = root.delete(r#"{"name":"keep"}"#, None).await;
    assert_eq!(status, 409);
    assert!(malformed["error"].as_str().unwrap().contains("profile"));
    assert_eq!(fs::read(&invalid_profile_template).unwrap(), before);

    fs::remove_file(&root.profile).unwrap();
    let (status, standard) = root
        .delete(r#"{"name":"keep"}"#, Some(root.profile.clone()))
        .await;
    assert_eq!(status, 200, "{standard}");

    let (status, bad_json) = root.delete("{", None).await;
    assert_eq!(status, 400);
    assert_eq!(bad_json["error"], "bad json");
    let (status, bad_kind) = root
        .delete(r#"{"name":"missing","kind":"resume"}"#, None)
        .await;
    assert_eq!(status, 400);
    assert_eq!(bad_kind["error"], "kind must be cv or cover");
    let (status, missing) = root.delete(r#"{"name":"missing"}"#, None).await;
    assert_eq!(status, 404);
    assert!(missing["error"].is_string());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = root.base.join("outside");
        fs::create_dir_all(&outside).unwrap();
        let external = outside.join("cv-template.linked.html");
        fs::write(&external, html).unwrap();
        symlink(&outside, root.user_templates.join("linked-pack")).unwrap();
        let (status, response) = root.delete(r#"{"name":"linked"}"#, None).await;
        assert_eq!(status, 422);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("linked folder")
        );
        assert!(external.exists());
    }
}
