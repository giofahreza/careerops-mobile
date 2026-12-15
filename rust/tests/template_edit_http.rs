use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{
    app_with_roots_and_profile_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    base: PathBuf,
    code: PathBuf,
    data: PathBuf,
    user_templates: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-template-edit-{}-{id}",
            std::process::id()
        ));
        let code = base.join("code-root");
        let data = base.join("data-root");
        let user_templates = data.join("data/templates");
        fs::create_dir_all(code.join("templates")).unwrap();
        fs::create_dir_all(&user_templates).unwrap();
        Self {
            base,
            code,
            data,
            user_templates,
        }
    }

    fn write_system(&self, name: &str, content: &str) {
        fs::write(self.code.join("templates").join(name), content).unwrap();
    }

    fn write_user(&self, name: &str, content: &str) -> PathBuf {
        let path = self.user_templates.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    async fn request(&self, method: &str, uri: &str, body: Option<String>) -> (u16, Value) {
        let app = app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
            None,
        );
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:3000");
        let request = if body.is_some() {
            request.header("content-type", "application/json")
        } else {
            request
        };
        let response = app
            .oneshot(request.body(Body::from(body.unwrap_or_default())).unwrap())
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

    async fn get(&self, name: &str) -> (u16, Value) {
        self.request("GET", &format!("/api/templates/file?name={name}"), None)
            .await
    }

    async fn put(&self, payload: &Value) -> (u16, Value) {
        self.request("PUT", "/api/templates/file", Some(payload.to_string()))
            .await
    }

    fn backup_with_bytes(&self, file: &Path, bytes: &[u8]) -> bool {
        let Some(parent) = file.parent() else {
            return false;
        };
        let name = file.file_name().unwrap().to_string_lossy();
        fs::read_dir(parent).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{name}.bak-"))
                && fs::read(entry.path()).is_ok_and(|content| content == bytes)
        })
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn version(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[tokio::test]
async fn ac_272_reads_user_template_and_saves_valid_edits() {
    let root = Root::new();
    root.write_system(
        "cv-template.shipped.html",
        "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );
    let initial = "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>\n";
    let path = root.write_user("cv-template.mine.html", initial);
    let pack_path = root.write_user(
        "pack/cv-template.pack.html",
        "<!-- career-ops-template\nsections: experience\n-->\n<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );
    let partial = pack_path.parent().unwrap().join("sections/experience.html");
    fs::create_dir_all(partial.parent().unwrap()).unwrap();
    fs::write(&partial, "<section>{{EXPERIENCE}}</section>").unwrap();

    let (status, read) = root.get("mine").await;
    assert_eq!(status, 200);
    assert_eq!(read["text"], initial);
    assert_eq!(read["version"], version(initial));

    let edited = "<html><title>Updated</title>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>\r\n";
    let (status, saved) = root
        .put(&json!({"name":"mine", "text":edited, "version":read["version"]}))
        .await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["ok"], true);
    assert_eq!(saved["version"], version(edited));
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    assert!(root.backup_with_bytes(&path, initial.as_bytes()));

    let (status, pack_read) = root.get("pack").await;
    assert_eq!(status, 200);
    let (status, pack_saved) = root
        .put(&json!({
            "name":"pack",
            "text":pack_read["text"],
            "version":pack_read["version"]
        }))
        .await;
    assert_eq!(status, 200, "{pack_saved}");
}

#[tokio::test]
async fn ac_272_rejects_stale_invalid_and_oversized_edits() {
    let root = Root::new();
    root.write_system(
        "cv-template.shipped.html",
        "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    );
    let initial = "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>\n";
    let path = root.write_user("cv-template.mine.html", initial);
    let (status, read) = root.get("mine").await;
    assert_eq!(status, 200);
    let current_version = read["version"].as_str().unwrap();

    let cases = [
        (
            "<html>{{NAME}} {{EDUCATION}}</html>".to_owned(),
            current_version.to_owned(),
            422,
        ),
        (
            "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>\0".to_owned(),
            current_version.to_owned(),
            422,
        ),
        ("x".repeat(512 * 1024 + 1), current_version.to_owned(), 422),
        (
            "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>".to_owned(),
            "stale-version".to_owned(),
            409,
        ),
    ];
    for (text, version_value, expected_status) in cases {
        let before = fs::read(&path).unwrap();
        let (status, response) = root
            .put(&json!({"name":"mine", "text":text, "version":version_value}))
            .await;
        assert_eq!(status, expected_status, "response={response}");
        assert!(response["error"].is_string());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    let (status, bad_json) = root
        .request("PUT", "/api/templates/file", Some("{".to_owned()))
        .await;
    assert_eq!(status, 400);
    assert_eq!(bad_json["error"], "bad json");

    let (status, missing) = root.get("absent").await;
    assert_eq!(status, 404);
    assert!(missing["error"].is_string());
    let (status, shipped) = root.get("shipped").await;
    assert_eq!(status, 422);
    assert!(shipped["error"].as_str().unwrap().contains("Only your own"));
}

#[tokio::test]
async fn ac_272_rejects_templates_outside_owned_user_paths() {
    let root = Root::new();
    let external = root.base.join("external");
    fs::create_dir_all(&external).unwrap();
    let external_template = external.join("cv-template.linked.html");
    fs::write(
        &external_template,
        "<html>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</html>",
    )
    .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link = root.user_templates.join("cv-template.filelink.html");
        symlink(&external_template, &link).unwrap();
        let (status, read) = root.get("filelink").await;
        assert_eq!(status, 200);
        let before = fs::read(&external_template).unwrap();
        let (status, response) = root
            .put(&json!({
                "name":"filelink",
                "text":read["text"],
                "version":read["version"]
            }))
            .await;
        assert_eq!(status, 422);
        assert!(response["error"].as_str().unwrap().contains("link"));
        assert_eq!(fs::read(&external_template).unwrap(), before);

        let linked_folder = root.user_templates.join("linked-pack");
        symlink(&external, &linked_folder).unwrap();
        let pack_template = external.join("cv-template.pack.html");
        fs::copy(&external_template, &pack_template).unwrap();
        let (status, read) = root.get("pack").await;
        assert_eq!(status, 200);
        let (status, response) = root
            .put(&json!({
                "name":"pack",
                "text":read["text"],
                "version":read["version"]
            }))
            .await;
        assert_eq!(status, 422);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("linked folder")
        );
    }
}
