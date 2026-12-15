use std::{
    collections::HashSet,
    env, fs,
    fs::OpenOptions,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Path as AxumPath, State},
    http::{Request, StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
};
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, NaiveDate, NaiveDateTime, NaiveTime, Offset,
    SecondsFormat, Timelike, Utc,
};
use chrono_tz::Tz;
use serde_json::{Map, Value, json};
use serde_yaml_ng::Value as YamlValue;
use tokio::time::timeout;
use unicode_normalization::UnicodeNormalization;

use crate::{
    AppState,
    followups_log::{NonwaitingLockError, read_object, with_directory_lock_timeout},
    scan_feeds::ScheduledPortalConfigError,
    storage::{atomic_write, decode_utf8_lossy},
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);
const DEFAULT_RETRY: Duration = Duration::from_millis(80);
const DEFAULT_STALE: Duration = Duration::from_secs(30);
const MANUAL_CLAIM_STALE: Duration = Duration::from_secs(30);
const RUNNER_LOCK_STALE: Duration = Duration::from_secs(76 * 60);
const MANUAL_ROUTE_TIMEOUT: Duration = Duration::from_secs(76 * 60);
const MANUAL_SCAN_TIMEOUT: Duration = Duration::from_secs(25 * 60);
const MAX_MANUAL_ATTEMPTS: u32 = 3;
const MAX_MANUAL_RUNS: usize = 100;
const MAX_SCAN_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
const WEEK_MINUTES: i64 = 7 * 24 * 60;
const TWO_YEARS_MS: i64 = 2 * 366 * 86_400_000;
const ATS_SOURCES: [&str; 4] = ["greenhouse", "lever", "ashby", "workday"];
const EMPLOYER_SOURCES: [&str; 3] = ["tencent", "bytedance", "meituan"];

#[derive(Clone, Debug)]
struct JobFields {
    name: String,
    engine: String,
    unit: String,
    every: u64,
    timezone: String,
    start_at: String,
    filters: Value,
    scan_timeout_minutes: Option<u64>,
    weekdays: Option<Vec<u8>>,
}

#[derive(Debug)]
enum MutationError {
    Validation(String),
    NotFound,
    Io,
    InvalidStore,
    Busy,
    AlreadyRunning,
    Unsupported(String),
    Configuration(String),
}

struct ScheduledStore {
    jobs: Vec<Value>,
    runs: Vec<Value>,
    queue: Vec<Value>,
}

pub async fn get(State(state): State<AppState>) -> Response {
    let path = match store_path(&state) {
        Ok(path) => path,
        Err(response) => return response,
    };
    match read_store(&path) {
        Ok(store) => {
            let mut response =
                Json(json!({"jobs": store.jobs, "runs": store.runs})).into_response();
            response
                .headers_mut()
                .insert(CACHE_CONTROL, "no-store".parse().expect("valid header"));
            response
        }
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read scheduled jobs.",
        ),
    }
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let fields = match parse_job_fields(&body, None, Utc::now()) {
        Ok(fields) => fields,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let path = match store_path(&state) {
        Ok(path) => path,
        Err(response) => return response,
    };

    match mutate_store(&path, move |store| {
        let id = uuid_v4().map_err(|_| MutationError::Io)?;
        let now = iso_now();
        let mut job = fields.to_value();
        let object = job.as_object_mut().expect("job fields are an object");
        object.insert("id".to_owned(), Value::String(id));
        object.insert("status".to_owned(), Value::String("active".to_owned()));
        object.insert("nextRunAt".to_owned(), Value::String(fields.start_at));
        object.insert("createdAt".to_owned(), Value::String(now.clone()));
        object.insert("updatedAt".to_owned(), Value::String(now));
        store.jobs.push(job.clone());
        Ok(job)
    })
    .await
    {
        Ok(job) => Json(job).into_response().with_status(StatusCode::CREATED),
        Err(failure) => mutation_error(failure, "Could not create scheduled job."),
    }
}

pub async fn patch(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    request: Request<Body>,
) -> Response {
    // The legacy route parses the request body before it validates the id.
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !is_safe_id(&id) {
        return error(StatusCode::NOT_FOUND, "Not found");
    }
    let path = match store_path(&state) {
        Ok(path) => path,
        Err(response) => return response,
    };

    match mutate_store(&path, |store| {
        let Some(current) = store.jobs.iter_mut().find(|job| {
            job.get("id").and_then(Value::as_str) == Some(id.as_str())
                && job.get("status").and_then(Value::as_str) != Some("deleted")
        }) else {
            return Err(MutationError::NotFound);
        };
        let status = match body.get("status") {
            None => None,
            Some(Value::String(value)) if value == "active" || value == "paused" => {
                Some(value.clone())
            }
            Some(_) => return Err(MutationError::Validation("Invalid status.".to_owned())),
        };
        let fields = parse_job_fields(&body, Some(current), Utc::now())
            .map_err(MutationError::Validation)?;
        let start_changed =
            current.get("startAt").and_then(Value::as_str) != Some(fields.start_at.as_str());
        let cadence_changed = current.get("every").and_then(js_number) != Some(fields.every as f64)
            || current.get("unit").and_then(Value::as_str) != Some(fields.unit.as_str())
            || current.get("timezone").and_then(Value::as_str) != Some(fields.timezone.as_str())
            || current.get("weekdays").and_then(parse_stored_weekdays) != fields.weekdays;
        let object = current.as_object_mut().expect("validated job is an object");
        for (key, value) in fields.to_value().as_object().expect("fields are object") {
            object.insert(key.clone(), value.clone());
        }
        if let Some(status) = status {
            object.insert("status".to_owned(), Value::String(status));
        }
        object.insert("updatedAt".to_owned(), Value::String(iso_now()));
        if fields.scan_timeout_minutes.is_none() {
            object.remove("scanTimeoutMinutes");
        }
        if fields.weekdays.is_none() {
            object.remove("weekdays");
        }
        if start_changed {
            object.insert(
                "nextRunAt".to_owned(),
                Value::String(fields.start_at.clone()),
            );
        } else if cadence_changed
            && let Some(next) = next_scheduled_run(
                &fields.start_at,
                fields.every,
                &fields.unit,
                Utc::now().timestamp_millis(),
                Tz::from_str(&fields.timezone).unwrap_or(chrono_tz::UTC),
                fields.weekdays.as_deref(),
            )
        {
            object.insert("nextRunAt".to_owned(), Value::String(next));
        }
        Ok(current.clone())
    })
    .await
    {
        Ok(job) => Json(job).into_response(),
        Err(failure) => mutation_error(failure, "Could not update scheduled job."),
    }
}

pub async fn delete(State(state): State<AppState>, AxumPath(id): AxumPath<String>) -> Response {
    let path = match store_path(&state) {
        Ok(path) => path,
        Err(response) => return response,
    };
    match mutate_store(&path, |store| {
        let Some(job) = store.jobs.iter_mut().find(|job| {
            job.get("id").and_then(Value::as_str) == Some(id.as_str())
                && job.get("status").and_then(Value::as_str) != Some("deleted")
        }) else {
            return Err(MutationError::NotFound);
        };
        let object = job.as_object_mut().expect("validated job is an object");
        object.insert("status".to_owned(), Value::String("deleted".to_owned()));
        object.insert("updatedAt".to_owned(), Value::String(iso_now()));
        let result = job.clone();
        store
            .queue
            .retain(|item| item.get("jobId").and_then(Value::as_str) != Some(&id));
        Ok(result)
    })
    .await
    {
        Ok(job) => Json(job).into_response(),
        Err(failure) => mutation_error(failure, "Could not delete scheduled job."),
    }
}

pub async fn run(State(state): State<AppState>, AxumPath(id): AxumPath<String>) -> Response {
    if !is_safe_id(&id) {
        return error(StatusCode::BAD_REQUEST, "Invalid scheduled job identifier.");
    }
    let path = match store_path(&state) {
        Ok(path) => path,
        Err(response) => return response,
    };
    let existing = match read_store(&path) {
        Ok(store) => store,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read scheduled jobs.",
            );
        }
    };
    let Some(job) = existing.jobs.iter().find(|job| {
        job.get("id").and_then(Value::as_str) == Some(id.as_str())
            && job.get("status").and_then(Value::as_str) != Some("deleted")
    }) else {
        return error(StatusCode::NOT_FOUND, "Scheduled job not found");
    };
    if job_engine(job) != "portals" {
        return error(
            StatusCode::NOT_IMPLEMENTED,
            "The full scheduled scan engine is not available in the Rust server yet.",
        );
    }

    let resource_path = suffixed_path(&path, ".runner");
    let lock_path = suffixed_path(&resource_path, ".lock");
    let task_state = state.clone();
    let task_path = path.clone();
    let task_id = id.clone();
    let result = timeout(
        MANUAL_ROUTE_TIMEOUT,
        with_directory_lock_timeout(
            lock_path,
            &resource_path,
            Duration::from_secs(1),
            DEFAULT_RETRY,
            RUNNER_LOCK_STALE,
            || async move { run_manual_job_locked(task_state, task_path, task_id, false).await },
        ),
    )
    .await;

    match result {
        Err(_) => error(StatusCode::GATEWAY_TIMEOUT, "Scheduled scan timed out."),
        Ok(Err(NonwaitingLockError::Busy)) => error(
            StatusCode::CONFLICT,
            "Scheduled job runner lock timeout; try again.",
        ),
        Ok(Err(NonwaitingLockError::Io(_))) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not start scheduled scan.",
        ),
        Ok(Ok(response)) => response,
    }
}

