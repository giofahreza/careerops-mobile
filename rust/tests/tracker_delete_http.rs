use std::{
    ffi::OsString,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::to_bytes,
    http::{Method, Request},
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
static TEST_LOCK: Mutex<()> = Mutex::const_new(());

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "career-ops-tracker-delete-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn tracker(&self) -> PathBuf {
        self.0.join("data/applications.md")
    }

    async fn post(&self, body: Value) -> (u16, Value) {
        self.send(body.to_string()).await
    }

    async fn send(&self, body: String) -> (u16, Value) {
        let response = app_with_data_root(AccessPolicy::default(), self.0.clone())
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/tracker/delete")
                    .header("host", "127.0.0.1:3000")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
}

impl Drop for Root {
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
        // All tests in this integration binary hold TEST_LOCK before changing
        // process environment, so no other test thread reads it concurrently.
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

fn write_index_and_sidecars(path: &std::path::Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = path.as_os_str().to_os_string();
        file.push(suffix);
        fs::write(PathBuf::from(file), b"derived cache fixture").unwrap();
    }
}

fn assert_index_and_sidecars_exist(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = path.as_os_str().to_os_string();
        file.push(suffix);
        assert!(PathBuf::from(file).exists());
    }
}

fn assert_index_and_sidecars_removed(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = path.as_os_str().to_os_string();
        file.push(suffix);
        assert!(!PathBuf::from(file).exists());
    }
}

fn canonical_header() -> &'static str {
    "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|------|---------|------|-------|--------|-----|--------|-------|\n"
}

#[tokio::test]
async fn ac_174_validates_delete_requests() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();

    let (status, body) = root.send("not json".to_owned()).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "bad json");

    let (status, body) = root.post(json!({"n":"4x"})).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "a numeric application number is required");

    let (status, body) = root.post(json!({"n": {"value": 4}})).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "a numeric application number is required");
}

#[tokio::test]
async fn ac_175_dry_run_previews_duplicate_rows_without_writing() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    fs::write(
        root.tracker(),
        format!(
            "{}| 4 | 2026-10-01 | Acme | Engineer | 4/5 | Applied | ❌ | [4](../reports/004-acme-(emea).md) | first |\n| 4 | 2026-10-02 | Acme | Engineer II | 3/5 | Evaluated | ❌ | reports/004-other.md | duplicate |\n",
            canonical_header()
        ),
    )
    .unwrap();
    let original = fs::read(root.tracker()).unwrap();

    let (status, body) = root.post(json!({"n":"4","dryRun":"preview"})).await;

    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({
            "ok": true,
            "dryRun": true,
            "orphanReport": "reports/004-acme-(emea).md"
        })
    );
    assert_eq!(fs::read(root.tracker()).unwrap(), original);
    assert!(!root.0.join("data/applications.md.bak").exists());
}

#[tokio::test]
async fn ac_176_delete_backs_up_and_preserves_unrelated_content() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    let original = format!(
        "{}Introductory note.\n| 1 | 2026-09-01 | Other Co | Analyst | 4/5 | Applied | ✅ | reports/001.md | keep |\n| 42 | 2026-09-02 | Beta | Data Analyst | 3/5 | Interview | ✅ | [42](reports/042-beta-(emea).md) | remove |\n| 42 | 2026-09-03 | Beta | Data Analyst II | 2/5 | Rejected | ✅ | reports/other-042.md | duplicate |\n\nTail prose.\n",
        canonical_header()
    );
    fs::write(root.tracker(), &original).unwrap();

    let (status, body) = root.post(json!({"n":42,"dryRun":false})).await;

    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({
            "ok": true,
            "dryRun": false,
            "orphanReport": "reports/042-beta-(emea).md"
        })
    );
    let updated = fs::read_to_string(root.tracker()).unwrap();
    assert!(updated.contains("Introductory note.\n"));
    assert!(updated.contains("| 1 | 2026-09-01 | Other Co | Analyst |"));
    assert!(updated.contains("Tail prose.\n"));
    assert!(!updated.contains("| 42 |"));
    assert_eq!(
        fs::read_to_string(root.0.join("data/applications.md.bak")).unwrap(),
        original
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_176_symlinked_tracker_keeps_link_and_places_backup_beside_target() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    let target = root.0.join("archive/applications.md");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let original = format!(
        "{}| 42 | 2026-09-02 | Beta | Analyst | 3/5 | Interview | ✅ | reports/042-beta.md | remove |\n",
        canonical_header()
    );
    fs::write(&target, &original).unwrap();
    std::os::unix::fs::symlink(&target, root.tracker()).unwrap();

    let (status, body) = root.post(json!({"n":42})).await;

    assert_eq!(status, 200);
    assert_eq!(body["orphanReport"], "reports/042-beta.md");
    assert!(
        fs::symlink_metadata(root.tracker())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(target.with_file_name("applications.md.bak")).unwrap(),
        original
    );
    assert!(!fs::read_to_string(target).unwrap().contains("| 42 |"));
}

