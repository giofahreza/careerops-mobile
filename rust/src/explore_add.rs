use std::{
    collections::HashSet,
    env, fs,
    fs::OpenOptions,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{
    Json,
    body::to_bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::NaiveDate;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use url::Url;

use crate::{
    AppState,
    company_history::normalize_company_name,
    fingerprint_core,
    followups_log::{self, FollowupsLockError},
    inbox_skip::{self, SectionKind},
    listing_fingerprint, posting_urls,
    storage::{atomic_write_durable, decode_utf8_lossy},
    workplace_policy,
};

const PIPELINE_SKELETON: &str = "# Pipeline — Pending URLs\n\nPaste job URLs below as `- [ ] {url}` then run `/career-ops pipeline`.\n\n## Pending\n\n## Processed\n";
const SCAN_HISTORY_HEADER: &str = "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\tlisting_key\tcloses_at\temployment_type\tnormalized_location\twork_mode\tmetro\n";
const OBSERVATIONAL_STATUSES: &[&str] = &[
    "skipped_title",
    "skipped_location",
    "skipped_age",
    "skipped_no_apply_control",
    "skipped_content",
    "skipped_visa",
    "skipped_country_eligibility",
    "skipped_experience",
];

fn pipeline_path(data_root: &Path, code_root: &Path) -> PathBuf {
    configured_path(
        "CAREER_OPS_PIPELINE",
        data_root,
        code_root,
        "data/pipeline.md",
    )
}

fn scan_history_path(data_root: &Path, code_root: &Path) -> PathBuf {
    configured_path(
        "CAREER_OPS_SCAN_HISTORY",
        data_root,
        code_root,
        "data/scan-history.tsv",
    )
}

fn configured_path(name: &str, data_root: &Path, code_root: &Path, default: &str) -> PathBuf {
    let Some(value) = env::var(name).ok().filter(|value| !value.is_empty()) else {
        return data_root.join(default);
    };
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        code_root.join(path)
    }
}

#[derive(Clone, Debug)]
struct Offer {
    url: String,
    company: String,
    title: String,
    title_is_string: bool,
    location: String,
    location_is_string: bool,
    source: String,
    description: Option<String>,
    salary: Option<Value>,
    listing_identity: Option<Value>,
    trust_score: Option<Value>,
    trust_flags: Vec<String>,
    years_label: Option<String>,
    requisition_id: Option<String>,
    language: Option<String>,
    closes_at: Option<String>,
    employment_type: Option<String>,
    note: Option<String>,
    posted_at: Option<String>,
    geography_evidence: Option<Value>,
}

impl Offer {
    fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let url = object.get("url")?.as_str()?;
        if !url
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
            && !url
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        {
            return None;
        }

        let source = if truthy(object.get("source")) {
            js_string(object.get("source"))
        } else if truthy(object.get("ats")) {
            js_string(object.get("ats"))
        } else {
            "explorer".to_owned()
        };
        let raw_location = object.get("location");
        Some(Self {
            url: url.to_owned(),
            company: js_string(object.get("company")),
            title: js_string(object.get("title")),
            title_is_string: object.get("title").is_some_and(Value::is_string),
            location: if truthy(raw_location) {
                js_string(raw_location)
            } else {
                String::new()
            },
            location_is_string: raw_location.is_some_and(Value::is_string),
            source,
            description: object
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            salary: object
                .get("salary")
                .filter(|value| value.is_object())
                .cloned(),
            listing_identity: object.get("listingIdentity").cloned(),
            trust_score: object
                .get("trustScore")
                .filter(|value| value.is_number())
                .cloned(),
            trust_flags: object
                .get("trustFlags")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            years_label: object
                .get("years")
                .and_then(|value| value.get("label"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            requisition_id: object
                .get("requisitionId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            language: object
                .get("language")
                .and_then(Value::as_str)
                .map(str::to_owned),
            closes_at: object
                .get("closesAt")
                .and_then(Value::as_str)
                .map(str::to_owned),
            employment_type: object
                .get("employmentType")
                .and_then(Value::as_str)
                .map(str::to_owned),
            note: object
                .get("note")
                .filter(|value| truthy(Some(value)))
                .and_then(Value::as_str)
                .map(str::to_owned),
            posted_at: object.get("postedAt").and_then(valid_posted_date),
            geography_evidence: object
                .get("geographyEvidence")
                .filter(|value| truthy(Some(value)))
                .cloned(),
        })
    }

    fn posting_url(&self) -> Option<String> {
        let token = self.url.split_whitespace().next()?;
        let url = Url::parse(token).ok()?;
        matches!(url.scheme(), "http" | "https").then(|| token.to_owned())
    }

    fn key(&self) -> Option<String> {
        posting_urls::canonical_job_key(self.posting_url()?.as_str())
    }

    fn listing_key(&self) -> Option<String> {
        self.listing_identity
            .as_ref()
            .and_then(listing_fingerprint::listing_key_from_value)
    }

    fn pipeline_row(&self) -> Option<String> {
        let raw_url = self.posting_url()?;
        let url = escape_pipeline_url(&strip_tracking_params(&raw_url));
        let company = sanitize_markdown_field(&self.company);
        let title = sanitize_markdown_field(&self.title);
        let mut row = format!("- [ ] {url} | {company} | {title}");
        let location = if self.location_is_string {
            sanitize_markdown_field(&self.location)
        } else {
            String::new()
        };
        let compensation = format_compensation(self.salary.as_ref());
        if !compensation.is_empty() {
            row.push_str(" | ");
            row.push_str(&location);
            row.push_str(" | ");
            row.push_str(&compensation);
        } else if !location.is_empty() {
            row.push_str(" | ");
            row.push_str(&location);
        }
        if let Some(posted_at) = &self.posted_at {
            row.push_str(" | posted: ");
            row.push_str(posted_at);
        }
        if let Some(trust) = self.trust_segment() {
            row.push_str(" | ");
            row.push_str(&trust);
        }
        if let Some(years) = self.years_label.as_deref() {
            row.push_str(" | yrs: ");
            row.push_str(&sanitize_markdown_field(years));
        }
        if let Some(note) = self.note.as_deref().filter(|note| !note.trim().is_empty()) {
            row.push_str(" | note: ");
            row.push_str(&sanitize_markdown_field(note));
        }
        Some(row)
    }

    fn scan_history_row(&self, date: &str, status: &str) -> Option<String> {
        let url = self.posting_url()?;
        let place = if self.location_is_string {
            crate::location_normalize::normalize_location(&self.location)
        } else {
            crate::location_normalize::NormalizedLocation::default()
        };
        let mut columns = vec![String::new(); 20];
        columns[0] = url;
        columns[1] = date.to_owned();
        columns[2] = self.source.clone();
        columns[3] = self.title.clone();
        columns[4] = self.company.clone();
        columns[5] = status.to_owned();
        columns[6] = self.location.clone();
        columns[7] = self
            .description
            .as_deref()
            .map(fingerprint_core::fingerprint_text)
            .unwrap_or_default();
        columns[8] = self.posted_at.clone().unwrap_or_default();
        if self.is_trust_flagged() {
            columns[9] = self
                .trust_score
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_default();
            columns[10] = self.trust_flags.join(",");
        }
        columns[11] = normalize_company_name(&self.company);
        columns[12] = self.requisition_id.clone().unwrap_or_default();
        columns[13] = self.language.clone().unwrap_or_default();
        columns[14] = self.listing_key().unwrap_or_default();
        columns[15] = self.closes_at.clone().unwrap_or_default();
        columns[16] = self.employment_type.clone().unwrap_or_default();
        columns[17] = place.location;
        columns[18] = place.work_mode;
        columns[19] = place.metro;
        Some(
            columns
                .iter()
                .map(|column| sanitize_tsv_field(column))
                .collect::<Vec<_>>()
                .join("\t"),
        )
    }

    fn is_trust_flagged(&self) -> bool {
        self.trust_score
            .as_ref()
            .and_then(Value::as_f64)
            .is_some_and(|score| score.is_finite() && score < 100.0)
    }

    fn trust_segment(&self) -> Option<String> {
        if !self.is_trust_flagged() {
            return None;
        }
        let score = self.trust_score.as_ref()?.to_string();
        let flags = self
            .trust_flags
            .iter()
            .filter(|flag| !flag.trim().is_empty())
            .cloned()
            .collect::<Vec<_>>();
        let body = if flags.is_empty() {
            score
        } else {
            format!("{score} {}", flags.join(","))
        };
        Some(sanitize_markdown_field(&format!("trust: {body}")))
    }
}

fn format_compensation(salary: Option<&Value>) -> String {
    let Some(salary) = salary.and_then(Value::as_object) else {
        return String::new();
    };
    let format_bound = |value: Option<&Value>| {
        value
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| format!("{:.0}", value.round()))
    };
    let low = format_bound(salary.get("min"));
    let high = format_bound(salary.get("max"));
    let range = match (low, high) {
        (Some(low), Some(high)) if low != high => format!("{low}-{high}"),
        (Some(value), _) | (_, Some(value)) => value,
        (None, None) => return String::new(),
    };
    let currency = salary
        .get("currency")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let value = if currency.is_empty() {
        range
    } else {
        format!("{range} {currency}")
    };
    sanitize_markdown_field(&value)
}

pub async fn post(
    State(state): State<AppState>,
    request: axum::http::Request<axum::body::Body>,
) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return bad_request(),
    };
    let decoded = decode_utf8_lossy(&bytes);
    let body = match serde_json::from_str::<Value>(&decoded) {
        Ok(value) => value,
        Err(_) => return bad_request(),
    };
    if body.is_null() {
        return bad_request();
    }
    let offers = body
        .get("offers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Offer::from_json)
        .collect::<Vec<_>>();
    if offers.is_empty() {
        return Json(json!({"added": 0})).into_response();
    }

    let Some(data_root) = state.data_root.as_deref() else {
        return result_error(
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let policy = match workplace_policy::load(data_root, state.portals_override.as_deref()) {
        Ok(policy) => policy,
        Err(error) => return result_error(&error),
    };
    if let Some(policy) = &policy
        && offers.iter().any(|offer| {
            !policy.eligible_with_evidence(
                if offer.location_is_string {
                    &offer.location
                } else {
                    ""
                },
                if offer.title_is_string {
                    &offer.title
                } else {
                    ""
                },
                offer.geography_evidence.as_ref(),
            )
        })
    {
        return result_error(
            "Nothing was added: some selected roles do not meet your workplace geography policy. Add a role with an allowed location separately, after checking its hiring eligibility.",
        );
    }

    let history_path = workplace_policy::portals_path(data_root, state.portals_override.as_deref());
    let recheck_days = read_recheck_days(&history_path);
    let today = followups_log::local_date();
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let pipeline_file = pipeline_path(data_root, code_root);
    let history_file = scan_history_path(data_root, code_root);
    if let Err(error) =
        append_pipeline(&pipeline_file, &history_file, &offers, recheck_days, &today).await
    {
        return result_error(&error);
    }
    if let Err(error) = append_scan_history(&history_file, &offers, &today, recheck_days).await {
        return result_error(&error);
    }

    // The legacy adapter counts cleaned HTTP(S)-prefixed inputs, even when a
    // canonical writer suppresses a duplicate row.
    Json(json!({"added": offers.len()})).into_response()
}

/// Append already-normalized offers through the same shared pipeline writer as
/// explorer imports, without applying the explorer's workplace-policy gate.
/// LinkedIn alert imports have no location evidence and the legacy importer
/// writes them directly for later human review.
pub(crate) async fn append_import_offers(
    state: &AppState,
    values: &[Value],
) -> Result<Option<String>, String> {
    let (_, history_error) = append_import_offers_inner(state, values).await?;
    Ok(history_error)
}

/// Persist scanner results through the shared pipeline and scan-history
/// writers, returning the number of new pending rows. Scheduled scans treat a
/// scan-history failure as a failed run even though the pipeline write may
/// already have succeeded.
pub(crate) async fn append_scheduled_offers(
    state: &AppState,
    values: &[Value],
) -> Result<usize, String> {
    let (added, history_error) = append_import_offers_inner(state, values).await?;
    match history_error {
        Some(message) => Err(message),
        None => Ok(added),
    }
}

/// Persist scanner-run offers and retain the pipeline count when the later
/// scan-history append fails, so the HTTP result can describe partial writes.
pub(crate) async fn append_scan_run_offers(
    state: &AppState,
    values: &[Value],
) -> Result<usize, (usize, String)> {
    let (added, history_error) = append_import_offers_inner(state, values)
        .await
        .map_err(|message| (0, message))?;
    match history_error {
        Some(message) => Err((added, message)),
        None => Ok(added),
    }
}

/// Persist configured-feed rejection decisions in scan history without adding
/// them to the application pipeline.
pub(crate) async fn append_scan_run_status_offers(
    state: &AppState,
    values: &[Value],
) -> Result<(usize, usize), String> {
    let data_root = state.data_root.as_deref().ok_or_else(|| {
        state
            .data_root_refusal
            .clone()
            .unwrap_or_else(|| "data root refused".to_owned())
    })?;
    let offers = values
        .iter()
        .filter_map(|value| {
            let status = value.get("status").and_then(Value::as_str)?;
            if !valid_scan_history_status(status) {
                return None;
            }
            Some((Offer::from_json(value)?, status.to_owned()))
        })
        .collect::<Vec<_>>();
    if offers.is_empty() {
        return Ok((0, 0));
    }
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let history_file = scan_history_path(data_root, code_root);
    let today = followups_log::local_date();
    append_scan_history_statuses(&history_file, &offers, &today).await
}

fn valid_scan_history_status(status: &str) -> bool {
    OBSERVATIONAL_STATUSES.contains(&status) || valid_cooldown_status(status)
}

fn valid_cooldown_status(status: &str) -> bool {
    let Some(value) = status.strip_prefix("cooldown:") else {
        return false;
    };
    let Some((company, until)) = value.rsplit_once(':') else {
        return false;
    };
    !company.trim().is_empty() && NaiveDate::parse_from_str(until, "%Y-%m-%d").is_ok()
}

async fn append_import_offers_inner(
    state: &AppState,
    values: &[Value],
) -> Result<(usize, Option<String>), String> {
    let data_root = state.data_root.as_deref().ok_or_else(|| {
        state
            .data_root_refusal
            .clone()
            .unwrap_or_else(|| "data root refused".to_owned())
    })?;
    let offers = values
        .iter()
        .filter_map(Offer::from_json)
        .collect::<Vec<_>>();
    if offers.is_empty() {
        return Ok((0, None));
    }
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let pipeline_file = pipeline_path(data_root, code_root);
    let scan_history_file = scan_history_path(data_root, code_root);
    let portals_file = workplace_policy::portals_path(data_root, state.portals_override.as_deref());
    let recheck_days = read_recheck_days(&portals_file);
    let today = followups_log::local_date();

    let added = append_pipeline(
        &pipeline_file,
        &scan_history_file,
        &offers,
        recheck_days,
        &today,
    )
    .await?;
    let history_error = append_scan_history(&scan_history_file, &offers, &today, recheck_days)
        .await
        .err();
    Ok((added, history_error))
}

fn bad_request() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"added": 0, "error": "bad request"})),
    )
        .into_response()
}