async fn run_manual_job_locked(
    state: AppState,
    path: PathBuf,
    id: String,
    require_active: bool,
) -> Response {
    let claim_result = mutate_store(&path, |store| {
        let Some(job) = store.jobs.iter().find(|job| {
            job.get("id").and_then(Value::as_str) == Some(id.as_str())
                && if require_active {
                    job.get("status").and_then(Value::as_str) == Some("active")
                } else {
                    job.get("status").and_then(Value::as_str) != Some("deleted")
                }
        }) else {
            return Err(MutationError::NotFound);
        };
        if job_engine(job) != "portals" {
            return Err(MutationError::Unsupported(
                "The full scheduled scan engine is not available in the Rust server yet."
                    .to_owned(),
            ));
        }
        let config = match crate::scan_feeds::load_scheduled_portal_config(&state) {
            Ok(config) => config,
            Err(ScheduledPortalConfigError::Unsupported(message)) => {
                return Err(MutationError::Unsupported(message));
            }
            Err(ScheduledPortalConfigError::Invalid(message)) => {
                return Err(MutationError::Configuration(message));
            }
        };
        let Some(claim) = claim_manual_job(store, &id, Utc::now().timestamp_millis())? else {
            return Err(MutationError::AlreadyRunning);
        };
        Ok((claim, config))
    })
    .await;
    let (claim, config) = match claim_result {
        Ok(value) => value,
        Err(MutationError::NotFound) => {
            return error(StatusCode::NOT_FOUND, "Scheduled job not found");
        }
        Err(MutationError::AlreadyRunning) => {
            return error(StatusCode::CONFLICT, "Scheduled job is already running.");
        }
        Err(MutationError::Busy) => {
            return error(StatusCode::CONFLICT, "Scheduled jobs are busy; try again.");
        }
        Err(MutationError::Unsupported(message)) => {
            return error(StatusCode::NOT_IMPLEMENTED, &message);
        }
        Err(MutationError::Configuration(message)) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, &message);
        }
        Err(MutationError::Validation(message)) => {
            return error(StatusCode::BAD_REQUEST, &message);
        }
        Err(MutationError::Io | MutationError::InvalidStore) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update scheduled jobs.",
            );
        }
    };

    let result = execute_manual_scan(&state, &claim, &config).await;
    if let Err(failure) = record_manual_completion(&path, &claim, &result).await {
        return match failure {
            MutationError::Busy => error(
                StatusCode::CONFLICT,
                "Scheduled jobs lock timeout; try again.",
            ),
            _ => error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update scheduled jobs.",
            ),
        };
    }
    if result.state == "failed" {
        let status = if result.message.to_ascii_lowercase().contains("lock timeout") {
            StatusCode::CONFLICT
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        return error(status, &result.message);
    }

    Json(json!({
        "success": true,
        "rolesFound": result.roles_found,
        "summary": {
            "status": "success",
            "jobId": claim.job.get("id"),
            "state": result.state,
            "attempt": result.attempt,
            "rolesFound": result.roles_found,
            "durationMs": result.duration_ms,
            "message": result.message,
        }
    }))
    .into_response()
}

pub(crate) async fn run_due_once(state: AppState) {
    let path = match store_path(&state) {
        Ok(path) => path,
        Err(_) => return,
    };
    let resource_path = suffixed_path(&path, ".runner");
    let lock_path = suffixed_path(&resource_path, ".lock");
    let worker_state = state.clone();
    let worker_path = path.clone();
    let _ = with_directory_lock_timeout(
        lock_path,
        &resource_path,
        Duration::from_secs(1),
        DEFAULT_RETRY,
        RUNNER_LOCK_STALE,
        || async move {
            let now_ms = Utc::now().timestamp_millis();
            let selected = mutate_store(&worker_path, |store| {
                enqueue_due_jobs(store, now_ms)?;
                Ok(next_due_portal_job_id(store, now_ms))
            })
            .await;
            if let Ok(Some(job_id)) = selected {
                let _ = run_manual_job_locked(worker_state, worker_path, job_id, true).await;
            }
        },
    )
    .await;
}

#[derive(Clone)]
struct ManualClaim {
    job: Value,
    queue_id: String,
    run_id: String,
    claim_token: String,
}

struct ManualRunResult {
    state: String,
    attempt: u64,
    roles_found: u64,
    duration_ms: u64,
    message: String,
}

async fn execute_manual_scan(
    state: &AppState,
    claim: &ManualClaim,
    base_config: &YamlValue,
) -> ManualRunResult {
    let started = Instant::now();
    let scan_timeout = scheduled_scan_timeout(&claim.job);
    let timeout_minutes = scan_timeout.as_secs() / 60;
    let mut last_message = "Scan failed".to_owned();

    for attempt in 1..=MAX_MANUAL_ATTEMPTS {
        let overlay = match render_job_portals(base_config, &claim.job) {
            Ok(overlay) => overlay,
            Err(message) => {
                last_message = message;
                continue;
            }
        };
        let temp_portals = match write_manual_portals(state, &claim.job, attempt, &overlay) {
            Ok(path) => TempPortalFile(path),
            Err(error) => {
                last_message = error.to_string();
                continue;
            }
        };
        let mut scan_state = state.clone();
        scan_state.portals_override = Some(temp_portals.0.clone());
        let request = match Request::builder()
            .method("POST")
            .uri("/api/scan/feeds")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
        {
            Ok(request) => request,
            Err(_) => {
                last_message = "Could not start scheduled scan.".to_owned();
                continue;
            }
        };
        let response = match timeout(
            scan_timeout,
            crate::scan_feeds::post(State(scan_state), request),
        )
        .await
        {
            Err(_) => {
                return ManualRunResult {
                    state: "failed".to_owned(),
                    attempt: u64::from(attempt),
                    roles_found: 0,
                    duration_ms: elapsed_ms(started),
                    message: format!("Scanner timed out after {timeout_minutes} minutes."),
                };
            }
            Ok(response) => response,
        };
        let status = response.status();
        let bytes = match to_bytes(response.into_body(), MAX_SCAN_OUTPUT_BYTES).await {
            Ok(bytes) => bytes,
            Err(_) => {
                last_message = "Scheduled scan returned an invalid result.".to_owned();
                continue;
            }
        };
        let scan = match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) if value.is_object() => value,
            _ => {
                last_message = "Scheduled scan returned an invalid result.".to_owned();
                continue;
            }
        };
        if status.is_client_error() || status.is_server_error() {
            last_message = scan_error_message(&scan, status);
            continue;
        }
        let Some(results) = scan.get("results").and_then(Value::as_array) else {
            last_message = "Scheduled scan returned an invalid result.".to_owned();
            continue;
        };
        if results.is_empty()
            && scan
                .get("errors")
                .and_then(Value::as_array)
                .is_some_and(|errors| !errors.is_empty())
        {
            last_message = scan_error_message(&scan, status);
            continue;
        }

        let offers = scheduled_scan_offers(results);
        let roles_found = match crate::explore_add::append_scheduled_offers(state, &offers).await {
            Ok(added) => added as u64,
            Err(message) => {
                last_message = message;
                continue;
            }
        };
        return ManualRunResult {
            state: "success".to_owned(),
            attempt: u64::from(attempt),
            roles_found,
            duration_ms: elapsed_ms(started),
            message: format!(
                "Scan finished with {roles_found} matching role{}.",
                if roles_found == 1 { "" } else { "s" }
            ),
        };
    }

    ManualRunResult {
        state: "failed".to_owned(),
        attempt: u64::from(MAX_MANUAL_ATTEMPTS),
        roles_found: 0,
        duration_ms: elapsed_ms(started),
        message: last_message,
    }
}

pub(crate) fn scheduled_scan_offers(results: &[Value]) -> Vec<Value> {
    let mut offers = Vec::new();
    for board in results {
        let source = board
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("scheduled");
        for job in board
            .get("jobs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let mut offer = serde_json::Map::new();
            for key in [
                "url",
                "company",
                "title",
                "location",
                "note",
                "description",
                "salary",
                "listingIdentity",
                "trustScore",
                "trustFlags",
                "years",
                "requisitionId",
                "language",
                "closesAt",
                "employmentType",
            ] {
                if let Some(value) = job.get(key) {
                    offer.insert(key.to_owned(), value.clone());
                }
            }
            offer.insert("source".to_owned(), Value::String(source.to_owned()));
            if let Some(date) = job
                .get("postedAt")
                .and_then(Value::as_i64)
                .filter(|posted_at| *posted_at > 0)
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .map(|date| date.format("%Y-%m-%d").to_string())
            {
                offer.insert("postedAt".to_owned(), Value::String(date));
            }
            offers.push(Value::Object(offer));
        }
    }
    offers
}

fn scan_error_message(scan: &Value, status: StatusCode) -> String {
    if let Some(message) = scan.get("error").and_then(Value::as_str) {
        return message.chars().take(300).collect();
    }
    if let Some(error) = scan
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
    {
        let provider = error
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("scanner");
        let message = error
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("failed");
        return format!("{provider}: {message}").chars().take(300).collect();
    }
    format!("Scanner returned HTTP {}.", status.as_u16())
}

fn scheduled_scan_timeout(job: &Value) -> Duration {
    for value in [
        job.get("scanTimeoutMinutes").cloned(),
        env::var("CAREER_OPS_SCHEDULED_SCAN_TIMEOUT_MINUTES")
            .ok()
            .map(Value::String),
    ] {
        let Some(value) = value else { continue };
        if let Some(minutes) =
            js_number(&value).filter(|minutes| minutes.is_finite() && *minutes > 0.0)
        {
            return Duration::from_secs(minutes.round().clamp(5.0, 600.0) as u64 * 60);
        }
    }
    MANUAL_SCAN_TIMEOUT
}

