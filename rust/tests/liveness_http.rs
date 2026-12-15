use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::{Value, json};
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
            "career-ops-liveness-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> axum::Router {
        app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
        )
    }

    async fn post_raw(&self, body: impl AsRef<[u8]>) -> (u16, Vec<u8>) {
        let response = self
            .app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/liveness/check")
                    .header("host", "127.0.0.1:3000")
                    .header("content-type", "application/json")
                    .body(Body::from(body.as_ref().to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, body)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[tokio::test]
async fn ac_399_unmapped_url_reports_inconclusive_and_requires_browser_fallback() {
    let root = Root::new();
    let (status, bytes) = root
        .post_raw(json!({"url":"https://jobs.example.test/role/123"}).to_string())
        .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let body: Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(body["provider"], Value::Null);
    assert_eq!(body["result"], "inconclusive");
    assert_eq!(body["code"], "no_api_adapter");
    assert_eq!(body["fallbackRequired"], true);
    assert_eq!(body["httpStatus"], Value::Null);
    assert_eq!(fs::read_dir(&root.data).unwrap().count(), 0);
}

#[tokio::test]
async fn ac_399_invalid_and_oversized_requests_fail_without_writes() {
    let root = Root::new();

    for body in [
        b"{".to_vec(),
        b"[]".to_vec(),
        b"{}".to_vec(),
        br#"{"url":7}"#.to_vec(),
        json!({"url":format!("https://example.test/{}", "x".repeat(8_200))})
            .to_string()
            .into_bytes(),
    ] {
        let (status, _) = root.post_raw(body).await;
        assert_eq!(status, 400);
    }

    let too_large_body = format!("{{\"url\":\"{}\"}}", "x".repeat(16 * 1024));
    let (status, _) = root.post_raw(too_large_body).await;
    assert_eq!(status, 413);
    assert_eq!(fs::read_dir(&root.data).unwrap().count(), 0);
}
