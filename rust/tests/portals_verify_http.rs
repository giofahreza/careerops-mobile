use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{Router, body::to_bytes, http::Request};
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
            "career-ops-portals-verify-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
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

    fn portals(&self) -> PathBuf {
        self.data.join("portals.yml")
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn get(root: &Root) -> (u16, Value) {
    let response = root
        .app()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/portals/verify")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn missing_and_empty_portals_keep_the_legacy_route_shape() {
    let root = Root::new();
    let (status, missing) = get(&root).await;
    assert_eq!(status, 200);
    assert_eq!(
        missing,
        serde_json::json!({"available":true,"configured":false,"companies":[]})
    );

    fs::create_dir_all(&root.data).unwrap();
    fs::write(root.portals(), "tracked_companies: []\njob_boards: []\n").unwrap();
    let (status, empty) = get(&root).await;
    assert_eq!(status, 200);
    assert_eq!(
        empty,
        serde_json::json!({"available":true,"configured":true,"companies":[]})
    );
}

#[tokio::test]
async fn unsupported_provider_fails_the_whole_sweep_without_partial_health_rows() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "tracked_companies:\n  - name: Acme\n    api: https://boards-api.greenhouse.io/v1/boards/acme/jobs\njob_boards:\n  - name: Feed\n    provider: unknown-feed\n",
    )
    .unwrap();
    let (status, result) = get(&root).await;
    assert_eq!(status, 200);
    assert_eq!(result["available"], false);
    assert_eq!(result["configured"], false);
    assert_eq!(result["companies"], serde_json::json!([]));
    assert!(result["error"].as_str().unwrap().contains("unknown-feed"));
}

#[tokio::test]
async fn unsupported_board_hosts_and_bad_yaml_never_report_a_complete_sweep() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "tracked_companies:\n  - name: Custom\n    careers_url: https://jobs.custom.example/custom\n",
    )
    .unwrap();
    let (status, unsupported) = get(&root).await;
    assert_eq!(status, 200);
    assert_eq!(unsupported["available"], false);
    assert_eq!(unsupported["companies"], serde_json::json!([]));
    assert!(unsupported["error"].as_str().unwrap().contains("Custom"));

    fs::write(root.portals(), "tracked_companies: [\n").unwrap();
    let (status, malformed) = get(&root).await;
    assert_eq!(status, 200);
    assert_eq!(malformed["available"], false);
    assert_eq!(malformed["companies"], serde_json::json!([]));
    assert!(malformed["error"].is_string());
}

#[tokio::test]
async fn providerless_entries_are_returned_as_skipped() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "tracked_companies:\n  - name: Unmatched\n  - [nested]\n",
    )
    .unwrap();
    let (status, result) = get(&root).await;
    assert_eq!(status, 200);
    assert_eq!(result["available"], true);
    assert_eq!(result["configured"], true);
    assert_eq!(result["companies"].as_array().unwrap().len(), 2);
    assert_eq!(result["companies"][0]["name"], "Unmatched");
    assert_eq!(result["companies"][0]["status"], "skipped");
    assert_eq!(result["companies"][1]["name"], "(unnamed)");
    assert_eq!(result["companies"][1]["status"], "skipped");
}