fn result_error(message: &str) -> Response {
    Json(json!({"added": 0, "error": message})).into_response()
}

async fn append_pipeline(
    file: &Path,
    history_file: &Path,
    offers: &[Offer],
    recheck_days: Option<i64>,
    today: &str,
) -> Result<usize, String> {
    let timeout = env_duration("CAREER_OPS_PIPELINE_LOCK_TIMEOUT_MS", 8_000);
    let retry = env_duration("CAREER_OPS_PIPELINE_LOCK_RETRY_MS", 80);
    let result = followups_log::with_pipeline_lock(file, timeout, retry, || {
        append_pipeline_locked(file, history_file, offers, recheck_days, today)
    })
    .await;
    match result {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(FollowupsLockError::Busy) => Err("pipeline lock timeout".to_owned()),
        Err(FollowupsLockError::Io(error)) => Err(error.to_string()),
    }
}

fn append_pipeline_locked(
    file: &Path,
    history_file: &Path,
    offers: &[Offer],
    recheck_days: Option<i64>,
    today: &str,
) -> io::Result<usize> {
    let mut text = match fs::read(file) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(error) if error.kind() == ErrorKind::NotFound => PIPELINE_SKELETON.to_owned(),
        Err(error) => return Err(error),
    };
    let history = match fs::read(history_file) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(error)
            if error.kind() == ErrorKind::NotFound || error.kind() == ErrorKind::IsADirectory =>
        {
            String::new()
        }
        Err(error) => return Err(error),
    };
    let history_rows = parse_history(&history);
    let released = released_history_keys(&history_rows, recheck_days, today);
    let mut seen = pipeline_keys(&text, &released);
    seen.extend(
        history_rows
            .iter()
            .filter(|row| should_pin_history(row, recheck_days, today))
            .filter_map(|row| posting_urls::canonical_job_key(&row.url)),
    );
    let mut seen_listing_keys = pinned_listing_keys(&history_rows, &seen, recheck_days, today);

    let mut rows = Vec::new();
    for offer in offers {
        let Some(key) = offer.key() else {
            continue;
        };
        let listing_key = offer.listing_key();
        if seen.contains(&key)
            || listing_key
                .as_ref()
                .is_some_and(|listing_key| seen_listing_keys.contains(listing_key))
        {
            continue;
        }
        if let Some(row) = offer.pipeline_row() {
            rows.push(row);
            seen.insert(key);
            if let Some(listing_key) = listing_key {
                seen_listing_keys.insert(listing_key);
            }
        }
    }
    if rows.is_empty() {
        return Ok(0);
    }
    append_pending_rows(&mut text, &rows);
    atomic_write_durable(file, text.as_bytes())?;
    Ok(rows.len())
}

