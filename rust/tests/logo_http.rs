use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::to_bytes, http::Request};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("career-ops-logo-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn cache(&self) -> PathBuf {
        self.0.join(".career-ops-web/logo-cache")
    }

    fn app(&self) -> axum::Router {
        app_with_data_root(AccessPolicy::default(), self.0.clone())
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn get(root: &Root, uri: &str) -> (u16, Vec<u8>, axum::http::HeaderMap) {
    let response = root
        .app()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body, headers)
}

fn write_cache(root: &Root, name: &str, bytes: &[u8]) {
    fs::create_dir_all(root.cache()).unwrap();
    fs::write(root.cache().join(format!("{name}.png")), bytes).unwrap();
}

#[tokio::test]
async fn ac_163_validates_selectors_and_serves_cached_results() {
    let root = Root::new();
    let icon = vec![7; 519];
    write_cache(&root, "example.com", &icon);
    write_cache(&root, "none.example", &[]);
    write_cache(&root, "co_v6_notion_31f61ed3e6", &icon);

    let (status, body, headers) = get(&root, "/api/logo?domain=EXAMPLE.COM&company=!!!").await;
    assert_eq!(status, 200);
    assert_eq!(body, icon);
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(headers["cache-control"], "public, max-age=604800");

    let (status, body, _) = get(&root, "/api/logo?domain=none.example").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"no logo");

    let (status, body, headers) = get(&root, "/api/logo?company=Notion").await;
    assert_eq!(status, 200);
    assert_eq!(body, vec![7; 519]);
    assert_eq!(headers["content-type"], "image/png");

    let (status, body, _) = get(&root, "/api/logo?domain=bad..example.com").await;
    assert_eq!(status, 400);
    assert_eq!(body, b"bad domain");
    let (status, body, _) = get(&root, "/api/logo?company=!!!").await;
    assert_eq!(status, 400);
    assert_eq!(body, b"bad company");
    let (status, body, _) = get(
        &root,
        "/api/logo?company=%E6%97%A5%E6%9C%AC%E9%9B%BB%E7%94%A3",
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(body, b"no logo");
    assert_eq!(fs::read_dir(root.cache()).unwrap().count(), 3);
    let (status, body, _) = get(&root, "/api/logo").await;
    assert_eq!(status, 400);
    assert_eq!(body, b"need domain or company");
}
