use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{
    app_with_roots_and_scheduled_jobs_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Roots {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-scheduled-run-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> axum::Router {
        app_with_roots_and_scheduled_jobs_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            None,
        )
    }

    fn store(&self) -> PathBuf {
        self.data.join("data/scheduled-jobs.json")
    }

    fn write_store(&self, value: &Value) {
        fs::create_dir_all(self.store().parent().unwrap()).unwrap();
        fs::write(self.store(), serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }

    fn write_supported_portals(&self) {
        fs::write(
            self.data.join("portals.yml"),
            "title_filter:\n  positive: [Engineer]\njob_boards:\n  - name: Disabled unknown\n    provider: future-provider\n    enabled: false\n",
        )
        .unwrap();
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn job(id: &str, engine: &str, status: &str) -> Value {
    let timestamp = "2026-01-02T03:04:05.000Z";
    json!({
        "id": id,
        "name": "Rust scan",
        "status": status,
        "engine": engine,
        "filters": {"positive": ["Engineer"]},
        "timezone": "UTC",
        "startAt": timestamp,
        "nextRunAt": timestamp,
        "every": 1,
        "unit": "days",
        "createdAt": timestamp,
        "updatedAt": timestamp
    })
}

async fn request(roots: &Roots, id: &str) -> (u16, Value) {
    let response = roots
        .app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/scheduled-jobs/{id}/run"))
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn ac_291_rejects_invalid_missing_deleted_and_unported_jobs() {
    let roots = Roots::new();
    roots.write_supported_portals();

    let (status, invalid) = request(&roots, "invalid").await;
    assert_eq!(status, 400);
    assert_eq!(invalid["error"], "Invalid scheduled job identifier.");
    assert!(!roots.store().exists());

    let missing_id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let (status, missing) = request(&roots, missing_id).await;
    assert_eq!(status, 404);
    assert_eq!(missing["error"], "Scheduled job not found");
    assert!(!roots.store().exists());

    roots.write_store(
        &json!({"jobs": [job(missing_id, "portals", "deleted")], "runs": [], "queue": []}),
    );
    let before = fs::read(roots.store()).unwrap();
    let (status, deleted) = request(&roots, missing_id).await;
    assert_eq!(status, 404);
    assert_eq!(deleted["error"], "Scheduled job not found");
    assert_eq!(fs::read(roots.store()).unwrap(), before);

    roots.write_store(
        &json!({"jobs": [job(missing_id, "full", "active")], "runs": [], "queue": []}),
    );
    let before = fs::read(roots.store()).unwrap();
    let (status, full) = request(&roots, missing_id).await;
    assert_eq!(status, 501);
    assert!(full["error"].as_str().unwrap().contains("full"));
    assert_eq!(fs::read(roots.store()).unwrap(), before);

    fs::write(
        roots.data.join("portals.yml"),
        "tracked_companies:\n  - name: Unsupported ATS\n    careers_url: https://jobs.example.test\njob_boards: []\n",
    )
    .unwrap();
    roots.write_store(
        &json!({"jobs": [job(missing_id, "portals", "active")], "runs": [], "queue": []}),
    );
    let before = fs::read(roots.store()).unwrap();
    let (status, unsupported) = request(&roots, missing_id).await;
    assert_eq!(status, 501);
    assert!(
        unsupported["error"]
            .as_str()
            .unwrap()
            .contains("tracked_companies")
    );
    assert_eq!(fs::read(roots.store()).unwrap(), before);

    fs::write(
        roots.data.join("portals.yml"),
        "title_filter:\n  positive: [Engineer]\njob_boards:\n  - name: Unsupported feed\n    provider: future-provider\n",
    )
    .unwrap();
    roots.write_store(
        &json!({"jobs": [job(missing_id, "portals", "active")], "runs": [], "queue": []}),
    );
    let before = fs::read(roots.store()).unwrap();
    let (status, unsupported_feed) = request(&roots, missing_id).await;
    assert_eq!(status, 501);
    assert!(
        unsupported_feed["error"]
            .as_str()
            .unwrap()
            .contains("job_boards")
    );
    assert_eq!(fs::read(roots.store()).unwrap(), before);

    fs::write(roots.store(), "{ broken").unwrap();
    let (status, unreadable) = request(&roots, missing_id).await;
    assert_eq!(status, 500);
    assert_eq!(unreadable["error"], "Could not read scheduled jobs.");
}

#[tokio::test]
async fn ac_291_runs_native_portal_job_and_records_completion() {
    let roots = Roots::new();
    roots.write_supported_portals();
    let active_id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let paused_id = "b0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let queued_id = "c0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let history = (0..100)
        .map(|index| {
            json!({
                "id": format!("f0b1c2d3-e4f5-4a67-89ab-{index:012x}"),
                "jobId": active_id,
                "at": "2026-01-02T03:04:05.000Z",
                "state": "success",
                "attempt": 1
            })
        })
        .collect::<Vec<_>>();
    let queued_item = json!({
        "id": "d0b1c2d3-e4f5-4a67-89ab-cdef01234567",
        "jobId": queued_id,
        "queuedAt": "2026-01-02T03:04:05.000Z"
    });
    roots.write_store(&json!({
        "jobs": [
            job(active_id, "portals", "active"),
            job(paused_id, "portals", "paused"),
            job(queued_id, "portals", "active")
        ],
        "runs": history,
        "queue": [queued_item.clone()]
    }));

    for (id, expected_status) in [(active_id, "active"), (paused_id, "paused")] {
        let (status, response) = request(&roots, id).await;
        assert_eq!(status, 200, "{response}");
        assert_eq!(response["success"], true);
        assert_eq!(response["rolesFound"], 0);
        assert_eq!(response["summary"]["status"], "success");
        assert_eq!(response["summary"]["jobId"], id);

        let saved: Value = serde_json::from_slice(&fs::read(roots.store()).unwrap()).unwrap();
        let saved_job = saved["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["id"] == id)
            .unwrap();
        assert_eq!(saved_job["status"], expected_status);
        assert_eq!(saved_job["rolesFoundCount"], 0);
        assert!(saved_job["lastRunAt"].as_str().is_some());
        assert!(saved_job.get("lastError").is_none());
        let run = saved["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["jobId"] == id)
            .unwrap();
        assert_eq!(run["state"], "success");
        assert_eq!(run["attempt"], 1);
        assert_eq!(run["rolesFound"], 0);
        assert_eq!(run["engine"], "portals");
        assert!(run["durationMs"].as_u64().is_some());
        assert_eq!(run["message"], "Scan finished with 0 matching roles.");
        assert_eq!(saved["runs"].as_array().unwrap().len(), 100);
        assert_eq!(saved["queue"], json!([queued_item]));
    }
    let temporary = roots.data.join("data/tmp");
    assert!(fs::read_dir(temporary).unwrap().next().is_none());
}

#[tokio::test]
async fn ac_291_retries_scanner_failures_three_times_and_records_failure() {
    let roots = Roots::new();
    roots.write_supported_portals();
    fs::write(
        roots.data.join("portals.yml"),
        "title_filter:\n  positive: [Engineer]\njob_boards: []\nemployment_type_filter:\n  allow: [contractor]\n",
    )
    .unwrap();
    let id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    roots.write_store(&json!({"jobs": [job(id, "portals", "active")], "runs": [], "queue": []}));

    let (status, response) = request(&roots, id).await;
    assert_eq!(status, 500);
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("employment_type_filter")
    );
    let saved: Value = serde_json::from_slice(&fs::read(roots.store()).unwrap()).unwrap();
    assert_eq!(saved["runs"][0]["state"], "failed");
    assert_eq!(saved["runs"][0]["attempt"], 3);
    assert_eq!(saved["runs"][0]["engine"], "portals");
    assert!(saved["runs"][0]["durationMs"].as_u64().is_some());
    assert_eq!(saved["queue"], json!([]));
    assert_eq!(saved["jobs"][0]["lastError"], response["error"]);
}

#[tokio::test]
async fn ac_291_busy_runner_lock_returns_conflict_without_mutation() {
    let roots = Roots::new();
    roots.write_supported_portals();
    let id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    roots.write_store(&json!({"jobs": [job(id, "portals", "active")], "runs": [], "queue": []}));
    let before = fs::read(roots.store()).unwrap();

    let runner_lock = PathBuf::from(format!("{}.runner.lock", roots.store().display()));
    fs::create_dir_all(&runner_lock).unwrap();
    fs::write(
        runner_lock.join("owner.json"),
        json!({
            "pid": std::process::id(),
            "token": "live-test-owner",
            "started_at": chrono::Utc::now().to_rfc3339(),
        })
        .to_string(),
    )
    .unwrap();
    let (status, response) = request(&roots, id).await;
    assert_eq!(status, 409);
    assert!(response["error"].as_str().unwrap().contains("lock timeout"));
    assert_eq!(fs::read(roots.store()).unwrap(), before);

    fs::remove_dir_all(&runner_lock).unwrap();
    let queue_id = "c0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let claim_id = "d0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    roots.write_store(&json!({
        "jobs": [job(id, "portals", "active")],
        "runs": [{"id": claim_id, "jobId": id, "at": chrono::Utc::now().to_rfc3339(), "state": "running", "attempt": 1}],
        "queue": [{"id": queue_id, "jobId": id, "queuedAt": chrono::Utc::now().to_rfc3339(), "claimToken": "e0b1c2d3-e4f5-4a67-89ab-cdef01234567", "claimedAt": chrono::Utc::now().to_rfc3339(), "runId": claim_id}]
    }));
    let before = fs::read(roots.store()).unwrap();
    let (status, response) = request(&roots, id).await;
    assert_eq!(status, 409);
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("already running")
    );
    assert_eq!(fs::read(roots.store()).unwrap(), before);
}