fn render_job_portals(base: &YamlValue, job: &Value) -> Result<String, String> {
    let mut config = base.clone();
    let Some(config) = config.as_mapping_mut() else {
        return Err("portals.yml must contain a YAML mapping".to_owned());
    };
    let filters = job.get("filters");
    let job_positive = json_string_list(filters.and_then(|filters| filters.get("positive")));
    let job_negative = json_string_list(filters.and_then(|filters| filters.get("negative")));

    let title_key = YamlValue::String("title_filter".to_owned());
    let mut title_filter = config
        .get(&title_key)
        .and_then(YamlValue::as_mapping)
        .cloned()
        .unwrap_or_default();
    let base_positive =
        yaml_string_list(title_filter.get(YamlValue::String("positive".to_owned())));
    let positive = if job_positive.is_empty() {
        base_positive
    } else {
        job_positive
    };
    if positive.is_empty() {
        return Err(
            "Scheduled scans require title keywords in the job or portals.yml title_filter.positive."
                .to_owned(),
        );
    }
    let base_negative =
        yaml_string_list(title_filter.get(YamlValue::String("negative".to_owned())));
    let negative = if job_negative.is_empty() {
        base_negative
    } else {
        job_negative.clone()
    };
    title_filter.insert(
        YamlValue::String("positive".to_owned()),
        yaml_string_sequence(&positive),
    );
    title_filter.insert(
        YamlValue::String("negative".to_owned()),
        yaml_string_sequence(&negative),
    );
    config.insert(title_key, YamlValue::Mapping(title_filter.clone()));

    let full_key = YamlValue::String("title_filter_full".to_owned());
    if config.get(&full_key).is_some_and(yaml_truthy) {
        let mut full = config
            .get(&full_key)
            .and_then(YamlValue::as_mapping)
            .cloned()
            .unwrap_or_default();
        let full_negative = yaml_string_list(full.get(YamlValue::String("negative".to_owned())));
        for (key, value) in &title_filter {
            full.insert(key.clone(), value.clone());
        }
        full.insert(
            YamlValue::String("negative".to_owned()),
            yaml_string_sequence(if job_negative.is_empty() {
                &full_negative
            } else {
                &job_negative
            }),
        );
        config.insert(full_key, YamlValue::Mapping(full));
    }

    let location_key = YamlValue::String("location_filter".to_owned());
    let mut location = config
        .get(&location_key)
        .and_then(YamlValue::as_mapping)
        .cloned()
        .unwrap_or_default();
    for (job_name, yaml_name) in [
        ("allow", "allow"),
        ("block", "block"),
        ("blockHard", "block_hard"),
        ("alwaysAllow", "always_allow"),
    ] {
        let key = YamlValue::String(yaml_name.to_owned());
        let job_value = json_string_list(filters.and_then(|filters| filters.get(job_name)));
        let fallback = location
            .get(&key)
            .and_then(YamlValue::as_sequence)
            .filter(|values| !values.is_empty())
            .cloned()
            .unwrap_or_default();
        let value = if job_value.is_empty() {
            fallback
        } else {
            job_value.into_iter().map(YamlValue::String).collect()
        };
        location.insert(key, YamlValue::Sequence(value));
    }
    config.insert(location_key, YamlValue::Mapping(location));

    let since_days = filters
        .and_then(|filters| filters.get("sinceDays"))
        .and_then(js_number)
        .filter(|value| value.is_finite())
        .unwrap_or(7.0)
        .round()
        .max(1.0) as u64;
    config.insert(
        YamlValue::String("max_posting_age_days".to_owned()),
        YamlValue::Number(since_days.into()),
    );

    serde_yaml_ng::to_string(&YamlValue::Mapping(config.clone())).map_err(|error| error.to_string())
}

