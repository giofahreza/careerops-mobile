use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-memory-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn profile(&self) -> PathBuf {
        self.0.join("modes").join("_profile.md")
    }

    fn legacy_memory(&self) -> PathBuf {
        self.0.join(".career-ops-web").join("memory.md")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(root: &TempRoot, method: &str, body: Option<String>) -> (u16, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri("/api/memory")
        .header("host", "127.0.0.1:3000");
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            body
        }
        None => String::new(),
    };
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn ac_007_get_combines_canonical_and_legacy_memory() {
    let root = TempRoot::new();
    fs::create_dir_all(root.profile().parent().unwrap()).unwrap();
    fs::create_dir_all(root.legacy_memory().parent().unwrap()).unwrap();
    fs::write(root.profile(), b"  Profile\xff guidance.\n\n").unwrap();
    fs::write(root.legacy_memory(), "\nLegacy guidance.  \n").unwrap();

    let (status, body) = request(&root, "GET", None).await;

    assert_eq!(status, 200);
    assert_eq!(
        json_body(&body),
        json!({ "memory": "Profile� guidance.\n\nLegacy guidance." })
    );
}

#[tokio::test]
async fn ac_008_get_missing_memory_returns_empty() {
    let root = TempRoot::new();
    let (status, body) = request(&root, "GET", None).await;

    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({ "memory": "" }));
}

#[tokio::test]
async fn ac_009_post_rejects_bad_json_and_empty_facts() {
    let root = TempRoot::new();
    for bad_body in ["not-json", "null", "[]"] {
        let (status, body) = request(&root, "POST", Some(bad_body.to_owned())).await;
        assert_eq!(status, 400);
        assert_eq!(json_body(&body), json!({ "error": "bad json" }));
    }
    for empty_fact in [
        json!({}),
        json!({ "fact": null }),
        json!({ "fact": " \n\t " }),
    ] {
        let (status, body) = request(&root, "POST", Some(empty_fact.to_string())).await;
        assert_eq!(status, 400);
        assert_eq!(json_body(&body), json!({ "error": "fact required" }));
    }
    assert!(!root.profile().exists());
}

#[tokio::test]
async fn ac_010_post_creates_normalized_memory_and_dedupes() {
    let root = TempRoot::new();
    let (status, body) = request(
        &root,
        "POST",
        Some(json!({ "fact": "  prefers\t remote\n roles  " }).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({ "ok": true, "deduped": false }));

    let saved = fs::read_to_string(root.profile()).unwrap();
    assert!(saved.starts_with("# Profile customization\n"));
    assert!(saved.contains("## Notes from the web assistant\n<!-- co-web-notes:start -->\n- prefers remote roles\n<!-- co-web-notes:end -->"));

    let (status, duplicate) = request(
        &root,
        "POST",
        Some(json!({ "fact": "prefers remote roles" }).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&duplicate),
        json!({ "ok": true, "deduped": true })
    );
    assert_eq!(fs::read_to_string(root.profile()).unwrap(), saved);

    let (status, coerced) = request(
        &root,
        "POST",
        Some(json!({ "fact": { "ignored": true } }).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&coerced), json!({ "ok": true, "deduped": false }));
    assert!(
        fs::read_to_string(root.profile())
            .unwrap()
            .contains("- [object Object]\n")
    );

    let (status, capped) = request(
        &root,
        "POST",
        Some(json!({ "fact": "z".repeat(301) }).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&capped), json!({ "ok": true, "deduped": false }));
    let saved = fs::read_to_string(root.profile()).unwrap();
    assert!(saved.contains(&format!("- {}\n", "z".repeat(300))));
    assert!(!saved.contains(&format!("- {}\n", "z".repeat(301))));

    let (status, number) = request(&root, "POST", Some(r#"{"fact":1.0}"#.to_owned())).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&number), json!({ "ok": true, "deduped": false }));
    let saved = fs::read_to_string(root.profile()).unwrap();
    assert!(saved.contains("- 1\n"));

    for (number, expected) in [
        ("1e20", "100000000000000000000"),
        ("1e21", "1e+21"),
        ("1e-7", "1e-7"),
    ] {
        let (status, response) =
            request(&root, "POST", Some(format!(r#"{{"fact":{number}}}"#))).await;
        assert_eq!(status, 200);
        assert_eq!(
            json_body(&response),
            json!({ "ok": true, "deduped": false })
        );
        assert!(
            fs::read_to_string(root.profile())
                .unwrap()
                .contains(&format!("- {expected}\n"))
        );
    }

    let boundary_fact = format!("{}🙂", "x".repeat(299));
    let (status, response) = request(
        &root,
        "POST",
        Some(json!({ "fact": boundary_fact }).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&response),
        json!({ "ok": true, "deduped": false })
    );
    assert!(
        fs::read_to_string(root.profile())
            .unwrap()
            .contains(&format!("- {}�\n", "x".repeat(299)))
    );
}

#[tokio::test]
async fn ac_262_post_accepts_lone_surrogate_escapes_and_replaces_them_on_utf8_write() {
    let root = TempRoot::new();
    let body = r#"{"fact":"prefix \ud800 and \ud83d\ude00"}"#.to_owned();
    let (status, response) = request(&root, "POST", Some(body)).await;

    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&response));
    assert_eq!(
        json_body(&response),
        json!({ "ok": true, "deduped": false })
    );
    let saved = fs::read_to_string(root.profile()).unwrap();
    assert!(saved.contains("- prefix � and 😀\n"));

    let (status, response) = request(&root, "GET", None).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response), json!({ "memory": saved.trim() }));
}

#[tokio::test]
async fn ac_011_post_preserves_profile_and_appends_to_managed_block() {
    let root = TempRoot::new();
    fs::create_dir_all(root.profile().parent().unwrap()).unwrap();
    let original = concat!(
        "# Profile customization\n\n",
        "## Never claim\n- I contributed, not led.\n\n",
        "## Notes from the web assistant\n",
        "<!-- co-web-notes:start -->\n- Prefers remote roles.\n",
        "<!-- co-web-notes:end -->\n"
    );
    fs::write(root.profile(), original).unwrap();

    let (status, body) = request(
        &root,
        "POST",
        Some(json!({ "fact": "Use concise answers." }).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({ "ok": true, "deduped": false }));

    let saved = fs::read_to_string(root.profile()).unwrap();
    assert!(
        saved.starts_with("# Profile customization\n\n## Never claim\n- I contributed, not led.\n")
    );
    assert!(
        saved
            .contains("- Prefers remote roles.\n- Use concise answers.\n<!-- co-web-notes:end -->")
    );

    let (status, duplicate) = request(
        &root,
        "POST",
        Some(json!({ "fact": "Use concise answers." }).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&duplicate),
        json!({ "ok": true, "deduped": true })
    );
    assert_eq!(fs::read_to_string(root.profile()).unwrap(), saved);
}

#[tokio::test]
async fn ac_012_unreadable_profile_is_reported_without_replacement() {
    let root = TempRoot::new();
    fs::create_dir_all(root.profile()).unwrap();

    let (status, body) = request(
        &root,
        "POST",
        Some(json!({ "fact": "Do not clobber profile." }).to_string()),
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(
        json_body(&body),
        json!({ "error": "could not read or write modes/_profile.md — the fact was not saved and the file was left as it is" })
    );
    assert!(root.profile().is_dir());

    let (status, _body) = request(&root, "GET", None).await;
    assert_eq!(status, 500);
}
