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
            "career-ops-apply-preflight-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn profile(&self, value: &str) {
        let path = self.0.join("config/profile.yml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value).unwrap();
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn post(root: &TempRoot, body: &[u8]) -> (u16, Value) {
    request(root, "/api/apply/session", body).await
}

async fn close(root: &TempRoot, body: &[u8]) -> (u16, Value) {
    request(root, "/api/apply/close", body).await
}

async fn request(root: &TempRoot, path: &str, body: &[u8]) -> (u16, Value) {
    let response = app_with_data_root_and_apply_sessions(
        AccessPolicy::default(),
        root.0.clone(),
        ApplySessionManager::without_browser(),
    )
    .oneshot(
        Request::builder()
            .method("POST")
            .uri(path)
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
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn assert_error(value: &Value, message: &str) {
    assert_eq!(value["error"], message);
}

#[tokio::test]
async fn ac_339_apply_session_validates_http_urls_and_blocks_private_targets() {
    let root = TempRoot::new();
    for (body, expected) in [
        (b"{".as_slice(), "bad json"),
        (
            br#"{"url":""}"#.as_slice(),
            "A valid application URL (https://…) is required",
        ),
        (
            br#"{"url":"file:///etc/passwd"}"#.as_slice(),
            "A valid application URL (https://…) is required",
        ),
        (
            br#"{"url":"http://localhost/admin"}"#.as_slice(),
            "This application URL is not allowed",
        ),
        (
            br#"{"url":"http://10.0.0.5/internal"}"#.as_slice(),
            "This application URL is not allowed",
        ),
        (
            br#"{"url":"http://169.254.169.254/latest/meta-data/"}"#.as_slice(),
            "This application URL is not allowed",
        ),
        (
            br#"{"url":"http://[fd00::1]/"}"#.as_slice(),
            "This application URL is not allowed",
        ),
        (
            br#"{"url":"http://[fe90::1]/"}"#.as_slice(),
            "This application URL is not allowed",
        ),
        (
            br#"{"url":"http://[::ffff:7f00:1]/"}"#.as_slice(),
            "This application URL is not allowed",
        ),
        (
            br#"{"url":"http://intranet.home.arpa/"}"#.as_slice(),
            "This application URL is not allowed",
        ),
    ] {
        let (status, response) = post(&root, body).await;
        assert_eq!(status, 400, "{body:?}: {response}");
        assert_error(&response, expected);
        assert!(!response.to_string().contains("127.0.0.1"));
        assert!(!response.to_string().contains("169.254"));
    }
}

#[tokio::test]
async fn ac_339_apply_session_returns_legacy_refusals_before_browser_start() {
    let root = TempRoot::new();
    for (url, vendor, label) in [
        (
            "https://acme.wd1.myworkdayjobs.com/en-US/External/job/Role",
            "workday",
            "Workday",
        ),
        (
            "https://tenant.myworkdaysite.com/site",
            "workday",
            "Workday",
        ),
        ("https://careers-acme.icims.com/jobs/1", "icims", "iCIMS"),
        ("https://acme.ultipro.com/jobs/1", "ultipro", "UKG"),
        ("https://acme.ultipro.ca/jobs/1", "ultipro", "UKG"),
    ] {
        let request = serde_json::json!({"url": url, "n": 12}).to_string();
        let (status, response) = post(&root, request.as_bytes()).await;
        assert_eq!(status, 200, "{url}: {response}");
        assert_eq!(response["unsupported"], true);
        assert_eq!(response["vendor"], vendor);
        assert_eq!(response["label"], label);
        assert_eq!(response["postingUrl"], url);
        assert_eq!(response["checklistHref"], "/pipeline/12/apply");
        assert_eq!(
            response["message"],
            format!(
                "This posting is on {label}. Career-ops cannot fill Workday, iCIMS, or UKG forms in the app, so no browser was opened."
            )
        );
    }

    let (status, response) = post(
        &root,
        br#"{"url":"https://acme.wd1.myworkdayjobs.com/role","n":12.0}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(response["checklistHref"], "/pipeline/12/apply");

    let (status, response) = post(
        &root,
        br#"{"url":"https://acme.wd1.myworkdayjobs.com/role","n":"12/../etc"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert!(response.get("checklistHref").is_none());
}

#[tokio::test]
async fn ac_339_apply_session_honors_handoff_hosts_and_numeric_checklist_ids() {
    let root = TempRoot::new();
    root.profile(
        "apply:\n  handoff_hosts: [\" Gupy.io \", \".linkedin.com\", \"https://apply.workable.com/x\", 42, \"localhost\", \"a b.com\"]\n",
    );
    let (status, response) = post(
        &root,
        br#"{"url":"https://acme.gupy.io/jobs/123","n":" 12 "}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(response["vendor"], "handoff");
    assert_eq!(response["label"], "gupy.io");
    assert_eq!(response["postingUrl"], "https://acme.gupy.io/jobs/123");
    assert_eq!(response["checklistHref"], "/pipeline/12/apply");
    assert_eq!(
        response["message"],
        "This posting is on gupy.io, which you listed in apply.handoff_hosts (config/profile.yml) as a site you sign in to yourself. Career-ops does not drive it in the app, so no browser was opened."
    );

    for (url, label) in [
        ("https://www.linkedin.com/jobs/view/123", "linkedin.com"),
        ("https://apply.workable.com/acme/role", "apply.workable.com"),
    ] {
        let request = serde_json::json!({"url": url}).to_string();
        let (status, response) = post(&root, request.as_bytes()).await;
        assert_eq!(status, 200, "{url}: {response}");
        assert_eq!(response["vendor"], "handoff");
        assert_eq!(response["label"], label);
    }

    for url in [
        "https://notgupy.io/jobs/123",
        "https://gupy.io.evil.example/jobs/123",
        "https://jobs.lever.co/acme/role",
        "https://boards.greenhouse.io/acme/jobs/123",
        "https://jobs.ashbyhq.com/acme/role",
    ] {
        let request = serde_json::json!({"url": url, "n": "12/../etc"}).to_string();
        let (status, response) = post(&root, request.as_bytes()).await;
        assert_eq!(status, 501, "{url}: {response}");
        assert_error(
            &response,
            "application browser sessions are not available in this Rust build",
        );
        assert!(response.get("checklistHref").is_none());
    }
}

#[tokio::test]
async fn ac_339_apply_session_reports_broken_handoff_profile() {
    let root = TempRoot::new();
    root.profile("apply:\n  handoff_hosts: [\"gupy.io\"\n");
    let (status, response) = post(
        &root,
        br#"{"url":"https://acme.wd1.myworkdayjobs.com/role"}"#,
    )
    .await;
    assert_eq!(status, 500);
    let expected_prefix = format!("{}: ", root.0.join("config/profile.yml").display());
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .starts_with(&expected_prefix)
    );
}

#[tokio::test]
async fn ac_339_public_literal_reaches_the_unavailable_browser_boundary() {
    let root = TempRoot::new();
    let (status, response) =
        post(&root, br#"{"url":"https://93.184.216.34/jobs/1","n":12.0}"#).await;
    assert_eq!(status, 501);
    assert_error(
        &response,
        "application browser sessions are not available in this Rust build",
    );
}

#[tokio::test]
async fn ac_340_apply_close_is_idempotent_for_missing_and_unknown_sessions() {
    let root = TempRoot::new();
    for body in [
        br#"{}"#.as_slice(),
        br#"{"sessionId":"expired"}"#.as_slice(),
    ] {
        let (status, response) = close(&root, body).await;
        assert_eq!(status, 200);
        assert_eq!(response, serde_json::json!({"ok": true}));
    }
}

#[tokio::test]
async fn ac_340_apply_close_rejects_non_object_json() {
    let root = TempRoot::new();
    for body in [b"{".as_slice(), b"null".as_slice(), b"[]".as_slice()] {
        let (status, response) = close(&root, body).await;
        assert_eq!(status, 400);
        assert_eq!(response, serde_json::json!({"ok": false}));
    }
}