fn json_string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn yaml_string_list(value: Option<&YamlValue>) -> Vec<String> {
    value
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(YamlValue::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn yaml_string_sequence(values: &[String]) -> YamlValue {
    YamlValue::Sequence(values.iter().cloned().map(YamlValue::String).collect())
}

fn yaml_truthy(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null => false,
        YamlValue::Bool(value) => *value,
        YamlValue::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        YamlValue::String(value) => !value.is_empty(),
        _ => true,
    }
}

struct TempPortalFile(PathBuf);

impl Drop for TempPortalFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_manual_portals(
    state: &AppState,
    job: &Value,
    attempt: u32,
    source: &str,
) -> io::Result<PathBuf> {
    let data_root = state
        .data_root
        .as_deref()
        .ok_or_else(|| io::Error::other("data root refused"))?;
    let directory = data_root.join("data/tmp");
    #[cfg(unix)]
    let directory_preexisted = match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::other(
                "scheduled temp directory cannot be a symlink",
            ));
        }
        Ok(metadata) if metadata.is_dir() => true,
        Ok(_) => return Err(io::Error::other("scheduled temp path is not a directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    #[cfg(not(unix))]
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::other(
                "scheduled temp directory cannot be a symlink",
            ));
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(io::Error::other("scheduled temp path is not a directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    if !directory_preexisted {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }
    let job_id = job.get("id").and_then(Value::as_str).unwrap_or("job");
    let path = directory.join(format!("scheduled-{job_id}-{attempt}-{}.yml", uuid_v4()?));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    if let Err(error) = file.write_all(source.as_bytes()) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn job_engine(job: &Value) -> &str {
    job.get("engine")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("full")
}

fn next_due_portal_job_id(store: &ScheduledStore, now_ms: i64) -> Option<String> {
    store.queue.iter().find_map(|queued| {
        if queued.get("claimToken").is_some() && !manual_claim_is_stale(queued, now_ms) {
            return None;
        }
        let job_id = queued.get("jobId").and_then(Value::as_str)?;
        store
            .jobs
            .iter()
            .find(|job| {
                job.get("id").and_then(Value::as_str) == Some(job_id)
                    && job.get("status").and_then(Value::as_str) == Some("active")
                    && job_engine(job) == "portals"
            })
            .map(|job| {
                job.get("id")
                    .and_then(Value::as_str)
                    .expect("matched job has an identifier")
                    .to_owned()
            })
    })
}

fn claim_manual_job(
    store: &mut ScheduledStore,
    job_id: &str,
    now_ms: i64,
) -> Result<Option<ManualClaim>, MutationError> {
    let Some(job) = store.jobs.iter().find(|job| {
        job.get("id").and_then(Value::as_str) == Some(job_id)
            && job.get("status").and_then(Value::as_str) != Some("deleted")
    }) else {
        return Ok(None);
    };
    let job = job.clone();
    let mut queue_index = store
        .queue
        .iter()
        .position(|item| item.get("jobId").and_then(Value::as_str) == Some(job_id));
    if queue_index.is_none() {
        let id = uuid_v4().map_err(|_| MutationError::Io)?;
        store.queue.push(json!({
            "id": id,
            "jobId": job_id,
            "queuedAt": format_iso(now_ms).unwrap_or_else(iso_now),
        }));
        queue_index = Some(store.queue.len() - 1);
    }
    let item = &mut store.queue[queue_index.expect("queue item exists")];
    if item.get("claimToken").is_some() && !manual_claim_is_stale(item, now_ms) {
        return Ok(None);
    }
    if item.get("claimToken").is_some()
        && let Some(run_id) = item.get("runId").and_then(Value::as_str)
        && let Some(run) = store
            .runs
            .iter_mut()
            .find(|run| run.get("id").and_then(Value::as_str) == Some(run_id))
    {
        let object = run.as_object_mut().expect("validated run is an object");
        object.insert("state".to_owned(), Value::String("queued".to_owned()));
        object.insert(
            "message".to_owned(),
            Value::String("Requeued after an interrupted worker.".to_owned()),
        );
    }

    let claim_token = uuid_v4().map_err(|_| MutationError::Io)?;
    let queue_id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    item.as_object_mut()
        .expect("validated queue item is an object")
        .insert("claimToken".to_owned(), Value::String(claim_token.clone()));
    item.as_object_mut()
        .expect("validated queue item is an object")
        .insert(
            "claimedAt".to_owned(),
            Value::String(format_iso(now_ms).unwrap_or_else(iso_now)),
        );
    let run_id = item
        .get("runId")
        .and_then(Value::as_str)
        .filter(|value| is_safe_id(value))
        .map(str::to_owned)
        .unwrap_or(uuid_v4().map_err(|_| MutationError::Io)?);
    item.as_object_mut()
        .expect("validated queue item is an object")
        .insert("runId".to_owned(), Value::String(run_id.clone()));

    let at = format_iso(now_ms).unwrap_or_else(iso_now);
    if let Some(run) = store
        .runs
        .iter_mut()
        .find(|run| run.get("id").and_then(Value::as_str) == Some(run_id.as_str()))
    {
        let object = run.as_object_mut().expect("validated run is an object");
        object.insert("state".to_owned(), Value::String("running".to_owned()));
        object.insert("at".to_owned(), Value::String(at));
        let attempt = object
            .get("attempt")
            .and_then(js_number)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0);
        let attempt = (attempt + 1.0).clamp(1.0, u64::MAX as f64) as u64;
        object.insert("attempt".to_owned(), json!(attempt));
    } else {
        store.runs.insert(
            0,
            json!({
                "id": run_id,
                "jobId": job_id,
                "at": at,
                "state": "running",
                "attempt": 1,
                "engine": job.get("engine").and_then(Value::as_str).unwrap_or("full"),
            }),
        );
    }

    Ok(Some(ManualClaim {
        job,
        queue_id,
        run_id,
        claim_token,
    }))
}

fn enqueue_due_jobs(store: &mut ScheduledStore, now_ms: i64) -> Result<usize, MutationError> {
    let mut queued = 0;
    let run_at = format_iso(now_ms).unwrap_or_else(iso_now);
    for job in &mut store.jobs {
        if job.get("status").and_then(Value::as_str) != Some("active") {
            continue;
        }
        let Some(due_at) = job
            .get("nextRunAt")
            .or_else(|| job.get("startAt"))
            .and_then(Value::as_str)
            .and_then(parse_datetime_ms)
        else {
            continue;
        };
        if due_at > now_ms {
            continue;
        }

        let timezone = job
            .get("timezone")
            .and_then(Value::as_str)
            .and_then(|value| Tz::from_str(value).ok())
            .unwrap_or(chrono_tz::UTC);
        let weekdays = parse_stored_weekdays(job);
        let allowed_due = weekdays.as_ref().is_none_or(|days| {
            days.is_empty()
                || local_weekday(due_at, timezone).is_some_and(|day| days.contains(&day))
        }) || job
            .get("startAt")
            .and_then(Value::as_str)
            .and_then(|start_at| {
                next_scheduled_run(
                    start_at,
                    job.get("every").and_then(js_number).unwrap_or(1.0).max(1.0) as u64,
                    job.get("unit").and_then(Value::as_str).unwrap_or("hours"),
                    due_at,
                    timezone,
                    weekdays.as_deref(),
                )
            })
            .and_then(|next| parse_datetime_ms(&next))
            .is_some_and(|next| next <= now_ms);

        if allowed_due
            && !store.queue.iter().any(|item| {
                item.get("jobId").and_then(Value::as_str) == job.get("id").and_then(Value::as_str)
            })
        {
            let id = uuid_v4().map_err(|_| MutationError::Io)?;
            store.queue.push(json!({
                "id": id,
                "jobId": job.get("id"),
                "queuedAt": run_at,
            }));
            queued += 1;
        }

        if let Some(next) = job
            .get("startAt")
            .and_then(Value::as_str)
            .and_then(|start_at| {
                next_scheduled_run(
                    start_at,
                    job.get("every").and_then(js_number).unwrap_or(1.0).max(1.0) as u64,
                    job.get("unit").and_then(Value::as_str).unwrap_or("hours"),
                    now_ms,
                    timezone,
                    weekdays.as_deref(),
                )
            })
        {
            let object = job
                .as_object_mut()
                .expect("validated scheduled job is an object");
            object.insert("nextRunAt".to_owned(), Value::String(next));
            object.insert("updatedAt".to_owned(), Value::String(run_at.clone()));
        }
    }
    Ok(queued)
}

fn manual_claim_is_stale(item: &Value, now_ms: i64) -> bool {
    if item.get("claimToken").is_none() || item.get("claimedAt").is_none() {
        return false;
    }
    item.get("claimedAt")
        .and_then(Value::as_str)
        .and_then(parse_datetime_ms)
        .is_some_and(|claimed| {
            now_ms.saturating_sub(claimed) >= MANUAL_CLAIM_STALE.as_millis() as i64
        })
}

async fn record_manual_completion(
    path: &Path,
    claim: &ManualClaim,
    result: &ManualRunResult,
) -> Result<(), MutationError> {
    let at = iso_now();
    mutate_store(path, |store| {
        let still_claimed = store.queue.iter().any(|item| {
            item.get("id").and_then(Value::as_str) == Some(claim.queue_id.as_str())
                && item.get("claimToken").and_then(Value::as_str)
                    == Some(claim.claim_token.as_str())
        });
        if !still_claimed {
            return Ok(());
        }
        if let Some(job) = store.jobs.iter_mut().find(|job| {
            job.get("id").and_then(Value::as_str) == claim.job.get("id").and_then(Value::as_str)
        }) {
            let object = job.as_object_mut().expect("validated job is an object");
            object.insert("lastRunAt".to_owned(), Value::String(at.clone()));
            object.insert("rolesFoundCount".to_owned(), json!(result.roles_found));
            object.insert("updatedAt".to_owned(), Value::String(at.clone()));
            if result.state == "failed" {
                object.insert(
                    "lastError".to_owned(),
                    Value::String(result.message.clone()),
                );
            } else {
                object.remove("lastError");
            }
        }
        if let Some(run) = store.runs.iter_mut().find(|run| {
            run.get("id").and_then(Value::as_str) == Some(claim.run_id.as_str())
                && run.get("jobId").and_then(Value::as_str)
                    == claim.job.get("id").and_then(Value::as_str)
        }) {
            let object = run.as_object_mut().expect("validated run is an object");
            object.insert("at".to_owned(), Value::String(at.clone()));
            object.insert("durationMs".to_owned(), json!(result.duration_ms));
            object.insert("state".to_owned(), Value::String(result.state.clone()));
            object.insert("attempt".to_owned(), json!(result.attempt));
            object.insert("message".to_owned(), Value::String(result.message.clone()));
            object.insert("rolesFound".to_owned(), json!(result.roles_found));
            object.insert(
                "engine".to_owned(),
                Value::String(job_engine(&claim.job).to_owned()),
            );
        } else {
            store.runs.insert(
                0,
                json!({
                    "id": claim.run_id,
                    "jobId": claim.job.get("id"),
                    "at": at,
                    "durationMs": result.duration_ms,
                    "state": result.state,
                    "attempt": result.attempt,
                    "message": result.message,
                    "rolesFound": result.roles_found,
                    "engine": job_engine(&claim.job),
                }),
            );
        }
        store.queue.retain(|item| {
            !(item.get("id").and_then(Value::as_str) == Some(claim.queue_id.as_str())
                && item.get("claimToken").and_then(Value::as_str)
                    == Some(claim.claim_token.as_str()))
        });
        store.runs.truncate(MAX_MANUAL_RUNS);
        Ok(())
    })
    .await
}

impl JobFields {
    fn to_value(&self) -> Value {
        let mut fields = Map::new();
        fields.insert("name".to_owned(), Value::String(self.name.clone()));
        fields.insert("engine".to_owned(), Value::String(self.engine.clone()));
        fields.insert("unit".to_owned(), Value::String(self.unit.clone()));
        fields.insert("every".to_owned(), json!(self.every));
        fields.insert("timezone".to_owned(), Value::String(self.timezone.clone()));
        fields.insert("startAt".to_owned(), Value::String(self.start_at.clone()));
        fields.insert("filters".to_owned(), self.filters.clone());
        if let Some(minutes) = self.scan_timeout_minutes {
            fields.insert("scanTimeoutMinutes".to_owned(), json!(minutes));
        }
        if let Some(weekdays) = self.weekdays.as_ref() {
            fields.insert("weekdays".to_owned(), json!(weekdays));
        }
        Value::Object(fields)
    }
}

pub(crate) fn store_path(state: &AppState) -> Result<PathBuf, Response> {
    let Some(data_root) = state.data_root.as_deref() else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        ));
    };
    let configured = state.scheduled_jobs_override.clone().or_else(|| {
        env::var("CAREER_OPS_SCHEDULED_JOBS_PATH")
            .ok()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    Ok(match configured {
        Some(path) if path.is_absolute() => path,
        Some(path) => data_root.join(path),
        None => data_root.join("data/scheduled-jobs.json"),
    })
}

fn mutation_error(failure: MutationError, fallback: &str) -> Response {
    match failure {
        MutationError::Validation(message) => error(StatusCode::BAD_REQUEST, &message),
        MutationError::NotFound => error(StatusCode::NOT_FOUND, "Not found"),
        MutationError::Busy => error(StatusCode::CONFLICT, "Scheduled jobs are busy; try again."),
        MutationError::AlreadyRunning => {
            error(StatusCode::CONFLICT, "Scheduled job is already running.")
        }
        MutationError::Unsupported(message) => error(StatusCode::NOT_IMPLEMENTED, &message),
        MutationError::Configuration(message) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
        MutationError::Io | MutationError::InvalidStore => {
            error(StatusCode::INTERNAL_SERVER_ERROR, fallback)
        }
    }
}

async fn mutate_store<T>(
    path: &Path,
    operation: impl FnOnce(&mut ScheduledStore) -> Result<T, MutationError>,
) -> Result<T, MutationError> {
    let lock_path = suffixed_path(path, ".lock");
    match with_directory_lock_timeout(
        lock_path,
        path,
        DEFAULT_TIMEOUT,
        DEFAULT_RETRY,
        DEFAULT_STALE,
        || async {
            let mut store = read_store(path)?;
            let value = operation(&mut store)?;
            write_store(path, &store)?;
            Ok(value)
        },
    )
    .await
    {
        Ok(result) => result,
        Err(NonwaitingLockError::Busy) => Err(MutationError::Busy),
        Err(NonwaitingLockError::Io(_)) => Err(MutationError::Io),
    }
}

fn read_store(path: &Path) -> Result<ScheduledStore, MutationError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(ScheduledStore {
                jobs: Vec::new(),
                runs: Vec::new(),
                queue: Vec::new(),
            });
        }
        Err(_) => return Err(MutationError::Io),
    };
    let decoded = decode_utf8_lossy(&bytes);
    let parsed = serde_json::from_str::<Value>(&decoded)
        .map_err(|error| invalid_store(path, error.to_string()))?;
    let mut object = parsed
        .as_object()
        .cloned()
        .ok_or_else(|| invalid_store(path, "store root must be an object"))?;
    let jobs = read_array(&mut object, "jobs", path)?;
    let runs = read_array(&mut object, "runs", path)?;
    let queue = read_array(&mut object, "queue", path)?;
    let store = ScheduledStore { jobs, runs, queue };
    validate_store(&store).map_err(|message| invalid_store(path, message))?;
    Ok(store)
}

fn read_array(
    object: &mut Map<String, Value>,
    key: &str,
    path: &Path,
) -> Result<Vec<Value>, MutationError> {
    match object.remove(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(values)) => Ok(values),
        Some(_) => Err(invalid_store(path, format!("{key} must be an array"))),
    }
}

