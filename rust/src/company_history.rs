use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use axum::{
    Json,
    extract::State,
    http::{Request, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
};
use chrono::{Local, NaiveDate};
use regex::Regex;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::{
    AppState,
    followups::{self, parse_applied_date_for_seed},
    followups_log::{FollowupsLockError, read_object, with_pipeline_lock},
    profile::{parse_yaml, profile_path},
    storage::{atomic_write, decode_utf8_lossy},
    tracker::{self, Application},
};

const DEFAULT_SILENCE_WINDOW_DAYS: f64 = 28.0;
const STALE_AFTER_DAYS: i64 = 365;
const REPOST_WINDOW_DAYS: i64 = 90;
const MIN_REPOST_SPAN_DAYS: i64 = 1;

const EXPLANATION_LINE: &str = "high-volume inboxes, evergreen requisitions, re-opened searches, and your own unlogged responses all produce these patterns — facts, not verdicts";
const AGGREGATOR_LINE: &str = "marked `aggregator: true` in portals.yml — a multi-employer board, so the same title is a different employer's job; posting churn was not evaluated for this company, not found absent";

#[derive(Clone, Debug)]
struct ScanRow {
    url: String,
    date: NaiveDate,
    date_str: String,
    title: String,
    company: String,
    status: String,
    normalized_company: String,
}

#[derive(Clone, Debug)]
struct Cluster {
    company: String,
    role: String,
    repost_count: usize,
    first_seen: String,
    last_seen: String,
    days_span: i64,
    appearances: Vec<Appearance>,
}

#[derive(Clone, Debug)]
struct Appearance {
    url: String,
    date: String,
    title: String,
}

#[derive(Default)]
struct Sources {
    tracker_loaded: bool,
    tracker_rows: Vec<Application>,
    followups_loaded: bool,
    followup_counts: HashMap<i64, usize>,
    followup_unjoinable: usize,
    scan_loaded: bool,
    clusters: Vec<Cluster>,
    aggregators: HashMap<String, Vec<String>>,
}

#[derive(Clone, Copy, Default)]
struct ReportOptions {
    silence_window_days: Option<f64>,
    include_stale: bool,
}

#[derive(Default)]
struct SourceOverrides {
    followups: Option<PathBuf>,
    scan_history: Option<PathBuf>,
}

pub async fn get(State(state): State<AppState>, request: Request<axum::body::Body>) -> Response {
    let query = parse_query(request.uri().query());
    let company = query.get("company").cloned().unwrap_or_default();
    let company = sanitize_company(&company);
    if company.is_empty() {
        return Json(json!({"available": false, "reason": "no-company", "card": null}))
            .into_response();
    }

    let options = match report_options(&query) {
        Ok(options) => options,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };

    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let source_overrides = match source_overrides(&query, data_root) {
        Ok(overrides) => overrides,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let sources = match load_sources(
        &state,
        data_root,
        code_root,
        Some(&company),
        &source_overrides,
    ) {
        Ok(sources) => sources,
        // The legacy adapter returned its generic "unparseable" response when
        // a source read made the child script exit before it printed JSON.
        Err(()) => {
            return Json(json!({
                "available": false,
                "reason": "unparseable",
                "card": null,
            }))
            .into_response();
        }
    };
    let card = select_card(&sources, &company, code_root, options);
    Json(json!({"available": true, "reason": null, "card": card})).into_response()
}

pub async fn get_cards(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
) -> Response {
    let query = parse_query(request.uri().query());
    let options = match report_options(&query) {
        Ok(options) => options,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let source_overrides = match source_overrides(&query, data_root) {
        Ok(overrides) => overrides,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let sources = match load_sources(&state, data_root, code_root, None, &source_overrides) {
        Ok(sources) => sources,
        Err(()) => {
            return Json(json!({
                "available": false,
                "reason": "unparseable",
                "report": null,
            }))
            .into_response();
        }
    };
    let report = build_full_report(&sources, code_root, options);
    Json(json!({"available": true, "reason": null, "report": report})).into_response()
}

pub async fn get_signals(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
) -> Response {
    let query = parse_query(request.uri().query());
    let options = match report_options(&query) {
        Ok(options) => options,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let source_overrides = match source_overrides(&query, data_root) {
        Ok(overrides) => overrides,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let sources = match load_sources(&state, data_root, code_root, None, &source_overrides) {
        Ok(sources) => sources,
        Err(()) => {
            return Json(json!({
                "available": false,
                "reason": "unparseable",
                "records": [],
                "warnings": [],
            }))
            .into_response();
        }
    };
    let report = build_full_report(&sources, code_root, options);
    let (records, warnings) = build_signals(
        &report,
        data_root,
        state.profile_override.as_deref(),
        options,
    );
    Json(json!({
        "available": true,
        "reason": null,
        "records": records,
        "warnings": warnings,
    }))
    .into_response()
}

pub async fn get_reposts(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
) -> Response {
    let query = parse_query(request.uri().query());
    let window_days = safe_repost_option(query.get("windowDays").map(String::as_str), 90);
    let min_span_days = safe_repost_option(query.get("minSpanDays").map(String::as_str), 1);
    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let path = scan_history_path(data_root, code_root);
    match repost_report(&state, data_root, &path, window_days, min_span_days) {
        Ok(report) => {
            Json(json!({"available": true, "reason": null, "report": report})).into_response()
        }
        Err(()) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scan history read failed",
        ),
    }
}

pub async fn post_reposts(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
) -> Response {
    let body = match read_object(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(retain_days) = body.get("retainDays").and_then(positive_integer_value) else {
        return error(
            StatusCode::BAD_REQUEST,
            "retainDays must be a positive whole number",
        );
    };
    let dry_run = match body.get("dryRun") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return error(StatusCode::BAD_REQUEST, "dryRun must be a boolean"),
    };
    let window_days = body
        .get("windowDays")
        .map(|value| safe_repost_option_value(value, 90))
        .unwrap_or(90);
    let min_span_days = body
        .get("minSpanDays")
        .map(|value| safe_repost_option_value(value, 1))
        .unwrap_or(1);
    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let path = scan_history_path(data_root, code_root);

    let retention = if !path.exists() {
        json!({
            "totalRows": 0,
            "pruned": [],
            "keptRows": 0,
            "changed": false,
            "dryRun": dry_run,
            "backupPath": null,
        })
    } else {
        let timeout = env_duration("CAREER_OPS_PIPELINE_LOCK_TIMEOUT_MS", 8_000);
        let retry = env_duration("CAREER_OPS_PIPELINE_LOCK_RETRY_MS", 80);
        match with_pipeline_lock(&path, timeout, retry, || {
            prune_scan_history(&path, retain_days, dry_run)
        })
        .await
        {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) | Err(FollowupsLockError::Io(_)) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "scan history retention failed",
                );
            }
            Err(FollowupsLockError::Busy) => {
                return (
                    StatusCode::CONFLICT,
                    [(RETRY_AFTER, "5")],
                    Json(json!({"error": "scan history is being written; retry shortly", "code": "busy"})),
                )
                    .into_response();
            }
        }
    };
    let report = match repost_report(&state, data_root, &path, window_days, min_span_days) {
        Ok(report) => report,
        Err(()) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "scan history read failed",
            );
        }
    };
    Json(json!({
        "ok": true,
        "retention": retention,
        "report": report,
    }))
    .into_response()
}

