//! Native Hacker News "Who is hiring?" scanner and HTTP contract.

use std::{collections::HashSet, future::Future, pin::Pin, time::Duration};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use url::Url;

use crate::{
    AppState, explore_add, explore_dedup::ExploreDedup, location_filter, portals_verify,
    privacy_guard, profile, scan_feeds, storage::decode_utf8_lossy, workplace_policy,
};

const SEARCH_URL: &str =
    "https://hn.algolia.com/api/v1/search_by_date?tags=story,author_whoishiring&hitsPerPage=5";
const RESPONSE_LIMIT: usize = 10 * 1024 * 1024;
const UNKNOWN_LOCATION: &str = "Remote/Unknown";

#[derive(Clone, Debug)]
struct ScanOptions {
    api_key: Option<String>,
    model_name: String,
}

impl ScanOptions {
    fn from_env() -> Self {
        Self {
            api_key: std::env::var("GEMINI_API_KEY")
                .ok()
                .filter(|value| !value.is_empty()),
            model_name: std::env::var("GEMINI_MODEL")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "gemini-3.6-flash".to_owned()),
        }
    }
}

type FetchFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

trait HnFetcher: Sync {
    fn get_json<'a>(&'a self, url: &'a str) -> FetchFuture<'a>;

    fn post_json<'a>(&'a self, url: &'a str, api_key: &'a str, body: &'a Value) -> FetchFuture<'a>;
}

struct PublicFetcher;

