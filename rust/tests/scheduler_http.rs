use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{
    app_with_roots_and_scheduled_jobs_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Roots {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-scheduler-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> axum::Router {
        app_with_roots_and_scheduled_jobs_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            None,
        )
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[tokio::test]
async fn ac_290_returns_no_store_scheduler_status() {
    let roots = Roots::new();
    let request = Request::builder()
        .method("GET")
        .uri("/api/scheduler")
        .header("host", "127.0.0.1:3000")
        .body(Body::empty())
        .unwrap();
    let response = roots.app().oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(value["platform"].is_string());
    assert_eq!(value["available"], false);
    assert!(value["running"].is_boolean());
    assert!(value["external"].is_boolean());
    assert!(value["task"].is_object());
    assert!(value["task"]["enabled"].is_boolean());
    assert!(value["task"]["exists"].is_boolean() || value["task"]["exists"].is_null());
    assert!(value["task"]["status"].is_string() || value["task"]["status"].is_null());
    assert!(value["task"]["nextRun"].is_string() || value["task"]["nextRun"].is_null());
    assert!(value["task"]["lastRun"].is_string() || value["task"]["lastRun"].is_null());
}

#[tokio::test]
async fn ac_290_detects_a_live_runner_lock() {
    let roots = Roots::new();
    let store = roots.data.join("data/scheduled-jobs.json");
    let lock = PathBuf::from(format!("{}.runner.lock", store.display()));
    fs::create_dir_all(&lock).unwrap();
    fs::write(
        lock.join("owner.json"),
        serde_json::json!({"pid": std::process::id(), "token": "scheduler-test-owner"}).to_string(),
    )
    .unwrap();

    let request = Request::builder()
        .method("GET")
        .uri("/api/scheduler")
        .header("host", "127.0.0.1:3000")
        .body(Body::empty())
        .unwrap();
    let response = roots.app().oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["running"], true);
}

#[tokio::test]
async fn ac_292_starts_native_scheduler_pass() {
    let roots = Roots::new();
    let request = Request::builder()
        .method("POST")
        .uri("/api/scheduler")
        .header("host", "127.0.0.1:3000")
        .body(Body::empty())
        .unwrap();
    let response = roots.app().oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 202);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value, serde_json::json!({"accepted": true}));
}
