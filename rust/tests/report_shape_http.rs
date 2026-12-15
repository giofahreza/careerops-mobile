use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use career_ops_server::{
    app_with_data_root, app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-report-shape-{}-{}",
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

async fn request(root: &TempRoot) -> (u16, Vec<u8>) {
    request_app(app_with_data_root(AccessPolicy::default(), root.0.clone())).await
}

async fn request_with_roots(data_root: &Path, code_root: &Path) -> (u16, Vec<u8>) {
    request_app(app_with_roots(
        AccessPolicy::default(),
        Ok(DataRoots {
            data_root: data_root.to_owned(),
            code_root: code_root.to_owned(),
        }),
    ))
    .await
}

async fn request_app(app: axum::Router) -> (u16, Vec<u8>) {
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/report/shape")
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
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

fn populated_root(root: &Path, code_root: &Path) {
    fs::create_dir_all(root.join("config")).unwrap();
    fs::create_dir_all(root.join("modes")).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir_all(root.join("reports/nested")).unwrap();
    fs::create_dir_all(root.join("output")).unwrap();
    fs::create_dir_all(code_root).unwrap();
    fs::write(root.join("cv.md"), "private CV contents").unwrap();
    fs::write(root.join("config/profile.yml"), "targets: [engineering]\n").unwrap();
    fs::write(root.join("modes/_profile.md"), "private profile contents").unwrap();
    fs::write(root.join("portals.yml"), "companies: [private company]\n").unwrap();
    fs::write(
        root.join("data/applications.md"),
        concat!(
            "| # | Date | Company | Via | Role | Location | Score | Status | PDF | Report | Notes | URL | Apply Link | Follow-up |\n",
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
            "| 1 | 2026-01-02 | Private Company | Direct | Private Role | Remote | 4/5 | Applied | - | - | - | - | - | - |\n",
            "| malformed candidate | not parsed |\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("data/pipeline.md"),
        concat!(
            "- [ ] https://private.example/jobs/1 | Private Company | Private Role\n",
            "- [x] https://private.example/jobs/2 | Another Company | Another Role\n",
            "plain text\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("data/follow-ups.md"),
        "private follow-up contents",
    )
    .unwrap();
    fs::write(root.join("reports/one.md"), "private report contents").unwrap();
    fs::write(
        root.join("reports/nested/ignored.md"),
        "private nested report contents",
    )
    .unwrap();
    fs::write(root.join("output/resume.pdf"), b"private PDF contents").unwrap();
    fs::write(root.join("output/ignored.PDF"), b"ignored").unwrap();
    fs::write(code_root.join("scan-ats-full.mjs"), "--json capHit").unwrap();
    fs::write(code_root.join("tracker.mjs"), "delete --num").unwrap();
}

#[tokio::test]
async fn ac_020_returns_structural_diagnostics_and_capabilities() {
    let root = TempRoot::new();
    let code_root = root.0.join("code-root");
    populated_root(&root.0, &code_root);

    let (status, body) = request_with_roots(&root.0, &code_root).await;
    let value = json_body(&body);

    assert_eq!(status, 200);
    assert!(
        value["runtime"]["rust"]
            .as_str()
            .unwrap()
            .starts_with("Rust ")
    );
    assert!(value["runtime"]["platform"].is_string());
    assert!(value["runtime"]["arch"].is_string());
    assert_eq!(value["setup"]["phase"], "established");
    assert_eq!(value["setup"]["missing"], json!([]));
    assert_eq!(value["setup"]["hasCv"], true);
    assert_eq!(value["setup"]["hasData"], true);
    assert_eq!(value["data"]["inbox"]["candidates"], 2);
    assert_eq!(value["data"]["inbox"]["parsed"], 2);
    assert_eq!(value["data"]["tracker"]["candidates"], 2);
    assert_eq!(value["data"]["tracker"]["parsed"], 1);
    assert_eq!(value["data"]["reports"], 1);
    assert_eq!(value["data"]["pdfs"], 1);
    assert_eq!(value["data"]["followupsFile"], true);
    assert_eq!(value["capabilities"]["scanJson"], true);
    assert_eq!(value["capabilities"]["trackerDelete"], true);

    let serialized = String::from_utf8(body).unwrap();
    for private_value in [
        "Private Company",
        "Private Role",
        "private.example",
        "private CV contents",
        "private profile contents",
        "private report contents",
        "private PDF contents",
    ] {
        assert!(!serialized.contains(private_value));
    }
}

#[tokio::test]
async fn ac_021_handles_missing_and_unreadable_inputs() {
    let empty = TempRoot::new();
    let (status, body) = request(&empty).await;
    let value = json_body(&body);
    assert_eq!(status, 200);
    assert_eq!(value["setup"]["phase"], "first-run");
    assert_eq!(value["setup"]["missing"].as_array().unwrap().len(), 4);
    assert_eq!(value["setup"]["hasCv"], false);
    assert_eq!(value["setup"]["hasData"], false);
    assert_eq!(value["data"]["inbox"]["candidates"], 0);
    assert_eq!(value["data"]["inbox"]["parsed"], 0);
    assert_eq!(value["data"]["tracker"]["candidates"], 0);
    assert_eq!(value["data"]["tracker"]["parsed"], 0);
    assert_eq!(value["data"]["reports"], 0);
    assert_eq!(value["data"]["pdfs"], 0);
    assert_eq!(value["data"]["followupsFile"], false);

    let data_without_setup = TempRoot::new();
    fs::create_dir_all(data_without_setup.0.join("data")).unwrap();
    fs::write(
        data_without_setup.0.join("data/pipeline.md"),
        "- [ ] https://private.example/jobs/1 | Private Company | Private Role\n",
    )
    .unwrap();
    let (status, body) = request(&data_without_setup).await;
    let value = json_body(&body);
    assert_eq!(status, 200);
    assert_eq!(value["setup"]["phase"], "in-between");
    assert_eq!(value["setup"]["hasCv"], false);
    assert_eq!(value["setup"]["hasData"], true);

    let broken_tracker = TempRoot::new();
    fs::create_dir_all(broken_tracker.0.join("data/applications.md")).unwrap();
    let (status, body) = request(&broken_tracker).await;
    assert_eq!(status, 500);
    assert_eq!(
        json_body(&body),
        json!({"error": "Could not read the user's pipeline data."})
    );

    let broken_inbox = TempRoot::new();
    fs::create_dir_all(broken_inbox.0.join("data/pipeline.md")).unwrap();
    let (status, body) = request(&broken_inbox).await;
    assert_eq!(status, 500);
    assert_eq!(
        json_body(&body),
        json!({"error": "Could not read the user's pipeline data."})
    );

    let best_effort_counts = TempRoot::new();
    fs::write(best_effort_counts.0.join("reports"), "not a directory").unwrap();
    fs::write(best_effort_counts.0.join("output"), "not a directory").unwrap();
    let (status, body) = request(&best_effort_counts).await;
    let value = json_body(&body);
    assert_eq!(status, 200);
    assert_eq!(value["data"]["reports"], 0);
    assert_eq!(value["data"]["pdfs"], 0);
}