fn repost_report(
    state: &AppState,
    data_root: &Path,
    scan_path: &Path,
    window_days: i64,
    min_span_days: i64,
) -> Result<Value, ()> {
    let rows = match fs::read(scan_path) {
        Ok(bytes) => parse_scan_history(&decode_utf8_lossy(&bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Err(()),
    };
    let aggregators = load_aggregators(&portals_path(state, data_root));
    let clusters = detect_reposts(&rows, &aggregators, window_days, min_span_days);
    let cluster_values: Vec<Value> = clusters
        .iter()
        .map(|cluster| {
            json!({
                "company": cluster.company,
                "role": cluster.role,
                "repostCount": cluster.repost_count,
                "firstSeen": cluster.first_seen,
                "lastSeen": cluster.last_seen,
                "daysSpan": cluster.days_span,
                "appearances": cluster.appearances.iter().map(|appearance| json!({
                    "url": appearance.url,
                    "date": appearance.date,
                    "title": appearance.title,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(json!({
        "metadata": {
            "windowDays": window_days,
            "minSpanDays": min_span_days,
            "totalRows": rows.len(),
            "aggregatorCompanies": aggregators.len(),
            "clusters": clusters.len(),
        },
        "clusters": cluster_values,
    }))
}

struct PrunePlan {
    keep_indexes: Vec<usize>,
    pruned: Vec<Value>,
    total_rows: usize,
    kept_rows: usize,
}

fn prune_scan_history(path: &Path, retain_days: f64, dry_run: bool) -> std::io::Result<Value> {
    let bytes = fs::read(path)?;
    let plan = plan_scan_history_prune(&bytes, retain_days, Local::now().date_naive());
    let changed = !dry_run && !plan.pruned.is_empty();
    let backup_path = if changed {
        let backup = suffixed_path(path, ".bak");
        atomic_write(&backup, &bytes)?;
        let replacement = rebuild_scan_history_bytes(&bytes, &plan.keep_indexes);
        atomic_write(path, &replacement)?;
        Some(backup.to_string_lossy().into_owned())
    } else {
        None
    };
    Ok(json!({
        "totalRows": plan.total_rows,
        "pruned": plan.pruned,
        "keptRows": plan.kept_rows,
        "changed": changed,
        "dryRun": dry_run,
        "backupPath": backup_path,
    }))
}

fn plan_scan_history_prune(bytes: &[u8], retain_days: f64, today: NaiveDate) -> PrunePlan {
    let lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    let mut keep_indexes = Vec::new();
    let mut pruned = Vec::new();
    let mut total_rows = 0usize;
    let mut first_content_line = true;
    for (index, bytes) in lines.iter().enumerate() {
        let line = decode_utf8_lossy(bytes);
        if line.trim().is_empty() {
            keep_indexes.push(index);
            continue;
        }
        if first_content_line {
            first_content_line = false;
            if line.trim_start().to_ascii_lowercase().starts_with("url\t") {
                keep_indexes.push(index);
                continue;
            }
        }
        total_rows += 1;
        let Some(row) = parse_scan_history(&line).into_iter().next() else {
            keep_indexes.push(index);
            continue;
        };
        if row.url.trim().is_empty()
            || matches!(
                row.status.as_str(),
                "skipped_invalid_url" | "skipped_blocked_host"
            )
            || row.status.starts_with("cooldown:")
        {
            keep_indexes.push(index);
            continue;
        }
        let age_days = today.signed_duration_since(row.date).num_days();
        if age_days as f64 > retain_days {
            pruned.push(json!({
                "url": row.url.trim(),
                "status": row.status,
                "firstSeen": row.date_str.trim(),
                "ageDays": age_days,
            }));
        } else {
            keep_indexes.push(index);
        }
    }
    let kept_rows = total_rows.saturating_sub(pruned.len());
    PrunePlan {
        keep_indexes,
        pruned,
        total_rows,
        kept_rows,
    }
}

fn rebuild_scan_history_bytes(bytes: &[u8], keep_indexes: &[usize]) -> Vec<u8> {
    let lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    let mut output = Vec::new();
    for &index in keep_indexes {
        let Some(line) = lines.get(index) else {
            continue;
        };
        output.extend_from_slice(line);
        if index < lines.len().saturating_sub(1) {
            output.push(b'\n');
        }
    }
    output
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn safe_repost_option(value: Option<&str>, fallback: i64) -> i64 {
    let Some(value) = value.map(str::trim) else {
        return fallback;
    };
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return fallback;
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|value| *value <= 9_007_199_254_740_991)
        .map_or(fallback, |value| value as i64)
}

fn safe_repost_option_value(value: &Value, fallback: i64) -> i64 {
    if let Some(value) = value.as_str() {
        return safe_repost_option(Some(value), fallback);
    }
    let Some(number) = value.as_u64() else {
        return fallback;
    };
    if number > 9_007_199_254_740_991 {
        fallback
    } else {
        number as i64
    }
}

fn positive_integer_value(value: &Value) -> Option<f64> {
    let number = value.as_f64()?;
    (number.is_finite() && number.fract() == 0.0 && number > 0.0).then_some(number)
}

fn env_duration(name: &str, fallback_ms: u64) -> Duration {
    let millis = env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|millis| millis.is_finite() && *millis > 0.0 && *millis <= 3_600_000.0)
        .unwrap_or(fallback_ms as f64);
    Duration::from_secs_f64(millis / 1_000.0)
}

fn parse_query(query: Option<&str>) -> HashMap<String, String> {
    let mut values = HashMap::new();
    if let Some(query) = query {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            values
                .entry(key.into_owned())
                .or_insert_with(|| value.into_owned());
        }
    }
    values
}

fn report_options(query: &HashMap<String, String>) -> Result<ReportOptions, String> {
    let silence_window_days = match query.get("silenceWindowDays") {
        Some(value)
            if !value.is_empty()
                && value.bytes().all(|byte| byte.is_ascii_digit())
                && value.parse::<u64>().is_ok_and(|days| days > 0) =>
        {
            Some(value.parse::<u64>().expect("validated silence window") as f64)
        }
        Some(_) => return Err("silenceWindowDays must be a positive integer".to_owned()),
        None => None,
    };
    let include_stale = query
        .get("includeStale")
        .is_some_and(|value| matches!(value.as_str(), "1" | "true"));
    Ok(ReportOptions {
        silence_window_days,
        include_stale,
    })
}

fn source_overrides(
    query: &HashMap<String, String>,
    data_root: &Path,
) -> Result<SourceOverrides, String> {
    Ok(SourceOverrides {
        followups: query
            .get("followupsPath")
            .map(|value| resolve_source_override(data_root, value, "followupsPath"))
            .transpose()?,
        scan_history: query
            .get("scanHistoryPath")
            .map(|value| resolve_source_override(data_root, value, "scanHistoryPath"))
            .transpose()?,
    })
}

fn resolve_source_override(data_root: &Path, value: &str, name: &str) -> Result<PathBuf, String> {
    if value.trim().is_empty() {
        return Err(format!("{name} must be a non-empty path"));
    }
    let root =
        fs::canonicalize(data_root).map_err(|_| "selected data root is unavailable".to_owned())?;
    let requested = PathBuf::from(value);
    let candidate = if requested.is_absolute() {
        requested
    } else {
        data_root.join(requested)
    };
    let resolved = fs::canonicalize(&candidate)
        .map_err(|_| format!("{name} must name an existing file under the selected data root"))?;
    if !resolved.starts_with(&root) || !resolved.is_file() {
        return Err(format!(
            "{name} must resolve to a regular file inside the selected data root"
        ));
    }
    Ok(resolved)
}

fn sanitize_company(raw: &str) -> String {
    let trimmed = raw.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    let cleaned: String = trimmed
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '\0'))
        .collect();
    let mut result = String::new();
    let mut units = 0usize;
    for ch in cleaned.chars() {
        let next = ch.len_utf16();
        if units + next > 120 {
            // JavaScript String.slice can bisect a surrogate pair. Passing that
            // lone surrogate through argv becomes U+FFFD in Node's UTF-8
            // process boundary, so preserve the same observable text here.
            if units == 119 && next == 2 {
                result.push('\u{fffd}');
            }
            break;
        }
        result.push(ch);
        units += next;
    }
    result
}

fn load_sources(
    state: &AppState,
    data_root: &Path,
    code_root: &Path,
    query_company: Option<&str>,
    source_overrides: &SourceOverrides,
) -> Result<Sources, ()> {
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let tracker_text = read_optional_text(&tracker_path)?;
    let mut sources = Sources {
        tracker_loaded: tracker_text.is_some(),
        tracker_rows: tracker_text
            .as_deref()
            .map(|text| tracker::parse_applications(text, data_root, code_root))
            .unwrap_or_default(),
        ..Sources::default()
    };

    let followups_path = source_overrides.followups.clone().unwrap_or_else(|| {
        state.followups_override.as_deref().map_or_else(
            || data_root.join("data").join("follow-ups.md"),
            |path| {
                if path.is_absolute() {
                    path.to_owned()
                } else {
                    code_root.join(path)
                }
            },
        )
    });
    if let Some(text) = read_optional_text(&followups_path)? {
        sources.followups_loaded = true;
        sources.followup_counts = followups::followup_counts_by_app_num(&text);
        sources.followup_unjoinable = followups::unjoinable_company_count(&text);
    }

    let scan_path = source_overrides
        .scan_history
        .clone()
        .unwrap_or_else(|| scan_history_path(data_root, code_root));
    let scan_text = read_optional_text(&scan_path)?;
    sources.scan_loaded = scan_text.is_some();
    sources.aggregators = load_aggregators(&portals_path(state, data_root));
    if let Some(text) = scan_text {
        let rows = parse_scan_history(&text);
        let scoped = query_company.map_or(rows.clone(), |company| {
            rows_touching_company(&rows, company)
        });
        sources.clusters = detect_reposts(
            &scoped,
            &sources.aggregators,
            REPOST_WINDOW_DAYS,
            MIN_REPOST_SPAN_DAYS,
        );
    }
    Ok(sources)
}

fn read_optional_text(path: &Path) -> Result<Option<String>, ()> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(decode_utf8_lossy(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn scan_history_path(data_root: &Path, code_root: &Path) -> PathBuf {
    if let Some(value) = env::var("CAREER_OPS_SCAN_HISTORY")
        .ok()
        .filter(|value| !value.is_empty())
    {
        let path = PathBuf::from(value);
        return if path.is_absolute() {
            path
        } else {
            code_root.join(path)
        };
    }
    data_root.join("data").join("scan-history.tsv")
}

fn portals_path(state: &AppState, data_root: &Path) -> PathBuf {
    let override_path = state.portals_override.clone().or_else(|| {
        env::var("CAREER_OPS_PORTALS")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
    });
    match override_path {
        Some(path) if path.is_absolute() => path,
        Some(path) => env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path),
        None => data_root.join("portals.yml"),
    }
}

fn default_silence_window(code_root: &Path) -> f64 {
    let path = code_root.join("templates/benchmarks.yml");
    let Ok(bytes) = fs::read(path) else {
        return DEFAULT_SILENCE_WINDOW_DAYS;
    };
    let Ok(doc) = parse_yaml(&decode_utf8_lossy(&bytes)) else {
        return DEFAULT_SILENCE_WINDOW_DAYS;
    };
    let range = yaml_get(yaml_get(Some(&doc), "days_first_response"), "range_days")
        .and_then(YamlValue::as_sequence);
    let Some(upper) = range
        .and_then(|values| values.get(1))
        .and_then(yaml_number)
        .filter(|value| value.is_finite() && *value > 0.0)
    else {
        return DEFAULT_SILENCE_WINDOW_DAYS;
    };
    upper * 2.0
}

fn load_aggregators(path: &Path) -> HashMap<String, Vec<String>> {
    let mut result = HashMap::<String, Vec<String>>::new();
    let Ok(bytes) = fs::read(path) else {
        return result;
    };
    let Ok(doc) = parse_yaml(&decode_utf8_lossy(&bytes)) else {
        return result;
    };
    for section in ["tracked_companies", "job_boards"] {
        let Some(entries) = yaml_get(Some(&doc), section).and_then(YamlValue::as_sequence) else {
            continue;
        };
        for entry in entries {
            if yaml_get(Some(entry), "aggregator").and_then(YamlValue::as_bool) != Some(true) {
                continue;
            }
            let Some(name) = yaml_get(Some(entry), "name")
                .and_then(YamlValue::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let key = company_key(name, "");
            if !key.is_empty() {
                result.entry(key).or_default().push(name.to_owned());
            }
        }
    }
    result
}

fn yaml_get<'a>(value: Option<&'a YamlValue>, key: &str) -> Option<&'a YamlValue> {
    value?.as_mapping()?.get(YamlValue::String(key.to_owned()))
}

fn yaml_number(value: &YamlValue) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_i64().map(|number| number as f64))
        .or_else(|| value.as_u64().map(|number| number as f64))
}

fn parse_scan_history(content: &str) -> Vec<ScanRow> {
    let lines: Vec<&str> = content.split('\n').collect();
    let has_header = lines
        .first()
        .is_some_and(|line| line.trim_start().to_ascii_lowercase().starts_with("url\t"));
    let mut rows = Vec::new();
    for line in lines.into_iter().skip(usize::from(has_header)) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        let cells: Vec<String> = line.split('\t').map(unescape_formula_cell).collect();
        if cells.len() <= 4 {
            continue;
        }
        let url = cells.first().map_or("", String::as_str).trim();
        let date_str = cells.get(1).map_or("", String::as_str).trim();
        let title = cells.get(3).map_or("", String::as_str).trim();
        let company = cells.get(4).map_or("", String::as_str).trim();
        let raw_status = cells.get(5).map_or("", String::as_str);
        let status = raw_status.trim();
        let date = match followups::parse_date(date_str) {
            Some(date) if !url.is_empty() => date,
            _ => continue,
        };
        rows.push(ScanRow {
            url: url.to_owned(),
            date,
            date_str: date_str.to_owned(),
            title: title.to_owned(),
            company: company.to_owned(),
            status: if raw_status.is_empty() {
                "added"
            } else {
                status
            }
            .to_owned(),
            normalized_company: cells.get(11).cloned().unwrap_or_default().trim().to_owned(),
        });
    }
    rows
}

fn unescape_formula_cell(raw: &str) -> String {
    let Some(rest) = raw.strip_prefix('\'') else {
        return raw.to_owned();
    };
    if matches!(
        rest.trim_start_matches('\'').chars().next(),
        Some('=' | '+' | '-' | '@')
    ) {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

fn rows_touching_company(rows: &[ScanRow], company: &str) -> Vec<ScanRow> {
    let card_key = normalize_company(company);
    let card_stripped_key = company_key(company, "");
    let mut groups = Vec::<Vec<&ScanRow>>::new();
    let mut indexes = HashMap::<String, usize>::new();
    for row in rows {
        let identity = format!(
            "{}\0{}",
            company_key(&row.company, &row.normalized_company),
            extract_cjk_legal_forms(&row.company).unwrap_or_default()
        );
        let index = *indexes.entry(identity).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(row);
    }
    let mut kept = Vec::new();
    for group in groups {
        let touches = group.iter().any(|row| {
            normalize_company(&row.company) == card_key
                || companies_match_ignoring_corporate_form(&row.company, company)
                || (card_stripped_key == company_key(&row.company, &row.normalized_company)
                    && !has_conflicting_cjk_form(&row.company, company))
        });
        if touches {
            kept.extend(group.into_iter().cloned());
        }
    }
    kept
}

fn select_card(
    sources: &Sources,
    requested: &str,
    code_root: &Path,
    options: ReportOptions,
) -> Value {
    let requested_key = normalize_company(requested);
    let tracker_groups = tracker_groups(&sources.tracker_rows);
    let mut cluster_groups = HashMap::<String, Vec<&Cluster>>::new();
    let mut cluster_names = HashMap::<String, String>::new();
    for cluster in &sources.clusters {
        let key = normalize_company(&cluster.company);
        if key.is_empty() {
            continue;
        }
        cluster_names
            .entry(key.clone())
            .or_insert_with(|| cluster.company.clone());
        cluster_groups.entry(key).or_default().push(cluster);
    }

    let mut card_names = HashMap::<String, String>::new();
    for (key, rows) in &tracker_groups {
        if let Some(row) = rows.first() {
            card_names.insert(key.clone(), row.company.clone());
        }
    }
    for (key, name) in &cluster_names {
        card_names
            .entry(key.clone())
            .or_insert_with(|| name.clone());
    }
    for names in sources.aggregators.values() {
        for name in names {
            let key = normalize_company(name);
            if !key.is_empty() {
                card_names.entry(key).or_insert_with(|| name.clone());
            }
        }
    }

    let selected_key = if card_names.contains_key(&requested_key) {
        Some(requested_key.clone())
    } else {
        let variants: Vec<&String> = card_names
            .iter()
            .filter(|(_, name)| companies_match_ignoring_corporate_form(name, requested))
            .map(|(key, _)| key)
            .collect();
        (variants.len() == 1).then(|| variants[0].clone())
    };

    let Some(key) = selected_key else {
        let aggregator = is_aggregator(requested, &sources.aggregators);
        let churn = if !sources.scan_loaded {
            "no-scan-data"
        } else if aggregator {
            "aggregator-not-evaluated"
        } else {
            "none-detected"
        };
        return json!({
            "company": requested,
            "key": requested_key,
            "responsiveness": {"label": "no-history", "facts": []},
            "postingChurn": {"label": churn, "clusters": []},
            "explanations": if aggregator && sources.scan_loaded { vec![AGGREGATOR_LINE] } else { Vec::<&str>::new() },
            "metadata": {"sources": source_status(sources)},
        });
    };

    let display = card_names
        .get(&key)
        .map(String::as_str)
        .unwrap_or(requested);
    let now = Local::now().date_naive();
    let silence_window = options
        .silence_window_days
        .unwrap_or_else(|| default_silence_window(code_root));
    let aliases = followups::load_state_aliases(code_root);
    let facts = tracker_groups
        .get(&key)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            responsiveness_fact(row, &sources.followup_counts, &aliases, now, silence_window)
        })
        .collect::<Vec<_>>();
    let mut facts = facts;
    facts.sort_by_key(|fact| fact["num"].as_i64().unwrap_or_default());
    let any_silent_fact = facts.iter().any(|fact| fact.get("silentDays").is_some());
    let has_silent = facts.iter().any(|fact| {
        fact.get("silentDays").is_some()
            && (options.include_stale || fact.get("stale") != Some(&Value::Bool(true)))
    });
    let has_responded = facts.iter().any(|fact| {
        fact.get("outcome").is_some()
            && (options.include_stale || fact.get("stale") != Some(&Value::Bool(true)))
    });
    let responsiveness_label = match (has_silent, has_responded) {
        (true, true) => "mixed",
        (true, false) => "silent-on-you",
        (false, true) => "responded-before",
        (false, false) => "no-history",
    };
    let responsiveness = json!({
        "label": responsiveness_label,
        "facts": facts,
        "medianResponseDays": null,
    });

    let aggregator = is_aggregator(display, &sources.aggregators);
    let clusters = cluster_groups.get(&key).cloned().unwrap_or_default();
    let churn_label = if !sources.scan_loaded {
        "no-scan-data"
    } else if aggregator {
        "aggregator-not-evaluated"
    } else if clusters.is_empty() {
        "none-detected"
    } else {
        "reposts-detected"
    };
    let churn_clusters: Vec<Value> = clusters
        .iter()
        .map(|cluster| {
            json!({
                "role": cluster.role,
                "repostCount": cluster.repost_count,
                "daysSpan": cluster.days_span,
                "lastSeen": cluster.last_seen,
            })
        })
        .collect();
    let mut explanations = Vec::<&str>::new();
    if any_silent_fact {
        explanations.push(EXPLANATION_LINE);
    }
    if aggregator && sources.scan_loaded {
        explanations.push(AGGREGATOR_LINE);
    }
    json!({
        "company": display,
        "key": key,
        "responsiveness": responsiveness,
        "postingChurn": {"label": churn_label, "clusters": churn_clusters},
        "explanations": explanations,
        "metadata": {"sources": source_status(sources)},
    })
}

fn source_status(sources: &Sources) -> Value {
    json!({
        "tracker": sources.tracker_loaded,
        "followups": sources.followups_loaded,
        "scanHistory": sources.scan_loaded,
        "statusLog": false,
    })
}

fn build_full_report(sources: &Sources, code_root: &Path, options: ReportOptions) -> Value {
    let mut names = HashMap::<String, String>::new();
    for row in &sources.tracker_rows {
        let key = normalize_company(&row.company);
        if !key.is_empty() {
            names.entry(key).or_insert_with(|| row.company.clone());
        }
    }
    for cluster in &sources.clusters {
        let key = normalize_company(&cluster.company);
        if !key.is_empty() {
            names.entry(key).or_insert_with(|| cluster.company.clone());
        }
    }
    for name in sources.aggregators.values().flatten() {
        let key = normalize_company(name);
        if !key.is_empty() {
            names.entry(key).or_insert_with(|| name.clone());
        }
    }

    let mut companies: Vec<String> = names.into_values().collect();
    companies.sort_by(|left, right| {
        left.to_lowercase()
            .cmp(&right.to_lowercase())
            .then_with(|| left.cmp(right))
    });
    let mut cards = Vec::with_capacity(companies.len());
    let mut aged_applied = Vec::new();
    for company in companies {
        let mut card = select_card(sources, &company, code_root, options);
        if let Some(object) = card.as_object_mut() {
            object.remove("metadata");
        }
        if let Some(facts) = card
            .get("responsiveness")
            .and_then(|value| value.get("facts"))
            .and_then(Value::as_array)
        {
            let name = card
                .get("company")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            for fact in facts {
                if fact.get("silentDays").is_some() {
                    aged_applied.push(json!({
                        "num": fact.get("num").cloned().unwrap_or(Value::Null),
                        "company": name,
                        "silentDays": fact.get("silentDays").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
        cards.push(card);
    }
    aged_applied.sort_by(|left, right| {
        right["silentDays"]
            .as_i64()
            .unwrap_or_default()
            .cmp(&left["silentDays"].as_i64().unwrap_or_default())
    });

    let unjoinable_tracker = sources
        .tracker_rows
        .iter()
        .filter(|row| normalize_company(&row.company).is_empty())
        .count();
    let unjoinable_clusters = sources
        .clusters
        .iter()
        .filter(|cluster| normalize_company(&cluster.company).is_empty())
        .count();
    let silence_window = options
        .silence_window_days
        .unwrap_or_else(|| default_silence_window(code_root));
    json!({
        "metadata": {
            "silenceWindowDays": silence_window,
            "staleAfterDays": STALE_AFTER_DAYS,
            "companies": cards.len(),
            "aggregatorCompanies": sources.aggregators.len(),
            "sources": source_status(sources),
        },
        "hygiene": {"agedApplied": aged_applied},
        "companies": cards,
        "dataQuality": {
            "unjoinable": unjoinable_tracker + sources.followup_unjoinable + unjoinable_clusters,
        },
    })
}

fn build_signals(
    report: &Value,
    data_root: &Path,
    profile_override: Option<&Path>,
    options: ReportOptions,
) -> (Vec<Value>, Vec<String>) {
    let region = resolve_region(&profile_path(data_root, profile_override));
    let emitted_by = format!("career-ops v{}", env!("CARGO_PKG_VERSION"));
    let mut records = Vec::new();
    let mut warnings = Vec::new();
    for card in report
        .get("companies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if card
            .pointer("/responsiveness/label")
            .and_then(Value::as_str)
            != Some("silent-on-you")
        {
            continue;
        }
        let key = card.get("key").and_then(Value::as_str).unwrap_or_default();
        let Some(region) = region.as_deref() else {
            warnings.push(format!(
                "region could not be resolved from config/profile.yml — signal not emitted for {key}."
            ));
            continue;
        };
        let silent_facts: Vec<&Value> = card
            .pointer("/responsiveness/facts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|fact| {
                fact.get("silentDays").is_some()
                    && (options.include_stale || fact.get("stale") != Some(&Value::Bool(true)))
                    && fact
                        .get("appliedDate")
                        .and_then(Value::as_str)
                        .is_some_and(|date| followups::parse_date(date).is_some())
            })
            .collect();
        if silent_facts.is_empty() {
            continue;
        }
        let anchor = silent_facts
            .iter()
            .copied()
            .max_by_key(|fact| {
                fact.get("appliedDate")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            })
            .expect("nonempty silent facts");
        let applied_date = anchor
            .get("appliedDate")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if applied_date.len() < 7 {
            continue;
        }
        let observed_at = &applied_date[..7];
        let source = format!("no-response-friction|{key}|{observed_at}");
        let source_hash = format!("sha256:{:x}", Sha256::digest(source.as_bytes()));
        let posting_channel = match anchor.get("via").and_then(Value::as_str).map(str::trim) {
            Some(value) if !value.is_empty() && value == "—" => "direct-employer",
            Some(value) if !value.is_empty() => "staffing-agency",
            _ => "unknown",
        };
        records.push(json!({
            "schemaVersion": 1,
            "companyKey": key,
            "region": region,
            "signalType": "no-response-friction",
            "detail": null,
            "severity": if silent_facts.len() >= 2 { "pattern" } else { "single" },
            "sourceDetector": "company-history",
            "sourceHash": source_hash,
            "observedAt": observed_at,
            "emittedBy": emitted_by,
            "postingChannel": posting_channel,
        }));
    }
    records.sort_by(|left, right| {
        let left = left["companyKey"].as_str().unwrap_or_default();
        let right = right["companyKey"].as_str().unwrap_or_default();
        left.to_lowercase()
            .cmp(&right.to_lowercase())
            .then_with(|| left.cmp(right))
    });
    (records, warnings)
}

fn resolve_region(profile_file: &Path) -> Option<String> {
    let bytes = fs::read(profile_file).ok()?;
    let profile = parse_yaml(&decode_utf8_lossy(&bytes)).ok()?;
    let country = yaml_get(yaml_get(Some(&profile), "location"), "country")
        .and_then(YamlValue::as_str)?
        .trim();
    if country.is_empty() {
        return None;
    }
    let country_key = country.to_lowercase();
    let mapped = match country_key.as_str() {
        "canada" => Some("north-america/canada"),
        "united states" | "united states of america" | "usa" | "us" => {
            Some("north-america/united-states")
        }
        "mexico" => Some("north-america/mexico"),
        "united kingdom" | "uk" => Some("europe/united-kingdom"),
        "germany" => Some("europe/germany"),
        "austria" => Some("europe/austria"),
        "switzerland" => Some("europe/switzerland"),
        "france" => Some("europe/france"),
        "belgium" => Some("europe/belgium"),
        "luxembourg" => Some("europe/luxembourg"),
        "japan" => Some("asia/japan"),
        "india" => Some("asia/india"),
        "turkey" => Some("asia/turkey"),
        "china" => Some("asia/china"),
        "saudi arabia" => Some("middle-east/saudi-arabia"),
        "uae" | "united arab emirates" => Some("middle-east/united-arab-emirates"),
        "qatar" => Some("middle-east/qatar"),
        "australia" => Some("oceania/australia"),
        "new zealand" => Some("oceania/new-zealand"),
        _ => None,
    };
    mapped
        .map(str::to_owned)
        .or_else(|| slugify(country).map(|slug| format!("unmapped/{slug}")))
}

fn slugify(value: &str) -> Option<String> {
    let mut slug = String::new();
    let mut separator = false;
    for ch in value.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(ch);
            separator = false;
        } else {
            separator = true;
        }
    }
    (!slug.is_empty()).then_some(slug)
}

fn tracker_groups(rows: &[Application]) -> HashMap<String, Vec<&Application>> {
    let mut groups = HashMap::<String, Vec<&Application>>::new();
    for row in rows {
        let key = normalize_company(&row.company);
        if !key.is_empty() {
            groups.entry(key).or_default().push(row);
        }
    }
    groups
}

fn responsiveness_fact(
    row: &Application,
    followup_counts: &HashMap<i64, usize>,
    aliases: &HashMap<String, String>,
    today: NaiveDate,
    silence_window: f64,
) -> Option<Value> {
    let num = row.n.parse::<i64>().ok()?;
    let status = followups::normalize_status(&row.status, aliases);
    if status == "applied" {
        let note_date = parse_applied_date_for_seed(&row.notes)
            .filter(|date| followups::is_real_calendar_date(date));
        let (applied_date, date_basis) = match note_date {
            Some(date) => (date, "notes"),
            None => (row.date.clone(), "evaluation-date"),
        };
        let date = followups::parse_date(&applied_date)?;
        let silent_days = today.signed_duration_since(date).num_days();
        if (silent_days as f64) < silence_window {
            return None;
        }
        let followups_sent = followup_counts.get(&num).copied().unwrap_or_default();
        return Some(json!({
            "num": num,
            "appliedDate": applied_date,
            "status": row.status,
            "silentDays": silent_days,
            "followupsSent": followups_sent,
            "confidence": if followups_sent >= 1 { "confirmed-by-followups" } else { "unconfirmed" },
            "stale": silent_days > STALE_AFTER_DAYS,
            "via": if row.via_present { Value::String(row.via.clone()) } else { Value::Null },
            "dateBasis": date_basis,
            "clearInstruction": format!("if they actually responded, node set-status.mjs --row {num} <state> --on <response-date> clears this"),
        }));
    }

    let outcome = match status.as_str() {
        "responded" => Some("Responded"),
        "assessment" => Some("Assessment"),
        "interview" => Some("Interview"),
        "offer" => Some("Offer"),
        "hired" => Some("Hired"),
        "rejected" => Some("Rejected"),
        _ => None,
    }?;
    let evaluation_date = followups::parse_date(&row.date).map(|date| {
        (
            row.date.as_str(),
            today.signed_duration_since(date).num_days() > STALE_AFTER_DAYS,
        )
    });
    let mut fact = json!({
        "num": num,
        "outcome": outcome,
        "stale": evaluation_date.is_some_and(|(_, stale)| stale),
    });
    if let Some((date, _)) = evaluation_date {
        fact["date"] = json!(date);
        fact["dateBasis"] = json!("evaluation-date");
    }
    if status == "rejected" {
        fact["note"] = json!("a rejection is an answer");
    }
    Some(fact)
}

fn detect_reposts(
    rows: &[ScanRow],
    aggregators: &HashMap<String, Vec<String>>,
    window_days: i64,
    min_span_days: i64,
) -> Vec<Cluster> {
    let valid: Vec<&ScanRow> = rows
        .iter()
        .filter(|row| {
            row.status == "added"
                && !row.url.trim().is_empty()
                && !row.company.trim().is_empty()
                && !row.title.trim().is_empty()
        })
        .collect();
    let mut companies = Vec::<Vec<&ScanRow>>::new();
    let mut company_keys = Vec::<String>::new();
    let mut company_indexes = HashMap::<String, usize>::new();
    for row in valid {
        let key = company_key(&row.company, &row.normalized_company);
        let index = *company_indexes.entry(key.clone()).or_insert_with(|| {
            companies.push(Vec::new());
            company_keys.push(key);
            companies.len() - 1
        });
        companies[index].push(row);
    }
    let mut clusters = Vec::new();
    for company_key in company_keys {
        let group = &companies[company_indexes[&company_key]];
        let candidates: Vec<&ScanRow> = if let Some(flagged) = aggregators.get(&company_key) {
            group
                .iter()
                .copied()
                .filter(|row| {
                    flagged
                        .iter()
                        .all(|name| has_conflicting_cjk_form(&row.company, name))
                })
                .collect()
        } else {
            group.clone()
        };
        if candidates.len() < 2 {
            continue;
        }
        let mut title_groups = Vec::<Vec<&ScanRow>>::new();
        let mut title_indexes = HashMap::<String, usize>::new();
        for row in candidates {
            let identity = format!(
                "{}\0{}",
                title_identity_key(&row.title),
                source_host(&row.url)
            );
            let index = *title_indexes.entry(identity).or_insert_with(|| {
                title_groups.push(Vec::new());
                title_groups.len() - 1
            });
            title_groups[index].push(row);
        }
        for title_group in title_groups {
            for partition in partition_by_cjk_form(title_group) {
                if partition.len() < 2 {
                    continue;
                }
                let mut ordered = partition;
                ordered.sort_by_key(|row| row.date);
                let mut window = Vec::<&ScanRow>::new();
                for row in ordered {
                    if let Some(first) = window.first()
                        && row.date.signed_duration_since(first.date).num_days() > window_days
                    {
                        if window.len() >= 2
                            && let Some(cluster) =
                                build_cluster(&window, window_days, min_span_days)
                        {
                            clusters.push(cluster);
                        }
                        window.retain(|candidate| {
                            row.date.signed_duration_since(candidate.date).num_days() <= window_days
                        });
                    }
                    window.push(row);
                }
                if window.len() >= 2
                    && let Some(cluster) = build_cluster(&window, window_days, min_span_days)
                {
                    clusters.push(cluster);
                }
            }
        }
    }
    clusters.sort_by(|left, right| right.last_seen.cmp(&left.last_seen));
    clusters
}

fn partition_by_cjk_form(group: Vec<&ScanRow>) -> Vec<Vec<&ScanRow>> {
    let forms: HashSet<String> = group
        .iter()
        .filter_map(|row| extract_cjk_legal_forms(&row.company))
        .collect();
    if forms.len() <= 1 {
        return vec![group];
    }
    let mut buckets = Vec::<Vec<&ScanRow>>::new();
    let mut indexes = HashMap::<String, usize>::new();
    for row in group {
        let key = extract_cjk_legal_forms(&row.company).unwrap_or_default();
        let index = *indexes.entry(key).or_insert_with(|| {
            buckets.push(Vec::new());
            buckets.len() - 1
        });
        buckets[index].push(row);
    }
    buckets
}

fn build_cluster(rows: &[&ScanRow], window_days: i64, min_span_days: i64) -> Option<Cluster> {
    let mut earliest_by_url = HashMap::<&str, usize>::new();
    let mut unique = Vec::<&ScanRow>::new();
    for row in rows {
        if let Some(index) = earliest_by_url.get(row.url.as_str()).copied() {
            if row.date < unique[index].date {
                unique[index] = row;
            }
        } else {
            earliest_by_url.insert(&row.url, unique.len());
            unique.push(row);
        }
    }
    if unique.len() < 2 {
        return None;
    }
    unique.sort_by_key(|row| row.date);
    let first = *unique.first()?;
    let last = *unique.last()?;
    let span = last.date.signed_duration_since(first.date).num_days();
    if span < min_span_days || span > window_days {
        return None;
    }
    Some(Cluster {
        company: rows.first()?.company.clone(),
        role: last.title.clone(),
        repost_count: unique.len(),
        first_seen: first.date_str.clone(),
        last_seen: last.date_str.clone(),
        days_span: span,
        appearances: unique
            .iter()
            .map(|row| Appearance {
                url: row.url.clone(),
                date: row.date_str.clone(),
                title: row.title.clone(),
            })
            .collect(),
    })
}

fn normalize_company(raw: &str) -> String {
    let normalized: String = raw
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .chars()
        .filter(|ch| *ch != '\u{0307}')
        .map(|ch| {
            if ch.is_alphanumeric() || is_combining_mark(ch) {
                ch
            } else {
                ' '
            }
        })
        .collect();
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn company_key(company: &str, stored: &str) -> String {
    if !stored.trim().is_empty() {
        let stripped = strip_cjk_edge_forms(stored.trim());
        return if stripped.is_empty() {
            stored.trim().to_owned()
        } else {
            stripped
        };
    }
    let normalized = normalize_company_name(company);
    if !normalized.is_empty() {
        normalized
    } else if !company.trim().is_empty() {
        company.trim().to_lowercase()
    } else {
        String::new()
    }
}

pub(crate) fn normalize_company_name(raw: &str) -> String {
    let normalized: String = raw
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .replace("&", " and ");
    let normalized = remove_parenthetical_text(&normalized);
    let normalized: String = normalized
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || is_combining_mark(ch) {
                ch
            } else {
                ' '
            }
        })
        .collect();
    let mut key = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut changed = true;
    while changed {
        changed = false;
        let stripped = strip_cjk_edge_forms(&key);
        if stripped != key {
            key = stripped;
            changed = true;
        }
        if let Some((stem, suffix)) = key.rsplit_once(' ')
            && legal_suffixes().contains(&suffix)
        {
            key = stem.to_owned();
            changed = true;
        }
    }
    for descriptor in generic_descriptors() {
        if let Some(stem) = key.strip_suffix(&format!(" {descriptor}")) {
            key = strip_cjk_edge_forms(stem.trim());
            break;
        }
    }
    key
}

fn remove_parenthetical_text(raw: &str) -> String {
    let mut output = String::new();
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => output.push(ch),
            _ => {}
        }
    }
    output
}

fn strip_cjk_edge_forms(raw: &str) -> String {
    let mut key = raw.trim().to_owned();
    loop {
        let before = key.clone();
        for form in cjk_forms() {
            if let Some(rest) = key.strip_prefix(form) {
                key = rest.trim_start().to_owned();
            }
            if let Some(rest) = key.strip_suffix(form) {
                key = rest.trim_end().to_owned();
            }
        }
        for form in ["(株)", "(有)", "(同)", "(資)", "(名)"] {
            if let Some(rest) = key.strip_prefix(form) {
                key = rest.trim_start().to_owned();
            }
            if let Some(rest) = key.strip_suffix(form) {
                key = rest.trim_end().to_owned();
            }
        }
        if key == before {
            break;
        }
    }
    key
}

fn extract_cjk_legal_forms(raw: &str) -> Option<String> {
    let pre = raw.nfkc().collect::<String>().to_lowercase();
    let mut forms = Vec::new();
    for (short, full) in [
        ("(株)", "株式会社"),
        ("(有)", "有限会社"),
        ("(同)", "合同会社"),
        ("(資)", "合資会社"),
        ("(名)", "合名会社"),
    ] {
        if pre.starts_with(short) || pre.ends_with(short) {
            forms.push(full);
        }
    }
    for form in cjk_forms() {
        if pre.starts_with(form) || pre.ends_with(form) {
            forms.push(form);
        }
    }
    forms.sort_unstable();
    forms.dedup();
    (!forms.is_empty()).then(|| forms.join("|"))
}

fn has_conflicting_cjk_form(left: &str, right: &str) -> bool {
    matches!(
        (extract_cjk_legal_forms(left), extract_cjk_legal_forms(right)),
        (Some(a), Some(b)) if a != b
    )
}

fn cjk_forms() -> &'static [&'static str] {
    &["株式会社", "合同会社", "有限会社", "合資会社", "合名会社"]
}

fn legal_suffixes() -> &'static HashSet<&'static str> {
    static VALUES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    VALUES.get_or_init(|| {
        [
            "incorporated",
            "inc",
            "corporation",
            "corp",
            "company",
            "co",
            "limited",
            "ltd",
            "llc",
            "llp",
            "lp",
            "plc",
            "pc",
            "apc",
            "gmbh",
            "ag",
            "kgaa",
            "mbh",
            "ug",
            "sas",
            "sarl",
            "eurl",
            "snc",
            "scs",
            "sca",
            "sa",
            "spa",
            "srl",
            "ltda",
            "saa",
            "sl",
            "sll",
            "slu",
            "bv",
            "nv",
            "cv",
            "ab",
            "as",
            "oy",
            "oyj",
            "kf",
            "sf",
            "aps",
            "se",
            "jsc",
            "pjsc",
            "zao",
            "ooo",
            "doo",
            "kft",
            "rt",
            "zrt",
            "pty",
            "pte",
            "pvt",
            "sdn",
            "bhd",
        ]
        .into_iter()
        .collect()
    })
}

fn generic_descriptors() -> &'static [&'static str] {
    &[
        "group",
        "holdings",
        "technologies",
        "technology",
        "solutions",
        "canada",
        "international",
    ]
}