async fn append_scan_history(
    file: &Path,
    offers: &[Offer],
    today: &str,
    recheck_days: Option<i64>,
) -> Result<(), String> {
    let timeout = env_duration("CAREER_OPS_PIPELINE_LOCK_TIMEOUT_MS", 8_000);
    let retry = env_duration("CAREER_OPS_PIPELINE_LOCK_RETRY_MS", 80);
    let result = followups_log::with_pipeline_lock(file, timeout, retry, || {
        append_scan_history_locked(file, offers, today, recheck_days)
    })
    .await;
    match result {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(FollowupsLockError::Busy) => Err("pipeline lock timeout".to_owned()),
        Err(FollowupsLockError::Io(error)) => Err(error.to_string()),
    }
}

fn append_scan_history_locked(
    file: &Path,
    offers: &[Offer],
    today: &str,
    recheck_days: Option<i64>,
) -> io::Result<()> {
    let (text, exists) = match fs::read(file) {
        Ok(bytes) => (decode_utf8_lossy(&bytes), true),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            (SCAN_HISTORY_HEADER.to_owned(), false)
        }
        Err(error) => return Err(error),
    };
    if !exists {
        let parent = file.parent().ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "scan-history path has no parent")
        })?;
        fs::create_dir_all(parent)?;
        atomic_write_durable(file, SCAN_HISTORY_HEADER.as_bytes())?;
    }

    let history_rows = parse_history(&text);
    let mut seen = history_rows
        .iter()
        .filter(|row| row.status == "added" && should_pin_history(row, recheck_days, today))
        .filter_map(|row| posting_urls::canonical_job_key(&row.url))
        .collect::<HashSet<_>>();
    let mut seen_listing_keys = pinned_listing_keys(&history_rows, &seen, recheck_days, today);
    let rows = offers
        .iter()
        .filter_map(|offer| {
            let key = offer.key()?;
            let listing_key = offer.listing_key();
            if seen.contains(&key)
                || listing_key
                    .as_ref()
                    .is_some_and(|listing_key| seen_listing_keys.contains(listing_key))
            {
                return None;
            }
            let row = offer.scan_history_row(today, "added")?;
            seen.insert(key);
            if let Some(listing_key) = listing_key {
                seen_listing_keys.insert(listing_key);
            }
            Some(row)
        })
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return Ok(());
    }

    let mut output = String::new();
    if !text.is_empty() && !text.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(&rows.join("\n"));
    output.push('\n');
    let mut handle = OpenOptions::new().append(true).create(true).open(file)?;
    handle.write_all(output.as_bytes())
}

