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
            "career-ops-apply-drive-{}-{}",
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
            .uri("/api/apply/drive")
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
    let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| text.lines().next())
            .and_then(|line| serde_json::from_str(line).ok())
            .unwrap_or(Value::Null)
    });
    (status, value)
}

#[tokio::test]
async fn ac_350_validates_drive_body_and_missing_session() {
    let root = TempRoot::new();
    for (body, status, message) in [
        (b"{".as_slice(), 400, "bad json"),
        (b"[]".as_slice(), 400, "bad json"),
        (
            br#"{"sessionId":"apply-test","answers":{}}"#.as_slice(),
            400,
            "answers must be an array",
        ),
    ] {
        let (actual_status, response) = request(&root, body).await;
        assert_eq!(actual_status, status, "{body:?}: {response}");
        assert_eq!(response["error"], message, "{body:?}");
    }
    let (status, response) = request(&root, br#"{"sessionId":"apply-missing"}"#).await;
    assert_eq!(status, 200);
    assert_eq!(response["t"], "error");
    assert_eq!(
        response["message"],
        "apply session not found (it may have expired)"
    );
}