#[tokio::test]
async fn ac_176_backup_failure_does_not_remove_the_row() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    fs::write(
        root.tracker(),
        format!(
            "{}| 42 | 2026-09-02 | Beta | Analyst | 3/5 | Interview | ✅ | reports/042-beta.md | keep |\n",
            canonical_header()
        ),
    )
    .unwrap();
    fs::create_dir(root.0.join("data/applications.md.bak")).unwrap();
    let original = fs::read(root.tracker()).unwrap();

    let (status, body) = root.post(json!({"n":42})).await;

    assert_eq!(status, 400);
    assert!(body["error"].as_str().is_some());
    assert_eq!(fs::read(root.tracker()).unwrap(), original);
}

#[tokio::test]
async fn ac_177_uses_custom_header_columns_for_number_and_report() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    fs::write(
        root.0.join("tracker-aliases.json"),
        r#"{"company":"company","application #":"num","role":"role","score":"score","status":"status","report":"report"}"#,
    )
    .unwrap();
    fs::write(
        root.tracker(),
        "| Company | Application # | Role | Score | Status | PDF | Notes | Report |\n|---|---|---|---|---|---|---|---|\n| Acme | 9 | Engineer | 4/5 | Applied | ❌ | keep | [9](../reports/009-acme.md) |\n| Other | 10 | Analyst | 3/5 | Applied | ❌ | keep | reports/010-other.md |\n",
    )
    .unwrap();

    let (status, body) = root.post(json!({"n":9,"dryRun":true})).await;

    assert_eq!(status, 200);
    assert_eq!(body["orphanReport"], "reports/009-acme.md");
}

#[tokio::test]
async fn ac_177_real_delete_invalidates_the_default_derived_index_and_sidecars() {
    let _guard = TEST_LOCK.lock().await;
    let _db_override = EnvRestore::set("CAREER_OPS_TRACKER_DB", std::ffi::OsStr::new(""));
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    fs::write(
        root.tracker(),
        format!(
            "{}| 42 | 2026-09-02 | Beta | Analyst | 3/5 | Interview | ✅ | reports/042-beta.md | keep |\n",
            canonical_header()
        ),
    )
    .unwrap();
    let index = root.0.join("data/applications.db");
    write_index_and_sidecars(&index);

    let (status, body) = root.post(json!({"n":42})).await;

    assert_eq!(status, 200, "{body}");
    assert_index_and_sidecars_removed(&index);
}

#[tokio::test]
async fn ac_177_dry_run_preserves_the_derived_index_and_sidecars() {
    let _guard = TEST_LOCK.lock().await;
    let _db_override = EnvRestore::set("CAREER_OPS_TRACKER_DB", std::ffi::OsStr::new(""));
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    fs::write(
        root.tracker(),
        format!(
            "{}| 42 | 2026-09-02 | Beta | Analyst | 3/5 | Interview | ✅ | reports/042-beta.md | keep |\n",
            canonical_header()
        ),
    )
    .unwrap();
    let index = root.0.join("data/applications.db");
    write_index_and_sidecars(&index);

    let (status, body) = root.post(json!({"n":42,"dryRun":true})).await;

    assert_eq!(status, 200, "{body}");
    assert_index_and_sidecars_exist(&index);
}