fn validate_store(store: &ScheduledStore) -> Result<(), String> {
    for job in &store.jobs {
        let Some(object) = job.as_object() else {
            return Err("Invalid scheduled job identifier".to_owned());
        };
        let id = object.get("id").and_then(Value::as_str).unwrap_or_default();
        if !is_safe_id(id) {
            return Err("Invalid scheduled job identifier".to_owned());
        }
        let status = object
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(status, "active" | "paused" | "deleted") {
            return Err(format!("Invalid status for scheduled job {id}"));
        }
        if !object.get("name").is_some_and(Value::is_string)
            || !object.get("startAt").is_some_and(Value::is_string)
        {
            return Err(format!("Invalid scheduled job {id}"));
        }
        validate_iso_field(
            object.get("startAt"),
            &format!("scheduled job {id}.startAt"),
        )?;
        validate_iso_field(
            object.get("createdAt"),
            &format!("scheduled job {id}.createdAt"),
        )?;
        validate_iso_field(
            object.get("updatedAt"),
            &format!("scheduled job {id}.updatedAt"),
        )?;
        if object.contains_key("nextRunAt") {
            validate_iso_field(
                object.get("nextRunAt"),
                &format!("scheduled job {id}.nextRunAt"),
            )?;
        }
    }
    for run in &store.runs {
        let Some(object) = run.as_object() else {
            return Err("Invalid scheduled run identifier".to_owned());
        };
        if !object
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(is_safe_id)
            || !object
                .get("jobId")
                .and_then(Value::as_str)
                .is_some_and(is_safe_id)
        {
            return Err("Invalid scheduled run identifier".to_owned());
        }
        let state = object
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(
            state,
            "queued" | "running" | "success" | "failed" | "cancelled"
        ) {
            return Err(format!(
                "Invalid state for scheduled run {}",
                object["id"].as_str().unwrap_or_default()
            ));
        }
        validate_iso_field(
            object.get("at"),
            &format!(
                "scheduled run {}.at",
                object["id"].as_str().unwrap_or_default()
            ),
        )?;
    }
    for item in &store.queue {
        let Some(object) = item.as_object() else {
            return Err("Invalid scheduled queue identifier".to_owned());
        };
        if !object
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(is_safe_id)
            || !object
                .get("jobId")
                .and_then(Value::as_str)
                .is_some_and(is_safe_id)
        {
            return Err("Invalid scheduled queue identifier".to_owned());
        }
        validate_iso_field(
            object.get("queuedAt"),
            &format!(
                "scheduled queue item {}.queuedAt",
                object["id"].as_str().unwrap_or_default()
            ),
        )?;
        if object.contains_key("claimToken")
            && !object
                .get("claimToken")
                .and_then(Value::as_str)
                .is_some_and(is_safe_id)
        {
            return Err(format!(
                "Invalid claim token for {}",
                object["id"].as_str().unwrap_or_default()
            ));
        }
        if object.contains_key("claimedAt") {
            validate_iso_field(
                object.get("claimedAt"),
                &format!(
                    "scheduled queue item {}.claimedAt",
                    object["id"].as_str().unwrap_or_default()
                ),
            )?;
        }
    }
    Ok(())
}

fn validate_iso_field(value: Option<&Value>, label: &str) -> Result<(), String> {
    if value
        .and_then(Value::as_str)
        .and_then(parse_datetime_ms)
        .is_none()
    {
        return Err(format!("{label} must be an ISO timestamp"));
    }
    Ok(())
}

fn invalid_store(_path: &Path, _message: impl AsRef<str>) -> MutationError {
    MutationError::InvalidStore
}

fn write_store(path: &Path, store: &ScheduledStore) -> Result<(), MutationError> {
    let mut object = Map::new();
    object.insert("jobs".to_owned(), Value::Array(store.jobs.clone()));
    object.insert("runs".to_owned(), Value::Array(store.runs.clone()));
    object.insert("queue".to_owned(), Value::Array(store.queue.clone()));
    let mut bytes =
        serde_json::to_vec_pretty(&Value::Object(object)).map_err(|_| MutationError::Io)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes).map_err(|_| MutationError::Io)
}

fn parse_job_fields(
    input: &Map<String, Value>,
    base: Option<&Value>,
    now: DateTime<Utc>,
) -> Result<JobFields, String> {
    let fallback_name = base
        .and_then(|job| job.get("name"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("Scheduled scan");
    let raw_name = input.get("name").filter(|value| !value.is_null());
    let name = truncate_utf16(js_string(raw_name, fallback_name), 80);
    let name = js_trim(&name);
    let name = if name.is_empty() {
        fallback_name.to_owned()
    } else {
        name
    };

    let engine = match input.get("engine") {
        None => base
            .and_then(|job| job.get("engine"))
            .and_then(Value::as_str)
            .unwrap_or("full")
            .to_owned(),
        Some(Value::String(value)) if value == "portals" || value == "full" => value.clone(),
        Some(_) => return Err("Invalid scan engine.".to_owned()),
    };
    let fallback_unit = base
        .and_then(|job| job.get("unit"))
        .and_then(Value::as_str)
        .unwrap_or("hours");
    let unit = match input.get("unit") {
        None => fallback_unit.to_owned(),
        Some(Value::String(value)) if matches!(value.as_str(), "minutes" | "hours" | "days") => {
            value.clone()
        }
        Some(_) => return Err("Invalid schedule unit.".to_owned()),
    };
    let fallback_every = base
        .and_then(|job| job.get("every"))
        .and_then(js_number)
        .filter(|value| value.is_finite())
        .unwrap_or(1.0);
    let raw_every = input.get("every");
    let numeric_every = match raw_every {
        None => fallback_every,
        Some(value) => js_number(value).unwrap_or(f64::NAN),
    };
    if !numeric_every.is_finite() {
        return Err("Invalid cadence.".to_owned());
    }
    let minimum = if unit == "minutes" { 15.0 } else { 1.0 };
    let every = (numeric_every + 0.5).floor().clamp(minimum, 10_000.0) as u64;

    let host_tz = local_timezone();
    let fallback_timezone = base
        .and_then(|job| job.get("timezone"))
        .and_then(Value::as_str)
        .unwrap_or_else(|| host_tz.name());
    let raw_timezone = input.get("timezone").filter(|value| !value.is_null());
    let timezone = truncate_utf16(js_string(raw_timezone, fallback_timezone), 80);
    let timezone = if js_trim(&timezone).is_empty() {
        "UTC".to_owned()
    } else {
        js_trim(&timezone)
    };
    let timezone_id = Tz::from_str(&timezone).map_err(|_| "Invalid timezone.".to_owned())?;

    let fallback_start = base
        .and_then(|job| job.get("startAt"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| now.to_rfc3339_opts(SecondsFormat::Millis, true));
    let start_at = match input.get("startAt") {
        None => fallback_start,
        Some(Value::String(value)) => {
            parse_start_value(value, host_tz).ok_or_else(|| "Invalid start time.".to_owned())?
        }
        Some(Value::Number(value)) => value
            .as_f64()
            .filter(|value| value.is_finite() && value.abs() <= 8_640_000_000_000_000.0)
            .and_then(|value| format_iso(value.trunc() as i64))
            .ok_or_else(|| "Invalid start time.".to_owned())?,
        Some(_) => return Err("Invalid start time.".to_owned()),
    };

    let base_filters = base.and_then(|job| job.get("filters"));
    let raw_filters = input.get("filters").and_then(Value::as_object);
    let filters = clean_filters(raw_filters, base_filters);

    let mut scan_timeout_minutes = base
        .and_then(|job| job.get("scanTimeoutMinutes"))
        .and_then(js_number)
        .filter(|value| *value > 0.0 && value.is_finite())
        .map(|value| value as u64);
    match input.get("scanTimeoutMinutes") {
        Some(Value::Null) => scan_timeout_minutes = None,
        Some(value) => {
            let minutes = js_number(value).unwrap_or(f64::NAN);
            if !minutes.is_finite() || minutes <= 0.0 {
                return Err("Invalid scan time limit.".to_owned());
            }
            scan_timeout_minutes = Some((minutes + 0.5).floor().clamp(5.0, 600.0) as u64);
        }
        None => {}
    }

    let weekdays = match input.get("weekdays") {
        Some(value) => clean_weekdays(value)?,
        None => base.and_then(parse_stored_weekdays),
    };
    let now_ms = now.timestamp_millis();
    if !cadence_reaches_weekdays(
        &start_at,
        every,
        &unit,
        now_ms,
        timezone_id,
        weekdays.as_deref(),
    ) {
        return Err("No run of this schedule falls on a selected day. Change the days or the repeat interval.".to_owned());
    }

    Ok(JobFields {
        name,
        engine,
        unit,
        every,
        timezone,
        start_at,
        filters,
        scan_timeout_minutes,
        weekdays,
    })
}

fn clean_filters(raw: Option<&Map<String, Value>>, base: Option<&Value>) -> Value {
    let raw = raw.cloned().unwrap_or_default();
    let base = base.and_then(Value::as_object);
    let mut result = Map::new();
    let preset = match raw.get("preset") {
        None => base
            .and_then(|obj| obj.get("preset"))
            .and_then(Value::as_str),
        Some(Value::String(value)) if value == "china-employers" => Some("china-employers"),
        Some(_) => None,
    };
    if let Some(preset) = preset {
        result.insert("preset".to_owned(), Value::String(preset.to_owned()));
    }
    let employers = match raw.get("employers") {
        Some(Value::Array(values)) => Some(clean_employers(values)),
        _ => base
            .and_then(|obj| obj.get("employers"))
            .and_then(Value::as_array)
            .map(|values| clean_employers(values)),
    };
    if let Some(employers) = employers {
        result.insert("employers".to_owned(), json!(employers));
    }
    for field in [
        "positive",
        "negative",
        "allow",
        "block",
        "blockHard",
        "alwaysAllow",
    ] {
        let value = raw
            .get(field)
            .map(clean_chips)
            .or_else(|| base.and_then(|obj| obj.get(field)).map(clean_chips))
            .unwrap_or_default();
        result.insert(field.to_owned(), json!(value));
    }
    for (field, alias, min, max, fallback) in [
        ("sinceDays", "since", 1.0, 60.0, 7.0),
        ("limitPerAts", "limit", 50.0, 500.0, 150.0),
    ] {
        let value = raw
            .get(field)
            .or_else(|| raw.get(alias))
            .and_then(js_number)
            .filter(|number| number.is_finite())
            .map(|number| (number + 0.5).floor().clamp(min, max))
            .or_else(|| {
                base.and_then(|obj| obj.get(field))
                    .and_then(js_number)
                    .filter(|number| number.is_finite())
            })
            .unwrap_or(fallback);
        let value = if value.fract() == 0.0 {
            json!(value as i64)
        } else {
            json!(value)
        };
        result.insert(field.to_owned(), value);
    }
    let ats = match raw.get("ats") {
        Some(Value::Array(values)) => clean_ats(values),
        Some(_) => ATS_SOURCES
            .iter()
            .map(|value| (*value).to_owned())
            .collect(),
        None => base
            .and_then(|obj| obj.get("ats"))
            .and_then(Value::as_array)
            .map(|values| clean_ats(values))
            .unwrap_or_else(|| {
                ATS_SOURCES
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect()
            }),
    };
    result.insert("ats".to_owned(), json!(ats));
    Value::Object(result)
}

fn clean_chips(value: &Value) -> Vec<String> {
    let items: Vec<&Value> = match value {
        Value::Null => return Vec::new(),
        Value::Array(values) => values.iter().collect(),
        value => vec![value],
    };
    let mut seen = HashSet::new();
    let mut output = Vec::new();
    for item in items {
        let Some(item) = item.as_str() else { continue };
        let item = js_trim(item);
        if item.is_empty() || !item.chars().any(char::is_alphanumeric) {
            continue;
        }
        let key = item
            .nfkc()
            .collect::<String>()
            .to_lowercase()
            .nfkc()
            .collect::<String>();
        if seen.insert(key) {
            output.push(item);
        }
        if output.len() >= 512 {
            break;
        }
    }
    output
}

fn clean_employers(values: &[Value]) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .iter()
        .filter_map(Value::as_str)
        .filter(|value| EMPLOYER_SOURCES.contains(value))
        .filter(|value| seen.insert((*value).to_owned()))
        .map(str::to_owned)
        .collect()
}

fn clean_ats(values: &[Value]) -> Vec<String> {
    let mut seen = HashSet::new();
    let result: Vec<String> = values
        .iter()
        .filter_map(js_string_value)
        .map(|value| value.to_lowercase())
        .filter(|value| ATS_SOURCES.contains(&value.as_str()))
        .filter(|value| seen.insert(value.clone()))
        .collect();
    if result.is_empty() {
        ATS_SOURCES
            .iter()
            .map(|value| (*value).to_owned())
            .collect()
    } else {
        result
    }
}

fn clean_weekdays(value: &Value) -> Result<Option<Vec<u8>>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(values) = value.as_array() else {
        return Err("Invalid weekdays.".to_owned());
    };
    let mut days = Vec::new();
    for value in values {
        let number = js_number(value).unwrap_or(f64::NAN);
        if !number.is_finite() || number.fract() != 0.0 || !(0.0..=6.0).contains(&number) {
            return Err("Invalid weekdays.".to_owned());
        }
        let day = number as u8;
        if !days.contains(&day) {
            days.push(day);
        }
    }
    days.sort_unstable();
    if days.is_empty() || days.len() == 7 {
        Ok(None)
    } else {
        Ok(Some(days))
    }
}

fn parse_stored_weekdays(job: &Value) -> Option<Vec<u8>> {
    let values = job.get("weekdays")?.as_array()?;
    let mut days = Vec::new();
    for value in values {
        let number = value.as_u64()?;
        let day = u8::try_from(number).ok()?;
        if day > 6 {
            return None;
        }
        if !days.contains(&day) {
            days.push(day);
        }
    }
    days.sort_unstable();
    (!days.is_empty() && days.len() < 7).then_some(days)
}

fn js_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => Some(0.0),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        Value::Number(value) => value.as_f64(),
        Value::String(value) => parse_js_number(value),
        Value::Array(values) if values.is_empty() => Some(0.0),
        Value::Array(values) if values.len() == 1 => parse_js_number(&js_string_value(&values[0])?),
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn parse_js_number(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() {
        return Some(0.0);
    }
    match value {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        "NaN" => return Some(f64::NAN),
        _ => {}
    }
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16)
            .ok()
            .map(|number| number as f64);
    }
    if let Some(binary) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        return u64::from_str_radix(binary, 2)
            .ok()
            .map(|number| number as f64);
    }
    if let Some(octal) = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
    {
        return u64::from_str_radix(octal, 8)
            .ok()
            .map(|number| number as f64);
    }
    value.parse().ok()
}

