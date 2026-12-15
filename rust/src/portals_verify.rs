use std::{
    collections::HashSet,
    fs,
    future::Future,
    net::{IpAddr, Ipv4Addr},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{Json, extract::State};
use serde_json::{Value as JsonValue, json};
use serde_yaml_ng::Value as YamlValue;
use url::{Host, Url};

use crate::{AppState, storage::decode_utf8_lossy, workplace_policy};

const VERIFY_FLOOR: Duration = Duration::from_secs(110);
const VERIFY_PER_ENTRY: Duration = Duration::from_millis(250);
const VERIFY_CAP: Duration = Duration::from_secs(1_140);
const DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024;
const ASHBY_MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_PROBE_REDIRECTS: usize = 5;
const CAREER_OPS_USER_AGENT: &str =
    "Mozilla/5.0 (compatible; career-ops/1.0; +https://github.com/career-ops-hq/career-ops)";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ats {
    Greenhouse,
    Ashby,
    Lever { eu: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FeedProvider {
    Arbeitnow,
    FourDayWeek,
    Himalayas,
    Remotive,
    RemoteOk,
    CryptocurrencyJobs,
    LaraJobs,
    NoDesk,
    ZohoRecruit,
    WorkingNomads,
    WeWorkRemotely,
    Jobspresso,
    WpJobManager,
    Jobicy,
    RemoteCom,
    Tencent,
    SmartRecruiters,
    BambooHr,
}

impl FeedProvider {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "arbeitnow" => Some(Self::Arbeitnow),
            "4dayweek" => Some(Self::FourDayWeek),
            "himalayas" => Some(Self::Himalayas),
            "remotive" => Some(Self::Remotive),
            "remoteok" => Some(Self::RemoteOk),
            "cryptocurrencyjobs" => Some(Self::CryptocurrencyJobs),
            "larajobs" => Some(Self::LaraJobs),
            "nodesk" => Some(Self::NoDesk),
            "zoho-recruit" => Some(Self::ZohoRecruit),
            "workingnomads" => Some(Self::WorkingNomads),
            "weworkremotely" => Some(Self::WeWorkRemotely),
            "jobspresso" => Some(Self::Jobspresso),
            "wp-job-manager" => Some(Self::WpJobManager),
            "jobicy" => Some(Self::Jobicy),
            "remote-com" => Some(Self::RemoteCom),
            "tencent" => Some(Self::Tencent),
            "smartrecruiters" => Some(Self::SmartRecruiters),
            "bamboohr" => Some(Self::BambooHr),
            _ => None,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Arbeitnow => "arbeitnow",
            Self::FourDayWeek => "4dayweek",
            Self::Himalayas => "himalayas",
            Self::Remotive => "remotive",
            Self::RemoteOk => "remoteok",
            Self::CryptocurrencyJobs => "cryptocurrencyjobs",
            Self::LaraJobs => "larajobs",
            Self::NoDesk => "nodesk",
            Self::ZohoRecruit => "zoho-recruit",
            Self::WorkingNomads => "workingnomads",
            Self::WeWorkRemotely => "weworkremotely",
            Self::Jobspresso => "jobspresso",
            Self::WpJobManager => "wp-job-manager",
            Self::Jobicy => "jobicy",
            Self::RemoteCom => "remote-com",
            Self::Tencent => "tencent",
            Self::SmartRecruiters => "smartrecruiters",
            Self::BambooHr => "bamboohr",
        }
    }
}

impl Ats {
    fn id(self) -> &'static str {
        match self {
            Self::Greenhouse => "greenhouse",
            Self::Ashby => "ashby",
            Self::Lever { .. } => "lever",
        }
    }

    fn url(self, slug: &str, bases: &ProbeBases) -> String {
        match self {
            Self::Greenhouse => {
                format!("{}/{slug}/jobs", bases.greenhouse_api.trim_end_matches('/'))
            }
            Self::Ashby => format!(
                "{}/{slug}?includeCompensation=true",
                bases.ashby_api.trim_end_matches('/')
            ),
            Self::Lever { eu: false } => {
                format!("{}/{slug}", bases.lever_api.trim_end_matches('/'))
            }
            Self::Lever { eu: true } => {
                format!("{}/{slug}", bases.lever_eu_api.trim_end_matches('/'))
            }
        }
    }

    fn default_timeout(self) -> Duration {
        match self {
            Self::Ashby | Self::Lever { .. } => Duration::from_secs(30),
            Self::Greenhouse => Duration::from_secs(10),
        }
    }

    fn default_max_bytes(self) -> usize {
        match self {
            Self::Ashby => ASHBY_MAX_BYTES,
            _ => DEFAULT_MAX_BYTES,
        }
    }

    fn owner_url(self, slug: &str, bases: &ProbeBases) -> String {
        match self {
            Self::Greenhouse => format!("{}/{slug}", bases.greenhouse_api.trim_end_matches('/')),
            Self::Ashby => format!("{}/{slug}", bases.ashby_board.trim_end_matches('/')),
            Self::Lever { eu: false } => {
                format!("{}/{slug}", bases.lever_board.trim_end_matches('/'))
            }
            Self::Lever { eu: true } => {
                format!("{}/{slug}", bases.lever_eu_board.trim_end_matches('/'))
            }
        }
    }

    fn owner_is_html(self) -> bool {
        !matches!(self, Self::Greenhouse)
    }

    fn embed_url(self, slug: &str, bases: &ProbeBases) -> Option<String> {
        matches!(self, Self::Ashby).then(|| {
            format!(
                "{}/{}?embed=js",
                bases.ashby_board.trim_end_matches('/'),
                percent_encode_path_segment(slug)
            )
        })
    }

    fn job_count(self, value: &JsonValue) -> Option<usize> {
        match self {
            Self::Greenhouse | Self::Ashby => value.get("jobs")?.as_array().map(|jobs| jobs.len()),
            Self::Lever { .. } => value.as_array().map(|jobs| jobs.len()),
        }
    }
}

#[derive(Clone, Debug)]
struct ProbeBases {
    greenhouse_api: String,
    ashby_api: String,
    ashby_board: String,
    lever_api: String,
    lever_eu_api: String,
    lever_board: String,
    lever_eu_board: String,
    arbeitnow_feed: String,
    fourdayweek_feed: String,
    himalayas_feed: String,
    remotive_feed: String,
    remoteok_feed: String,
    cryptocurrencyjobs_feed: String,
    larajobs_feed: String,
    nodesk_feed: String,
    workingnomads_feed: String,
    weworkremotely_feed: String,
    jobspresso_feed: String,
    wp_job_manager_feed_base: Option<String>,
    jobicy_feed: String,
    remote_com_feed: String,
    tencent_feed: String,
    smartrecruiters_api: String,
    bamboohr_origin_override: Option<String>,
    allow_private_initial_host: bool,
    allow_private_redirect_hosts: bool,
}

impl Default for ProbeBases {
    fn default() -> Self {
        Self {
            greenhouse_api: "https://boards-api.greenhouse.io/v1/boards".to_owned(),
            ashby_api: "https://api.ashbyhq.com/posting-api/job-board".to_owned(),
            ashby_board: "https://jobs.ashbyhq.com".to_owned(),
            lever_api: "https://api.lever.co/v0/postings".to_owned(),
            lever_eu_api: "https://api.eu.lever.co/v0/postings".to_owned(),
            lever_board: "https://jobs.lever.co".to_owned(),
            lever_eu_board: "https://jobs.eu.lever.co".to_owned(),
            arbeitnow_feed: "https://www.arbeitnow.com/api/job-board-api".to_owned(),
            fourdayweek_feed: "https://4dayweek.io/api/v2/jobs".to_owned(),
            himalayas_feed: "https://himalayas.app/jobs/api?limit=20".to_owned(),
            remotive_feed: "https://remotive.com/api/remote-jobs".to_owned(),
            remoteok_feed: "https://remoteok.com/api".to_owned(),
            cryptocurrencyjobs_feed: crate::cryptocurrencyjobs::FEED_URL.to_owned(),
            larajobs_feed: crate::larajobs::FEED_URL.to_owned(),
            nodesk_feed: crate::nodesk::FEED_URL.to_owned(),
            workingnomads_feed: "https://www.workingnomads.com/api/exposed_jobs/".to_owned(),
            weworkremotely_feed: "https://weworkremotely.com/remote-jobs.rss".to_owned(),
            jobspresso_feed: "https://jobspresso.co/feed/job_feed/".to_owned(),
            wp_job_manager_feed_base: None,
            jobicy_feed: "https://jobicy.com/api/v2/remote-jobs".to_owned(),
            remote_com_feed: "https://apply.remote.com/api/public/jobs".to_owned(),
            tencent_feed: crate::scan_feeds::TENCENT_API_URL.to_owned(),
            smartrecruiters_api: "https://api.smartrecruiters.com/v1/companies".to_owned(),
            bamboohr_origin_override: None,
            allow_private_initial_host: false,
            allow_private_redirect_hosts: false,
        }
    }
}

#[derive(Clone, Debug)]
struct PortalEntry {
    name: String,
    ats: Option<Ats>,
    slug: Option<String>,
    provider: Option<String>,
    max_pages: Option<usize>,
    posts_per_page: Option<usize>,
    jobicy_config: JsonValue,
    timeout: Duration,
    max_bytes: usize,
    has_max_bytes_override: bool,
    ashby_embed: bool,
    unsupported: Option<String>,
}

#[derive(Clone, Debug)]
struct CompanyResult {
    name: String,
    status: &'static str,
    detail: String,
}

pub async fn get(State(state): State<AppState>) -> Json<JsonValue> {
    let Some(data_root) = state.data_root.as_deref() else {
        return unavailable(
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let portals = workplace_policy::portals_path(data_root, state.portals_override.as_deref());
    let bytes = match fs::read(&portals) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Json(json!({"available": true, "configured": false, "companies": []}));
        }
        Err(error) => return unavailable(&format!("Could not read portals.yml: {error}")),
    };
    let source = decode_utf8_lossy(&bytes);
    let config: YamlValue = match serde_yaml_ng::from_str(&source) {
        Ok(config) => config,
        Err(error) => return unavailable(&format!("Error: {error}")),
    };
    let entries = portal_entries(&config);
    if let Some(unsupported) = entries.iter().find_map(|entry| entry.unsupported.as_ref()) {
        return unavailable(unsupported);
    }
    let entry_count = entries.len();
    let timeout = verify_timeout(entry_count);
    match tokio::time::timeout(timeout, verify_entries(entries, ProbeBases::default())).await {
        Ok(Ok(companies)) => Json(json!({
            "available": true,
            "configured": true,
            "companies": companies.into_iter().map(|company| json!({
                "name": company.name,
                "status": company.status,
                "detail": company.detail,
            })).collect::<Vec<_>>(),
        })),
        Ok(Err(error)) => unavailable(&error),
        Err(_) => unavailable(&format!(
            "portal check timed out after {}s checking {} portals; retry the check",
            (timeout.as_millis() + 500) / 1000,
            entry_count
        )),
    }
}

/// Fetch one fixed, public provider URL with the same address pinning,
/// redirect refusal, timeout, and response-size guard used by the verifier.
/// Provider adapters opt into the legacy bounded retry policy individually.
pub(crate) async fn fetch_public_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    retry_transient: bool,
) -> Result<JsonValue, String> {
    let policy = if retry_transient {
        JsonRetryPolicy::Transient
    } else {
        JsonRetryPolicy::None
    };
    fetch_public_json_with_policy(raw_url, timeout, max_bytes, policy).await
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LeverJsonError {
    TooLarge,
    Request(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AshbyJsonError {
    TooLarge,
    Request(String),
}

/// Fetch one bounded Lever JSON response with public-address pinning and
/// redirect refusal. The typed size error lets the configured-feed adapter
/// switch from its full-board read to pagination without matching error text.
pub(crate) async fn fetch_public_lever_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    retry_transient: bool,
) -> Result<JsonValue, LeverJsonError> {
    fetch_public_lever_json_with_bases(
        raw_url,
        timeout,
        max_bytes,
        retry_transient,
        &ProbeBases::default(),
    )
    .await
}

async fn fetch_public_lever_json_with_bases(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    retry_transient: bool,
    bases: &ProbeBases,
) -> Result<JsonValue, LeverJsonError> {
    let url = Url::parse(raw_url).map_err(|error| LeverJsonError::Request(error.to_string()))?;
    if url.scheme() != "https" && !(bases.allow_private_initial_host && url.scheme() == "http") {
        return Err(LeverJsonError::Request(
            "provider URL must use HTTPS".to_owned(),
        ));
    }
    let policy = if retry_transient {
        JsonRetryPolicy::Transient
    } else {
        JsonRetryPolicy::None
    };
    let bytes = retry_fetch_with_policy(
        || fetch_body(raw_url, timeout, max_bytes, false, bases),
        policy,
    )
    .await
    .map_err(|error| match error {
        FetchError::TooLarge => LeverJsonError::TooLarge,
        error => LeverJsonError::Request(fetch_error_message(error)),
    })?;
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(body)
        .map_err(|error| LeverJsonError::Request(format!("invalid JSON response: {error}")))
}

/// Fetch a Greenhouse board list with its host-specific 403 retry exception.
pub(crate) async fn fetch_public_greenhouse_list_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<JsonValue, String> {
    fetch_public_json_with_policy(raw_url, timeout, max_bytes, JsonRetryPolicy::GreenhouseList)
        .await
}

/// Fetch an Ashby posting API document using its slower, provider-specific
/// retry ladder while retaining the shared public-address and size checks.
pub(crate) async fn fetch_public_ashby_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<JsonValue, String> {
    fetch_public_json_with_policy(raw_url, timeout, max_bytes, JsonRetryPolicy::Ashby).await
}

/// Fetch an Ashby posting API document with a typed size error so configured
/// feeds can use the embed listing only for the provider's oversized-board case.
pub(crate) async fn fetch_public_ashby_feed_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<JsonValue, AshbyJsonError> {
    fetch_public_ashby_feed_json_with_bases(raw_url, timeout, max_bytes, &ProbeBases::default())
        .await
}

async fn fetch_public_ashby_feed_json_with_bases(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<JsonValue, AshbyJsonError> {
    let url = Url::parse(raw_url).map_err(|error| AshbyJsonError::Request(error.to_string()))?;
    if (url.scheme() != "https" && !(bases.allow_private_initial_host && url.scheme() == "http"))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(AshbyJsonError::Request(
            "provider URL must use HTTPS".to_owned(),
        ));
    }
    let bytes = retry_fetch_with_policy(
        || fetch_body(raw_url, timeout, max_bytes, false, bases),
        JsonRetryPolicy::Ashby,
    )
    .await
    .map_err(|error| match error {
        FetchError::TooLarge => AshbyJsonError::TooLarge,
        error => AshbyJsonError::Request(fetch_error_message(error)),
    })?;
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(body)
        .map_err(|error| AshbyJsonError::Request(format!("invalid JSON response: {error}")))
}

/// Fetch a SmartRecruiters list page with the provider's three transient retries.
pub(crate) async fn fetch_public_smartrecruiters_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<JsonValue, String> {
    fetch_public_json_with_policy(
        raw_url,
        timeout,
        max_bytes,
        JsonRetryPolicy::SmartRecruiters,
    )
    .await
}

async fn fetch_public_json_with_policy(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    policy: JsonRetryPolicy,
) -> Result<JsonValue, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https" {
        return Err("provider URL must use HTTPS".to_owned());
    }
    let bases = ProbeBases::default();
    let bytes = retry_fetch_with_policy(
        || fetch_body(raw_url, timeout, max_bytes, false, &bases),
        policy,
    )
    .await
    .map_err(fetch_error_message)?;
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(body).map_err(|error| format!("invalid JSON response: {error}"))
}

#[derive(Clone, Copy)]
enum JsonRetryPolicy {
    None,
    Transient,
    GreenhouseList,
    Ashby,
    SmartRecruiters,
}

impl JsonRetryPolicy {
    fn retries(self, error: &FetchError) -> bool {
        match self {
            Self::None => false,
            Self::Transient => error.retryable(),
            Self::GreenhouseList => error.greenhouse_list_retryable(),
            Self::Ashby => error.retryable(),
            Self::SmartRecruiters => error.retryable(),
        }
    }

    fn max_retries(self) -> u32 {
        match self {
            Self::SmartRecruiters => 3,
            _ => 2,
        }
    }

    fn base_delay_ms(self) -> u64 {
        match self {
            Self::Ashby => 1_000,
            _ => 500,
        }
    }
}

async fn retry_fetch_with_policy<T, F, Fut>(
    mut request: F,
    policy: JsonRetryPolicy,
) -> Result<T, FetchError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, FetchError>>,
{
    let mut retries = 0u32;
    loop {
        match request().await {
            Ok(value) => return Ok(value),
            Err(error) if policy.retries(&error) && retries < policy.max_retries() => {
                tokio::time::sleep(retry_delay(&error, retries, policy)).await;
                retries += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

fn retry_delay(error: &FetchError, retries: u32, policy: JsonRetryPolicy) -> Duration {
    let retry_after = match error {
        FetchError::Http { retry_after, .. } => retry_after.as_deref().and_then(parse_retry_after),
        _ => None,
    };
    let jitter_cap = 250u64;
    let cap_without_jitter = 8_000u64.saturating_sub(jitter_cap);
    let backoff = policy
        .base_delay_ms()
        .saturating_mul(2u64.saturating_pow(retries))
        .min(cap_without_jitter);
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64
        % (jitter_cap + 1);
    Duration::from_millis(
        retry_after
            .map(|milliseconds| milliseconds.min(32_000))
            .unwrap_or(backoff + jitter),
    )
}

/// Fetch one bounded public JSON endpoint with POST. Redirects are refused,
/// DNS answers are pinned and checked, and the response cap is enforced while
/// streaming. This is used by native Workday discovery, whose CXS endpoint
/// accepts a paging document in the request body.
pub(crate) async fn fetch_public_json_post(
    raw_url: &str,
    body: &JsonValue,
    timeout: Duration,
    max_bytes: usize,
    headers: &[(&str, &str)],
) -> Result<JsonValue, String> {
    fetch_public_workday_json_post_once(raw_url, body, timeout, max_bytes, headers)
        .await
        .map_err(|error| error.message)
}

pub(crate) async fn fetch_public_workday_json_post_once(
    raw_url: &str,
    body: &JsonValue,
    timeout: Duration,
    max_bytes: usize,
    headers: &[(&str, &str)],
) -> Result<JsonValue, WorkdayJsonError> {
    fetch_public_workday_json_post_with_bases(
        raw_url,
        body,
        timeout,
        max_bytes,
        headers,
        &ProbeBases::default(),
    )
    .await
}

async fn fetch_public_workday_json_post_with_bases(
    raw_url: &str,
    body: &JsonValue,
    timeout: Duration,
    max_bytes: usize,
    headers: &[(&str, &str)],
    bases: &ProbeBases,
) -> Result<JsonValue, WorkdayJsonError> {
    let url = Url::parse(raw_url).map_err(|error| WorkdayJsonError::terminal(error.to_string()))?;
    if (url.scheme() != "https" && !(bases.allow_private_initial_host && url.scheme() == "http"))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(WorkdayJsonError::terminal(
            "provider URL must be a public HTTPS URL".to_owned(),
        ));
    }
    let client = client_for_url(&url, bases.allow_private_initial_host)
        .await
        .map_err(WorkdayJsonError::from_fetch_error)?;
    let mut request = client
        .post(url)
        .timeout(timeout)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_string());
    for &(name, value) in headers {
        request = request.header(name, value);
    }
    let mut response = request
        .send()
        .await
        .map_err(FetchError::from_request_error)
        .map_err(WorkdayJsonError::from_fetch_error)?;
    let status = response.status();
    if !status.is_success() {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let cf_challenge = response
            .headers()
            .get("cf-mitigated")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("challenge"));
        let body_prefix = response_prefix(&mut response, 200).await;
        let mut error = WorkdayJsonError::from_fetch_error(FetchError::Http {
            status,
            retry_after,
            cf_challenge,
        });
        error.body_prefix = (!body_prefix.is_empty()).then_some(body_prefix);
        return Err(error);
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(WorkdayJsonError::from_fetch_error(FetchError::TooLarge));
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len().saturating_add(chunk.len()) <= max_bytes => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(Some(_)) => return Err(WorkdayJsonError::from_fetch_error(FetchError::TooLarge)),
            Ok(None) => break,
            Err(error) => {
                return Err(WorkdayJsonError::from_fetch_error(
                    FetchError::from_request_error(error),
                ));
            }
        }
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(bytes)
        .map_err(|error| WorkdayJsonError::terminal(format!("invalid JSON response: {error}")))
}

async fn response_prefix(response: &mut reqwest::Response, limit: usize) -> String {
    let mut bytes = Vec::with_capacity(limit);
    while bytes.len() < limit {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = (limit - bytes.len()).min(chunk.len());
                bytes.extend_from_slice(&chunk[..take]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) async fn fetch_public_jobicy_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    retry_transient: bool,
) -> Result<JsonValue, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https" {
        return Err("provider URL must use HTTPS".to_owned());
    }
    fetch_jobicy_json_with_bases(
        &url,
        timeout,
        max_bytes,
        retry_transient,
        &ProbeBases::default(),
    )
    .await
}

async fn fetch_jobicy_json_with_bases(
    url: &Url,
    timeout: Duration,
    max_bytes: usize,
    retry_transient: bool,
    bases: &ProbeBases,
) -> Result<JsonValue, String> {
    let mut retries = 0u32;
    loop {
        match fetch_jobicy_body(url, timeout, max_bytes, bases.allow_private_initial_host).await {
            Ok((status, _retry_after, _location, body)) if status.is_success() => {
                let body = body.strip_prefix('\u{feff}').unwrap_or(&body);
                return serde_json::from_str(body)
                    .map_err(|error| format!("invalid JSON response: {error}"));
            }
            Ok((status, retry_after, _location, body)) => {
                let error = FetchError::Http {
                    status,
                    retry_after: retry_after.clone(),
                    cf_challenge: false,
                };
                if retry_transient && error.retryable() && retries < 2 {
                    retry_jobicy_request(&error, retries).await;
                    retries += 1;
                    continue;
                }
                return Err(jobicy_response_error(status, &body));
            }
            Err(error) if retry_transient && error.0.retryable() && retries < 2 => {
                retry_jobicy_request(&error.0, retries).await;
                retries += 1;
            }
            Err((error, body)) => {
                if let FetchError::Http { status, .. } = error {
                    return Err(jobicy_response_error(status, body.as_deref().unwrap_or("")));
                }
                return Err(fetch_error_message(error));
            }
        }
    }
}

async fn fetch_jobicy_body(
    url: &Url,
    timeout: Duration,
    max_bytes: usize,
    allow_private_hosts: bool,
) -> Result<
    (reqwest::StatusCode, Option<String>, Option<String>, String),
    (FetchError, Option<String>),
> {
    let client = client_for_url(url, allow_private_hosts)
        .await
        .map_err(|error| (error, None))?;
    let mut response = client
        .get(url.clone())
        .timeout(timeout)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| (FetchError::from_request_error(error), None))?;
    let status = response.status();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err((FetchError::TooLarge, None));
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len().saturating_add(chunk.len()) <= max_bytes => {
                body.extend_from_slice(&chunk);
            }
            Ok(Some(_)) => return Err((FetchError::TooLarge, None)),
            Ok(None) => {
                return Ok((
                    status,
                    retry_after,
                    location,
                    String::from_utf8_lossy(&body).into_owned(),
                ));
            }
            Err(error) => return Err((FetchError::from_request_error(error), None)),
        }
    }
}

async fn retry_jobicy_request(error: &FetchError, retries: u32) {
    let retry_after = match error {
        FetchError::Http { retry_after, .. } => retry_after.as_deref().and_then(parse_retry_after),
        _ => None,
    };
    let backoff = (500u64.saturating_mul(2u64.pow(retries))).min(7_750);
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64
        % 251;
    let delay = retry_after
        .map(|milliseconds| milliseconds.min(32_000))
        .unwrap_or(backoff + jitter);
    tokio::time::sleep(Duration::from_millis(delay)).await;
}

fn jobicy_response_error(status: reqwest::StatusCode, body: &str) -> String {
    if status.as_u16() != 400 {
        return format!("HTTP {status}");
    }
    let detail = serde_json::from_str::<JsonValue>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        });
    let Some(detail) = detail else {
        return format!("HTTP {status}");
    };
    let clean = detail
        .chars()
        .filter(|character| *character >= ' ' && *character != '\u{7f}')
        .take(300)
        .collect::<String>()
        .trim()
        .to_owned();
    if clean.is_empty() {
        format!("HTTP {status}")
    } else {
        format!(
            "Jobicy rejected the request (HTTP {}): {clean}",
            status.as_u16()
        )
    }
}

