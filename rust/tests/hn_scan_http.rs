use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::{Body, to_bytes},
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
            "career-ops-hn-scan-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn portals(&self) -> PathBuf {
        self.data.join("portals.yml")
    }

    fn app(&self) -> Router {
        app_with_roots_and_file_overrides(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
            None,
            Some(self.portals()),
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

async fn request(app: &Router, method: Method) -> (u16, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri("/api/scan/hn")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::empty())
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
async fn ac_391_post_scan_hn_is_registered_and_requires_portals_configuration() {
    let root = Root::new();
    let app = root.app();

    let (status, body) = request(&app, Method::GET).await;
    assert_eq!(status, 405);
    assert!(body.is_null());

    let (status, body) = request(&app, Method::POST).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "portals.yml not found. Run onboarding first."
    );
}

#[tokio::test]
async fn ac_391_post_scan_hn_rejects_invalid_portals_before_fetching() {
    let root = Root::new();
    root.write("portals.yml", "hn_hiring: [invalid\n");
    let (status, body) = request(&root.app(), Method::POST).await;
    assert_eq!(status, 400);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("failed to parse portals.yml:")
    );
    assert!(!root.data.join("data/pipeline.md").exists());
}