pub(crate) fn companies_match_ignoring_corporate_form(left: &str, right: &str) -> bool {
    let left = normalize_company(&left.replace('&', " and "));
    let right = normalize_company(&right.replace('&', " and "));
    let left: Vec<&str> = left.split_whitespace().collect();
    let right: Vec<&str> = right.split_whitespace().collect();
    let (stem, full) = if left.len() <= right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    if stem.is_empty() || stem.len() == full.len() || stem.concat().chars().count() < 3 {
        return false;
    }
    if !stem.iter().zip(full.iter()).all(|(a, b)| a == b) {
        return false;
    }
    collapse_initialisms(&full[stem.len()..])
        .iter()
        .all(|word| {
            legal_suffixes().contains(word.as_str())
                || generic_descriptors().contains(&word.as_str())
        })
}

fn collapse_initialisms(words: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut run = String::new();
    for word in words {
        if word.chars().count() == 1 {
            run.push_str(word);
        } else {
            if !run.is_empty() {
                out.push(std::mem::take(&mut run));
            }
            out.push((*word).to_owned());
        }
    }
    if !run.is_empty() {
        out.push(run);
    }
    out
}

fn title_identity_key(raw: &str) -> String {
    let raw = raw.trim();
    let decomposed: String = raw.nfd().filter(|ch| !is_nonspacing_mark(*ch)).collect();
    let chars: Vec<char> = decomposed.chars().collect();
    let mut rewritten = String::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        let lower = ch.to_ascii_lowercase();
        if matches!(lower, 'c' | 'f') && chars.get(index + 1..index + 3) == Some(&['+', '+']) {
            rewritten.push(' ');
            rewritten.push(lower);
            rewritten.push_str("pp ");
            index += 3;
            continue;
        }
        if matches!(lower, 'c' | 'f') && chars.get(index + 1) == Some(&'#') {
            let mut next = index + 2;
            while chars.get(next).is_some_and(|ch| ch.is_whitespace()) {
                next += 1;
            }
            let has_digits = chars.get(next).is_some_and(|ch| ch.is_ascii_digit());
            let previous = index.checked_sub(1).and_then(|i| chars.get(i));
            let camel_hump = previous.is_some_and(|prev| prev.is_lowercase()) && ch.is_uppercase();
            let token_start = previous.is_none_or(|prev| !prev.is_alphabetic()) || camel_hump;
            if !has_digits || token_start {
                rewritten.push(' ');
                rewritten.push(lower);
                rewritten.push_str("sharp ");
                index += 2;
                continue;
            }
        }
        rewritten.push(ch);
        index += 1;
    }
    let mut words = HashSet::new();
    let mut current = String::new();
    for ch in rewritten.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            words.insert(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.insert(current);
    }
    if words.is_empty() {
        raw.to_lowercase()
    } else {
        let mut words: Vec<String> = words.into_iter().collect();
        words.sort();
        words.join(" ")
    }
}