impl HnFetcher for PublicFetcher {
    fn get_json<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            portals_verify::fetch_public_json(url, Duration::from_secs(15), RESPONSE_LIMIT, false)
                .await
        })
    }

    fn post_json<'a>(&'a self, url: &'a str, api_key: &'a str, body: &'a Value) -> FetchFuture<'a> {
        Box::pin(async move {
            portals_verify::fetch_public_json_post(
                url,
                body,
                Duration::from_secs(60),
                RESPONSE_LIMIT,
                &[("x-goog-api-key", api_key)],
            )
            .await
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HnJob {
    title: String,
    url: String,
    company: String,
    location: String,
    posted_at: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SkipCounts {
    already_seen: usize,
    blacklisted: usize,
    title_filter: usize,
    location_filter: usize,
}

#[derive(Clone, Copy)]
struct GateRules<'a> {
    suppression: &'a ExploreDedup,
    location: Option<&'a location_filter::LocationFilter>,
    keywords: &'a [String],
    global_title: Option<&'a YamlValue>,
}

impl SkipCounts {
    fn as_json(&self) -> Value {
        json!({
            "alreadySeen": self.already_seen,
            "blacklisted": self.blacklisted,
            "titleFilter": self.title_filter,
            "locationFilter": self.location_filter,
        })
    }
}

pub async fn post(State(state): State<AppState>, _request: Request<Body>) -> Response {
    scan(&state, &PublicFetcher, ScanOptions::from_env()).await
}

async fn scan<F: HnFetcher>(state: &AppState, fetcher: &F, options: ScanOptions) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let portals_path = workplace_policy::portals_path(data_root, state.portals_override.as_deref());
    let portals_source = match std::fs::read(&portals_path) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "portals.yml not found. Run onboarding first.",
            );
        }
        Err(_) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read portals.yml",
            );
        }
    };
    let portals = match profile::parse_yaml(&portals_source) {
        Ok(value) => value,
        Err(error) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                &format!("failed to parse portals.yml: {error}"),
            );
        }
    };
    let Some(config) = portals.as_mapping() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "portals.yml must contain a YAML mapping",
        );
    };

    let keywords = hn_keywords(config);
    let global_title_filter = config.get(key("title_filter"));
    let location_config = config.get(key("location_filter"));
    let workplace = if location_config.is_some() {
        match workplace_policy::load(data_root, Some(&portals_path)) {
            Ok(policy) => policy,
            Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
        }
    } else {
        None
    };
    let location_filter = match location_filter::LocationFilter::parse(location_config, workplace) {
        Ok(filter) => filter,
        Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
    };

    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let recheck_after_days = ExploreDedup::parse_recheck_after_days(config);
    let dedup_include_language = ExploreDedup::parse_dedup_include_language(config);
    let dedup_include_location = ExploreDedup::parse_dedup_include_location(config);
    let suppression = match ExploreDedup::load_with_settings_and_location(
        data_root,
        code_root,
        recheck_after_days,
        dedup_include_language,
        dedup_include_location,
        config.get(key("company_aliases")),
    ) {
        Ok(suppression) => suppression,
        Err(message) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    };

    let search = match fetcher.get_json(SEARCH_URL).await {
        Ok(value) => value,
        Err(message) => return api_error(StatusCode::BAD_GATEWAY, &message),
    };
    let Some(thread_id) = resolve_latest_thread_id(&search) else {
        return api_error(
            StatusCode::BAD_GATEWAY,
            "hackernews: could not find \"Ask HN: Who is hiring?\" thread in search results",
        );
    };
    let item_url = item_api_url(&thread_id);
    let item = match fetcher.get_json(&item_url).await {
        Ok(value) => value,
        Err(message) => return api_error(StatusCode::BAD_GATEWAY, &message),
    };
    if !item.is_object() {
        return api_error(
            StatusCode::BAD_GATEWAY,
            &format!("hackernews: unexpected item response for thread {thread_id}"),
        );
    }
    let jobs = parse_thread(&item, &thread_id);

    let api_key = options.api_key;
    let model_name = options.model_name;
    let mut skipped = SkipCounts::default();
    let mut seen_this_run = HashSet::new();
    let mut offers = Vec::new();
    let mut ai_calls = 0usize;
    let mut ai_failures = 0usize;
    let mut first_ai_error: Option<String> = None;
    let gate_rules = GateRules {
        suppression: &suppression,
        location: location_filter.as_ref(),
        keywords: &keywords,
        global_title: global_title_filter,
    };
    let system_instruction = format!(
        "Extract job data. Match: [{}]. Format: YAML (company, title, location).",
        keywords.join(", ")
    );

    for job in &jobs {
        let dedup_key = ExploreDedup::dedup_key("hn-hiring", &job.url);
        if is_seen(&suppression, &seen_this_run, &dedup_key) {
            skipped.already_seen += 1;
            continue;
        }

        if let Some(api_key) = api_key.as_deref() {
            if !title_matches(&job.title, &keywords, global_title_filter) {
                count_gate_reason(
                    job,
                    &dedup_key,
                    &mut seen_this_run,
                    &gate_rules,
                    &mut skipped,
                );
                continue;
            }
            ai_calls += 1;
            let prompt = format!(
                "--- BEGIN UNTRUSTED DATA ---\n{}\n--- END UNTRUSTED DATA ---",
                truncate_utf16(&job.title, 2000)
            );
            let extraction = privacy_guard::assert_google_request_allowed(
                data_root,
                &system_instruction,
                &prompt,
            )
            .map_err(|error| (error.code, error.to_string()));
            let extraction = match extraction {
                Ok(()) => {
                    match gemini_extract(
                        fetcher,
                        api_key,
                        &model_name,
                        &system_instruction,
                        &prompt,
                    )
                    .await
                    {
                        Ok(value) => Ok(value),
                        Err(message) => Err(("GEMINI_REQUEST_FAILED", message)),
                    }
                }
                Err(error) => Err(error),
            };
            let extracted = match extraction {
                Ok(extracted) => extracted,
                Err((code, message)) => {
                    ai_failures += 1;
                    if first_ai_error.is_none() {
                        first_ai_error = Some(format!("{model_name}: {message}"));
                    }
                    if code != "PRIVACY_GUARD_BLOCKED" {
                        seen_this_run.insert(dedup_key);
                    }
                    continue;
                }
            };
            let Some(extracted) =
                extracted.filter(|value| !value.company.is_empty() && !value.title.is_empty())
            else {
                seen_this_run.insert(dedup_key);
                continue;
            };
            let judged_location = if extracted.location == UNKNOWN_LOCATION {
                job.location.as_str()
            } else {
                extracted.location.as_str()
            };
            let judged = HnJob {
                company: extracted.company.clone(),
                title: job.title.clone(),
                location: judged_location.to_owned(),
                ..job.clone()
            };
            if gate_reason(&judged, &dedup_key, &seen_this_run, &gate_rules) {
                count_gate_reason(
                    &judged,
                    &dedup_key,
                    &mut seen_this_run,
                    &gate_rules,
                    &mut skipped,
                );
                continue;
            }
            seen_this_run.insert(dedup_key);
            offers.push(job_json(
                job,
                &extracted.company,
                &extracted.title,
                &extracted.location,
            ));
        } else {
            if gate_reason(job, &dedup_key, &seen_this_run, &gate_rules) {
                count_gate_reason(
                    job,
                    &dedup_key,
                    &mut seen_this_run,
                    &gate_rules,
                    &mut skipped,
                );
                continue;
            }
            seen_this_run.insert(dedup_key);
            offers.push(job_json(job, &job.company, &job.title, &job.location));
        }
    }

    let added = if offers.is_empty() {
        0
    } else {
        match explore_add::append_scheduled_offers(state, &offers).await {
            Ok(added) => added,
            Err(message) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "version": "careerops.scan.hn@1",
                        "fetched": jobs.len(),
                        "added": 0,
                        "partial": true,
                        "error": message,
                    })),
                )
                    .into_response();
            }
        }
    };
    let status = if ai_calls > 0 && ai_failures == ai_calls {
        StatusCode::BAD_GATEWAY
    } else if ai_failures > 0 {
        StatusCode::MULTI_STATUS
    } else {
        StatusCode::OK
    };
    (
        status,
        Json(json!({
            "version": "careerops.scan.hn@1",
            "fetched": jobs.len(),
            "added": added,
            "skipped": skipped.as_json(),
            "aiCalls": ai_calls,
            "aiFailures": ai_failures,
            "firstAiError": first_ai_error,
        })),
    )
        .into_response()
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Extraction {
    company: String,
    title: String,
    location: String,
}