fn js_string(value: Option<&Value>, fallback: &str) -> String {
    value
        .and_then(js_string_value)
        .unwrap_or_else(|| fallback.to_owned())
}

fn js_string_value(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    js_string_value(value).unwrap_or_default()
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    })
}

fn js_trim(value: &str) -> String {
    value
        .trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
        .to_owned()
}

fn truncate_utf16(value: String, limit: usize) -> String {
    let mut output = String::new();
    let mut units = 0;
    for character in value.chars() {
        let size = character.len_utf16();
        if units + size > limit {
            break;
        }
        output.push(character);
        units += size;
    }
    output
}

fn local_timezone() -> Tz {
    env::var("TZ")
        .ok()
        .and_then(|value| Tz::from_str(value.trim().trim_start_matches(':')).ok())
        .or_else(|| {
            iana_time_zone::get_timezone()
                .ok()
                .and_then(|value| Tz::from_str(&value).ok())
        })
        .unwrap_or(chrono_tz::UTC)
}

fn parse_start_value(value: &str, host_tz: Tz) -> Option<String> {
    parse_datetime_ms(value)
        .or_else(|| parse_local_datetime(value).and_then(|local| local_datetime_ms(local, host_tz)))
        .and_then(format_iso)
}

fn parse_datetime_ms(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return Some(date.timestamp_millis());
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Some(date.and_time(NaiveTime::MIN).and_utc().timestamp_millis());
    }
    parse_local_datetime(value).and_then(|local| local_datetime_ms(local, local_timezone()))
}

fn parse_local_datetime(value: &str) -> Option<NaiveDateTime> {
    [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ]
    .iter()
    .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
}

fn local_datetime_ms(value: NaiveDateTime, timezone: Tz) -> Option<i64> {
    let wall_ms = value.and_utc().timestamp_millis();
    let offsets = [-86_400_000_i64, 0, 86_400_000]
        .into_iter()
        .filter_map(|delta| {
            DateTime::<Utc>::from_timestamp_millis(wall_ms.checked_add(delta)?).map(|instant| {
                instant
                    .with_timezone(&timezone)
                    .offset()
                    .fix()
                    .local_minus_utc() as i64
                    * 1_000
            })
        })
        .collect::<HashSet<_>>();
    let candidates: Vec<i64> = offsets
        .iter()
        .filter_map(|offset| wall_ms.checked_sub(*offset))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let matches: Vec<i64> = candidates
        .iter()
        .copied()
        .filter(|candidate| {
            DateTime::<Utc>::from_timestamp_millis(*candidate)
                .map(|instant| instant.with_timezone(&timezone).naive_local() == value)
                .unwrap_or(false)
        })
        .collect();
    Some(
        matches
            .into_iter()
            .min()
            .unwrap_or_else(|| *candidates.iter().max().expect("candidate exists")),
    )
}

