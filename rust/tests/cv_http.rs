use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-cv-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(root: &TempRoot, method: Method, body: Option<String>) -> (u16, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri("/api/cv")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn get(root: &TempRoot) -> (u16, Vec<u8>) {
    request(root, Method::GET, None).await
}

async fn post(root: &TempRoot, body: &Value) -> (u16, Vec<u8>) {
    request(
        root,
        Method::POST,
        Some(serde_json::to_string(body).unwrap()),
    )
    .await
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

#[tokio::test]
async fn ac_022_get_reads_cv_and_handles_missing_or_unreadable_files() {
    let missing = TempRoot::new();
    let (status, body) = get(&missing).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"content": "", "exists": false}));

    fs::write(missing.0.join("cv.md"), b"Resume\xff text").unwrap();
    let (status, body) = get(&missing).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&body),
        json!({"content": "Resume\u{fffd} text", "exists": true})
    );

    let unreadable = TempRoot::new();
    fs::create_dir(unreadable.0.join("cv.md")).unwrap();
    let (status, body) = get(&unreadable).await;
    assert_eq!(status, 500);
    assert_eq!(json_body(&body), json!({"error": "Couldn't read cv.md."}));
}

#[tokio::test]
async fn ac_023_validates_snapshot_and_content_size() {
    let root = TempRoot::new();
    fs::write(root.0.join("cv.md"), "current CV").unwrap();

    for raw in ["{", "[]"] {
        let (status, body) = request(&root, Method::POST, Some(raw.to_owned())).await;
        assert_eq!(status, 400);
        assert_eq!(json_body(&body), json!({"error": "bad json"}));
    }
    let (status, body) = request(&root, Method::POST, Some(r#"{"content":4}"#.to_owned())).await;
    assert_eq!(status, 400);
    assert_eq!(json_body(&body), json!({"error": "content required"}));

    let (status, body) = post(
        &root,
        &json!({"content": "replacement", "expected": {"exists": true, "content": "stale CV"}}),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(
        json_body(&body),
        json!({"error": "cv.md changed somewhere else. Your text is still in this tab."})
    );
    assert_eq!(
        fs::read_to_string(root.0.join("cv.md")).unwrap(),
        "current CV"
    );

    let no_base = post(&root, &json!({"content": "replacement"})).await;
    assert_eq!(no_base.0, 409);
    assert_eq!(
        fs::read_to_string(root.0.join("cv.md")).unwrap(),
        "current CV"
    );

    let appeared = TempRoot::new();
    fs::write(appeared.0.join("cv.md"), "appeared").unwrap();
    let (status, _) = post(
        &appeared,
        &json!({"content": "replacement", "expected": {"exists": false, "content": ""}}),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(
        fs::read_to_string(appeared.0.join("cv.md")).unwrap(),
        "appeared"
    );

    let disappeared = TempRoot::new();
    let (status, _) = post(
        &disappeared,
        &json!({"content": "replacement", "expected": {"exists": true, "content": "was here"}}),
    )
    .await;
    assert_eq!(status, 409);
    assert!(!disappeared.0.join("cv.md").exists());

    let too_large = post(
        &root,
        &json!({"content": "x".repeat(200_001), "expected": {"exists": true, "content": "current CV"}}),
    )
    .await;
    assert_eq!(too_large.0, 413);
    assert_eq!(
        json_body(&too_large.1),
        json!({"error": "CV is too large (over 200KB)"})
    );
    assert_eq!(
        fs::read_to_string(root.0.join("cv.md")).unwrap(),
        "current CV"
    );

    let unreadable_with_large_content = TempRoot::new();
    fs::create_dir(unreadable_with_large_content.0.join("cv.md")).unwrap();
    let (status, body) = post(
        &unreadable_with_large_content,
        &json!({"content": "x".repeat(200_001), "expected": {"exists": false, "content": ""}}),
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(json_body(&body), json!({"error": "write failed"}));

    let exact_limit = TempRoot::new();
    let exact_content = "é".repeat(100_000);
    let (status, body) = post(
        &exact_limit,
        &json!({
            "content": exact_content,
            "expected": {"exists": false, "content": ""}
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "backedUp": false}));
    assert_eq!(
        fs::read(exact_limit.0.join("cv.md")).unwrap().len(),
        200_000
    );
}

#[tokio::test]
async fn ac_024_persists_with_optional_backup() {
    let root = TempRoot::new();
    let file = root.0.join("cv.md");
    fs::write(&file, "old CV\n").unwrap();

    let (status, body) = post(
        &root,
        &json!({
            "content": "new CV\n",
            "expected": {"exists": true, "content": "old CV\n"}
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "backedUp": true}));
    assert_eq!(fs::read_to_string(&file).unwrap(), "new CV\n");
    let backups = fs::read_dir(&root.0)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("cv.md.bak-")
        })
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read(backups[0].path()).unwrap(), b"old CV\n");

    let (status, body) = post(
        &root,
        &json!({
            "content": "autosaved\n",
            "backup": false,
            "expected": {"exists": true, "content": "new CV\n"}
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "backedUp": false}));
    assert_eq!(fs::read_to_string(&file).unwrap(), "autosaved\n");
    assert_eq!(fs::read_dir(&root.0).unwrap().count(), 2);

    let blank = TempRoot::new();
    fs::write(blank.0.join("cv.md"), " \n\t").unwrap();
    let (status, body) = post(
        &blank,
        &json!({
            "content": "saved",
            "expected": {"exists": true, "content": " \n\t"}
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "backedUp": false}));
    assert_eq!(fs::read_dir(&blank.0).unwrap().count(), 1);

    let first_save = TempRoot::new();
    let (status, body) = post(
        &first_save,
        &json!({
            "content": "first CV",
            "expected": {"exists": false, "content": ""}
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "backedUp": false}));
}

#[tokio::test]
async fn ac_025_writes_through_file_symlinks() {
    let root = TempRoot::new();
    let shared = root.0.join("shared");
    fs::create_dir(&shared).unwrap();
    let alias = root.0.join("cv.md");
    let target = shared.join("shared-cv.md");
    fs::write(&target, "original CV").unwrap();
    if !symlink(&target, &alias) {
        return;
    }

    let (status, body) = post(
        &root,
        &json!({
            "content": "updated CV",
            "expected": {"exists": true, "content": "original CV"}
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "backedUp": true}));
    assert!(
        fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "updated CV");
    let backup = shared
        .read_dir()
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("shared-cv.md.bak-")
        })
        .unwrap();
    assert_eq!(fs::read(backup.path()).unwrap(), b"original CV");

    let dangling_root = TempRoot::new();
    let dangling_alias = dangling_root.0.join("cv.md");
    let future_target = dangling_root.0.join("future-cv.md");
    if !symlink(Path::new("future-cv.md"), &dangling_alias) {
        return;
    }
    let (status, body) = post(
        &dangling_root,
        &json!({
            "content": "created through link",
            "expected": {"exists": false, "content": ""}
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok": true, "backedUp": false}));
    assert!(
        fs::symlink_metadata(&dangling_alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(future_target).unwrap(),
        "created through link"
    );
}
