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
            "career-ops-scheduled-jobs-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> axum::Router {
        self.app_with_override(None)
    }

    fn app_with_override(&self, override_path: Option<PathBuf>) -> axum::Router {
        app_with_roots_and_scheduled_jobs_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            override_path,
        )
    }

    fn store(&self) -> PathBuf {
        self.data.join("data/scheduled-jobs.json")
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn request(
    roots: &Roots,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (u16, Value, axum::http::HeaderMap) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:3000");
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let request = builder
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))
        .unwrap();
    let response = roots.app().oneshot(request).await.unwrap();
    decode(response).await
}

async fn request_with_app(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (u16, Value, axum::http::HeaderMap) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:3000");
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let request = builder
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    decode(response).await
}

async fn decode(response: axum::response::Response) -> (u16, Value, axum::http::HeaderMap) {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap(), headers)
}

#[tokio::test]
async fn ac_287_lists_and_creates_legacy_shaped_jobs() {
    let roots = Roots::new();
    let (status, empty, headers) = request(&roots, "GET", "/api/scheduled-jobs", None).await;
    assert_eq!(status, 200);
    assert_eq!(empty, json!({"jobs": [], "runs": []}));
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(!roots.store().exists());

    let payload = json!({
        "name": "  Rust scans  ",
        "engine": "portals",
        "filters": {
            "positive": [" Rust ", "RUST", "---", "C++", 7],
            "negative": "entry-level",
            "allow": ["Remote"],
            "employers": ["tencent", "unknown", "tencent"],
            "ats": ["LEVER", "bad", "lever"],
            "since": 12.5,
            "limit": "499.6"
        },
        "timezone": "UTC",
        "startAt": "2027-01-02T03:04:05.123Z",
        "every": 3.2,
        "unit": "minutes",
        "scanTimeoutMinutes": 2,
        "weekdays": [5, 1, 1]
    });
    let (status, created, _) = request(
        &roots,
        "POST",
        "/api/scheduled-jobs",
        Some(&payload.to_string()),
    )
    .await;
    assert_eq!(status, 201);
    let id = created["id"].as_str().unwrap();
    assert!(is_uuid_v4(id));
    assert_eq!(created["name"], "Rust scans");
    assert_eq!(created["engine"], "portals");
    assert_eq!(created["unit"], "minutes");
    assert_eq!(created["every"], 15);
    assert_eq!(created["timezone"], "UTC");
    assert_eq!(created["startAt"], "2027-01-02T03:04:05.123Z");
    assert_eq!(created["nextRunAt"], created["startAt"]);
    assert_eq!(created["status"], "active");
    assert_eq!(created["filters"]["positive"], json!(["Rust", "C++"]));
    assert_eq!(created["filters"]["negative"], json!(["entry-level"]));
    assert_eq!(created["filters"]["employers"], json!(["tencent"]));
    assert_eq!(created["filters"]["ats"], json!(["lever"]));
    assert_eq!(created["filters"]["sinceDays"], 13);
    assert_eq!(created["filters"]["limitPerAts"], 500);
    assert_eq!(created["scanTimeoutMinutes"], 5);
    assert_eq!(created["weekdays"], json!([1, 5]));
    let saved: Value = serde_json::from_slice(&fs::read(roots.store()).unwrap()).unwrap();
    assert_eq!(saved["jobs"][0], created);
    assert_eq!(saved["runs"], json!([]));
    assert_eq!(saved["queue"], json!([]));

    for (body, expected) in [
        (r#"{"timezone":"Mars/Olympus"}"#, "Invalid timezone."),
        (r#"{"engine":"unknown"}"#, "Invalid scan engine."),
        (r#"{"unit":"weeks"}"#, "Invalid schedule unit."),
        (r#"{"every":"soon"}"#, "Invalid cadence."),
        (r#"{"scanTimeoutMinutes":0}"#, "Invalid scan time limit."),
        (r#"{"weekdays":[7]}"#, "Invalid weekdays."),
        (
            r#"{"startAt":"2027-01-02T03:04:05.000Z","every":7,"unit":"days","weekdays":[1]}"#,
            "No run of this schedule falls on a selected day. Change the days or the repeat interval.",
        ),
    ] {
        let (status, response, _) =
            request(&roots, "POST", "/api/scheduled-jobs", Some(body)).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(response["error"], expected, "{body}");
    }
    let (status, bad_json, _) = request(&roots, "POST", "/api/scheduled-jobs", Some("{")).await;
    assert_eq!(status, 400);
    assert_eq!(bad_json["error"], "bad json");
}

#[tokio::test]
async fn ac_288_patches_and_soft_deletes_without_losing_run_history() {
    let roots = Roots::new();
    let id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let run_id = "b0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let queue_id = "c0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let start = "2027-01-02T03:04:05.000Z";
    let store_path = roots.store();
    fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    fs::write(
        &store_path,
        serde_json::to_vec_pretty(&json!({
            "jobs": [{
                "id": id, "name": "Original", "status": "active", "engine": "full",
                "filters": {"positive": ["Rust"]}, "timezone": "UTC", "startAt": start,
                "nextRunAt": start, "every": 1, "unit": "days", "createdAt": start,
                "updatedAt": start, "lastRunAt": start, "lastError": "old error",
                "rolesFoundCount": 3, "customField": {"keep": true}
            }],
            "runs": [{"id": run_id, "jobId": id, "at": start, "state": "success", "attempt": 1}],
            "queue": [{"id": queue_id, "jobId": id, "queuedAt": start}]
        }))
        .unwrap(),
    )
    .unwrap();

    let (status, patched, _) = request(
        &roots,
        "PATCH",
        &format!("/api/scheduled-jobs/{id}"),
        Some(r#"{"name":"  Updated  ","status":"paused","filters":{"negative":["Remote"]}}"#),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(patched["name"], "Updated");
    assert_eq!(patched["status"], "paused");
    assert_eq!(patched["filters"]["positive"], json!(["Rust"]));
    assert_eq!(patched["filters"]["negative"], json!(["Remote"]));
    assert_eq!(patched["nextRunAt"], start);
    assert_eq!(patched["lastRunAt"], start);
    assert_eq!(patched["lastError"], "old error");
    assert_eq!(patched["rolesFoundCount"], 3);
    assert_eq!(patched["customField"], json!({"keep": true}));

    let new_start = "2027-02-03T04:05:06.789Z";
    let (status, moved, _) = request(
        &roots,
        "PATCH",
        &format!("/api/scheduled-jobs/{id}"),
        Some(&json!({"startAt": new_start}).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(moved["startAt"], new_start);
    assert_eq!(moved["nextRunAt"], new_start);
    let (status, invalid_status, _) = request(
        &roots,
        "PATCH",
        &format!("/api/scheduled-jobs/{id}"),
        Some(r#"{"status":"deleted"}"#),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(invalid_status["error"], "Invalid status.");
    let (status, invalid_weekday, _) = request(
        &roots,
        "PATCH",
        &format!("/api/scheduled-jobs/{id}"),
        Some(r#"{"weekdays":"Monday"}"#),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(invalid_weekday["error"], "Invalid weekdays.");

    let (status, deleted, _) =
        request(&roots, "DELETE", &format!("/api/scheduled-jobs/{id}"), None).await;
    assert_eq!(status, 200);
    assert_eq!(deleted["status"], "deleted");
    let saved: Value = serde_json::from_slice(&fs::read(roots.store()).unwrap()).unwrap();
    assert_eq!(saved["jobs"][0]["status"], "deleted");
    assert_eq!(saved["runs"][0]["id"], run_id);
    assert_eq!(saved["queue"], json!([]));
    let (status, deleted_again, _) =
        request(&roots, "DELETE", &format!("/api/scheduled-jobs/{id}"), None).await;
    assert_eq!(status, 404);
    assert_eq!(deleted_again["error"], "Not found");
    let (status, _invalid_id, _) = request(
        &roots,
        "PATCH",
        "/api/scheduled-jobs/not-a-uuid",
        Some("{}"),
    )
    .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn ac_288_preserves_start_and_cadence_recalculation_rules() {
    let roots = Roots::new();
    let id = "d0b1c2d3-e4f5-4a67-89ab-cdef01234567";
    let start = "2020-01-02T03:04:05.000Z";
    let store_path = roots.store();
    fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    fs::write(&store_path, serde_json::to_vec_pretty(&json!({
        "jobs": [{"id":id,"name":"Original","status":"active","engine":"full","filters":{},"timezone":"UTC","startAt":start,"nextRunAt":"2027-01-03T03:04:05.000Z","every":1,"unit":"days","createdAt":start,"updatedAt":start}],
        "runs": [], "queue": []
    })).unwrap()).unwrap();
    let (status, cadence, _) = request(
        &roots,
        "PATCH",
        &format!("/api/scheduled-jobs/{id}"),
        Some(r#"{"every":2}"#),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(cadence["every"], 2);
    let next = cadence["nextRunAt"].as_str().unwrap();
    let next_at = chrono::DateTime::parse_from_rfc3339(next).unwrap();
    assert!(next_at > chrono::Utc::now());
    assert_eq!(next.len(), 24);

    let (status, missing, _) = request(
        &roots,
        "PATCH",
        "/api/scheduled-jobs/eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee",
        Some("{}"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(missing["error"], "Not found");
}

#[tokio::test]
async fn ac_289_resolves_store_override_and_refuses_damaged_store() {
    let roots = Roots::new();
    let override_path = PathBuf::from("profile/jobs.json");
    let store = roots.data.join(&override_path);
    let app = roots.app_with_override(Some(override_path));
    let (status, created, _) = request_with_app(
        app.clone(),
        "POST",
        "/api/scheduled-jobs",
        Some(r#"{"name":"override","timezone":"UTC","startAt":"2027-01-01T00:00:00Z"}"#),
    )
    .await;
    assert_eq!(status, 201);
    assert!(store.exists());
    assert!(!roots.store().exists());
    assert_eq!(created["status"], "active");

    fs::write(&store, "{ broken").unwrap();
    let before = fs::read(&store).unwrap();
    let (status, read_error, _) =
        request_with_app(app.clone(), "GET", "/api/scheduled-jobs", None).await;
    assert_eq!(status, 500);
    assert_eq!(read_error["error"], "Could not read scheduled jobs.");
    let (status, write_error, _) = request_with_app(
        app,
        "POST",
        "/api/scheduled-jobs",
        Some(r#"{"name":"must-not-overwrite","timezone":"UTC"}"#),
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(write_error["error"], "Could not create scheduled job.");
    assert_eq!(fs::read(&store).unwrap(), before);
}

#[tokio::test]
async fn ac_289_busy_lock_returns_conflict_without_mutation() {
    let roots = Roots::new();
    let store_path = roots.store();
    fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    fs::write(&store_path, "{\"jobs\":[],\"runs\":[],\"queue\":[]}").unwrap();
    let lock = PathBuf::from(format!("{}.lock", roots.store().display()));
    fs::create_dir_all(&lock).unwrap();
    fs::write(
        lock.join("owner.json"),
        json!({
            "pid": std::process::id(),
            "token": "live-test-owner",
            "started_at": chrono::Utc::now().to_rfc3339(),
        })
        .to_string(),
    )
    .unwrap();
    let before = fs::read(roots.store()).unwrap();
    let (status, response, _) = request(
        &roots,
        "POST",
        "/api/scheduled-jobs",
        Some(r#"{"name":"blocked","timezone":"UTC"}"#),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(response["error"], "Scheduled jobs are busy; try again.");
    assert_eq!(fs::read(roots.store()).unwrap(), before);
}

fn is_uuid_v4(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes[14] == b'4'
        && matches!(bytes[19].to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b')
        && [8, 13, 18, 23]
            .into_iter()
            .all(|index| bytes[index] == b'-')
}