async fn gemini_extract<F: HnFetcher>(
    fetcher: &F,
    api_key: &str,
    model: &str,
    system_instruction: &str,
    prompt: &str,
) -> Result<Option<Extraction>, String> {
    let url = gemini_url(model)?;
    let request = json!({
        "systemInstruction": {"parts": [{"text": system_instruction}]},
        "contents": [{"role": "user", "parts": [{"text": prompt}]}],
    });
    let response = fetcher.post_json(&url, api_key, &request).await?;
    if let Some(error) = response.get("error") {
        return Err(error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Gemini request failed")
            .to_owned());
    }
    let Some(parts) = response
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
        .and_then(|candidate| candidate.get("content"))
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array)
    else {
        return Ok(None);
    };
    let response_text = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<String>();
    if response_text.is_empty() {
        return Ok(None);
    }
    let clean = response_text.replace("```yaml", "").replace("```", "");
    let parsed = match profile::parse_yaml(clean.trim()) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    let Some(parsed) = parsed.as_mapping() else {
        return Ok(None);
    };
    let company = yaml_text(yaml_truthy_get(parsed, "company", "COMPANY"));
    let title = yaml_text(yaml_truthy_get(parsed, "title", "TITLE"));
    let location = yaml_text(yaml_truthy_get(parsed, "location", "LOCATION"));
    Ok(Some(Extraction {
        company,
        title,
        location: if location.is_empty() {
            UNKNOWN_LOCATION.to_owned()
        } else {
            location
        },
    }))
}

fn yaml_truthy_get<'a>(
    mapping: &'a serde_yaml_ng::Mapping,
    first: &str,
    second: &str,
) -> Option<&'a YamlValue> {
    mapping
        .get(key(first))
        .filter(|value| yaml_truthy(value))
        .or_else(|| mapping.get(key(second)).filter(|value| yaml_truthy(value)))
}

fn yaml_truthy(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null => false,
        YamlValue::Bool(value) => *value,
        YamlValue::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        YamlValue::String(value) => !value.is_empty(),
        YamlValue::Sequence(_) | YamlValue::Mapping(_) | YamlValue::Tagged(_) => true,
    }
}