#[tokio::test]
async fn ac_177_relative_db_override_resolves_from_the_code_root() {
    let _guard = TEST_LOCK.lock().await;
    let override_value = std::ffi::OsStr::new("cache/custom-index.db");
    let _db_override = EnvRestore::set("CAREER_OPS_TRACKER_DB", override_value);
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    fs::write(
        root.tracker(),
        format!(
            "{}| 42 | 2026-09-02 | Beta | Analyst | 3/5 | Interview | ✅ | reports/042-beta.md | keep |\n",
            canonical_header()
        ),
    )
    .unwrap();
    let index = root.0.join("cache/custom-index.db");
    let default_index = root.0.join("data/applications.db");
    write_index_and_sidecars(&index);
    write_index_and_sidecars(&default_index);

    let (status, body) = root.post(json!({"n":42})).await;

    assert_eq!(status, 200, "{body}");
    assert_index_and_sidecars_removed(&index);
    assert_index_and_sidecars_exist(&default_index);
}

#[tokio::test]
async fn ac_177_db_override_that_names_the_tracker_is_rejected_without_unlinking_it() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    fs::write(
        root.tracker(),
        format!(
            "{}| 42 | 2026-09-02 | Beta | Analyst | 3/5 | Interview | ✅ | reports/042-beta.md | keep |\n",
            canonical_header()
        ),
    )
    .unwrap();
    let tracker = root.tracker();
    let _db_override = EnvRestore::set("CAREER_OPS_TRACKER_DB", tracker.as_os_str());

    let (status, body) = root.post(json!({"n":42})).await;

    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        format!(
            "Error: DB path must differ from the markdown path ({}).",
            tracker.display()
        )
    );
    let updated = fs::read_to_string(&tracker).unwrap();
    assert!(!updated.contains("| 42 |"));
}

#[tokio::test]
async fn ac_177_real_delete_waits_for_the_shared_tracker_lock() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    let original = format!(
        "{}| 42 | 2026-09-02 | Beta | Analyst | 3/5 | Interview | ✅ | reports/042-beta.md | keep |\n",
        canonical_header()
    );
    fs::write(root.tracker(), &original).unwrap();

    let lock = root.0.join("career-ops-merge-tracker-delete.lock");
    fs::create_dir(&lock).unwrap();
    let prior_lock = std::env::var_os("CAREER_OPS_TRACKER_LOCK");
    let prior_timeout = std::env::var_os("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS");
    let prior_child_timeout = std::env::var_os("CAREER_OPS_CHILD_TIMEOUT_MS");
    unsafe {
        std::env::set_var("CAREER_OPS_TRACKER_LOCK", &lock);
        std::env::set_var("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS", "1");
        std::env::set_var("CAREER_OPS_CHILD_TIMEOUT_MS", "1");
    }

    let (status, body) = root.post(json!({"n":42})).await;

    unsafe {
        match prior_lock {
            Some(value) => std::env::set_var("CAREER_OPS_TRACKER_LOCK", value),
            None => std::env::remove_var("CAREER_OPS_TRACKER_LOCK"),
        }
        match prior_timeout {
            Some(value) => std::env::set_var("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS", value),
            None => std::env::remove_var("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS"),
        }
        match prior_child_timeout {
            Some(value) => std::env::set_var("CAREER_OPS_CHILD_TIMEOUT_MS", value),
            None => std::env::remove_var("CAREER_OPS_CHILD_TIMEOUT_MS"),
        }
    }
    fs::remove_dir_all(&lock).unwrap();

    assert_eq!(status, 400);
    assert!(body["error"].as_str().unwrap().contains("timed out"));
    assert_eq!(fs::read(root.tracker()).unwrap(), original.as_bytes());
    assert!(!root.0.join("data/applications.md.bak").exists());
}

#[tokio::test]
async fn ac_175_missing_tracker_and_row_keep_legacy_statuses() {
    let _guard = TEST_LOCK.lock().await;
    let root = Root::new();

    let (status, body) = root.post(json!({"n":42,"dryRun":true})).await;
    assert_eq!(status, 400);
    assert!(body["error"].as_str().unwrap().contains("not found"));

    fs::create_dir_all(root.tracker().parent().unwrap()).unwrap();
    fs::write(root.tracker(), canonical_header()).unwrap();
    let (status, body) = root.post(json!({"n":42,"dryRun":true})).await;
    assert_eq!(status, 404);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("No application numbered 42")
    );
    assert!(!root.0.join("data/applications.md.bak").exists());
}