/// Fetch one fixed public HTML URL with redirects and retries disabled.
/// Provider-specific callers supply the timeout and bounded body size.
pub(crate) async fn fetch_public_html(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https" {
        return Err("provider URL must use HTTPS".to_owned());
    }
    fetch_html_with_bases(raw_url, timeout, max_bytes, &ProbeBases::default()).await
}

/// Fetch an arbitrary public posting page without redirects or retries. Unlike
/// provider adapters this accepts either HTTP or HTTPS, but pins DNS answers
/// and refuses non-public addresses before making the request.
pub(crate) async fn fetch_public_page(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("posting URL must be a public HTTP(S) URL".to_owned());
    }
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    let host = host.to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
    {
        return Err("refused a private or local posting host".to_owned());
    }
    fetch_html_with_bases(raw_url, timeout, max_bytes, &ProbeBases::default()).await
}

/// Fetch one fixed public text URL with the transport's ordinary wildcard
/// Accept header, without redirects or retries.
pub(crate) async fn fetch_public_text(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https" {
        return Err("provider URL must use HTTPS".to_owned());
    }
    fetch_text_with_bases(raw_url, timeout, max_bytes, "*/*", &ProbeBases::default())
        .await
        .map_err(fetch_error_message)
}

/// Fetch one fixed public text URL with the provider transport's bounded
/// transient retry policy. Redirects, timeouts, oversized bodies, and
/// non-public addresses remain terminal failures.
pub(crate) async fn fetch_public_text_with_retry(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https" {
        return Err("provider URL must use HTTPS".to_owned());
    }
    fetch_text_with_retry_and_bases(raw_url, timeout, max_bytes, &ProbeBases::default())
        .await
        .map_err(fetch_error_message)
}

/// Fetch an Ashby embed listing with the same request cap, address pinning,
/// redirect refusal, and slower retry schedule as its posting API.
pub(crate) async fn fetch_public_ashby_text(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, String> {
    fetch_public_ashby_text_with_bases(raw_url, timeout, max_bytes, &ProbeBases::default()).await
}

async fn fetch_public_ashby_text_with_bases(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<String, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if (url.scheme() != "https" && !(bases.allow_private_initial_host && url.scheme() == "http"))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("provider URL must use HTTPS".to_owned());
    }
    retry_fetch_with_policy(
        || fetch_text_with_bases(raw_url, timeout, max_bytes, "*/*", bases),
        JsonRetryPolicy::Ashby,
    )
    .await
    .map_err(fetch_error_message)
}

async fn fetch_html_with_bases(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<String, String> {
    fetch_text_with_bases(raw_url, timeout, max_bytes, "text/html", bases)
        .await
        .map_err(fetch_error_message)
}

async fn fetch_text_with_bases(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    accept: &str,
    bases: &ProbeBases,
) -> Result<String, FetchError> {
    let response = fetch_body_with_metadata_and_headers(
        raw_url,
        timeout,
        max_bytes,
        false,
        Some(accept),
        &[("user-agent", CAREER_OPS_USER_AGENT)],
        bases,
    )
    .await?;
    Ok(crate::storage::decode_utf8_lossy(&response.bytes))
}

/// Fetch one fixed public JSON URL with caller-supplied headers. This path
/// never retries or follows redirects; provider-specific identity headers are
/// sent only after the caller has resolved a fixed, validated API URL.
pub(crate) async fn fetch_public_json_with_headers(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    headers: &[(&str, &str)],
) -> Result<JsonValue, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https" {
        return Err("provider URL must use HTTPS".to_owned());
    }
    fetch_json_with_headers_and_bases(raw_url, timeout, max_bytes, headers, &ProbeBases::default())
        .await
}

async fn fetch_json_with_headers_and_bases(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    headers: &[(&str, &str)],
    bases: &ProbeBases,
) -> Result<JsonValue, String> {
    let response = fetch_body_with_metadata_and_headers(
        raw_url,
        timeout,
        max_bytes,
        false,
        Some("application/json"),
        headers,
        bases,
    )
    .await
    .map_err(fetch_error_message)?;
    let body = response
        .bytes
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(&response.bytes);
    serde_json::from_slice(body).map_err(|error| format!("invalid JSON response: {error}"))
}

