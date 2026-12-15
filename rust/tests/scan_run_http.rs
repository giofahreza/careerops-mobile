use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::to_bytes,
    http::{Method, Request},
};
use career_ops_server::{
    app_with_roots_and_file_overrides, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-scan-run-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> Router {
        app_with_roots_and_file_overrides(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            None,
            None,
        )
    }

    fn write(&self, relative: impl AsRef<Path>, content: &str) {
        let path = self.data.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn request(app: Router, method: Method) -> (u16, Value) {
    request_path(app, method, "/api/scan/run").await
}

async fn request_path(app: Router, method: Method, path: &str) -> (u16, Value) {
    request_with_body(app, method, path, "{}").await
}

async fn request_with_body(app: Router, method: Method, path: &str, body: &str) -> (u16, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn ac_392_post_scan_run_delegates_to_feed_scan() {
    let root = Root::new();

    let (status, body) = request(root.app(), Method::GET).await;
    assert_eq!(status, 405);
    assert!(body.is_null());

    let (status, body) = request(root.app(), Method::POST).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "portals.yml not found. Run onboarding first."
    );

    root.write("portals.yml", "job_boards: [\n");
    let (status, body) = request(root.app(), Method::POST).await;
    assert_eq!(status, 400);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("failed to parse portals.yml:")
    );
    assert!(!root.data.join("data/pipeline.md").exists());
}

#[tokio::test]
async fn ac_393_empty_scan_records_run_ledger_and_feed_preview_stays_read_only() {
    let root = Root::new();
    root.write("portals.yml", "job_boards: []\n");

    let (status, body) = request(root.app(), Method::POST).await;
    assert_eq!(status, 200);
    assert_eq!(body["version"], "careerops.scan.run@1");
    assert_eq!(body["persisted"], true);
    assert_eq!(body["submitted"], 0);
    assert_eq!(body["added"], 0);
    assert_eq!(body["results"], serde_json::json!([]));
    assert_eq!(body["cooldownRecorded"], true);
    assert_eq!(body["cooldownRows"], 0);
    assert_eq!(body["rejectedRecorded"], true);
    assert_eq!(body["rejectedRows"], 0);
    assert!(body.get("historyOffers").is_none());
    assert_eq!(body["scanRunRecorded"], true);
    let runs = fs::read_to_string(root.data.join("data/scan-runs.tsv")).unwrap();
    assert_eq!(runs.lines().count(), 2);
    assert_eq!(
        runs.lines().nth(1).unwrap().split('\t').nth(1),
        Some("completed")
    );

    let (status, preview) = request_path(root.app(), Method::POST, "/api/scan/feeds").await;
    assert_eq!(status, 200);
    assert_eq!(preview["version"], "careerops.scan.feeds@1");
    assert_eq!(preview["persisted"], false);
    assert!(preview.get("historyOffers").is_none());
    assert_eq!(
        fs::read_to_string(root.data.join("data/scan-runs.tsv")).unwrap(),
        runs
    );
    assert!(!root.data.join("data/pipeline.md").exists());
    assert!(!root.data.join("data/scan-history.tsv").exists());
}

#[tokio::test]
async fn ac_394_dry_run_is_read_only_and_requires_a_boolean() {
    let root = Root::new();
    root.write("portals.yml", "job_boards: []\n");

    let (status, body) = request_with_body(
        root.app(),
        Method::POST,
        "/api/scan/run",
        r#"{"dryRun":true}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["dryRun"], true);
    assert_eq!(body["persisted"], false);
    assert_eq!(body["added"], 0);
    assert!(!root.data.join("data/pipeline.md").exists());
    assert!(!root.data.join("data/scan-history.tsv").exists());
    assert!(!root.data.join("data/scan-runs.tsv").exists());

    let (status, body) = request_with_body(
        root.app(),
        Method::POST,
        "/api/scan/run",
        r#"{"dryRun":"true"}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "dryRun must be a boolean");
    assert!(!root.data.join("data/scan-runs.tsv").exists());
}