fn yaml_text(value: Option<&YamlValue>) -> String {
    match value {
        Some(YamlValue::String(value)) => value.trim().to_owned(),
        Some(YamlValue::Number(value)) => value.to_string(),
        Some(YamlValue::Sequence(values)) => values
            .iter()
            .filter_map(yaml_scalar_text)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

fn yaml_scalar_text(value: &YamlValue) -> Option<String> {
    match value {
        YamlValue::String(value) => Some(value.trim().to_owned()),
        YamlValue::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn gemini_url(model: &str) -> Result<String, String> {
    let mut url = Url::parse("https://generativelanguage.googleapis.com/v1beta/models/")
        .map_err(|error| error.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid Gemini endpoint".to_owned())?
        .pop_if_empty()
        .push(&format!("{model}:generateContent"));
    Ok(url.into())
}

fn hn_keywords(config: &serde_yaml_ng::Mapping) -> Vec<String> {
    let raw = config
        .get(key("hn_hiring"))
        .and_then(YamlValue::as_mapping)
        .and_then(|hn| hn.get(key("keywords")));
    match raw {
        Some(YamlValue::String(value)) if !value.trim().is_empty() => vec![value.clone()],
        Some(YamlValue::Sequence(values)) => values
            .iter()
            .filter_map(YamlValue::as_str)
            .map(str::to_owned)
            .collect(),
        _ => vec!["Software Engineer".to_owned()],
    }
}

fn title_matches(title: &str, keywords: &[String], global: Option<&YamlValue>) -> bool {
    scan_feeds::hn_title_matches(title, keywords, global)
}

fn is_seen(suppression: &ExploreDedup, seen: &HashSet<String>, key: &str) -> bool {
    seen.contains(key) || suppression.has_seen_key(key)
}

fn gate_reason(
    job: &HnJob,
    dedup_key: &str,
    seen: &HashSet<String>,
    rules: &GateRules<'_>,
) -> bool {
    if is_seen(rules.suppression, seen, dedup_key) {
        return true;
    }
    if rules.suppression.is_blacklisted(&job.company, &job.url) {
        return true;
    }
    if !title_matches(&job.title, rules.keywords, rules.global_title) {
        return true;
    }
    rules
        .location
        .is_some_and(|filter| !filter.keeps(&job.location, &job.url, &job.title, None))
}

fn count_gate_reason(
    job: &HnJob,
    dedup_key: &str,
    seen: &mut HashSet<String>,
    rules: &GateRules<'_>,
    counts: &mut SkipCounts,
) {
    if is_seen(rules.suppression, seen, dedup_key) {
        counts.already_seen += 1;
    } else if rules.suppression.is_blacklisted(&job.company, &job.url) {
        counts.blacklisted += 1;
        seen.insert(dedup_key.to_owned());
    } else if !title_matches(&job.title, rules.keywords, rules.global_title) {
        counts.title_filter += 1;
        seen.insert(dedup_key.to_owned());
    } else if rules
        .location
        .is_some_and(|filter| !filter.keeps(&job.location, &job.url, &job.title, None))
    {
        counts.location_filter += 1;
        seen.insert(dedup_key.to_owned());
    }
}

fn job_json(job: &HnJob, company: &str, title: &str, location: &str) -> Value {
    let mut offer = json!({
        "url": job.url,
        "company": company,
        "title": title,
        "location": location,
        "source": "hn-hiring",
    });
    if let Some(posted_at) = job.posted_at.as_deref() {
        offer["postedAt"] = Value::String(posted_at.to_owned());
    }
    offer
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn resolve_latest_thread_id(data: &Value) -> Option<String> {
    static THREAD_TITLE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)ask\s+hn[:\s]+who\s+is\s+hiring").expect("valid HN title pattern")
    });
    data.get("hits")?.as_array()?.iter().find_map(|hit| {
        let id = hit.get("objectID")?.as_str()?;
        let title = hit.get("title")?.as_str()?;
        THREAD_TITLE.is_match(title).then(|| id.to_owned())
    })
}

fn item_api_url(id: &str) -> String {
    let mut url = Url::parse("https://hn.algolia.com/api/v1/items/").expect("valid HN URL");
    url.path_segments_mut()
        .expect("HN URL supports path segments")
        .pop_if_empty()
        .push(id);
    url.into()
}

fn parse_thread(item: &Value, thread_id: &str) -> Vec<HnJob> {
    let Some(children) = item.get("children").and_then(Value::as_array) else {
        return Vec::new();
    };
    let thread_url = format!("https://news.ycombinator.com/item?id={thread_id}");
    children
        .iter()
        .filter_map(|child| {
            if child.get("deleted").and_then(Value::as_bool) == Some(true)
                || child.get("dead").and_then(Value::as_bool) == Some(true)
            {
                return None;
            }
            let text = child
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if text.trim().is_empty() {
                return None;
            }
            let id = child
                .get("id")
                .filter(|value| !value.is_null())
                .or_else(|| child.get("objectID"))
                .map(js_string)
                .filter(|value| !value.is_empty());
            let fallback = id
                .map(|id| {
                    format!(
                        "https://news.ycombinator.com/item?id={}",
                        encode_component(&id)
                    )
                })
                .unwrap_or_else(|| thread_url.clone());
            let mut parsed = parse_hn_comment(text, &fallback)?;
            if parsed.company.is_empty() {
                parsed.company = "HN".to_owned();
            }
            parsed.posted_at = child
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_posted_date);
            Some(parsed)
        })
        .collect()
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    js_string(value)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
        Value::Null => "null".to_owned(),
    }
}

fn encode_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn parse_posted_date(raw: &str) -> Option<String> {
    let timestamp = DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc);
    (timestamp.timestamp_millis() != 0)
        .then(|| timestamp.date_naive().format("%Y-%m-%d").to_string())
}

fn parse_hn_comment(raw: &str, fallback_url: &str) -> Option<HnJob> {
    if raw.is_empty() {
        return None;
    }
    let plain = strip_comment_html(raw);
    let first_line = plain
        .split('\n')
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let parts = first_line.split('|').map(str::trim).collect::<Vec<_>>();
    let company = if parts.len() >= 3 {
        clean_company(parts[0])
    } else {
        String::new()
    };
    let location = if parts.len() >= 3 {
        URL_IN_LOCATION.replace_all(parts[2], "").trim().to_owned()
    } else {
        String::new()
    };
    let title = URL_IN_TITLE
        .replace_all(first_line, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        return None;
    }
    let header_urls = if parts.len() > 3 {
        extract_urls(&parts[3..].join(" "))
    } else {
        Vec::new()
    };
    let url = header_urls
        .first()
        .cloned()
        .or_else(|| {
            extract_urls(&plain)
                .into_iter()
                .find(|url| looks_like_job_url(url))
        })
        .unwrap_or_else(|| fallback_url.to_owned());
    if url.is_empty() {
        return None;
    }
    Some(HnJob {
        title,
        url,
        company,
        location,
        posted_at: None,
    })
}