async fn append_scan_history_statuses(
    file: &Path,
    offers: &[(Offer, String)],
    today: &str,
) -> Result<(usize, usize), String> {
    let timeout = env_duration("CAREER_OPS_PIPELINE_LOCK_TIMEOUT_MS", 8_000);
    let retry = env_duration("CAREER_OPS_PIPELINE_LOCK_RETRY_MS", 80);
    let result = followups_log::with_pipeline_lock(file, timeout, retry, || {
        append_scan_history_statuses_locked(file, offers, today)
    })
    .await;
    match result {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(FollowupsLockError::Busy) => Err("pipeline lock timeout".to_owned()),
        Err(FollowupsLockError::Io(error)) => Err(error.to_string()),
    }
}

fn append_scan_history_statuses_locked(
    file: &Path,
    offers: &[(Offer, String)],
    today: &str,
) -> io::Result<(usize, usize)> {
    let (text, exists) = match fs::read(file) {
        Ok(bytes) => (decode_utf8_lossy(&bytes), true),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            (SCAN_HISTORY_HEADER.to_owned(), false)
        }
        Err(error) => return Err(error),
    };
    if !exists {
        let parent = file.parent().ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "scan-history path has no parent")
        })?;
        fs::create_dir_all(parent)?;
        atomic_write_durable(file, SCAN_HISTORY_HEADER.as_bytes())?;
    }

    let mut recorded = parse_history(&text)
        .into_iter()
        .filter_map(|row| Some((posting_urls::canonical_job_key(&row.url)?, row.status)))
        .collect::<HashSet<_>>();
    let mut cooldown_rows = 0;
    let mut rejected_rows = 0;
    let rows = offers
        .iter()
        .filter_map(|(offer, status)| {
            if !valid_scan_history_status(status) {
                return None;
            }
            let key = offer.key()?;
            let status = sanitize_tsv_field(status);
            if !recorded.insert((key, status.clone())) {
                return None;
            }
            if status.starts_with("cooldown:") {
                cooldown_rows += 1;
            } else {
                rejected_rows += 1;
            }
            offer.scan_history_row(today, &status)
        })
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return Ok((0, 0));
    }

    let mut output = String::new();
    if !text.is_empty() && !text.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(&rows.join("\n"));
    output.push('\n');
    let mut handle = OpenOptions::new().append(true).create(true).open(file)?;
    handle.write_all(output.as_bytes())?;
    Ok((cooldown_rows, rejected_rows))
}

