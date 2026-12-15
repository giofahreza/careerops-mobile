//! Persist accepted configured-feed results through the native scan pipeline.

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{AppState, explore_add, scan_feeds, scan_run_log, scheduled_jobs};

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_SCAN_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, "bad json"),
    };
    let dry_run = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(body)) => match body.get("dryRun") {
            Some(Value::Bool(dry_run)) => *dry_run,
            Some(_) => return error(StatusCode::BAD_REQUEST, "dryRun must be a boolean"),
            None => false,
        },
        _ => false,
    };
    let forwarded = match Request::builder()
        .method("POST")
        .uri("/api/scan/feeds")
        .header("content-type", "application/json")
        .body(Body::from(bytes))
    {
        Ok(request) => request,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not start feed scan.",
            );
        }
    };
    let scan_response = scan_feeds::post_for_run(State(state.clone()), forwarded).await;
    finish_scan_response(&state, scan_response, dry_run).await
}

async fn finish_scan_response(state: &AppState, response: Response, dry_run: bool) -> Response {
    let status = response.status();
    let bytes = match to_bytes(response.into_body(), MAX_SCAN_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error(
                StatusCode::BAD_GATEWAY,
                "Feed scan returned an invalid result.",
            );
        }
    };
    let mut body = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(body)) => Value::Object(body),
        _ => {
            return error(
                StatusCode::BAD_GATEWAY,
                "Feed scan returned an invalid result.",
            );
        }
    };
    let history_offers = body
        .get("historyOffers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(object) = body.as_object_mut() {
        object.remove("historyOffers");
    }

    if !status.is_success() {
        body["version"] = Value::String("careerops.scan.run@1".to_owned());
        body["persisted"] = Value::Bool(false);
        body["added"] = Value::from(0);
        if dry_run {
            body["dryRun"] = Value::Bool(true);
        }
        let failed_results = body.get("results").and_then(Value::as_array).cloned();
        let scan_errors = body
            .get("errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !dry_run
            && status == StatusCode::BAD_GATEWAY
            && failed_results.is_some()
            && !scan_errors.is_empty()
        {
            let results = failed_results.unwrap_or_default();
            return match scan_run_log::append(state, &results, &scan_errors, 0, "completed").await {
                Ok(()) => {
                    body["scanRunRecorded"] = Value::Bool(true);
                    (status, Json(body)).into_response()
                }
                Err(message) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "version": "careerops.scan.run@1",
                        "persisted": false,
                        "partial": true,
                        "added": 0,
                        "scanRunRecorded": false,
                        "scannerErrors": scan_errors,
                        "error": format!("Could not record scan run: {message}"),
                    })),
                )
                    .into_response(),
            };
        }
        return (status, Json(body)).into_response();
    }

    let Some(results) = body.get("results").and_then(Value::as_array).cloned() else {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "version": "careerops.scan.run@1",
                "persisted": false,
                "added": 0,
                "error": "Feed scan returned an invalid result.",
            })),
        )
            .into_response();
    };
    let scan_errors = body
        .get("errors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let offers = scheduled_jobs::scheduled_scan_offers(&results);
    let submitted = offers.len();
    if dry_run {
        body["version"] = Value::String("careerops.scan.run@1".to_owned());
        body["persisted"] = Value::Bool(false);
        body["added"] = Value::from(0);
        body["submitted"] = Value::from(submitted);
        body["dryRun"] = Value::Bool(true);
        if !scan_errors.is_empty() {
            body["partial"] = Value::Bool(true);
        }
        return (status, Json(body)).into_response();
    }
    match explore_add::append_scan_run_offers(state, &offers).await {
        Ok(added) => {
            let (cooldown_rows, rejected_rows) = match explore_add::append_scan_run_status_offers(
                state,
                &history_offers,
            )
            .await
            {
                Ok(rows) => rows,
                Err(message) => {
                    let log_result =
                        scan_run_log::append(state, &results, &scan_errors, added, "failed").await;
                    let scan_run_recorded = log_result.is_ok();
                    let error_message = match log_result {
                        Ok(()) => format!("Could not record scan history statuses: {message}"),
                        Err(log_error) => format!(
                            "Could not record scan history statuses: {message}; could not record failed scan run: {log_error}"
                        ),
                    };
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "version": "careerops.scan.run@1",
                            "persisted": false,
                            "partial": true,
                            "added": added,
                            "submitted": submitted,
                            "cooldownRecorded": false,
                            "cooldownRows": 0,
                            "rejectedRecorded": false,
                            "rejectedRows": 0,
                            "scanRunRecorded": scan_run_recorded,
                            "error": error_message,
                        })),
                    )
                        .into_response();
                }
            };
            if let Err(message) =
                scan_run_log::append(state, &results, &scan_errors, added, "completed").await
            {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "version": "careerops.scan.run@1",
                        "persisted": true,
                        "partial": true,
                        "added": added,
                        "submitted": submitted,
                        "scanRunRecorded": false,
                        "error": format!("Could not record scan run: {message}"),
                    })),
                )
                    .into_response();
            }
            body["version"] = Value::String("careerops.scan.run@1".to_owned());
            body["persisted"] = Value::Bool(true);
            body["added"] = Value::from(added);
            body["submitted"] = Value::from(submitted);
            body["cooldownRecorded"] = Value::Bool(true);
            body["cooldownRows"] = Value::from(cooldown_rows);
            body["rejectedRecorded"] = Value::Bool(true);
            body["rejectedRows"] = Value::from(rejected_rows);
            body["scanRunRecorded"] = Value::Bool(true);
            if body
                .get("errors")
                .and_then(Value::as_array)
                .is_some_and(|errors| !errors.is_empty())
            {
                body["partial"] = Value::Bool(true);
            }
            (status, Json(body)).into_response()
        }
        Err((added, message)) => {
            let log_result =
                scan_run_log::append(state, &results, &scan_errors, added, "failed").await;
            let scan_run_recorded = log_result.is_ok();
            let error_message = match log_result {
                Ok(()) => message,
                Err(log_error) => {
                    format!("{message}; could not record failed scan run: {log_error}")
                }
            };
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "version": "careerops.scan.run@1",
                    "persisted": false,
                    "partial": true,
                    "added": added,
                    "submitted": submitted,
                    "scanRunRecorded": scan_run_recorded,
                    "error": error_message,
                })),
            )
                .into_response()
        }
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use axum::{Json, http::StatusCode};

    use super::*;
    use crate::data_root::DataRoots;

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot {
        base: PathBuf,
        data: PathBuf,
        code: PathBuf,
    }

    impl TempRoot {
        fn new() -> Self {
            let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir()
                .join(format!("career-ops-scan-run-{}-{id}", std::process::id()));
            let data = base.join("data-root");
            let code = base.join("code-root");
            fs::create_dir_all(&data).unwrap();
            fs::create_dir_all(&code).unwrap();
            Self { base, data, code }
        }

        fn state(&self) -> AppState {
            crate::state_from_roots(Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }))
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    async fn result(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn scan_response(status: StatusCode, body: Value) -> Response {
        (status, Json(body)).into_response()
    }

    fn partial_scan_response() -> Response {
        scan_response(
            StatusCode::MULTI_STATUS,
            json!({
                "version":"careerops.scan.feeds@1",
                "persisted":false,
                "results":[{
                    "provider":"greenhouse",
                    "jobs":[{
                        "url":"https://jobs.example.test/roles/1",
                    "company":"Example Co",
                    "title":"Software Engineer",
                    "location":"Remote",
                        "postedAt":1791986400000_i64,
                        "description":"Hiring engineers to build reliable systems through collaboration and careful testing. ".repeat(5),
                        "salary":{"min":120000,"max":160000,"currency":"USD"},
                        "listingIdentity":{"ats_provider":"greenhouse","board_slug":"example","posting_id":"1"},
                        "trustScore":75,
                        "trustFlags":["missing_apply_url"],
                        "years":{"label":"5+"},
                        "requisitionId":"req-1",
                        "language":"en",
                        "closesAt":"2026-12-31T23:59:59Z",
                        "employmentType":"full-time"
                    }]
                }],
                "errors":[{"provider":"remoteok","error":"fixture outage"}],
                "warnings":[]
            }),
        )
    }

    #[tokio::test]
    async fn ac_392_persists_partial_scan_results_with_provider_and_posted_date() {
        let root = TempRoot::new();
        let state = root.state();

        let response = finish_scan_response(&state, partial_scan_response(), false).await;
        let (status, body) = result(response).await;
        assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
        assert_eq!(body["version"], "careerops.scan.run@1");
        assert_eq!(body["persisted"], true);
        assert_eq!(body["partial"], true);
        assert_eq!(body["submitted"], 1);
        assert_eq!(body["added"], 1);
        assert_eq!(body["errors"][0]["provider"], "remoteok");

        let pipeline = fs::read_to_string(root.data.join("data/pipeline.md")).unwrap();
        assert!(pipeline.contains("https://jobs.example.test/roles/1"));
        assert!(pipeline.contains("Remote | 120000-160000 USD | posted: 2026-10-14 | trust: 75 missing_apply_url | yrs: 5+"));
        let history = fs::read_to_string(root.data.join("data/scan-history.tsv")).unwrap();
        let row = history
            .lines()
            .find(|line| line.contains("jobs.example.test"))
            .unwrap();
        let columns = row.split('\t').collect::<Vec<_>>();
        assert_eq!(columns[2], "greenhouse");
        assert_eq!(columns[8], "2026-10-14");
        assert_eq!(columns[7].len(), 16);
        assert_eq!(columns[9], "75");
        assert_eq!(columns[10], "missing_apply_url");
        assert_eq!(columns[12], "req-1");
        assert_eq!(columns[13], "en");
        assert!(columns[14].starts_with("listing_v1_"));
        assert_eq!(columns[15], "2026-12-31T23:59:59Z");
        assert_eq!(columns[16], "full-time");

        let (status, duplicate) =
            result(finish_scan_response(&state, partial_scan_response(), false).await).await;
        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert_eq!(duplicate["persisted"], true);
        assert_eq!(duplicate["added"], 0);
        assert_eq!(
            fs::read_to_string(root.data.join("data/pipeline.md"))
                .unwrap()
                .matches("https://jobs.example.test/roles/1")
                .count(),
            1
        );
        assert_eq!(
            fs::read_to_string(root.data.join("data/scan-history.tsv"))
                .unwrap()
                .lines()
                .filter(|line| line.contains("jobs.example.test"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn ac_392_does_not_persist_when_all_feed_providers_fail() {
        let root = TempRoot::new();
        let state = root.state();
        let response = scan_response(
            StatusCode::BAD_GATEWAY,
            json!({
                "version":"careerops.scan.feeds@1",
                "persisted":false,
                "results":[],
                "errors":[{"provider":"remoteok","error":"fixture outage"}],
                "warnings":[]
            }),
        );

        let (status, body) = result(finish_scan_response(&state, response, false).await).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["version"], "careerops.scan.run@1");
        assert_eq!(body["persisted"], false);
        assert_eq!(body["added"], 0);
        assert_eq!(body["errors"][0]["error"], "fixture outage");
        assert_eq!(body["scanRunRecorded"], true);
        assert!(!root.data.join("data/pipeline.md").exists());
        assert!(!root.data.join("data/scan-history.tsv").exists());
        let run_log = fs::read_to_string(root.data.join("data/scan-runs.tsv")).unwrap();
        let row = run_log
            .lines()
            .nth(1)
            .unwrap()
            .split('\t')
            .collect::<Vec<_>>();
        assert_eq!(row[1], "completed");
        assert_eq!(row[14], "1");
        assert_eq!(row[19], "1");
    }

    #[tokio::test]
    async fn ac_392_fails_closed_when_successful_feed_response_has_no_results() {
        let root = TempRoot::new();
        let response = scan_response(
            StatusCode::OK,
            json!({
                "version":"careerops.scan.feeds@1",
                "persisted":false,
                "errors":[],
                "warnings":[]
            }),
        );

        let (status, body) =
            result(finish_scan_response(&root.state(), response, false).await).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["version"], "careerops.scan.run@1");
        assert_eq!(body["persisted"], false);
        assert_eq!(body["added"], 0);
        assert_eq!(body["error"], "Feed scan returned an invalid result.");
        assert!(!root.data.join("data/pipeline.md").exists());
        assert!(!root.data.join("data/scan-history.tsv").exists());
        assert!(!root.data.join("data/scan-runs.tsv").exists());
    }

    #[tokio::test]
    async fn ac_392_reports_partial_side_effects_when_pipeline_write_fails() {
        let root = TempRoot::new();
        fs::create_dir_all(root.data.join("data/pipeline.md")).unwrap();
        let (status, body) =
            result(finish_scan_response(&root.state(), partial_scan_response(), false).await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["persisted"], false);
        assert_eq!(body["partial"], true);
        assert_eq!(body["submitted"], 1);
        assert!(body["error"].as_str().is_some());
    }

    #[tokio::test]
    async fn ac_392_reports_pipeline_count_when_history_write_fails_afterward() {
        let root = TempRoot::new();
        fs::create_dir_all(root.data.join("data/scan-history.tsv")).unwrap();

        let (status, body) =
            result(finish_scan_response(&root.state(), partial_scan_response(), false).await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["persisted"], false);
        assert_eq!(body["partial"], true);
        assert_eq!(body["submitted"], 1);
        assert_eq!(body["added"], 1);
        assert!(body["error"].as_str().is_some());
        assert!(
            fs::read_to_string(root.data.join("data/pipeline.md"))
                .unwrap()
                .contains("https://jobs.example.test/roles/1")
        );
    }

    #[tokio::test]
    async fn ac_394_dry_run_returns_partial_results_without_writing_any_ledger() {
        let root = TempRoot::new();
        let response = scan_response(
            StatusCode::MULTI_STATUS,
            json!({
                "version":"careerops.scan.feeds@1",
                "results":[{"provider":"greenhouse","jobs":[{
                    "url":"https://jobs.example.test/preview/1",
                    "company":"Example Co",
                    "title":"Software Engineer"
                }],"cooldownOffers":[{
                    "url":"https://jobs.example.test/cooldown/1",
                    "company":"Example Co",
                    "title":"Software Engineer",
                    "status":"cooldown:Example Co:2026-12-31",
                    "cooldownUntil":"2026-12-31"
                }]}],
                "historyOffers":[{
                    "url":"https://jobs.example.test/cooldown/1",
                    "company":"Example Co",
                    "title":"Software Engineer",
                    "location":"Remote",
                    "source":"greenhouse",
                    "status":"cooldown:Example Co:2026-12-31"
                },{
                    "url":"https://jobs.example.test/rejected/title",
                    "company":"Example Co",
                    "title":"Analyst",
                    "source":"greenhouse",
                    "status":"skipped_title"
                }],
                "errors":[{"provider":"remoteok","error":"fixture outage"}]
            }),
        );
        let response = finish_scan_response(&root.state(), response, true).await;
        let (status, body) = result(response).await;

        assert_eq!(status, StatusCode::MULTI_STATUS);
        assert_eq!(body["version"], "careerops.scan.run@1");
        assert_eq!(body["dryRun"], true);
        assert_eq!(body["persisted"], false);
        assert_eq!(body["partial"], true);
        assert_eq!(body["submitted"], 1);
        assert_eq!(body["added"], 0);
        assert_eq!(
            body["results"][0]["jobs"][0]["url"],
            "https://jobs.example.test/preview/1"
        );
        assert_eq!(body["errors"][0]["error"], "fixture outage");
        assert!(body.get("historyOffers").is_none());
        assert!(!root.data.join("data/pipeline.md").exists());
        assert!(!root.data.join("data/scan-history.tsv").exists());
        assert!(!root.data.join("data/scan-runs.tsv").exists());
    }

    #[tokio::test]
    async fn ac_395_cooldown_status_rows_persist_once_without_pipeline_entries() {
        let root = TempRoot::new();
        let state = root.state();
        let response = || {
            scan_response(
                StatusCode::OK,
                json!({
                    "version":"careerops.scan.feeds@1",
                    "results":[{"provider":"greenhouse","jobs":[],"cooldownOffers":[{
                        "url":"https://jobs.example.test/cooldown/1",
                        "company":"Example Co",
                        "title":"Software Engineer",
                        "status":"cooldown:Example Co:2026-12-31",
                        "cooldownUntil":"2026-12-31"
                    }]}],
                    "historyOffers":[{
                        "url":"https://jobs.example.test/cooldown/1",
                        "company":"Example Co",
                        "title":"Software Engineer",
                        "location":"Remote",
                        "source":"greenhouse",
                        "postedAt":"2026-10-14",
                        "listingIdentity":{"ats_provider":"greenhouse","board_slug":"example","posting_id":"cooldown-1"},
                        "status":"cooldown:Example Co:2026-12-31"
                    }],
                    "errors":[],
                    "warnings":[]
                }),
            )
        };

        let (status, body) = result(finish_scan_response(&state, response(), false).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["persisted"], true);
        assert_eq!(body["added"], 0);
        assert_eq!(body["cooldownRecorded"], true);
        assert_eq!(body["cooldownRows"], 1);
        assert_eq!(body["rejectedRecorded"], true);
        assert_eq!(body["rejectedRows"], 0);
        assert!(body.get("historyOffers").is_none());
        assert!(!root.data.join("data/pipeline.md").exists());

        let history_path = root.data.join("data/scan-history.tsv");
        let history = fs::read_to_string(&history_path).unwrap();
        let row = history
            .lines()
            .nth(1)
            .unwrap()
            .split('\t')
            .collect::<Vec<_>>();
        assert_eq!(row[0], "https://jobs.example.test/cooldown/1");
        assert_eq!(row[2], "greenhouse");
        assert_eq!(row[5], "cooldown:Example Co:2026-12-31");
        assert_eq!(row[8], "2026-10-14");
        assert!(row[14].starts_with("listing_v1_"));

        let (status, duplicate) =
            result(finish_scan_response(&state, response(), false).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(duplicate["cooldownRecorded"], true);
        assert_eq!(duplicate["cooldownRows"], 0);
        assert_eq!(duplicate["rejectedRecorded"], true);
        assert_eq!(duplicate["rejectedRows"], 0);
        assert_eq!(
            fs::read_to_string(&history_path)
                .unwrap()
                .lines()
                .filter(|line| line.contains("jobs.example.test/cooldown/1"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn ac_396_configured_scan_rejections_persist_once_without_pipeline_entries() {
        let root = TempRoot::new();
        let state = root.state();
        let response = || {
            scan_response(
                StatusCode::OK,
                json!({
                    "version":"careerops.scan.feeds@1",
                    "results":[{"provider":"greenhouse","jobs":[]}],
                    "historyOffers":[
                        {"url":"https://jobs.example.test/rejected/title","company":"Example Co","title":"Analyst","source":"greenhouse","status":"skipped_title"},
                        {"url":"https://jobs.example.test/rejected/location","company":"Example Co","title":"Engineer","source":"greenhouse","status":"skipped_location"},
                        {"url":"https://jobs.example.test/rejected/age","company":"Example Co","title":"Engineer","source":"greenhouse","status":"skipped_age"},
                        {"url":"https://jobs.example.test/rejected/experience","company":"Example Co","title":"Engineer","source":"greenhouse","status":"skipped_experience"}
                    ],
                    "errors":[],
                    "warnings":[]
                }),
            )
        };

        let (status, body) = result(finish_scan_response(&state, response(), false).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["persisted"], true);
        assert_eq!(body["added"], 0);
        assert_eq!(body["cooldownRows"], 0);
        assert_eq!(body["rejectedRecorded"], true);
        assert_eq!(body["rejectedRows"], 4);
        assert!(!root.data.join("data/pipeline.md").exists());

        let history_path = root.data.join("data/scan-history.tsv");
        let history = fs::read_to_string(&history_path).unwrap();
        let statuses = history
            .lines()
            .skip(1)
            .map(|line| line.split('\t').nth(5).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            statuses,
            [
                "skipped_title",
                "skipped_location",
                "skipped_age",
                "skipped_experience"
            ]
        );

        let (status, duplicate) =
            result(finish_scan_response(&state, response(), false).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(duplicate["rejectedRows"], 0);
        assert_eq!(
            fs::read_to_string(&history_path).unwrap().lines().count(),
            5
        );
    }
}
