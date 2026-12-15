use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::to_bytes, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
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
            "career-ops-explore-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> axum::Router {
        app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
        )
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn post(root: &Root, body: &[u8]) -> (u16, Option<String>, Value) {
    let response = root
        .app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/explore")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        content_type,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn ac_326_unknown_preset_is_rejected_before_fetching_sources() {
    let root = Root::new();
    let (status, content_type, body) = post(&root, br#"{"preset":"not-a-preset"}"#).await;

    assert_eq!(status, 400);
    assert!(
        content_type
            .unwrap_or_default()
            .starts_with("application/json")
    );
    assert_eq!(body["error"], "Unknown discovery preset.");
}

#[tokio::test]
async fn ac_328_rejects_empty_or_unknown_china_employer_selection_before_network() {
    let root = Root::new();
    for (body, message) in [
        (
            br#"{"preset":"china-employers","employers":[]}"#.as_slice(),
            "Select at least one of Tencent, ByteDance and Meituan.",
        ),
        (
            br#"{"preset":"china-employers","employers":["alibaba"]}"#.as_slice(),
            "Select at least one of Tencent, ByteDance and Meituan.",
        ),
    ] {
        let (status, content_type, response) = post(&root, body).await;
        assert_eq!(status, 400);
        assert!(
            content_type
                .unwrap_or_default()
                .starts_with("application/json")
        );
        assert_eq!(response["error"], message);
    }
}
