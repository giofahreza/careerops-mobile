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
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-template-duplicate-{}-{id}",
            std::process::id()
        ));
        let code = base.join("code-root");
        let data = base.join("data-root");
        fs::create_dir_all(code.join("templates")).unwrap();
        fs::create_dir_all(data.join("data/templates")).unwrap();
        Self { base, code, data }
    }

    fn write_system(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.code.join("templates").join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn user_templates(&self) -> PathBuf {
        self.data.join("data/templates")
    }

    async fn duplicate(&self, body: &str) -> (u16, Value) {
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
                    .uri("/api/templates/duplicate")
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
async fn ac_273_duplicates_flat_templates_and_preserves_custom_display_names() {
    let root = Root::new();
    let source = root.write_system(
        "cv-template.modern.html",
        "<!-- career-ops-template\nname: Modern\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>\n",
    );
    let (status, response) = root
        .duplicate(r#"{"from":"modern","name":"my-copy"}"#)
        .await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response, json!({"ok":true,"name":"my-copy"}));
    let copy = fs::read_to_string(root.user_templates().join("cv-template.my-copy.html")).unwrap();
    assert!(copy.contains("name: My Copy"));
    assert!(copy.contains("{{EXPERIENCE}}"));
    assert!(fs::read_to_string(source).unwrap().contains("name: Modern"));

    root.write_system(
        "cover-letter-template.warm.html",
        "<html>{{NAME}} {{ROLE_TITLE}} {{OPENING}}</html>",
    );
    let (status, cover) = root
        .duplicate(r#"{"from":"warm","name":"warm-copy","kind":"cover"}"#)
        .await;
    assert_eq!(status, 200, "{cover}");
    assert!(
        root.user_templates()
            .join("cover-letter-template.warm-copy.html")
            .is_file()
    );

    root.write_system(
        "cv-template.custom.html",
        "<!-- career-ops-template\nname: A Polished Resume\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );
    let (status, custom) = root
        .duplicate(r#"{"from":"custom","name":"custom-copy"}"#)
        .await;
    assert_eq!(status, 200, "{custom}");
    let custom_copy =
        fs::read_to_string(root.user_templates().join("cv-template.custom-copy.html")).unwrap();
    assert!(custom_copy.contains("name: A Polished Resume"));
}

#[tokio::test]
async fn ac_273_duplicates_template_packs_and_partials() {
    let root = Root::new();
    root.write_system(
        "ats/cv-template.ats.html",
        "<!-- career-ops-template\nname: ATS\nsections: experience\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );
    let source_partial = root.code.join("templates/ats/sections/experience.html");
    fs::create_dir_all(source_partial.parent().unwrap()).unwrap();
    fs::write(&source_partial, "<section>original ATS partial</section>").unwrap();

    let (status, response) = root.duplicate(r#"{"from":"ats","name":"my-ats"}"#).await;
    assert_eq!(status, 200, "{response}");
    let pack = root.user_templates().join("my-ats");
    assert!(pack.join("cv-template.my-ats.html").is_file());
    assert_eq!(
        fs::read_to_string(pack.join("sections/experience.html")).unwrap(),
        "<section>original ATS partial</section>"
    );

    #[cfg(unix)]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        root.write_system(
            "broken-pack/cv-template.broken-pack.html",
            "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
        );
        let sections = root.code.join("templates/broken-pack/sections");
        fs::create_dir_all(&sections).unwrap();
        let fifo = CString::new(sections.join("unsupported").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (status, response) = root
            .duplicate(r#"{"from":"broken-pack","name":"failed-copy"}"#)
            .await;
        assert_eq!(status, 500, "{response}");
        assert!(!root.user_templates().join("failed-copy").exists());
    }
}

#[tokio::test]
async fn ac_273_rejects_invalid_names_collisions_and_unusable_sources() {
    let root = Root::new();
    root.write_system(
        "cv-template.modern.html",
        "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );
    root.write_system("cv-template.broken.html", "<html>{{NAME}}</html>");
    root.write_system(
        "cv-template.broken-sections.html",
        "<!-- career-ops-template\nsections: experience\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );

    let (status, bad_json) = root.duplicate("{").await;
    assert_eq!(status, 400);
    assert_eq!(bad_json["error"], "bad json");
    for (body, expected) in [
        (r#"{"from":"modern","name":"Bad"}"#, 422),
        (r#"{"from":"modern","name":"two--words"}"#, 422),
        (r#"{"from":"modern","name":"standard"}"#, 422),
        (
            r#"{"from":"modern","name":"abcdefghijklmnopqrstuvwxyzabcdefghijklmnop"}"#,
            422,
        ),
        (r#"{"from":"modern","name":"modern"}"#, 422),
        (r#"{"from":"absent","name":"copy"}"#, 404),
        (r#"{"from":"broken","name":"copy"}"#, 422),
        (r#"{"from":"broken-sections","name":"copy-sections"}"#, 422),
        (r#"{"from":"modern","name":"copy","kind":"resume"}"#, 400),
    ] {
        let (status, response) = root.duplicate(body).await;
        assert_eq!(status, expected, "body={body}; response={response}");
        assert!(response["error"].is_string());
    }

    let orphan_folder = root.user_templates().join("orphan");
    fs::create_dir_all(&orphan_folder).unwrap();
    root.write_system(
        "pack/cv-template.packed.html",
        "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );
    let (status, response) = root.duplicate(r#"{"from":"packed","name":"orphan"}"#).await;
    assert_eq!(status, 422);
    assert!(response["error"].as_str().unwrap().contains("folder"));
    assert!(orphan_folder.is_dir());
}
