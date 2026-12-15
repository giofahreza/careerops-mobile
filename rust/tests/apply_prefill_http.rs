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
            "career-ops-apply-prefill-{}-{}",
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

async fn request(root: &TempRoot, body: &[u8]) -> axum::response::Response {
    app_with_data_root_and_apply_sessions(
        AccessPolicy::default(),
        root.0.clone(),
        ApplySessionManager::without_browser(),
    )
    .oneshot(
        Request::builder()
            .method("POST")
            .uri("/api/apply/prefill")
            .header("host", "127.0.0.1:3000")
            .header("content-type", "application/json")
            .body(Body::from(body.to_vec()))
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn ac_349_validates_prefill_request_and_streams_missing_session_error() {
    let root = TempRoot::new();
    for (body, expected) in [
        (b"{".as_slice(), "bad json"),
        (b"[]".as_slice(), "bad json"),
        (
            br#"{"sessionId":"apply-test","company":12}"#.as_slice(),
            "company must be a string",
        ),
        (
            br#"{"sessionId":"apply-test","application":12}"#.as_slice(),
            "application must be a string",
        ),
    ] {
        let response = request(&root, body).await;
        assert_eq!(response.status(), 400, "{body:?}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"], expected, "{body:?}");
    }

    let response = request(&root, br#"{"sessionId":"apply-missing","cliId":"claude"}"#).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()[axum::http::header::CONTENT_TYPE],
        "application/x-ndjson"
    );
    assert_eq!(
        response.headers()[axum::http::header::CACHE_CONTROL],
        "no-store"
    );

    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let events = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(events.iter().any(|event| event["t"] == "log"));
    let error = events.iter().find(|event| event["t"] == "error").unwrap();
    assert_eq!(error["m"], "apply session not found (it may have expired)");
    assert!(events.iter().all(|event| event["t"] != "done"));
}
