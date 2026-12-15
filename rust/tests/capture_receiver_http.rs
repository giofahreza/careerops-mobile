use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request},
};
use career_ops_server::capture::{capture_receiver_app, ensure_capture_token};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "career-ops-capture-receiver-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn app(&self, token: &str) -> Router {
        capture_receiver_app(self.0.clone(), token.to_owned(), false)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(
    app: Router,
    method: Method,
    path: &str,
    body: Option<String>,
    token: Option<&str>,
    origin: Option<&str>,
) -> (u16, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:7788")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("x-capture-token", token);
    }
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    let response = app
        .oneshot(
            builder
                .body(body.map_or_else(Body::empty, Body::from))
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
    (status, headers, body)
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn ac_118_receiver_enforces_token_cors_and_body_limit() {
    let root = Root::new();
    let token = ensure_capture_token(&root.0).unwrap();
    assert_eq!(token.len(), 48);
    assert_eq!(ensure_capture_token(&root.0).unwrap(), token);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(root.0.join("data/.capture-token"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let app = root.app(&token);
    let (status, _, body) = request(app.clone(), Method::GET, "/health", None, None, None).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({"ok":true,"version":"1.0.0"}));

    let (status, headers, _) = request(
        app.clone(),
        Method::OPTIONS,
        "/extension/any/path",
        None,
        None,
        Some("chrome-extension://abc123"),
    )
    .await;
    assert_eq!(status, 204);
    assert_eq!(
        headers["access-control-allow-origin"],
        "chrome-extension://abc123"
    );
    assert_eq!(
        headers["access-control-allow-methods"],
        "POST, GET, OPTIONS"
    );
    assert_eq!(
        headers["access-control-allow-headers"],
        "Content-Type, X-Capture-Token"
    );
    assert_eq!(headers["access-control-max-age"], "600");

    let (status, headers, _) = request(
        app.clone(),
        Method::OPTIONS,
        "/capture",
        None,
        None,
        Some("https://attacker.example"),
    )
    .await;
    assert_eq!(status, 204);
    assert!(headers.get("access-control-allow-origin").is_none());

    let capture = json!({"url":"https://example.test/jobs/1", "commit":false});
    let (status, _, body) = request(
        app.clone(),
        Method::POST,
        "/capture",
        Some(capture.to_string()),
        None,
        None,
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(
        json_body(&body)["error"],
        "missing or invalid capture token"
    );
    assert!(!root.0.join("data/pipeline.md").exists());

    let (status, _, body) = request(
        app.clone(),
        Method::POST,
        "/capture",
        Some(capture.to_string()),
        Some(&token),
        Some("chrome-extension://abc123"),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(json_body(&body)["ok"], true);

    let huge = json!({
        "url":"https://example.test/jobs/2",
        "text":"x".repeat(2 * 1024 * 1024 + 1),
        "commit":false
    })
    .to_string();
    let (status, _, body) = request(
        app.clone(),
        Method::POST,
        "/capture",
        Some(huge),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 413, "{}", String::from_utf8_lossy(&body));

    let (status, _, body) = request(app, Method::POST, "/unknown", None, None, None).await;
    assert_eq!(status, 404);
    assert_eq!(json_body(&body)["error"], "not found");
}

#[tokio::test]
async fn ac_119_commits_only_capture_files_and_push_is_opt_in() {
    let root = Root::new();
    init_git(&root.0);
    fs::create_dir_all(root.0.join("data")).unwrap();
    fs::write(
        root.0.join("data/pipeline.md"),
        "# Pipeline\n\n## Pending\n\n## Processed\n",
    )
    .unwrap();
    git(&root.0, &["add", "--", "data/pipeline.md"]);
    git(&root.0, &["commit", "-qm", "initial"]);
    fs::write(root.0.join("data/applications.md"), "user edit\n").unwrap();
    let token = ensure_capture_token(&root.0).unwrap();
    let app = root.app(&token);

    let (status, _, body) = request(
        app.clone(),
        Method::POST,
        "/capture",
        Some(json!({"url":"https://example.test/jobs/commit", "text":"Job description", "title":"Engineer at Example"}).to_string()),
        Some(&token),
        None,
    )
    .await;
    let response = json_body(&body);
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["committed"], true);
    assert_eq!(response["pushed"], false);
    assert_eq!(response["gitReason"], "push-skipped");
    let changed = git(&root.0, &["show", "--name-only", "--format=", "HEAD"]);
    let names = changed
        .lines()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&"data/pipeline.md"));
    assert!(names.iter().any(|name| name.starts_with("jds/")));
    assert!(git(&root.0, &["status", "--porcelain"]).contains("data/applications.md"));
    assert_eq!(
        fs::read_to_string(root.0.join("data/applications.md")).unwrap(),
        "user edit\n"
    );

    let head_before = git(&root.0, &["rev-parse", "HEAD"]);
    let (status, _, body) = request(
        app.clone(),
        Method::POST,
        "/capture",
        Some(json!({"url":"https://example.test/jobs/commit"}).to_string()),
        Some(&token),
        None,
    )
    .await;
    let duplicate = json_body(&body);
    assert_eq!(status, 200, "{duplicate}");
    assert_eq!(duplicate["duplicate"], true);
    assert_eq!(duplicate["committed"], false);
    assert_eq!(git(&root.0, &["rev-parse", "HEAD"]), head_before);

    let (status, _, body) = request(
        app,
        Method::POST,
        "/capture",
        Some(json!({"url":"https://example.test/jobs/push", "push":true}).to_string()),
        Some(&token),
        None,
    )
    .await;
    let pushed = json_body(&body);
    assert_eq!(status, 200, "{pushed}");
    assert_eq!(pushed["committed"], true);
    assert_eq!(pushed["pushed"], false);
    assert!(
        pushed["gitReason"]
            .as_str()
            .unwrap()
            .starts_with("push-failed:")
    );
}

fn init_git(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "Capture Test"]);
    git(root, &["config", "commit.gpgsign", "false"]);
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}