fn source_host(raw: &str) -> String {
    let Ok(url) = Url::parse(raw) else {
        return raw.to_owned();
    };
    let Some(host) = url.host_str() else {
        return raw.to_owned();
    };
    let host = host.to_ascii_lowercase().trim_end_matches('.').to_owned();
    if [
        "boards.greenhouse.io",
        "job-boards.greenhouse.io",
        "job-boards.eu.greenhouse.io",
        "greenhouse.io",
    ]
    .contains(&host.as_str())
    {
        return "greenhouse.io".to_owned();
    }
    let mut labels: Vec<&str> = host.split('.').collect();
    let regional_site = labels.len() > 2
        && labels[0].len() == 2
        && labels[0].bytes().all(|byte| byte.is_ascii_lowercase())
        && ["linkedin.com", "indeed.com"].contains(&labels[1..].join(".").as_str());
    if labels.len() > 2 && (labels[0] == "www" || regional_site) {
        labels.remove(0);
    }
    labels.join(".")
}

fn is_aggregator(company: &str, aggregators: &HashMap<String, Vec<String>>) -> bool {
    let normalized = normalize_company_name(company);
    let key = if normalized.is_empty() {
        company.trim().to_lowercase()
    } else {
        normalized
    };
    let Some(names) = aggregators.get(&key) else {
        return false;
    };
    names
        .iter()
        .any(|name| !has_conflicting_cjk_form(company, name))
}

fn is_combining_mark(ch: char) -> bool {
    static MARK: OnceLock<Regex> = OnceLock::new();
    MARK.get_or_init(|| Regex::new(r"^\p{M}$").expect("valid mark regex"))
        .is_match(&ch.to_string())
}

fn is_nonspacing_mark(ch: char) -> bool {
    static MARK: OnceLock<Regex> = OnceLock::new();
    MARK.get_or_init(|| Regex::new(r"^\p{Mn}$").expect("valid nonspacing-mark regex"))
        .is_match(&ch.to_string())
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