static URL_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r#"https?://[^\s<>\"')]+"#).expect("valid HN URL pattern")
});
static URL_IN_LOCATION: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"https?://\S+").expect("valid HN location URL pattern")
});
static URL_IN_TITLE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"https?://[^\s]+").expect("valid HN title URL pattern")
});
static ANCHOR: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r#"(?i)<a\s[^>]*href="([^"]+)"[^>]*>[^\r\n]*?</a>"#)
        .expect("valid HN anchor pattern")
});
static BLOCK_TAG: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"(?i)</?(?:p|br|div|li|h[1-6])\b[^>]*>?").expect("valid HN block tag pattern")
});
static TAG: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"<([^>]*)(>?)").expect("valid HN HTML tag pattern"));
static EMPTY_BRACKETS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"\(\s*\)|\[\s*\]").expect("valid empty bracket pattern")
});
static MULTI_SPACE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"\s{2,}").expect("valid whitespace pattern"));
static JOBS_PATH: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"(?i)/(?:careers?|jobs)(?:/|$)").expect("valid careers/jobs path pattern")
});

fn strip_comment_html(raw: &str) -> String {
    let anchored = ANCHOR.replace_all(raw, "$1");
    let blocks = BLOCK_TAG.replace_all(&anchored, "\n");
    let tags = TAG.replace_all(&blocks, |capture: &regex::Captures<'_>| {
        if !capture.get(2).is_none_or(|value| value.as_str().is_empty())
            && !capture.get(1).is_none_or(|value| value.as_str().is_empty())
        {
            " ".to_owned()
        } else {
            capture.get(0).unwrap().as_str().to_owned()
        }
    });
    scan_feeds::decode_entities(&tags.replace("\r\n", "\n").replace('\r', "\n"))
}

fn clean_company(raw: &str) -> String {
    let without_urls = URL_RE.replace_all(raw, "");
    let without_empty = EMPTY_BRACKETS.replace_all(&without_urls, "");
    let cleaned = MULTI_SPACE.replace_all(&without_empty, " ");
    let cleaned = cleaned.trim();
    let placeholder = cleaned
        .trim_start_matches(|character| "[<({".contains(character))
        .trim_end_matches(|character| "]>)}".contains(character))
        .trim()
        .to_ascii_lowercase();
    if matches!(placeholder.as_str(), "company" | "company name" | "name") {
        String::new()
    } else {
        cleaned.to_owned()
    }
}

fn extract_urls(raw: &str) -> Vec<String> {
    URL_RE
        .find_iter(raw)
        .map(|matched| {
            let mut value = matched.as_str().to_owned();
            while value
                .chars()
                .last()
                .is_some_and(|character| ".,;!?)".contains(character))
            {
                value.pop();
            }
            while value.ends_with(']') && value.matches(']').count() > value.matches('[').count() {
                value.pop();
            }
            value
        })
        .collect()
}

fn looks_like_job_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if known_ats_host(&host) {
        return true;
    }
    JOBS_PATH.is_match(url.path())
}

