use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-output-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(root: &TempRoot, uri: &str) -> (u16, axum::http::HeaderMap, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, body)
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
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
async fn ac_013_list_output_and_top_level_interview_prep() {
    let root = TempRoot::new();
    fs::create_dir_all(root.0.join("output").join("acme")).unwrap();
    fs::create_dir_all(root.0.join("interview-prep").join("nested")).unwrap();
    fs::write(
        root.0.join("output").join("acme").join("evaluation.md"),
        "report",
    )
    .unwrap();
    fs::write(
        root.0.join("output").join("acme").join("cv.pdf"),
        "pdf-bytes",
    )
    .unwrap();
    fs::write(
        root.0.join("output").join("acme").join("ignore.bin"),
        "binary",
    )
    .unwrap();
    fs::write(root.0.join("output").join("acme").join("config.json"), "{}").unwrap();
    fs::write(root.0.join("interview-prep").join("acme.md"), "guide").unwrap();
    fs::write(
        root.0
            .join("interview-prep")
            .join("nested")
            .join("ignored.md"),
        "nested guide",
    )
    .unwrap();

    let (status, _, body) = request(&root, "/api/output").await;
    let value = json_body(&body);
    let files = value["files"].as_array().unwrap();
    let paths = files
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect::<Vec<_>>();

    assert_eq!(status, 200);
    assert_eq!(value["unreadable"], 0);
    assert!(paths.contains(&"output/acme/evaluation.md"));
    assert!(paths.contains(&"output/acme/cv.pdf"));
    assert!(paths.contains(&"output/acme/config.json"));
    assert!(paths.contains(&"interview-prep/acme.md"));
    assert!(!paths.contains(&"output/acme/ignore.bin"));
    assert!(!paths.contains(&"interview-prep/nested/ignored.md"));

    let broken_root = TempRoot::new();
    fs::write(broken_root.0.join("interview-prep"), "not a directory").unwrap();
    let (status, _, body) = request(&broken_root, "/api/output").await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["files"], json!([]));
    assert_eq!(json_body(&body)["unreadable"], 1);
}

#[tokio::test]
async fn ac_014_list_metadata_and_symlink_policy() {
    let root = TempRoot::new();
    let output = root.0.join("output");
    fs::create_dir_all(&output).unwrap();
    let source = output.join("cv-real.md");
    fs::write(&source, "metadata").unwrap();
    let link_created = symlink(&source, &output.join("cv-link.md"));

    let (status, _, body) = request(&root, "/api/output").await;
    let value = json_body(&body);
    let files = value["files"].as_array().unwrap();
    let file = files
        .iter()
        .find(|entry| entry["path"] == "output/cv-real.md")
        .unwrap();

    assert_eq!(status, 200);
    assert_eq!(file["size"], 8);
    assert!(file["mtime"].as_f64().unwrap() > 0.0);
    if link_created {
        assert!(
            files
                .iter()
                .all(|entry| entry["path"] != "output/cv-link.md")
        );
    }
}

#[tokio::test]
async fn ac_015_serve_confined_files_and_set_security_headers() {
    let root = TempRoot::new();
    fs::create_dir_all(root.0.join("output")).unwrap();
    let html = root.0.join("output").join("report.html");
    fs::write(&html, b"<script>blocked()</script>").unwrap();
    fs::write(root.0.join("output").join("safe.pdf"), b"%PDF-test").unwrap();
    let internal_link = root.0.join("output").join("linked.html");
    let internal_created = symlink(&html, &internal_link);
    let outside = root.0.join("outside.md");
    fs::write(&outside, "secret").unwrap();
    let external_link = root.0.join("output").join("outside.md");
    let external_created = symlink(&outside, &external_link);

    let (status, headers, body) = request(&root, "/api/output?file=output%2Freport.html").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"<script>blocked()</script>");
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["content-security-policy"], "sandbox");

    let (status, headers, body) = request(&root, "/api/output?file=output%2Fsafe.pdf").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"%PDF-test");
    assert_eq!(headers["content-type"], "application/pdf");
    assert!(headers.get("content-security-policy").is_none());

    if internal_created {
        let (status, _, body) = request(&root, "/api/output?file=output%2Flinked.html").await;
        assert_eq!(status, 200);
        assert_eq!(body, b"<script>blocked()</script>");
    }
    if external_created {
        let (status, _, body) = request(&root, "/api/output?file=output%2Foutside.md").await;
        assert_eq!(status, 404);
        assert_eq!(body, b"not found");
    }

    let (status, _, body) = request(&root, "/api/output?file=output%2Fmissing.md").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"not found");
}

#[tokio::test]
async fn ac_016_reject_forbidden_prefixes_and_unsupported_types() {
    let root = TempRoot::new();
    for uri in [
        "/api/output?file=unknown%2Ffile.pdf",
        "/api/output?file=output",
    ] {
        let (status, _, body) = request(&root, uri).await;
        assert_eq!(status, 403);
        assert_eq!(body, b"forbidden");
    }

    let (status, _, body) = request(&root, "/api/output?file=output%2Ffile.exe").await;
    assert_eq!(status, 415);
    assert_eq!(body, b"unsupported");

    let (status, _, body) = request(&root, "/api/output?file=output%2F..%2Foutside.md").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"not found");
}
