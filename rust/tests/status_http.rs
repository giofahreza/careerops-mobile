use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
static TEST_LOCK: std::sync::LazyLock<Mutex<()>> = std::sync::LazyLock::new(|| Mutex::new(()));

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-status-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("data")).unwrap();
        fs::write(
            path.join("data/applications.md"),
            "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n| 1 | 2026-01-01 | Acme | Engineer | 4/5 | Evaluated | - | [1](../reports/001-acme.md) | untouched |\n",
        )
        .unwrap();
        Self(path)
    }

    fn tracker(&self) -> PathBuf {
        self.0.join("data/applications.md")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn post(root: &TempRoot, body: &[u8]) -> (u16, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/status")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

fn error(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn file_bytes(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap()
}

#[tokio::test]
async fn ac_111_status_request_validation_rejects_without_writing() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let tracker = root.tracker();
    let original = file_bytes(&tracker);

    for (body, message) in [
        (b"{".as_slice(), "bad json"),
        (br#"{"n":"1"}"#.as_slice(), "n and status required"),
        (
            br#"{"n":"no","status":"Applied"}"#.as_slice(),
            "n must be a tracker row number",
        ),
        (
            br#"{"n":"1","status":"Invented"}"#.as_slice(),
            "not a canonical status: Invented",
        ),
        (
            br#"{"n":"1","status":"bad|status"}"#.as_slice(),
            "invalid status (table-breaking characters)",
        ),
    ] {
        let (status, body) = post(&root, body).await;
        assert_eq!(status, 400);
        assert_eq!(error(&body)["error"], message);
        assert_eq!(file_bytes(&tracker), original);
    }
    assert!(!root.0.join("data/status-log.tsv").exists());
}

#[tokio::test]
async fn ac_112_updates_only_selected_status_and_appends_transition() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let tracker = root.tracker();
    let original = fs::read_to_string(&tracker).unwrap();
    let request = br#"{"n":"1","status":"responded"}"#;
    let (status, body) = post(&root, request).await;
    assert_eq!(status, 200);
    let response = error(&body);
    assert_eq!(response["ok"], true);
    assert_eq!(response["status"], "Responded");
    assert_eq!(response["changed"], true);
    assert_eq!(response["statusLogged"], true);

    let updated = fs::read_to_string(&tracker).unwrap();
    assert!(updated.contains("| 1 | 2026-01-01 | Acme | Engineer | 4/5 | Responded | - | [1](../reports/001-acme.md) | untouched |"));
    assert_eq!(updated.matches('|').count(), original.matches('|').count());
    assert!(updated.contains("# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |"));

    let log_path = root.0.join("data/status-log.tsv");
    let log = fs::read_to_string(&log_path).unwrap();
    let rows = log.lines().collect::<Vec<_>>();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].starts_with("1\t"));
    assert!(rows[0].contains("\tEvaluated\tResponded\tweb\t"));

    let (status, body) = post(&root, request).await;
    assert_eq!(status, 200);
    let response = error(&body);
    assert_eq!(response["changed"], false);
    assert_eq!(response["statusLogged"], false);
    assert_eq!(fs::read_to_string(log_path).unwrap(), log);
}