fn known_ats_host(host: &str) -> bool {
    const DOMAIN_SUFFIXES: &[&str] = &[
        "greenhouse.io",
        "lever.co",
        "ashbyhq.com",
        "careers.hibob.com",
        "myworkdayjobs.com",
        "myworkdaysite.com",
        "icims.com",
        "successfactors.com",
        "successfactors.eu",
        "jobs2web.com",
        "dayforcehcm.com",
        "ultipro.com",
        "ultipro.ca",
        "taleo.net",
        "bamboohr.com",
        "smartrecruiters.com",
        "csod.com",
        "hirehive.com",
        "recruitmentplatform.com",
        "applicantpro.com",
        "breezy.hr",
        "homerun.co",
        "applytojob.com",
        "join.com",
        "keka.com",
        "pinpointhq.com",
        "prevueaps.ca",
        "recruitee.com",
        "schoolspring.com",
        "taleez.com",
        "teamtailor.com",
        "hire.trakstar.com",
        "recruiterbox.com",
        "jobs.personio.de",
        "jobs.personio.com",
        "turbohire.co",
        "avature.net",
        "softgarden.io",
        "hiringroom.com",
        "zohorecruit.com",
        "zohorecruit.ca",
        "zohorecruit.eu",
        "zohorecruit.in",
        "zohorecruit.com.au",
        "zohorecruit.jp",
        "zohorecruit.sa",
        "zohorecruit.com.cn",
    ];
    if DOMAIN_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
    {
        return true;
    }
    const EXACT: &[&str] = &[
        "workforcenow.adp.com",
        "www.comeet.com",
        "www.comeet.co",
        "jobs.gem.com",
        "api.gem.com",
        "jobs.jobvite.com",
        "app.jobvite.com",
        "app.mokahr.com",
        "hire-r1.mokahr.com",
        "recruiting.paylocity.com",
        "jobs.polymer.co",
        "api.polymer.co",
        "ats.rippling.com",
        "apply.workable.com",
        "www.applitrack.com",
        "applitrack.com",
        "app.careerpuck.com",
        "careers-api.clearcompany.com",
        "careers-content.clearcompany.com",
        "jobs.deel.com",
        "app.dover.com",
        "careers.kula.ai",
        "secure.collage.co",
        "api.collage.co",
        "www.paycomonline.net",
        "www.notion.site",
    ];
    if EXACT.contains(&host) {
        return true;
    }
    host.strip_suffix(".notion.site")
        .is_some_and(|tenant| !tenant.is_empty() && !tenant.contains('.'))
        || host
            .strip_suffix(".darwinbox.in")
            .or_else(|| host.strip_suffix(".darwinbox.com"))
            .is_some_and(valid_tenant)
        || host.strip_suffix(".eightfold.ai").is_some_and(|tenant| {
            !tenant.is_empty()
                && tenant
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        || host
            .strip_suffix(".career.velorahr.com")
            .is_some_and(valid_tenant)
        || host.strip_suffix(".inhire.app").is_some_and(|tenant| {
            valid_tenant(tenant) && !["api", "www", "files"].contains(&tenant)
        })
        || host.strip_suffix(".intervieweb.it").is_some_and(|tenant| {
            valid_tenant(tenant) && !["inrecruiting", "www"].contains(&tenant)
        })
        || is_oraclecloud_host(host)
}

fn valid_tenant(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
}

fn is_oraclecloud_host(host: &str) -> bool {
    let Some(suffix) = host.strip_prefix("oraclecloud") else {
        return false;
    };
    let Some(number) = suffix.strip_suffix(".com") else {
        return false;
    };
    matches!(number, "") || (1..=99).any(|n| number == n.to_string())
}

fn truncate_utf16(text: &str, maximum: usize) -> String {
    let units = text.encode_utf16().take(maximum).collect::<Vec<_>>();
    String::from_utf16_lossy(&units)
}

fn key(name: &str) -> YamlValue {
    YamlValue::String(name.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        path::PathBuf,
        sync::{
            Mutex,
            atomic::{AtomicU64, Ordering},
        },
    };

    use axum::http::StatusCode;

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
                .join(format!("career-ops-hn-scan-{}-{id}", std::process::id()));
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

        fn write(&self, relative: &str, content: &str) {
            let path = self.data.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[derive(Default)]
    struct StubFetcher {
        responses: HashMap<String, Value>,
        gemini_response: Option<Value>,
        calls: Mutex<Vec<(String, Value)>>,
        failure: Option<String>,
    }

    impl HnFetcher for StubFetcher {
        fn get_json<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                if let Some(message) = self.failure.as_ref() {
                    return Err(message.clone());
                }
                self.responses
                    .get(url)
                    .cloned()
                    .ok_or_else(|| format!("unexpected URL: {url}"))
            })
        }

        fn post_json<'a>(
            &'a self,
            url: &'a str,
            _api_key: &'a str,
            body: &'a Value,
        ) -> FetchFuture<'a> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push((url.to_owned(), body.clone()));
                self.gemini_response
                    .clone()
                    .ok_or_else(|| "missing Gemini fixture".to_owned())
            })
        }
    }

    fn thread_fixture(children: Vec<Value>) -> (String, HashMap<String, Value>) {
        let id = "424242".to_owned();
        let mut responses = HashMap::new();
        responses.insert(
            SEARCH_URL.to_owned(),
            json!({"hits": [
                {"objectID":"irrelevant", "title":"Tell HN: Who is hiring?"},
                {"objectID":id, "title":"Ask HN: Who is hiring? (December 2026)"}
            ]}),
        );
        responses.insert(item_api_url(&id), json!({"children": children}));
        (id, responses)
    }

    fn test_options(api_key: Option<&str>) -> ScanOptions {
        ScanOptions {
            api_key: api_key.map(str::to_owned),
            model_name: "gemini-3.6-flash".to_owned(),
        }
    }

    async fn result_body(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[test]
    fn ac_391_hn_parser_selects_header_ats_and_careers_urls_and_decodes_html() {
        let html = "<p>Beta &amp; Co | Staff SWE | New York, NY | <a href=\"https://beta.io/jobs\">apply</a></p>";
        let parsed = parse_hn_comment(html, "https://news.ycombinator.com/item?id=1").unwrap();
        assert_eq!(parsed.company, "Beta & Co");
        assert_eq!(parsed.location, "New York, NY");
        assert_eq!(parsed.url, "https://beta.io/jobs");

        let two_fields = parse_hn_comment("Acme | Engineer", "https://example.test/1").unwrap();
        assert_eq!(two_fields.company, "");

        let body_url = parse_hn_comment(
            "Acme | Platform Engineer | Remote\nHomepage https://acme.example and apply https://jobs.lever.co/acme/1",
            "https://news.ycombinator.com/item?id=2",
        )
        .unwrap();
        assert_eq!(body_url.url, "https://jobs.lever.co/acme/1");
        let fallback = parse_hn_comment(
            "Acme | Designer | Remote\nPress: https://press.example/news",
            "https://news.ycombinator.com/item?id=3",
        )
        .unwrap();
        assert_eq!(fallback.url, "https://news.ycombinator.com/item?id=3");
        assert!(parse_hn_comment("<p>\n</p>", "").is_none());
    }

    #[test]
    fn ac_391_hn_provider_skips_dead_comments_and_keeps_comment_dates_and_permalinks() {
        let item = json!({"children": [
            {"id": 11, "text":"Acme | Software Engineer | Remote", "created_at":"2026-09-01T12:00:00Z"},
            {"id": 12, "deleted":true, "text":"Deleted | Software Engineer | Remote"},
            {"id": 13, "dead":true, "text":"Dead | Software Engineer | Remote"},
            {"id": 14, "text":"  "},
        ]});
        let jobs = parse_thread(&item, "424242");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].url, "https://news.ycombinator.com/item?id=11");
        assert_eq!(jobs[0].posted_at.as_deref(), Some("2026-09-01"));
        assert_eq!(jobs[0].company, "Acme");
    }

    #[tokio::test]
    async fn ac_391_hn_scan_applies_seen_blacklist_keyword_location_and_persists_date() {
        let root = TempRoot::new();
        root.write(
            "portals.yml",
            "hn_hiring:\n  keywords: Software Engineer\ntitle_filter:\n  negative: ['word:Intern']\nlocation_filter:\n  allow: [Remote, Berlin]\n",
        );
        root.write(
            "data/blacklist.md",
            "| Company | Since | Scope | Reason |\n|---|---|---|---|\n| Initech | 2026-01-01 | | |\n",
        );
        root.write(
            "data/scan-history.tsv",
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\nhttps://seen.example/jobs/5\t2026-12-01\thn-hiring\tEngineer\tSeen Co\tadded\tRemote\n",
        );
        let children = vec![
            json!({"id":1,"text":"Stripe | Software Engineer | Remote | https://stripe.example/jobs/1","created_at":"2026-10-12T10:00:00Z"}),
            json!({"id":2,"text":"Pastry | Pastry Chef | Remote | https://pastry.example/jobs/2"}),
            json!({"id":3,"text":"Initech | Software Engineer | Remote | https://initech.example/jobs/3"}),
            json!({"id":4,"text":"Acme | Software Engineer | Tokyo | https://acme.example/jobs/4"}),
            json!({"id":5,"text":"Old | Software Engineer | Remote | https://seen.example/jobs/5"}),
            json!({"id":6,"text":"Globex | Software Engineer Intern | Berlin | https://globex.example/jobs/6"}),
        ];
        let (_, responses) = thread_fixture(children);
        let fetcher = StubFetcher {
            responses,
            ..StubFetcher::default()
        };
        let (status, body) =
            result_body(scan(&root.state(), &fetcher, test_options(None)).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["fetched"], 6);
        assert_eq!(body["added"], 1);
        assert_eq!(body["skipped"]["alreadySeen"], 1);
        assert_eq!(body["skipped"]["blacklisted"], 1);
        assert_eq!(body["skipped"]["titleFilter"], 2);
        assert_eq!(body["skipped"]["locationFilter"], 1);

        let pipeline = fs::read_to_string(root.data.join("data/pipeline.md")).unwrap();
        assert!(
            pipeline.contains(
                "https://stripe.example/jobs/1 | Stripe | Stripe / Software Engineer / Remote / | Remote | posted: 2026-10-12"
            ),
            "{pipeline}"
        );
        let history = fs::read_to_string(root.data.join("data/scan-history.tsv")).unwrap();
        let row = history
            .lines()
            .find(|line| line.contains("stripe.example"))
            .unwrap();
        let columns = row.split('\t').collect::<Vec<_>>();
        assert_eq!(columns[2], "hn-hiring");
        assert_eq!(columns[8], "2026-10-12");
    }

    #[tokio::test]
    async fn ac_391_hn_ai_extracts_only_keyword_matches_and_keeps_privacy_blocks_unseen() {
        let root = TempRoot::new();
        root.write(
            "portals.yml",
            "hn_hiring:\n  keywords: [Software Engineer]\n",
        );
        root.write(
            "config/privacy.yml",
            "protected:\n  full_name: 'Nina Example Person'\n",
        );
        let (_, responses) = thread_fixture(vec![
            json!({"id":10,"text":"Acme | Software Engineer | Remote | https://acme.example/jobs/10\nBody-only details"}),
            json!({"id":11,"text":"Nina Example Person | Software Engineer | Remote | https://nina.example/jobs/11"}),
            json!({"id":12,"text":"Baker | Pastry Chef | Remote | https://baker.example/jobs/12"}),
        ]);
        let gemini_response = json!({"candidates":[{"content":{"parts":[{"text":"company: Acme\ntitle: Engineer\nlocation: Remote"}]}}]});
        let fetcher = StubFetcher {
            responses,
            gemini_response: Some(gemini_response),
            ..StubFetcher::default()
        };
        let (status, body) =
            result_body(scan(&root.state(), &fetcher, test_options(Some("test-key"))).await).await;

        assert_eq!(status, StatusCode::MULTI_STATUS, "{body}");
        assert_eq!(body["aiCalls"], 2);
        assert_eq!(body["aiFailures"], 1);
        assert_eq!(body["added"], 1);
        let called = fetcher.calls.lock().unwrap();
        assert_eq!(
            called.len(),
            1,
            "only the clear matching posting reaches Gemini"
        );
        let prompt = called[0].1["contents"][0]["parts"][0]["text"]
            .as_str()
            .unwrap();
        assert!(prompt.contains("Acme"));
        assert!(!prompt.contains("Body-only details"));
        assert!(!prompt.contains("Nina Example Person"));

        let history = fs::read_to_string(root.data.join("data/scan-history.tsv")).unwrap();
        assert!(
            !history.contains("nina.example"),
            "privacy-blocked posts remain eligible next run"
        );
    }

    #[tokio::test]
    async fn ac_391_hn_all_provider_failures_return_bad_gateway_json() {
        let root = TempRoot::new();
        root.write("portals.yml", "hn_hiring: {keywords: [Engineer]}\n");
        let fetcher = StubFetcher {
            failure: Some("fixture HTTP 503".to_owned()),
            ..StubFetcher::default()
        };
        let (status, body) =
            result_body(scan(&root.state(), &fetcher, test_options(None)).await).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"], "fixture HTTP 503");
    }

    #[tokio::test]
    async fn ac_391_hn_all_gemini_failures_return_bad_gateway_json() {
        let root = TempRoot::new();
        root.write("portals.yml", "hn_hiring: {keywords: [Engineer]}\n");
        let (_, responses) = thread_fixture(vec![
            json!({"id":20,"text":"Acme | Software Engineer | Remote | https://acme.example/jobs/20"}),
            json!({"id":21,"text":"Beta | Software Engineer | Remote | https://beta.example/jobs/21"}),
        ]);
        let fetcher = StubFetcher {
            responses,
            gemini_response: Some(json!({"error":{"message":"quota exceeded"}})),
            ..StubFetcher::default()
        };

        let (status, body) =
            result_body(scan(&root.state(), &fetcher, test_options(Some("test-key"))).await).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["aiCalls"], 2);
        assert_eq!(body["aiFailures"], 2);
        assert_eq!(body["firstAiError"], "gemini-3.6-flash: quota exceeded");
        assert_eq!(fetcher.calls.lock().unwrap().len(), 2);
        assert!(!root.data.join("data/scan-history.tsv").exists());
    }

    #[test]
    fn ac_391_hn_parser_handles_scalar_keywords_and_yaml_extraction_shapes() {
        let config: YamlValue =
            profile::parse_yaml("hn_hiring:\n  keywords: Platform Engineer\n").unwrap();
        assert_eq!(
            hn_keywords(config.as_mapping().unwrap()),
            ["Platform Engineer"]
        );
        let parsed =
            profile::parse_yaml("company: 1010\ntitle: Engineer\nlocation: [Remote, NYC]\n")
                .unwrap();
        let mapping = parsed.as_mapping().unwrap();
        assert_eq!(yaml_text(mapping.get(key("company"))), "1010");
        assert_eq!(yaml_text(mapping.get(key("location"))), "Remote, NYC");
        assert!(yaml_truthy(&YamlValue::Sequence(Vec::new())));
        assert_eq!(truncate_utf16("A🙂B", 2), "A�");
    }
}