#[derive(Clone, Debug)]
struct HistoryRow {
    url: String,
    first_seen: String,
    status: String,
    listing_key: Option<String>,
}

fn parse_history(text: &str) -> Vec<HistoryRow> {
    let mut lines = text.lines();
    let first = lines
        .next()
        .unwrap_or_default()
        .trim_start_matches('\u{feff}');
    let mut all = Vec::new();
    if !first.starts_with("url\t") {
        all.push(first.to_owned());
    }
    all.extend(lines.map(str::to_owned));
    all.into_iter()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let cells = line
                .split('\t')
                .map(unescape_formula_cell)
                .collect::<Vec<_>>();
            let url = cells.first()?.clone();
            (!url.is_empty()).then(|| HistoryRow {
                url,
                first_seen: cells.get(1).cloned().unwrap_or_default(),
                status: cells
                    .get(5)
                    .filter(|status| !status.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "added".to_owned()),
                listing_key: cells
                    .get(14)
                    .filter(|key| listing_fingerprint::is_valid_listing_key(key))
                    .cloned(),
            })
        })
        .collect()
}

fn pinned_listing_keys(
    history_rows: &[HistoryRow],
    pipeline_urls: &HashSet<String>,
    recheck_days: Option<i64>,
    today: &str,
) -> HashSet<String> {
    history_rows
        .iter()
        .filter(|row| {
            let promotable_status = row.status == "added" || row.status.starts_with("cooldown:");
            promotable_status
                && (should_pin_history(row, recheck_days, today)
                    || (row.status == "added"
                        && posting_urls::canonical_job_key(&row.url)
                            .is_some_and(|url| pipeline_urls.contains(&url))))
        })
        .filter_map(|row| row.listing_key.clone())
        .collect()
}

fn should_pin_history(row: &HistoryRow, recheck_days: Option<i64>, today: &str) -> bool {
    if OBSERVATIONAL_STATUSES.contains(&row.status.as_str()) {
        return false;
    }
    if row.status.starts_with("cooldown:") {
        return row
            .status
            .rsplit(':')
            .next()
            .is_some_and(|until| today < until);
    }
    if matches!(
        row.status.as_str(),
        "added" | "skipped_expired" | "skipped_dup"
    ) && let Some(days) = recheck_days
        && let (Ok(first), Ok(current)) = (
            NaiveDate::parse_from_str(&row.first_seen, "%Y-%m-%d"),
            NaiveDate::parse_from_str(today, "%Y-%m-%d"),
        )
    {
        return (current - first).num_days() < days;
    }
    true
}

fn released_history_keys(
    history: &[HistoryRow],
    recheck_days: Option<i64>,
    today: &str,
) -> HashSet<String> {
    let mut pinned = HashSet::new();
    let mut released = HashSet::new();
    let mut duplicates = Vec::new();
    for row in history {
        if OBSERVATIONAL_STATUSES.contains(&row.status.as_str()) {
            continue;
        }
        if row.status == "skipped_dup" && recheck_days.is_some() {
            duplicates.push(row);
            continue;
        }
        let Some(key) = posting_urls::canonical_job_key(&row.url) else {
            continue;
        };
        if should_pin_history(row, recheck_days, today) {
            pinned.insert(key);
        } else {
            released.insert(key);
        }
    }
    for row in duplicates {
        let Some(key) = posting_urls::canonical_job_key(&row.url) else {
            continue;
        };
        if released.contains(&key) && !pinned.contains(&key) {
            continue;
        }
        if should_pin_history(row, recheck_days, today) {
            pinned.insert(key);
        }
    }
    for key in pinned {
        released.remove(&key);
    }
    released
}