fn format_iso(timestamp_ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(timestamp_ms)
        .map(|date| date.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn iso_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn cadence_reaches_weekdays(
    start_at: &str,
    every: u64,
    unit: &str,
    now_ms: i64,
    timezone: Tz,
    weekdays: Option<&[u8]>,
) -> bool {
    weekdays.is_none_or(|weekdays| {
        next_scheduled_run(start_at, every, unit, now_ms, timezone, Some(weekdays)).is_some()
    })
}

fn next_scheduled_run(
    start_at: &str,
    every: u64,
    unit: &str,
    now_ms: i64,
    timezone: Tz,
    weekdays: Option<&[u8]>,
) -> Option<String> {
    let first = parse_datetime_ms(start_at)?;
    let interval = interval_ms(every, unit)?;
    let mut next = next_any_day(first, every, unit, interval, now_ms, timezone)?;
    let Some(weekdays) = weekdays.filter(|values| !values.is_empty()) else {
        return format_iso(next);
    };
    let bound = if timezone.name() == "UTC" {
        skip_bound(every, unit)
    } else {
        skip_bound(every, unit)
            .max(TWO_YEARS_MS / interval + i64::from(TWO_YEARS_MS % interval != 0))
    };
    for skipped in 0..bound {
        if weekdays.contains(&local_weekday(next, timezone)?) {
            return format_iso(next);
        }
        if skipped + 1 == bound {
            return None;
        }
        next = next_any_day(next, every, unit, interval, next, timezone)?;
    }
    None
}

fn interval_ms(every: u64, unit: &str) -> Option<i64> {
    let multiplier = match unit {
        "minutes" => 60_000_i64,
        "hours" => 3_600_000_i64,
        "days" => 86_400_000_i64,
        _ => return None,
    };
    i64::try_from(every).ok()?.checked_mul(multiplier)
}

fn next_any_day(
    first: i64,
    every: u64,
    unit: &str,
    interval: i64,
    now: i64,
    timezone: Tz,
) -> Option<i64> {
    if unit == "days" {
        return next_daily(first, every, now, timezone);
    }
    if first > now {
        return Some(first);
    }
    let elapsed = now.checked_sub(first)?;
    let steps = elapsed.div_euclid(interval).checked_add(1)?;
    first.checked_add(steps.checked_mul(interval)?)
}

fn next_daily(first: i64, every: u64, now: i64, timezone: Tz) -> Option<i64> {
    if first > now {
        return Some(first);
    }
    let start = DateTime::<Utc>::from_timestamp_millis(first)?.with_timezone(&timezone);
    let current = DateTime::<Utc>::from_timestamp_millis(now)?.with_timezone(&timezone);
    let anchor = start.naive_local().with_nanosecond(0)?;
    let local_now = current.naive_local().with_nanosecond(0)?;
    let period_days = i64::try_from(every).ok()?;
    let steps = (local_now.signed_duration_since(anchor).num_milliseconds()
        / (period_days * 86_400_000))
        .max(0);
    let mut step = steps;
    loop {
        let target =
            anchor.checked_add_signed(ChronoDuration::days(period_days.checked_mul(step)?))?;
        let candidate = local_datetime_ms(target, timezone)?;
        if candidate > now {
            return Some(candidate);
        }
        step = step.checked_add(1)?;
    }
}

fn local_weekday(timestamp_ms: i64, timezone: Tz) -> Option<u8> {
    DateTime::<Utc>::from_timestamp_millis(timestamp_ms).map(|date| {
        date.with_timezone(&timezone)
            .weekday()
            .num_days_from_sunday() as u8
    })
}

fn skip_bound(every: u64, unit: &str) -> i64 {
    let amount = every as i64;
    let cycle = if unit == "days" {
        7 / gcd(amount, 7)
    } else {
        let minutes = if unit == "hours" { amount * 60 } else { amount };
        WEEK_MINUTES / gcd(minutes, WEEK_MINUTES)
    };
    2 * cycle
}

fn gcd(mut left: i64, mut right: i64) -> i64 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left.max(1)
}

fn is_safe_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23]
            .into_iter()
            .all(|index| bytes[index] == b'-')
        && bytes.iter().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                true
            } else if index == 14 {
                *byte == b'4'
            } else if index == 19 {
                matches!(byte.to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b')
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn uuid_v4() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

trait WithStatus {
    fn with_status(self, status: StatusCode) -> Response;
}

impl WithStatus for Response {
    fn with_status(mut self, status: StatusCode) -> Response {
        *self.status_mut() = status;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_287_cleans_explore_filter_values() {
        let raw: Map<String, Value> = serde_json::from_value(json!({
            "positive": [" Rust ", "RUST", "---", "C++", 4, "Ｒｕｓｔ"],
            "negative": "entry-level",
            "employers": ["tencent", "tencent", "unknown"],
            "ats": ["LEVER", "bad", "lever"],
            "since": 12.5,
            "limit": "499.6"
        }))
        .unwrap();
        let filters = clean_filters(Some(&raw), None);
        assert_eq!(filters["positive"], json!(["Rust", "C++"]));
        assert_eq!(filters["negative"], json!(["entry-level"]));
        assert_eq!(filters["employers"], json!(["tencent"]));
        assert_eq!(filters["ats"], json!(["lever"]));
        assert_eq!(filters["sinceDays"], json!(13));
        assert_eq!(filters["limitPerAts"], json!(500));
    }

    #[test]
    fn ac_287_timezone_cadence_matches_legacy_dst_and_weekday_rules() {
        let zone = Tz::from_str("America/New_York").unwrap();
        let start = "2026-10-31T13:00:00.000Z";
        assert_eq!(
            next_scheduled_run(
                start,
                1,
                "days",
                parse_datetime_ms(start).unwrap(),
                zone,
                None
            )
            .as_deref(),
            Some("2026-11-01T14:00:00.000Z")
        );
        let chicago = Tz::from_str("America/Chicago").unwrap();
        assert_eq!(
            next_scheduled_run(
                "2026-12-04T12:00:00.000Z",
                1,
                "days",
                parse_datetime_ms("2026-12-04T12:00:00.000Z").unwrap(),
                chicago,
                Some(&[1, 2, 3, 4, 5])
            )
            .as_deref(),
            Some("2026-12-07T12:00:00.000Z")
        );
        assert!(!cadence_reaches_weekdays(
            "2026-12-05T09:00:00.000Z",
            7,
            "days",
            parse_datetime_ms("2026-12-05T10:00:00Z").unwrap(),
            chrono_tz::UTC,
            Some(&[1])
        ));
    }

    #[test]
    fn ac_287_daily_recurrence_matches_legacy_dst_gaps_and_overlaps() {
        for (timezone, start, now, expected) in [
            (
                "Europe/Berlin",
                "2026-03-28T01:30:00Z",
                "2026-03-29T00:45:00Z",
                "2026-03-29T01:30:00.000Z",
            ),
            (
                "America/New_York",
                "2026-03-07T07:30:00Z",
                "2026-03-08T05:00:00Z",
                "2026-03-08T07:30:00.000Z",
            ),
            (
                "Australia/Sydney",
                "2026-10-02T16:30:00Z",
                "2026-10-03T13:00:00Z",
                "2026-10-03T16:30:00.000Z",
            ),
            (
                "Australia/Lord_Howe",
                "2026-10-02T15:45:00Z",
                "2026-10-03T13:00:00Z",
                "2026-10-03T15:45:00.000Z",
            ),
        ] {
            let zone = Tz::from_str(timezone).unwrap();
            assert_eq!(
                next_scheduled_run(
                    start,
                    1,
                    "days",
                    parse_datetime_ms(now).unwrap(),
                    zone,
                    None
                )
                .as_deref(),
                Some(expected),
                "{timezone}"
            );
        }

        let zone = Tz::from_str("Europe/Berlin").unwrap();
        let start = "2026-10-24T00:30:00Z";
        assert_eq!(
            next_scheduled_run(
                start,
                1,
                "days",
                parse_datetime_ms("2026-10-25T00:00:00Z").unwrap(),
                zone,
                None
            )
            .as_deref(),
            Some("2026-10-25T00:30:00.000Z")
        );
        assert_eq!(
            next_scheduled_run(
                start,
                1,
                "days",
                parse_datetime_ms("2026-10-25T00:30:00Z").unwrap(),
                zone,
                None
            )
            .as_deref(),
            Some("2026-10-26T01:30:00.000Z")
        );
    }

    #[test]
    fn ac_287_weekday_search_matches_legacy_long_and_fixed_cadences() {
        let start = "2027-01-04T12:00:00.000Z";
        let next = next_scheduled_run(
            start,
            5_039,
            "minutes",
            parse_datetime_ms(start).unwrap(),
            chrono_tz::UTC,
            Some(&[2]),
        )
        .unwrap();
        assert_eq!(
            local_weekday(parse_datetime_ms(&next).unwrap(), chrono_tz::UTC),
            Some(2)
        );
        assert_eq!(
            (parse_datetime_ms(&next).unwrap() - parse_datetime_ms(start).unwrap())
                / (5_039 * 60_000),
            2_881
        );

        let long_start = "2026-12-07T00:00:00.000Z";
        assert_eq!(
            next_scheduled_run(
                long_start,
                5_041,
                "minutes",
                parse_datetime_ms(long_start).unwrap(),
                chrono_tz::UTC,
                Some(&[2])
            )
            .as_deref(),
            Some("2040-09-25T00:00:00.000Z")
        );

        let saturday = "2026-12-05T09:00:00.000Z";
        let now = parse_datetime_ms("2026-12-05T10:00:00Z").unwrap();
        assert!(
            next_scheduled_run(saturday, 168, "hours", now, chrono_tz::UTC, Some(&[1])).is_none()
        );
        assert_eq!(
            next_scheduled_run(saturday, 84, "hours", now, chrono_tz::UTC, Some(&[2])).as_deref(),
            Some("2026-12-08T21:00:00.000Z")
        );
    }

    #[test]
    fn ac_291_claims_manual_job_and_reclaims_stale_claim() {
        let job_id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let queue_id = "b0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let run_id = "c0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let old_token = "d0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let now = parse_datetime_ms("2026-12-12T12:00:31.000Z").unwrap();
        let previous = parse_datetime_ms("2026-12-12T12:00:00.000Z").unwrap();
        let mut store = ScheduledStore {
            jobs: vec![json!({
                "id": job_id,
                "name": "Manual",
                "status": "paused",
                "engine": "portals",
                "filters": {"positive": ["Engineer"]},
                "startAt": "2026-01-02T03:04:05.000Z",
                "createdAt": "2026-01-02T03:04:05.000Z",
                "updatedAt": "2026-01-02T03:04:05.000Z"
            })],
            runs: vec![json!({
                "id": run_id,
                "jobId": job_id,
                "at": "2026-12-12T12:00:00.000Z",
                "state": "running",
                "attempt": 1
            })],
            queue: vec![json!({
                "id": queue_id,
                "jobId": job_id,
                "queuedAt": "2026-12-12T12:00:00.000Z",
                "claimToken": old_token,
                "claimedAt": "2026-12-12T12:00:00.000Z",
                "runId": run_id
            })],
        };

        assert!(now - previous >= MANUAL_CLAIM_STALE.as_millis() as i64);
        let claim = claim_manual_job(&mut store, job_id, now)
            .unwrap()
            .expect("stale claim should be recovered");
        assert_eq!(claim.queue_id, queue_id);
        assert_eq!(claim.run_id, run_id);
        assert_ne!(claim.claim_token, old_token);
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0]["claimToken"], claim.claim_token);
        assert_eq!(store.queue[0]["runId"], run_id);
        assert_eq!(store.runs[0]["state"], "running");
        assert_eq!(store.runs[0]["attempt"], 2);
        assert_eq!(
            store.runs[0]["message"],
            "Requeued after an interrupted worker."
        );
    }

    #[test]
    fn ac_293_enqueues_due_active_jobs_once_and_advances_cadence() {
        let job_id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let now = parse_datetime_ms("2026-12-12T12:00:00.000Z").unwrap();
        let mut store = ScheduledStore {
            jobs: vec![json!({
                "id": job_id,
                "name": "Hourly scan",
                "status": "active",
                "engine": "portals",
                "every": 1,
                "unit": "hours",
                "timezone": "UTC",
                "startAt": "2026-12-12T10:00:00.000Z",
                "nextRunAt": "2026-12-12T11:00:00.000Z",
                "createdAt": "2026-12-12T10:00:00.000Z",
                "updatedAt": "2026-12-12T10:00:00.000Z"
            })],
            runs: Vec::new(),
            queue: Vec::new(),
        };

        assert_eq!(enqueue_due_jobs(&mut store, now).unwrap(), 1);
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0]["jobId"], job_id);
        assert_eq!(store.jobs[0]["nextRunAt"], "2026-12-12T13:00:00.000Z");
        assert_eq!(enqueue_due_jobs(&mut store, now).unwrap(), 0);
        assert_eq!(store.queue.len(), 1);
    }

    #[test]
    fn ac_293_skips_disallowed_weekday_until_an_allowed_run_is_due() {
        let job_id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let saturday = parse_datetime_ms("2026-12-05T10:00:00.000Z").unwrap();
        let mut store = ScheduledStore {
            jobs: vec![json!({
                "id": job_id,
                "name": "Monday scan",
                "status": "active",
                "engine": "portals",
                "every": 1,
                "unit": "days",
                "timezone": "UTC",
                "weekdays": [1],
                "startAt": "2026-12-05T09:00:00.000Z",
                "nextRunAt": "2026-12-05T09:00:00.000Z",
                "createdAt": "2026-12-05T09:00:00.000Z",
                "updatedAt": "2026-12-05T09:00:00.000Z"
            })],
            runs: Vec::new(),
            queue: Vec::new(),
        };

        assert_eq!(enqueue_due_jobs(&mut store, saturday).unwrap(), 0);
        assert!(store.queue.is_empty());
        assert_eq!(store.jobs[0]["nextRunAt"], "2026-12-07T09:00:00.000Z");
    }

    #[test]
    fn ac_293_only_enqueues_active_jobs_that_are_due() {
        let now = parse_datetime_ms("2026-12-12T12:00:00.000Z").unwrap();
        let due = "2026-12-12T11:00:00.000Z";
        let future = "2026-12-12T13:00:00.000Z";
        let active_id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let paused_id = "b0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let deleted_id = "c0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let future_id = "d0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let make_job = |id: &str, status: &str, next_run: &str| {
            json!({
                "id": id,
                "name": "Scan",
                "status": status,
                "engine": "portals",
                "every": 1,
                "unit": "hours",
                "timezone": "UTC",
                "startAt": due,
                "nextRunAt": next_run,
                "createdAt": due,
                "updatedAt": due
            })
        };
        let mut store = ScheduledStore {
            jobs: vec![
                make_job(active_id, "active", due),
                make_job(paused_id, "paused", due),
                make_job(deleted_id, "deleted", due),
                make_job(future_id, "active", future),
            ],
            runs: Vec::new(),
            queue: Vec::new(),
        };

        assert_eq!(enqueue_due_jobs(&mut store, now).unwrap(), 1);
        assert_eq!(store.queue.len(), 1);
        assert_eq!(store.queue[0]["jobId"], active_id);
        assert_eq!(store.jobs[3]["nextRunAt"], future);
    }

    #[test]
    fn ac_293_selects_only_unclaimed_active_portal_queue_items() {
        let full_id = "a0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let busy_id = "b0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let portal_id = "c0b1c2d3-e4f5-4a67-89ab-cdef01234567";
        let now = parse_datetime_ms("2026-12-12T12:00:00.000Z").unwrap();
        let store = ScheduledStore {
            jobs: vec![
                json!({"id": full_id, "status": "active", "engine": "full"}),
                json!({"id": busy_id, "status": "active", "engine": "portals"}),
                json!({"id": portal_id, "status": "active", "engine": "portals"}),
            ],
            runs: Vec::new(),
            queue: vec![
                json!({"id": "d0b1c2d3-e4f5-4a67-89ab-cdef01234567", "jobId": full_id}),
                json!({
                    "id": "e0b1c2d3-e4f5-4a67-89ab-cdef01234567",
                    "jobId": busy_id,
                    "claimToken": "f0b1c2d3-e4f5-4a67-89ab-cdef01234567",
                    "claimedAt": "2026-12-12T11:59:59.000Z"
                }),
                json!({"id": "901b1c2d-e4f5-4a67-89ab-cdef01234567", "jobId": portal_id}),
            ],
        };

        assert_eq!(
            next_due_portal_job_id(&store, now).as_deref(),
            Some(portal_id)
        );
        assert!(store.queue[0].get("claimToken").is_none());
    }

    #[test]
    fn ac_291_keeps_job_filter_overlay_and_timeout_rules() {
        let base: YamlValue = serde_yaml_ng::from_str(
            "title_filter:\n  positive: [Engineer]\n  negative: [contract]\n  seniority_boost: [staff]\ntitle_filter_full:\n  positive: [Lead]\n  negative: [principal]\nlocation_filter:\n  allow: [US]\n  block: [India]\n  block_hard: [China]\n  always_allow: [Remote]\njob_boards: []\n",
        )
        .unwrap();
        let job = json!({
            "filters": {
                "positive": ["Architect"],
                "negative": [],
                "allow": [],
                "block": ["Canada"],
                "blockHard": [],
                "alwaysAllow": ["Worldwide"],
                "sinceDays": 12
            }
        });
        let rendered = render_job_portals(&base, &job).unwrap();
        let overlay: YamlValue = serde_yaml_ng::from_str(&rendered).unwrap();
        let config = overlay.as_mapping().unwrap();
        let title = config
            .get(YamlValue::String("title_filter".to_owned()))
            .and_then(YamlValue::as_mapping)
            .unwrap();
        assert_eq!(
            yaml_string_list(title.get(YamlValue::String("positive".to_owned()))),
            ["Architect"]
        );
        assert_eq!(
            yaml_string_list(title.get(YamlValue::String("negative".to_owned()))),
            ["contract"]
        );
        assert_eq!(
            yaml_string_list(title.get(YamlValue::String("seniority_boost".to_owned()))),
            ["staff"]
        );
        let full = config
            .get(YamlValue::String("title_filter_full".to_owned()))
            .and_then(YamlValue::as_mapping)
            .unwrap();
        assert_eq!(
            yaml_string_list(full.get(YamlValue::String("positive".to_owned()))),
            ["Architect"]
        );
        assert_eq!(
            yaml_string_list(full.get(YamlValue::String("negative".to_owned()))),
            ["principal"]
        );
        let location = config
            .get(YamlValue::String("location_filter".to_owned()))
            .and_then(YamlValue::as_mapping)
            .unwrap();
        assert_eq!(
            yaml_string_list(location.get(YamlValue::String("allow".to_owned()))),
            ["US"]
        );
        assert_eq!(
            yaml_string_list(location.get(YamlValue::String("block".to_owned()))),
            ["Canada"]
        );
        assert_eq!(
            yaml_string_list(location.get(YamlValue::String("block_hard".to_owned()))),
            ["China"]
        );
        assert_eq!(
            yaml_string_list(location.get(YamlValue::String("always_allow".to_owned()))),
            ["Worldwide"]
        );
        assert_eq!(
            config.get(YamlValue::String("max_posting_age_days".to_owned())),
            Some(&YamlValue::Number(12.into()))
        );

        assert_eq!(
            scheduled_scan_timeout(&json!({"scanTimeoutMinutes": 90})),
            Duration::from_secs(90 * 60)
        );
        assert_eq!(
            scheduled_scan_timeout(&json!({"scanTimeoutMinutes": 1})),
            Duration::from_secs(5 * 60)
        );
        assert_eq!(
            scheduled_scan_timeout(&json!({"scanTimeoutMinutes": 900})),
            Duration::from_secs(600 * 60)
        );
    }

    #[test]
    fn ac_291_maps_native_feed_results_to_persistence_offers() {
        let posted_at = chrono::DateTime::parse_from_rfc3339("2026-12-11T08:30:00Z")
            .unwrap()
            .timestamp_millis();
        let offers = scheduled_scan_offers(&[json!({
            "provider": "remotive",
            "jobs": [{
                "url": "https://jobs.example.test/123",
                "company": "Example Company",
                "title": "Platform Engineer",
                "location": "Remote",
                "postedAt": posted_at
            }]
        })]);
        assert_eq!(
            offers,
            [json!({
                "url": "https://jobs.example.test/123",
                "company": "Example Company",
                "title": "Platform Engineer",
                "location": "Remote",
                "source": "remotive",
                "postedAt": "2026-12-11"
            })]
        );

        for invalid_posted_at in [0_i64, -1_i64] {
            let offers = scheduled_scan_offers(&[json!({
                "provider": "remotive",
                "jobs": [{
                    "url": "https://jobs.example.test/123",
                    "postedAt": invalid_posted_at
                }]
            })]);
            assert!(offers[0].get("postedAt").is_none());
        }
    }
}
