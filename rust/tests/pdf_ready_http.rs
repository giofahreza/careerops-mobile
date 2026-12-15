use std::{
    ffi::OsString,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
static TEST_LOCK: Mutex<()> = Mutex::const_new(());

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-pdf-ready-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("data")).unwrap();
        Self(path)
    }

    fn tracker(&self) -> PathBuf {
        self.0.join("data/applications.md")
    }

    fn lock(&self) -> PathBuf {
        self.0.join("career-ops-merge-tracker-pdf-ready.lock")
    }

    fn write_tracker(&self, content: &str) {
        fs::write(self.tracker(), content).unwrap();
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct EnvRestore {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvRestore {
    fn set(key: &'static str, value: &std::ffi::OsStr) -> Self {
        let previous = std::env::var_os(key);
        // Every test holds TEST_LOCK while changing process environment.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        // Paired with set(): the integration tests serialize environment access.
        unsafe {
            if let Some(value) = &self.previous {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

fn lock_env(root: &TempRoot) -> EnvRestore {
    EnvRestore::set("CAREER_OPS_TRACKER_LOCK", root.lock().as_os_str())
}

async fn post(root: &TempRoot, body: &str) -> (u16, Value, axum::http::HeaderMap) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/pdf-ready")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        headers,
    )
}

fn canonical_tracker(pdf: &str) -> String {
    format!(
        "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n| 8 | 2026-06-01 | Acme | Backend Engineer | 4.2/5 | Evaluated | {pdf} | [9](../reports/009-acme.md) | untouched |\n"
    )
}

fn install_aliases(root: &TempRoot, with_pdf: bool) {
    let pdf = if with_pdf {
        r#", "ready file": "pdf""#
    } else {
        ""
    };
    fs::write(
        root.0.join("tracker-aliases.json"),
        format!(
            r#"{{"application":"num","employer":"company","position":"role","fit":"score","stage":"status"{pdf},"evaluation":"report","details":"notes"}}"#
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn ac_192_validates_report_selectors_without_writing() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let _lock = lock_env(&root);
    root.write_tracker(&canonical_tracker("❌"));
    let original = fs::read(root.tracker()).unwrap();

    for (body, expected) in [
        ("not json", "bad json"),
        ("null", "bad json"),
        (r#"{"report":{}}"#, "report must be a report number"),
        (r#"{"report":1.5}"#, "report must be a report number"),
        (r#"{"report":"9x"}"#, "report must be a report number"),
    ] {
        let (status, response, _) = post(&root, body).await;
        assert_eq!(status, 400);
        assert_eq!(response["error"], expected);
        assert_eq!(fs::read(root.tracker()).unwrap(), original);
    }
}

#[tokio::test]
async fn ac_193_marks_the_row_linked_to_the_report_number() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let _lock = lock_env(&root);
    install_aliases(&root, true);
    let original = concat!(
        "| Application | Employer | Position | Fit | Stage | Ready file | Evaluation | Details |\r\n",
        "|---|---|---|---|---|---|---|---|\r\n",
        "|8| Acme|Backend Engineer | 4.2/5 | Evaluated| ❌ | [8](../reports/009-acme.md) | untouched|\r\n",
        "| 9 | Globex | Platform Engineer | 4.0/5 | Evaluated | ❌ | [10](../reports/010-globex.md) | also untouched |\r\n",
    );
    root.write_tracker(original);

    let (status, response, _) = post(&root, r#"{"report":"009"}"#).await;

    assert_eq!(status, 200, "{response}");
    assert_eq!(
        response,
        json!({
            "changed": true,
            "num": 8,
            "company": "Acme",
            "role": "Backend Engineer",
            "reportNum": 9,
            "tracker": root.tracker().display().to_string(),
        })
    );
    assert_eq!(
        fs::read_to_string(root.tracker()).unwrap(),
        original.replace(
            "|8| Acme|Backend Engineer | 4.2/5 | Evaluated| ❌ | [8](../reports/009-acme.md) | untouched|\r\n",
            "| 8 | Acme | Backend Engineer | 4.2/5 | Evaluated | ✅ | [8](../reports/009-acme.md) | untouched |\r\n",
        )
    );
}

#[tokio::test]
async fn ac_193_external_report_targets_do_not_claim_the_numeric_link_label() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let _lock = lock_env(&root);
    root.write_tracker(&canonical_tracker("❌").replace(
        "[9](../reports/009-acme.md) | untouched",
        "[9](https://example.com/reports/009-acme.md) | [8](../reports/008-acme.md)",
    ));
    let original = fs::read(root.tracker()).unwrap();

    let (status, response, _) = post(&root, r#"{"report":9}"#).await;

    assert_eq!(status, 404);
    assert_eq!(response["code"], "not-found");
    assert_eq!(fs::read(root.tracker()).unwrap(), original);
}

#[tokio::test]
async fn ac_194_already_ready_is_an_idempotent_noop() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let _lock = lock_env(&root);
    let original = canonical_tracker("✅");
    root.write_tracker(&original);

    let (status, response, _) = post(&root, r#"{"report":9}"#).await;

    assert_eq!(status, 200, "{response}");
    assert_eq!(response["changed"], false);
    assert_eq!(response["num"], 8);
    assert_eq!(response["reportNum"], 9);
    assert_eq!(fs::read_to_string(root.tracker()).unwrap(), original);
}

#[tokio::test]
async fn ac_195_maps_missing_ambiguous_and_missing_column_cases() {
    let _guard = TEST_LOCK.lock().await;

    let missing = TempRoot::new();
    let _lock = lock_env(&missing);
    let (status, response, _) = post(&missing, r#"{"report":9}"#).await;
    assert_eq!(status, 404);
    assert_eq!(response["code"], "no-tracker");
    drop(_lock);

    let not_found = TempRoot::new();
    let _lock = lock_env(&not_found);
    not_found.write_tracker(&canonical_tracker("❌"));
    let (status, response, _) = post(&not_found, r#"{"report":99}"#).await;
    assert_eq!(status, 404);
    assert_eq!(response["code"], "not-found");
    drop(_lock);

    let ambiguous = TempRoot::new();
    let _lock = lock_env(&ambiguous);
    ambiguous.write_tracker(&format!(
        "{}| 9 | 2026-06-02 | Beta | Analyst | 4/5 | Evaluated | ❌ | [9](../reports/009-beta.md) | keep |\n",
        canonical_tracker("❌")
    ));
    let (status, response, _) = post(&ambiguous, r#"{"report":9}"#).await;
    assert_eq!(status, 409);
    assert_eq!(response["code"], "ambiguous");
    drop(_lock);

    let no_column = TempRoot::new();
    let _lock = lock_env(&no_column);
    install_aliases(&no_column, false);
    no_column.write_tracker(
        "| Application | Employer | Position | Fit | Stage | Evaluation | Details |\n\
         |---|---|---|---|---|---|---|\n\
         | 8 | Acme | Backend Engineer | 4.2/5 | Evaluated | [9](../reports/009-acme.md) | notes |\n",
    );
    let (status, response, _) = post(&no_column, r#"{"report":9}"#).await;
    assert_eq!(status, 400);
    assert_eq!(response["code"], "no-pdf-column");
}

#[tokio::test]
async fn ac_196_lock_timeout_is_retryable_and_does_not_write() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let _lock = lock_env(&root);
    let _timeout = EnvRestore::set(
        "CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS",
        std::ffi::OsStr::new("50"),
    );
    root.write_tracker(&canonical_tracker("❌"));
    let original = fs::read(root.tracker()).unwrap();
    fs::create_dir(root.lock()).unwrap();
    fs::write(
        root.lock().join("owner.json"),
        json!({
            "pid": std::process::id(),
            "token": "test-live-owner",
            "tracker": root.tracker(),
        })
        .to_string(),
    )
    .unwrap();

    let (status, response, headers) = post(&root, r#"{"report":9}"#).await;

    assert_eq!(status, 503);
    assert_eq!(response["code"], "lock-timeout");
    assert!(headers.get("retry-after").is_none());
    assert_eq!(fs::read(root.tracker()).unwrap(), original);
}

#[tokio::test]
async fn ac_196_lock_io_failure_is_a_server_error_and_does_not_write() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    root.write_tracker(&canonical_tracker("❌"));
    let original = fs::read(root.tracker()).unwrap();

    let blocker = root.0.join("not-a-directory");
    fs::write(&blocker, "lock parent blocker").unwrap();
    let lock_path = blocker.join("career-ops-merge-tracker-pdf-ready.lock");
    let _lock = EnvRestore::set("CAREER_OPS_TRACKER_LOCK", lock_path.as_os_str());

    let (status, response, _) = post(&root, r#"{"report":9}"#).await;

    assert_eq!(status, 500);
    assert_eq!(response["code"], "lock-error");
    assert_eq!(fs::read(root.tracker()).unwrap(), original);
}