#[tokio::test]
async fn ac_113_rejects_stale_displayed_values_and_maps_shared_lock_contention() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let tracker = root.tracker();
    let original = file_bytes(&tracker);

    let (status, body) = post(
        &root,
        br#"{"n":"1","status":"Interview","expectStatus":"Rejected"}"#,
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(error(&body)["code"], "status-changed");
    assert_eq!(file_bytes(&tracker), original);

    let (status, body) = post(
        &root,
        br#"{"n":"1","status":"Interview","expectReport":"[2](../reports/002-other.md)"}"#,
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(error(&body)["code"], "row-changed");
    assert_eq!(file_bytes(&tracker), original);

    let (status, body) = post(
        &root,
        br#"{"n":"1","status":"Interview","expectReport":12}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        error(&body)["error"],
        "expectReport must be the displayed Report link"
    );

    let canonical = fs::canonicalize(&tracker).unwrap();
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let key = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let lock = std::env::temp_dir().join(format!("career-ops-merge-tracker-{key}.lock"));
    fs::create_dir(&lock).unwrap();
    let prior_lock = std::env::var_os("CAREER_OPS_TRACKER_LOCK");
    let prior_timeout = std::env::var_os("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS");
    unsafe { std::env::remove_var("CAREER_OPS_TRACKER_LOCK") };
    unsafe { std::env::set_var("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS", "1") };
    let (status, body) = post(&root, br#"{"n":"1","status":"Interview"}"#).await;
    match prior_timeout {
        Some(value) => unsafe { std::env::set_var("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS", value) },
        None => unsafe { std::env::remove_var("CAREER_OPS_TRACKER_LOCK_TIMEOUT_MS") },
    }
    match prior_lock {
        Some(value) => unsafe { std::env::set_var("CAREER_OPS_TRACKER_LOCK", value) },
        None => unsafe { std::env::remove_var("CAREER_OPS_TRACKER_LOCK") },
    }
    fs::remove_dir_all(&lock).unwrap();
    assert_eq!(status, 503);
    assert_eq!(error(&body)["code"], "lock-timeout");
    assert_eq!(file_bytes(&tracker), original);
}

#[tokio::test]
async fn ac_113_status_log_write_failure_rolls_back_the_tracker_change() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let tracker = root.tracker();
    let original = file_bytes(&tracker);
    fs::create_dir(root.0.join("data/status-log.tsv")).unwrap();

    let (status, body) = post(&root, br#"{"n":"1","status":"Responded"}"#).await;
    assert_eq!(status, 500);
    assert_eq!(error(&body)["code"], "status-not-logged");
    assert_eq!(file_bytes(&tracker), original);
    assert!(root.0.join("data/status-log.tsv").is_dir());
}

#[tokio::test]
async fn ac_114_undo_retracts_the_last_transition_and_refuses_unsafe_reverts() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let tracker = root.tracker();
    let log = root.0.join("data/status-log.tsv");
    fs::write(
        &log,
        "1\t2026-02-01\tEvaluated\tApplied\tweb\t\n1\t2026-02-02\tApplied\tInterview\tset-status\t\n",
    )
    .unwrap();
    let before = fs::read_to_string(&tracker)
        .unwrap()
        .replace("| Evaluated |", "| Interview |");
    fs::write(&tracker, before).unwrap();

    let (status, body) = post(&root, br#"{"n":"1","undo":true}"#).await;
    assert_eq!(status, 200);
    assert_eq!(error(&body)["status"], "Applied");
    assert!(
        fs::read_to_string(&tracker)
            .unwrap()
            .contains("| Applied |")
    );
    let log_after_one = fs::read_to_string(&log).unwrap();
    assert!(
        log_after_one
            .lines()
            .last()
            .unwrap()
            .contains("\t-\t-\tweb\tundo Applied → Interview")
    );

    let (status, body) = post(&root, br#"{"n":"1","undo":true}"#).await;
    assert_eq!(status, 200);
    assert_eq!(error(&body)["status"], "Evaluated");
    assert!(
        fs::read_to_string(&tracker)
            .unwrap()
            .contains("| Evaluated |")
    );

    let no_history = TempRoot::new();
    let (status, body) = post(&no_history, br#"{"n":"1","undo":true}"#).await;
    assert_eq!(status, 404);
    assert_eq!(error(&body)["code"], "nothing-to-undo");

    let stale = TempRoot::new();
    fs::write(
        stale.tracker(),
        fs::read_to_string(stale.tracker())
            .unwrap()
            .replace("| Evaluated |", "| Rejected |"),
    )
    .unwrap();
    fs::write(
        stale.0.join("data/status-log.tsv"),
        "1\t2026-02-01\tEvaluated\tApplied\tweb\t\n",
    )
    .unwrap();
    let (status, body) = post(&stale, br#"{"n":"1","undo":true}"#).await;
    assert_eq!(status, 409);
    assert_eq!(error(&body)["code"], "undo-stale");

    let unknown_prior = TempRoot::new();
    fs::write(
        unknown_prior.tracker(),
        fs::read_to_string(unknown_prior.tracker())
            .unwrap()
            .replace("| Evaluated |", "| Applied |"),
    )
    .unwrap();
    fs::write(
        unknown_prior.0.join("data/status-log.tsv"),
        "1\t2026-02-01\t-\tApplied\tbackfill\t\n",
    )
    .unwrap();
    let (status, body) = post(&unknown_prior, br#"{"n":"1","undo":true}"#).await;
    assert_eq!(status, 400);
    assert_eq!(error(&body)["code"], "undo-unknown-prior");
}

#[tokio::test]
async fn ac_115_applied_transition_seeds_one_followup_after_the_tracker_commit() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let tracker = root.tracker();
    let (status, body) = post(&root, br#"{"n":"1","status":"Applied"}"#).await;
    assert_eq!(status, 200);
    let response = error(&body);
    assert_eq!(response["changed"], true);
    assert_eq!(response["followupSeeded"]["seeded"], true);
    let followups = fs::read_to_string(root.0.join("data/follow-ups.md")).unwrap();
    assert_eq!(followups.matches("- next #1 ").count(), 1);

    let (status, body) = post(&root, br#"{"n":"1","status":"Applied"}"#).await;
    assert_eq!(status, 200);
    assert_eq!(error(&body)["changed"], false);
    assert_eq!(
        fs::read_to_string(root.0.join("data/follow-ups.md")).unwrap(),
        followups
    );
    assert!(fs::read_to_string(tracker).unwrap().contains("| Applied |"));
}

#[tokio::test]
async fn ac_115_applied_transition_uses_a_dated_status_cell_without_seeding_from_moved_text() {
    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let tracker = root.tracker();
    let decorated = fs::read_to_string(&tracker)
        .unwrap()
        .replace("| Evaluated |", "| Applied 2026-03-01 via referral |");
    fs::write(&tracker, decorated).unwrap();

    let (status, body) = post(&root, br#"{"n":"1","status":"Applied"}"#).await;
    assert_eq!(status, 200);
    assert_eq!(error(&body)["followupSeeded"]["nextDate"], "2026-03-08");
    let updated = fs::read_to_string(tracker).unwrap();
    assert!(updated.contains("| Applied |"));
    assert!(updated.contains("| Applied 2026-03-01 via referral; untouched |"));
    let log = fs::read_to_string(root.0.join("data/status-log.tsv")).unwrap();
    assert!(
        log.contains("\tApplied\tApplied\tweb\tmoved-status:Applied 2026-03-01 via referral\n")
    );
}

#[tokio::test]
async fn ac_115_followup_seed_failure_does_not_reverse_status_transition() {
    let _guard = TEST_LOCK.lock().await;

    let applied_root = TempRoot::new();
    let followups_directory = applied_root.0.join("data/followups-as-directory.md");
    fs::create_dir(&followups_directory).unwrap();
    let prior_followups = std::env::var_os("CAREER_OPS_FOLLOWUPS");
    unsafe { std::env::set_var("CAREER_OPS_FOLLOWUPS", &followups_directory) };
    let (status, body) = post(&applied_root, br#"{"n":"1","status":"Applied"}"#).await;
    match prior_followups {
        Some(value) => unsafe { std::env::set_var("CAREER_OPS_FOLLOWUPS", value) },
        None => unsafe { std::env::remove_var("CAREER_OPS_FOLLOWUPS") },
    }
    assert_eq!(status, 200);
    assert_eq!(error(&body)["status"], "Applied");
    assert_eq!(error(&body)["followupSeeded"]["seeded"], false);
    assert!(
        fs::read_to_string(applied_root.tracker())
            .unwrap()
            .contains("| Applied |")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_115_interview_transition_starts_a_detached_native_archive() {
    use std::os::unix::fs::PermissionsExt;

    let _guard = TEST_LOCK.lock().await;
    let root = TempRoot::new();
    let tracker = root.tracker();
    let current = fs::read_to_string(&tracker).unwrap();
    let with_url = current.replace("| Notes |", "| Notes | URL |").replace(
        "| untouched |",
        "| untouched | [Posting](https://8.8.8.8/jobs/1) |",
    );
    fs::write(&tracker, with_url).unwrap();
    let browser = root.0.join("fake-browser");
    fs::write(
        &browser,
        "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in --print-to-pdf=*) output=\"${arg#--print-to-pdf=}\" ;; esac; done\nprintf 'fake pdf' > \"$output\"\n",
    )
    .unwrap();
    fs::set_permissions(&browser, fs::Permissions::from_mode(0o755)).unwrap();
    let prior = std::env::var_os("CAREER_OPS_BROWSER_EXECUTABLE");
    unsafe { std::env::set_var("CAREER_OPS_BROWSER_EXECUTABLE", &browser) };

    let (status, body) = post(&root, br#"{"n":"1","status":"Interview"}"#).await;
    assert_eq!(status, 200);
    assert_eq!(error(&body)["status"], "Interview");
    let jds = root.0.join("jds");
    for _ in 0..100 {
        if fs::read_dir(&jds)
            .map(|entries| entries.count() > 0)
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    match prior {
        Some(value) => unsafe { std::env::set_var("CAREER_OPS_BROWSER_EXECUTABLE", value) },
        None => unsafe { std::env::remove_var("CAREER_OPS_BROWSER_EXECUTABLE") },
    }
    let archives: Vec<_> = fs::read_dir(jds).unwrap().collect();
    assert_eq!(archives.len(), 1);
    assert!(
        archives[0]
            .as_ref()
            .unwrap()
            .path()
            .extension()
            .is_some_and(|ext| ext == "pdf")
    );
}
