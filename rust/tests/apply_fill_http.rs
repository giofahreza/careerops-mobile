use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{
    ApplySessionManager, app_with_data_root_and_apply_sessions, origin_guard::AccessPolicy,
};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "career-ops-apply-fill-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(root: &TempRoot, body: &[u8]) -> (u16, Value) {
    let response = app_with_data_root_and_apply_sessions(
        AccessPolicy::default(),
        root.0.clone(),
        ApplySessionManager::without_browser(),
    )
    .oneshot(
        Request::builder()
            .method("POST")
            .uri("/api/apply/fill")
            .header("host", "127.0.0.1:3000")
            .header("content-type", "application/json")
            .body(Body::from(body.to_vec()))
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

#[tokio::test]
async fn ac_347_validates_legacy_fill_request_body() {
    let root = TempRoot::new();
    for (body, status, message) in [
        (b"{".as_slice(), 400, "bad json"),
        (b"[]".as_slice(), 400, "bad json"),
        (b"{}".as_slice(), 400, "sessionId required"),
        (
            br#"{"sessionId":"apply-test","company":12}"#.as_slice(),
            400,
            "company must be a string",
        ),
        (
            br#"{"sessionId":"apply-test","application":12}"#.as_slice(),
            400,
            "application must be a string",
        ),
    ] {
        let (actual_status, response) = request(&root, body).await;
        assert_eq!(actual_status, status, "{body:?}: {response}");
        assert_eq!(response["error"], message, "{body:?}");
    }
}

#[tokio::test]
async fn ac_347_unknown_sessions_fail_closed() {
    let root = TempRoot::new();
    let (status, response) = request(
        &root,
        br#"{"sessionId":"apply-missing","answers":{"co0":"Candidate"},"handoff":true}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(
        response["error"],
        "apply session not found (it may have expired)"
    );
    assert!(response.get("steps").is_none());
    assert!(response.get("handedOff").is_none());
}