fn pipeline_keys(text: &str, released: &HashSet<String>) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut under_processed = false;
    for line in text.lines() {
        under_processed = processed_section_after(line, under_processed);
        let Some((url, checked)) = pipeline_row_url(line) else {
            continue;
        };
        let Some(key) = posting_urls::canonical_job_key(&url) else {
            continue;
        };
        if (under_processed || checked) && released.contains(&key) {
            continue;
        }
        seen.insert(key);
    }
    seen
}

fn pipeline_row_url(line: &str) -> Option<(String, bool)> {
    let line = line.trim_start();
    let rest = line.strip_prefix("- [")?;
    let checked = matches!(rest.as_bytes().first(), Some(b'x' | b'X'));
    if !checked && rest.as_bytes().first() != Some(&b' ') {
        return None;
    }
    let rest = rest.get(1..)?.strip_prefix(']')?;
    if !rest.chars().next()?.is_whitespace() {
        return None;
    }
    let rest = rest.trim_start();
    let struck = rest.starts_with("~~");
    let rest = if struck {
        rest.strip_prefix("~~")?
            .split_once("~~")
            .map(|(entry, _)| entry)
            .unwrap_or_else(|| rest.strip_prefix("~~").unwrap_or(rest))
    } else {
        rest
    };
    let start = [rest.find("http://"), rest.find("https://")]
        .into_iter()
        .flatten()
        .min()?;
    let url = rest[start..]
        .split(|character: char| character.is_whitespace() || character == '|')
        .next()?
        .trim();
    (!url.is_empty()).then(|| (url.to_owned(), checked))
}

fn processed_section_after(line: &str, in_processed: bool) -> bool {
    let level = line.bytes().take_while(|byte| *byte == b'#').count();
    if level == 0 || level > 2 {
        return in_processed;
    }
    let rest = &line[level..];
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return in_processed;
    }
    let heading = rest.trim_start();
    let Some(prefix) = heading.get(..9) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("processed") {
        return false;
    }
    heading
        .get(9..)
        .and_then(|tail| tail.chars().next())
        .is_none_or(|next| !next.is_ascii_alphanumeric() && next != '_')
        && level == 2
}

fn append_pending_rows(text: &mut String, rows: &[String]) {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let headings = heading_offsets(text);
    let pending = headings
        .iter()
        .find(|(_, _, kind)| *kind == Some(SectionKind::Pending))
        .map(|(offset, length, _)| (*offset, *length));
    match pending {
        None => {
            let insert_at = headings
                .iter()
                .find(|(_, _, kind)| *kind == Some(SectionKind::Processed))
                .map_or(text.len(), |(offset, _, _)| *offset);
            let block = format!("{eol}## Pending{eol}{eol}{}{eol}{eol}", rows.join(eol));
            text.insert_str(insert_at, &block);
        }
        Some((pending_at, heading_length)) => {
            let after_marker = pending_at + heading_length;
            let insert_at = text[after_marker..]
                .find("\n## ")
                .map(|relative| after_marker + relative)
                .map(|offset| {
                    if offset > 0 && text.as_bytes()[offset - 1] == b'\r' {
                        offset - 1
                    } else {
                        offset
                    }
                })
                .unwrap_or(text.len());
            let block = format!("{eol}{}{eol}", rows.join(eol));
            text.insert_str(insert_at, &block);
        }
    }
}

fn heading_offsets(text: &str) -> Vec<(usize, usize, Option<SectionKind>)> {
    let mut offsets = Vec::new();
    let mut offset = 0;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let heading = line.strip_suffix('\r').unwrap_or(line);
        let bytes = heading.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'#'
            && bytes[1] == b'#'
            && matches!(bytes[2], b' ' | b'\t')
        {
            offsets.push((offset, heading.len(), inbox_skip::section_kind(heading)));
        }
        offset += raw_line.len();
    }
    offsets
}

fn read_recheck_days(file: &Path) -> Option<i64> {
    let bytes = fs::read(file).ok()?;
    let source = decode_utf8_lossy(&bytes);
    parse_recheck_days(&source)
}

fn parse_recheck_days(source: &str) -> Option<i64> {
    let config: YamlValue = serde_yaml_ng::from_str(source).ok()?;
    let raw = config
        .as_mapping()?
        .get(YamlValue::String("scan_history".to_owned()))?
        .as_mapping()?
        .get(YamlValue::String("recheck_after_days".to_owned()))?;
    let parsed = match raw {
        // JavaScript's parseInt first coerces numeric YAML values to strings,
        // so values like 2.5 and 2e5 become 2 and 200000 respectively.
        YamlValue::Number(number) => parse_integer_prefix(&number.to_string()),
        YamlValue::String(value) => parse_integer_prefix(value),
        _ => None,
    }?;
    (parsed >= 0).then_some(parsed)
}