/// One fixed public JSON response with the metadata needed by callers that
/// must validate publisher freshness in addition to the response body. This
/// path never retries and refuses redirects, matching the Himalayas single-JD
/// reader.
pub(crate) struct PublicJsonResponse {
    pub(crate) value: JsonValue,
    pub(crate) status: u16,
    pub(crate) content_type: Option<String>,
    pub(crate) age: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum BambooHrListResponse {
    Json(JsonValue),
    Redirect {
        status: u16,
        location: Option<String>,
    },
}

/// Fetch BambooHR's public list page without following redirects. The legacy
/// adapter needs the original redirect location to distinguish the marketing
/// host bounce from account-specific redirects before deciding whether to read
/// its embed feed.
pub(crate) async fn fetch_public_bamboohr_list(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<BambooHrListResponse, String> {
    fetch_public_bamboohr_list_with_bases(raw_url, timeout, max_bytes, &ProbeBases::default()).await
}

async fn fetch_public_bamboohr_list_with_bases(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<BambooHrListResponse, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if (url.scheme() != "https" && !(bases.allow_private_initial_host && url.scheme() == "http"))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("provider URL must use HTTPS".to_owned());
    }
    let client = client_for_url(&url, bases.allow_private_initial_host)
        .await
        .map_err(fetch_error_message)?;
    let mut response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(FetchError::from_request_error)
        .map_err(fetch_error_message)?;
    if response.status().is_redirection() {
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        return Ok(BambooHrListResponse::Redirect {
            status: response.status().as_u16(),
            location,
        });
    }
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(format!("HTTP response exceeded maxBytes ({max_bytes})"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(FetchError::from_request_error)
        .map_err(fetch_error_message)?
    {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("HTTP response exceeded maxBytes ({max_bytes})"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(body)
        .map(BambooHrListResponse::Json)
        .map_err(|error| format!("invalid JSON response: {error}"))
}

pub(crate) async fn fetch_public_json_with_metadata(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<PublicJsonResponse, String> {
    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https" {
        return Err("provider URL must use HTTPS".to_owned());
    }
    let response = fetch_body_with_metadata(
        raw_url,
        timeout,
        max_bytes,
        false,
        Some("application/json"),
        &ProbeBases::default(),
    )
    .await
    .map_err(fetch_error_message)?;
    let body = response
        .bytes
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(&response.bytes);
    let value =
        serde_json::from_slice(body).map_err(|error| format!("invalid JSON response: {error}"))?;
    Ok(PublicJsonResponse {
        value,
        status: response.status.as_u16(),
        content_type: response.content_type,
        age: response.age,
    })
}

/// Read a public provider's 301/302 Location header without following it.
/// The request uses the same address pinning and public-host checks as JSON
/// provider reads; the caller must validate the returned target before use.
pub(crate) async fn fetch_public_redirect_location(
    raw_url: &str,
    timeout: Duration,
) -> Result<Option<String>, String> {
    const MAX_REDIRECT_BODY_BYTES: usize = 256 * 1024;

    let url = Url::parse(raw_url).map_err(|error| error.to_string())?;
    if url.scheme() != "https" {
        return Err("provider URL must use HTTPS".to_owned());
    }
    let bases = ProbeBases::default();
    let client = client_for_url(&url, bases.allow_private_initial_host)
        .await
        .map_err(fetch_error_message)?;
    let mut response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(FetchError::from_request_error)
        .map_err(fetch_error_message)?;
    let location = if matches!(
        response.status(),
        reqwest::StatusCode::MOVED_PERMANENTLY | reqwest::StatusCode::FOUND
    ) {
        response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    } else {
        None
    };
    let mut bytes = 0usize;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(FetchError::from_request_error)
        .map_err(fetch_error_message)?
    {
        bytes = bytes.saturating_add(chunk.len());
        if bytes > MAX_REDIRECT_BODY_BYTES {
            return Err("redirect response exceeded body limit".to_owned());
        }
    }
    Ok(location)
}

fn parse_retry_after(value: &str) -> Option<u64> {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(seconds.saturating_mul(1_000));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let now = chrono::Utc::now();
    Some(date.signed_duration_since(now).num_milliseconds().max(0) as u64)
}

fn fetch_error_message(error: FetchError) -> String {
    match error {
        FetchError::Http { status, .. } => format!("HTTP {status}"),
        FetchError::Network { message, .. } => message,
        FetchError::TooLarge => format!("HTTP response exceeded maxBytes ({DEFAULT_MAX_BYTES})"),
    }
}

fn unavailable(error: &str) -> Json<JsonValue> {
    Json(json!({
        "available": false,
        "configured": false,
        "companies": [],
        "error": error,
    }))
}

fn verify_timeout(entries: usize) -> Duration {
    let milliseconds =
        (entries as u128 * VERIFY_PER_ENTRY.as_millis()).min(VERIFY_CAP.as_millis()) as u64;
    VERIFY_FLOOR.max(Duration::from_millis(milliseconds))
}

async fn fetch_text_with_retry_and_bases(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<String, FetchError> {
    let mut retries = 0u32;
    let bytes = loop {
        let response = fetch_body_with_metadata_and_headers(
            raw_url,
            timeout,
            max_bytes,
            false,
            Some("*/*"),
            &[("user-agent", CAREER_OPS_USER_AGENT)],
            bases,
        )
        .await
        .map(|response| response.bytes);
        match response {
            Ok(bytes) => break bytes,
            Err(error) if error.retryable() && retries < 2 => {
                let retry_after = match &error {
                    FetchError::Http { retry_after, .. } => {
                        retry_after.as_deref().and_then(parse_retry_after)
                    }
                    _ => None,
                };
                let backoff = (500u64.saturating_mul(2u64.pow(retries))).min(7_750);
                let jitter = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos() as u64
                    % 251;
                let delay = retry_after
                    .map(|milliseconds| milliseconds.min(32_000))
                    .unwrap_or(backoff + jitter);
                retries += 1;
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Err(error) => return Err(error),
        }
    };
    Ok(crate::storage::decode_utf8_lossy(&bytes))
}

fn portal_entries(config: &YamlValue) -> Vec<PortalEntry> {
    let Some(config) = config.as_mapping() else {
        return Vec::new();
    };
    ["tracked_companies", "job_boards"]
        .into_iter()
        .filter_map(|key| config.get(YamlValue::String(key.to_owned())))
        .filter_map(YamlValue::as_sequence)
        .flatten()
        .filter(|entry| entry.as_mapping().is_some() || entry.as_sequence().is_some())
        .filter(|entry| {
            entry
                .as_mapping()
                .and_then(|mapping| mapping.get(YamlValue::String("enabled".to_owned())))
                != Some(&YamlValue::Bool(false))
        })
        .map(parse_entry)
        .collect()
}

fn configured_provider(value: &YamlValue) -> Option<String> {
    match value {
        YamlValue::String(value) => (!value.is_empty()).then(|| value.clone()),
        YamlValue::Bool(true) => Some("true".to_owned()),
        YamlValue::Bool(false) | YamlValue::Null => None,
        YamlValue::Number(value) => value
            .as_f64()
            .filter(|number| *number != 0.0 && !number.is_nan())
            .map(|_| value.to_string()),
        YamlValue::Sequence(_) | YamlValue::Mapping(_) => Some("[object Object]".to_owned()),
        _ => Some("[object Object]".to_owned()),
    }
}

fn parse_entry(value: &YamlValue) -> PortalEntry {
    let Some(entry) = value.as_mapping() else {
        return PortalEntry {
            name: "(unnamed)".to_owned(),
            ats: None,
            slug: None,
            provider: None,
            max_pages: None,
            posts_per_page: None,
            jobicy_config: JsonValue::Null,
            timeout: Duration::from_secs(10),
            max_bytes: DEFAULT_MAX_BYTES,
            has_max_bytes_override: false,
            ashby_embed: false,
            unsupported: None,
        };
    };
    let string = |key: &str| {
        entry
            .get(YamlValue::String(key.to_owned()))
            .and_then(YamlValue::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let name = entry
        .get(YamlValue::String("name".to_owned()))
        .and_then(YamlValue::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| "(unnamed)".to_owned());
    let api = string("api");
    let careers_url = string("careers_url");
    let (ats, mut slug) = api
        .as_deref()
        .and_then(parse_ats_slug)
        .or_else(|| careers_url.as_deref().and_then(parse_ats_slug))
        .unzip();

    let ashby_embed = ats == Some(Ats::Ashby)
        && entry
            .get(YamlValue::String("ashby".to_owned()))
            .and_then(|value| value.get(YamlValue::String("embed".to_owned())))
            == Some(&YamlValue::Bool(true));
    let provider = entry
        .get(YamlValue::String("provider".to_owned()))
        .and_then(configured_provider)
        .or_else(|| {
            [api.as_deref(), careers_url.as_deref()]
                .into_iter()
                .flatten()
                .find_map(detected_feed_provider)
        })
        .or_else(|| careers_url.as_deref().and_then(detected_tencent_provider));
    if provider.as_deref() == Some("zoho-recruit") {
        slug = careers_url.as_deref().or(api.as_deref()).map(str::to_owned);
    } else if provider.as_deref() == Some("wp-job-manager") {
        slug = careers_url
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or(api.as_deref())
            .map(str::to_owned);
    }
    let unsupported = if let Some(unsupported_provider) = provider.as_deref().filter(|provider| {
        !matches!(*provider, "greenhouse" | "ashby" | "lever")
            && FeedProvider::parse(provider).is_none()
    }) {
        Some(format!(
            "Rust portal verification does not yet support provider '{unsupported_provider}' for {name}"
        ))
    } else if provider.is_none() && ats.is_none() && (api.is_some() || careers_url.is_some()) {
        Some(format!(
            "Rust portal verification does not yet support the configured board source for {name}"
        ))
    } else {
        None
    };

    let timeout = entry
        .get(YamlValue::String("timeout_ms".to_owned()))
        .and_then(YamlValue::as_u64)
        .filter(|value| (1..=i32::MAX as u64).contains(value))
        .map(Duration::from_millis)
        .or_else(|| ats.map(Ats::default_timeout))
        .unwrap_or_else(|| Duration::from_secs(10));
    let base_cap = ats.map(Ats::default_max_bytes).unwrap_or(DEFAULT_MAX_BYTES);
    let configured_max_bytes = entry
        .get(YamlValue::String("max_response_mb".to_owned()))
        .and_then(YamlValue::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| (value * 1024.0 * 1024.0).floor() as usize)
        .filter(|value| *value > 0);
    let max_bytes = configured_max_bytes.unwrap_or(base_cap);

    PortalEntry {
        name,
        ats,
        slug,
        provider,
        max_pages: entry
            .get(YamlValue::String("max_pages".to_owned()))
            .and_then(yaml_positive_integer),
        posts_per_page: entry
            .get(YamlValue::String("posts_per_page".to_owned()))
            .and_then(yaml_positive_integer)
            .map(|value| value.min(100)),
        jobicy_config: serde_json::to_value(entry).unwrap_or(JsonValue::Null),
        timeout,
        max_bytes,
        has_max_bytes_override: configured_max_bytes.is_some(),
        ashby_embed,
        unsupported,
    }
}

fn yaml_positive_integer(value: &YamlValue) -> Option<usize> {
    value
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .or_else(|| {
            value
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
                .map(|value| value as usize)
                .filter(|value| *value > 0)
        })
}

fn detected_feed_provider(raw: &str) -> Option<String> {
    if crate::scan_feeds::bamboohr_origin_from_url(raw).is_some() {
        return Some("bamboohr".to_owned());
    }
    if crate::scan_feeds::smartrecruiters_slug_from_url(raw).is_some() {
        return Some("smartrecruiters".to_owned());
    }
    let url = Url::parse(raw).ok()?;
    if url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(crate::zoho_recruit::supports_host)
    {
        return Some("zoho-recruit".to_owned());
    }
    if url.scheme() == "https" && url.host_str() == Some("apply.remote.com") {
        return Some("remote-com".to_owned());
    }
    (url.scheme() == "https" && url.host_str() == Some("4dayweek.io"))
        .then(|| "4dayweek".to_owned())
}

fn detected_tencent_provider(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    (url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.strip_suffix('.').unwrap_or(host) == "careers.tencent.com")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none_or(|port| port == 443))
    .then(|| "tencent".to_owned())
}

fn parse_ats_slug(raw: &str) -> Option<(Ats, String)> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let path = url.path();
    let path_slug = match host.as_str() {
        "job-boards.greenhouse.io"
        | "job-boards.eu.greenhouse.io"
        | "boards.greenhouse.io"
        | "boards.eu.greenhouse.io" => {
            let first = first_path_segment(path).unwrap_or_default();
            let value = if first == "embed" {
                url.query_pairs()
                    .find(|(key, _)| key == "for")
                    .map(|(_, value)| value.trim().to_owned())
                    .unwrap_or_default()
            } else {
                first.to_owned()
            };
            (!value.is_empty() && value != "embed" && !value.contains(".."))
                .then_some((Ats::Greenhouse, value))
        }
        "boards-api.greenhouse.io" => path
            .strip_prefix("/v1/boards/")
            .and_then(first_path_segment)
            .map(|slug| (Ats::Greenhouse, slug.to_owned())),
        "api.ashbyhq.com" => path
            .strip_prefix("/posting-api/job-board/")
            .and_then(first_path_segment)
            .map(|slug| (Ats::Ashby, slug.to_owned())),
        "jobs.ashbyhq.com" => first_path_segment(path).map(|slug| (Ats::Ashby, slug.to_owned())),
        "jobs.lever.co" => {
            first_path_segment(path).map(|slug| (Ats::Lever { eu: false }, slug.to_owned()))
        }
        "api.lever.co" => path
            .strip_prefix("/v0/postings/")
            .and_then(first_path_segment)
            .map(|slug| (Ats::Lever { eu: false }, slug.to_owned())),
        "jobs.eu.lever.co" => {
            first_path_segment(path).map(|slug| (Ats::Lever { eu: true }, slug.to_owned()))
        }
        "api.eu.lever.co" => path
            .strip_prefix("/v0/postings/")
            .and_then(first_path_segment)
            .map(|slug| (Ats::Lever { eu: true }, slug.to_owned())),
        _ => None,
    }?;
    let (ats, slug) = path_slug;
    if slug.is_empty() || slug == "." || slug == ".." || slug.contains(['/', '\\']) {
        return None;
    }
    Some((ats, slug))
}

fn first_path_segment(path: &str) -> Option<&str> {
    path.split('/').find(|segment| !segment.is_empty())
}

async fn verify_entries(
    entries: Vec<PortalEntry>,
    bases: ProbeBases,
) -> Result<Vec<CompanyResult>, String> {
    let entries = entries.into_iter().enumerate().collect::<Vec<_>>();
    let mut results = vec![None; entries.len()];
    let mut next = 0;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..entries.len().min(6) {
        spawn_probe(&mut tasks, entries[next].clone(), bases.clone());
        next += 1;
    }
    while let Some(joined) = tasks.join_next().await {
        let (index, result) =
            joined.map_err(|error| format!("Portal check worker failed: {error}"))?;
        results[index] = Some(result);
        if next < entries.len() {
            spawn_probe(&mut tasks, entries[next].clone(), bases.clone());
            next += 1;
        }
    }
    Ok(results.into_iter().flatten().collect())
}

fn spawn_probe(
    tasks: &mut tokio::task::JoinSet<(usize, CompanyResult)>,
    (index, entry): (usize, PortalEntry),
    bases: ProbeBases,
) {
    tasks.spawn(async move { (index, check_entry(entry, &bases).await) });
}

#[derive(Debug)]
enum FetchError {
    Http {
        status: reqwest::StatusCode,
        retry_after: Option<String>,
        cf_challenge: bool,
    },
    Network {
        message: String,
        timed_out: bool,
    },
    TooLarge,
}

impl FetchError {
    fn network(message: impl Into<String>) -> Self {
        Self::Network {
            message: message.into(),
            timed_out: false,
        }
    }

    fn from_request_error(error: reqwest::Error) -> Self {
        Self::Network {
            message: error.to_string(),
            timed_out: error.is_timeout(),
        }
    }

    fn retryable(&self) -> bool {
        match self {
            Self::Http {
                status,
                cf_challenge,
                ..
            } => !cf_challenge && (status.as_u16() == 429 || status.is_server_error()),
            Self::Network { message, timed_out } => {
                !timed_out && !message.contains("refused non-public address")
            }
            Self::TooLarge => false,
        }
    }

    fn greenhouse_list_retryable(&self) -> bool {
        match self {
            Self::Http {
                status,
                cf_challenge,
                ..
            } if !cf_challenge && *status == reqwest::StatusCode::FORBIDDEN => true,
            _ => self.retryable(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct WorkdayJsonError {
    pub(crate) message: String,
    pub(crate) status: Option<u16>,
    pub(crate) retry_after_ms: Option<u64>,
    pub(crate) retry_after: Option<String>,
    pub(crate) body_prefix: Option<String>,
    pub(crate) retryable: bool,
}

impl WorkdayJsonError {
    fn terminal(message: String) -> Self {
        Self {
            message,
            status: None,
            retry_after_ms: None,
            retry_after: None,
            body_prefix: None,
            retryable: false,
        }
    }

    fn from_fetch_error(error: FetchError) -> Self {
        let (status, retry_after_ms, retry_after, retryable) = match &error {
            FetchError::Http {
                status,
                retry_after,
                cf_challenge,
            } => (
                Some(status.as_u16()),
                retry_after.as_deref().and_then(parse_retry_after),
                retry_after.clone(),
                !cf_challenge && (status.as_u16() == 429 || status.is_server_error()),
            ),
            FetchError::Network { .. } => (None, None, None, error.retryable()),
            FetchError::TooLarge => (None, None, None, false),
        };
        Self {
            message: fetch_error_message(error),
            status,
            retry_after_ms,
            retry_after,
            body_prefix: None,
            retryable,
        }
    }

    pub(crate) fn from_message(message: String) -> Self {
        let status = message
            .strip_prefix("HTTP ")
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse::<u16>().ok());
        let retry_after_ms = message
            .split_once("Retry-After:")
            .and_then(|(_, value)| parse_retry_after(value.trim()));
        let retry_after = message
            .split_once("Retry-After:")
            .map(|(_, value)| value.trim().to_owned());
        let lower = message.to_ascii_lowercase();
        let terminal = [
            "cf-mitigated: challenge",
            "response exceeded maxbytes",
            "refused non-public address",
            "timed out",
            "timeout",
            "redirect",
            "invalid json response",
        ]
        .iter()
        .any(|marker| lower.contains(marker));
        let retryable = !terminal && status.is_none_or(|status| status == 429 || status >= 500);
        Self {
            message,
            status,
            retry_after_ms,
            retry_after,
            body_prefix: None,
            retryable,
        }
    }
}

fn has_cloudflare_challenge_word(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    lower.match_indices("challenge").any(|(start, token)| {
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        let before_is_word = start > 0 && is_word(bytes[start - 1]);
        let after = start + token.len();
        let after_is_word = bytes.get(after).is_some_and(|byte| is_word(*byte));
        !before_is_word && !after_is_word
    })
}

#[derive(Debug)]
enum ProbeError {
    Fetch(FetchError),
    UnexpectedShape,
    Message(String),
}

#[derive(Clone, Copy, Debug, Default)]
struct FeedProbeResult {
    count: usize,
    partial: bool,
}

async fn check_entry(entry: PortalEntry, bases: &ProbeBases) -> CompanyResult {
    let ats_and_slug = entry.ats.zip(entry.slug.clone());
    if !entry.ashby_embed
        && let Some((ats, slug)) = ats_and_slug.clone()
    {
        let result = probe_slug(ats, &slug, entry.timeout, entry.max_bytes, bases).await;
        return ats_probe_row(entry.name, ats, slug, result, entry.max_bytes, bases).await;
    }
    if let Some(provider) = entry.provider.as_deref().and_then(FeedProvider::parse) {
        return match probe_feed(provider, &entry, bases).await {
            Ok(result) => feed_result_row(entry.name, provider, result),
            Err(error) => broken(
                entry.name,
                provider_failure_detail(provider, &error, entry.max_bytes),
            ),
        };
    }
    let Some((ats, slug)) = ats_and_slug else {
        return CompanyResult {
            name: entry.name,
            status: "skipped",
            detail: "no provider matched. Name a provider this scanner loads, set a careers_url a provider detects, or set scan_method: websearch for the scan.mjs agent handoff. verify-portals does not verify that board.".to_owned(),
        };
    };
    let result = if entry.ashby_embed {
        let max_bytes = if entry.has_max_bytes_override {
            entry.max_bytes
        } else {
            DEFAULT_MAX_BYTES
        };
        probe_ashby_embed(&slug, entry.timeout, max_bytes, bases).await
    } else {
        probe_slug(ats, &slug, entry.timeout, entry.max_bytes, bases).await
    };
    ats_probe_row(entry.name, ats, slug, result, entry.max_bytes, bases).await
}

async fn ats_probe_row(
    name: String,
    ats: Ats,
    slug: String,
    result: Result<usize, ProbeError>,
    max_bytes: usize,
    bases: &ProbeBases,
) -> CompanyResult {
    match result {
        Ok(count) => result_row(name, ats, &slug, count),
        Err(error) => {
            let mut detail = failure_detail(ats, &slug, &error, max_bytes);
            if should_try_alternates(&error)
                && let Some(suggestion) = discover_alternate(&name, bases).await
            {
                detail.push_str(&suggestion);
            }
            broken(name, detail)
        }
    }
}

fn feed_result_row(name: String, provider: FeedProvider, result: FeedProbeResult) -> CompanyResult {
    if result.count > 0 || result.partial {
        CompanyResult {
            name,
            status: "live",
            detail: if result.partial {
                format!("{} (first page live)", provider.id())
            } else {
                format!("{} ({} live)", provider.id(), result.count)
            },
        }
    } else {
        CompanyResult {
            name,
            status: "empty",
            detail: format!("{} (live but empty)", provider.id()),
        }
    }
}

async fn probe_feed(
    provider: FeedProvider,
    entry: &PortalEntry,
    bases: &ProbeBases,
) -> Result<FeedProbeResult, ProbeError> {
    const REQUEST_BUDGET: usize = 4;
    const DEFAULT_MAX_PAGES: usize = 3;
    const MAX_PAGES: usize = 50;
    let max_pages = entry.max_pages.unwrap_or(DEFAULT_MAX_PAGES).min(MAX_PAGES);
    let mut result = FeedProbeResult::default();
    match provider {
        FeedProvider::Remotive => {
            let value =
                fetch_provider_json(&bases.remotive_feed, entry.timeout, entry.max_bytes, bases)
                    .await?;
            let jobs = value
                .get("jobs")
                .and_then(JsonValue::as_array)
                .ok_or(ProbeError::UnexpectedShape)?;
            result.count = jobs.iter().filter(|job| valid_remotive_job(job)).count();
        }
        FeedProvider::RemoteOk => {
            let value =
                fetch_provider_json(&bases.remoteok_feed, entry.timeout, entry.max_bytes, bases)
                    .await?;
            let jobs = value.as_array().ok_or(ProbeError::UnexpectedShape)?;
            result.count = jobs.iter().filter(|job| valid_remoteok_job(job)).count();
        }
        FeedProvider::Himalayas => {
            let value =
                fetch_provider_json(&bases.himalayas_feed, entry.timeout, entry.max_bytes, bases)
                    .await?;
            let jobs = value
                .get("jobs")
                .and_then(JsonValue::as_array)
                .ok_or(ProbeError::UnexpectedShape)?;
            result.count = jobs.iter().filter(|job| valid_himalayas_job(job)).count();
            if value
                .get("nextCursor")
                .is_some_and(|cursor| !cursor.is_null() && !cursor.is_string())
            {
                return Err(ProbeError::UnexpectedShape);
            }
        }
        FeedProvider::CryptocurrencyJobs => {
            let body = fetch_body(
                &bases.cryptocurrencyjobs_feed,
                entry.timeout,
                entry.max_bytes,
                true,
                bases,
            )
            .await
            .map_err(ProbeError::Fetch)?;
            let xml = String::from_utf8_lossy(&body);
            result.count = crate::cryptocurrencyjobs::parse_rss(&xml).len();
        }
        FeedProvider::LaraJobs => {
            let body = fetch_body(
                &bases.larajobs_feed,
                entry.timeout,
                entry.max_bytes,
                false,
                bases,
            )
            .await
            .map_err(ProbeError::Fetch)?;
            let xml = crate::storage::decode_utf8_lossy(&body);
            let fallback_company = entry
                .jobicy_config
                .get("name")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or("LaraJobs");
            result.count = crate::larajobs::parse_feed(&xml, fallback_company).len();
        }
        FeedProvider::NoDesk => {
            let body = fetch_body(
                &bases.nodesk_feed,
                entry.timeout,
                entry.max_bytes,
                false,
                bases,
            )
            .await
            .map_err(ProbeError::Fetch)?;
            let xml = crate::storage::decode_utf8_lossy(&body);
            let fallback_company = if entry.name.trim().is_empty() {
                "NoDesk"
            } else {
                entry.name.trim()
            };
            result.count = crate::nodesk::parse_feed(&xml, fallback_company).len();
        }
        FeedProvider::WorkingNomads => {
            let body = fetch_body(
                &bases.workingnomads_feed,
                entry.timeout,
                entry.max_bytes,
                true,
                bases,
            )
            .await
            .map_err(ProbeError::Fetch)?;
            let value = serde_json::from_slice::<JsonValue>(&body)
                .map_err(|_| ProbeError::UnexpectedShape)?;
            result.count = crate::scan_feeds::workingnomads_normalized_count(&value)
                .map_err(|_| ProbeError::UnexpectedShape)?;
        }
        FeedProvider::WeWorkRemotely => {
            let body = fetch_body(
                &bases.weworkremotely_feed,
                entry.timeout,
                entry.max_bytes,
                true,
                bases,
            )
            .await
            .map_err(ProbeError::Fetch)?;
            let xml = String::from_utf8_lossy(&body);
            result.count = crate::scan_feeds::weworkremotely_normalized_count(&xml);
        }
        FeedProvider::Jobspresso => {
            let url = format!(
                "{}?posts_per_page={}",
                bases.jobspresso_feed,
                entry.posts_per_page.unwrap_or(100)
            );
            let body = fetch_body(&url, entry.timeout, entry.max_bytes, true, bases)
                .await
                .map_err(ProbeError::Fetch)?;
            let xml = String::from_utf8_lossy(&body);
            result.count = crate::scan_feeds::jobspresso_normalized_count(&xml);
        }
        FeedProvider::Jobicy => {
            let url = crate::scan_feeds::jobicy_probe_url(&entry.jobicy_config, &bases.jobicy_feed)
                .map_err(ProbeError::Message)?;
            let value =
                fetch_jobicy_probe_json(&url, entry.timeout, entry.max_bytes, bases).await?;
            result.count = crate::scan_feeds::jobicy_normalized_count(&value, &entry.name)
                .map_err(ProbeError::Message)?;
        }
        FeedProvider::RemoteCom => {
            let value = fetch_provider_json(
                &bases.remote_com_feed,
                entry.timeout,
                entry.max_bytes,
                bases,
            )
            .await?;
            result.count = crate::scan_feeds::remote_com_normalized_count(&value)
                .map_err(ProbeError::Message)?;
        }
        FeedProvider::SmartRecruiters => {
            let slug = crate::scan_feeds::smartrecruiters_resolve_slug(&entry.jobicy_config)
                .map_err(ProbeError::Message)?;
            let url = crate::scan_feeds::smartrecruiters_list_url_at(
                &bases.smartrecruiters_api,
                &slug,
                0,
            );
            let value =
                fetch_smartrecruiters_probe_json(&url, entry.timeout, entry.max_bytes, bases)
                    .await?;
            result.count =
                crate::scan_feeds::smartrecruiters_probe_count(&value, &entry.name, &slug)
                    .map_err(ProbeError::Message)?;
        }
        FeedProvider::BambooHr => {
            let origin = crate::scan_feeds::bamboohr_resolve_origin(&entry.jobicy_config)
                .ok_or_else(|| {
                    ProbeError::Message(format!(
                        "bamboohr: cannot derive API URL for {}",
                        entry.name
                    ))
                })?;
            let origin = bases.bamboohr_origin_override.as_deref().unwrap_or(&origin);
            let list_url = format!("{}/careers/list", origin.trim_end_matches('/'));
            match fetch_public_bamboohr_list_with_bases(
                &list_url,
                entry.timeout,
                entry.max_bytes,
                bases,
            )
            .await
            .map_err(ProbeError::Message)?
            {
                BambooHrListResponse::Json(value) => {
                    result.count =
                        crate::scan_feeds::bamboohr_probe_count(&value, &entry.name, origin)
                            .map_err(ProbeError::Message)?;
                }
                BambooHrListResponse::Redirect { status, location } => {
                    if crate::scan_feeds::bamboohr_marketing_redirect(location.as_deref()) {
                        return Err(ProbeError::Message(format!(
                            "bamboohr: /careers/list redirected ({status} -> {}) — no such tenant",
                            location.as_deref().unwrap_or_default()
                        )));
                    }
                    let embed_url = format!(
                        "{}/jobs/embed2.php?version=1.0.0&format=json",
                        origin.trim_end_matches('/')
                    );
                    let confirmed_empty =
                        fetch_provider_json(&embed_url, entry.timeout, entry.max_bytes, bases)
                            .await
                            .is_ok_and(|value| {
                                value.get("success") == Some(&JsonValue::Bool(true))
                                    && value
                                        .get("departments")
                                        .and_then(JsonValue::as_array)
                                        .is_some_and(Vec::is_empty)
                            });
                    if !confirmed_empty {
                        return Err(ProbeError::Message(format!(
                            "bamboohr: /careers/list redirected ({status} -> {}) — no usable public postings",
                            location.as_deref().unwrap_or_default()
                        )));
                    }
                }
            }
        }
        FeedProvider::Tencent => {
            result = probe_tencent(entry, bases).await?;
        }
        FeedProvider::WpJobManager => {
            let Some(board_url) = entry.slug.as_deref() else {
                return Err(ProbeError::Message(
                    "needs an https careers_url (the board's address)".to_owned(),
                ));
            };
            let max_pages = entry.max_pages.unwrap_or(20).min(100).min(REQUEST_BUDGET);
            let feed_base = bases.wp_job_manager_feed_base.as_deref();
            let mut seen = HashSet::new();
            for page in 1..=max_pages {
                let url = if let Some(base) = feed_base {
                    let url = format!(
                        "{}?feed=job_feed&posts_per_page=100",
                        base.trim_end_matches('/')
                    );
                    if page > 1 {
                        format!("{url}&paged={page}")
                    } else {
                        url
                    }
                } else {
                    crate::scan_feeds::wp_job_manager_feed_url_for_board(board_url, page)
                        .map_err(ProbeError::Message)?
                };
                let body = match fetch_body(&url, entry.timeout, entry.max_bytes, true, bases).await
                {
                    Ok(body) => String::from_utf8_lossy(&body).into_owned(),
                    Err(_) if page > 1 => {
                        result.partial = true;
                        break;
                    }
                    Err(error) => return Err(ProbeError::Fetch(error)),
                };
                let (raw_count, urls) =
                    match crate::scan_feeds::wp_job_manager_probe_rows(&body, board_url) {
                        Ok(rows) => rows,
                        Err(_) if page > 1 => {
                            result.partial = true;
                            break;
                        }
                        Err(message) => return Err(ProbeError::Message(message)),
                    };
                let before = seen.len();
                seen.extend(urls);
                if page > 1 && raw_count >= 100 && seen.len() == before {
                    result.partial = true;
                    break;
                }
                if raw_count < 100 {
                    break;
                }
                if page == max_pages {
                    result.partial = true;
                }
            }
            result.count = seen.len();
        }
        FeedProvider::ZohoRecruit => {
            let input = entry
                .slug
                .as_deref()
                .map(|careers_url| json!({"name": entry.name, "careers_url": careers_url}))
                .unwrap_or_else(|| json!({"name": entry.name}));
            let board_url = crate::zoho_recruit::board_url(&input).map_err(ProbeError::Message)?;
            result = probe_zoho_recruit_page(
                &board_url,
                &entry.name,
                entry.timeout,
                entry.max_bytes,
                bases,
            )
            .await?;
        }
        FeedProvider::Arbeitnow | FeedProvider::FourDayWeek => {
            let (base, page_size) = match provider {
                FeedProvider::Arbeitnow => (&bases.arbeitnow_feed, 100),
                FeedProvider::FourDayWeek => (&bases.fourdayweek_feed, 25),
                _ => unreachable!(),
            };
            let mut requests = 0;
            for page in 1..=max_pages {
                if requests >= REQUEST_BUDGET {
                    result.partial = true;
                    break;
                }
                let url = format!("{}?page={page}", base.trim_end_matches('/'));
                let value =
                    fetch_provider_json(&url, entry.timeout, entry.max_bytes, bases).await?;
                requests += 1;
                let jobs = value
                    .get("data")
                    .and_then(JsonValue::as_array)
                    .ok_or(ProbeError::UnexpectedShape)?;
                result.count += match provider {
                    FeedProvider::Arbeitnow => {
                        jobs.iter().filter(|job| valid_arbeitnow_job(job)).count()
                    }
                    FeedProvider::FourDayWeek => {
                        jobs.iter().filter(|job| valid_fourdayweek_job(job)).count()
                    }
                    _ => unreachable!(),
                };
                let has_more_false = value.get("has_more") == Some(&JsonValue::Bool(false));
                if jobs.len() < page_size
                    || (provider == FeedProvider::FourDayWeek && has_more_false)
                {
                    break;
                }
                if requests == REQUEST_BUDGET && page < max_pages {
                    result.partial = true;
                    break;
                }
            }
        }
    }
    Ok(result)
}

async fn probe_tencent(
    entry: &PortalEntry,
    bases: &ProbeBases,
) -> Result<FeedProbeResult, ProbeError> {
    const REQUEST_BUDGET: usize = 4;
    let keywords = crate::scan_feeds::tencent_keywords(&entry.jobicy_config);
    let fallback_company = entry
        .jobicy_config
        .get("name")
        .and_then(JsonValue::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("腾讯");
    let mut result = FeedProbeResult::default();
    let mut seen = HashSet::new();

    for (keyword_index, keyword) in keywords.iter().enumerate() {
        if keyword_index > 0 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if keyword_index == REQUEST_BUDGET {
            result.partial = true;
            break;
        }
        let url = crate::scan_feeds::tencent_page_url_at(&bases.tencent_feed, keyword, 1);
        let value = match fetch_provider_json(&url, entry.timeout, entry.max_bytes, bases).await {
            Ok(value) => value,
            Err(error) if keyword_index == 0 => return Err(error),
            // Tencent catches errors after the first successful keyword and
            // returns what it collected. probeProvider reports the row count;
            // only its four-request budget sentinel adds `partial`.
            Err(_) => break,
        };
        seen.extend(crate::scan_feeds::tencent_normalized_urls(
            &value,
            fallback_company,
        ));
    }
    result.count = seen.len();
    Ok(result)
}

async fn probe_zoho_recruit_page(
    board_url: &str,
    company: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<FeedProbeResult, ProbeError> {
    let html = fetch_text_with_retry_and_bases(board_url, timeout, max_bytes, bases)
        .await
        .map_err(ProbeError::Fetch)?;
    let listings = crate::zoho_recruit::parse_list_page(&html, board_url, company)
        .map_err(ProbeError::Message)?;
    Ok(FeedProbeResult {
        count: listings.len(),
        partial: false,
    })
}

async fn fetch_provider_json(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<JsonValue, ProbeError> {
    let body = fetch_body(url, timeout, max_bytes, false, bases)
        .await
        .map_err(ProbeError::Fetch)?;
    serde_json::from_slice(&body).map_err(|_| ProbeError::UnexpectedShape)
}

async fn fetch_smartrecruiters_probe_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<JsonValue, ProbeError> {
    let url = Url::parse(raw_url)
        .map_err(|error| ProbeError::Fetch(FetchError::network(error.to_string())))?;
    if url.scheme() != "https" && !bases.allow_private_initial_host {
        return Err(ProbeError::Fetch(FetchError::network(
            "provider URL must use HTTPS",
        )));
    }
    let bytes = retry_fetch_with_policy(
        || fetch_body(raw_url, timeout, max_bytes, false, bases),
        JsonRetryPolicy::SmartRecruiters,
    )
    .await
    .map_err(ProbeError::Fetch)?;
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(body).map_err(|_| ProbeError::UnexpectedShape)
}

async fn fetch_jobicy_probe_json(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<JsonValue, ProbeError> {
    let mut retries = 0u32;
    let mut current = Url::parse(raw_url)
        .map_err(|error| ProbeError::Fetch(FetchError::network(error.to_string())))?;
    let mut redirects = 0usize;
    loop {
        let allow_private_hosts = if redirects == 0 {
            bases.allow_private_initial_host
        } else {
            bases.allow_private_redirect_hosts
        };
        match fetch_jobicy_body(&current, timeout, max_bytes, allow_private_hosts).await {
            Ok((status, retry_after, location, _body)) if status.is_redirection() => {
                if redirects == MAX_PROBE_REDIRECTS {
                    return Err(ProbeError::Fetch(FetchError::Http {
                        status,
                        retry_after,
                        cf_challenge: false,
                    }));
                }
                let Some(location) = location else {
                    return Err(ProbeError::Fetch(FetchError::Http {
                        status,
                        retry_after,
                        cf_challenge: false,
                    }));
                };
                let Ok(target) = current.join(&location) else {
                    return Err(ProbeError::Fetch(FetchError::Http {
                        status,
                        retry_after,
                        cf_challenge: false,
                    }));
                };
                if !matches!(target.scheme(), "http" | "https")
                    || (!bases.allow_private_redirect_hosts
                        && target_host_is_literal_private(&target))
                {
                    return Err(ProbeError::Fetch(FetchError::Http {
                        status,
                        retry_after,
                        cf_challenge: false,
                    }));
                }
                current = target;
                redirects += 1;
            }
            Ok((status, retry_after, _location, body)) if !status.is_success() => {
                let error = FetchError::Http {
                    status,
                    retry_after,
                    cf_challenge: false,
                };
                if error.retryable() && retries < 2 {
                    retry_jobicy_request(&error, retries).await;
                    retries += 1;
                    continue;
                }
                if status.as_u16() == 400 {
                    return Err(ProbeError::Message(jobicy_response_error(status, &body)));
                }
                return Err(ProbeError::Fetch(error));
            }
            Ok((_status, _retry_after, _location, body)) => {
                let body = body.strip_prefix('\u{feff}').unwrap_or(&body);
                return serde_json::from_str(body).map_err(|_| ProbeError::UnexpectedShape);
            }
            Err((error, _body)) if error.retryable() && retries < 2 => {
                retry_jobicy_request(&error, retries).await;
                retries += 1;
            }
            Err((error, _body)) => return Err(ProbeError::Fetch(error)),
        }
    }
}

fn valid_remotive_job(job: &JsonValue) -> bool {
    nonempty_json_string(job.get("title")) && http_url_prefix(job.get("url"))
}

fn valid_remoteok_job(job: &JsonValue) -> bool {
    nonempty_json_string(job.get("position")) && http_url_prefix(job.get("url"))
}

fn valid_arbeitnow_job(job: &JsonValue) -> bool {
    if !nonempty_json_string(job.get("title")) {
        return false;
    }
    let Some(url) = job.get("url").and_then(JsonValue::as_str).map(str::trim) else {
        return false;
    };
    Url::parse(url)
        .is_ok_and(|url| url.scheme() == "https" && url.host_str() == Some("www.arbeitnow.com"))
}

fn valid_fourdayweek_job(job: &JsonValue) -> bool {
    if job.get("is_expired") == Some(&JsonValue::Bool(true))
        || !nonempty_json_string(job.get("title"))
    {
        return false;
    }
    let Some(slug) = job.get("slug").and_then(JsonValue::as_str).map(str::trim) else {
        return false;
    };
    let mut chars = slug.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && chars.all(|character| character.is_ascii_alphanumeric() || character == '-')
}

fn valid_himalayas_job(job: &JsonValue) -> bool {
    if !nonempty_json_string(job.get("title")) {
        return false;
    }
    [job.get("applicationLink"), job.get("guid")]
        .into_iter()
        .flatten()
        .filter_map(JsonValue::as_str)
        .map(str::trim)
        .any(|raw| {
            Url::parse(raw).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.host_str().is_some_and(|host| {
                        host == "himalayas.app" || host.ends_with(".himalayas.app")
                    })
            })
        })
}

fn nonempty_json_string(value: Option<&JsonValue>) -> bool {
    value
        .and_then(JsonValue::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

fn http_url_prefix(value: Option<&JsonValue>) -> bool {
    value
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .is_some_and(|value| {
            value
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
                || value
                    .get(..8)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        })
}

fn provider_failure_detail(provider: FeedProvider, error: &ProbeError, max_bytes: usize) -> String {
    let source = provider.id();
    match error {
        ProbeError::UnexpectedShape => {
            format!("{source} (unresolved) — unexpected response shape")
        }
        ProbeError::Message(message) => format!("{source} (unresolved) — {message}"),
        ProbeError::Fetch(FetchError::TooLarge) => {
            format!("{source} (unresolved) — HTTP response exceeded maxBytes ({max_bytes})")
        }
        ProbeError::Fetch(FetchError::Network { message: error, .. }) => {
            format!("{source} (network error) — {error}")
        }
        ProbeError::Fetch(FetchError::Http { status, .. }) => {
            let kind = match status.as_u16() {
                404 | 410 => "slug not found",
                401 | 403 => "auth blocked",
                429 => "rate limited",
                500..=599 => "server error",
                _ => "unresolved",
            };
            format!("{source} ({kind}) — HTTP {status}")
        }
    }
}

fn result_row(name: String, ats: Ats, slug: &str, count: usize) -> CompanyResult {
    if count > 0 {
        CompanyResult {
            name,
            status: "live",
            detail: format!("{}/{} ({count} live)", ats.id(), slug),
        }
    } else {
        CompanyResult {
            name,
            status: "empty",
            detail: format!("{}/{} (live but empty)", ats.id(), slug),
        }
    }
}

async fn probe_slug(
    ats: Ats,
    slug: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<usize, ProbeError> {
    let url = ats.url(slug, bases);
    let body = match fetch_body(&url, timeout, max_bytes, true, bases).await {
        Ok(body) => body,
        Err(FetchError::TooLarge) if ats == Ats::Ashby => {
            let Some(embed_url) = ats.embed_url(slug, bases) else {
                return Err(ProbeError::Fetch(FetchError::TooLarge));
            };
            match fetch_body(
                &embed_url,
                Duration::from_secs(30),
                DEFAULT_MAX_BYTES,
                false,
                bases,
            )
            .await
            {
                Ok(embed) => match ashby_embed_count(&embed) {
                    Ok(Some(count)) => return Ok(count),
                    Ok(None) | Err(()) => return Err(ProbeError::Fetch(FetchError::TooLarge)),
                },
                Err(_) => return Err(ProbeError::Fetch(FetchError::TooLarge)),
            }
        }
        Err(error) => return Err(ProbeError::Fetch(error)),
    };
    let value: JsonValue =
        serde_json::from_slice(&body).map_err(|_| ProbeError::UnexpectedShape)?;
    ats.job_count(&value).ok_or(ProbeError::UnexpectedShape)
}

async fn probe_ashby_embed(
    slug: &str,
    timeout: Duration,
    max_bytes: usize,
    bases: &ProbeBases,
) -> Result<usize, ProbeError> {
    let url = Ats::Ashby
        .embed_url(slug, bases)
        .expect("Ashby embed URL exists");
    let body = fetch_body(&url, timeout, max_bytes, false, bases)
        .await
        .map_err(ProbeError::Fetch)?;
    match ashby_embed_count(&body) {
        Ok(Some(count)) => Ok(count),
        Ok(None) => Err(ProbeError::Fetch(FetchError::Http {
            status: reqwest::StatusCode::NOT_FOUND,
            retry_after: None,
            cf_challenge: false,
        })),
        Err(()) => Err(ProbeError::UnexpectedShape),
    }
}

async fn fetch_body(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    follow_redirects: bool,
    bases: &ProbeBases,
) -> Result<Vec<u8>, FetchError> {
    fetch_body_with_metadata(raw_url, timeout, max_bytes, follow_redirects, None, bases)
        .await
        .map(|response| response.bytes)
}

struct FetchedBody {
    bytes: Vec<u8>,
    status: reqwest::StatusCode,
    content_type: Option<String>,
    age: Option<String>,
}

async fn fetch_body_with_metadata(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    follow_redirects: bool,
    accept: Option<&str>,
    bases: &ProbeBases,
) -> Result<FetchedBody, FetchError> {
    fetch_body_with_metadata_and_headers(
        raw_url,
        timeout,
        max_bytes,
        follow_redirects,
        accept,
        &[],
        bases,
    )
    .await
}

async fn fetch_body_with_metadata_and_headers(
    raw_url: &str,
    timeout: Duration,
    max_bytes: usize,
    follow_redirects: bool,
    accept: Option<&str>,
    headers: &[(&str, &str)],
    bases: &ProbeBases,
) -> Result<FetchedBody, FetchError> {
    let mut current =
        Url::parse(raw_url).map_err(|error| FetchError::network(error.to_string()))?;
    for redirects in 0..=MAX_PROBE_REDIRECTS {
        let allow_private_hosts = if redirects == 0 {
            bases.allow_private_initial_host
        } else {
            bases.allow_private_redirect_hosts
        };
        let client = client_for_url(&current, allow_private_hosts).await?;
        let mut request = client.get(current.clone()).timeout(timeout);
        if let Some(accept) = accept {
            request = request.header(reqwest::header::ACCEPT, accept);
        }
        for (name, value) in headers {
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| FetchError::network(error.to_string()))?;
            let value = reqwest::header::HeaderValue::from_str(value)
                .map_err(|error| FetchError::network(error.to_string()))?;
            request = request.header(name, value);
        }
        let response = request
            .send()
            .await
            .map_err(FetchError::from_request_error)?;
        if follow_redirects && response.status().is_redirection() {
            let status = response.status();
            if redirects == MAX_PROBE_REDIRECTS {
                return Err(FetchError::Http {
                    status,
                    retry_after: None,
                    cf_challenge: false,
                });
            }
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return Err(FetchError::Http {
                    status,
                    retry_after: None,
                    cf_challenge: false,
                });
            };
            let Ok(location) = location.to_str() else {
                return Err(FetchError::Http {
                    status,
                    retry_after: None,
                    cf_challenge: false,
                });
            };
            let Ok(target) = current.join(location) else {
                return Err(FetchError::Http {
                    status,
                    retry_after: None,
                    cf_challenge: false,
                });
            };
            if !matches!(target.scheme(), "http" | "https")
                || (!bases.allow_private_redirect_hosts && target_host_is_literal_private(&target))
            {
                return Err(FetchError::Http {
                    status,
                    retry_after: None,
                    cf_challenge: false,
                });
            }
            current = target;
            continue;
        }
        if !response.status().is_success() {
            return Err(FetchError::Http {
                status: response.status(),
                retry_after: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
                cf_challenge: response
                    .headers()
                    .get("cf-mitigated")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(has_cloudflare_challenge_word),
            });
        }
        if response
            .content_length()
            .is_some_and(|length| length > max_bytes as u64)
        {
            return Err(FetchError::TooLarge);
        }
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .map(|value| value.to_str().unwrap_or("").to_owned());
        let age = response
            .headers()
            .get(reqwest::header::AGE)
            .map(|value| value.to_str().unwrap_or("").to_owned());
        let mut response = response;
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if bytes.len().saturating_add(chunk.len()) <= max_bytes => {
                    bytes.extend_from_slice(&chunk);
                }
                Ok(Some(_)) => return Err(FetchError::TooLarge),
                Ok(None) => {
                    return Ok(FetchedBody {
                        bytes,
                        status,
                        content_type,
                        age,
                    });
                }
                Err(error) => return Err(FetchError::from_request_error(error)),
            }
        }
    }
    unreachable!("redirect loop returns from the bounded loop")
}

async fn client_for_url(
    url: &Url,
    allow_private_hosts: bool,
) -> Result<reqwest::Client, FetchError> {
    let host = url
        .host()
        .ok_or_else(|| FetchError::network("URL has no host"))?;
    let port = url.port_or_known_default().unwrap_or(443);
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("career-ops-rust-portal-check/1");
    if let Host::Domain(domain) = host {
        let addresses = tokio::net::lookup_host((domain, port))
            .await
            .map_err(|error| FetchError::network(error.to_string()))?
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            return Err(FetchError::network(format!("could not resolve {domain}")));
        }
        if !allow_private_hosts && addresses.iter().any(|address| is_blocked_ip(address.ip())) {
            return Err(FetchError::network(format!(
                "refused non-public address for {domain}"
            )));
        }
        builder = builder.resolve_to_addrs(domain, &addresses);
    } else if let Host::Ipv4(address) = host {
        if !allow_private_hosts && is_blocked_ip(IpAddr::V4(address)) {
            return Err(FetchError::network(format!(
                "refused non-public address {address}"
            )));
        }
    } else if let Host::Ipv6(address) = host
        && !allow_private_hosts
        && is_blocked_ip(IpAddr::V6(address))
    {
        return Err(FetchError::network(format!(
            "refused non-public address {address}"
        )));
    }
    builder.build().map_err(FetchError::from_request_error)
}

fn target_host_is_literal_private(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => is_blocked_ip(IpAddr::V4(address)),
        Some(Host::Ipv6(address)) => is_blocked_ip(IpAddr::V6(address)),
        Some(Host::Domain(_)) | None => false,
    }
}

pub(crate) fn is_blocked_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => blocked_v4(address),
        IpAddr::V6(address) => {
            if address.is_unspecified() || address.is_loopback() {
                return true;
            }
            let groups = address.segments();
            if groups[..5] == [0, 0, 0, 0, 0] && (groups[5] == 0xffff || groups[5] == 0) {
                return blocked_v4(Ipv4Addr::new(
                    (groups[6] >> 8) as u8,
                    groups[6] as u8,
                    (groups[7] >> 8) as u8,
                    groups[7] as u8,
                ));
            }
            if groups[0] == 0x2002 {
                return blocked_v4(Ipv4Addr::new(
                    (groups[1] >> 8) as u8,
                    groups[1] as u8,
                    (groups[2] >> 8) as u8,
                    groups[2] as u8,
                ));
            }
            if groups[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
                return blocked_v4(Ipv4Addr::new(
                    (groups[6] >> 8) as u8,
                    groups[6] as u8,
                    (groups[7] >> 8) as u8,
                    groups[7] as u8,
                ));
            }
            address.is_multicast()
                || address.is_unicast_link_local()
                || (groups[0] & 0xfe00 == 0xfc00)
                || (groups[0] == 0x2001 && groups[1] <= 0x01ff)
                || (groups[0] == 0x2001 && groups[1] == 0x0db8)
                || (groups[0] & 0xe000 != 0x2000)
        }
    }
}

fn blocked_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    address.is_unspecified()
        || address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_multicast()
        || address == Ipv4Addr::BROADCAST
        || a == 0
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (18..=19).contains(&b))
        || a >= 240
}

fn ashby_embed_count(html: &[u8]) -> Result<Option<usize>, ()> {
    let html = String::from_utf8_lossy(html);
    let (value, _) = crate::explore::parse_ashby_embed_app_data(&html).map_err(|_| ())?;
    let Some(board) = value.get("jobBoard") else {
        return Err(());
    };
    if board.is_null() {
        return Ok(None);
    }
    board
        .get("jobPostings")
        .and_then(JsonValue::as_array)
        .map(|postings| Some(postings.len()))
        .ok_or(())
}

fn percent_encode_path_segment(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

async fn discover_alternate(name: &str, bases: &ProbeBases) -> Option<String> {
    let mut best_empty = None;
    let mut best_rejected = None;
    for slug in crate::portal_fix::derive_verification_slug_candidates(name) {
        for ats in [
            Ats::Greenhouse,
            Ats::Ashby,
            Ats::Lever { eu: false },
            Ats::Lever { eu: true },
        ] {
            let count = match probe_slug(
                ats,
                &slug,
                ats.default_timeout(),
                ats.default_max_bytes(),
                bases,
            )
            .await
            {
                Ok(count) => count,
                Err(_) => continue,
            };
            let owner = owner_confirmed(ats, &slug, name, bases).await;
            match owner {
                OwnerResult::Confirmed if count > 0 => {
                    return Some(format!(" → try {}/{}", ats.id(), slug));
                }
                OwnerResult::Confirmed if best_empty.is_none() => {
                    best_empty = Some(format!(" → try {}/{}", ats.id(), slug));
                }
                OwnerResult::Rejected { reason, board_name }
                    if count > 0 && best_rejected.is_none() =>
                {
                    let owner = board_name
                        .as_deref()
                        .map(sanitize_owner_name)
                        .filter(|value| !value.is_empty())
                        .map(|value| format!("owned by \"{value}\" — {reason}"))
                        .unwrap_or(reason);
                    best_rejected =
                        Some(format!("; also found live {}/{} {owner}", ats.id(), slug));
                }
                _ => {}
            }
        }
    }
    if let Some(empty) = best_empty {
        if let Some(rejected) = best_rejected {
            Some(format!("{empty}{rejected}"))
        } else {
            Some(empty)
        }
    } else {
        best_rejected
    }
}

enum OwnerResult {
    Confirmed,
    Rejected {
        reason: String,
        board_name: Option<String>,
    },
}

async fn owner_confirmed(ats: Ats, slug: &str, company: &str, bases: &ProbeBases) -> OwnerResult {
    let owner_url = ats.owner_url(slug, bases);
    let body = match fetch_body(
        &owner_url,
        Duration::from_secs(10),
        DEFAULT_MAX_BYTES,
        true,
        bases,
    )
    .await
    {
        Ok(body) => body,
        Err(FetchError::Http { status, .. }) if matches!(status.as_u16(), 404 | 410) => {
            return OwnerResult::Rejected {
                reason: "owner-absent".to_owned(),
                board_name: None,
            };
        }
        Err(_) => {
            return OwnerResult::Rejected {
                reason: "owner-unreachable".to_owned(),
                board_name: None,
            };
        }
    };
    let board_name = if ats.owner_is_html() {
        board_title_owner(&String::from_utf8_lossy(&body))
    } else {
        serde_json::from_slice::<JsonValue>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .map(str::to_owned)
            })
            .filter(|name| !name.is_empty())
    };
    let Some(board_name) = board_name else {
        return OwnerResult::Rejected {
            reason: "owner-unnamed".to_owned(),
            board_name: None,
        };
    };
    if crate::portal_fix::board_identity_matches(company, &board_name) {
        OwnerResult::Confirmed
    } else {
        OwnerResult::Rejected {
            reason: "owner-mismatch".to_owned(),
            board_name: Some(board_name),
        }
    }
}

fn board_title_owner(html: &str) -> Option<String> {
    let title_re = regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap();
    let title = title_re.captures(html)?.get(1)?.as_str();
    let decoded = crate::portal_fix::decode_html_entities(title);
    let mut value = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    if value.to_ascii_lowercase().ends_with(" jobs") {
        value.truncate(value.len() - " jobs".len());
        value = value.trim().to_owned();
    }
    (!value.is_empty()).then_some(value)
}

fn sanitize_owner_name(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn should_try_alternates(error: &ProbeError) -> bool {
    match error {
        ProbeError::UnexpectedShape | ProbeError::Fetch(FetchError::TooLarge) => true,
        ProbeError::Message(_) => false,
        ProbeError::Fetch(FetchError::Http { status, .. }) => {
            !matches!(status.as_u16(), 401 | 403 | 429 | 500..=599)
        }
        ProbeError::Fetch(FetchError::Network { .. }) => false,
    }
}

fn failure_detail(ats: Ats, slug: &str, error: &ProbeError, max_bytes: usize) -> String {
    let source = format!("{}/{}", ats.id(), slug);
    match error {
        ProbeError::UnexpectedShape => {
            format!("{source} (unresolved) — unexpected response shape")
        }
        ProbeError::Message(message) => format!("{source} (unresolved) — {message}"),
        ProbeError::Fetch(FetchError::TooLarge) => {
            format!("{source} (unresolved) — HTTP response exceeded maxBytes ({max_bytes})")
        }
        ProbeError::Fetch(FetchError::Network { message: error, .. }) => {
            format!("{source} (network error) — {error}")
        }
        ProbeError::Fetch(FetchError::Http { status, .. }) => {
            let kind = match status.as_u16() {
                404 | 410 => "slug not found",
                401 | 403 => "auth blocked",
                429 => "rate limited",
                500..=599 => "server error",
                _ => "unresolved",
            };
            format!("{source} ({kind}) — HTTP {status}")
        }
    }
}

fn broken(name: String, detail: String) -> CompanyResult {
    CompanyResult {
        name,
        status: "broken",
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_yaml_ng::Value as YamlValue;
    use std::{collections::HashMap, sync::Arc, time::Duration};

    #[derive(Clone)]
    struct BambooHrFixture {
        mode: Arc<std::sync::Mutex<&'static str>>,
        requests: Arc<std::sync::Mutex<Vec<String>>>,
    }

    async fn bamboohr_fixture_response(
        State(fixture): State<BambooHrFixture>,
        uri: axum::http::Uri,
    ) -> axum::response::Response<axum::body::Body> {
        use axum::{
            Json,
            body::Body,
            http::{StatusCode, header::LOCATION},
            response::IntoResponse,
        };

        fixture.requests.lock().unwrap().push(uri.to_string());
        let mode = *fixture.mode.lock().unwrap();
        match uri.path() {
            "/careers/list" => match mode {
                "marketing" => {
                    (StatusCode::FOUND, [(LOCATION, "https://www.bamboohr.com/")]).into_response()
                }
                "redirect-empty" | "redirect-populated" | "redirect-malformed"
                | "redirect-failure" => (
                    StatusCode::FOUND,
                    [(LOCATION, "https://acme.bamboohr.com/login.php")],
                )
                    .into_response(),
                "failure" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "malformed" => Json(json!({"jobs":[]})).into_response(),
                "empty" => Json(json!({"result":[]})).into_response(),
                _ => Json(json!({
                    "result":[
                        {"id":"15","jobOpeningName":"Engineer"},
                        {"id":"16","jobOpeningName":"Product Analyst"},
                        {"id":"17","jobOpeningName":"   "},
                        {"jobOpeningName":"Missing id"}
                    ]
                }))
                .into_response(),
            },
            "/jobs/embed2.php" => match mode {
                "redirect-empty" => Json(json!({"success":true,"departments":[]})).into_response(),
                "redirect-populated" => Json(json!({
                    "success":true,
                    "departments":[{"name":"Engineering","jobs":[{"id":1}]}]
                }))
                .into_response(),
                "redirect-malformed" => {
                    Json(json!({"success":true,"departments":{}})).into_response()
                }
                _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            },
            _ => (StatusCode::NOT_FOUND, Body::empty()).into_response(),
        }
    }

    async fn start_bamboohr_fixture() -> (String, BambooHrFixture, tokio::task::JoinHandle<()>) {
        use axum::{Router, routing::any};
        use tokio::net::TcpListener;

        let fixture = BambooHrFixture {
            mode: Arc::new(std::sync::Mutex::new("valid")),
            requests: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(bamboohr_fixture_response))
            .with_state(fixture.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}"), fixture, server)
    }

    fn bamboohr_test_entry() -> PortalEntry {
        let config: YamlValue = serde_yaml_ng::from_str(
            "name: Acme\nprovider: bamboohr\napi: https://pinned.bamboohr.com/custom\ncareers_url: https://other.bamboohr.com/careers\ntimeout_ms: 2500\nmax_response_mb: 1\n",
        )
        .unwrap();
        parse_entry(&config)
    }

    fn bamboohr_test_bases(origin: String) -> ProbeBases {
        ProbeBases {
            bamboohr_origin_override: Some(origin),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        }
    }

    #[test]
    fn ac_216_retry_policy_retries_transient_errors_only() {
        assert!(
            FetchError::Http {
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                retry_after: Some("1".to_owned()),
                cf_challenge: false,
            }
            .retryable()
        );
        assert!(
            FetchError::Http {
                status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                retry_after: None,
                cf_challenge: false,
            }
            .retryable()
        );
        assert!(
            !FetchError::Http {
                status: reqwest::StatusCode::FOUND,
                retry_after: None,
                cf_challenge: false,
            }
            .retryable()
        );
        assert!(
            !FetchError::Network {
                message: "request timed out".to_owned(),
                timed_out: true,
            }
            .retryable()
        );
        assert!(!FetchError::network("refused non-public address for himalayas.app").retryable());
    }

    #[tokio::test]
    async fn ac_333_greenhouse_retry_policy_matches_legacy() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let retry = Arc::clone(&calls);
        let result = retry_fetch_with_policy(
            move || {
                let calls = Arc::clone(&retry);
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                        Err(FetchError::Http {
                            status: reqwest::StatusCode::FORBIDDEN,
                            retry_after: None,
                            cf_challenge: false,
                        })
                    } else {
                        Ok("greenhouse board")
                    }
                }
            },
            JsonRetryPolicy::GreenhouseList,
        )
        .await;
        assert_eq!(result.unwrap(), "greenhouse board");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(has_cloudflare_challenge_word("challenge"));
        assert!(has_cloudflare_challenge_word("Cloudflare challenge page"));
        assert!(!has_cloudflare_challenge_word("unchallenged"));
        assert!(!has_cloudflare_challenge_word("challenge_mode"));

        for (status, cf_challenge) in [
            (reqwest::StatusCode::FORBIDDEN, true),
            (reqwest::StatusCode::TOO_MANY_REQUESTS, true),
            (reqwest::StatusCode::SERVICE_UNAVAILABLE, true),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let retry = Arc::clone(&calls);
            let result: Result<(), FetchError> = retry_fetch_with_policy(
                move || {
                    let calls = Arc::clone(&retry);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Err(FetchError::Http {
                            status,
                            retry_after: None,
                            cf_challenge,
                        })
                    }
                },
                JsonRetryPolicy::GreenhouseList,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let retry = Arc::clone(&calls);
        let result: Result<(), FetchError> = retry_fetch_with_policy(
            move || {
                let calls = Arc::clone(&retry);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(FetchError::Http {
                        status: reqwest::StatusCode::FORBIDDEN,
                        retry_after: None,
                        cf_challenge: false,
                    })
                }
            },
            JsonRetryPolicy::Transient,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ac_333_one_shot_policy_does_not_retry() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let retry = Arc::clone(&calls);
        let result: Result<(), FetchError> = retry_fetch_with_policy(
            move || {
                let calls = Arc::clone(&retry);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(FetchError::Http {
                        status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                        retry_after: None,
                        cf_challenge: false,
                    })
                }
            },
            JsonRetryPolicy::None,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ac_333_retry_after_and_backoff_match_legacy() {
        let retry_after = FetchError::Http {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("40".to_owned()),
            cf_challenge: false,
        };
        assert_eq!(
            retry_delay(&retry_after, 0, JsonRetryPolicy::Transient),
            Duration::from_secs(32)
        );
        let short_retry_after = FetchError::Http {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("1".to_owned()),
            cf_challenge: false,
        };
        assert_eq!(
            retry_delay(&short_retry_after, 0, JsonRetryPolicy::Transient),
            Duration::from_secs(1)
        );
        let date_retry_after = FetchError::Http {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some((chrono::Utc::now() + chrono::Duration::seconds(10)).to_rfc2822()),
            cf_challenge: false,
        };
        let date_delay = retry_delay(&date_retry_after, 0, JsonRetryPolicy::Transient);
        assert!((Duration::from_secs(8)..=Duration::from_secs(10)).contains(&date_delay));

        let transient = FetchError::Network {
            message: "connection reset".to_owned(),
            timed_out: false,
        };
        let first = retry_delay(&transient, 0, JsonRetryPolicy::Transient);
        let second = retry_delay(&transient, 1, JsonRetryPolicy::Transient);
        assert!((Duration::from_millis(500)..=Duration::from_millis(750)).contains(&first));
        assert!((Duration::from_millis(1_000)..=Duration::from_millis(1_250)).contains(&second));
    }

    #[tokio::test]
    async fn ac_371_smartrecruiters_retry_policy_allows_three_transient_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let retry_calls = Arc::clone(&calls);
        let result: Result<(), FetchError> = retry_fetch_with_policy(
            move || {
                let calls = Arc::clone(&retry_calls);
                async move {
                    let attempt = calls.fetch_add(1, Ordering::SeqCst);
                    if attempt < 3 {
                        Err(FetchError::Http {
                            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                            retry_after: Some("0".to_owned()),
                            cf_challenge: false,
                        })
                    } else {
                        Ok(())
                    }
                }
            },
            JsonRetryPolicy::SmartRecruiters,
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn ac_374_bamboohr_portal_provider_is_registered_and_detected() {
        let explicit: YamlValue = serde_yaml_ng::from_str(
            "name: Acme\nprovider: bamboohr\ncareers_url: https://acme.bamboohr.com/careers\n",
        )
        .unwrap();
        let explicit = parse_entry(&explicit);
        assert_eq!(explicit.unsupported, None);

        let detected: YamlValue =
            serde_yaml_ng::from_str("name: Acme\ncareers_url: https://acme.bamboohr.com/careers\n")
                .unwrap();
        let detected = parse_entry(&detected);
        assert_eq!(detected.unsupported, None);
        assert_eq!(detected.provider.as_deref(), Some("bamboohr"));
        assert_eq!(
            detected_feed_provider("https://acme.bamboohr.com/careers").as_deref(),
            Some("bamboohr")
        );

        let api_precedence: YamlValue = serde_yaml_ng::from_str(
            "name: Pinned\napi: https://pinned.bamboohr.com/custom\ncareers_url: https://other.bamboohr.com/careers\n",
        )
        .unwrap();
        let api_precedence = parse_entry(&api_precedence);
        assert_eq!(api_precedence.provider.as_deref(), Some("bamboohr"));
        assert_eq!(
            crate::scan_feeds::bamboohr_resolve_origin(&api_precedence.jobicy_config).as_deref(),
            Some("https://pinned.bamboohr.com")
        );

        for raw in [
            "http://acme.bamboohr.com/careers",
            "https://user@acme.bamboohr.com/careers",
            "https://evil.example/acme.bamboohr.com/careers",
            "https://a.b.acme.bamboohr.com/careers",
        ] {
            assert_ne!(
                detected_feed_provider(raw).as_deref(),
                Some("bamboohr"),
                "{raw}"
            );
        }
    }

    #[tokio::test]
    async fn ac_374_bamboohr_probe_counts_normalized_jobs_and_only_reads_list_page() {
        let (origin, fixture, server) = start_bamboohr_fixture().await;
        let entry = bamboohr_test_entry();
        assert_eq!(
            crate::scan_feeds::bamboohr_resolve_origin(&entry.jobicy_config).as_deref(),
            Some("https://pinned.bamboohr.com")
        );
        assert_eq!(entry.timeout, Duration::from_millis(2500));
        assert_eq!(entry.max_bytes, 1024 * 1024);

        let live = check_entry(entry, &bamboohr_test_bases(origin)).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "bamboohr (2 live)");
        assert_eq!(
            fixture.requests.lock().unwrap().as_slice(),
            ["/careers/list"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_374_bamboohr_probe_classifies_empty_and_malformed_envelopes() {
        let (origin, fixture, server) = start_bamboohr_fixture().await;
        let entry = bamboohr_test_entry();
        let bases = bamboohr_test_bases(origin);

        let unsafe_config: YamlValue = serde_yaml_ng::from_str(
            "name: Unsafe\nprovider: bamboohr\napi: https://evil.example/acme.bamboohr.com\ncareers_url: https://acme.bamboohr.com/careers\n",
        )
        .unwrap();
        let unsafe_entry = parse_entry(&unsafe_config);
        let unsafe_result = check_entry(unsafe_entry, &bases).await;
        assert_eq!(unsafe_result.status, "broken");
        assert!(fixture.requests.lock().unwrap().is_empty());

        *fixture.mode.lock().unwrap() = "empty";
        let empty = check_entry(entry.clone(), &bases).await;
        assert_eq!(empty.status, "empty");
        assert_eq!(empty.detail, "bamboohr (live but empty)");

        fixture.requests.lock().unwrap().clear();
        *fixture.mode.lock().unwrap() = "malformed";
        let malformed = check_entry(entry.clone(), &bases).await;
        assert_eq!(malformed.status, "broken");
        assert!(malformed.detail.contains("unexpected response"));

        fixture.requests.lock().unwrap().clear();
        *fixture.mode.lock().unwrap() = "failure";
        let failed = check_entry(entry, &bases).await;
        assert_eq!(failed.status, "broken");
        assert!(failed.detail.contains("HTTP 503"));
        assert_eq!(
            fixture.requests.lock().unwrap().as_slice(),
            ["/careers/list"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_374_bamboohr_probe_handles_redirect_health_signals() {
        let (origin, fixture, server) = start_bamboohr_fixture().await;
        let entry = bamboohr_test_entry();
        let bases = bamboohr_test_bases(origin);
        let embed_path = "/jobs/embed2.php?version=1.0.0&format=json";

        *fixture.mode.lock().unwrap() = "marketing";
        let marketing = check_entry(entry.clone(), &bases).await;
        assert_eq!(marketing.status, "broken");
        assert_eq!(
            fixture.requests.lock().unwrap().as_slice(),
            ["/careers/list"]
        );

        for (mode, expected_status) in [
            ("redirect-empty", "empty"),
            ("redirect-populated", "broken"),
            ("redirect-malformed", "broken"),
            ("redirect-failure", "broken"),
        ] {
            fixture.requests.lock().unwrap().clear();
            *fixture.mode.lock().unwrap() = mode;
            let result = check_entry(entry.clone(), &bases).await;
            assert_eq!(result.status, expected_status, "{mode}: {}", result.detail);
            assert_eq!(
                fixture.requests.lock().unwrap().as_slice(),
                ["/careers/list", embed_path],
                "{mode}"
            );
        }
        server.abort();
    }

    #[test]
    fn ac_372_smartrecruiters_portal_provider_is_registered_and_detected() {
        let explicit: YamlValue = serde_yaml_ng::from_str(
            "name: SmartCo\nprovider: smartrecruiters\ncareers_url: https://careers.smartrecruiters.com/SmartCo\n",
        )
        .unwrap();
        let explicit = parse_entry(&explicit);
        assert_eq!(explicit.unsupported, None);
        assert_eq!(explicit.provider.as_deref(), Some("smartrecruiters"));
        assert_eq!(
            FeedProvider::parse("smartrecruiters").map(FeedProvider::id),
            Some("smartrecruiters")
        );

        let detected: YamlValue = serde_yaml_ng::from_str(
            "name: SmartCo\ncareers_url: https://jobs.smartrecruiters.com/SmartCo\n",
        )
        .unwrap();
        let detected = parse_entry(&detected);
        assert_eq!(detected.unsupported, None);
        assert_eq!(detected.provider.as_deref(), Some("smartrecruiters"));

        for raw in [
            "http://careers.smartrecruiters.com/SmartCo",
            "https://careers.smartrecruiters.com.evil.example/SmartCo",
            "https://user:pw@careers.smartrecruiters.com/SmartCo",
            "https://careers.smartrecruiters.com:8443/SmartCo",
        ] {
            assert_ne!(
                detected_feed_provider(raw).as_deref(),
                Some("smartrecruiters")
            );
        }
        assert_eq!(
            detected_feed_provider("https://careers.smartrecruiters.com/SmartCo").as_deref(),
            Some("smartrecruiters")
        );
    }

    #[tokio::test]
    async fn ac_372_smartrecruiters_probe_counts_normalized_jobs_and_only_reads_one_page() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::Uri,
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            axum::Json(json!({
                "totalFound": 450,
                "content": [
                    {"id":"first","name":"Senior Engineer","ref":"https://api.smartrecruiters.com/v1/companies/Pinned/postings/first"},
                    {"id":"blank","name":"   "},
                    {"name":"No posting identity"},
                    {"id":"second","name":"Product Analyst"}
                ]
            }))
            .into_response()
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config: YamlValue = serde_yaml_ng::from_str(
            "name: SmartCo\nprovider: smartrecruiters\napi: https://jobs.smartrecruiters.com/Pinned\ncareers_url: https://careers.smartrecruiters.com/Other\nsmartrecruiters:\n  fetchDetails: true\ntimeout_ms: 2500\nmax_response_mb: 1\n",
        )
        .unwrap();
        let entry = parse_entry(&config);
        assert_eq!(entry.timeout, Duration::from_millis(2500));
        assert_eq!(entry.max_bytes, 1024 * 1024);
        let bases = ProbeBases {
            smartrecruiters_api: format!("http://{address}/v1/companies"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };

        let live = check_entry(entry, &bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "smartrecruiters (2 live)");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/v1/companies/Pinned/postings?limit=100&offset=0&status=PUBLIC"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_372_smartrecruiters_probe_classifies_empty_and_malformed_envelopes() {
        use axum::{
            Router,
            extract::Path,
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use tokio::net::TcpListener;

        async fn feed(Path(slug): Path<String>) -> Response {
            if slug == "empty" {
                axum::Json(json!({"content":[]})).into_response()
            } else {
                axum::Json(json!({"jobs":[]})).into_response()
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/v1/companies/{slug}/postings", any(feed));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            smartrecruiters_api: format!("http://{address}/v1/companies"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let empty_config: YamlValue = serde_yaml_ng::from_str(
            "name: Empty\nprovider: smartrecruiters\ncareers_url: https://careers.smartrecruiters.com/empty\n",
        )
        .unwrap();
        let malformed_config: YamlValue = serde_yaml_ng::from_str(
            "name: Changed API\nprovider: smartrecruiters\ncareers_url: https://careers.smartrecruiters.com/malformed\n",
        )
        .unwrap();

        let empty = check_entry(parse_entry(&empty_config), &bases).await;
        assert_eq!(empty.status, "empty");
        assert_eq!(empty.detail, "smartrecruiters (live but empty)");
        let malformed = check_entry(parse_entry(&malformed_config), &bases).await;
        assert_eq!(malformed.status, "broken");
        assert!(malformed.detail.contains("expected content[]"));
        server.abort();
    }

    #[tokio::test]
    async fn ac_372_smartrecruiters_probe_retries_transient_list_failures() {
        use axum::{
            Router,
            extract::State,
            http::StatusCode,
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        async fn feed(State(attempts): State<Arc<AtomicUsize>>) -> Response {
            if attempts.fetch_add(1, Ordering::SeqCst) < 3 {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(axum::http::header::RETRY_AFTER, "0")],
                    "temporarily unavailable",
                )
                    .into_response();
            }
            axum::Json(json!({
                "content":[{"id":"one","name":"Engineer"}]
            }))
            .into_response()
        }

        let attempts = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(attempts.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config: YamlValue = serde_yaml_ng::from_str(
            "name: RetryCo\nprovider: smartrecruiters\ncareers_url: https://jobs.smartrecruiters.com/RetryCo\n",
        )
        .unwrap();
        let bases = ProbeBases {
            smartrecruiters_api: format!("http://{address}/v1/companies"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };

        let result = check_entry(parse_entry(&config), &bases).await;
        assert_eq!(result.status, "live");
        assert_eq!(result.detail, "smartrecruiters (1 live)");
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        server.abort();
    }

    #[tokio::test]
    async fn ac_335_ashby_retry_policy_uses_legacy_attempts_and_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let retry_calls = Arc::clone(&calls);
        let recovered = retry_fetch_with_policy(
            move || {
                let calls = Arc::clone(&retry_calls);
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                        Err(FetchError::Http {
                            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                            retry_after: Some("0".to_owned()),
                            cf_challenge: false,
                        })
                    } else {
                        Ok(())
                    }
                }
            },
            JsonRetryPolicy::Ashby,
        )
        .await;
        assert!(recovered.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        let calls = Arc::new(AtomicUsize::new(0));
        let retry_calls = Arc::clone(&calls);
        let not_found: Result<(), FetchError> = retry_fetch_with_policy(
            move || {
                let calls = Arc::clone(&retry_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(FetchError::Http {
                        status: reqwest::StatusCode::NOT_FOUND,
                        retry_after: None,
                        cf_challenge: false,
                    })
                }
            },
            JsonRetryPolicy::Ashby,
        )
        .await;
        assert!(not_found.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let calls = Arc::new(AtomicUsize::new(0));
        let retry_calls = Arc::clone(&calls);
        let challenge: Result<(), FetchError> = retry_fetch_with_policy(
            move || {
                let calls = Arc::clone(&retry_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(FetchError::Http {
                        status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                        retry_after: None,
                        cf_challenge: true,
                    })
                }
            },
            JsonRetryPolicy::Ashby,
        )
        .await;
        assert!(challenge.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ac_335_ashby_retry_after_and_backoff_match_legacy() {
        let transient = FetchError::Network {
            message: "connection reset".to_owned(),
            timed_out: false,
        };
        let first = retry_delay(&transient, 0, JsonRetryPolicy::Ashby);
        let second = retry_delay(&transient, 1, JsonRetryPolicy::Ashby);
        assert!((Duration::from_millis(1_000)..=Duration::from_millis(1_250)).contains(&first));
        assert!((Duration::from_millis(2_000)..=Duration::from_millis(2_250)).contains(&second));

        let retry_after = FetchError::Http {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("40".to_owned()),
            cf_challenge: false,
        };
        assert_eq!(
            retry_delay(&retry_after, 0, JsonRetryPolicy::Ashby),
            Duration::from_secs(32)
        );
        let short_retry_after = FetchError::Http {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some("1".to_owned()),
            cf_challenge: false,
        };
        assert_eq!(
            retry_delay(&short_retry_after, 0, JsonRetryPolicy::Ashby),
            Duration::from_secs(1)
        );
    }

    #[tokio::test]
    async fn ac_376_ashby_configured_transport_retries_and_bounds_responses() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri, header::LOCATION},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::{collections::HashMap, sync::Mutex};
        use tokio::net::TcpListener;

        async fn response(
            State(attempts): State<Arc<Mutex<HashMap<String, usize>>>>,
            uri: Uri,
        ) -> Response<Body> {
            let attempt = {
                let mut attempts = attempts.lock().unwrap();
                let attempt = attempts.entry(uri.path().to_owned()).or_default();
                *attempt += 1;
                *attempt
            };
            match uri.path() {
                "/json-retry" if attempt == 1 => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(axum::http::header::RETRY_AFTER, "0")],
                    "temporary",
                )
                    .into_response(),
                "/json-retry" => (StatusCode::OK, r#"{"jobs":[]}"#).into_response(),
                "/text-retry" if attempt == 1 => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(axum::http::header::RETRY_AFTER, "0")],
                    "temporary",
                )
                    .into_response(),
                "/text-retry" => (StatusCode::OK, "<html>embed</html>").into_response(),
                "/large" => (StatusCode::OK, "x".repeat(4096)).into_response(),
                "/redirect" => (StatusCode::FOUND, [(LOCATION, "/json-retry")]).into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let attempts = Arc::new(Mutex::new(HashMap::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(response))
            .with_state(attempts.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}/{path}");

        assert_eq!(
            fetch_public_ashby_feed_json_with_bases(
                &url("json-retry"),
                Duration::from_secs(3),
                1024,
                &bases,
            )
            .await,
            Ok(json!({"jobs":[]}))
        );
        assert_eq!(
            fetch_public_ashby_text_with_bases(
                &url("text-retry"),
                Duration::from_secs(3),
                1024,
                &bases,
            )
            .await
            .unwrap(),
            "<html>embed</html>"
        );
        assert_eq!(attempts.lock().unwrap()["/json-retry"], 2);
        assert_eq!(attempts.lock().unwrap()["/text-retry"], 2);

        assert_eq!(
            fetch_public_ashby_feed_json_with_bases(
                &url("large"),
                Duration::from_secs(3),
                32,
                &bases,
            )
            .await,
            Err(AshbyJsonError::TooLarge)
        );
        assert!(
            fetch_public_ashby_text_with_bases(
                &url("redirect"),
                Duration::from_secs(3),
                1024,
                &bases,
            )
            .await
            .is_err()
        );
        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts["/large"], 1);
        assert_eq!(attempts["/redirect"], 1);
        server.abort();
    }

    #[tokio::test]
    async fn ac_334_workday_post_captures_retry_after_and_challenge_metadata() {
        use axum::{
            Router,
            extract::Path,
            http::{StatusCode, header},
            response::{IntoResponse, Response},
            routing::post,
        };
        use tokio::net::TcpListener;

        async fn response(Path(path): Path<String>) -> Response {
            match path.as_str() {
                "rate" => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, "1")],
                    "rate limited",
                )
                    .into_response(),
                "challenge" => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("cf-mitigated", "challenge")],
                    "verify browser",
                )
                    .into_response(),
                _ => Json(json!({"jobPostings": []})).into_response(),
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/{path}", post(response));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}/{path}");

        let rate = fetch_public_workday_json_post_with_bases(
            &url("rate"),
            &json!({}),
            Duration::from_secs(3),
            1024,
            &[],
            &bases,
        )
        .await
        .unwrap_err();
        assert_eq!(rate.status, Some(429));
        assert_eq!(rate.retry_after_ms, Some(1_000));
        assert_eq!(rate.retry_after.as_deref(), Some("1"));
        assert_eq!(rate.body_prefix.as_deref(), Some("rate limited"));
        assert!(rate.retryable);

        let challenge = fetch_public_workday_json_post_with_bases(
            &url("challenge"),
            &json!({}),
            Duration::from_secs(3),
            1024,
            &[],
            &bases,
        )
        .await
        .unwrap_err();
        assert_eq!(challenge.status, Some(503));
        assert_eq!(challenge.body_prefix.as_deref(), Some("verify browser"));
        assert!(!challenge.retryable);
        server.abort();
    }

    #[tokio::test]
    async fn ac_239_fetch_metadata_preserves_age_and_refuses_redirects() {
        use axum::{
            Router,
            extract::Path,
            http::{StatusCode, header},
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::net::TcpListener;

        async fn response(Path(path): Path<String>) -> Response {
            match path.as_str() {
                "fresh" => (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                        (header::AGE, "600"),
                    ],
                    r#"{"job":{}}"#,
                )
                    .into_response(),
                "stale" => (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "application/json"),
                        (header::AGE, "601"),
                    ],
                    r#"{"job":{}}"#,
                )
                    .into_response(),
                _ => (StatusCode::FOUND, [(header::LOCATION, "/fresh")]).into_response(),
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/{path}", get(response));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}/{path}");

        let fresh = fetch_body_with_metadata(
            &url("fresh"),
            Duration::from_secs(3),
            1024,
            false,
            Some("application/json"),
            &bases,
        )
        .await
        .unwrap();
        assert_eq!(fresh.status, StatusCode::OK);
        assert_eq!(
            fresh.content_type.as_deref(),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(fresh.age.as_deref(), Some("600"));

        let stale = fetch_body_with_metadata(
            &url("stale"),
            Duration::from_secs(3),
            1024,
            false,
            Some("application/json"),
            &bases,
        )
        .await
        .unwrap();
        assert_eq!(stale.age.as_deref(), Some("601"));

        assert!(matches!(
            fetch_body_with_metadata(
                &url("redirect"),
                Duration::from_secs(3),
                1024,
                false,
                Some("application/json"),
                &bases,
            )
            .await,
            Err(FetchError::Http { status, .. }) if status == StatusCode::FOUND
        ));
        server.abort();
    }

    #[tokio::test]
    async fn ac_240_custom_header_fetch_refuses_redirects() {
        use axum::{
            Router,
            extract::{Path, State},
            http::{HeaderMap, StatusCode, header},
            response::{IntoResponse, Response},
            routing::get,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        async fn response(
            State(target_hits): State<Arc<AtomicUsize>>,
            Path(path): Path<String>,
            headers: HeaderMap,
        ) -> Response {
            match path.as_str() {
                "redirect" => {
                    (StatusCode::FOUND, [(header::LOCATION, "/target")]).into_response()
                }
                "target" => {
                    target_hits.fetch_add(1, Ordering::Relaxed);
                    Json(json!({"followed": true})).into_response()
                }
                _ => Json(json!({
                    "companyidentifier": headers.get("companyidentifier").and_then(|value| value.to_str().ok()),
                    "accept": headers.get(header::ACCEPT).and_then(|value| value.to_str().ok()),
                }))
                .into_response(),
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/{path}", get(response))
            .with_state(Arc::clone(&target_hits));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}/{path}");

        let value = fetch_json_with_headers_and_bases(
            &url("ok"),
            Duration::from_secs(3),
            1024,
            &[("companyidentifier", "fixture-tenant")],
            &bases,
        )
        .await
        .unwrap();
        assert_eq!(value["companyidentifier"], "fixture-tenant");
        assert_eq!(value["accept"], "application/json");

        assert!(
            fetch_json_with_headers_and_bases(
                &url("redirect"),
                Duration::from_secs(3),
                1024,
                &[("companyidentifier", "fixture-tenant")],
                &bases,
            )
            .await
            .is_err()
        );
        assert_eq!(target_hits.load(Ordering::Relaxed), 0);
        server.abort();
    }

    #[tokio::test]
    async fn ac_241_json_fetch_refuses_redirects_and_retries() {
        use axum::{
            Router,
            extract::{Path, State},
            http::{HeaderMap, StatusCode, header},
            response::{IntoResponse, Response},
            routing::get,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        #[derive(Clone)]
        struct Counts {
            redirects: Arc<AtomicUsize>,
            targets: Arc<AtomicUsize>,
            failures: Arc<AtomicUsize>,
        }

        async fn response(
            State(counts): State<Counts>,
            Path(path): Path<String>,
            headers: HeaderMap,
        ) -> Response {
            match path.as_str() {
                "redirect" => {
                    counts.redirects.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::FOUND, [(header::LOCATION, "/target")]).into_response()
                }
                "target" => {
                    counts.targets.fetch_add(1, Ordering::Relaxed);
                    Json(json!({"followed": true})).into_response()
                }
                "failure" => {
                    counts.failures.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::SERVICE_UNAVAILABLE, "retry").into_response()
                }
                _ => Json(json!({
                    "accept": headers.get(header::ACCEPT).and_then(|value| value.to_str().ok()),
                }))
                .into_response(),
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let counts = Counts {
            redirects: Arc::new(AtomicUsize::new(0)),
            targets: Arc::new(AtomicUsize::new(0)),
            failures: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/{path}", get(response))
            .with_state(counts.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}/{path}");

        let value = fetch_json_with_headers_and_bases(
            &url("ok"),
            Duration::from_secs(3),
            1024,
            &[],
            &bases,
        )
        .await
        .unwrap();
        assert_eq!(value["accept"], "application/json");

        assert!(
            fetch_json_with_headers_and_bases(
                &url("redirect"),
                Duration::from_secs(3),
                1024,
                &[],
                &bases,
            )
            .await
            .is_err()
        );
        assert_eq!(counts.redirects.load(Ordering::Relaxed), 1);
        assert_eq!(counts.targets.load(Ordering::Relaxed), 0);

        assert!(
            fetch_json_with_headers_and_bases(
                &url("failure"),
                Duration::from_secs(3),
                1024,
                &[],
                &bases,
            )
            .await
            .is_err()
        );
        assert_eq!(counts.failures.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn ac_242_html_fetch_refuses_redirects_and_caps_body() {
        use axum::{
            Router,
            extract::{Path, State},
            http::{HeaderMap, StatusCode, header},
            response::{IntoResponse, Response},
            routing::get,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        #[derive(Clone)]
        struct Counts {
            redirects: Arc<AtomicUsize>,
            targets: Arc<AtomicUsize>,
            failures: Arc<AtomicUsize>,
        }

        async fn response(
            State(counts): State<Counts>,
            Path(path): Path<String>,
            headers: HeaderMap,
        ) -> Response {
            match path.as_str() {
                "redirect" => {
                    counts.redirects.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::FOUND, [(header::LOCATION, "/target")]).into_response()
                }
                "target" => {
                    counts.targets.fetch_add(1, Ordering::Relaxed);
                    "followed".into_response()
                }
                "failure" => {
                    counts.failures.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::SERVICE_UNAVAILABLE, "retry").into_response()
                }
                "large" => "0123456789abcdefg".into_response(),
                _ => {
                    let accept = headers
                        .get(header::ACCEPT)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default();
                    let agent = headers
                        .get(header::USER_AGENT)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default();
                    format!("{accept}\n{agent}").into_response()
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let counts = Counts {
            redirects: Arc::new(AtomicUsize::new(0)),
            targets: Arc::new(AtomicUsize::new(0)),
            failures: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/{path}", get(response))
            .with_state(counts.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}/{path}");

        let body = fetch_html_with_bases(&url("ok"), Duration::from_secs(3), 1024, &bases)
            .await
            .unwrap();
        assert_eq!(body, format!("text/html\n{CAREER_OPS_USER_AGENT}"));
        assert!(
            fetch_html_with_bases(&url("redirect"), Duration::from_secs(3), 1024, &bases)
                .await
                .is_err()
        );
        assert_eq!(counts.redirects.load(Ordering::Relaxed), 1);
        assert_eq!(counts.targets.load(Ordering::Relaxed), 0);
        assert!(
            fetch_html_with_bases(&url("failure"), Duration::from_secs(3), 1024, &bases)
                .await
                .is_err()
        );
        assert_eq!(counts.failures.load(Ordering::Relaxed), 1);
        assert!(
            fetch_html_with_bases(&url("large"), Duration::from_secs(3), 16, &bases)
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_246_zoho_text_fetch_retries_transient_failures_without_following_redirects() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn response(
            State(requests): State<Arc<Mutex<Vec<String>>>>,
            uri: Uri,
        ) -> Response<Body> {
            let mut requests = requests.lock().unwrap();
            requests.push(uri.path().to_owned());
            if uri.path() == "/retry"
                && requests.iter().filter(|path| *path == "/retry").count() == 1
            {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if uri.path() == "/redirect" {
                return (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/target")],
                )
                    .into_response();
            }
            if uri.path() == "/target" {
                return "followed".into_response();
            }
            "available".into_response()
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(response))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}/{path}");

        let body =
            fetch_text_with_retry_and_bases(&url("retry"), Duration::from_secs(3), 1024, &bases)
                .await
                .unwrap();
        assert_eq!(body, "available");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/retry", "/retry"]);

        requests.lock().unwrap().clear();
        assert!(fetch_text_with_retry_and_bases(
            &url("redirect"),
            Duration::from_secs(3),
            1024,
            &bases,
        )
        .await
        .is_err());
        assert_eq!(requests.lock().unwrap().as_slice(), ["/redirect"]);
        server.abort();
    }

    #[tokio::test]
    async fn ac_244_rss_fetch_refuses_redirects_and_caps_body() {
        use axum::{
            Router,
            extract::{Path, State},
            http::{HeaderMap, StatusCode, header},
            response::{IntoResponse, Response},
            routing::get,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        #[derive(Clone)]
        struct Counts {
            redirects: Arc<AtomicUsize>,
            targets: Arc<AtomicUsize>,
            failures: Arc<AtomicUsize>,
        }

        async fn response(
            State(counts): State<Counts>,
            Path(path): Path<String>,
            headers: HeaderMap,
        ) -> Response {
            match path.as_str() {
                "redirect" => {
                    counts.redirects.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::FOUND, [(header::LOCATION, "/target")]).into_response()
                }
                "target" => {
                    counts.targets.fetch_add(1, Ordering::Relaxed);
                    "followed".into_response()
                }
                "failure" => {
                    counts.failures.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::SERVICE_UNAVAILABLE, "retry").into_response()
                }
                "large" => "0123456789abcdefg".into_response(),
                _ => {
                    let accept = headers
                        .get(header::ACCEPT)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default();
                    format!("{accept}\n{CAREER_OPS_USER_AGENT}").into_response()
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let counts = Counts {
            redirects: Arc::new(AtomicUsize::new(0)),
            targets: Arc::new(AtomicUsize::new(0)),
            failures: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/{path}", get(response))
            .with_state(counts.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}/{path}");

        let body = fetch_text_with_bases(&url("ok"), Duration::from_secs(3), 1024, "*/*", &bases)
            .await
            .unwrap();
        assert_eq!(body, format!("*/*\n{CAREER_OPS_USER_AGENT}"));
        assert!(
            fetch_text_with_bases(
                &url("redirect"),
                Duration::from_secs(3),
                1024,
                "*/*",
                &bases,
            )
            .await
            .is_err()
        );
        assert_eq!(counts.redirects.load(Ordering::Relaxed), 1);
        assert_eq!(counts.targets.load(Ordering::Relaxed), 0);
        assert!(
            fetch_text_with_bases(&url("failure"), Duration::from_secs(3), 1024, "*/*", &bases,)
                .await
                .is_err()
        );
        assert_eq!(counts.failures.load(Ordering::Relaxed), 1);
        assert!(
            fetch_text_with_bases(&url("large"), Duration::from_secs(3), 16, "*/*", &bases,)
                .await
                .is_err()
        );
        assert!(
            fetch_public_text(&url("ok"), Duration::from_secs(3), 1024)
                .await
                .is_err()
        );
        server.abort();
    }

    #[test]
    fn parses_supported_slug_ats_urls_and_rejects_other_hosts() {
        for (url, expected) in [
            (
                "https://boards-api.greenhouse.io/v1/boards/acme/jobs",
                Some((Ats::Greenhouse, "acme")),
            ),
            ("https://jobs.ashbyhq.com/acme", Some((Ats::Ashby, "acme"))),
            (
                "https://jobs.eu.lever.co/acme",
                Some((Ats::Lever { eu: true }, "acme")),
            ),
            (
                "https://api.lever.co/v0/postings/acme",
                Some((Ats::Lever { eu: false }, "acme")),
            ),
            (
                "https://api.eu.lever.co/v0/postings/acme",
                Some((Ats::Lever { eu: true }, "acme")),
            ),
            ("https://boards.example.com/acme", None),
            ("file:///etc/passwd", None),
        ] {
            let actual = parse_ats_slug(url);
            assert_eq!(
                actual,
                expected.map(|(ats, slug)| (ats, slug.to_owned())),
                "{url}"
            );
        }
    }

    #[test]
    fn entries_include_both_portal_lists_and_fail_closed_for_unported_providers() {
        let config: YamlValue = serde_yaml_ng::from_str(
            "tracked_companies:\n  - name: Acme\n    api: https://boards-api.greenhouse.io/v1/boards/acme/jobs\n  - name: Off\n    provider: unknown-feed\n    enabled: false\n  - [nested]\njob_boards:\n  - name: Feed\n    provider: unknown-feed\n",
        )
        .unwrap();
        let entries = portal_entries(&config);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "Acme");
        assert_eq!(entries[0].ats, Some(Ats::Greenhouse));
        assert_eq!(entries[1].name, "(unnamed)");
        assert!(
            entries[2]
                .unsupported
                .as_deref()
                .unwrap()
                .contains("unknown-feed")
        );
    }

    #[test]
    fn ashby_embed_configuration_selects_the_embed_source() {
        let config: YamlValue = serde_yaml_ng::from_str(
            "tracked_companies:\n  - name: Embed Co\n    careers_url: https://jobs.ashbyhq.com/embedco\n    ashby:\n      embed: true\n",
        )
        .unwrap();
        let entry = portal_entries(&config).remove(0);
        assert!(entry.ashby_embed);
        assert_eq!(entry.ats, Some(Ats::Ashby));
        assert_eq!(entry.unsupported, None);
        assert_eq!(entry.max_bytes, ASHBY_MAX_BYTES);
        assert!(!entry.has_max_bytes_override);
    }

    #[test]
    fn board_title_owner_decodes_html_entities_before_matching() {
        assert_eq!(
            board_title_owner("<title>Jos&eacute; &amp; Co. Jobs</title>").as_deref(),
            Some("José & Co.")
        );
    }

    #[test]
    fn timeout_matches_legacy_floor_per_entry_and_cap() {
        assert_eq!(verify_timeout(0), Duration::from_secs(110));
        assert_eq!(verify_timeout(2000), Duration::from_secs(500));
        assert_eq!(verify_timeout(1_000_000), Duration::from_secs(1_140));
    }

    #[test]
    fn ac_211_redirect_ip_checks_cover_literal_and_embedded_private_addresses() {
        for address in [
            "127.0.0.1",
            "0.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "[2002:7f00:0001::1]",
            "[64:ff9b::a9fe:a9fe]",
        ] {
            let parsed = Url::parse(&format!("http://{address}/")).unwrap();
            assert!(target_host_is_literal_private(&parsed), "{address}");
        }
        let public = Url::parse("https://[2606:4700:4700::1111]/").unwrap();
        assert!(!target_host_is_literal_private(&public));
    }

    #[tokio::test]
    async fn ac_211_resolves_and_rejects_private_redirect_hostnames() {
        let target = Url::parse("http://localhost:3000/").unwrap();
        assert!(matches!(
            client_for_url(&target, false).await,
            Err(FetchError::Network { message, .. }) if message.contains("refused non-public address")
        ));
    }

    #[tokio::test]
    async fn greenhouse_probe_classifies_live_and_empty_boards() {
        use axum::{Router, extract::Path, http::StatusCode, response::IntoResponse, routing::get};
        use tokio::net::TcpListener;

        async fn board(Path(slug): Path<String>) -> impl IntoResponse {
            match slug.as_str() {
                "live" => (StatusCode::OK, "{\"jobs\":[{\"id\":1}]}").into_response(),
                "empty" => (StatusCode::OK, "{\"jobs\":[]}").into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/v1/boards/{slug}/jobs", get(board));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            greenhouse_api: format!("http://{address}/v1/boards"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let entry = |name: &str, slug: &str| PortalEntry {
            name: name.to_owned(),
            ats: Some(Ats::Greenhouse),
            slug: Some(slug.to_owned()),
            provider: None,
            max_pages: None,
            posts_per_page: None,
            jobicy_config: JsonValue::Null,
            timeout: Duration::from_secs(3),
            max_bytes: 4096,
            has_max_bytes_override: false,
            ashby_embed: false,
            unsupported: None,
        };
        let live = check_entry(entry("Live Co", "live"), &bases).await;
        let empty = check_entry(entry("Quiet Co", "empty"), &bases).await;
        server.abort();

        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "greenhouse/live (1 live)");
        assert_eq!(empty.status, "empty");
        assert_eq!(empty.detail, "greenhouse/empty (live but empty)");
    }

    #[tokio::test]
    async fn ac_211_follows_public_style_redirects_and_caps_the_chain() {
        use axum::{
            Router,
            extract::Path,
            http::{StatusCode, header::LOCATION},
            response::IntoResponse,
            routing::get,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        async fn board(
            Path(slug): Path<String>,
            axum::extract::State(requests): axum::extract::State<Arc<AtomicUsize>>,
        ) -> axum::response::Response {
            requests.fetch_add(1, Ordering::SeqCst);
            if slug == "old" {
                return (
                    StatusCode::MOVED_PERMANENTLY,
                    [(LOCATION, "/v1/boards/new/jobs")],
                )
                    .into_response();
            }
            if slug == "private" {
                return (
                    StatusCode::FOUND,
                    [(LOCATION, "http://169.254.169.254/latest/meta-data/")],
                )
                    .into_response();
            }
            if let Some(depth) = slug
                .strip_prefix("loop-")
                .and_then(|value| value.parse::<u8>().ok())
            {
                return (
                    StatusCode::MOVED_PERMANENTLY,
                    [(LOCATION, format!("/v1/boards/loop-{}/jobs", depth + 1))],
                )
                    .into_response();
            }
            if slug == "new" {
                return (StatusCode::OK, "{\"jobs\":[{\"id\":1}]}").into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }

        let requests = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/boards/{slug}/jobs", get(board))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            greenhouse_api: format!("http://{address}/v1/boards"),
            allow_private_initial_host: true,
            allow_private_redirect_hosts: true,
            ..ProbeBases::default()
        };

        let moved = probe_slug(Ats::Greenhouse, "old", Duration::from_secs(3), 4096, &bases)
            .await
            .unwrap();
        assert_eq!(moved, 1);
        requests.store(0, Ordering::SeqCst);
        let capped = probe_slug(
            Ats::Greenhouse,
            "loop-0",
            Duration::from_secs(3),
            4096,
            &bases,
        )
        .await;

        assert!(
            matches!(capped, Err(ProbeError::Fetch(FetchError::Http { status, .. })) if status == StatusCode::MOVED_PERMANENTLY)
        );
        assert_eq!(requests.load(Ordering::SeqCst), MAX_PROBE_REDIRECTS + 1);
        requests.store(0, Ordering::SeqCst);
        let blocked = probe_slug(
            Ats::Greenhouse,
            "private",
            Duration::from_secs(3),
            4096,
            &ProbeBases {
                allow_private_redirect_hosts: false,
                ..bases
            },
        )
        .await;
        assert!(
            matches!(blocked, Err(ProbeError::Fetch(FetchError::Http { status, .. })) if status == StatusCode::FOUND)
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn ac_211_only_suggests_an_alternate_after_owner_identity_matches() {
        use axum::{Router, extract::Path, http::StatusCode, response::IntoResponse, routing::get};
        use tokio::net::TcpListener;

        #[derive(Clone)]
        struct BoardTitle(&'static str);

        async fn greenhouse() -> impl IntoResponse {
            StatusCode::NOT_FOUND
        }
        async fn ashby_api(Path(slug): Path<String>) -> axum::response::Response {
            if slug == "acme" {
                (StatusCode::OK, "{\"jobs\":[{\"id\":1}]}").into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
        async fn lever() -> impl IntoResponse {
            StatusCode::NOT_FOUND
        }
        async fn ashby_owner(
            axum::extract::State(title): axum::extract::State<BoardTitle>,
        ) -> String {
            format!("<title>{}</title>", title.0)
        }
        async fn other_owner() -> String {
            "<title>Unrelated Inc Jobs</title>".to_owned()
        }

        async fn run(title: &'static str) -> Option<String> {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = Router::new()
                .route("/gh/{slug}/jobs", get(greenhouse))
                .route("/ashby/{slug}", get(ashby_api))
                .route("/lever/{slug}", get(lever))
                .route("/gh/{slug}", get(greenhouse))
                .route(
                    "/ashby-owner/{slug}",
                    get(ashby_owner).with_state(BoardTitle(title)),
                )
                .route("/lever-owner/{slug}", get(other_owner));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let bases = ProbeBases {
                greenhouse_api: format!("http://{address}/gh"),
                ashby_api: format!("http://{address}/ashby"),
                ashby_board: format!("http://{address}/ashby-owner"),
                lever_api: format!("http://{address}/lever"),
                lever_eu_api: format!("http://{address}/lever"),
                lever_board: format!("http://{address}/lever-owner"),
                lever_eu_board: format!("http://{address}/lever-owner"),
                allow_private_initial_host: true,
                allow_private_redirect_hosts: false,
                ..ProbeBases::default()
            };
            let suggestion = discover_alternate("Acme Corp", &bases).await;
            server.abort();
            suggestion
        }

        assert_eq!(
            run("Acme&nbsp;Corp Jobs").await.as_deref(),
            Some(" → try ashby/acme")
        );
        assert_eq!(
            run("Acme Corp Jobs").await.as_deref(),
            Some(" → try ashby/acme")
        );
        assert_eq!(
            run("Unrelated Inc Jobs").await.as_deref(),
            Some("; also found live ashby/acme owned by \"Unrelated Inc\" — owner-mismatch")
        );
    }

    #[tokio::test]
    async fn ac_212_ashby_oversized_api_uses_the_embed_posting_count() {
        use axum::{Router, extract::Path, http::StatusCode, response::IntoResponse, routing::get};
        use tokio::net::TcpListener;

        async fn too_large(Path(_slug): Path<String>) -> axum::response::Response {
            (StatusCode::OK, "x".repeat(80)).into_response()
        }
        async fn embed(Path(slug): Path<String>) -> axum::response::Response {
            if slug == "fallback-fails" {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            (
                StatusCode::OK,
                r#"<script>window.__appData = {"jobBoard":{"jobPostings":[{"id":"1"},{"id":"2"}]}};</script>"#,
            )
                .into_response()
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/api/{slug}", get(too_large))
            .route("/board/{slug}", get(embed));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            ashby_api: format!("http://{address}/api"),
            ashby_board: format!("http://{address}/board"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let count = probe_slug(
            Ats::Ashby,
            "large-board",
            Duration::from_secs(3),
            32,
            &bases,
        )
        .await;
        let failed_fallback = probe_slug(
            Ats::Ashby,
            "fallback-fails",
            Duration::from_secs(3),
            32,
            &bases,
        )
        .await;
        server.abort();

        assert_eq!(count.unwrap(), 2);
        assert!(matches!(
            failed_fallback,
            Err(ProbeError::Fetch(FetchError::TooLarge))
        ));
    }

    #[test]
    fn ac_376_ashby_embed_health_counts_rows_with_an_unpaired_surrogate_id() {
        let embed = r#"<script>window.__appData = {"jobBoard":{"jobPostings":[{"id":"bad-\ud800-id"},{"id":"good-id"}]}};</script>"#;
        assert_eq!(ashby_embed_count(embed.as_bytes()), Ok(Some(2)));
    }

    #[tokio::test]
    async fn ac_212_ashby_embed_only_source_is_read_without_redirects() {
        use axum::{Router, extract::Path, http::StatusCode, response::IntoResponse, routing::get};
        use tokio::net::TcpListener;

        async fn embed(Path(slug): Path<String>) -> axum::response::Response {
            if slug == "embedco" {
                return (
                    StatusCode::OK,
                    r#"<script>window.__appData = {"jobBoard":{"jobPostings":[]}};</script>"#,
                )
                    .into_response();
            }
            (
                StatusCode::MOVED_PERMANENTLY,
                [(axum::http::header::LOCATION, "/board/embedco")],
            )
                .into_response()
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/board/{slug}", get(embed));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            ashby_board: format!("http://{address}/board"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let empty = probe_ashby_embed("embedco", Duration::from_secs(3), 4096, &bases).await;
        let redirect = probe_ashby_embed("redirected", Duration::from_secs(3), 4096, &bases).await;
        server.abort();

        assert_eq!(empty.unwrap(), 0);
        assert!(
            matches!(redirect, Err(ProbeError::Fetch(FetchError::Http { status, .. })) if status == StatusCode::MOVED_PERMANENTLY)
        );
    }

    #[tokio::test]
    async fn sweep_keeps_input_order_with_six_concurrent_probes() {
        use axum::{
            Json, Router,
            extract::{Path, State},
            routing::get,
        };
        use serde_json::json;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        #[derive(Default)]
        struct ProbeState {
            active: AtomicUsize,
            peak: AtomicUsize,
        }

        async fn board(
            State(state): State<Arc<ProbeState>>,
            Path(slug): Path<String>,
        ) -> Json<serde_json::Value> {
            let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
            state.peak.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(if slug == "board-0" {
                50
            } else {
                5
            }))
            .await;
            state.active.fetch_sub(1, Ordering::SeqCst);
            Json(json!({"jobs":[{"id":slug}]}))
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(ProbeState::default());
        let app = Router::new()
            .route("/v1/boards/{slug}/jobs", get(board))
            .with_state(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            greenhouse_api: format!("http://{address}/v1/boards"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let entries = (0..20)
            .map(|index| PortalEntry {
                name: format!("Company {index}"),
                ats: Some(Ats::Greenhouse),
                slug: Some(format!("board-{index}")),
                provider: None,
                max_pages: None,
                posts_per_page: None,
                jobicy_config: JsonValue::Null,
                timeout: Duration::from_secs(3),
                max_bytes: 4096,
                has_max_bytes_override: false,
                ashby_embed: false,
                unsupported: None,
            })
            .collect();
        let rows = super::verify_entries(entries, bases).await.unwrap();
        server.abort();

        assert_eq!(rows.len(), 20);
        assert_eq!(
            rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            (0..20)
                .map(|index| format!("Company {index}"))
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        );
        assert!(rows.iter().all(|row| row.status == "live"));
        assert!(state.peak.load(Ordering::SeqCst) > 1);
        assert!(state.peak.load(Ordering::SeqCst) <= 6);
    }

    #[test]
    fn ac_245_cryptocurrencyjobs_provider_is_registered() {
        let value: YamlValue =
            serde_yaml_ng::from_str("name: Crypto Board\nprovider: cryptocurrencyjobs\n").unwrap();
        let entry = parse_entry(&value);
        assert_eq!(entry.unsupported, None);
        assert_eq!(entry.provider.as_deref(), Some("cryptocurrencyjobs"));
        assert_eq!(
            FeedProvider::parse("cryptocurrencyjobs").map(FeedProvider::id),
            Some("cryptocurrencyjobs")
        );
        assert_eq!(
            ProbeBases::default().cryptocurrencyjobs_feed,
            crate::cryptocurrencyjobs::FEED_URL
        );
        assert!(FeedProvider::parse("unknown-provider").is_none());
    }

    #[test]
    fn ac_397_larajobs_provider_is_registered_without_url_autodetection() {
        let explicit: YamlValue =
            serde_yaml_ng::from_str("name: Lara board\nprovider: larajobs\n").unwrap();
        let explicit = parse_entry(&explicit);
        assert_eq!(explicit.unsupported, None);
        assert_eq!(explicit.provider.as_deref(), Some("larajobs"));
        assert_eq!(
            FeedProvider::parse("larajobs").map(FeedProvider::id),
            Some("larajobs")
        );
        assert_eq!(
            ProbeBases::default().larajobs_feed,
            crate::larajobs::FEED_URL
        );

        let url_only: YamlValue =
            serde_yaml_ng::from_str("name: Lara board\ncareers_url: https://larajobs.com/\n")
                .unwrap();
        assert_eq!(parse_entry(&url_only).provider, None);
    }

    #[test]
    fn ac_398_nodesk_provider_is_registered_without_url_autodetection() {
        let explicit: YamlValue =
            serde_yaml_ng::from_str("name: NoDesk board\nprovider: nodesk\n").unwrap();
        let explicit = parse_entry(&explicit);
        assert_eq!(explicit.provider.as_deref(), Some("nodesk"));
        assert_eq!(
            FeedProvider::parse("nodesk").map(FeedProvider::id),
            Some("nodesk")
        );
        assert_eq!(ProbeBases::default().nodesk_feed, crate::nodesk::FEED_URL);

        let url_only: YamlValue = serde_yaml_ng::from_str(
            "name: NoDesk board\ncareers_url: https://nodesk.co/remote-jobs/\n",
        )
        .unwrap();
        assert_eq!(parse_entry(&url_only).provider, None);
    }

    #[tokio::test]
    async fn ac_398_nodesk_probe_uses_normalized_rows() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::{net::SocketAddr, sync::Mutex};
        use tokio::net::TcpListener;

        async fn fixture(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response {
            requests.lock().unwrap().push(uri.path().to_owned());
            match uri.path() {
                "/failure" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "/redirect" => (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/live")],
                )
                    .into_response(),
                "/empty" => Body::from(
                    "<rss><channel><item><title>Untitled</title></item></channel></rss>",
                )
                .into_response(),
                _ => Body::from(
                    r#"<rss><channel>
                    <item><title>Engineer &amp;amp; Designer at Acme</title><link>https://nodesk.co/job/1</link></item>
                    <item><title>Unsafe at Example</title><link>https://evil.example/job/2</link></item>
                    <item><title>Missing URL</title></item>
                    </channel></rss>"#,
                )
                .into_response(),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(fixture))
            .with_state(Arc::clone(&requests));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let entry = |name| {
            let value: YamlValue =
                serde_yaml_ng::from_str(&format!("name: {name}\nprovider: nodesk\n")).unwrap();
            parse_entry(&value)
        };
        let live_bases = ProbeBases {
            nodesk_feed: format!("http://{address}/live"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let live = check_entry(entry("NoDesk board"), &live_bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "nodesk (1 live)");

        let empty_bases = ProbeBases {
            nodesk_feed: format!("http://{address}/empty"),
            ..live_bases.clone()
        };
        let empty = check_entry(entry("NoDesk board"), &empty_bases).await;
        assert_eq!(empty.status, "empty");

        let failure_bases = ProbeBases {
            nodesk_feed: format!("http://{address}/failure"),
            ..live_bases.clone()
        };
        let failure = check_entry(entry("NoDesk board"), &failure_bases).await;
        assert_eq!(failure.status, "broken");

        let redirect_bases = ProbeBases {
            nodesk_feed: format!("http://{address}/redirect"),
            ..live_bases
        };
        let redirect = check_entry(entry("NoDesk board"), &redirect_bases).await;
        assert_eq!(redirect.status, "broken");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/live", "/empty", "/failure", "/redirect"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_397_larajobs_probe_uses_normalized_rows() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::{net::SocketAddr, sync::Mutex};
        use tokio::net::TcpListener;

        async fn fixture(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response {
            requests.lock().unwrap().push(uri.path().to_owned());
            match uri.path() {
                "/failure" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "/redirect" => (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/live")],
                )
                    .into_response(),
                "/empty" => Body::from("<rss><channel><item><title>Untitled</title></item></channel></rss>")
                    .into_response(),
                _ => Body::from(
                    r#"<rss><channel>
                    <item><title>Engineer &amp; Designer</title><link>https://larajobs.com/job/1</link><job:company>Acme</job:company></item>
                    <item><title>Unsafe</title><link>https://evil.example/job/2</link></item>
                    <item><title>Missing URL</title></item>
                    </channel></rss>"#,
                )
                .into_response(),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(fixture))
            .with_state(Arc::clone(&requests));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let entry = |name| {
            let value: YamlValue =
                serde_yaml_ng::from_str(&format!("name: {name}\nprovider: larajobs\n")).unwrap();
            parse_entry(&value)
        };
        let live_bases = ProbeBases {
            larajobs_feed: format!("http://{address}/live"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let live = check_entry(entry("Lara board"), &live_bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "larajobs (1 live)");

        let empty_bases = ProbeBases {
            larajobs_feed: format!("http://{address}/empty"),
            ..live_bases.clone()
        };
        let empty = check_entry(entry("Lara board"), &empty_bases).await;
        assert_eq!(empty.status, "empty");

        let failure_bases = ProbeBases {
            larajobs_feed: format!("http://{address}/failure"),
            ..live_bases.clone()
        };
        let failure = check_entry(entry("Lara board"), &failure_bases).await;
        assert_eq!(failure.status, "broken");

        let redirect_bases = ProbeBases {
            larajobs_feed: format!("http://{address}/redirect"),
            ..live_bases
        };
        let redirect = check_entry(entry("Lara board"), &redirect_bases).await;
        assert_eq!(redirect.status, "broken");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/live", "/empty", "/failure", "/redirect"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_247_zoho_recruit_provider_is_registered_and_detected() {
        let explicit: YamlValue = serde_yaml_ng::from_str(
            "name: Zoho Board\nprovider: zoho-recruit\ncareers_url: https://exampleco.zohorecruit.com/jobs/Custom\ntimeout_ms: 2500\nmax_response_mb: 1\n",
        )
        .unwrap();
        let explicit = parse_entry(&explicit);
        assert_eq!(explicit.unsupported, None);
        assert_eq!(explicit.provider.as_deref(), Some("zoho-recruit"));
        assert_eq!(explicit.timeout, Duration::from_millis(2500));
        assert_eq!(explicit.max_bytes, 1024 * 1024);
        assert_eq!(
            FeedProvider::parse("zoho-recruit").map(FeedProvider::id),
            Some("zoho-recruit")
        );

        let detected: YamlValue = serde_yaml_ng::from_str(
            "name: Zoho Board\ncareers_url: https://exampleco.zohorecruit.eu/jobs/Emplois\n",
        )
        .unwrap();
        let detected = parse_entry(&detected);
        assert_eq!(detected.unsupported, None);
        assert_eq!(detected.provider.as_deref(), Some("zoho-recruit"));
        assert_eq!(
            detected.slug.as_deref(),
            Some("https://exampleco.zohorecruit.eu/jobs/Emplois")
        );

        for region in ["com", "ca", "eu", "in", "com.au", "jp", "sa", "com.cn"] {
            let raw = format!("https://exampleco.zohorecruit.{region}/jobs/Custom");
            assert_eq!(
                detected_feed_provider(&raw).as_deref(),
                Some("zoho-recruit"),
                "{raw}"
            );
        }
        assert_eq!(
            detected_feed_provider("https://exampleco.zohorecruit.com.evil.test/jobs/Careers"),
            None
        );
        assert_eq!(
            crate::zoho_recruit::board_url(&json!({
                "careers_url": "https://exampleco.zohorecruit.eu:8443/jobs/Emplois/1"
            }))
            .unwrap(),
            "https://exampleco.zohorecruit.eu/jobs/Careers"
        );

        let invalid: YamlValue = serde_yaml_ng::from_str(
            "name: Bad Zoho\nprovider: zoho-recruit\ncareers_url: https://exampleco.zohorecruit.com.evil.test/jobs/Careers\n",
        )
        .unwrap();
        let invalid = check_entry(parse_entry(&invalid), &ProbeBases::default()).await;
        assert_eq!(invalid.status, "broken");
        assert!(
            invalid
                .detail
                .contains("needs an https://<tenant>.zohorecruit")
        );
        assert!(FeedProvider::parse("unknown-provider").is_none());
    }

    #[tokio::test]
    async fn ac_247_zoho_recruit_probe_counts_normalized_items_and_classifies_empty_or_broken() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        #[derive(Clone)]
        struct MockState {
            requests: Arc<Mutex<Vec<String>>>,
            retries: Arc<AtomicUsize>,
        }

        async fn response(State(state): State<MockState>, uri: Uri) -> Response<Body> {
            state.requests.lock().unwrap().push(uri.path().to_owned());
            match uri.path() {
                "/retry" if state.retries.fetch_add(1, Ordering::SeqCst) < 2 => {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                "/empty" => include_str!(
                    "../../career-ops-1.41.0/tests/fixtures/zoho-recruit-list-empty.html"
                )
                .into_response(),
                "/missing" => include_str!(
                    "../../career-ops-1.41.0/tests/fixtures/zoho-recruit-page-missing.html"
                )
                .into_response(),
                _ => include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-list.html")
                    .into_response(),
            }
        }

        let state = MockState {
            requests: Arc::new(Mutex::new(Vec::new())),
            retries: Arc::new(AtomicUsize::new(0)),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(response))
            .with_state(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}{path}");

        let live = probe_zoho_recruit_page(
            &url("/retry"),
            "ExampleCo",
            Duration::from_secs(3),
            1024 * 1024,
            &bases,
        )
        .await
        .unwrap();
        assert_eq!(live.count, 3);
        assert_eq!(
            feed_result_row("Zoho Board".to_owned(), FeedProvider::ZohoRecruit, live).status,
            "live"
        );
        assert_eq!(
            state.requests.lock().unwrap().as_slice(),
            ["/retry", "/retry", "/retry"]
        );

        state.requests.lock().unwrap().clear();
        let empty = probe_zoho_recruit_page(
            &url("/empty"),
            "ExampleCo",
            Duration::from_secs(3),
            1024 * 1024,
            &bases,
        )
        .await
        .unwrap();
        assert_eq!(empty.count, 0);
        assert_eq!(
            feed_result_row("Zoho Board".to_owned(), FeedProvider::ZohoRecruit, empty).status,
            "empty"
        );

        let broken = probe_zoho_recruit_page(
            &url("/missing"),
            "ExampleCo",
            Duration::from_secs(3),
            1024 * 1024,
            &bases,
        )
        .await
        .unwrap_err();
        assert!(
            provider_failure_detail(FeedProvider::ZohoRecruit, &broken, 1024 * 1024)
                .contains("Page does not exist")
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_247_zoho_recruit_probe_refuses_redirects_and_caps_response() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri, header},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn response(
            State(requests): State<Arc<Mutex<Vec<String>>>>,
            uri: Uri,
        ) -> Response<Body> {
            requests.lock().unwrap().push(uri.path().to_owned());
            match uri.path() {
                "/redirect" => (StatusCode::FOUND, [(header::LOCATION, "/target")]).into_response(),
                "/target" => {
                    include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-list.html")
                        .into_response()
                }
                _ => "x".repeat(128).into_response(),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(response))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = |path: &str| format!("http://{address}{path}");

        let redirect = probe_zoho_recruit_page(
            &url("/redirect"),
            "ExampleCo",
            Duration::from_secs(3),
            1024,
            &bases,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            redirect,
            ProbeError::Fetch(FetchError::Http { status, .. }) if status == StatusCode::FOUND
        ));
        assert_eq!(requests.lock().unwrap().as_slice(), ["/redirect"]);

        requests.lock().unwrap().clear();
        let too_large = probe_zoho_recruit_page(
            &url("/large"),
            "ExampleCo",
            Duration::from_secs(3),
            32,
            &bases,
        )
        .await
        .unwrap_err();
        assert!(matches!(too_large, ProbeError::Fetch(FetchError::TooLarge)));
        assert_eq!(requests.lock().unwrap().as_slice(), ["/large"]);
        server.abort();
    }

    #[tokio::test]
    async fn ac_245_cryptocurrencyjobs_probe_counts_normalized_items() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.path().to_owned());
            match uri.path() {
                "/failure" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "/empty" => (StatusCode::OK, "<feed is malformed").into_response(),
                _ => (
                    StatusCode::OK,
                    "<rss><channel><item><title>Rust Engineer at Example</title><link>https://cryptocurrencyjobs.co/jobs/1</link></item><item><title>Missing URL</title></item></channel></rss>",
                )
                    .into_response(),
            }
        }

        fn entry() -> PortalEntry {
            PortalEntry {
                name: "Crypto Board".to_owned(),
                ats: None,
                slug: None,
                provider: Some("cryptocurrencyjobs".to_owned()),
                max_pages: None,
                posts_per_page: None,
                jobicy_config: JsonValue::Null,
                timeout: Duration::from_secs(3),
                max_bytes: 1024,
                has_max_bytes_override: false,
                ashby_embed: false,
                unsupported: None,
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            cryptocurrencyjobs_feed: format!("http://{address}/live"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };

        let live = check_entry(entry(), &bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "cryptocurrencyjobs (1 live)");

        let empty = check_entry(
            entry(),
            &ProbeBases {
                cryptocurrencyjobs_feed: format!("http://{address}/empty"),
                allow_private_initial_host: true,
                ..ProbeBases::default()
            },
        )
        .await;
        assert_eq!(empty.status, "empty");
        assert_eq!(empty.detail, "cryptocurrencyjobs (live but empty)");

        let failed = check_entry(
            entry(),
            &ProbeBases {
                cryptocurrencyjobs_feed: format!("http://{address}/failure"),
                allow_private_initial_host: true,
                ..ProbeBases::default()
            },
        )
        .await;
        assert_eq!(failed.status, "broken");
        assert!(failed.detail.contains("server error"));
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/live", "/empty", "/failure"]
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_245_cryptocurrencyjobs_probe_follows_checked_redirects_and_caps_body() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.path().to_owned());
            match uri.path() {
                "/redirect" => (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/rss")],
                )
                    .into_response(),
                "/private-redirect" => (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "http://127.0.0.1:9/private")],
                )
                    .into_response(),
                "/rss" => (
                    StatusCode::OK,
                    "<item><title>Engineer</title><guid>https://cryptocurrencyjobs.co/jobs/1</guid></item>",
                )
                    .into_response(),
                "/large" => (StatusCode::OK, "x".repeat(256)).into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        fn entry(max_bytes: usize) -> PortalEntry {
            PortalEntry {
                name: "Crypto Board".to_owned(),
                ats: None,
                slug: None,
                provider: Some("cryptocurrencyjobs".to_owned()),
                max_pages: None,
                posts_per_page: None,
                jobicy_config: JsonValue::Null,
                timeout: Duration::from_secs(3),
                max_bytes,
                has_max_bytes_override: true,
                ashby_embed: false,
                unsupported: None,
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let redirect_bases = ProbeBases {
            cryptocurrencyjobs_feed: format!("http://{address}/redirect"),
            allow_private_initial_host: true,
            allow_private_redirect_hosts: true,
            ..ProbeBases::default()
        };

        let redirected = check_entry(entry(1024), &redirect_bases).await;
        assert_eq!(redirected.status, "live");
        assert_eq!(redirected.detail, "cryptocurrencyjobs (1 live)");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/redirect", "/rss"]);

        requests.lock().unwrap().clear();
        let private_redirect = check_entry(
            entry(1024),
            &ProbeBases {
                cryptocurrencyjobs_feed: format!("http://{address}/private-redirect"),
                allow_private_initial_host: true,
                ..ProbeBases::default()
            },
        )
        .await;
        assert_eq!(private_redirect.status, "broken");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/private-redirect"]);

        requests.lock().unwrap().clear();
        let large = check_entry(
            entry(32),
            &ProbeBases {
                cryptocurrencyjobs_feed: format!("http://{address}/large"),
                allow_private_initial_host: true,
                ..ProbeBases::default()
            },
        )
        .await;
        assert_eq!(large.status, "broken");
        assert!(large.detail.contains("maxBytes (32)"));
        assert_eq!(requests.lock().unwrap().as_slice(), ["/large"]);
        server.abort();
    }

    #[tokio::test]
    async fn ac_213_public_feed_probes_classify_live_empty_and_bad_shapes() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            if uri.path() == "/failure" {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if uri.path() == "/redirect" {
                return (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/remotive")],
                )
                    .into_response();
            }
            if uri.path().starts_with("/v1/boards/") {
                return axum::Json(json!({"jobs":[{"id":1}]})).into_response();
            }
            let empty = uri.query().is_some_and(|query| query.contains("empty=1"));
            let value = match uri.path() {
                "/arbeitnow" => json!({"data": if empty { vec![] } else { vec![
                    json!({"title":"Engineer","url":"https://www.arbeitnow.com/job/1"}),
                    json!({"title":"   ","url":"https://www.arbeitnow.com/job/2"}),
                    json!({"title":"Untrusted","url":"https://jobs.example/job/3"})
                ]}}),
                "/4dayweek" => json!({"has_more":false,"data": if empty { vec![] } else { vec![
                    json!({"title":"Engineer","slug":"role-1"}),
                    json!({"title":"Expired","slug":"role-2","is_expired":true}),
                    json!({"title":"Unsafe","slug":"../role"})
                ]}}),
                "/himalayas" => json!({"jobs": if empty { vec![] } else { vec![
                    json!({"title":"Engineer","applicationLink":"https://jobs.himalayas.app/jobs/1"}),
                    json!({"title":"Untrusted","guid":"https://jobs.example/jobs/2"})
                ]}}),
                "/himalayas-bad-cursor" => {
                    json!({"jobs": [], "nextCursor": {"url":"https://example.com"}})
                }
                "/remotive" => json!({"jobs": if empty { vec![] } else { vec![
                    json!({"title":"Engineer","url":"https://example.com/jobs/1"}),
                    json!({"title":"No URL","url":"javascript:bad"}),
                    json!({"title":"   ","url":"https://example.com/jobs/3"})
                ]}}),
                "/remoteok" => json!(if empty {
                    vec![]
                } else {
                    vec![
                        json!({"last_updated":1,"legal":"metadata"}),
                        json!({"position":"Engineer","url":"http://example.com/jobs/1"}),
                        json!({"position":"No URL","url":"mailto:jobs@example.com"}),
                    ]
                }),
                "/malformed" => json!({"jobs": []}),
                _ => return StatusCode::NOT_FOUND.into_response(),
            };
            axum::Json(value).into_response()
        }

        fn entry(provider: &str) -> PortalEntry {
            let source = format!("name: Feed Co\nprovider: {provider}\n");
            let value: YamlValue = serde_yaml_ng::from_str(&source).unwrap();
            parse_entry(&value)
        }

        let padded_provider: YamlValue =
            serde_yaml_ng::from_str("name: Feed Co\nprovider: ' remotive '\n").unwrap();
        assert!(parse_entry(&padded_provider).unsupported.is_some());
        let truthy_non_string_provider: YamlValue = serde_yaml_ng::from_str(
            "name: Feed Co\nprovider: true\napi: https://boards-api.greenhouse.io/v1/boards/feed-co/jobs\n",
        )
        .unwrap();
        assert!(
            parse_entry(&truthy_non_string_provider)
                .unsupported
                .is_some()
        );

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            arbeitnow_feed: format!("http://{address}/arbeitnow"),
            fourdayweek_feed: format!("http://{address}/4dayweek"),
            himalayas_feed: format!("http://{address}/himalayas?limit=20"),
            remotive_feed: format!("http://{address}/remotive"),
            remoteok_feed: format!("http://{address}/remoteok"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };

        for provider in ["arbeitnow", "4dayweek", "himalayas", "remotive", "remoteok"] {
            let row = check_entry(entry(provider), &bases).await;
            assert_eq!(row.status, "live", "{provider}: {}", row.detail);
            assert_eq!(row.detail, format!("{provider} (1 live)"));
        }

        requests.lock().unwrap().clear();
        let direct_with_feed_provider: YamlValue = serde_yaml_ng::from_str(
            "name: Feed Co\nprovider: remotive\napi: https://boards-api.greenhouse.io/v1/boards/feed-co/jobs\n",
        )
        .unwrap();
        let direct_bases = ProbeBases {
            greenhouse_api: format!("http://{address}/v1/boards"),
            allow_private_initial_host: true,
            ..bases.clone()
        };
        let direct = check_entry(parse_entry(&direct_with_feed_provider), &direct_bases).await;
        assert_eq!(direct.detail, "greenhouse/feed-co (1 live)");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/v1/boards/feed-co/jobs"]
        );

        requests.lock().unwrap().clear();
        let ashby_embed_with_feed_provider: YamlValue = serde_yaml_ng::from_str(
            "name: Feed Co\nprovider: remotive\ncareers_url: https://jobs.ashbyhq.com/feed-co\nashby:\n  embed: true\n",
        )
        .unwrap();
        let embed = check_entry(parse_entry(&ashby_embed_with_feed_provider), &bases).await;
        assert_eq!(embed.detail, "remotive (1 live)");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/remotive"]);

        let empty_bases = ProbeBases {
            remotive_feed: format!("http://{address}/remotive?empty=1"),
            ..bases.clone()
        };
        let empty = check_entry(entry("remotive"), &empty_bases).await;
        assert_eq!(empty.status, "empty");
        assert_eq!(empty.detail, "remotive (live but empty)");

        let bad_cursor_bases = ProbeBases {
            himalayas_feed: format!("http://{address}/himalayas-bad-cursor?limit=20"),
            ..bases.clone()
        };
        let bad_cursor = check_entry(entry("himalayas"), &bad_cursor_bases).await;
        assert_eq!(bad_cursor.status, "broken");
        assert_eq!(
            bad_cursor.detail,
            "himalayas (unresolved) — unexpected response shape"
        );

        let malformed_bases = ProbeBases {
            remoteok_feed: format!("http://{address}/malformed"),
            ..bases.clone()
        };
        let malformed = check_entry(entry("remoteok"), &malformed_bases).await;
        assert_eq!(malformed.status, "broken");
        assert_eq!(
            malformed.detail,
            "remoteok (unresolved) — unexpected response shape"
        );

        let failure_bases = ProbeBases {
            remotive_feed: format!("http://{address}/failure"),
            ..bases.clone()
        };
        let failure = check_entry(entry("remotive"), &failure_bases).await;
        assert_eq!(failure.status, "broken");
        assert!(
            failure
                .detail
                .starts_with("remotive (server error) — HTTP 503")
        );

        let redirect_bases = ProbeBases {
            remotive_feed: format!("http://{address}/redirect"),
            ..bases.clone()
        };
        let redirect = check_entry(entry("remotive"), &redirect_bases).await;
        assert_eq!(redirect.status, "broken");
        assert_eq!(
            redirect.detail,
            "remotive (unresolved) — HTTP 307 Temporary Redirect"
        );
        assert_eq!(requests.lock().unwrap().last().unwrap(), "/redirect");
        server.abort();
    }

    #[tokio::test]
    async fn ac_295_workingnomads_probe_uses_scanner_normalization() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            match uri.path() {
                "/redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/feed")],
                )
                    .into_response(),
                "/private-redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "http://127.0.0.1:9/feed")],
                )
                    .into_response(),
                "/failure" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "/malformed-json" => Response::new(Body::from("{")),
                "/object" => axum::Json(json!({"jobs":[]})).into_response(),
                "/empty" => axum::Json(json!([])).into_response(),
                "/feed" => axum::Json(json!([
                    {
                        "title":"  Engineer  ",
                        "url":" https://www.workingnomads.com/jobs/1 ",
                        "company_name":"Acme"
                    },
                    {
                        "title":"   ",
                        "url":"https://www.workingnomads.com/jobs/2"
                    },
                    {
                        "title":"Relative URL",
                        "url":"/jobs/3"
                    }
                ]))
                .into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            workingnomads_feed: format!("http://{address}/feed"),
            allow_private_initial_host: true,
            allow_private_redirect_hosts: true,
            ..ProbeBases::default()
        };
        let value: YamlValue =
            serde_yaml_ng::from_str("name: Working Nomads\nprovider: workingnomads\n").unwrap();
        let entry = parse_entry(&value);

        let live = check_entry(entry.clone(), &bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "workingnomads (1 live)");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/feed"]);

        requests.lock().unwrap().clear();
        let empty_bases = ProbeBases {
            workingnomads_feed: format!("http://{address}/empty"),
            ..bases.clone()
        };
        let empty = check_entry(entry.clone(), &empty_bases).await;
        assert_eq!(empty.status, "empty");
        assert_eq!(empty.detail, "workingnomads (live but empty)");

        for path in ["/malformed-json", "/object"] {
            let malformed_bases = ProbeBases {
                workingnomads_feed: format!("http://{address}{path}"),
                ..bases.clone()
            };
            let malformed = check_entry(entry.clone(), &malformed_bases).await;
            assert_eq!(malformed.status, "broken", "{path}: {}", malformed.detail);
            assert_eq!(
                malformed.detail,
                "workingnomads (unresolved) — unexpected response shape"
            );
        }

        requests.lock().unwrap().clear();
        let redirect_bases = ProbeBases {
            workingnomads_feed: format!("http://{address}/redirect"),
            ..bases.clone()
        };
        let redirected = check_entry(entry.clone(), &redirect_bases).await;
        assert_eq!(redirected.status, "live");
        assert_eq!(redirected.detail, "workingnomads (1 live)");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/redirect", "/feed"]);

        let private_redirect_bases = ProbeBases {
            workingnomads_feed: format!("http://{address}/private-redirect"),
            allow_private_redirect_hosts: false,
            ..bases.clone()
        };
        let private_redirect = check_entry(entry.clone(), &private_redirect_bases).await;
        assert_eq!(private_redirect.status, "broken");
        assert!(
            private_redirect
                .detail
                .contains("HTTP 307 Temporary Redirect")
        );

        let failure_bases = ProbeBases {
            workingnomads_feed: format!("http://{address}/failure"),
            ..bases
        };
        let failure = check_entry(entry, &failure_bases).await;
        assert_eq!(failure.status, "broken");
        assert!(
            failure
                .detail
                .starts_with("workingnomads (server error) — HTTP 503")
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_296_weworkremotely_health_counts_normalized_rss_jobs() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            match uri.path() {
                "/redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/feed")],
                )
                    .into_response(),
                "/private-redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "http://127.0.0.1:9/feed")],
                )
                    .into_response(),
                "/failure" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "/malformed" => Response::new(Body::from(
                    "<rss><channel><item><title>Acme: Incomplete item</title>",
                )),
                "/empty" => Response::new(Body::from("<rss><channel></channel></rss>")),
                "/feed" => Response::new(Body::from(
                    r#"<?xml version="1.0"?><rss><channel>
                    <item><title><![CDATA[Acme &amp; Co: Staff Engineer]]></title><link>https://weworkremotely.com/remote-jobs/acme-engineer</link></item>
                    <item><title>Untrusted URL</title><link>https://example.test/jobs/2</link></item>
                    <item><title>Relative URL</title><link>/remote-jobs/3</link></item>
                    <item><title></title><link>https://weworkremotely.com/remote-jobs/4</link></item>
                    <item><title>Missing URL</title></item>
                    </channel></rss>"#,
                )),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            weworkremotely_feed: format!("http://{address}/feed"),
            allow_private_initial_host: true,
            allow_private_redirect_hosts: true,
            ..ProbeBases::default()
        };
        let value: YamlValue =
            serde_yaml_ng::from_str("name: We Work Remotely\nprovider: weworkremotely\n").unwrap();
        let entry = parse_entry(&value);

        let live = check_entry(entry.clone(), &bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "weworkremotely (1 live)");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/feed"]);

        for path in ["/empty", "/malformed"] {
            let empty_bases = ProbeBases {
                weworkremotely_feed: format!("http://{address}{path}"),
                ..bases.clone()
            };
            let empty = check_entry(entry.clone(), &empty_bases).await;
            assert_eq!(empty.status, "empty", "{path}: {}", empty.detail);
            assert_eq!(empty.detail, "weworkremotely (live but empty)");
        }

        requests.lock().unwrap().clear();
        let redirect_bases = ProbeBases {
            weworkremotely_feed: format!("http://{address}/redirect"),
            ..bases.clone()
        };
        let redirected = check_entry(entry.clone(), &redirect_bases).await;
        assert_eq!(redirected.status, "live");
        assert_eq!(redirected.detail, "weworkremotely (1 live)");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/redirect", "/feed"]);

        let private_redirect_bases = ProbeBases {
            weworkremotely_feed: format!("http://{address}/private-redirect"),
            allow_private_redirect_hosts: false,
            ..bases.clone()
        };
        let private_redirect = check_entry(entry.clone(), &private_redirect_bases).await;
        assert_eq!(private_redirect.status, "broken");
        assert!(
            private_redirect
                .detail
                .contains("HTTP 307 Temporary Redirect")
        );

        let failure_bases = ProbeBases {
            weworkremotely_feed: format!("http://{address}/failure"),
            ..bases
        };
        let failure = check_entry(entry, &failure_bases).await;
        assert_eq!(failure.status, "broken");
        assert!(
            failure
                .detail
                .starts_with("weworkremotely (server error) — HTTP 503")
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_297_jobspresso_health_counts_scanner_normalized_rss_jobs() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            match uri.path() {
                "/redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/feed?posts_per_page=50")],
                )
                    .into_response(),
                "/private-redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "http://127.0.0.1:9/feed")],
                )
                    .into_response(),
                "/failure" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "/malformed" => Response::new(Body::from("<html>not an RSS feed</html>")),
                "/empty" => Response::new(Body::from("<rss><channel></channel></rss>")),
                "/feed" => Response::new(Body::from(
                    r#"<?xml version="1.0"?><rss><channel>
                    <item><title>Senior Engineer</title><link>https://jobspresso.co/job/acme/engineer</link><job_listing:company><![CDATA[Acme]]></job_listing:company><job_listing:location>Remote</job_listing:location><description>Excerpt only</description><content:encoded><![CDATA[<p>Build with Rust.</p>]]></content:encoded></item>
                    <item><title>Untrusted</title><link>https://example.test/jobs/2</link></item>
                    <item><title></title><link>https://jobspresso.co/jobs/3</link></item>
                    </channel></rss>"#,
                )),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            jobspresso_feed: format!("http://{address}/feed"),
            allow_private_initial_host: true,
            allow_private_redirect_hosts: true,
            ..ProbeBases::default()
        };
        let value: YamlValue = serde_yaml_ng::from_str(
            "name: Jobspresso Board\nprovider: jobspresso\nposts_per_page: 50\n",
        )
        .unwrap();
        let entry = parse_entry(&value);

        let live = check_entry(entry.clone(), &bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "jobspresso (1 live)");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/feed?posts_per_page=50"]
        );

        for path in ["/empty", "/malformed"] {
            let empty_bases = ProbeBases {
                jobspresso_feed: format!("http://{address}{path}"),
                ..bases.clone()
            };
            let empty = check_entry(entry.clone(), &empty_bases).await;
            assert_eq!(empty.status, "empty", "{path}: {}", empty.detail);
            assert_eq!(empty.detail, "jobspresso (live but empty)");
        }

        requests.lock().unwrap().clear();
        let redirect_bases = ProbeBases {
            jobspresso_feed: format!("http://{address}/redirect"),
            ..bases.clone()
        };
        let redirected = check_entry(entry.clone(), &redirect_bases).await;
        assert_eq!(redirected.status, "live");
        assert_eq!(redirected.detail, "jobspresso (1 live)");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/redirect?posts_per_page=50", "/feed?posts_per_page=50"]
        );

        let private_redirect_bases = ProbeBases {
            jobspresso_feed: format!("http://{address}/private-redirect"),
            allow_private_redirect_hosts: false,
            ..bases.clone()
        };
        let private_redirect = check_entry(entry.clone(), &private_redirect_bases).await;
        assert_eq!(private_redirect.status, "broken");
        assert!(
            private_redirect
                .detail
                .contains("HTTP 307 Temporary Redirect")
        );

        let failure_bases = ProbeBases {
            jobspresso_feed: format!("http://{address}/failure"),
            ..bases
        };
        let failure = check_entry(entry, &failure_bases).await;
        assert_eq!(failure.status, "broken");
        assert!(
            failure
                .detail
                .starts_with("jobspresso (server error) — HTTP 503")
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_298_wp_job_manager_health_uses_scanner_normalization() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        fn item(title: &str, host: &str, path: &str) -> String {
            format!(
                "<item><title>{title}</title><link>https://{host}/job/{path}</link><job_listing:company>Acme</job_listing:company><job_listing:location>Remote</job_listing:location><content:encoded><![CDATA[<p>Full description</p>]]></content:encoded></item>"
            )
        }
        fn feed(items: &[String]) -> String {
            format!("<rss><channel>{}</channel></rss>", items.join(""))
        }

        async fn handler(
            State(requests): State<Arc<Mutex<Vec<String>>>>,
            uri: Uri,
        ) -> Response<Body> {
            requests.lock().unwrap().push(format!(
                "{}?{}",
                uri.path(),
                uri.query().unwrap_or_default()
            ));
            match uri.path() {
                "/redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(
                        axum::http::header::LOCATION,
                        "/feed?feed=job_feed&posts_per_page=100",
                    )],
                )
                    .into_response(),
                "/private-redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "http://127.0.0.1:9/feed")],
                )
                    .into_response(),
                "/malformed" => Response::new(Body::from("<html>not an RSS feed</html>")),
                "/empty" => Response::new(Body::from("<rss><channel></channel></rss>")),
                "/oversized" => Response::new(Body::from("response is too large")),
                "/full" => {
                    let page = uri
                        .query()
                        .and_then(|query| {
                            query
                                .split('&')
                                .find_map(|part| part.strip_prefix("paged=")?.parse::<usize>().ok())
                        })
                        .unwrap_or(1);
                    let rows = (0..100)
                        .map(|index| {
                            item(
                                &format!("Engineer {page}-{index}"),
                                "jobs.example.com",
                                &format!("{page}-{index}"),
                            )
                        })
                        .collect::<Vec<_>>();
                    Response::new(Body::from(feed(&rows)))
                }
                _ => {
                    let body = feed(&[
                        item("Senior Engineer", "www.jobs.example.com", "1"),
                        item("Untrusted", "evil.example", "2"),
                        item("", "jobs.example.com", "3"),
                    ]);
                    Response::new(Body::from(body))
                }
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(handler))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let value: YamlValue = serde_yaml_ng::from_str(
            "name: WP Board\nprovider: wp-job-manager\ncareers_url: https://jobs.example.com/careers/?campaign=1\ntimeout_ms: 1000\nmax_response_mb: 1\n",
        )
        .unwrap();
        let entry = parse_entry(&value);
        assert_eq!(entry.provider.as_deref(), Some("wp-job-manager"));
        assert_eq!(
            entry.slug.as_deref(),
            Some("https://jobs.example.com/careers/?campaign=1")
        );

        let bases = ProbeBases {
            wp_job_manager_feed_base: Some(format!("http://{address}/feed")),
            allow_private_initial_host: true,
            allow_private_redirect_hosts: true,
            ..ProbeBases::default()
        };
        let live = check_entry(entry.clone(), &bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "wp-job-manager (1 live)");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/feed?feed=job_feed&posts_per_page=100"]
        );

        for path in ["/empty", "/malformed"] {
            let path_bases = ProbeBases {
                wp_job_manager_feed_base: Some(format!("http://{address}{path}")),
                ..bases.clone()
            };
            let row = check_entry(entry.clone(), &path_bases).await;
            if path == "/empty" {
                assert_eq!(row.status, "empty");
                assert_eq!(row.detail, "wp-job-manager (live but empty)");
            } else {
                assert_eq!(row.status, "broken");
                assert!(row.detail.contains("expected an RSS job_feed"));
            }
        }

        requests.lock().unwrap().clear();
        let redirect_bases = ProbeBases {
            wp_job_manager_feed_base: Some(format!("http://{address}/redirect")),
            ..bases.clone()
        };
        let redirected = check_entry(entry.clone(), &redirect_bases).await;
        assert_eq!(redirected.status, "live", "{}", redirected.detail);
        assert_eq!(redirected.detail, "wp-job-manager (1 live)");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            [
                "/redirect?feed=job_feed&posts_per_page=100",
                "/feed?feed=job_feed&posts_per_page=100",
            ]
        );

        let private_redirect_bases = ProbeBases {
            wp_job_manager_feed_base: Some(format!("http://{address}/private-redirect")),
            allow_private_redirect_hosts: false,
            ..bases.clone()
        };
        let private_redirect = check_entry(entry.clone(), &private_redirect_bases).await;
        assert_eq!(private_redirect.status, "broken");
        assert!(
            private_redirect
                .detail
                .contains("HTTP 307 Temporary Redirect")
        );

        let oversized_bases = ProbeBases {
            wp_job_manager_feed_base: Some(format!("http://{address}/oversized")),
            ..bases.clone()
        };
        let mut tiny_entry = entry.clone();
        tiny_entry.max_bytes = 1;
        let oversized = check_entry(tiny_entry, &oversized_bases).await;
        assert_eq!(oversized.status, "broken");
        assert!(oversized.detail.contains("exceeded maxBytes (1)"));

        requests.lock().unwrap().clear();
        let paged_bases = ProbeBases {
            wp_job_manager_feed_base: Some(format!("http://{address}/full")),
            ..bases
        };
        let paged_value: YamlValue = serde_yaml_ng::from_str(
            "name: WP Board\nprovider: wp-job-manager\ncareers_url: https://jobs.example.com/\nmax_pages: 20\n",
        )
        .unwrap();
        let paged = check_entry(parse_entry(&paged_value), &paged_bases).await;
        assert_eq!(paged.status, "live");
        assert_eq!(paged.detail, "wp-job-manager (first page live)");
        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert!(calls.iter().any(|call| call.contains("paged=4")));
        server.abort();
    }

    #[tokio::test]
    async fn ac_214_paginated_public_feed_probes_stop_at_the_four_request_budget() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use std::{
            sync::{Arc, Mutex},
            time::Duration,
        };
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            let page = uri
                .query()
                .and_then(|query| query.split('&').find_map(|part| part.strip_prefix("page=")))
                .and_then(|page| page.parse::<usize>().ok())
                .unwrap_or_default();
            let is_arbeitnow = matches!(uri.path(), "/arbeitnow" | "/arbeitnow-short");
            let count = if is_arbeitnow {
                if uri.path() == "/arbeitnow-short" && page > 1 {
                    99
                } else {
                    100
                }
            } else {
                25
            };
            let data = (0..count)
                .map(|index| {
                    if is_arbeitnow {
                        json!({"title":"Engineer","url":format!("https://www.arbeitnow.com/job/{page}-{index}")})
                    } else {
                        json!({"title":"Engineer","slug":format!("role-{page}-{index}")})
                    }
                })
                .collect::<Vec<_>>();
            let value = if is_arbeitnow {
                json!({"data":data,"links":{"next":"/next"}})
            } else if uri.path() == "/4dayweek-end" {
                json!({"data":data,"has_more":false})
            } else {
                json!({"data":data,"has_more":true})
            };
            (StatusCode::OK, axum::Json(value)).into_response()
        }

        fn entry(provider: &str, max_pages: usize) -> PortalEntry {
            PortalEntry {
                name: "Feed Co".to_owned(),
                ats: None,
                slug: None,
                provider: Some(provider.to_owned()),
                max_pages: Some(max_pages),
                posts_per_page: None,
                jobicy_config: JsonValue::Null,
                timeout: Duration::from_secs(3),
                max_bytes: 1024 * 1024,
                has_max_bytes_override: false,
                ashby_embed: false,
                unsupported: None,
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            arbeitnow_feed: format!("http://{address}/arbeitnow"),
            fourdayweek_feed: format!("http://{address}/4dayweek"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };

        for (provider, expected_pages) in [("arbeitnow", 4), ("4dayweek", 4)] {
            requests.lock().unwrap().clear();
            let row = check_entry(entry(provider, 50), &bases).await;
            assert_eq!(row.status, "live");
            assert_eq!(row.detail, format!("{provider} (first page live)"));
            let urls = requests.lock().unwrap().clone();
            assert_eq!(urls.len(), expected_pages);
            assert_eq!(
                urls.iter()
                    .map(|url| url.rsplit("page=").next().unwrap())
                    .collect::<Vec<_>>(),
                ["1", "2", "3", "4"]
            );
            assert!(urls.iter().all(|url| !url.ends_with("/next")));
        }

        for (provider, expected_count) in [("arbeitnow", 200), ("4dayweek", 50)] {
            requests.lock().unwrap().clear();
            let capped = check_entry(entry(provider, 2), &bases).await;
            assert_eq!(capped.status, "live");
            assert_eq!(capped.detail, format!("{provider} ({expected_count} live)"));
            assert_eq!(requests.lock().unwrap().len(), 2);
        }

        requests.lock().unwrap().clear();
        let short_bases = ProbeBases {
            arbeitnow_feed: format!("http://{address}/arbeitnow-short"),
            ..bases.clone()
        };
        let short = check_entry(entry("arbeitnow", 50), &short_bases).await;
        assert_eq!(short.detail, "arbeitnow (199 live)");
        assert_eq!(requests.lock().unwrap().len(), 2);

        requests.lock().unwrap().clear();
        let final_page_bases = ProbeBases {
            fourdayweek_feed: format!("http://{address}/4dayweek-end"),
            ..bases
        };
        let final_page = check_entry(entry("4dayweek", 50), &final_page_bases).await;
        assert_eq!(final_page.detail, "4dayweek (25 live)");
        assert_eq!(requests.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn ac_299_jobicy_probe_uses_scanner_normalization() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            match uri.path() {
                "/redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/feed")],
                )
                    .into_response(),
                "/empty" => axum::Json(json!({"jobs":[],"nextCursor":null})).into_response(),
                "/malformed" => axum::Json(json!({"results":[]})).into_response(),
                "/bad-filter" => (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error":"Invalid geo\nslug"})),
                )
                    .into_response(),
                _ => axum::Json(json!({
                    "jobs":[
                        {"jobTitle":"  R&amp;D Engineer  ","companyName":"Acme","jobGeo":"LATAM","url":"https://jobicy.com/jobs/1","jobDescription":"<p>Build</p>","pubDate":"2026-11-05T10:00:00Z"},
                        {"jobTitle":"Wrong host","url":"https://jobs.example/jobs/2"},
                        {"jobTitle":"","url":"https://jobicy.com/jobs/3"}
                    ],
                    "nextCursor":"next-page",
                    "hasMore":true
                }))
                .into_response(),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config: YamlValue = serde_yaml_ng::from_str(
            "name: Jobicy LATAM\nprovider: jobicy\ngeo: LATAM\ntag: ' junior engineer '\ntimeout_ms: 1000\nmax_response_mb: 1\n",
        )
        .unwrap();
        let entry = parse_entry(&config);
        assert!(entry.unsupported.is_none());
        assert_eq!(entry.provider.as_deref(), Some("jobicy"));
        let bases = ProbeBases {
            jobicy_feed: format!("http://{address}/redirect"),
            allow_private_initial_host: true,
            allow_private_redirect_hosts: true,
            ..ProbeBases::default()
        };

        let live = check_entry(entry.clone(), &bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "jobicy (1 live)");
        let urls = requests.lock().unwrap().clone();
        assert_eq!(
            urls.len(),
            2,
            "the health probe follows a checked redirect but reads only one page"
        );
        let request = Url::parse(&format!("http://{address}{}", urls[0])).unwrap();
        let query = request.query_pairs().collect::<HashMap<_, _>>();
        assert_eq!(query.get("count").map(|value| value.as_ref()), Some("100"));
        assert_eq!(query.get("geo").map(|value| value.as_ref()), Some("latam"));
        assert_eq!(
            query.get("tag").map(|value| value.as_ref()),
            Some("junior engineer")
        );
        assert!(!query.contains_key("cursor"));

        requests.lock().unwrap().clear();
        let empty = check_entry(
            entry.clone(),
            &ProbeBases {
                jobicy_feed: format!("http://{address}/empty"),
                allow_private_initial_host: true,
                ..ProbeBases::default()
            },
        )
        .await;
        assert_eq!(empty.status, "empty");
        assert_eq!(empty.detail, "jobicy (live but empty)");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/empty?count=100&geo=latam&tag=junior+engineer"]
        );

        requests.lock().unwrap().clear();
        let rejected = check_entry(
            entry.clone(),
            &ProbeBases {
                jobicy_feed: format!("http://{address}/bad-filter"),
                allow_private_initial_host: true,
                ..ProbeBases::default()
            },
        )
        .await;
        assert_eq!(rejected.status, "broken");
        assert!(
            rejected
                .detail
                .contains("Jobicy rejected the request (HTTP 400): Invalid geoslug")
        );
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/bad-filter?count=100&geo=latam&tag=junior+engineer"]
        );

        requests.lock().unwrap().clear();
        let malformed = check_entry(
            entry,
            &ProbeBases {
                jobicy_feed: format!("http://{address}/malformed"),
                allow_private_initial_host: true,
                ..ProbeBases::default()
            },
        )
        .await;
        assert_eq!(malformed.status, "broken");
        assert!(malformed.detail.contains("unexpected API response"));
        server.abort();
    }

    #[test]
    fn ac_300_remote_com_detects_only_the_exact_https_ats_host() {
        for value in [
            "https://apply.remote.com/jobs",
            "https://APPLY.remote.com/jobs/one",
            "https://apply.remote.com/api/public/jobs",
        ] {
            assert_eq!(detected_feed_provider(value).as_deref(), Some("remote-com"));
        }
        for value in [
            "http://apply.remote.com/jobs",
            "https://remote.com/jobs",
            "https://apply.remote.com.evil.example/jobs",
            "https://evilapply.remote.com/jobs",
            "not a URL",
        ] {
            assert_ne!(detected_feed_provider(value).as_deref(), Some("remote-com"));
        }
        assert_eq!(
            FeedProvider::parse("remote-com").map(FeedProvider::id),
            Some("remote-com")
        );
    }

    #[tokio::test]
    async fn ac_300_remote_com_probe_uses_scanner_normalization() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn feed(State(requests): State<Arc<Mutex<Vec<String>>>>, uri: Uri) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            if uri.path() == "/redirect" {
                return (StatusCode::FOUND, [(axum::http::header::LOCATION, "/jobs")])
                    .into_response();
            }
            axum::Json(json!({
                "jobs": [
                    {"title":"Operations Lead","public_id":"open","status":"open"},
                    {"title":"Closed","public_id":"closed","status":"closed"},
                    {"title":"   ","public_id":"invalid"}
                ]
            }))
            .into_response()
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(feed))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config: YamlValue =
            serde_yaml_ng::from_str("name: Remote\ncareers_url: https://apply.remote.com/jobs\n")
                .unwrap();
        let entry = parse_entry(&config);
        assert_eq!(entry.provider.as_deref(), Some("remote-com"));
        assert!(entry.unsupported.is_none());
        let bases = ProbeBases {
            remote_com_feed: format!("http://{address}/jobs"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let live = check_entry(entry.clone(), &bases).await;
        assert_eq!(live.status, "live");
        assert_eq!(live.detail, "remote-com (1 live)");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/jobs"]);

        requests.lock().unwrap().clear();
        let redirected = check_entry(
            entry,
            &ProbeBases {
                remote_com_feed: format!("http://{address}/redirect"),
                allow_private_initial_host: true,
                ..ProbeBases::default()
            },
        )
        .await;
        assert_eq!(redirected.status, "broken");
        assert!(redirected.detail.contains("HTTP 302 Found"));
        assert_eq!(requests.lock().unwrap().as_slice(), ["/redirect"]);
        server.abort();
    }

    #[test]
    fn ac_299_jobicy_upstream_filter_error_is_preserved_and_sanitized() {
        assert_eq!(
            jobicy_response_error(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"error":"  Invalid geo\nvalue. See https://jobicy.com/api/v2/remote-jobs?get=locations  "}"#
            ),
            "Jobicy rejected the request (HTTP 400): Invalid geovalue. See https://jobicy.com/api/v2/remote-jobs?get=locations"
        );
        assert_eq!(
            jobicy_response_error(reqwest::StatusCode::SERVICE_UNAVAILABLE, "ignored body"),
            "HTTP 503 Service Unavailable"
        );
        let long = serde_json::json!({"error":"x".repeat(400)}).to_string();
        assert_eq!(
            jobicy_response_error(reqwest::StatusCode::BAD_REQUEST, &long).len(),
            "Jobicy rejected the request (HTTP 400): ".len() + 300
        );
    }

    #[tokio::test]
    async fn ac_299_jobicy_public_fetch_refuses_redirects_and_preserves_filter_errors() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri},
            response::{IntoResponse, Response},
            routing::any,
        };
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn response(
            State(requests): State<Arc<Mutex<Vec<String>>>>,
            uri: Uri,
        ) -> Response<Body> {
            requests.lock().unwrap().push(uri.path().to_owned());
            match uri.path() {
                "/redirect" => (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/target")],
                )
                    .into_response(),
                "/target" => axum::Json(json!({"jobs":[]})).into_response(),
                _ => (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error":"Invalid geo slug"})),
                )
                    .into_response(),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(response))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let redirect_url = Url::parse(&format!("http://{address}/redirect")).unwrap();
        let redirected = fetch_jobicy_json_with_bases(
            &redirect_url,
            Duration::from_secs(3),
            1024,
            false,
            &bases,
        )
        .await
        .unwrap_err();
        assert_eq!(redirected, "HTTP 302 Found");
        assert_eq!(requests.lock().unwrap().as_slice(), ["/redirect"]);

        requests.lock().unwrap().clear();
        let bad_url = Url::parse(&format!("http://{address}/bad-filter")).unwrap();
        let rejection =
            fetch_jobicy_json_with_bases(&bad_url, Duration::from_secs(3), 1024, false, &bases)
                .await
                .unwrap_err();
        assert_eq!(
            rejection,
            "Jobicy rejected the request (HTTP 400): Invalid geo slug"
        );
        assert_eq!(requests.lock().unwrap().as_slice(), ["/bad-filter"]);
        server.abort();
    }

    #[test]
    fn ac_368_tencent_is_detected_by_the_portal_verifier() {
        assert_eq!(
            FeedProvider::parse("tencent").map(FeedProvider::id),
            Some("tencent")
        );
        let configured: YamlValue = serde_yaml_ng::from_str(
            "name: Tencent\ncareers_url: https://careers.tencent.com/search.html\n",
        )
        .unwrap();
        assert_eq!(
            parse_entry(&configured).provider.as_deref(),
            Some("tencent")
        );

        let api_only: YamlValue = serde_yaml_ng::from_str(
            "name: Tencent\napi: https://careers.tencent.com/search.html\n",
        )
        .unwrap();
        assert_ne!(parse_entry(&api_only).provider.as_deref(), Some("tencent"));

        for raw in [
            "http://careers.tencent.com/search.html",
            "https://evil.example/careers.tencent.com",
            "https://careers.tencent.com.evil.example/search.html",
            "https://user@careers.tencent.com/search.html",
            "https://careers.tencent.com:8443/search.html",
        ] {
            assert_ne!(
                detected_tencent_provider(raw).as_deref(),
                Some("tencent"),
                "{raw}"
            );
        }
        assert_eq!(
            detected_tencent_provider("https://careers.tencent.com./search.html").as_deref(),
            Some("tencent")
        );

        let explicit: YamlValue = serde_yaml_ng::from_str(
            "name: Tencent\nprovider: tencent\ncareers_url: https://example.com/\n",
        )
        .unwrap();
        let explicit = parse_entry(&explicit);
        assert_eq!(explicit.provider.as_deref(), Some("tencent"));
        assert!(explicit.unsupported.is_none());
    }

    #[tokio::test]
    async fn ac_368_tencent_health_is_bounded_and_counts_unique_normalized_jobs() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::Uri,
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn response(
            State(requests): State<Arc<Mutex<Vec<String>>>>,
            uri: Uri,
        ) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            let url = Url::parse(&format!("http://localhost{uri}")).unwrap();
            let query = url.query_pairs().collect::<HashMap<_, _>>();
            let keyword = query.get("keyword").map(|value| value.as_ref()).unwrap();
            let posts = match keyword {
                "AI" => vec![json!({
                    "RecruitPostName":"AI Engineer",
                    "PostURL":"https://careers.tencent.com/jobdesc.html?postId=1"
                })],
                "大模型" => vec![
                    json!({
                        "RecruitPostName":"Duplicate",
                        "PostURL":"https://careers.tencent.com/jobdesc.html?postId=1"
                    }),
                    json!({
                        "RecruitPostName":"ML Engineer",
                        "PostURL":"https://careers.tencent.com/jobdesc.html?postId=2"
                    }),
                ],
                "Research" => vec![json!({
                    "RecruitPostName":"Research Engineer",
                    "PostURL":"https://careers.tencent.com/jobdesc.html?postId=3"
                })],
                "Data" => vec![
                    json!({"RecruitPostName":"", "PostURL":"https://careers.tencent.com/jobdesc.html?postId=4"}),
                ],
                _ => panic!("unexpected Tencent health keyword {keyword:?}"),
            };
            axum::Json(json!({"Data":{"Count":500,"Posts":posts}})).into_response()
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(response))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            tencent_feed: format!("http://{address}/tencentcareer/api/post/Query"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let config: YamlValue = serde_yaml_ng::from_str(
            "name: Tencent\ncareers_url: https://careers.tencent.com/search.html\nkeywords: [AI, 大模型, Research, Data, fifth]\nmax_pages: 100\ntimeout_ms: 3000\n",
        )
        .unwrap();
        let row = check_entry(parse_entry(&config), &bases).await;
        assert_eq!(row.status, "live");
        assert_eq!(row.detail, "tencent (first page live)");
        let requests = requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            4,
            "health uses the shared four-request budget"
        );
        for (index, request) in requests.iter().enumerate() {
            let url = Url::parse(&format!("http://localhost{request}")).unwrap();
            let query = url.query_pairs().collect::<HashMap<_, _>>();
            assert_eq!(
                query.get("pageIndex").map(|value| value.as_ref()),
                Some("1")
            );
            assert_eq!(
                query.get("pageSize").map(|value| value.as_ref()),
                Some("100")
            );
            assert_eq!(
                query.get("language").map(|value| value.as_ref()),
                Some("zh-cn")
            );
            assert!(
                query
                    .get("timestamp")
                    .is_some_and(|value| value.parse::<i64>().is_ok())
            );
            assert_eq!(
                query.get("keyword").map(|value| value.as_ref()),
                Some(["AI", "大模型", "Research", "Data"][index])
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn ac_368_tencent_health_keeps_legacy_empty_and_error_classification() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{StatusCode, Uri, header},
            response::{IntoResponse, Response},
            routing::any,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        async fn response(
            State(requests): State<Arc<Mutex<Vec<String>>>>,
            uri: Uri,
        ) -> Response<Body> {
            requests.lock().unwrap().push(uri.to_string());
            let url = Url::parse(&format!("http://localhost{uri}")).unwrap();
            let keyword = url
                .query_pairs()
                .find(|(key, _)| key == "keyword")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            match keyword.as_str() {
                "dead" | "later-error" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                "redirect" => (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(header::LOCATION, "/followed")],
                )
                    .into_response(),
                "quiet" => axum::Json(json!({"Data":{"Count":0,"Posts":null}})).into_response(),
                "first" => axum::Json(json!({"Data":{"Count":1,"Posts":[{
                    "RecruitPostName":"Engineer",
                    "PostURL":"https://careers.tencent.com/jobdesc.html?postId=1"
                }]}}))
                .into_response(),
                _ => panic!("unexpected Tencent health keyword {keyword:?}"),
            }
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any(response))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            tencent_feed: format!("http://{address}/tencent"),
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let config = |keywords: &str| {
            let source = format!(
                "name: Tencent\nprovider: tencent\nkeywords: {keywords}\ntimeout_ms: 3000\n"
            );
            parse_entry(&serde_yaml_ng::from_str::<YamlValue>(&source).unwrap())
        };

        let empty = check_entry(config("[quiet]"), &bases).await;
        assert_eq!(empty.status, "empty");
        assert_eq!(empty.detail, "tencent (live but empty)");

        requests.lock().unwrap().clear();
        let later_error = check_entry(config("[first, later-error]"), &bases).await;
        assert_eq!(later_error.status, "live");
        assert_eq!(later_error.detail, "tencent (1 live)");
        assert_eq!(requests.lock().unwrap().len(), 2);

        requests.lock().unwrap().clear();
        let dead = check_entry(config("[dead]"), &bases).await;
        assert_eq!(dead.status, "broken");
        assert!(dead.detail.contains("HTTP 503"));

        requests.lock().unwrap().clear();
        let redirect = check_entry(config("[redirect]"), &bases).await;
        assert_eq!(redirect.status, "broken");
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "the health probe refuses redirects"
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_375_lever_page_transport_retries_transient_failures() {
        use axum::{
            Router,
            http::{StatusCode, header::RETRY_AFTER},
            response::IntoResponse,
            routing::get,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        async fn endpoint(State(calls): State<Arc<AtomicUsize>>) -> axum::response::Response {
            if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(RETRY_AFTER, "0")],
                    "retry",
                )
                    .into_response()
            } else {
                "[]".into_response()
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v0/postings/acme", get(endpoint))
            .with_state(handler_calls);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bases = ProbeBases {
            allow_private_initial_host: true,
            ..ProbeBases::default()
        };
        let url = format!("http://{address}/v0/postings/acme");

        let response =
            fetch_public_lever_json_with_bases(&url, Duration::from_secs(2), 1024, true, &bases)
                .await
                .unwrap();
        assert_eq!(response, json!([]));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        calls.store(0, Ordering::SeqCst);
        let error =
            fetch_public_lever_json_with_bases(&url, Duration::from_secs(2), 1024, false, &bases)
                .await
                .unwrap_err();
        assert!(matches!(error, LeverJsonError::Request(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
