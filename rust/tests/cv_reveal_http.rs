use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-cv-reveal-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("output")).unwrap();
        fs::create_dir_all(path.join("data")).unwrap();
        fs::write(path.join("data/pdf-index.tsv"), "").unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(root: &TempRoot, uri: &str) -> (u16, axum::http::HeaderMap, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, body)
}

#[tokio::test]
async fn ac_136_reveal_uses_shared_selectors_and_ignores_client_paths() {
    let root = TempRoot::new();
    let (status, headers, body) = request(
        &root,
        "/api/cv-reveal?file=%2Fetc%2Fpasswd&path=%2Ftmp%2Fcv.pdf",
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body, b"company required");
    assert_eq!(headers["cache-control"], "no-store");

    let (status, headers, body) = request(
        &root,
        "/api/cv-reveal?n=bad&company=Acme&file=%2Fetc%2Fpasswd",
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body, b"invalid report number");
    assert_eq!(headers["cache-control"], "no-store");
}

#[tokio::test]
async fn ac_138_errors_are_no_store() {
    let root = TempRoot::new();
    let (status, headers, body) = request(&root, "/api/cv-reveal?company=Unknown").await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        b"No tailored CV file for this offer. On the report, choose Generate tailored CV."
    );
    assert_eq!(headers["cache-control"], "no-store");
}