fn parse_integer_prefix(value: &str) -> Option<i64> {
    let value = value
        .trim_start_matches(|character: char| character.is_whitespace() || character == '\u{feff}');
    let digits_start = usize::from(value.starts_with(['+', '-']));
    let digit_count = value[digits_start..]
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    if digit_count == 0 {
        return None;
    }
    let end = digits_start + digit_count;
    let prefix = value.get(..end)?;
    match prefix.parse::<i64>() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            // parseInt returns a finite Number for very large but still finite
            // prefixes. Saturating to i64's bounds preserves every later date
            // comparison (all valid ISO dates are far inside that range).
            let parsed = prefix.parse::<f64>().ok()?;
            if !parsed.is_finite() {
                return None;
            }
            Some(if parsed.is_sign_negative() {
                i64::MIN
            } else {
                i64::MAX
            })
        }
    }
}

fn valid_posted_date(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    let timestamp = date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
    (timestamp > 0).then(|| date.format("%Y-%m-%d").to_string())
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    js_string(Some(value))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

fn sanitize_markdown_field(value: &str) -> String {
    let value = normalize_scan_scalar(value);
    value
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('|', "/")
}

fn normalize_scan_scalar(value: &str) -> String {
    let flattened = value
        .replace(['\r', '\n', '\t'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    flattened.trim().to_owned()
}

fn sanitize_tsv_field(value: &str) -> String {
    let cell = normalize_scan_scalar(value);
    let apostrophes = cell.bytes().take_while(|byte| *byte == b'\'').count();
    if cell
        .as_bytes()
        .get(apostrophes)
        .is_some_and(|byte| matches!(byte, b'=' | b'+' | b'-' | b'@'))
    {
        format!("'{cell}")
    } else {
        cell
    }
}

fn unescape_formula_cell(value: &str) -> String {
    if !value.starts_with('\'') {
        return value.to_owned();
    }
    let apostrophes = value.bytes().take_while(|byte| *byte == b'\'').count();
    if value
        .as_bytes()
        .get(apostrophes)
        .is_some_and(|byte| matches!(byte, b'=' | b'+' | b'-' | b'@'))
    {
        value[1..].to_owned()
    } else {
        value.to_owned()
    }
}

fn escape_pipeline_url(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('`', "%60")
        .replace('<', "%3C")
        .replace('>', "%3E")
        .replace('|', "%7C")
}

fn strip_tracking_params(raw: &str) -> String {
    let Ok(url) = Url::parse(raw) else {
        return raw.to_owned();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return raw.to_owned();
    }
    let Some(query_start) = raw.find('?') else {
        return raw.to_owned();
    };
    let hash_start = raw.find('#');
    if hash_start.is_some_and(|hash| hash < query_start) {
        return raw.to_owned();
    }
    let query_end = hash_start.unwrap_or(raw.len());
    let query = &raw[query_start + 1..query_end];
    if query.contains('?') {
        return raw.to_owned();
    }
    let kept = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| !is_tracking_pair(pair))
        .collect::<Vec<_>>();
    if kept.join("&") == query {
        return raw.to_owned();
    }
    format!(
        "{}{}{}",
        &raw[..query_start],
        if kept.is_empty() {
            String::new()
        } else {
            format!("?{}", kept.join("&"))
        },
        hash_start.map_or_else(String::new, |hash| raw[hash..].to_owned())
    )
}

fn is_tracking_pair(pair: &str) -> bool {
    let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
    let key = decode_query_component(key).to_ascii_lowercase();
    let value = decode_query_component(value).trim().to_ascii_lowercase();
    if key.starts_with("utm_")
        || [
            "gh_src",
            "fbclid",
            "gclid",
            "mc_cid",
            "mc_eid",
            "igshid",
            "_hsenc",
            "_hsmi",
            "trk",
            "trackingid",
            "msclkid",
            "gbraid",
            "wbraid",
            "yclid",
            "ttclid",
            "twclid",
            "li_fat_id",
            "mkt_tok",
        ]
        .contains(&key.as_str())
    {
        return true;
    }
    if !["source", "src", "ref"].contains(&key.as_str()) {
        return false;
    }
    let value = value.strip_prefix("job boards:").unwrap_or(&value).trim();
    matches!(
        value,
        "linkedin" | "indeed" | "glassdoor" | "ziprecruiter" | "wellfound" | "dice" | "trueup"
    ) || value.strip_prefix("linkedin").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn decode_query_component(value: &str) -> String {
    url::form_urlencoded::parse(format!("x={value}").as_bytes())
        .next()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| value.to_owned())
}

fn env_duration(name: &str, default_ms: u64) -> Duration {
    let milliseconds = env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default_ms);
    Duration::from_millis(milliseconds)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    use serde_json::json;

    use super::{
        Offer, append_pipeline, append_scan_history, parse_integer_prefix, parse_recheck_days,
    };
    use crate::storage::decode_utf8_lossy;

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn recheck_days_match_legacy_parse_int_coercion() {
        for (yaml, expected) in [
            ("scan_history:\n  recheck_after_days: 2\n", Some(2)),
            ("scan_history:\n  recheck_after_days: 2.5\n", Some(2)),
            ("scan_history:\n  recheck_after_days: 2e5\n", Some(200_000)),
            (
                "scan_history:\n  recheck_after_days: '  +12days'\n",
                Some(12),
            ),
            ("scan_history:\n  recheck_after_days: '-1days'\n", None),
            ("scan_history:\n  recheck_after_days: true\n", None),
            ("scan_history:\n  recheck_after_days: 'days12'\n", None),
        ] {
            assert_eq!(parse_recheck_days(yaml), expected, "{yaml:?}");
        }
        assert_eq!(parse_integer_prefix("  \u{feff}7trailing"), Some(7));
        assert_eq!(
            parse_integer_prefix("999999999999999999999999999999"),
            Some(i64::MAX)
        );
    }

    #[test]
    fn recheck_config_decodes_invalid_utf8_with_replacement() {
        let mut bytes = b"scan_history:\n  recheck_after_days: '14".to_vec();
        bytes.push(0xff);
        bytes.extend_from_slice(b"days'\n");
        let source = decode_utf8_lossy(&bytes);
        assert_eq!(parse_recheck_days(&source), Some(14));
    }

    #[tokio::test]
    async fn ac_291_persists_supported_feed_offers_once() {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-scheduled-offers-{}-{id}",
            std::process::id()
        ));
        let pipeline = root.join("data/pipeline.md");
        let history = root.join("data/scan-history.tsv");
        let offer = Offer::from_json(&json!({
            "url": "https://jobs.example.test/roles/123?utm_source=feed",
            "company": "Example Company",
            "title": "Platform Engineer",
            "location": "Remote",
            "source": "remotive",
            "postedAt": "2026-12-11"
        }))
        .unwrap();

        let first = append_pipeline(
            &pipeline,
            &history,
            std::slice::from_ref(&offer),
            None,
            "2026-12-12",
        )
        .await
        .unwrap();
        assert_eq!(first, 1);
        let duplicate = append_pipeline(
            &pipeline,
            &history,
            std::slice::from_ref(&offer),
            None,
            "2026-12-12",
        )
        .await
        .unwrap();
        assert_eq!(duplicate, 0);
        append_scan_history(&history, &[offer], "2026-12-12", None)
            .await
            .unwrap();

        let pipeline_text = fs::read_to_string(&pipeline).unwrap();
        assert!(pipeline_text.contains("https://jobs.example.test/roles/123"));
        assert!(
            pipeline_text
                .contains("Example Company | Platform Engineer | Remote | posted: 2026-12-11")
        );
        let history_text = fs::read_to_string(&history).unwrap();
        let rows = history_text.lines().skip(1).collect::<Vec<_>>();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with("https://jobs.example.test/roles/123?utm_source=feed\t2026-12-12\tremotive\tPlatform Engineer\tExample Company\tadded\tRemote\t"));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ac_389_add_persists_listing_key_derived_from_identity() {
        use crate::listing_fingerprint::listing_key_from_value;

        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-listing-key-write-{}-{id}",
            std::process::id()
        ));
        let pipeline = root.join("data/pipeline.md");
        let history = root.join("data/scan-history.tsv");
        let identity = json!({
            "ats_provider": "greenhouse",
            "board_slug": "example",
            "posting_id": "12345",
        });
        let offer = Offer::from_json(&json!({
            "url": "https://jobs.example.test/roles/12345",
            "company": "Example Company",
            "title": "Platform Engineer",
            "source": "greenhouse",
            "listingIdentity": identity.clone(),
            "listingKey": "listing_v1_forged",
        }))
        .unwrap();
        let alias = Offer::from_json(&json!({
            "url": "https://jobs.example.test/roles/alias",
            "company": "Example Company",
            "title": "Platform Engineer",
            "source": "greenhouse",
            "listingIdentity": identity.clone(),
        }))
        .unwrap();
        let offers = [offer, alias];
        assert_eq!(
            append_pipeline(&pipeline, &history, &offers, None, "2026-12-14")
                .await
                .unwrap(),
            1
        );
        append_scan_history(&history, &offers, "2026-12-14", None)
            .await
            .unwrap();
        let later_alias = Offer::from_json(&json!({
            "url": "https://jobs.example.test/roles/later",
            "company": "Example Company",
            "title": "Platform Engineer",
            "source": "greenhouse",
            "listingIdentity": identity.clone(),
        }))
        .unwrap();
        assert_eq!(
            append_pipeline(&pipeline, &history, &[later_alias], None, "2026-12-14")
                .await
                .unwrap(),
            0
        );
        let text = fs::read_to_string(&history).unwrap();
        let row = text.lines().nth(1).unwrap();
        let cells = row.split('\t').collect::<Vec<_>>();
        assert_eq!(cells[14], listing_key_from_value(&identity).unwrap());
        assert_ne!(cells[14], "listing_v1_forged");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ac_390_add_persists_description_fingerprint_without_description() {
        use crate::fingerprint_core::fingerprint_text;

        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-fingerprint-write-{}-{id}",
            std::process::id()
        ));
        let history = root.join("data/scan-history.tsv");
        let description = "Hiring engineers to build reliable systems through collaboration and careful testing. ".repeat(5);
        let offer = Offer::from_json(&json!({
            "url": "https://jobs.example.test/roles/12345",
            "company": "Example Company",
            "title": "Platform Engineer",
            "source": "greenhouse",
            "description": description.clone(),
        }))
        .unwrap();
        append_scan_history(&history, &[offer], "2026-12-14", None)
            .await
            .unwrap();
        let text = fs::read_to_string(&history).unwrap();
        let row = text.lines().nth(1).unwrap();
        let cells = row.split('\t').collect::<Vec<_>>();
        assert_eq!(cells[7], fingerprint_text(&description));
        assert!(!row.contains("Hiring engineers"));
        let _ = fs::remove_dir_all(root);
    }
}
