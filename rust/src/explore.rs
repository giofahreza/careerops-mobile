use std::{
    collections::{BTreeMap, HashMap, HashSet},
    convert::Infallible,
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::{Body, Bytes, to_bytes},
    extract::State,
    http::{Request, StatusCode, header},
    response::Response,
};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use serde_yaml_ng::Value as YamlValue;
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinSet,
};
use tokio_stream::wrappers::ReceiverStream;
use unicode_normalization::UnicodeNormalization;

use crate::{
    AppState,
    explore_dedup::{
        CompanyRoleCandidate, ExploreDedup, PostingLanguageVariant, RequestCompanyRoles,
        RequestPostingVariants, language_from_url,
    },
    location_filter::LocationFilter,
    profile, storage, workplace_policy,
};

const DEFAULT_ATS: &[&str] = &["greenhouse", "lever", "ashby", "workday"];
const DATASET_BASE: &str =
    "https://raw.githubusercontent.com/Feashliaa/job-board-aggregator/main/data";
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_DATASET_BYTES: usize = 64 * 1024 * 1024;
const MAX_BOARD_BYTES: usize = 64 * 1024 * 1024;
const DIRECTORY_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const BOARD_TIMEOUT: Duration = Duration::from_secs(30);
const WORKDAY_PAGE_SIZE: usize = 20;
const WORKDAY_MAX_PAGES: usize = 100;
const WORKDAY_OFFSET_LIMIT: usize = 2_000;
const WORKDAY_MAX_SPLIT_DEPTH: usize = 2;
const WORKDAY_MAX_SPLIT_SLICES: usize = 100;
const WORKDAY_SPLIT_PAGE_BUDGET_FACTOR: usize = 5;
const WORKDAY_MIN_SPLIT_FACET_COVERAGE: f64 = 0.5;
const WORKDAY_EARLY_STOP_MARGIN_MS: i64 = 2 * 86_400_000;
const WORKDAY_SOFT_BUDGET: Duration = Duration::from_secs(240);
#[cfg(not(test))]
const WORKDAY_PAGE_DELAY: Duration = Duration::from_millis(150);
#[cfg(test)]
const WORKDAY_PAGE_DELAY: Duration = Duration::ZERO;
const LEVER_PAGE_SIZE: usize = 100;
const LEVER_MIN_PAGE_SIZE: usize = 10;
const LEVER_MAX_POSTINGS: usize = 3_000;
const LEVER_MAX_REQUESTS: usize = 120;
const LEVER_PAGE_BYTES: usize = 4 * 1024 * 1024;
const LEVER_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const LEVER_PAGE_DELAY: Duration = Duration::from_millis(250);
const CHINA_EMPLOYERS: &[&str] = &["tencent", "bytedance", "meituan"];
const CHINA_PAGE_SIZE: usize = 100;
const CHINA_PAGE_CAP: usize = 10;
const CHINA_PAGE_BYTES: usize = 4 * 1024 * 1024;
const CHINA_SOURCE_TIMEOUT: Duration = Duration::from_secs(60);
const CHINA_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CHINA_MACOS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";

static NEXT_CACHE_TEMP: AtomicU64 = AtomicU64::new(0);

type JsonFetchFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;
type TextFetchFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
type WorkdayJsonFuture<'a> = Pin<
    Box<dyn Future<Output = Result<Value, crate::portals_verify::WorkdayJsonError>> + Send + 'a>,
>;

#[derive(Clone, Debug)]
struct WorkdayRetryConfig {
    tenant_concurrency: usize,
    total_concurrency: usize,
    tenant_retry_budget: Duration,
    breaker_hosts: usize,
}

impl WorkdayRetryConfig {
    fn from_env() -> Self {
        Self {
            tenant_concurrency: positive_env_limit("CAREER_OPS_WORKDAY_TENANT_CONCURRENCY", 1),
            total_concurrency: positive_env_limit("CAREER_OPS_WORKDAY_CONCURRENCY", 4),
            tenant_retry_budget: Duration::from_millis(positive_env_limit(
                "CAREER_OPS_WORKDAY_RETRY_BUDGET_MS",
                600_000,
            ) as u64),
            breaker_hosts: positive_env_limit("CAREER_OPS_WORKDAY_BREAKER_HOSTS", 3),
        }
    }
}

fn positive_env_limit(name: &str, fallback: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .map(|value| value.min(Semaphore::MAX_PERMITS))
        .unwrap_or(fallback)
}

type WorkdaySleep = Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Default)]
struct WorkdayRetryState {
    tenants: HashMap<String, WorkdayTenantRetryState>,
    limited_hosts: HashSet<String>,
    logged_hosts: HashSet<String>,
    diagnostics: Vec<String>,
    breaker_open: bool,
}

#[derive(Default)]
struct WorkdayTenantRetryState {
    spent_ms: u64,
    skipped: bool,
}

struct WorkdayRetryCoordinator {
    config: WorkdayRetryConfig,
    total: Arc<Semaphore>,
    per_tenant: std::sync::Mutex<HashMap<String, Arc<Semaphore>>>,
    state: std::sync::Mutex<WorkdayRetryState>,
    sleep: WorkdaySleep,
}

impl WorkdayRetryCoordinator {
    fn new() -> Self {
        #[cfg(not(test))]
        let sleep: WorkdaySleep = Arc::new(|delay| Box::pin(tokio::time::sleep(delay)));
        #[cfg(test)]
        let sleep: WorkdaySleep = Arc::new(|_| Box::pin(async {}));
        Self::with_sleep(WorkdayRetryConfig::from_env(), sleep)
    }

    fn with_sleep(config: WorkdayRetryConfig, sleep: WorkdaySleep) -> Self {
        Self {
            total: Arc::new(Semaphore::new(
                config.total_concurrency.clamp(1, Semaphore::MAX_PERMITS),
            )),
            per_tenant: std::sync::Mutex::new(HashMap::new()),
            state: std::sync::Mutex::new(WorkdayRetryState::default()),
            config,
            sleep,
        }
    }

    async fn run<F, Fut>(
        &self,
        raw_url: &str,
        deadline: Instant,
        mut request: F,
    ) -> Result<Value, String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Value, crate::portals_verify::WorkdayJsonError>>,
    {
        let url = url::Url::parse(raw_url).map_err(|error| error.to_string())?;
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let budget_key = workday_budget_key(&url);
        let tenant_semaphore = {
            let mut tenants = self
                .per_tenant
                .lock()
                .expect("Workday limiter mutex poisoned");
            Arc::clone(tenants.entry(host.clone()).or_insert_with(|| {
                Arc::new(Semaphore::new(
                    self.config
                        .tenant_concurrency
                        .clamp(1, Semaphore::MAX_PERMITS),
                ))
            }))
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let _total = tokio::time::timeout(remaining, Arc::clone(&self.total).acquire_owned())
            .await
            .map_err(|_| {
                "workday: board time budget expired waiting for a request slot".to_owned()
            })?
            .map_err(|_| "workday: request limiter closed".to_owned())?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let _tenant = tokio::time::timeout(remaining, tenant_semaphore.acquire_owned())
            .await
            .map_err(|_| "workday: board time budget expired waiting for a tenant slot".to_owned())?
            .map_err(|_| "workday: tenant limiter closed".to_owned())?;

        {
            let state = self.state.lock().expect("Workday retry mutex poisoned");
            if state.breaker_open {
                return Err("workday circuit breaker open after repeated HTTP 429".to_owned());
            }
            if state
                .tenants
                .get(&budget_key)
                .is_some_and(|tenant| tenant.skipped)
            {
                return Err(format!(
                    "workday tenant {budget_key} exhausted its retry budget"
                ));
            }
        }

        let mut transient_retries = 0u32;
        let mut rate_limit_retries = 0u32;
        loop {
            if Instant::now() >= deadline {
                return Err("workday: board time budget expired before request".to_owned());
            }
            if self
                .state
                .lock()
                .expect("Workday retry mutex poisoned")
                .breaker_open
            {
                return Err("workday circuit breaker open after repeated HTTP 429".to_owned());
            }
            match request().await {
                Ok(value) => {
                    self.state
                        .lock()
                        .expect("Workday retry mutex poisoned")
                        .limited_hosts
                        .clear();
                    return Ok(value);
                }
                Err(error) => {
                    let is_rate_limit = error.status == Some(429);
                    let retry_count = if is_rate_limit {
                        &mut rate_limit_retries
                    } else {
                        &mut transient_retries
                    };
                    let retries_allowed = if is_rate_limit { 6 } else { 3 };
                    if !error.retryable || *retry_count >= retries_allowed {
                        if is_rate_limit {
                            self.note_rate_limited(&host, &error);
                        }
                        return Err(error.message);
                    }
                    let delay_ms = workday_retry_delay(&error, is_rate_limit, *retry_count);
                    if Instant::now() + Duration::from_millis(delay_ms) >= deadline {
                        if is_rate_limit {
                            self.note_rate_limited(&host, &error);
                        }
                        return Err(error.message);
                    }
                    {
                        let mut state = self.state.lock().expect("Workday retry mutex poisoned");
                        let tenant = state.tenants.entry(budget_key.clone()).or_default();
                        if tenant.spent_ms.saturating_add(delay_ms)
                            > self.config.tenant_retry_budget.as_millis() as u64
                        {
                            tenant.skipped = true;
                            let spent_ms = tenant.spent_ms;
                            drop(state);
                            if is_rate_limit {
                                self.note_rate_limited(&host, &error);
                            }
                            self.note_budget_exhausted(&budget_key, spent_ms);
                            return Err(format!(
                                "workday tenant {budget_key} exhausted its retry budget"
                            ));
                        }
                        tenant.spent_ms = tenant.spent_ms.saturating_add(delay_ms);
                    }
                    *retry_count += 1;
                    (self.sleep)(Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }

    fn note_rate_limited(&self, host: &str, error: &crate::portals_verify::WorkdayJsonError) {
        let mut state = self.state.lock().expect("Workday retry mutex poisoned");
        if state.logged_hosts.insert(host.to_owned()) {
            let retry_after = error.retry_after.as_deref().unwrap_or("absent");
            let body = error
                .body_prefix
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            state.diagnostics.push(format!(
                "⚠️  workday: {host} answered 429, Retry-After {retry_after}, body[0..200]: {body}"
            ));
        }
        state.limited_hosts.insert(host.to_owned());
        if state.limited_hosts.len() >= self.config.breaker_hosts {
            if !state.breaker_open {
                let mut hosts: Vec<_> = state.limited_hosts.iter().cloned().collect();
                hosts.sort();
                let host_count = state.limited_hosts.len();
                state.diagnostics.push(format!(
                    "⚠️  workday: circuit breaker open: HTTP 429 from {} different tenant hosts in a row ({}); no further Workday requests this run",
                    host_count,
                    hosts.join(", ")
                ));
            }
            state.breaker_open = true;
        }
    }

    fn note_budget_exhausted(&self, budget_key: &str, spent_ms: u64) {
        let spent_seconds = spent_ms.saturating_add(500) / 1_000;
        let budget_seconds = self
            .config
            .tenant_retry_budget
            .as_millis()
            .saturating_add(500)
            / 1_000;
        self.state
            .lock()
            .expect("Workday retry mutex poisoned")
            .diagnostics
            .push(format!(
                "⚠️  workday: {budget_key} skipped for the rest of this run: {spent_seconds}s spent retrying HTTP 429/5xx (budget {budget_seconds}s)"
            ));
    }

    fn take_diagnostics(&self) -> Vec<String> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .expect("Workday retry mutex poisoned")
                .diagnostics,
        )
    }
}

fn workday_budget_key(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host.ends_with(".myworkdaysite.com") {
        let segments: Vec<_> = url.path_segments().into_iter().flatten().collect();
        if let Some(index) = segments
            .windows(2)
            .position(|window| window == ["wday", "cxs"])
            && let Some(tenant) = segments.get(index + 2)
        {
            return format!("{host}/{}", tenant.to_ascii_lowercase());
        }
    }
    host
}

fn workday_retry_delay(
    error: &crate::portals_verify::WorkdayJsonError,
    is_rate_limit: bool,
    retries_used: u32,
) -> u64 {
    let (base_ms, cap_ms) = if is_rate_limit {
        (2_000u64, 30_000u64)
    } else {
        (500u64, 8_000u64)
    };
    if let Some(retry_after_ms) = error.retry_after_ms {
        return retry_after_ms.min(if is_rate_limit { 60_000 } else { 32_000 });
    }
    let jitter_cap = 250u64.min(cap_ms);
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64
        % (jitter_cap + 1);
    let ceiling = cap_ms.saturating_sub(jitter_cap);
    base_ms
        .saturating_mul(2u64.saturating_pow(retries_used))
        .min(ceiling)
        .saturating_add(jitter)
}

trait ExploreFetcher: Send + Sync {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a>;

    fn get_json_once<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        self.get_json(url, timeout, max_bytes)
    }

    fn get_ashby_json<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        self.get_json(url, timeout, max_bytes)
    }

    fn get_greenhouse_list_json<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        self.get_json(url, timeout, max_bytes)
    }

    fn get_text<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> TextFetchFuture<'a>;

    fn post_json<'a>(
        &'a self,
        url: &'a str,
        body: &'a Value,
        timeout: Duration,
        max_bytes: usize,
        headers: &'a [(&'a str, &'a str)],
    ) -> JsonFetchFuture<'a>;

    fn post_workday_json<'a>(
        &'a self,
        url: &'a str,
        body: &'a Value,
        timeout: Duration,
        max_bytes: usize,
        headers: &'a [(&'a str, &'a str)],
    ) -> WorkdayJsonFuture<'a> {
        let response = self.post_json(url, body, timeout, max_bytes, headers);
        Box::pin(async move {
            response
                .await
                .map_err(crate::portals_verify::WorkdayJsonError::from_message)
        })
    }
}

struct PublicFetcher;

impl ExploreFetcher for PublicFetcher {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            crate::portals_verify::fetch_public_json(url, timeout, max_bytes, true).await
        })
    }

    fn get_json_once<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            crate::portals_verify::fetch_public_json(url, timeout, max_bytes, false).await
        })
    }

    fn get_ashby_json<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            crate::portals_verify::fetch_public_ashby_json(url, timeout, max_bytes).await
        })
    }

    fn get_greenhouse_list_json<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            crate::portals_verify::fetch_public_greenhouse_list_json(url, timeout, max_bytes).await
        })
    }

    fn get_text<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> TextFetchFuture<'a> {
        Box::pin(async move {
            crate::portals_verify::fetch_public_text_with_retry(url, timeout, max_bytes).await
        })
    }

    fn post_json<'a>(
        &'a self,
        url: &'a str,
        body: &'a Value,
        timeout: Duration,
        max_bytes: usize,
        headers: &'a [(&'a str, &'a str)],
    ) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            crate::portals_verify::fetch_public_json_post(url, body, timeout, max_bytes, headers)
                .await
        })
    }

    fn post_workday_json<'a>(
        &'a self,
        url: &'a str,
        body: &'a Value,
        timeout: Duration,
        max_bytes: usize,
        headers: &'a [(&'a str, &'a str)],
    ) -> WorkdayJsonFuture<'a> {
        Box::pin(async move {
            crate::portals_verify::fetch_public_workday_json_post_once(
                url, body, timeout, max_bytes, headers,
            )
            .await
        })
    }
}

#[derive(Clone, Debug, Default)]
struct ExploreFilters {
    positive: Vec<String>,
    negative: Vec<String>,
    allow: Vec<String>,
    block: Vec<String>,
    block_hard: Vec<String>,
    always_allow: Vec<String>,
    since_days: u32,
    ats: Vec<String>,
    limit_per_ats: usize,
}

#[derive(Clone, Debug, Default)]
struct WorkdayLocationHints {
    allow: Vec<String>,
    block: Vec<String>,
    block_hard: Vec<String>,
    always_allow: Vec<String>,
}

impl ExploreFilters {
    fn parse(raw: &Value) -> Self {
        let mut filters = Self {
            since_days: 7,
            ats: DEFAULT_ATS
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            limit_per_ats: 150,
            ..Self::default()
        };
        filters.positive = clean_chips(raw.get("positive"));
        filters.negative = clean_chips(raw.get("negative"));
        filters.allow = clean_chips(raw.get("allow"));
        filters.block = clean_chips(raw.get("block"));
        filters.block_hard = clean_chips(raw.get("blockHard"));
        filters.always_allow = clean_chips(raw.get("alwaysAllow"));

        if let Some(value) = raw.get("since") {
            filters.since_days = clamp_number(value, 1, 60, 7) as u32;
        }
        if let Some(value) = raw.get("sinceDays") {
            filters.since_days = clamp_number(value, 1, 60, filters.since_days as i64) as u32;
        }
        if let Some(value) = raw.get("limit") {
            filters.limit_per_ats = clamp_number(value, 50, 500, 150) as usize;
        }
        if let Some(value) = raw.get("limitPerAts") {
            filters.limit_per_ats =
                clamp_number(value, 50, 500, filters.limit_per_ats as i64) as usize;
        }
        if let Some(ats) = raw.get("ats").and_then(Value::as_array) {
            let mut selected = Vec::new();
            for value in ats {
                let name = js_string(value).to_ascii_lowercase();
                if DEFAULT_ATS.contains(&name.as_str()) && !selected.contains(&name) {
                    selected.push(name);
                }
            }
            if !selected.is_empty() {
                filters.ats = selected;
            }
        }
        filters
    }

    fn title_keeps(&self, title: &str) -> bool {
        let folded = fold_title(title);
        let positive = self.positive.is_empty()
            || self
                .positive
                .iter()
                .any(|keyword| positive_keyword_matches(keyword, &folded));
        positive
            && !self
                .negative
                .iter()
                .any(|keyword| negative_keyword_matches(keyword, &folded))
    }

    fn matched_keyword(&self, title: &str) -> Option<String> {
        let lowered_title = title.to_lowercase();
        self.positive
            .iter()
            .find(|keyword| lowered_title.contains(&keyword.to_lowercase()))
            .cloned()
    }

    fn workday_location_hints(&self) -> Option<WorkdayLocationHints> {
        if self.allow.is_empty()
            && self.block.is_empty()
            && self.block_hard.is_empty()
            && self.always_allow.is_empty()
        {
            return None;
        }
        Some(WorkdayLocationHints {
            allow: self.allow.clone(),
            block: self.block.clone(),
            block_hard: self.block_hard.clone(),
            always_allow: self.always_allow.clone(),
        })
    }
}

impl ChinaRequest {
    fn parse(raw: &Value) -> Result<Self, String> {
        let invalid = || "Select at least one of Tencent, ByteDance and Meituan.".to_owned();
        let Some(employers) = raw.get("employers").and_then(Value::as_array) else {
            return Err(invalid());
        };
        if employers.is_empty() {
            return Err(invalid());
        }
        let mut selected = Vec::new();
        let mut seen = HashSet::new();
        for employer in employers {
            let Some(employer) = employer.as_str() else {
                return Err(invalid());
            };
            if !CHINA_EMPLOYERS.contains(&employer) {
                return Err(invalid());
            }
            if seen.insert(employer.to_owned()) {
                selected.push(employer.to_owned());
            }
        }
        if selected.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            employers: selected,
            positive: employer_terms(raw.get("positive")),
            allow: employer_terms(raw.get("allow")),
        })
    }
}

fn employer_terms(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(values)) = value else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    values
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .filter(|value| seen.insert((*value).to_owned()))
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveredOffer {
    url: String,
    company: String,
    title: String,
    location: String,
    posted_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    geography_evidence: Option<Value>,
    ats: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_keyword: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fit: Option<Fit>,
}

#[derive(Clone, Debug, Serialize)]
struct Fit {
    band: &'static str,
    score: f64,
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum ScanEvent {
    Start {
        ats: Vec<String>,
        #[serde(rename = "sinceDays")]
        since_days: u32,
        limit: usize,
        free: bool,
    },
    AtsStart {
        ats: String,
        companies: usize,
    },
    Progress {
        ats: String,
        scanned: usize,
        total: usize,
        matches: usize,
    },
    AtsDone {
        ats: String,
        unreachable: usize,
    },
    Offer {
        offer: DiscoveredOffer,
    },
    Summary {
        companies_scanned: usize,
        unreachable: usize,
        matches: usize,
        companies_available: usize,
        cap_hit: bool,
        dataset_status: BTreeMap<String, &'static str>,
        postings_dropped_no_date: usize,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        incomplete: Vec<String>,
    },
    #[serde(rename = "summary")]
    EmployerSummary {
        companies_scanned: usize,
        unreachable: usize,
        matches: usize,
        incomplete: Vec<String>,
        employer_outcome: EmployerOutcome,
        employer_sources: Vec<EmployerSource>,
    },
    Log {
        line: String,
    },
    Error {
        message: String,
    },
    Done {
        count: usize,
        offers: Vec<DiscoveredOffer>,
        cost: Cost,
    },
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct EmployerOutcome {
    state: String,
    message: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct EmployerSource {
    id: String,
    state: String,
    reason: String,
}

#[derive(Clone, Debug)]
struct ChinaRequest {
    employers: Vec<String>,
    positive: Vec<String>,
    allow: Vec<String>,
}

#[derive(Debug)]
struct ChinaSourceResult {
    id: String,
    state: String,
    reason: String,
    offers: Vec<DiscoveredOffer>,
}

struct ChinaPage {
    total: usize,
    raw_count: usize,
    invalid: usize,
    jobs: Vec<JobPosting>,
}

#[derive(Serialize)]
struct Cost {
    tokens: u32,
    usd: u32,
}

#[derive(Clone, Debug)]
struct BoardTarget {
    company: String,
    slug: String,
    tenant: Option<String>,
    instance: Option<String>,
    site: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct JobPosting {
    title: String,
    url: String,
    company: String,
    location: String,
    posted_at: Option<i64>,
    evidence: Option<Value>,
}

#[derive(Debug)]
struct BoardResult {
    jobs: Vec<JobPosting>,
    truncated: bool,
}

#[derive(Debug)]
struct SourceSummary {
    available: usize,
    scanned: usize,
    unreachable: usize,
    matches: usize,
    no_date: usize,
    cap_hit: bool,
    status: &'static str,
    incomplete: bool,
}

struct ScanContext<'a> {
    filters: &'a ExploreFilters,
    data_root: &'a Path,
    fetcher: &'a Arc<dyn ExploreFetcher>,
    location_filter: Option<&'a LocationFilter>,
    include_workplace_evidence: bool,
    role_targets: &'a [String],
    suppression: &'a ExploreDedup,
    workday_retry: Arc<WorkdayRetryCoordinator>,
}

impl Default for SourceSummary {
    fn default() -> Self {
        Self {
            available: 0,
            scanned: 0,
            unreachable: 0,
            matches: 0,
            no_date: 0,
            cap_hit: false,
            status: "empty",
            incomplete: false,
        }
    }
}

pub(crate) async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, "bad request"),
    };
    let raw = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    let raw = raw
        .as_object()
        .cloned()
        .map(Value::Object)
        .unwrap_or(Value::Null);
    let preset = raw.get("preset");
    if preset.is_some_and(js_truthy) && preset.and_then(Value::as_str) != Some("china-employers") {
        return error(StatusCode::BAD_REQUEST, "Unknown discovery preset.");
    }
    let china_request = if preset.and_then(Value::as_str) == Some("china-employers") {
        match ChinaRequest::parse(&raw) {
            Ok(request) => Some(request),
            Err(message) => return error(StatusCode::BAD_REQUEST, &message),
        }
    } else {
        None
    };
    if state.data_root.is_none() {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    }
    let filters = ExploreFilters::parse(&raw);
    let (sender, receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    tokio::spawn(async move {
        if let Some(request) = china_request {
            run_china_discovery(request, sender, Arc::new(PublicFetcher)).await;
        } else {
            run_discovery_with_fetcher(state, filters, sender, Arc::new(PublicFetcher)).await;
        }
    });
    let mut response = Response::new(Body::from_stream(ReceiverStream::new(receiver)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        "application/x-ndjson; charset=utf-8"
            .parse()
            .expect("valid header"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-cache, no-transform".parse().expect("valid header"),
    );
    response
        .headers_mut()
        .insert("x-accel-buffering", "no".parse().expect("valid header"));
    response
}

async fn run_discovery_with_fetcher(
    state: AppState,
    filters: ExploreFilters,
    sender: mpsc::Sender<Result<Bytes, Infallible>>,
    fetcher: Arc<dyn ExploreFetcher>,
) {
    let _ = send_event(
        &sender,
        ScanEvent::Start {
            ats: filters.ats.clone(),
            since_days: filters.since_days,
            limit: filters.limit_per_ats,
            free: true,
        },
    )
    .await;

    let Some(data_root) = state.data_root.as_deref() else {
        finish_with_error(&sender, "data root refused", Vec::new()).await;
        return;
    };
    let policy = match workplace_policy::load(data_root, state.portals_override.as_deref()) {
        Ok(policy) => policy,
        Err(message) => {
            finish_with_error(&sender, &message, Vec::new()).await;
            return;
        }
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let portals_path = workplace_policy::portals_path(data_root, state.portals_override.as_deref());
    let suppression =
        match ExploreDedup::load_with_portals_settings(data_root, code_root, &portals_path) {
            Ok(suppression) => suppression,
            Err(message) => {
                finish_with_error(&sender, &message, Vec::new()).await;
                return;
            }
        };
    let include_workplace_evidence = policy.is_some();
    let location_config = location_config(&filters);
    let location_filter = match LocationFilter::parse(Some(&location_config), policy) {
        Ok(filter) => filter,
        Err(message) => {
            finish_with_error(&sender, &message, Vec::new()).await;
            return;
        }
    };
    let role_targets = load_profile_targets(data_root, state.profile_override.as_deref());
    let mut offers = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut totals = SourceSummary::default();
    let mut dataset_status = BTreeMap::new();
    let mut incomplete = Vec::new();
    let scan_context = ScanContext {
        filters: &filters,
        data_root,
        fetcher: &fetcher,
        location_filter: location_filter.as_ref(),
        include_workplace_evidence,
        role_targets: &role_targets,
        suppression: &suppression,
        workday_retry: Arc::new(WorkdayRetryCoordinator::new()),
    };
    for source in &filters.ats {
        if sender.is_closed() {
            break;
        }
        let summary =
            scan_source(source, &scan_context, &sender, &mut seen_urls, &mut offers).await;
        dataset_status.insert(source.clone(), summary.status);
        totals.available += summary.available;
        totals.scanned += summary.scanned;
        totals.unreachable += summary.unreachable;
        totals.matches += summary.matches;
        totals.no_date += summary.no_date;
        totals.cap_hit |= summary.cap_hit;
        if summary.incomplete {
            incomplete.push(source.clone());
        }
    }
    if offers.is_empty() && incomplete.len() == filters.ats.len() {
        let _ = send_event(
            &sender,
            ScanEvent::Error {
                message: "Discovery could not complete any selected source.".to_owned(),
            },
        )
        .await;
    }
    let _ = send_event(
        &sender,
        ScanEvent::Summary {
            companies_scanned: totals.scanned,
            unreachable: totals.unreachable,
            matches: offers.len(),
            companies_available: totals.available,
            cap_hit: totals.cap_hit,
            dataset_status,
            postings_dropped_no_date: totals.no_date,
            incomplete,
        },
    )
    .await;
    let count = offers.len();
    let _ = send_event(
        &sender,
        ScanEvent::Done {
            count,
            offers,
            cost: Cost { tokens: 0, usd: 0 },
        },
    )
    .await;
}

async fn run_china_discovery(
    request: ChinaRequest,
    sender: mpsc::Sender<Result<Bytes, Infallible>>,
    fetcher: Arc<dyn ExploreFetcher>,
) {
    if !send_event(
        &sender,
        ScanEvent::Start {
            ats: request.employers.clone(),
            since_days: 0,
            limit: 0,
            free: true,
        },
    )
    .await
    {
        return;
    }
    for id in &request.employers {
        if !send_event(
            &sender,
            ScanEvent::AtsStart {
                ats: id.clone(),
                companies: 1,
            },
        )
        .await
        {
            return;
        }
    }

    let mut tasks = JoinSet::new();
    for id in &request.employers {
        let id = id.clone();
        let request = request.clone();
        let fetcher = Arc::clone(&fetcher);
        tasks.spawn(async move {
            let result = tokio::time::timeout(
                CHINA_SOURCE_TIMEOUT,
                scan_china_source(&id, &request, fetcher.as_ref()),
            )
            .await
            .unwrap_or_else(|_| ChinaSourceResult {
                id: id.clone(),
                state: "failed".to_owned(),
                reason: "source timed out".to_owned(),
                offers: Vec::new(),
            });
            (id, result)
        });
    }

    let mut results = BTreeMap::new();
    while !tasks.is_empty() {
        let result = tokio::select! {
            _ = sender.closed() => {
                tasks.abort_all();
                return;
            }
            result = tasks.join_next() => result,
        };
        let Some(Ok((id, result))) = result else {
            continue;
        };
        for offer in &result.offers {
            if !send_event(
                &sender,
                ScanEvent::Offer {
                    offer: offer.clone(),
                },
            )
            .await
            {
                tasks.abort_all();
                return;
            }
        }
        if !send_event(
            &sender,
            ScanEvent::AtsDone {
                ats: id.clone(),
                unreachable: usize::from(result.state != "complete"),
            },
        )
        .await
        {
            tasks.abort_all();
            return;
        }
        results.insert(id, result);
    }

    let results = request
        .employers
        .iter()
        .map(|id| {
            results.remove(id).unwrap_or_else(|| ChinaSourceResult {
                id: id.clone(),
                state: "failed".to_owned(),
                reason: "source failed".to_owned(),
                offers: Vec::new(),
            })
        })
        .collect::<Vec<_>>();
    let offers = results
        .iter()
        .flat_map(|result| result.offers.iter().cloned())
        .collect::<Vec<_>>();
    let sources = results
        .iter()
        .map(|result| EmployerSource {
            id: result.id.clone(),
            state: result.state.clone(),
            reason: result.reason.clone(),
        })
        .collect::<Vec<_>>();
    let incomplete = sources
        .iter()
        .filter(|source| source.state != "complete")
        .map(|source| source.id.clone())
        .collect::<Vec<_>>();
    let failed = sources
        .iter()
        .filter(|source| source.state == "failed")
        .count();
    let outcome = china_employer_outcome(&sources, offers.len());
    let failure_message = (outcome.state == "failed").then(|| outcome.message.clone());
    let count = offers.len();
    if !send_event(
        &sender,
        ScanEvent::EmployerSummary {
            companies_scanned: sources.len() - failed,
            unreachable: incomplete.len(),
            matches: count,
            incomplete,
            employer_outcome: outcome,
            employer_sources: sources,
        },
    )
    .await
    {
        return;
    }
    if let Some(message) = failure_message
        && !send_event(&sender, ScanEvent::Error { message }).await
    {
        return;
    }
    let _ = send_event(
        &sender,
        ScanEvent::Done {
            count,
            offers,
            cost: Cost { tokens: 0, usd: 0 },
        },
    )
    .await;
}

fn china_employer_outcome(sources: &[EmployerSource], count: usize) -> EmployerOutcome {
    let complete = sources
        .iter()
        .filter(|source| source.state == "complete")
        .count();
    let incomplete = sources.len() - complete;
    let labels = sources
        .iter()
        .map(|source| china_employer_label(&source.id))
        .collect::<Vec<_>>()
        .join(", ");
    let problems = sources
        .iter()
        .filter(|source| source.state != "complete")
        .map(|source| {
            format!(
                "{}: {}",
                china_employer_label(&source.id),
                if source.reason.is_empty() {
                    source.state.as_str()
                } else {
                    source.reason.as_str()
                }
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    if complete == 0 && sources.iter().all(|source| source.state == "failed") {
        EmployerOutcome {
            state: "failed".to_owned(),
            message: format!("Failed — {problems}."),
        }
    } else if incomplete > 0 {
        EmployerOutcome {
            state: "partial".to_owned(),
            message: format!("Partial / incomplete — {count} matches. {problems}."),
        }
    } else {
        EmployerOutcome {
            state: "complete".to_owned(),
            message: if count > 0 {
                format!("Completed — {count} matches from {labels}.")
            } else {
                format!("No matches for this scan — {labels}.")
            },
        }
    }
}

fn china_employer_label(id: &str) -> &'static str {
    match id {
        "tencent" => "Tencent / 腾讯",
        "bytedance" => "ByteDance / 字节跳动",
        "meituan" => "Meituan / 美团",
        _ => "Unknown employer",
    }
}

async fn finish_with_error(
    sender: &mpsc::Sender<Result<Bytes, Infallible>>,
    message: &str,
    offers: Vec<DiscoveredOffer>,
) {
    let _ = send_event(
        sender,
        ScanEvent::Error {
            message: message.to_owned(),
        },
    )
    .await;
    let _ = send_event(
        sender,
        ScanEvent::Summary {
            companies_scanned: 0,
            unreachable: 0,
            matches: offers.len(),
            companies_available: 0,
            cap_hit: false,
            dataset_status: BTreeMap::new(),
            postings_dropped_no_date: 0,
            incomplete: Vec::new(),
        },
    )
    .await;
    let count = offers.len();
    let _ = send_event(
        sender,
        ScanEvent::Done {
            count,
            offers,
            cost: Cost { tokens: 0, usd: 0 },
        },
    )
    .await;
}

async fn send_event(sender: &mpsc::Sender<Result<Bytes, Infallible>>, event: ScanEvent) -> bool {
    let Ok(mut line) = serde_json::to_vec(&event) else {
        return false;
    };
    line.push(b'\n');
    sender.send(Ok(Bytes::from(line))).await.is_ok()
}

fn dataset_url(source: &str) -> Option<String> {
    let file = match source {
        "greenhouse" => "greenhouse_companies.json",
        "lever" => "lever_companies.json",
        "ashby" => "ashby_companies.json",
        "workday" => "workday_companies.json",
        _ => return None,
    };
    Some(format!("{DATASET_BASE}/{file}"))
}

fn ensure_cache_directory(data_root: &Path) -> Result<PathBuf, String> {
    if !reject_symlink(data_root)? {
        fs::create_dir_all(data_root).map_err(|error| error.to_string())?;
    }
    let mut directory = data_root.to_owned();
    for component in ["data", "cache", "ats-companies"] {
        directory.push(component);
        match reject_symlink(&directory)? {
            true if !directory.is_dir() => {
                return Err(format!(
                    "company cache path is not a directory: {}",
                    directory.display()
                ));
            }
            true => {}
            false => fs::create_dir(&directory).map_err(|error| error.to_string())?,
        }
    }
    Ok(directory)
}

fn reject_symlink(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(format!("refused symlink at {}", path.display()))
        }
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

fn read_cached_directory(path: &Path) -> Option<Vec<Value>> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let modified = metadata.modified().ok()?;
    if SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default()
        >= DIRECTORY_TTL
    {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice::<Vec<Value>>(&bytes).ok()
}

fn read_stale_directory(path: &Path) -> Option<Vec<Value>> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice::<Vec<Value>>(&bytes).ok()
}

fn write_cached_directory(directory: &Path, path: &Path, values: &[Value]) -> Result<(), String> {
    if !reject_symlink(directory)? {
        fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    }
    if !reject_symlink(directory)? {
        return Err("company cache directory was not created".to_owned());
    }
    let _ = reject_symlink(path)?;
    let id = NEXT_CACHE_TEMP.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!(".explore-{}-{id}.tmp", std::process::id()));
    if reject_symlink(&temporary)? {
        return Err("temporary cache file already exists".to_owned());
    }
    let bytes = serde_json::to_vec(values).map_err(|error| error.to_string())?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| error.to_string())?;
    use std::io::Write;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    Ok(())
}

async fn load_directory(
    source: &str,
    data_root: &Path,
    fetcher: &dyn ExploreFetcher,
) -> (Vec<Value>, &'static str, Option<String>) {
    let Some(url) = dataset_url(source) else {
        return (Vec::new(), "empty", Some("unknown ATS source".to_owned()));
    };
    let directory = match ensure_cache_directory(data_root) {
        Ok(directory) => directory,
        Err(error) => return (Vec::new(), "empty", Some(error)),
    };
    let path = directory.join(format!("{source}.json"));
    if let Some(values) = read_cached_directory(&path) {
        return (values, "ok", None);
    }
    let fetched = fetcher
        .get_json(&url, Duration::from_secs(30), MAX_DATASET_BYTES)
        .await;
    match fetched {
        Ok(Value::Array(values)) => {
            if let Err(error) = write_cached_directory(&directory, &path, &values) {
                // Cache persistence is best effort; the fresh directory still
                // serves this scan, as in the legacy implementation.
                let _ = error;
            }
            (values, "ok", None)
        }
        Ok(_) => {
            let error = "company directory response was not a JSON array".to_owned();
            read_stale_directory(&path)
                .map(|values| (values, "stale", Some(error.clone())))
                .unwrap_or_else(|| (Vec::new(), "empty", Some(error)))
        }
        Err(error) => read_stale_directory(&path)
            .map(|values| (values, "stale", Some(error.clone())))
            .unwrap_or_else(|| (Vec::new(), "empty", Some(error))),
    }
}

fn safe_slug(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn board_targets(source: &str, values: &[Value]) -> Vec<BoardTarget> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    for value in values.iter().filter_map(Value::as_str).map(str::trim) {
        if source == "workday" {
            let mut fields = value.split('|');
            let Some(tenant) = fields.next().filter(|value| safe_slug(value)) else {
                continue;
            };
            let Some(instance) = fields.next().filter(|value| safe_slug(value)) else {
                continue;
            };
            let Some(site) = fields.next().filter(|value| safe_slug(value)) else {
                continue;
            };
            if fields.next().is_some()
                || (tenant.len() > 2
                    && tenant[..2].eq_ignore_ascii_case("wd")
                    && tenant[2..].bytes().all(|byte| byte.is_ascii_digit()))
            {
                continue;
            }
            let key = format!("{tenant}|{instance}|{site}");
            if seen.insert(key) {
                targets.push(BoardTarget {
                    company: tenant.to_owned(),
                    slug: tenant.to_owned(),
                    tenant: Some(tenant.to_owned()),
                    instance: Some(instance.to_owned()),
                    site: Some(site.to_owned()),
                });
            }
        } else if safe_slug(value) && seen.insert(value.to_owned()) {
            targets.push(BoardTarget {
                company: value.to_owned(),
                slug: value.to_owned(),
                tenant: None,
                instance: None,
                site: None,
            });
        }
    }
    targets
}

async fn scan_source(
    source: &str,
    context: &ScanContext<'_>,
    sender: &mpsc::Sender<Result<Bytes, Infallible>>,
    seen_urls: &mut HashSet<String>,
    offers: &mut Vec<DiscoveredOffer>,
) -> SourceSummary {
    let filters = context.filters;
    let mut request_postings = RequestPostingVariants::default();
    let mut request_company_roles = RequestCompanyRoles::default();
    let (rows, status, load_error) = tokio::select! {
        _ = sender.closed() => {
            return SourceSummary {
                incomplete: true,
                ..SourceSummary::default()
            };
        }
        loaded = load_directory(source, context.data_root, context.fetcher.as_ref()) => loaded,
    };
    let targets = board_targets(source, &rows);
    let selected_count = targets.len().min(filters.limit_per_ats);
    let selected = &targets[..selected_count];
    let mut summary = SourceSummary {
        available: targets.len(),
        cap_hit: targets.len() > filters.limit_per_ats,
        status,
        incomplete: status != "ok" || targets.is_empty(),
        ..SourceSummary::default()
    };
    let _ = send_event(
        sender,
        ScanEvent::AtsStart {
            ats: source.to_owned(),
            companies: selected.len(),
        },
    )
    .await;
    if let Some(message) = load_error {
        let _ = send_event(
            sender,
            ScanEvent::Log {
                line: format!("{source}: company directory unavailable: {message}"),
            },
        )
        .await;
    }
    let concurrency = match source {
        "greenhouse" => 2,
        "lever" | "ashby" => 6,
        "workday" => 4,
        _ => 1,
    };
    let cutoff =
        Utc::now().timestamp_millis() - i64::from(filters.since_days).saturating_mul(86_400_000);
    let now_ms = Utc::now().timestamp_millis();
    let mut tasks = JoinSet::new();
    let mut next = 0;
    loop {
        if sender.is_closed() {
            tasks.abort_all();
            summary.incomplete = true;
            break;
        }
        while next < selected.len() && tasks.len() < concurrency {
            let target = selected[next].clone();
            next += 1;
            let fetcher = Arc::clone(context.fetcher);
            let workday_retry = Arc::clone(&context.workday_retry);
            let source = source.to_owned();
            let location_hints = context.filters.workday_location_hints();
            tasks.spawn(async move {
                let result = fetch_board_with_retry(
                    &source,
                    &target,
                    fetcher.as_ref(),
                    cutoff,
                    now_ms,
                    location_hints.as_ref(),
                    workday_retry.as_ref(),
                )
                .await;
                (target, result)
            });
        }
        let next_result = tokio::select! {
            _ = sender.closed() => {
                tasks.abort_all();
                summary.incomplete = true;
                break;
            }
            result = tasks.join_next() => result,
        };
        let Some(result) = next_result else {
            break;
        };
        for line in context.workday_retry.take_diagnostics() {
            if !send_event(sender, ScanEvent::Log { line }).await {
                tasks.abort_all();
                summary.incomplete = true;
                break;
            }
        }
        summary.scanned += 1;
        match result {
            Ok((target, Ok(board))) => {
                if board.truncated {
                    summary.incomplete = true;
                    let _ = send_event(
                        sender,
                        ScanEvent::Log {
                            line: format!(
                                "{source} {}: posting coverage is incomplete",
                                target.company
                            ),
                        },
                    )
                    .await;
                }
                let mut language_siblings: HashMap<String, Vec<PostingLanguageVariant>> =
                    HashMap::new();
                for sibling in &board.jobs {
                    language_siblings
                        .entry(ExploreDedup::language_variant_key(&sibling.url))
                        .or_default()
                        .push(PostingLanguageVariant {
                            language: language_from_url(&sibling.url),
                            title: sibling.title.clone(),
                        });
                }
                for mut job in board.jobs {
                    if !filters.title_keeps(&job.title) {
                        continue;
                    }
                    if context.location_filter.is_some_and(|filter| {
                        !filter.keeps(&job.location, &job.url, &job.title, job.evidence.as_ref())
                    }) {
                        continue;
                    }
                    let Some(posted_at) = job.posted_at else {
                        summary.no_date += 1;
                        continue;
                    };
                    if posted_at < cutoff {
                        continue;
                    }
                    let language = language_from_url(&job.url);
                    let variant_key = ExploreDedup::language_variant_key(&job.url);
                    let siblings = language_siblings
                        .get(&variant_key)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    if context.suppression.has_seen_posting_with_language(
                        source,
                        &job.url,
                        language.as_deref(),
                        &job.title,
                        siblings,
                    ) || context.suppression.has_seen_request_posting(
                        &request_postings,
                        source,
                        &job.url,
                        language.as_deref(),
                        &job.title,
                        siblings,
                    ) || context.suppression.is_blacklisted(&job.company, &job.url)
                    {
                        continue;
                    }
                    if job.url.is_empty()
                        || job.title.is_empty()
                        || job.company.is_empty()
                        || seen_urls.contains(&job.url)
                    {
                        continue;
                    }
                    let role_candidate = CompanyRoleCandidate {
                        company: &job.company,
                        title: &job.title,
                        location: &job.location,
                        requisition_id: None,
                        language: language.as_deref(),
                        url: &job.url,
                    };
                    if context
                        .suppression
                        .has_seen_company_role_with_request(&request_company_roles, role_candidate)
                    {
                        continue;
                    }
                    context.suppression.record_request_posting(
                        &mut request_postings,
                        source,
                        &job.url,
                        language.as_deref(),
                        &job.title,
                    );
                    seen_urls.insert(job.url.clone());
                    context
                        .suppression
                        .record_request_company_role(&mut request_company_roles, role_candidate);
                    let posted_at = DateTime::<Utc>::from_timestamp_millis(posted_at)
                        .map(|date| date.format("%Y-%m-%d").to_string())
                        .unwrap_or_default();
                    let offer = DiscoveredOffer {
                        url: std::mem::take(&mut job.url),
                        company: job.company,
                        title: job.title.clone(),
                        location: job.location,
                        posted_at,
                        geography_evidence: context
                            .include_workplace_evidence
                            .then_some(job.evidence)
                            .flatten(),
                        ats: source.to_owned(),
                        source: format!("{source}-full"),
                        matched_keyword: filters.matched_keyword(&job.title),
                        fit: fit_for_title(&job.title, context.role_targets),
                    };
                    summary.matches += 1;
                    offers.push(offer.clone());
                    if !send_event(sender, ScanEvent::Offer { offer }).await {
                        tasks.abort_all();
                        summary.incomplete = true;
                        break;
                    }
                }
            }
            Ok((target, Err(message))) => {
                summary.unreachable += 1;
                summary.incomplete = true;
                let _ = send_event(
                    sender,
                    ScanEvent::Log {
                        line: format!("{source} {}: {message}", target.company),
                    },
                )
                .await;
            }
            Err(error) => {
                summary.unreachable += 1;
                summary.incomplete = true;
                let _ = send_event(
                    sender,
                    ScanEvent::Log {
                        line: format!("{source}: board task failed: {error}"),
                    },
                )
                .await;
            }
        }
        let _ = send_event(
            sender,
            ScanEvent::Progress {
                ats: source.to_owned(),
                scanned: summary.scanned,
                total: selected.len(),
                matches: summary.matches,
            },
        )
        .await;
    }
    if summary.cap_hit {
        summary.incomplete = true;
    }
    let _ = send_event(
        sender,
        ScanEvent::AtsDone {
            ats: source.to_owned(),
            unreachable: summary.unreachable,
        },
    )
    .await;
    summary
}

async fn scan_china_source(
    id: &str,
    request: &ChinaRequest,
    fetcher: &dyn ExploreFetcher,
) -> ChinaSourceResult {
    let mut result = ChinaSourceResult {
        id: id.to_owned(),
        state: "complete".to_owned(),
        reason: String::new(),
        offers: Vec::new(),
    };
    let filters = ExploreFilters {
        positive: request.positive.clone(),
        allow: request.allow.clone(),
        ..ExploreFilters::default()
    };
    let config = location_config(&filters);
    let location_filter = match LocationFilter::parse(Some(&config), None) {
        Ok(filter) => filter,
        Err(_) => {
            result.state = "failed".to_owned();
            result.reason = "source request failed or timed out".to_owned();
            return result;
        }
    };

    let mut jobs = Vec::new();
    let mut invalid = 0usize;
    let mut page_count = 0usize;
    for page in 1..=CHINA_PAGE_CAP {
        if page > 1 {
            tokio::time::sleep(china_page_delay(id)).await;
        }
        let mut attempt = 0;
        let fetched = loop {
            match fetch_china_page(id, page, fetcher).await {
                Ok(page_data) => {
                    if id == "meituan"
                        && page_data.jobs.is_empty()
                        && page_data.total > (page - 1) * CHINA_PAGE_SIZE
                        && attempt < 2
                    {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(1_500 * attempt as u64)).await;
                        continue;
                    }
                    break Ok(page_data);
                }
                Err(error) => break Err(error),
            }
        };
        let page_data = match fetched {
            Ok(page_data) => page_data,
            Err(_) => {
                result.state = if page_count == 0 {
                    "failed".to_owned()
                } else {
                    "incomplete".to_owned()
                };
                result.reason = if page_count == 0 {
                    "source request failed or returned invalid data".to_owned()
                } else {
                    "source request failed or timed out".to_owned()
                };
                break;
            }
        };
        page_count += 1;
        let total = page_data.total;
        let last_raw_count = page_data.raw_count;
        invalid += page_data.invalid;
        jobs.extend(page_data.jobs);

        if last_raw_count == 0 && total > (page - 1) * CHINA_PAGE_SIZE {
            result.state = "incomplete".to_owned();
            result.reason = "source stopped before reporting all postings".to_owned();
            break;
        }
        if total > CHINA_PAGE_CAP * CHINA_PAGE_SIZE {
            result.state = "incomplete".to_owned();
            result.reason = "page cap (10 pages) limits coverage".to_owned();
        }
        let more = if total > 0 {
            page * CHINA_PAGE_SIZE < total
        } else {
            last_raw_count >= CHINA_PAGE_SIZE
        };
        if !more {
            break;
        }
        if page == CHINA_PAGE_CAP {
            result.state = "incomplete".to_owned();
            result.reason = "page cap (10 pages) limits coverage".to_owned();
        }
    }

    let mut seen = HashSet::new();
    for job in jobs {
        if !filters.title_keeps(&job.title) {
            continue;
        }
        if location_filter.as_ref().is_some_and(|filter| {
            !filter.keeps(&job.location, &job.url, &job.title, job.evidence.as_ref())
        }) {
            continue;
        }
        let Some(key) = crate::posting_urls::canonical_job_key(&job.url)
            .or_else(|| crate::posting_urls::normalize_url(&job.url))
        else {
            invalid += 1;
            continue;
        };
        if !seen.insert(key) {
            continue;
        }
        let posted_at = job
            .posted_at
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .map(|date| date.format("%Y-%m-%d").to_string())
            .unwrap_or_default();
        result.offers.push(DiscoveredOffer {
            url: job.url,
            company: job.company,
            title: job.title,
            location: job.location,
            posted_at,
            geography_evidence: None,
            ats: id.to_owned(),
            source: id.to_owned(),
            matched_keyword: None,
            fit: None,
        });
    }
    if invalid > 0 && result.state != "failed" {
        result.state = "incomplete".to_owned();
        result.reason = format!(
            "source-data problem: {invalid} records missing company, title or posting identity"
        );
    }
    if page_count > 0 && result.state == "failed" {
        result.state = "incomplete".to_owned();
    }
    result
}

fn china_page_delay(id: &str) -> Duration {
    match id {
        "tencent" => Duration::from_millis(250),
        "bytedance" => Duration::from_millis(300),
        "meituan" => Duration::from_millis(400),
        _ => Duration::ZERO,
    }
}

async fn fetch_china_page(
    id: &str,
    page: usize,
    fetcher: &dyn ExploreFetcher,
) -> Result<ChinaPage, String> {
    let response = match id {
        "tencent" => {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("timestamp", &Utc::now().timestamp_millis().to_string())
                .append_pair("keyword", "")
                .append_pair("pageIndex", &page.to_string())
                .append_pair("pageSize", &CHINA_PAGE_SIZE.to_string())
                .append_pair("language", "zh-cn")
                .finish();
            let url = format!("https://careers.tencent.com/tencentcareer/api/post/Query?{query}");
            fetcher
                .get_json(&url, CHINA_REQUEST_TIMEOUT, CHINA_PAGE_BYTES)
                .await?
        }
        "bytedance" => {
            let headers = [
                ("accept", "application/json"),
                ("user-agent", CHINA_MACOS_USER_AGENT),
                ("referer", "https://jobs.bytedance.com/"),
            ];
            fetcher
                .post_json(
                    "https://jobs.bytedance.com/api/v1/search/job/posts",
                    &json!({"limit": CHINA_PAGE_SIZE, "offset": (page - 1) * CHINA_PAGE_SIZE}),
                    CHINA_REQUEST_TIMEOUT,
                    CHINA_PAGE_BYTES,
                    &headers,
                )
                .await?
        }
        "meituan" => {
            let body = json!({
                "page": {"pageNo": page, "pageSize": CHINA_PAGE_SIZE},
                "keywords": "",
                "jobShareType": "1",
                "jobType": [{"code": "3", "subCode": []}],
                "cityList": [],
                "department": [],
                "jfJgList": [],
                "typeCode": [],
                "specialCode": [],
            });
            fetcher
                .post_json(
                    "https://zhaopin.meituan.com/api/official/job/getJobList",
                    &body,
                    CHINA_REQUEST_TIMEOUT,
                    CHINA_PAGE_BYTES,
                    &[],
                )
                .await?
        }
        _ => return Err("unsupported China employer source".to_owned()),
    };
    parse_china_page(id, response)
}

fn parse_china_page(id: &str, response: Value) -> Result<ChinaPage, String> {
    let (rows, total) = match id {
        "tencent" => {
            let data = response
                .get("Data")
                .ok_or_else(|| "Source-data problem: unreadable listing response".to_owned())?;
            let rows = data
                .get("Posts")
                .and_then(Value::as_array)
                .ok_or_else(|| "Source-data problem: unreadable listing response".to_owned())?;
            (rows.clone(), china_total(data.get("Count"))?)
        }
        "bytedance" => {
            if response.get("code").and_then(Value::as_i64) != Some(0) {
                return Err("Source-data problem: unreadable listing response".to_owned());
            }
            let data = response
                .get("data")
                .ok_or_else(|| "Source-data problem: unreadable listing response".to_owned())?;
            let rows = data
                .get("job_post_list")
                .and_then(Value::as_array)
                .ok_or_else(|| "Source-data problem: unreadable listing response".to_owned())?;
            (rows.clone(), china_total(data.get("count"))?)
        }
        "meituan" => {
            let data = response
                .get("data")
                .ok_or_else(|| "Source-data problem: unreadable listing response".to_owned())?;
            let page = data
                .get("page")
                .ok_or_else(|| "Source-data problem: unreadable listing response".to_owned())?;
            let rows = data
                .get("list")
                .and_then(Value::as_array)
                .ok_or_else(|| "Source-data problem: unreadable listing response".to_owned())?;
            (rows.clone(), china_total(page.get("totalCount"))?)
        }
        _ => return Err("unsupported China employer source".to_owned()),
    };

    let mut jobs = Vec::new();
    let mut invalid = 0;
    for row in &rows {
        match map_china_job(id, row) {
            Some(job) => jobs.push(job),
            None => invalid += 1,
        }
    }
    Ok(ChinaPage {
        total,
        raw_count: rows.len(),
        invalid,
        jobs,
    })
}

fn china_total(value: Option<&Value>) -> Result<usize, String> {
    let number = match value {
        Some(Value::Null) => Some(0.0),
        Some(Value::Bool(value)) => Some(if *value { 1.0 } else { 0.0 }),
        Some(Value::Number(value)) => value.as_f64(),
        Some(Value::String(value)) => value.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|number| number.is_finite() && *number >= 0.0)
    .ok_or_else(|| "Source-data problem: unreadable listing response".to_owned())?;
    Ok(number.min(usize::MAX as f64) as usize)
}

fn map_china_job(id: &str, row: &Value) -> Option<JobPosting> {
    let (company, title, url, location, posted_at) = match id {
        "tencent" => {
            let title = string_at(row, "RecruitPostName").trim().to_owned();
            let url = row
                .get("PostURL")
                .and_then(Value::as_str)
                .and_then(absolute_http_url)
                .or_else(|| {
                    let id = row.get("PostId")?;
                    let id = safe_integer_or_string(id)?;
                    Some(format!(
                        "https://careers.tencent.com/jobdesc.html?postId={}",
                        encode_uri_component(&id)
                    ))
                })?;
            let location = [
                value_text(row.get("CountryName")),
                value_text(row.get("LocationName")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("-");
            let posted_at = parse_china_date(row.get("LastUpdateTime").and_then(Value::as_str));
            ("Tencent", title, url, location, posted_at)
        }
        "bytedance" => {
            let title = string_at(row, "title").trim().to_owned();
            let id_value = row.get("id")?;
            if id_value.is_null() || id_value.as_str() == Some("") {
                return None;
            }
            let id = value_to_string(id_value)?;
            let url = format!(
                "https://jobs.bytedance.com/experienced/position/{}/detail",
                encode_uri_component(&id)
            );
            let location = row
                .get("city_list")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|city| value_text(city.get("name")))
                .collect::<Vec<_>>()
                .join("/");
            let posted_at = row
                .get("publish_time")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .map(|value| value as i64);
            ("ByteDance", title, url, location, posted_at)
        }
        "meituan" => {
            let title = string_at(row, "name").trim().to_owned();
            let id_value = row.get("jobUnionId")?;
            if id_value.is_null() || id_value.as_str() == Some("") {
                return None;
            }
            let id = value_to_string(id_value)?;
            let url = format!(
                "https://zhaopin.meituan.com/web/position/detail?jobUnionId={}",
                encode_uri_component(&id)
            );
            let location = china_name_list(row.get("cityList")).join("/");
            let posted_at = meituan_epoch(
                row.get("refreshTime")
                    .filter(|value| !value.is_null())
                    .or_else(|| row.get("firstPostTime")),
            );
            ("Meituan", title, url, location, posted_at)
        }
        _ => return None,
    };
    if title.is_empty() || absolute_http_url(&url).is_none() {
        return None;
    }
    Some(JobPosting {
        title,
        url,
        company: company.to_owned(),
        location,
        posted_at,
        evidence: None,
    })
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn safe_integer_or_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        Value::Number(value) => {
            if let Some(number) = value.as_i64()
                && number.unsigned_abs() <= 9_007_199_254_740_991
            {
                return Some(number.to_string());
            }
            value
                .as_u64()
                .filter(|number| *number <= 9_007_199_254_740_991)
                .map(|number| number.to_string())
        }
        _ => None,
    }
}

fn absolute_http_url(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(url.to_string())
}

fn encode_uri_component(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            output.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(output, "%{byte:02X}");
        }
    }
    output
}

fn value_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if !js_truthy(value) {
        return None;
    }
    value_to_string(value)
}

fn china_name_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            Value::String(value) => (!value.is_empty()).then(|| value.clone()),
            Value::Object(_) => value_text(item.get("name")),
            _ => None,
        })
        .collect()
}

fn parse_china_date(value: Option<&str>) -> Option<i64> {
    static DATE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(\d{4})年(\d{1,2})月(\d{1,2})日").expect("valid Chinese date")
    });
    let captures = DATE.captures(value?)?;
    let year = captures.get(1)?.as_str().parse::<i32>().ok()?;
    let month = captures.get(2)?.as_str().parse::<u32>().ok()?;
    let day = captures.get(3)?.as_str().parse::<u32>().ok()?;
    chrono::NaiveDate::from_ymd_opt(year, month, day)?
        .and_hms_opt(0, 0, 0)?
        .and_utc()
        .timestamp_millis()
        .into()
}

fn meituan_epoch(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(value) => {
            let number = value.as_f64()?;
            if !number.is_finite() {
                return None;
            }
            let millis = if number > 1_000_000_000_000.0 {
                number
            } else {
                number * 1000.0
            };
            Some(millis as i64)
        }
        Value::String(value) => chrono::DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|date| date.timestamp_millis())
            .or_else(|| {
                chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
                    .ok()
                    .map(|date| date.and_utc().timestamp_millis())
            })
            .or_else(|| {
                chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                    .ok()
                    .and_then(|date| date.and_hms_opt(0, 0, 0))
                    .map(|date| date.and_utc().timestamp_millis())
            }),
        _ => None,
    }
}

#[cfg(test)]
async fn fetch_board(
    source: &str,
    target: &BoardTarget,
    fetcher: &dyn ExploreFetcher,
    cutoff: i64,
    now_ms: i64,
    location_hints: Option<&WorkdayLocationHints>,
) -> Result<BoardResult, String> {
    let workday_retry = WorkdayRetryCoordinator::new();
    fetch_board_with_retry(
        source,
        target,
        fetcher,
        cutoff,
        now_ms,
        location_hints,
        &workday_retry,
    )
    .await
}

async fn fetch_board_with_retry(
    source: &str,
    target: &BoardTarget,
    fetcher: &dyn ExploreFetcher,
    cutoff: i64,
    now_ms: i64,
    location_hints: Option<&WorkdayLocationHints>,
    workday_retry: &WorkdayRetryCoordinator,
) -> Result<BoardResult, String> {
    match source {
        "greenhouse" => {
            let url = format!(
                "https://boards-api.greenhouse.io/v1/boards/{}/jobs?content=true",
                target.slug
            );
            match fetcher
                .get_greenhouse_list_json(&url, Duration::from_secs(60), MAX_BOARD_BYTES)
                .await
            {
                Ok(response) => Ok(BoardResult {
                    jobs: map_greenhouse(&target.company, &response)?,
                    truncated: false,
                }),
                Err(error) if error.contains("exceeded maxBytes") => {
                    // Legacy Greenhouse retries an oversized content response
                    // without inline descriptions, then fetches selected job
                    // details. The Rust scan retains list results and reports
                    // the lost description coverage until detail reads land.
                    let fallback = format!(
                        "https://boards-api.greenhouse.io/v1/boards/{}/jobs",
                        target.slug
                    );
                    let response = fetcher
                        .get_greenhouse_list_json(
                            &fallback,
                            Duration::from_secs(30),
                            MAX_BOARD_BYTES,
                        )
                        .await?;
                    let office_map = if greenhouse_needs_office_map(&response) {
                        let offices_url = format!(
                            "https://boards-api.greenhouse.io/v1/boards/{}/offices",
                            target.slug
                        );
                        fetcher
                            .get_json_once(&offices_url, Duration::from_secs(60), MAX_BOARD_BYTES)
                            .await
                            .ok()
                            .map(|offices| greenhouse_office_map(&offices))
                    } else {
                        None
                    };
                    Ok(BoardResult {
                        jobs: map_greenhouse_with_office_map(
                            &target.company,
                            &response,
                            office_map.as_ref(),
                        )?,
                        truncated: true,
                    })
                }
                Err(error) => Err(error),
            }
        }
        "lever" => fetch_lever(target, fetcher, now_ms).await,
        "ashby" => {
            let url = format!(
                "https://api.ashbyhq.com/posting-api/job-board/{}?includeCompensation=true",
                target.slug
            );
            match fetcher
                .get_ashby_json(&url, BOARD_TIMEOUT, MAX_BOARD_BYTES)
                .await
            {
                Ok(response) => Ok(BoardResult {
                    jobs: map_ashby(&target.company, &response, now_ms)?,
                    truncated: false,
                }),
                Err(error) if error.contains("exceeded maxBytes") => {
                    let embed = format!(
                        "https://jobs.ashbyhq.com/{}?embed=js",
                        encode_uri_component(&target.slug)
                    );
                    let html = fetcher
                        .get_text(&embed, BOARD_TIMEOUT, MAX_BOARD_BYTES)
                        .await?;
                    Ok(BoardResult {
                        jobs: map_ashby_embed(&target.company, &target.slug, &html, now_ms)?,
                        // Ashby's embed listing omits dates and descriptions. The board remains
                        // readable, but the normal Explore date gate cannot include its rows.
                        truncated: true,
                    })
                }
                Err(error) => Err(error),
            }
        }
        "workday" => {
            fetch_workday(
                target,
                fetcher,
                cutoff,
                now_ms,
                location_hints,
                workday_retry,
            )
            .await
        }
        _ => Err("unsupported ATS source".to_owned()),
    }
}

async fn fetch_lever(
    target: &BoardTarget,
    fetcher: &dyn ExploreFetcher,
    now_ms: i64,
) -> Result<BoardResult, String> {
    let mut page_size = LEVER_PAGE_SIZE;
    let mut request_count = 0;
    let mut offset = 0;
    let mut total_bytes = 0usize;
    let mut all = Vec::new();
    let mut ended = false;
    let mut truncated = false;
    while all.len() < LEVER_MAX_POSTINGS && request_count < LEVER_MAX_REQUESTS {
        if request_count > 0 {
            tokio::time::sleep(LEVER_PAGE_DELAY).await;
        }
        let url = format!(
            "https://api.lever.co/v0/postings/{}?limit={page_size}&skip={offset}",
            target.slug
        );
        request_count += 1;
        let response = match fetcher
            .get_json(&url, BOARD_TIMEOUT, LEVER_PAGE_BYTES)
            .await
        {
            Ok(response) => response,
            Err(error)
                if error.contains("exceeded maxBytes") && page_size > LEVER_MIN_PAGE_SIZE =>
            {
                page_size = (page_size / 2).max(LEVER_MIN_PAGE_SIZE);
                continue;
            }
            Err(error) if offset == 0 => return Err(error),
            Err(_) => {
                truncated = true;
                break;
            }
        };
        let Some(page) = response.as_array() else {
            if offset == 0 {
                return Err("lever: unexpected response; expected a postings array".to_owned());
            }
            truncated = true;
            break;
        };
        if page.len() > page_size {
            if offset == 0 {
                return Err(format!(
                    "lever: response returned {} postings for limit={page_size}",
                    page.len()
                ));
            }
            truncated = true;
            break;
        }
        let page_bytes = serde_json::to_vec(page)
            .map_err(|error| error.to_string())?
            .len();
        if total_bytes.saturating_add(page_bytes) > LEVER_TOTAL_BYTES {
            truncated = true;
            break;
        }
        let count = page.len();
        total_bytes += page_bytes;
        all.extend(page.iter().cloned());
        offset += count;
        if count < page_size {
            ended = true;
            break;
        }
        if offset >= LEVER_MAX_POSTINGS || total_bytes >= LEVER_TOTAL_BYTES {
            truncated = true;
            break;
        }
    }
    if !ended
        && !truncated
        && (all.len() >= LEVER_MAX_POSTINGS || request_count >= LEVER_MAX_REQUESTS)
    {
        truncated = true;
    }
    let jobs = map_lever(&target.company, &Value::Array(all), now_ms)?;
    Ok(BoardResult { jobs, truncated })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkdayStopReason {
    Complete,
    EarlyStop,
    NoDateSkip,
    FetchError,
    Cap,
    Budget,
}

struct WorkdayQuery {
    jobs: Vec<JobPosting>,
    facets: Vec<Value>,
    clamped: bool,
    stop_reason: WorkdayStopReason,
}

enum WorkdayQueryError {
    Fetch(String),
    Budget,
}

#[derive(Clone)]
struct WorkdayFacetValue {
    id: String,
    descriptor: String,
    count: usize,
}

struct WorkdaySplitFacet {
    parameter: String,
    values: Vec<WorkdayFacetValue>,
    location_scoped: bool,
}

enum WorkdaySplitWork {
    Query {
        result: WorkdayQuery,
        applied: Map<String, Value>,
        depth: usize,
        excluded: HashSet<String>,
    },
    Slice {
        applied: Map<String, Value>,
        depth: usize,
        excluded: HashSet<String>,
    },
}

fn workday_count(value: Option<&Value>) -> Option<usize> {
    let number = value?.as_number()?;
    if let Some(integer) = number.as_u64() {
        return usize::try_from(integer).ok();
    }
    let float = number.as_f64()?;
    if !float.is_finite() || float < 0.0 || float.fract() != 0.0 || float >= usize::MAX as f64 {
        return None;
    }
    Some(float as usize)
}

fn workday_facet_coverage(facet: &Value) -> Option<usize> {
    let values = facet.get("values")?.as_array()?;
    let mut total = 0usize;
    let mut counted = 0usize;
    for value in values {
        let Some(count) = workday_count(value.get("count")) else {
            continue;
        };
        total = total.saturating_add(count);
        counted += 1;
    }
    (counted > 0).then_some(total)
}

fn workday_true_total_from_facets(facets: &[Value], excluded: &HashSet<String>) -> Option<usize> {
    facets
        .iter()
        .filter(|facet| {
            facet
                .get("facetParameter")
                .and_then(Value::as_str)
                .is_none_or(|parameter| !excluded.contains(parameter))
        })
        .filter_map(workday_facet_coverage)
        .max()
}

fn workday_median_facet_coverage(facets: &[Value], excluded: &HashSet<String>) -> Option<f64> {
    let mut coverage: Vec<usize> = facets
        .iter()
        .filter(|facet| {
            facet
                .get("facetParameter")
                .and_then(Value::as_str)
                .is_none_or(|parameter| !excluded.contains(parameter))
        })
        .filter_map(workday_facet_coverage)
        .filter(|value| *value > 0)
        .collect();
    coverage.sort_unstable();
    if coverage.is_empty() {
        return None;
    }
    let middle = coverage.len() / 2;
    if coverage.len() % 2 == 1 {
        Some(coverage[middle] as f64)
    } else {
        Some((coverage[middle - 1] as f64 + coverage[middle] as f64) / 2.0)
    }
}

fn workday_facet_accounts_for_total(
    total: usize,
    facets: &[Value],
    excluded: &HashSet<String>,
) -> bool {
    if total == 0 || total >= WORKDAY_OFFSET_LIMIT {
        return false;
    }
    let tolerance = ((total as f64) * 0.01).round().max(1.0) as usize;
    facets.iter().any(|facet| {
        let not_excluded = facet
            .get("facetParameter")
            .and_then(Value::as_str)
            .is_none_or(|parameter| !excluded.contains(parameter));
        not_excluded
            && workday_facet_coverage(facet)
                .is_some_and(|coverage| coverage.abs_diff(total) <= tolerance)
    })
}

fn workday_is_clamped(
    total: Option<usize>,
    facets: &[Value],
    applied: &Map<String, Value>,
) -> bool {
    let Some(total) = total.filter(|total| *total <= WORKDAY_OFFSET_LIMIT) else {
        return false;
    };
    let excluded: HashSet<String> = applied.keys().cloned().collect();
    if workday_facet_accounts_for_total(total, facets, &excluded) {
        return false;
    }
    workday_true_total_from_facets(facets, &excluded)
        .is_some_and(|facet_total| facet_total > WORKDAY_OFFSET_LIMIT)
}

fn workday_location_score(descriptor: &str, hints: &WorkdayLocationHints) -> i8 {
    let text = descriptor.trim().to_lowercase();
    if text.is_empty() {
        return -1;
    }
    let always_allow: Vec<String> = hints
        .always_allow
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    let allow: Vec<String> = hints
        .allow
        .iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    let block: Vec<String> = hints
        .block
        .iter()
        .chain(&hints.block_hard)
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    let always_matches = always_allow.iter().any(|term| text.contains(term));
    if block.iter().any(|term| text.contains(term)) && !always_matches {
        return -1;
    }
    if always_matches {
        return 3;
    }
    if allow.iter().any(|term| text.contains(term)) {
        return 2;
    }
    0
}

fn workday_facet_is_location(parameter: &str, descriptor: &str) -> bool {
    let identity = format!("{parameter} {descriptor}").to_lowercase();
    [
        "location",
        "country",
        "region",
        "state",
        "province",
        "city",
        "remote",
        "geography",
        "geo",
    ]
    .iter()
    .any(|hint| identity.contains(hint))
}

fn choose_workday_split_facet(
    facets: &[Value],
    excluded: &HashSet<String>,
    location_hints: Option<&WorkdayLocationHints>,
) -> Option<WorkdaySplitFacet> {
    let median = workday_median_facet_coverage(facets, excluded);
    let mut generic_best: Option<(String, Vec<WorkdayFacetValue>, usize)> = None;
    let mut location_candidates: Vec<(String, Vec<WorkdayFacetValue>)> = Vec::new();

    for facet in facets {
        let Some(parameter) = facet
            .get("facetParameter")
            .and_then(Value::as_str)
            .filter(|parameter| !parameter.is_empty())
        else {
            continue;
        };
        if excluded.contains(parameter) {
            continue;
        }
        let Some(values) = facet.get("values").and_then(Value::as_array) else {
            continue;
        };
        let values: Vec<WorkdayFacetValue> = values
            .iter()
            .filter_map(|value| {
                let id = value
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())?;
                Some(WorkdayFacetValue {
                    id: id.to_owned(),
                    descriptor: value
                        .get("descriptor")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    count: workday_count(value.get("count"))?,
                })
            })
            .collect();
        if values.len() < 2 {
            continue;
        }

        let coverage = values
            .iter()
            .fold(0usize, |total, value| total.saturating_add(value.count));
        let largest = values.iter().map(|value| value.count).max().unwrap_or(0);
        let clears_generic_coverage_floor = median.is_none_or(|median| {
            coverage as f64
                >= median.min(WORKDAY_OFFSET_LIMIT as f64) * WORKDAY_MIN_SPLIT_FACET_COVERAGE
        });
        if clears_generic_coverage_floor
            && generic_best
                .as_ref()
                .is_none_or(|(_, best_values, best_largest)| {
                    largest < *best_largest
                        || (largest == *best_largest && values.len() > best_values.len())
                })
        {
            generic_best = Some((parameter.to_owned(), values.clone(), largest));
        }

        if let Some(hints) = location_hints
            && workday_facet_is_location(
                parameter,
                facet
                    .get("descriptor")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
        {
            let mut matching: Vec<(i8, WorkdayFacetValue)> = values
                .into_iter()
                .filter_map(|value| {
                    let score = workday_location_score(&value.descriptor, hints);
                    (score > 0).then_some((score, value))
                })
                .collect();
            matching.sort_by(|(left_score, left), (right_score, right)| {
                right_score
                    .cmp(left_score)
                    .then_with(|| right.count.cmp(&left.count))
            });
            let matching: Vec<WorkdayFacetValue> =
                matching.into_iter().map(|(_, value)| value).collect();
            if !matching.is_empty() {
                location_candidates.push((parameter.to_owned(), matching));
            }
        }
    }

    if !location_candidates.is_empty() {
        location_candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.1.len()));
        let (parameter, values) = location_candidates.remove(0);
        return Some(WorkdaySplitFacet {
            parameter,
            values,
            location_scoped: true,
        });
    }
    generic_best.map(|(parameter, values, _)| WorkdaySplitFacet {
        parameter,
        values,
        location_scoped: false,
    })
}

fn workday_split_under_covers_board(
    split: &WorkdaySplitFacet,
    facets: &[Value],
    applied: &Map<String, Value>,
) -> bool {
    if split.location_scoped {
        return false;
    }
    let excluded: HashSet<String> = applied.keys().cloned().collect();
    let Some(true_total) = workday_true_total_from_facets(facets, &excluded) else {
        return false;
    };
    let chosen_coverage = split
        .values
        .iter()
        .fold(0usize, |total, value| total.saturating_add(value.count));
    let others: Vec<usize> = facets
        .iter()
        .filter(|facet| {
            facet
                .get("facetParameter")
                .and_then(Value::as_str)
                .is_none_or(|parameter| {
                    parameter != split.parameter && !excluded.contains(parameter)
                })
        })
        .filter_map(workday_facet_coverage)
        .collect();
    let spread = match (others.iter().min(), others.iter().max()) {
        (Some(minimum), Some(maximum)) => maximum.saturating_sub(*minimum),
        _ => 0,
    };
    true_total.saturating_sub(chosen_coverage) > spread
}

fn workday_page_is_past_window(jobs: &[JobPosting], cutoff: i64) -> bool {
    jobs.iter()
        .filter_map(|job| job.posted_at)
        .min()
        .is_some_and(|oldest| oldest < cutoff.saturating_sub(WORKDAY_EARLY_STOP_MARGIN_MS))
}

struct WorkdayQueryContext<'a> {
    target: &'a BoardTarget,
    fetcher: &'a dyn ExploreFetcher,
    retry: &'a WorkdayRetryCoordinator,
    endpoint: &'a str,
    headers: &'a [(&'a str, &'a str)],
    cutoff: i64,
    now_ms: i64,
    deadline: Instant,
    page_budget: usize,
    pages_spent: usize,
}

async fn run_workday_query(
    context: &mut WorkdayQueryContext<'_>,
    applied: &Map<String, Value>,
) -> Result<WorkdayQuery, WorkdayQueryError> {
    if context.pages_spent >= context.page_budget {
        return Err(WorkdayQueryError::Budget);
    }
    if context
        .deadline
        .saturating_duration_since(Instant::now())
        .is_zero()
    {
        return Err(WorkdayQueryError::Budget);
    }

    context.pages_spent += 1;
    let first_body = json!({
        "limit": WORKDAY_PAGE_SIZE,
        "offset": 0,
        "searchText": "",
        "appliedFacets": applied.clone(),
    });
    let first = context
        .retry
        .run(context.endpoint, context.deadline, || {
            let timeout =
                BOARD_TIMEOUT.min(context.deadline.saturating_duration_since(Instant::now()));
            context.fetcher.post_workday_json(
                context.endpoint,
                &first_body,
                timeout,
                MAX_BOARD_BYTES,
                context.headers,
            )
        })
        .await
        .map_err(WorkdayQueryError::Fetch)?;
    let mut jobs =
        map_workday(context.target, &first, context.now_ms).map_err(WorkdayQueryError::Fetch)?;
    let raw_first_count = first
        .get("jobPostings")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let total = workday_count(first.get("total"));
    let facets: Vec<Value> = first
        .get("facets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut pages_to_fetch = total.map_or_else(
        || {
            if raw_first_count >= WORKDAY_PAGE_SIZE {
                WORKDAY_MAX_PAGES
            } else {
                1
            }
        },
        |total| total.saturating_add(WORKDAY_PAGE_SIZE - 1) / WORKDAY_PAGE_SIZE,
    );
    pages_to_fetch = pages_to_fetch.clamp(1, WORKDAY_MAX_PAGES);

    let mut stop_reason = WorkdayStopReason::Complete;
    if workday_page_is_past_window(&jobs, context.cutoff) {
        stop_reason = WorkdayStopReason::EarlyStop;
    }
    let saw_any_dated = jobs.iter().any(|job| job.posted_at.is_some());
    if stop_reason == WorkdayStopReason::Complete && !saw_any_dated && !jobs.is_empty() {
        stop_reason = WorkdayStopReason::NoDateSkip;
    }
    let initially_clamped =
        stop_reason == WorkdayStopReason::Complete && workday_is_clamped(total, &facets, applied);

    let mut pages_fetched = 1usize;
    let mut last_raw_count = raw_first_count;
    while stop_reason == WorkdayStopReason::Complete && pages_fetched < pages_to_fetch {
        if context.pages_spent >= context.page_budget || Instant::now() >= context.deadline {
            stop_reason = WorkdayStopReason::Budget;
            break;
        }
        tokio::time::sleep(WORKDAY_PAGE_DELAY).await;
        if context.pages_spent >= context.page_budget || Instant::now() >= context.deadline {
            stop_reason = WorkdayStopReason::Budget;
            break;
        }
        let offset = pages_fetched.saturating_mul(WORKDAY_PAGE_SIZE);
        let body = json!({
            "limit": WORKDAY_PAGE_SIZE,
            "offset": offset,
            "searchText": "",
            "appliedFacets": applied.clone(),
        });
        context.pages_spent += 1;
        let response = match context
            .retry
            .run(context.endpoint, context.deadline, || {
                let timeout =
                    BOARD_TIMEOUT.min(context.deadline.saturating_duration_since(Instant::now()));
                context.fetcher.post_workday_json(
                    context.endpoint,
                    &body,
                    timeout,
                    MAX_BOARD_BYTES,
                    context.headers,
                )
            })
            .await
        {
            Ok(response) => response,
            Err(_) => {
                stop_reason = WorkdayStopReason::FetchError;
                break;
            }
        };
        let page_jobs = match map_workday(context.target, &response, context.now_ms) {
            Ok(jobs) => jobs,
            Err(_) => {
                stop_reason = WorkdayStopReason::FetchError;
                break;
            }
        };
        last_raw_count = response
            .get("jobPostings")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        jobs.extend(page_jobs.iter().cloned());
        pages_fetched += 1;
        if total.is_none() && last_raw_count < WORKDAY_PAGE_SIZE {
            break;
        }
        if workday_page_is_past_window(&page_jobs, context.cutoff) {
            stop_reason = WorkdayStopReason::EarlyStop;
            break;
        }
    }

    if stop_reason == WorkdayStopReason::Complete
        && pages_fetched == pages_to_fetch
        && pages_to_fetch == WORKDAY_MAX_PAGES
        && last_raw_count >= WORKDAY_PAGE_SIZE
    {
        stop_reason = WorkdayStopReason::Cap;
    }
    let clamped = initially_clamped && stop_reason != WorkdayStopReason::EarlyStop;
    Ok(WorkdayQuery {
        jobs,
        facets,
        clamped,
        stop_reason,
    })
}

async fn fetch_workday(
    target: &BoardTarget,
    fetcher: &dyn ExploreFetcher,
    cutoff: i64,
    now_ms: i64,
    location_hints: Option<&WorkdayLocationHints>,
    retry: &WorkdayRetryCoordinator,
) -> Result<BoardResult, String> {
    let tenant = target.tenant.as_deref().unwrap_or_default();
    let instance = target.instance.as_deref().unwrap_or_default();
    let site = target.site.as_deref().unwrap_or_default();
    let host = format!("{tenant}.{instance}.myworkdayjobs.com");
    let endpoint = format!("https://{host}/wday/cxs/{tenant}/{site}/jobs");
    let origin = format!("https://{host}");
    let referer = format!("{origin}/");
    let headers = [
        (
            "user-agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        ),
        ("accept-language", "en-US,en;q=0.9"),
        ("origin", origin.as_str()),
        ("referer", referer.as_str()),
    ];
    let deadline = Instant::now() + WORKDAY_SOFT_BUDGET;
    let page_budget = WORKDAY_MAX_PAGES.saturating_mul(WORKDAY_SPLIT_PAGE_BUDGET_FACTOR);
    let mut query_context = WorkdayQueryContext {
        target,
        fetcher,
        retry,
        endpoint: &endpoint,
        headers: &headers,
        cutoff,
        now_ms,
        deadline,
        page_budget,
        pages_spent: 0,
    };
    let empty_applied = Map::new();
    let root = run_workday_query(&mut query_context, &empty_applied)
        .await
        .map_err(|error| match error {
            WorkdayQueryError::Fetch(message) => message,
            WorkdayQueryError::Budget => {
                "workday: board time budget expired before its first page".to_owned()
            }
        })?;

    if !root.clamped {
        let truncated = matches!(
            root.stop_reason,
            WorkdayStopReason::FetchError | WorkdayStopReason::Cap | WorkdayStopReason::Budget
        );
        return Ok(BoardResult {
            jobs: root.jobs,
            truncated,
        });
    }

    let mut seen = HashSet::new();
    let mut jobs = Vec::new();
    let mut incomplete = false;
    let mut work = vec![WorkdaySplitWork::Query {
        result: root,
        applied: empty_applied,
        depth: 0,
        excluded: HashSet::new(),
    }];
    let mut slices_spent = 0usize;

    while let Some(item) = work.pop() {
        match item {
            WorkdaySplitWork::Query {
                result,
                applied,
                depth,
                excluded,
            } => {
                for job in result.jobs {
                    if seen.insert(job.url.clone()) {
                        jobs.push(job);
                    }
                }
                if matches!(
                    result.stop_reason,
                    WorkdayStopReason::FetchError | WorkdayStopReason::Budget
                ) || (result.stop_reason == WorkdayStopReason::Cap && !result.clamped)
                {
                    incomplete = true;
                }
                if !result.clamped {
                    continue;
                }
                if depth >= WORKDAY_MAX_SPLIT_DEPTH {
                    incomplete = true;
                    continue;
                }
                let Some(split) =
                    choose_workday_split_facet(&result.facets, &excluded, location_hints)
                else {
                    incomplete = true;
                    continue;
                };
                if workday_split_under_covers_board(&split, &result.facets, &applied) {
                    incomplete = true;
                }
                for value in split.values.into_iter().rev() {
                    let mut next_applied = applied.clone();
                    next_applied.insert(split.parameter.clone(), json!([value.id]));
                    let mut next_excluded = excluded.clone();
                    next_excluded.insert(split.parameter.clone());
                    work.push(WorkdaySplitWork::Slice {
                        applied: next_applied,
                        depth: depth + 1,
                        excluded: next_excluded,
                    });
                }
            }
            WorkdaySplitWork::Slice {
                applied,
                depth,
                excluded,
            } => {
                if slices_spent >= WORKDAY_MAX_SPLIT_SLICES
                    || query_context.pages_spent >= query_context.page_budget
                    || Instant::now() >= deadline
                {
                    incomplete = true;
                    break;
                }
                slices_spent += 1;
                tokio::time::sleep(WORKDAY_PAGE_DELAY).await;
                match run_workday_query(&mut query_context, &applied).await {
                    Ok(result) => work.push(WorkdaySplitWork::Query {
                        result,
                        applied,
                        depth,
                        excluded,
                    }),
                    Err(WorkdayQueryError::Fetch(_)) => incomplete = true,
                    Err(WorkdayQueryError::Budget) => {
                        incomplete = true;
                        break;
                    }
                }
            }
        }
    }

    Ok(BoardResult {
        jobs,
        truncated: incomplete,
    })
}

fn clamp_number(value: &Value, min: i64, max: i64, fallback: i64) -> i64 {
    let number = match value {
        Value::Null => Some(0.0),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        Value::Number(value) => value.as_f64(),
        Value::String(value) if value.trim().is_empty() => Some(0.0),
        Value::String(value) => value.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(number) = number.filter(|number| number.is_finite()) else {
        return fallback;
    };
    // ECMAScript Math.round rounds exact halves toward positive infinity.
    (number + 0.5).floor().clamp(min as f64, max as f64) as i64
}

fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Array(values) => values.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn clean_chips(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let values = match value {
        Value::Array(values) => values.as_slice(),
        _ => std::slice::from_ref(value),
    };
    let mut output = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        let Some(value) = value.as_str() else {
            continue;
        };
        let chip = value.trim();
        if chip.is_empty() || !chip.chars().any(char::is_alphanumeric) {
            continue;
        }
        let key = chip.nfkc().collect::<String>().to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        output.push(chip.to_owned());
        if output.len() >= 512 {
            break;
        }
    }
    output
}

fn location_config(filters: &ExploreFilters) -> YamlValue {
    let mut location = Map::new();
    location.insert("allow".into(), json!(filters.allow));
    location.insert("block".into(), json!(filters.block));
    location.insert("block_hard".into(), json!(filters.block_hard));
    location.insert("always_allow".into(), json!(filters.always_allow));
    serde_yaml_ng::from_str::<YamlValue>(&Value::Object(location).to_string())
        .unwrap_or(YamlValue::Null)
}

fn load_profile_targets(data_root: &Path, override_path: Option<&Path>) -> Vec<String> {
    let file = profile::profile_path(data_root, override_path);
    let Ok(bytes) = fs::read(file) else {
        return Vec::new();
    };
    let source = storage::decode_utf8_lossy(&bytes);
    let Ok(profile) = profile::parse_yaml(&source) else {
        return Vec::new();
    };
    let Some(target_roles) = yaml_get(&profile, "target_roles") else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    if let Some(primary) = yaml_get(target_roles, "primary").and_then(YamlValue::as_sequence) {
        targets.extend(
            primary
                .iter()
                .filter_map(YamlValue::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        );
    }
    if let Some(archetypes) = yaml_get(target_roles, "archetypes").and_then(YamlValue::as_sequence)
    {
        targets.extend(archetypes.iter().filter_map(|item| {
            yaml_get(item, "name")
                .and_then(YamlValue::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        }));
    }
    targets
}

fn yaml_get<'a>(value: &'a YamlValue, name: &str) -> Option<&'a YamlValue> {
    value.as_mapping()?.get(YamlValue::String(name.to_owned()))
}

fn fold_title(text: &str) -> String {
    let lowered = text.to_lowercase();
    let mut folded = String::new();
    for character in lowered.nfd() {
        if !unicode_normalization::char::is_combining_mark(character) {
            folded.push(character);
        }
    }
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_word_char(character: char) -> bool {
    let point = character as u32;
    let cjk = (0x3400..=0x9fff).contains(&point)
        || (0x3040..=0x30ff).contains(&point)
        || (0xac00..=0xd7af).contains(&point);
    !cjk && (character.is_alphanumeric()
        || unicode_normalization::char::is_combining_mark(character)
        || character == '_')
}

fn boundary_match(text: &str, term: &str, suffix_boundary: bool) -> bool {
    if term.is_empty() {
        return false;
    }
    text.match_indices(term).any(|(index, _)| {
        let before = text[..index].chars().next_back();
        let after = text[index + term.len()..].chars().next();
        before.is_none_or(|character| !is_word_char(character))
            && (!suffix_boundary || after.is_none_or(|character| !is_word_char(character)))
    })
}

fn keyword_match(keyword: &str, folded_title: &str) -> bool {
    let keyword = fold_title(keyword).trim().to_owned();
    if let Some(term) = keyword.strip_prefix("word:") {
        return boundary_match(folded_title, term.trim(), true);
    }
    if let Some(term) = keyword.strip_prefix("stem:") {
        return boundary_match(folded_title, term.trim(), false);
    }
    let short_acronym = keyword.len() >= 2
        && keyword.len() <= 3
        && keyword
            .chars()
            .all(|character| character.is_ascii_lowercase());
    if short_acronym {
        boundary_match(folded_title, &keyword, true)
    } else {
        folded_title.contains(&keyword)
    }
}

fn positive_keyword_matches(keyword: &str, folded_title: &str) -> bool {
    let keyword = fold_title(keyword);
    if !keyword.contains(" + ") {
        return keyword_match(&keyword, folded_title);
    }
    keyword
        .split(" + ")
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .all(|term| keyword_match(term, folded_title))
}

fn negative_keyword_matches(keyword: &str, folded_title: &str) -> bool {
    let keyword = fold_title(keyword);
    if let Some((veto, exceptions)) = keyword.split_once(" unless ") {
        let veto = keyword_match(veto.trim(), folded_title);
        let exceptions = exceptions
            .split('|')
            .map(str::trim)
            .filter(|term| !term.is_empty())
            .any(|term| keyword_match(term, folded_title));
        veto && !exceptions
    } else {
        keyword_match(&keyword, folded_title)
    }
}

fn fit_for_title(title: &str, targets: &[String]) -> Option<Fit> {
    static TOKEN_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"[\p{L}\p{N}+#.]+").expect("valid title fit token pattern")
    });
    const SENIORITY: &[&str] = &[
        "junior",
        "jr",
        "mid",
        "middle",
        "senior",
        "sr",
        "staff",
        "principal",
        "lead",
        "head",
        "chief",
        "associate",
        "assistant",
        "intern",
        "internship",
        "entry",
        "level",
        "ii",
        "iii",
        "iv",
    ];
    let tokens = |input: &str| {
        TOKEN_RE
            .find_iter(&input.to_lowercase())
            .map(|found| found.as_str().trim_end_matches('.').to_owned())
            .filter(|token| token.chars().count() > 1 && !SENIORITY.contains(&token.as_str()))
            .collect::<HashSet<_>>()
    };
    let title_tokens = tokens(title);
    if title_tokens.is_empty() {
        return None;
    }
    let mut best: Option<f64> = None;
    for target in targets {
        let target_tokens = tokens(target);
        if target_tokens.is_empty() {
            continue;
        }
        let hits = target_tokens
            .iter()
            .filter(|token| title_tokens.contains(*token))
            .count();
        let score = (hits as f64 / target_tokens.len() as f64 * 100.0).round() / 100.0;
        best = Some(best.map_or(score, |current| current.max(score)));
    }
    best.map(|score| Fit {
        band: if score >= 0.6 {
            "strong"
        } else if score >= 0.34 {
            "related"
        } else {
            "weak"
        },
        score,
    })
}

fn parse_epoch(value: Option<&Value>, now_ms: i64) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|v| v as i64)),
        Value::String(value) => {
            if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
                Some(parsed.timestamp_millis())
            } else if let Ok(parsed) = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d") {
                Some(
                    parsed
                        .and_hms_opt(0, 0, 0)
                        .map(|time| time.and_utc().timestamp_millis())
                        .unwrap_or(now_ms),
                )
            } else {
                None
            }
        }
        _ => None,
    }
}

fn string_at(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn capture_evidence(value: &Value) -> Option<Value> {
    const EVIDENCE_FIELDS: &[&str] = &[
        "description",
        "workplaceType",
        "workplace_type",
        "workArrangement",
        "isRemote",
        "applicantLocationRequirements",
        "eligibleCountries",
        "allowedCountries",
        "remoteCountries",
        "hiringCountries",
        "countriesAllowed",
    ];
    let mut evidence = Map::new();
    for key in EVIDENCE_FIELDS {
        if let Some(found) = value.get(*key) {
            evidence.insert((*key).to_owned(), found.clone());
        }
    }
    (!evidence.is_empty()).then_some(Value::Object(evidence))
}

fn map_greenhouse(company: &str, response: &Value) -> Result<Vec<JobPosting>, String> {
    map_greenhouse_with_office_map(company, response, None)
}

fn map_greenhouse_with_office_map(
    company: &str,
    response: &Value,
    office_map: Option<&BTreeMap<String, std::collections::BTreeSet<String>>>,
) -> Result<Vec<JobPosting>, String> {
    let Some(jobs) = response.get("jobs").and_then(Value::as_array) else {
        return Err("greenhouse: unexpected response; expected jobs[]".to_owned());
    };
    Ok(jobs
        .iter()
        .filter_map(|job| {
            let title = string_at(job, "title");
            let url = string_at(job, "absolute_url");
            if title.is_empty() || url.is_empty() {
                return None;
            }
            let mut location = job
                .get("location")
                .map(|value| string_at(value, "name"))
                .unwrap_or_default();
            let office_names = job
                .get("offices")
                .and_then(Value::as_array)
                .map(|offices| greenhouse_inline_office_names(offices))
                .or_else(|| {
                    greenhouse_job_id_key(job.get("id")?)
                        .and_then(|id| office_map?.get(&id))
                        .map(|names| names.iter().cloned().collect())
                })
                .unwrap_or_default();
            if location.is_empty() {
                location = office_names.join(" · ");
            } else if greenhouse_is_work_model_only(&location) && !office_names.is_empty() {
                location.push_str(" · ");
                location.push_str(&office_names.join(" · "));
            }
            let mut evidence_input = job.clone();
            if let (Some(content), Some(object)) =
                (job.get("content"), evidence_input.as_object_mut())
            {
                object.insert("description".to_owned(), content.clone());
            }
            Some(JobPosting {
                title,
                url,
                company: company.to_owned(),
                location,
                posted_at: parse_epoch(job.get("first_published"), 0),
                evidence: capture_evidence(&evidence_input),
            })
        })
        .collect())
}

fn greenhouse_needs_office_map(response: &Value) -> bool {
    response
        .get("jobs")
        .and_then(Value::as_array)
        .is_some_and(|jobs| {
            jobs.iter().any(|job| {
                greenhouse_is_work_model_only(&string_at(
                    job.get("location").unwrap_or(&Value::Null),
                    "name",
                )) && job.get("offices").and_then(Value::as_array).is_none()
            })
        })
}

fn greenhouse_is_work_model_only(location: &str) -> bool {
    let parts = location
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    !parts.is_empty()
        && parts.iter().all(|part| {
            matches!(
                part.to_ascii_lowercase().as_str(),
                "hybrid"
                    | "in-office"
                    | "in office"
                    | "inoffice"
                    | "on-site"
                    | "on site"
                    | "onsite"
                    | "distributed"
                    | "remote"
                    | "flexible"
            )
        })
}

fn greenhouse_inline_office_names(offices: &[Value]) -> Vec<String> {
    offices
        .iter()
        .map(|office| string_at(office, "name"))
        .filter(|name| !name.is_empty())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn greenhouse_job_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(value) => Some(format!("s:{value}")),
        Value::Number(value) => value.as_f64().map(|number| format!("n:{number}")),
        _ => None,
    }
}

fn greenhouse_office_map(response: &Value) -> BTreeMap<String, std::collections::BTreeSet<String>> {
    fn visit(
        offices: &[Value],
        mapping: &mut BTreeMap<String, std::collections::BTreeSet<String>>,
    ) {
        for office in offices {
            let name = string_at(office, "name");
            if !name.is_empty()
                && let Some(departments) = office.get("departments").and_then(Value::as_array)
            {
                for department in departments {
                    if let Some(jobs) = department.get("jobs").and_then(Value::as_array) {
                        for job in jobs {
                            let Some(id) = job.get("id").and_then(greenhouse_job_id_key) else {
                                continue;
                            };
                            mapping.entry(id).or_default().insert(name.clone());
                        }
                    }
                }
            }
            if let Some(children) = office.get("children").and_then(Value::as_array) {
                visit(children, mapping);
            }
        }
    }

    let mut mapping = BTreeMap::new();
    if let Some(offices) = response.get("offices").and_then(Value::as_array) {
        visit(offices, &mut mapping);
    }
    mapping
}

fn map_lever(company: &str, response: &Value, now_ms: i64) -> Result<Vec<JobPosting>, String> {
    let Some(jobs) = response.as_array() else {
        return Err("lever: unexpected response; expected a postings array".to_owned());
    };
    Ok(jobs
        .iter()
        .filter_map(|job| {
            let title = string_at(job, "text");
            let url = string_at(job, "hostedUrl");
            if title.is_empty() || url.is_empty() {
                return None;
            }
            let categories = job.get("categories").unwrap_or(&Value::Null);
            let mut places = Vec::new();
            let primary = string_at(categories, "location");
            if !primary.is_empty() {
                places.push(primary);
            }
            if let Some(all) = categories.get("allLocations").and_then(Value::as_array) {
                for place in all.iter().filter_map(Value::as_str).map(str::trim) {
                    if !place.is_empty()
                        && !places
                            .iter()
                            .any(|existing| existing.eq_ignore_ascii_case(place))
                    {
                        places.push(place.to_owned());
                    }
                }
            }
            let workplace = string_at(job, "workplaceType");
            if workplace.eq_ignore_ascii_case("remote")
                && !places
                    .iter()
                    .any(|place| place.to_lowercase().contains("remote"))
            {
                places.push("Remote".to_owned());
            }
            let mut evidence_input = job.clone();
            if let Some(object) = evidence_input.as_object_mut() {
                let description = job
                    .get("descriptionPlain")
                    .and_then(Value::as_str)
                    .or_else(|| job.get("description").and_then(Value::as_str));
                if let Some(description) = description {
                    object.insert(
                        "description".to_owned(),
                        Value::String(description.to_owned()),
                    );
                }
            }
            Some(JobPosting {
                title,
                url,
                company: company.to_owned(),
                location: places.join("; "),
                posted_at: parse_epoch(job.get("createdAt"), now_ms),
                evidence: capture_evidence(&evidence_input),
            })
        })
        .collect())
}

fn map_ashby_embed(
    company: &str,
    slug: &str,
    html: &str,
    now_ms: i64,
) -> Result<Vec<JobPosting>, String> {
    let Some(parsed) = parse_ashby_embed_postings(html)? else {
        return Err(format!(
            "ashby: no job board at https://jobs.ashbyhq.com/{slug}?embed=js"
        ));
    };
    let jobs = parsed
        .postings
        .iter()
        .filter_map(|posting| {
            let id = safe_integer_or_string(posting.get("id")?)?;
            if parsed
                .invalid_surrogate_marker
                .as_ref()
                .is_some_and(|marker| id.contains(marker))
            {
                return None;
            }
            let title = string_at(posting, "title");
            if title.is_empty() {
                return None;
            }
            let secondary = posting
                .get("secondaryLocations")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|location| {
                    json!({
                        "location": location.get("locationName").cloned().unwrap_or(Value::Null)
                    })
                })
                .collect::<Vec<_>>();
            let url = format!(
                "https://jobs.ashbyhq.com/{slug}/{}",
                encode_uri_component(&id)
            );
            Some(json!({
                "title": title,
                "jobUrl": url,
                "location": posting.get("locationName").cloned().unwrap_or(Value::Null),
                "secondaryLocations": secondary,
                "workplaceType": posting.get("workplaceType").cloned().unwrap_or(Value::Null),
                "isRemote": posting.get("isRemote").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect::<Vec<_>>();
    let mut mapped = map_ashby(company, &json!({"jobs": jobs}), now_ms)?;
    // The embed payload does not include publishedAt; its rows are undated even
    // though the posting API mapper uses the current time as its legacy default.
    for posting in &mut mapped {
        posting.posted_at = None;
    }
    Ok(mapped)
}

pub(crate) struct ParsedAshbyEmbedPostings {
    pub(crate) postings: Vec<Value>,
    pub(crate) invalid_surrogate_marker: Option<String>,
}

pub(crate) fn parse_ashby_embed_app_data(html: &str) -> Result<(Value, Option<String>), String> {
    static APP_DATA: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"window\.__appData\s*=\s*(\{)").expect("valid Ashby embed app data pattern")
    });
    let Some(capture) = APP_DATA.captures(html) else {
        return Err(
            "ashby: embed page carried no window.__appData — Ashby changed the embed markup"
                .to_owned(),
        );
    };
    let start = capture.get(1).expect("capture has object start").start();
    let bytes = html.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut end = None;
    for (index, byte) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
        } else if *byte == b'"' {
            in_string = true;
        } else if *byte == b'{' {
            depth += 1;
        } else if *byte == b'}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                end = Some(index + 1);
                break;
            }
        }
    }
    let Some(end) = end else {
        return Err(
            "ashby: embed page __appData did not parse as JSON — Ashby changed the embed markup"
                .to_owned(),
        );
    };
    let raw = &bytes[start..end];
    let (json, invalid_surrogate_marker) = if contains_unpaired_json_surrogate(raw) {
        let Some(marker) = choose_ashby_surrogate_marker(raw) else {
            return Err(
                "ashby: embed page __appData did not parse as JSON — Ashby changed the embed markup"
                    .to_owned(),
            );
        };
        (sanitize_ashby_json_surrogates(raw, &marker), Some(marker))
    } else {
        (raw.to_vec(), None)
    };
    let app_data = serde_json::from_slice::<Value>(&json).map_err(|_| {
        "ashby: embed page __appData did not parse as JSON — Ashby changed the embed markup"
            .to_owned()
    })?;
    Ok((app_data, invalid_surrogate_marker))
}

pub(crate) fn parse_ashby_embed_postings(
    html: &str,
) -> Result<Option<ParsedAshbyEmbedPostings>, String> {
    let (app_data, invalid_surrogate_marker) = parse_ashby_embed_app_data(html)?;
    let Some(board) = app_data.get("jobBoard").filter(|board| !board.is_null()) else {
        return Ok(None);
    };
    if !board.is_object() {
        return Ok(None);
    }
    board
        .get("jobPostings")
        .and_then(Value::as_array)
        .cloned()
        .map(|postings| {
            Some(ParsedAshbyEmbedPostings {
                postings,
                invalid_surrogate_marker,
            })
        })
        .ok_or_else(|| {
            "ashby: embed jobBoard carried no jobPostings array — Ashby changed the embed payload"
                .to_owned()
        })
}

fn contains_unpaired_json_surrogate(raw: &[u8]) -> bool {
    let mut index = 0;
    let mut in_string = false;
    while index < raw.len() {
        let byte = raw[index];
        if !in_string {
            if byte == b'"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = false;
            index += 1;
            continue;
        }
        if byte != b'\\' {
            index += 1;
            continue;
        }
        let Some(b'u') = raw.get(index + 1).copied() else {
            index = (index + 2).min(raw.len());
            continue;
        };
        let Some(first) = json_hex_quad(raw, index + 2) else {
            index = (index + 2).min(raw.len());
            continue;
        };
        if (0xD800..=0xDBFF).contains(&first) {
            if let Some(second) = json_hex_quad(raw, index + 8)
                && raw.get(index + 6..index + 8) == Some(b"\\u")
                && (0xDC00..=0xDFFF).contains(&second)
            {
                index += 12;
                continue;
            }
            return true;
        }
        if (0xDC00..=0xDFFF).contains(&first) {
            return true;
        }
        index += 6;
    }
    false
}

fn json_hex_quad(raw: &[u8], start: usize) -> Option<u16> {
    let mut value = 0u16;
    for byte in raw.get(start..start.checked_add(4)?)? {
        value = value.checked_mul(16)? + (*byte as char).to_digit(16)? as u16;
    }
    Some(value)
}

fn choose_ashby_surrogate_marker(raw: &[u8]) -> Option<String> {
    const PUA_START: u32 = 0xE000;
    const PUA_END: u32 = 0xF8FF;
    const PUA_COUNT: usize = (PUA_END - PUA_START + 1) as usize;

    let mut used = vec![false; PUA_COUNT];
    scan_json_string_chars(raw, |character| {
        let value = character as u32;
        if (PUA_START..=PUA_END).contains(&value) {
            used[(value - PUA_START) as usize] = true;
        }
    });
    if let Some(index) = used.iter().position(|is_used| !is_used) {
        return char::from_u32(PUA_START + index as u32).map(|marker| marker.to_string());
    }

    // A single private-use character can occur in real data. If every BMP
    // private-use value is already present, use a pair that never occurs
    // adjacently in any JSON string. The 64-MiB response cap keeps this search
    // space larger than any source payload.
    let pair_count = PUA_COUNT * PUA_COUNT;
    let mut used_pairs = vec![0u8; pair_count.div_ceil(8)];
    let mut previous = None;
    scan_json_string_chars(raw, |character| {
        let value = character as u32;
        if (PUA_START..=PUA_END).contains(&value) {
            let current = (value - PUA_START) as usize;
            if let Some(previous) = previous {
                let pair = previous * PUA_COUNT + current;
                used_pairs[pair / 8] |= 1u8 << (pair % 8);
            }
            previous = Some(current);
        } else {
            previous = None;
        }
    });
    let pair = (0..pair_count).find(|pair| used_pairs[*pair / 8] & (1u8 << (*pair % 8)) == 0)?;
    let first = PUA_START + (pair / PUA_COUNT) as u32;
    let second = PUA_START + (pair % PUA_COUNT) as u32;
    Some(format!(
        "{}{}",
        char::from_u32(first)?,
        char::from_u32(second)?
    ))
}

fn scan_json_string_chars(raw: &[u8], mut visit: impl FnMut(char)) {
    let mut index = 0;
    let mut in_string = false;
    while index < raw.len() {
        let byte = raw[index];
        if !in_string {
            if byte == b'"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = false;
            index += 1;
            continue;
        }
        if byte == b'\\' {
            if raw.get(index + 1) == Some(&b'u') {
                if let Some(first) = json_hex_quad(raw, index + 2) {
                    if (0xD800..=0xDBFF).contains(&first)
                        && raw.get(index + 6..index + 8) == Some(b"\\u")
                        && json_hex_quad(raw, index + 8)
                            .is_some_and(|second| (0xDC00..=0xDFFF).contains(&second))
                    {
                        let second = json_hex_quad(raw, index + 8).unwrap_or_default();
                        let value = 0x10000
                            + ((u32::from(first) - 0xD800) << 10)
                            + (u32::from(second) - 0xDC00);
                        visit(char::from_u32(value).unwrap_or('\0'));
                        index += 12;
                    } else {
                        visit(char::from_u32(u32::from(first)).unwrap_or('\0'));
                        index += 6;
                    }
                } else {
                    visit('\0');
                    index = (index + 2).min(raw.len());
                }
            } else if let Some(escaped) = raw.get(index + 1).copied() {
                let decoded = match escaped {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{0008}',
                    b'f' => '\u{000C}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    _ => '\0',
                };
                visit(decoded);
                index += 2;
            } else {
                visit('\0');
                index += 1;
            }
            continue;
        }
        let Some(character) = std::str::from_utf8(&raw[index..])
            .ok()
            .and_then(|remaining| remaining.chars().next())
        else {
            visit('\0');
            index += 1;
            continue;
        };
        visit(character);
        index += character.len_utf8();
    }
}

fn sanitize_ashby_json_surrogates(raw: &[u8], marker: &str) -> Vec<u8> {
    let mut sanitized = Vec::with_capacity(raw.len());
    let mut index = 0;
    let mut in_string = false;
    while index < raw.len() {
        let byte = raw[index];
        if !in_string {
            sanitized.push(byte);
            if byte == b'"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            sanitized.push(byte);
            in_string = false;
            index += 1;
            continue;
        }
        if byte != b'\\' {
            sanitized.push(byte);
            index += 1;
            continue;
        }
        if raw.get(index + 1) == Some(&b'u')
            && let Some(first) = json_hex_quad(raw, index + 2)
        {
            if (0xD800..=0xDBFF).contains(&first)
                && raw.get(index + 6..index + 8) == Some(b"\\u")
                && json_hex_quad(raw, index + 8)
                    .is_some_and(|second| (0xDC00..=0xDFFF).contains(&second))
            {
                sanitized.extend_from_slice(&raw[index..index + 12]);
                index += 12;
            } else if (0xD800..=0xDFFF).contains(&first) {
                sanitized.extend_from_slice(marker.as_bytes());
                index += 6;
            } else {
                sanitized.extend_from_slice(&raw[index..index + 6]);
                index += 6;
            }
        } else if index + 1 < raw.len() {
            sanitized.extend_from_slice(&raw[index..index + 2]);
            index += 2;
        } else {
            sanitized.push(byte);
            index += 1;
        }
    }
    sanitized
}

fn map_ashby(company: &str, response: &Value, now_ms: i64) -> Result<Vec<JobPosting>, String> {
    let Some(jobs) = response.get("jobs").and_then(Value::as_array) else {
        return Err("ashby: unexpected response; expected jobs[]".to_owned());
    };
    Ok(jobs
        .iter()
        .filter_map(|job| {
            let title = string_at(job, "title");
            let url = string_at(job, "jobUrl");
            if title.is_empty() || url.is_empty() {
                return None;
            }
            let mut places = Vec::new();
            push_location(&mut places, job.get("location").and_then(Value::as_str));
            append_ashby_address(&mut places, job.get("address"));
            if let Some(secondary) = job.get("secondaryLocations").and_then(Value::as_array) {
                for place in secondary {
                    push_location(&mut places, place.get("location").and_then(Value::as_str));
                    append_ashby_address(&mut places, place.get("address"));
                }
            }
            let workplace = string_at(job, "workplaceType");
            let is_remote = if workplace.is_empty() {
                job.get("isRemote")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            } else {
                workplace.eq_ignore_ascii_case("remote")
            };
            if is_remote
                && !places
                    .iter()
                    .any(|place| place.to_lowercase().contains("remote"))
            {
                places.push("Remote".to_owned());
            }
            let mut evidence_input = job.clone();
            if let Some(object) = evidence_input.as_object_mut()
                && let Some(description) = job.get("descriptionPlain")
            {
                object.insert("description".to_owned(), description.clone());
            }
            Some(JobPosting {
                title,
                url,
                company: company.to_owned(),
                location: places.join(" · "),
                posted_at: parse_epoch(job.get("publishedAt"), now_ms),
                evidence: capture_evidence(&evidence_input),
            })
        })
        .collect())
}

fn push_location(values: &mut Vec<String>, value: Option<&str>) {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    if !values.iter().any(|existing| existing == value) {
        values.push(value.to_owned());
    }
}

fn append_ashby_address(values: &mut Vec<String>, address: Option<&Value>) {
    let Some(postal) = address.and_then(|value| value.get("postalAddress")) else {
        return;
    };
    for key in ["addressLocality", "addressCountry"] {
        push_location(values, postal.get(key).and_then(Value::as_str));
    }
}

fn map_workday(
    target: &BoardTarget,
    response: &Value,
    now_ms: i64,
) -> Result<Vec<JobPosting>, String> {
    let Some(postings) = response.get("jobPostings").and_then(Value::as_array) else {
        return Err("workday: unexpected response; expected jobPostings[]".to_owned());
    };
    let tenant = target.tenant.as_deref().unwrap_or_default();
    let instance = target.instance.as_deref().unwrap_or_default();
    let site = target.site.as_deref().unwrap_or_default();
    let base = format!("https://{tenant}.{instance}.myworkdayjobs.com/{site}");
    Ok(postings
        .iter()
        .filter_map(|job| {
            let title = string_at(job, "title");
            let external_path = string_at(job, "externalPath");
            if title.is_empty() || external_path.is_empty() || !external_path.starts_with('/') {
                return None;
            }
            let mut location = string_at(job, "locationsText");
            if location.is_empty()
                && let Some((_, rest)) = external_path.split_once("/job/")
                && let Some((place, _)) = rest.split_once('/')
            {
                location = place.replace('-', " ");
            }
            let remote = string_at(job, "remoteType");
            if remote.to_lowercase().contains("remote")
                && !location.to_lowercase().contains("remote")
            {
                if !location.is_empty() {
                    location.push_str(" · ");
                }
                location.push_str("Remote");
            }
            let posted_at = workday_posted_at(&string_at(job, "postedOn"), now_ms);
            Some(JobPosting {
                title,
                url: format!("{base}{external_path}"),
                company: target.company.clone(),
                location,
                posted_at,
                evidence: capture_evidence(job),
            })
        })
        .collect())
}

fn workday_posted_at(label: &str, now_ms: i64) -> Option<i64> {
    let lower = label.to_lowercase();
    if lower.contains("posted today") {
        return Some(now_ms);
    }
    if lower.contains("posted yesterday") {
        return Some(now_ms - 86_400_000);
    }
    static DAYS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"posted\s+(\d+)(\+?)\s*day").expect("valid Workday date label")
    });
    let captures = DAYS.captures(&lower)?;
    if !captures.get(2).is_none_or(|plus| plus.as_str().is_empty()) {
        return None;
    }
    let days = captures.get(1)?.as_str().parse::<i64>().ok()?;
    Some(now_ms - days.saturating_mul(86_400_000))
}

fn error(status: StatusCode, message: &str) -> Response {
    let mut response = Response::new(Body::from(
        serde_json::to_vec(&json!({"error": message})).unwrap_or_default(),
    ));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        "application/json".parse().expect("valid header"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    type PostResponder = dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync;

    #[derive(Default)]
    struct FixtureFetcher {
        gets: std::sync::Mutex<BTreeMap<String, Result<Value, String>>>,
        texts: std::sync::Mutex<BTreeMap<String, Result<String, String>>>,
        posts: std::sync::Mutex<BTreeMap<String, Result<Value, String>>>,
        post_responder: std::sync::Mutex<Option<Arc<PostResponder>>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FixtureFetcher {
        fn put_get(&self, url: &str, result: Result<Value, String>) {
            self.gets.lock().unwrap().insert(url.to_owned(), result);
        }

        fn put_post(&self, url: &str, result: Result<Value, String>) {
            self.posts.lock().unwrap().insert(url.to_owned(), result);
        }

        fn respond_posts_with(
            &self,
            responder: impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
        ) {
            *self.post_responder.lock().unwrap() = Some(Arc::new(responder));
        }

        fn put_text(&self, url: &str, result: Result<String, String>) {
            self.texts.lock().unwrap().insert(url.to_owned(), result);
        }
    }

    impl ExploreFetcher for FixtureFetcher {
        fn get_json<'a>(
            &'a self,
            url: &'a str,
            _timeout: Duration,
            _max_bytes: usize,
        ) -> JsonFetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let gets = self.gets.lock().unwrap();
                gets.get(url)
                    .or_else(|| gets.get(url.split('?').next().unwrap_or(url)))
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected fixture GET: {url}")))
            })
        }

        fn get_text<'a>(
            &'a self,
            url: &'a str,
            _timeout: Duration,
            _max_bytes: usize,
        ) -> TextFetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.texts
                    .lock()
                    .unwrap()
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected fixture GET text: {url}")))
            })
        }

        fn post_json<'a>(
            &'a self,
            url: &'a str,
            body: &'a Value,
            _timeout: Duration,
            _max_bytes: usize,
            _headers: &'a [(&'a str, &'a str)],
        ) -> JsonFetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(responder) = self.post_responder.lock().unwrap().clone() {
                    return responder(url, body);
                }
                self.posts
                    .lock()
                    .unwrap()
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected fixture POST: {url}")))
            })
        }
    }

    fn ac_330_workday_target() -> BoardTarget {
        BoardTarget {
            company: "Acme".to_owned(),
            slug: "acme".to_owned(),
            tenant: Some("acme".to_owned()),
            instance: Some("wd5".to_owned()),
            site: Some("External".to_owned()),
        }
    }

    fn ac_330_workday_rows(prefix: &str, offset: usize, count: usize) -> Vec<Value> {
        (0..count)
            .map(|index| {
                let id = offset + index;
                json!({
                    "title": format!("Role {prefix} {id}"),
                    "externalPath": format!("/job/Remote/Engineer_{prefix}_{id:04}"),
                    "postedOn": "Posted Today",
                    "locationsText": "Remote",
                })
            })
            .collect()
    }

    fn ac_330_workday_applied_key(applied: &Value) -> String {
        applied
            .as_object()
            .into_iter()
            .flat_map(|values| values.iter())
            .map(|(name, values)| format!("{name}={}", values[0].as_str().unwrap()))
            .collect::<Vec<_>>()
            .join("&")
    }

    #[tokio::test]
    async fn ac_334_workday_board_retries_transient_and_429_failures() {
        let fetcher = FixtureFetcher::default();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let responder_attempts = Arc::clone(&attempts);
        fetcher.respond_posts_with(move |_, _| {
            match responder_attempts.fetch_add(1, Ordering::SeqCst) {
                0 => Err("HTTP 503".to_owned()),
                1 => Err("HTTP 429".to_owned()),
                _ => Ok(json!({
                    "total": 1,
                    "jobPostings": [{
                        "title": "Recovered Workday Role",
                        "externalPath": "/job/Remote/Engineer_R123",
                        "postedOn": "Posted Today",
                        "locationsText": "Remote"
                    }]
                })),
            }
        });

        let board = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_800_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .expect("a transient 503 and a 429 should recover");

        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(board.jobs.len(), 1);
        assert_eq!(board.jobs[0].title, "Recovered Workday Role");
        assert!(!board.truncated);
    }

    #[test]
    fn ac_334_workday_retry_delays_honor_retry_after_and_caps() {
        use crate::portals_verify::WorkdayJsonError;

        let retry_after_429 = WorkdayJsonError {
            message: "HTTP 429".to_owned(),
            status: Some(429),
            retry_after_ms: Some(86_400_000),
            retryable: true,
            ..WorkdayJsonError::default()
        };
        assert_eq!(workday_retry_delay(&retry_after_429, true, 0), 60_000);
        let short_retry_after = WorkdayJsonError {
            retry_after_ms: Some(1_000),
            ..retry_after_429.clone()
        };
        assert_eq!(workday_retry_delay(&short_retry_after, true, 0), 1_000);

        let retry_after_503 = WorkdayJsonError {
            message: "HTTP 503".to_owned(),
            status: Some(503),
            retry_after_ms: Some(40_000),
            retryable: true,
            ..WorkdayJsonError::default()
        };
        assert_eq!(workday_retry_delay(&retry_after_503, false, 0), 32_000);

        let transient = WorkdayJsonError {
            retry_after_ms: None,
            ..retry_after_503.clone()
        };
        let transient_delays: Vec<_> = (0..3)
            .map(|retry| workday_retry_delay(&transient, false, retry))
            .collect();
        assert!(transient_delays[0] >= 500 && transient_delays[0] <= 750);
        assert!(transient_delays[1] >= 1_000 && transient_delays[1] <= 1_250);
        assert!(transient_delays[2] >= 2_000 && transient_delays[2] <= 2_250);

        let without_retry_after = WorkdayJsonError {
            retry_after_ms: None,
            ..retry_after_429
        };
        let rate_limit_delays: Vec<_> = (0..6)
            .map(|retry| workday_retry_delay(&without_retry_after, true, retry))
            .collect();
        assert!((2_000..=2_250).contains(&rate_limit_delays[0]));
        assert!((4_000..=4_250).contains(&rate_limit_delays[1]));
        assert!((8_000..=8_250).contains(&rate_limit_delays[2]));
        assert!((16_000..=16_250).contains(&rate_limit_delays[3]));
        assert!((29_750..=30_000).contains(&rate_limit_delays[4]));
        assert!((29_750..=30_000).contains(&rate_limit_delays[5]));
    }

    #[tokio::test]
    async fn ac_334_workday_budget_breaker_and_tenant_concurrency_match_legacy() {
        use crate::portals_verify::WorkdayJsonError;

        let no_sleep: WorkdaySleep = Arc::new(|_| Box::pin(async {}));
        let budgeted = Arc::new(WorkdayRetryCoordinator::with_sleep(
            WorkdayRetryConfig {
                tenant_concurrency: 1,
                total_concurrency: 4,
                tenant_retry_budget: Duration::from_millis(1_000),
                breaker_hosts: 3,
            },
            Arc::clone(&no_sleep),
        ));
        let budget_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let budget_url = "https://shared.myworkdaysite.com/wday/cxs/tenant-one/Careers/jobs";
        let first = {
            let calls = Arc::clone(&budget_calls);
            budgeted
                .run(
                    budget_url,
                    Instant::now() + Duration::from_secs(30),
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        async {
                            Err(WorkdayJsonError {
                                message: "HTTP 503".to_owned(),
                                status: Some(503),
                                retry_after_ms: None,
                                retryable: true,
                                ..WorkdayJsonError::default()
                            })
                        }
                    },
                )
                .await
        };
        assert!(first.unwrap_err().contains("exhausted its retry budget"));
        assert_eq!(budget_calls.load(Ordering::SeqCst), 2);
        let repeated = budgeted
            .run(
                budget_url,
                Instant::now() + Duration::from_secs(30),
                || async { Ok(json!({})) },
            )
            .await;
        assert!(repeated.unwrap_err().contains("exhausted its retry budget"));
        let independent = budgeted
            .run(
                "https://shared.myworkdaysite.com/wday/cxs/tenant-two/Careers/jobs",
                Instant::now() + Duration::from_secs(30),
                || async { Ok(json!({})) },
            )
            .await;
        assert!(independent.is_ok());

        let reset_breaker = WorkdayRetryCoordinator::with_sleep(
            WorkdayRetryConfig {
                tenant_concurrency: 1,
                total_concurrency: 4,
                tenant_retry_budget: Duration::from_secs(600),
                breaker_hosts: 3,
            },
            Arc::clone(&no_sleep),
        );
        for host in ["prior-one", "prior-two"] {
            let url = format!("https://{host}.wd5.myworkdayjobs.com/wday/cxs/{host}/Careers/jobs");
            let result = reset_breaker
                .run(&url, Instant::now() + Duration::from_secs(240), || async {
                    Err(WorkdayJsonError {
                        message: "HTTP 429".to_owned(),
                        status: Some(429),
                        retry_after_ms: None,
                        retryable: true,
                        ..WorkdayJsonError::default()
                    })
                })
                .await;
            assert!(result.unwrap_err().contains("HTTP 429"));
        }
        assert!(
            reset_breaker
                .run(
                    "https://recovery.wd5.myworkdayjobs.com/wday/cxs/recovery/Careers/jobs",
                    Instant::now() + Duration::from_secs(30),
                    || async { Ok(json!({})) },
                )
                .await
                .is_ok()
        );
        let after_reset_429 = reset_breaker
            .run(
                "https://next.wd5.myworkdayjobs.com/wday/cxs/next/Careers/jobs",
                Instant::now() + Duration::from_secs(240),
                || async {
                    Err(WorkdayJsonError {
                        message: "HTTP 429".to_owned(),
                        status: Some(429),
                        retry_after_ms: None,
                        retryable: true,
                        ..WorkdayJsonError::default()
                    })
                },
            )
            .await;
        assert!(after_reset_429.unwrap_err().contains("HTTP 429"));
        assert!(
            reset_breaker
                .run(
                    "https://after-reset.wd5.myworkdayjobs.com/wday/cxs/after-reset/Careers/jobs",
                    Instant::now() + Duration::from_secs(30),
                    || async { Ok(json!({})) },
                )
                .await
                .is_ok()
        );

        let breaker = WorkdayRetryCoordinator::with_sleep(
            WorkdayRetryConfig {
                tenant_concurrency: 1,
                total_concurrency: 4,
                tenant_retry_budget: Duration::from_secs(600),
                breaker_hosts: 3,
            },
            Arc::clone(&no_sleep),
        );
        let rate_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for host in ["one", "two", "three"] {
            let calls = Arc::clone(&rate_calls);
            let url = format!("https://{host}.wd5.myworkdayjobs.com/wday/cxs/{host}/Careers/jobs");
            let result = breaker
                .run(&url, Instant::now() + Duration::from_secs(240), move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async {
                        Err(WorkdayJsonError {
                            message: "HTTP 429".to_owned(),
                            status: Some(429),
                            retry_after_ms: None,
                            retryable: true,
                            ..WorkdayJsonError::default()
                        })
                    }
                })
                .await;
            assert!(result.unwrap_err().contains("HTTP 429"));
        }
        assert_eq!(rate_calls.load(Ordering::SeqCst), 21);
        let after_open = breaker
            .run(
                "https://four.wd5.myworkdayjobs.com/wday/cxs/four/Careers/jobs",
                Instant::now() + Duration::from_secs(30),
                || async {
                    Err(WorkdayJsonError::from_message(
                        "unexpected request after breaker open".to_owned(),
                    ))
                },
            )
            .await;
        assert!(after_open.unwrap_err().contains("circuit breaker open"));

        let limiter = Arc::new(WorkdayRetryCoordinator::with_sleep(
            WorkdayRetryConfig {
                tenant_concurrency: 1,
                total_concurrency: 4,
                tenant_retry_budget: Duration::from_secs(600),
                breaker_hosts: 3,
            },
            no_sleep,
        ));
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first = {
            let limiter = Arc::clone(&limiter);
            let in_flight = Arc::clone(&in_flight);
            let peak = Arc::clone(&peak);
            async move {
                limiter
                    .run(
                        "https://same.wd5.myworkdayjobs.com/wday/cxs/same/Careers/jobs",
                        Instant::now() + Duration::from_secs(30),
                        move || {
                            let in_flight = Arc::clone(&in_flight);
                            let peak = Arc::clone(&peak);
                            async move {
                                let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                                peak.fetch_max(active, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(5)).await;
                                in_flight.fetch_sub(1, Ordering::SeqCst);
                                Ok(json!({}))
                            }
                        },
                    )
                    .await
            }
        };
        let second = {
            let limiter = Arc::clone(&limiter);
            let in_flight = Arc::clone(&in_flight);
            let peak = Arc::clone(&peak);
            async move {
                limiter
                    .run(
                        "https://same.wd5.myworkdayjobs.com/wday/cxs/same/Careers/jobs",
                        Instant::now() + Duration::from_secs(30),
                        move || {
                            let in_flight = Arc::clone(&in_flight);
                            let peak = Arc::clone(&peak);
                            async move {
                                let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                                peak.fetch_max(active, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(5)).await;
                                in_flight.fetch_sub(1, Ordering::SeqCst);
                                Ok(json!({}))
                            }
                        },
                    )
                    .await
            }
        };
        let (first, second) = tokio::join!(first, second);
        assert!(first.is_ok() && second.is_ok());
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ac_334_workday_diagnostics_are_once_per_host_and_report_breaker_and_budget() {
        use crate::portals_verify::WorkdayJsonError;

        let no_sleep: WorkdaySleep = Arc::new(|_| Box::pin(async {}));
        let coordinator = WorkdayRetryCoordinator::with_sleep(
            WorkdayRetryConfig {
                tenant_concurrency: 1,
                total_concurrency: 4,
                tenant_retry_budget: Duration::from_secs(600),
                breaker_hosts: 2,
            },
            Arc::clone(&no_sleep),
        );
        let long_body = format!("{}{}", "A".repeat(150), "B".repeat(80));
        for host in ["alpha", "alpha", "beta"] {
            let url = format!("https://{host}.wd5.myworkdayjobs.com/wday/cxs/{host}/Careers/jobs");
            let result = coordinator
                .run(&url, Instant::now() + Duration::from_secs(240), || {
                    let body = long_body.clone();
                    async move {
                        Err(WorkdayJsonError {
                            message: "HTTP 429".to_owned(),
                            status: Some(429),
                            retry_after_ms: Some(17_000),
                            retry_after: Some("17".to_owned()),
                            body_prefix: Some(body),
                            retryable: true,
                        })
                    }
                })
                .await;
            assert!(result.unwrap_err().contains("HTTP 429"));
        }
        let diagnostics = coordinator.take_diagnostics();
        assert_eq!(diagnostics.len(), 3);
        assert_eq!(
            diagnostics
                .iter()
                .filter(|line| line.contains("answered 429"))
                .count(),
            2
        );
        assert!(diagnostics[0].contains("Retry-After 17"));
        assert!(diagnostics[0].contains(&format!("{}{}", "A".repeat(150), "B".repeat(50))));
        assert!(!diagnostics[0].contains(&"B".repeat(51)));
        assert!(
            diagnostics
                .iter()
                .any(|line| line.contains("circuit breaker open"))
        );

        let budgeted = WorkdayRetryCoordinator::with_sleep(
            WorkdayRetryConfig {
                tenant_concurrency: 1,
                total_concurrency: 4,
                tenant_retry_budget: Duration::from_millis(1_000),
                breaker_hosts: 3,
            },
            no_sleep,
        );
        let budget_url = "https://shared.myworkdaysite.com/wday/cxs/tenant-one/Careers/jobs";
        let result = budgeted
            .run(
                budget_url,
                Instant::now() + Duration::from_secs(30),
                || async {
                    Err(WorkdayJsonError {
                        message: "HTTP 503".to_owned(),
                        status: Some(503),
                        retry_after_ms: None,
                        retryable: true,
                        ..WorkdayJsonError::default()
                    })
                },
            )
            .await;
        assert!(result.unwrap_err().contains("exhausted its retry budget"));
        let diagnostics = budgeted.take_diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].contains("tenant-one skipped for the rest of this run"));
        assert!(diagnostics[0].contains("budget 1s"));
    }

    #[tokio::test]
    async fn ac_334_workday_terminal_failures_are_not_retried_and_keep_partial_results() {
        let fetcher = FixtureFetcher::default();
        fetcher.respond_posts_with(|_, body| {
            if body.get("offset").and_then(Value::as_u64) == Some(0) {
                Ok(json!({
                    "total": 40,
                    "jobPostings": ac_330_workday_rows("first", 0, 20)
                }))
            } else {
                Err("HTTP 400".to_owned())
            }
        });
        let board = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_800_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .expect("a later-page error should preserve the first page");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
        assert_eq!(board.jobs.len(), 20);
        assert!(board.truncated);

        let coordinator = WorkdayRetryCoordinator::new();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let challenge_attempts = Arc::clone(&attempts);
        let challenge = coordinator
            .run(
                "https://challenge.wd5.myworkdayjobs.com/wday/cxs/challenge/Careers/jobs",
                Instant::now() + Duration::from_secs(30),
                move || {
                    challenge_attempts.fetch_add(1, Ordering::SeqCst);
                    async {
                        Err(crate::portals_verify::WorkdayJsonError::from_message(
                            "HTTP 503 cf-mitigated: challenge".to_owned(),
                        ))
                    }
                },
            )
            .await;
        assert!(challenge.unwrap_err().contains("challenge"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new() -> Self {
            let id = NEXT_CACHE_TEMP.fetch_add(1, Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!(
                "career-ops-explore-test-{}-{id}",
                std::process::id()
            )))
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_state(data_root: &Path) -> AppState {
        AppState {
            data_root: Some(data_root.to_owned()),
            code_root: Some(data_root.to_owned()),
            data_root_refusal: None,
            profile_override: None,
            portals_override: None,
            followups_override: None,
            scheduled_jobs_override: None,
            jd_pdf_worker_executable: None,
            usage: crate::usage::UsageService::default(),
            apply_sessions: Default::default(),
        }
    }

    async fn china_events(request: ChinaRequest, fetcher: Arc<FixtureFetcher>) -> Vec<Value> {
        let (sender, mut receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
        run_china_discovery(request, sender, fetcher).await;
        let mut events = Vec::new();
        while let Some(Ok(bytes)) = receiver.recv().await {
            events.push(serde_json::from_slice::<Value>(&bytes).unwrap());
        }
        events
    }

    #[test]
    fn ac_326_filter_codec_matches_legacy_defaults_and_clamps() {
        let defaults = ExploreFilters::parse(&Value::Null);
        assert_eq!(defaults.ats, DEFAULT_ATS);
        assert_eq!(defaults.since_days, 7);
        assert_eq!(defaults.limit_per_ats, 150);
        let parsed = ExploreFilters::parse(&json!({
            "positive": [" Data ", "data", 7, "!!!", "Platform"],
            "negative": " senior ",
            "since": 12.5,
            "sinceDays": "0",
            "limit": "999",
            "limitPerAts": 250,
            "ats": ["ASHBY", "ashby", "unknown"],
        }));
        assert_eq!(parsed.positive, ["Data", "Platform"]);
        assert_eq!(parsed.negative, ["senior"]);
        assert_eq!(parsed.since_days, 1);
        assert_eq!(parsed.limit_per_ats, 250);
        assert_eq!(parsed.ats, ["ashby"]);
    }

    #[test]
    fn ac_328_china_request_keeps_only_selected_employers_and_visible_terms() {
        let request = ChinaRequest::parse(&json!({
            "preset":"china-employers",
            "employers":["meituan","tencent","meituan"],
            "positive":[" Engineer ","Engineer",4,"!!!"],
            "allow":[" Beijing ","Beijing"],
            "negative":["manager"],
            "sinceDays":1,
            "ats":["workday"],
        }))
        .unwrap();
        assert_eq!(request.employers, ["meituan", "tencent"]);
        assert_eq!(request.positive, ["Engineer", "!!!"]);
        assert_eq!(request.allow, ["Beijing"]);
    }

    #[tokio::test]
    async fn ac_328_china_stream_cancellation_stops_before_source_requests() {
        let fetcher = Arc::new(FixtureFetcher::default());
        let (sender, receiver) = mpsc::channel::<Result<Bytes, Infallible>>(4);
        drop(receiver);
        let fetcher_dyn: Arc<dyn ExploreFetcher> = fetcher.clone();
        run_china_discovery(
            ChinaRequest {
                employers: vec!["tencent".to_owned()],
                positive: Vec::new(),
                allow: Vec::new(),
            },
            sender,
            fetcher_dyn,
        )
        .await;
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ac_326_title_matching_covers_legacy_groups_prefixes_and_exceptions() {
        let filters = ExploreFilters {
            positive: vec!["platform + engineer".to_owned()],
            negative: vec!["senior unless manager | director".to_owned()],
            ..ExploreFilters::default()
        };
        assert!(filters.title_keeps("Staff Engineer, Platform"));
        assert!(!filters.title_keeps("Senior Platform Engineer"));
        assert!(filters.title_keeps("Senior Platform Engineer Manager"));
        assert!(!keyword_match("ai", &fold_title("Nail Engineer")));
        assert!(keyword_match(
            "word:intern",
            &fold_title("Operations Intern")
        ));
        assert!(!keyword_match(
            "word:intern",
            &fold_title("International Partnerships Manager")
        ));
    }

    #[test]
    fn ac_326_provider_mapping_and_filters_match_legacy_shapes() {
        let greenhouse = map_greenhouse(
            "acme",
            &json!({"jobs":[{"title":"Platform Engineer","absolute_url":"https://boards.greenhouse.io/acme/jobs/1","first_published":"2026-12-10T12:00:00Z","location":{"name":"Remote"},"content":"<p>Work remotely</p>"}]}),
        )
        .unwrap();
        assert_eq!(greenhouse[0].company, "acme");
        assert_eq!(greenhouse[0].location, "Remote");
        assert!(
            greenhouse[0]
                .evidence
                .as_ref()
                .unwrap()
                .get("description")
                .is_some()
        );

        let lever = map_lever(
            "acme",
            &json!([{"text":"Data Analyst","hostedUrl":"https://jobs.lever.co/acme/1","createdAt":1796904000000_i64,"categories":{"location":"Austin","allLocations":["Toronto"]},"workplaceType":"remote","descriptionPlain":"Remote"}]),
            1_800_000_000_000,
        )
        .unwrap();
        assert_eq!(lever[0].location, "Austin; Toronto; Remote");

        let ashby = map_ashby(
            "acme",
            &json!({"jobs":[{"title":"Product Manager","jobUrl":"https://jobs.ashbyhq.com/acme/1","publishedAt":"2026-12-10T12:00:00Z","location":"Austin","workplaceType":"Remote","descriptionPlain":"Remote role"}]}),
            1_800_000_000_000,
        )
        .unwrap();
        assert_eq!(ashby[0].location, "Austin · Remote");
        assert_eq!(
            workday_posted_at("Posted 5 Days Ago", 1_800_000_000_000),
            Some(1_799_568_000_000)
        );
        assert_eq!(
            workday_posted_at("Posted 30+ Days Ago", 1_800_000_000_000),
            None
        );
    }

    #[test]
    fn ac_332_greenhouse_inline_offices_extend_work_model_locations() {
        let board = map_greenhouse(
            "acme",
            &json!({"jobs":[{
                "title":"Platform Engineer",
                "absolute_url":"https://boards.greenhouse.io/acme/jobs/1",
                "location":{"name":"Hybrid; Remote"},
                "offices":[
                    {"name":"Toronto"},
                    {"name":" Austin "},
                    {"name":"Austin"},
                    {"name":" "}
                ]
            }]}),
        )
        .unwrap();

        assert_eq!(board[0].location, "Hybrid; Remote · Austin · Toronto");
    }

    #[tokio::test]
    async fn ac_332_greenhouse_oversized_board_enriches_work_model_locations() {
        let fetcher = FixtureFetcher::default();
        let content_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        let jobs_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs";
        let offices_url = "https://boards-api.greenhouse.io/v1/boards/acme/offices";
        fetcher.put_get(
            content_url,
            Err("HTTP response exceeded maxBytes (67108864)".to_owned()),
        );
        fetcher.put_get(
            jobs_url,
            Ok(json!({"jobs":[
                {"id":1.0,"title":"Platform Engineer","absolute_url":"https://boards.greenhouse.io/acme/jobs/1","location":{"name":"Hybrid"}},
                {"id":"1","title":"Data Engineer","absolute_url":"https://boards.greenhouse.io/acme/jobs/2","location":{"name":"Remote; Flexible"}}
            ]})),
        );
        fetcher.put_get(
            offices_url,
            Ok(json!({"offices":[
                {"name":"Zurich","departments":[{"jobs":[{"id":1}]}]},
                {"name":"San Francisco","children":[{"name":"Austin","departments":[{"jobs":[{"id":1}]}]}]},
                {"name":"Toronto","departments":[{"jobs":[{"id":"1"}]}]}
            ]})),
        );

        let board = fetch_board(
            "greenhouse",
            &BoardTarget {
                company: "acme".to_owned(),
                slug: "acme".to_owned(),
                tenant: None,
                instance: None,
                site: None,
            },
            &fetcher,
            1_800_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();

        assert!(board.truncated);
        assert_eq!(board.jobs[0].location, "Hybrid · Austin · Zurich");
        assert_eq!(board.jobs[1].location, "Remote; Flexible · Toronto");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn ac_332_greenhouse_office_lookup_is_optional_and_only_for_work_models() {
        let fetcher = FixtureFetcher::default();
        let content_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        let jobs_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs";
        let offices_url = "https://boards-api.greenhouse.io/v1/boards/acme/offices";
        fetcher.put_get(
            content_url,
            Err("HTTP response exceeded maxBytes (67108864)".to_owned()),
        );
        fetcher.put_get(
            jobs_url,
            Ok(json!({"jobs":[{
                "id":1,
                "title":"Platform Engineer",
                "absolute_url":"https://boards.greenhouse.io/acme/jobs/1",
                "location":{"name":"New York"}
            }]})),
        );

        let board = fetch_board(
            "greenhouse",
            &BoardTarget {
                company: "acme".to_owned(),
                slug: "acme".to_owned(),
                tenant: None,
                instance: None,
                site: None,
            },
            &fetcher,
            1_800_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();

        assert_eq!(board.jobs[0].location, "New York");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);

        let work_model_fetcher = FixtureFetcher::default();
        work_model_fetcher.put_get(
            content_url,
            Err("HTTP response exceeded maxBytes (67108864)".to_owned()),
        );
        work_model_fetcher.put_get(
            jobs_url,
            Ok(json!({"jobs":[{
                "id":1,
                "title":"Platform Engineer",
                "absolute_url":"https://boards.greenhouse.io/acme/jobs/1",
                "location":{"name":"Hybrid"}
            }]})),
        );
        work_model_fetcher.put_get(offices_url, Err("office directory unavailable".to_owned()));

        let work_model_board = fetch_board(
            "greenhouse",
            &BoardTarget {
                company: "acme".to_owned(),
                slug: "acme".to_owned(),
                tenant: None,
                instance: None,
                site: None,
            },
            &work_model_fetcher,
            1_800_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();

        assert_eq!(work_model_board.jobs[0].location, "Hybrid");
        assert_eq!(work_model_fetcher.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn ac_329_ashby_oversized_api_falls_back_to_embed_without_fabricating_dates() {
        let fetcher = FixtureFetcher::default();
        let api = "https://api.ashbyhq.com/posting-api/job-board/acme?includeCompensation=true";
        let embed = "https://jobs.ashbyhq.com/acme?embed=js";
        fetcher.put_get(
            api,
            Err("HTTP response exceeded maxBytes (67108864)".to_owned()),
        );
        fetcher.put_text(
            embed,
            Ok(r#"<script>window.__appData = {"organization":{"name":"x }; \" y \\ z"},"jobBoard":{"jobPostings":[null,{"id":{},"title":"Bad ID"},{"id":" ","title":"Blank ID"},{"id":"job/1","title":"Platform Engineer","locationName":"Austin","secondaryLocations":[{"locationName":"Toronto"}],"workplaceType":"Remote","isRemote":true}]}};</script>"#.to_owned()),
        );

        let board = fetch_board(
            "ashby",
            &BoardTarget {
                company: "acme".to_owned(),
                slug: "acme".to_owned(),
                tenant: None,
                instance: None,
                site: None,
            },
            &fetcher,
            1_800_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();

        assert!(board.truncated);
        assert_eq!(board.jobs.len(), 1);
        assert_eq!(board.jobs[0].title, "Platform Engineer");
        assert_eq!(board.jobs[0].url, "https://jobs.ashbyhq.com/acme/job%2F1");
        assert_eq!(board.jobs[0].location, "Austin · Toronto · Remote");
        assert_eq!(board.jobs[0].posted_at, None);
        assert!(
            board.jobs[0]
                .evidence
                .as_ref()
                .is_none_or(|evidence| evidence.get("description").is_none())
        );
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn ac_376_ashby_embed_drops_only_a_posting_with_an_unpaired_surrogate_id() {
        let fetcher = FixtureFetcher::default();
        fetcher.put_get(
            "https://api.ashbyhq.com/posting-api/job-board/acme?includeCompensation=true",
            Err("HTTP response exceeded maxBytes (67108864)".to_owned()),
        );
        fetcher.put_text(
            "https://jobs.ashbyhq.com/acme?embed=js",
            Ok(r#"<script>window.__appData = {"jobBoard":{"jobPostings":[{"id":"bad-\ud800-id","title":"Dropped"},{"id":"fine-id","title":"Kept"}]}};</script>"#.to_owned()),
        );

        let board = fetch_board(
            "ashby",
            &BoardTarget {
                company: "acme".to_owned(),
                slug: "acme".to_owned(),
                tenant: None,
                instance: None,
                site: None,
            },
            &fetcher,
            1_800_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();

        assert!(board.truncated);
        assert_eq!(board.jobs.len(), 1);
        assert_eq!(board.jobs[0].title, "Kept");
        assert_eq!(board.jobs[0].url, "https://jobs.ashbyhq.com/acme/fine-id");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn ac_329_ashby_embed_undated_rows_report_incomplete_coverage() {
        let root = TestRoot::new();
        let data_root = root.0.join("data-root");
        let cache_dir = ensure_cache_directory(&data_root).unwrap();
        fs::write(cache_dir.join("ashby.json"), br#"["acme"]"#).unwrap();

        let fetcher = Arc::new(FixtureFetcher::default());
        fetcher.put_get(
            "https://api.ashbyhq.com/posting-api/job-board/acme?includeCompensation=true",
            Err("HTTP response exceeded maxBytes (67108864)".to_owned()),
        );
        fetcher.put_text(
            "https://jobs.ashbyhq.com/acme?embed=js",
            Ok(r#"<script>window.__appData = {"jobBoard":{"jobPostings":[{"id":"job-1","title":"Platform Engineer","locationName":"Austin"}]}};</script>"#.to_owned()),
        );

        let (sender, mut receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
        let fetcher_dyn: Arc<dyn ExploreFetcher> = fetcher;
        run_discovery_with_fetcher(
            test_state(&data_root),
            ExploreFilters::parse(&json!({"ats":["ashby"],"positive":["platform"]})),
            sender,
            fetcher_dyn,
        )
        .await;
        let mut events = Vec::new();
        while let Some(Ok(bytes)) = receiver.recv().await {
            events.push(serde_json::from_slice::<Value>(&bytes).unwrap());
        }

        let summary = events
            .iter()
            .find(|event| event["kind"] == "summary")
            .unwrap();
        assert_eq!(summary["postingsDroppedNoDate"], 1);
        assert_eq!(summary["incomplete"], json!(["ashby"]));
        assert_eq!(summary["matches"], 0);
        assert_eq!(events.last().unwrap()["count"], 0);
    }

    #[tokio::test]
    async fn ac_329_ashby_embed_rejects_missing_or_changed_board_data() {
        for html in [
            "<html>no Ashby payload</html>",
            "<script>window.__appData = {\"jobBoard\":null};</script>",
            "<script>window.__appData = {\"jobBoard\":{\"jobPostings\":{}}};</script>",
        ] {
            let fetcher = FixtureFetcher::default();
            fetcher.put_get(
                "https://api.ashbyhq.com/posting-api/job-board/acme?includeCompensation=true",
                Err("HTTP response exceeded maxBytes (67108864)".to_owned()),
            );
            fetcher.put_text(
                "https://jobs.ashbyhq.com/acme?embed=js",
                Ok(html.to_owned()),
            );
            let result = fetch_board(
                "ashby",
                &BoardTarget {
                    company: "acme".to_owned(),
                    slug: "acme".to_owned(),
                    tenant: None,
                    instance: None,
                    site: None,
                },
                &fetcher,
                1_800_000_000_000,
                1_800_000_000_000,
                None,
            )
            .await;
            assert!(result.is_err(), "unexpectedly accepted embed HTML: {html}");
        }
    }

    #[tokio::test]
    async fn ac_330_workday_incomplete_coverage_reaches_explore_summary() {
        let root = TestRoot::new();
        let data_root = root.0.join("data-root");
        let cache_dir = ensure_cache_directory(&data_root).unwrap();
        fs::write(cache_dir.join("workday.json"), br#"["acme|wd5|External"]"#).unwrap();

        let fetcher = Arc::new(FixtureFetcher::default());
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(
                url,
                "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/jobs"
            );
            let applied = body["appliedFacets"].as_object().unwrap();
            if applied.is_empty() {
                let offset = body["offset"].as_u64().unwrap();
                Ok(json!({
                    "total": 2000,
                    "facets": if offset == 0 {
                        json!([{"facetParameter":"jobFamily","values":[
                            {"id":"a","count":1500}, {"id":"b","count":1200}
                        ]}])
                    } else {
                        json!([])
                    },
                    "jobPostings": [],
                }))
            } else {
                Err("temporary Workday facet failure".to_owned())
            }
        });

        let (sender, mut receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
        let fetcher_dyn: Arc<dyn ExploreFetcher> = fetcher;
        run_discovery_with_fetcher(
            test_state(&data_root),
            ExploreFilters::parse(&json!({"ats":["workday"]})),
            sender,
            fetcher_dyn,
        )
        .await;
        let mut events = Vec::new();
        while let Some(Ok(bytes)) = receiver.recv().await {
            events.push(serde_json::from_slice::<Value>(&bytes).unwrap());
        }

        let summary = events
            .iter()
            .find(|event| event["kind"] == "summary")
            .unwrap();
        assert_eq!(summary["incomplete"], json!(["workday"]));
    }

    #[tokio::test]
    async fn ac_331_default_explore_suppresses_known_and_blacklisted_postings() {
        let root = TestRoot::new();
        let data_root = root.0.join("data-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let history_path = data_dir.join("scan-history.tsv");
        let pipeline_path = data_dir.join("pipeline.md");
        let applications_path = data_dir.join("applications.md");
        let blacklist_path = data_dir.join("blacklist.md");
        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\n",
            "https://boards.greenhouse.io/acme/jobs/1001?utm_source=history\t2026-12-12\tgreenhouse-full\tHistorical Role\tacme\tadded\n",
            "https://boards.greenhouse.io/acme/jobs/1002\t2026-12-12\tgreenhouse-full\tEngineer\tacme\tskipped_title\n",
        );
        let pipeline = "- [ ] https://boards.greenhouse.io/acme/jobs/1003?utm_source=pipeline | Acme | Pipeline Role\n";
        let applications = "| App | https://boards.greenhouse.io/acme/jobs/1004?utm_source=tracker | submitted |\n";
        let blacklist = concat!(
            "| Company | Since | Scope | Reason |\n",
            "| --- | --- | --- | --- |\n",
            "| blocked | 2026-01-01 | company | do not apply |\n",
            "| example.test | 2026-01-01 | domain | do not apply |\n",
        );
        fs::write(&history_path, history).unwrap();
        fs::write(&pipeline_path, pipeline).unwrap();
        fs::write(&applications_path, applications).unwrap();
        fs::write(&blacklist_path, blacklist).unwrap();

        let cache_dir = ensure_cache_directory(&data_root).unwrap();
        fs::write(cache_dir.join("greenhouse.json"), br#"["acme","blocked"]"#).unwrap();
        let published = Utc::now().timestamp_millis();
        let posting = |url: &str, title: &str| {
            json!({
                "title": title,
                "absolute_url": url,
                "first_published": published,
                "location": {"name": "Remote"},
            })
        };
        let fetcher = Arc::new(FixtureFetcher::default());
        fetcher.put_get(
            "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true",
            Ok(json!({"jobs":[
                posting("https://boards.greenhouse.io/acme/jobs/1001", "Historical Role"),
                posting("https://boards.greenhouse.io/acme/jobs/1002", "Engineer"),
                posting("https://boards.greenhouse.io/acme/jobs/1003", "Pipeline Role"),
                posting("https://boards.greenhouse.io/acme/jobs/1004", "Tracker Role"),
                posting("https://careers.example.test/blocked-domain", "Blacklisted Domain Role"),
                posting("https://careers.notexample.test/lookalike-domain", "Lookalike Domain Role"),
                posting("https://boards.greenhouse.io/acme/jobs/1007", "New Role"),
            ]})),
        );
        fetcher.put_get(
            "https://boards-api.greenhouse.io/v1/boards/blocked/jobs?content=true",
            Ok(json!({"jobs":[posting("https://boards.greenhouse.io/blocked/jobs/2001", "Blacklisted Company Role")] })),
        );

        let (sender, mut receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
        run_discovery_with_fetcher(
            test_state(&data_root),
            ExploreFilters::parse(&json!({"ats":["greenhouse"]})),
            sender,
            fetcher,
        )
        .await;
        let mut events = Vec::new();
        while let Some(Ok(bytes)) = receiver.recv().await {
            events.push(serde_json::from_slice::<Value>(&bytes).unwrap());
        }

        let mut offered_urls = events
            .iter()
            .filter(|event| event["kind"] == "offer")
            .filter_map(|event| event["offer"]["url"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        offered_urls.sort();
        assert_eq!(
            offered_urls,
            [
                "https://boards.greenhouse.io/acme/jobs/1002",
                "https://boards.greenhouse.io/acme/jobs/1007",
                "https://careers.notexample.test/lookalike-domain",
            ]
        );
        let summary = events
            .iter()
            .find(|event| event["kind"] == "summary")
            .unwrap();
        assert_eq!(summary["matches"], 3);
        assert_eq!(fs::read_to_string(&history_path).unwrap(), history);
        assert_eq!(fs::read_to_string(&pipeline_path).unwrap(), pipeline);
        assert_eq!(
            fs::read_to_string(&applications_path).unwrap(),
            applications
        );
        assert_eq!(fs::read_to_string(&blacklist_path).unwrap(), blacklist);
    }

    #[tokio::test]
    async fn ac_388_explore_suppresses_history_roles_and_same_source_changed_url_duplicates() {
        let root = TestRoot::new();
        let data_root = root.0.join("data-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let portals_path = data_root.join("portals.yml");
        let history_path = data_dir.join("scan-history.tsv");
        let pipeline_path = data_dir.join("pipeline.md");
        let applications_path = data_dir.join("applications.md");
        let portals = concat!(
            "company_aliases:\n",
            "  Acme: [acme]\n",
            "scan_history:\n",
            "  dedup_include_location: true\n",
            "  dedup_include_language: true\n",
        );
        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
            "https://boards.greenhouse.io/acme/jobs/seed\t2026-12-14\tgreenhouse-full\tPlatform Engineer\tAcme\tadded\tRemote\t\t\t\t\t\tREQ-1\ten\n",
        );
        let pipeline = "## Pending\n";
        let applications = "";
        fs::write(&portals_path, portals).unwrap();
        fs::write(&history_path, history).unwrap();
        fs::write(&pipeline_path, pipeline).unwrap();
        fs::write(&applications_path, applications).unwrap();
        let read_only_inputs = [portals_path, history_path, pipeline_path, applications_path]
            .into_iter()
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect::<Vec<_>>();

        let cache_dir = ensure_cache_directory(&data_root).unwrap();
        fs::write(cache_dir.join("greenhouse.json"), br#"["acme"]"#).unwrap();
        fs::write(cache_dir.join("lever.json"), br#"["acme"]"#).unwrap();
        let published = Utc::now().timestamp_millis();
        let posting = |url: &str, title: &str, location: &str| {
            json!({
                "title": title,
                "absolute_url": url,
                "first_published": published,
                "location": {"name": location},
            })
        };
        let fetcher = Arc::new(FixtureFetcher::default());
        fetcher.put_get(
            "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true",
            Ok(json!({"jobs":[
                posting("https://boards.greenhouse.io/acme/jobs/history-role?lang=en", "Platform Engineer", "Remote"),
                posting("https://boards.greenhouse.io/acme/jobs/designer-first", "Product Designer", "Remote"),
                posting("https://boards.greenhouse.io/acme/jobs/designer-same-source", "Product Designer", "Remote"),
                posting("https://boards.greenhouse.io/acme/jobs/platform-french?lang=fr", "Platform Engineer", "Remote"),
                posting("https://boards.greenhouse.io/acme/jobs/platform-french-duplicate?lang=fr", "Platform Engineer", "Remote"),
                posting("https://boards.greenhouse.io/acme/jobs/platform-french?lang=de", "Platform Engineer", "Remote"),
                posting("https://boards.greenhouse.io/acme/jobs/platform-french?lang=de&utm_source=feed", "Platform Engineer", "Remote"),
                posting("https://boards.greenhouse.io/acme/jobs/platform-berlin", "Platform Engineer", "Berlin"),
                posting("https://boards.greenhouse.io/acme/jobs/platform-berlin-duplicate", "Platform Engineer", "Berlin"),
            ]})),
        );
        fetcher.put_get(
            "https://api.lever.co/v0/postings/acme?limit=100&skip=0",
            Ok(json!([{
                "text": "Product Designer",
                "hostedUrl": "https://jobs.lever.co/acme/designer-cross-source",
                "createdAt": published,
                "categories": {"location": "Remote"},
            }])),
        );

        let (sender, mut receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
        run_discovery_with_fetcher(
            test_state(&data_root),
            ExploreFilters::parse(&json!({"ats":["greenhouse", "lever"]})),
            sender,
            fetcher,
        )
        .await;
        let mut events = Vec::new();
        while let Some(Ok(bytes)) = receiver.recv().await {
            events.push(serde_json::from_slice::<Value>(&bytes).unwrap());
        }
        let offered_urls = events
            .iter()
            .filter(|event| event["kind"] == "offer")
            .filter_map(|event| event["offer"]["url"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        assert_eq!(
            offered_urls,
            [
                "https://boards.greenhouse.io/acme/jobs/designer-first",
                "https://boards.greenhouse.io/acme/jobs/platform-french?lang=fr",
                "https://boards.greenhouse.io/acme/jobs/platform-french?lang=de",
                "https://boards.greenhouse.io/acme/jobs/platform-berlin",
                "https://jobs.lever.co/acme/designer-cross-source",
            ]
        );
        let summary = events
            .iter()
            .find(|event| event["kind"] == "summary")
            .unwrap();
        assert_eq!(summary["matches"], 5);
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }
    }

    #[test]
    fn ac_388_explore_preserves_requisition_location_and_language_exceptions() {
        let root = TestRoot::new();
        let data_root = root.0.join("data-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            data_dir.join("scan-history.tsv"),
            concat!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
                "https://jobs.test/history\t2026-12-14\tgreenhouse-full\tEngineer\tAcme\tadded\tRemote\t\t\t\t\t\tREQ-1\ten\n",
            ),
        )
        .unwrap();
        let aliases: YamlValue = serde_yaml_ng::from_str("Acme: [acme]\n").unwrap();
        let suppression = ExploreDedup::load_with_settings_and_location(
            &data_root,
            &data_root,
            None,
            true,
            true,
            Some(&aliases),
        )
        .unwrap();
        let request_roles = RequestCompanyRoles::default();
        let candidate = |location, requisition_id, language, url| CompanyRoleCandidate {
            company: "acme",
            title: "Engineer",
            location,
            requisition_id,
            language,
            url,
        };

        assert!(suppression.has_seen_company_role_with_request(
            &request_roles,
            candidate(
                "Remote",
                Some("REQ-1"),
                Some("en"),
                "https://jobs.test/changed-duplicate",
            ),
        ));
        assert!(!suppression.has_seen_company_role_with_request(
            &request_roles,
            candidate(
                "Remote",
                Some("REQ-2"),
                Some("en"),
                "https://jobs.test/changed-requisition",
            ),
        ));
        assert!(!suppression.has_seen_company_role_with_request(
            &request_roles,
            candidate(
                "Remote",
                Some("REQ-1"),
                Some("fr"),
                "https://jobs.test/changed-language",
            ),
        ));
        assert!(!suppression.has_seen_company_role_with_request(
            &request_roles,
            candidate(
                "Berlin",
                Some("REQ-1"),
                Some("en"),
                "https://jobs.test/changed-location",
            ),
        ));
        assert!(!suppression.has_seen_company_role_with_request(
            &request_roles,
            candidate(
                "Remote",
                None,
                Some("en"),
                "https://acme.wd5.myworkdayjobs.com/External/job/Remote/Engineer_REQ-2",
            ),
        ));
    }

    #[tokio::test]
    async fn ac_330_workday_clamped_board_recovers_additively_and_deduplicates() {
        let fetcher = FixtureFetcher::default();
        let endpoint = "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/jobs";
        let calls = Arc::new(std::sync::Mutex::new(Vec::<(usize, String)>::new()));
        let calls_for_responder = Arc::clone(&calls);
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let offset = body["offset"].as_u64().unwrap() as usize;
            let applied = body["appliedFacets"].as_object().unwrap();
            let key = applied
                .iter()
                .map(|(name, values)| format!("{name}={}", values[0].as_str().unwrap()))
                .collect::<Vec<_>>()
                .join("&");
            calls_for_responder
                .lock()
                .unwrap()
                .push((offset, key.clone()));

            let jobs = if key.is_empty() {
                (0..20)
                    .map(|index| {
                        let number = offset + index;
                        let id = if number == 0 {
                            "shared".to_owned()
                        } else {
                            format!("root_{number:04}")
                        };
                        json!({
                            "title": format!("Root role {number}"),
                            "externalPath": format!("/job/Remote/Engineer_{id}"),
                            "postedOn": "Posted Today",
                            "locationsText": "Remote",
                        })
                    })
                    .collect::<Vec<_>>()
            } else {
                let tag = key.replace('=', "_");
                (0..20)
                    .map(|index| {
                        let id = if index == 0 {
                            "shared".to_owned()
                        } else {
                            format!("{tag}_{index:02}")
                        };
                        json!({
                            "title": format!("Slice role {tag} {index}"),
                            "externalPath": format!("/job/Remote/Engineer_{id}"),
                            "postedOn": "Posted Today",
                            "locationsText": "Remote",
                        })
                    })
                    .collect::<Vec<_>>()
            };
            let is_root = key.is_empty();
            Ok(json!({
                "total": if is_root { 2000 } else { 20 },
                "facets": if is_root && offset == 0 {
                    json!([{"facetParameter":"jobFamily","values":[
                        {"id":"a","count":1500}, {"id":"b","count":1200}
                    ]}])
                } else {
                    json!([])
                },
                "jobPostings": jobs,
            }))
        });

        let board = fetch_board(
            "workday",
            &BoardTarget {
                company: "Acme".to_owned(),
                slug: "acme".to_owned(),
                tenant: Some("acme".to_owned()),
                instance: Some("wd5".to_owned()),
                site: Some("External".to_owned()),
            },
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();

        let calls = calls.lock().unwrap();
        let root_calls = calls.iter().filter(|(_, key)| key.is_empty()).count();
        let slice_keys: HashSet<_> = calls
            .iter()
            .filter(|(_, key)| !key.is_empty())
            .map(|(_, key)| key.as_str())
            .collect();
        assert_eq!(
            root_calls, 100,
            "the unfaceted ceiling is the coverage floor"
        );
        assert_eq!(slice_keys, HashSet::from(["jobFamily=a", "jobFamily=b"]));
        assert_eq!(
            board.jobs.len(),
            2038,
            "the shared posting must be counted once"
        );
        assert!(!board.truncated, "both facet slices completed the recovery");
    }

    #[test]
    fn ac_330_workday_facet_selection_ignores_nested_and_unusable_values() {
        let facets = json!([
            {"facetParameter":"jobFamily","values":[
                {"id":"a","count":1500}, {"id":"b","count":1200}
            ]},
            {"facetParameter":"oneValue","values":[{"id":"only","count":2700}]},
            {"facetParameter":"locationMainGroup","values":[
                {"id":null,"count":null,"values":[
                    {"id":"nested-a","count":8400}, {"id":"nested-b","count":8400}
                ]}
            ]}
        ])
        .as_array()
        .unwrap()
        .clone();
        let none_excluded = HashSet::new();

        assert_eq!(
            workday_true_total_from_facets(&facets, &none_excluded),
            Some(2700)
        );
        let chosen = choose_workday_split_facet(&facets, &none_excluded, None).unwrap();
        assert_eq!(chosen.parameter, "jobFamily");
        assert_eq!(chosen.values.len(), 2);

        let slice_facets = json!([
            {"facetParameter":"jobFamily","values":[
                {"id":"a","count":2600}, {"id":"b","count":100}
            ]},
            {"facetParameter":"timeType","values":[
                {"id":"full","count":10}, {"id":"part","count":10}
            ]}
        ])
        .as_array()
        .unwrap()
        .clone();
        let excluded = HashSet::from(["jobFamily".to_owned()]);
        assert_eq!(
            workday_true_total_from_facets(&slice_facets, &excluded),
            Some(20)
        );
        assert!(workday_facet_accounts_for_total(
            20,
            &slice_facets,
            &excluded
        ));
        let applied = Map::from_iter([("jobFamily".to_owned(), json!(["a"]))]);
        assert!(!workday_is_clamped(Some(20), &slice_facets, &applied));
    }

    #[tokio::test]
    async fn ac_330_workday_split_uses_disjunctive_facets_and_location_hints() {
        let endpoint = "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/jobs";
        let fetcher = FixtureFetcher::default();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_for_responder = Arc::clone(&calls);
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let key = ac_330_workday_applied_key(&body["appliedFacets"]);
            calls_for_responder.lock().unwrap().push(key.clone());
            let (facets, prefix) = match key.as_str() {
                "" => (
                    json!([{"facetParameter":"jobFamily","values":[
                        {"id":"a","count":2600}, {"id":"b","count":100}
                    ]}]),
                    "root",
                ),
                "jobFamily=a" => (
                    json!([
                        {"facetParameter":"jobFamily","values":[
                            {"id":"a","count":2600}, {"id":"b","count":100}
                        ]},
                        {"facetParameter":"timeType","values":[
                            {"id":"full","count":10}, {"id":"part","count":10}
                        ]}
                    ]),
                    "a",
                ),
                "jobFamily=b" => (json!([]), "b"),
                _ => return Err(format!("unexpected Workday slice: {key}")),
            };
            Ok(json!({
                "total": 20,
                "facets": facets,
                "jobPostings": ac_330_workday_rows(prefix, 0, 20),
            }))
        });
        let disjunctive = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();
        assert!(!disjunctive.truncated);
        {
            let calls = calls.lock().unwrap();
            assert_eq!(
                calls.iter().cloned().collect::<HashSet<_>>(),
                HashSet::from([
                    String::new(),
                    "jobFamily=a".to_owned(),
                    "jobFamily=b".to_owned(),
                ])
            );
            assert!(calls.iter().all(|key| !key.contains("timeType")));
        }

        let fetcher = FixtureFetcher::default();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_for_responder = Arc::clone(&calls);
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let key = ac_330_workday_applied_key(&body["appliedFacets"]);
            calls_for_responder.lock().unwrap().push(key.clone());
            let facets = if key.is_empty() {
                json!([
                    {"facetParameter":"locationCountry","descriptor":"Country","values":[
                        {"id":"us","descriptor":"United States","count":600},
                        {"id":"in","descriptor":"India","count":2100}
                    ]},
                    {"facetParameter":"jobFamily","descriptor":"Job Family","values":[
                        {"id":"a","count":1500}, {"id":"b","count":1200}
                    ]}
                ])
            } else if key == "locationCountry=us" {
                json!([])
            } else {
                return Err(format!("unexpected location slice: {key}"));
            };
            Ok(json!({
                "total": 20,
                "facets": facets,
                "jobPostings": ac_330_workday_rows("location", 0, 20),
            }))
        });
        let filters = ExploreFilters::parse(&json!({"allow":["United States"]}));
        let hints = filters.workday_location_hints();
        let location_scoped = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            hints.as_ref(),
        )
        .await
        .unwrap();
        assert!(!location_scoped.truncated);
        assert_eq!(calls.lock().unwrap().as_slice(), ["", "locationCountry=us"]);
    }

    #[tokio::test]
    async fn ac_330_workday_split_bounds_depth_and_preserves_partial_results() {
        let endpoint = "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/jobs";
        let fetcher = FixtureFetcher::default();
        let depths = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
        let depths_for_responder = Arc::clone(&depths);
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let applied = body["appliedFacets"].as_object().unwrap();
            let depth = applied.len();
            depths_for_responder.lock().unwrap().push(depth);
            let facets = json!([{
                "facetParameter": format!("facet-{depth}"),
                "values": [{"id":"x","count":2600},{"id":"y","count":2600}]
            }]);
            let prefix = format!(
                "depth-{depth}-{}",
                ac_330_workday_applied_key(&body["appliedFacets"])
            );
            Ok(json!({
                "total": 20,
                "facets": facets,
                "jobPostings": ac_330_workday_rows(&prefix, 0, 20),
            }))
        });
        let depth_limited = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();
        {
            let depths = depths.lock().unwrap();
            assert_eq!(depths.len(), 7);
            assert_eq!(depths.iter().max(), Some(&2));
        }
        assert!(depth_limited.truncated);

        let fetcher = FixtureFetcher::default();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_for_responder = Arc::clone(&calls);
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let key = ac_330_workday_applied_key(&body["appliedFacets"]);
            calls_for_responder.lock().unwrap().push(key.clone());
            if key == "jobFamily=a" {
                return Err("temporary Workday slice failure".to_owned());
            }
            if key.is_empty() {
                let offset = body["offset"].as_u64().unwrap() as usize;
                return Ok(json!({
                    "total": 2000,
                    "facets": if offset == 0 {
                        json!([{"facetParameter":"jobFamily","values":[
                            {"id":"a","count":1500},{"id":"b","count":1200}
                        ]}])
                    } else { json!([]) },
                    "jobPostings": ac_330_workday_rows("root-failure", offset, 20),
                }));
            }
            Ok(json!({
                "total": 20,
                "facets": [],
                "jobPostings": ac_330_workday_rows("slice-b", 0, 20),
            }))
        });
        let partial = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();
        assert_eq!(partial.jobs.len(), 2020);
        assert!(partial.truncated);
        let calls = calls.lock().unwrap();
        assert!(calls.iter().any(|key| key == "jobFamily=a"));
        assert!(calls.iter().any(|key| key == "jobFamily=b"));
    }

    #[tokio::test]
    async fn ac_330_workday_split_marks_material_undercoverage_incomplete() {
        let endpoint = "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/jobs";
        let fetcher = FixtureFetcher::default();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_for_responder = Arc::clone(&calls);
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let key = ac_330_workday_applied_key(&body["appliedFacets"]);
            calls_for_responder.lock().unwrap().push(key.clone());
            let facets = if key.is_empty() {
                json!([
                    {"facetParameter":"jobFamily","values":[
                        {"id":"a","count":1500},{"id":"b","count":1200}
                    ]},
                    {"facetParameter":"tier","values":[
                        {"id":"t1","count":500},{"id":"t2","count":500}
                    ]}
                ])
            } else if key.starts_with("tier=") {
                json!([])
            } else {
                return Err(format!("unexpected undercoverage slice: {key}"));
            };
            Ok(json!({
                "total": 20,
                "facets": facets,
                "jobPostings": ac_330_workday_rows("undercovered", 0, 20),
            }))
        });
        let undercovered = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();
        assert!(undercovered.truncated);
        assert_eq!(calls.lock().unwrap().as_slice(), ["", "tier=t1", "tier=t2"]);

        let fetcher = FixtureFetcher::default();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_for_responder = Arc::clone(&calls);
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let key = ac_330_workday_applied_key(&body["appliedFacets"]);
            calls_for_responder.lock().unwrap().push(key.clone());
            let facets = if key.is_empty() {
                json!([
                    {"facetParameter":"jobFamily","values":[
                        {"id":"jf1","count":800},{"id":"jf2","count":783},{"id":"jf3","count":783}
                    ]},
                    {"facetParameter":"locType","values":[
                        {"id":"l1","count":1184},{"id":"l2","count":1183}
                    ]},
                    {"facetParameter":"timeType","values":[
                        {"id":"tt1","count":1200},{"id":"tt2","count":1090}
                    ]}
                ])
            } else if key.starts_with("jobFamily=") {
                json!([])
            } else {
                return Err(format!("unexpected noise slice: {key}"));
            };
            Ok(json!({
                "total": 20,
                "facets": facets,
                "jobPostings": ac_330_workday_rows("facet-noise", 0, 20),
            }))
        });
        let normal_disagreement = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();
        assert!(!normal_disagreement.truncated);
        assert_eq!(calls.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn ac_330_workday_split_enforces_slice_and_page_budgets() {
        let endpoint = "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/jobs";
        let fetcher = FixtureFetcher::default();
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let depth = body["appliedFacets"].as_object().unwrap().len();
            let facets = if depth < 2 {
                json!([{
                    "facetParameter": format!("facet-{depth}"),
                    "values": (0..24).map(|index| json!({
                        "id": format!("v{index}"), "count": 2600
                    })).collect::<Vec<_>>(),
                }])
            } else {
                json!([])
            };
            Ok(json!({
                "total": 20,
                "facets": facets,
                "jobPostings": ac_330_workday_rows("slice-budget", 0, 20),
            }))
        });
        let slice_limited = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 101);
        assert!(slice_limited.truncated);

        let fetcher = FixtureFetcher::default();
        fetcher.respond_posts_with(move |url, body| {
            assert_eq!(url, endpoint);
            let depth = body["appliedFacets"].as_object().unwrap().len();
            let facets = json!([{
                "facetParameter": format!("facet-{depth}"),
                "values": (0..24).map(|index| json!({
                    "id": format!("v{index}"), "count": 2600
                })).collect::<Vec<_>>(),
            }]);
            Ok(json!({
                "total": 2000,
                "facets": facets,
                "jobPostings": ac_330_workday_rows("page-budget", 0, 20),
            }))
        });
        let page_limited = fetch_board(
            "workday",
            &ac_330_workday_target(),
            &fetcher,
            1_799_000_000_000,
            1_800_000_000_000,
            None,
        )
        .await
        .unwrap();
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 500);
        assert!(page_limited.truncated);
    }

    #[tokio::test]
    async fn ac_330_workday_healthy_and_date_window_complete_boards_skip_splits() {
        let endpoint = "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/jobs";
        for scenario in ["healthy", "past-window", "undated"] {
            let fetcher = FixtureFetcher::default();
            let calls = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
            let calls_for_responder = Arc::clone(&calls);
            fetcher.respond_posts_with(move |url, body| {
                assert_eq!(url, endpoint);
                let offset = body["offset"].as_u64().unwrap() as usize;
                calls_for_responder.lock().unwrap().push(offset);
                let (total, facets, mut rows, page_size) = match scenario {
                    "healthy" => (
                        30,
                        json!([{"facetParameter":"jobFamily","values":[
                            {"id":"a","count":20},{"id":"b","count":10}
                        ]}]),
                        ac_330_workday_rows("healthy", offset, if offset == 0 { 20 } else { 10 }),
                        20,
                    ),
                    "past-window" => (
                        2000,
                        json!([{"facetParameter":"jobFamily","values":[
                            {"id":"a","count":1500},{"id":"b","count":1200}
                        ]}]),
                        ac_330_workday_rows("old", offset, 20),
                        20,
                    ),
                    _ => (
                        2000,
                        json!([{"facetParameter":"jobFamily","values":[
                            {"id":"a","count":1500},{"id":"b","count":1200}
                        ]}]),
                        ac_330_workday_rows("undated", offset, 20),
                        20,
                    ),
                };
                if scenario == "past-window" && offset > 0 {
                    for row in &mut rows {
                        row["postedOn"] = json!("Posted 20 Days Ago");
                    }
                }
                if scenario == "undated" {
                    for row in &mut rows {
                        row["postedOn"] = json!("Posted 30+ Days Ago");
                    }
                }
                Ok(json!({
                    "total": total,
                    "facets": if offset == 0 { facets } else { json!([]) },
                    "jobPostings": rows.into_iter().take(page_size).collect::<Vec<_>>(),
                }))
            });
            let board = fetch_board(
                "workday",
                &ac_330_workday_target(),
                &fetcher,
                1_799_395_200_000,
                1_800_000_000_000,
                None,
            )
            .await
            .unwrap();
            let expected_offsets: &[usize] = match scenario {
                "healthy" | "past-window" => &[0, 20],
                _ => &[0],
            };
            assert_eq!(
                calls.lock().unwrap().as_slice(),
                expected_offsets,
                "{scenario}"
            );
            assert!(
                !board.truncated,
                "{scenario} is complete for this Explore window"
            );
        }
    }

    #[test]
    fn ac_327_board_targets_validate_slugs_and_workday_dataset_rows() {
        let targets = board_targets(
            "workday",
            &[
                Value::String("acme|wd5|External".to_owned()),
                Value::String("wd5|wd5|External".to_owned()),
                Value::String("unsafe/tenant|wd5|External".to_owned()),
                Value::String("acme|wd5|External".to_owned()),
            ],
        );
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].company, "acme");
    }

    #[tokio::test]
    async fn ac_326_native_scan_emits_expected_ndjson_events_without_persisting_offers() {
        let root = TestRoot::new();
        let data_root = root.0.join("data-root");
        fs::create_dir_all(data_root.join("config")).unwrap();
        fs::write(
            data_root.join("config/profile.yml"),
            "target_roles:\n  primary: [Platform Engineer]\n",
        )
        .unwrap();
        let cache_dir = ensure_cache_directory(&data_root).unwrap();
        fs::write(cache_dir.join("greenhouse.json"), br#"["acme"]"#).unwrap();

        let fetcher = Arc::new(FixtureFetcher::default());
        let board_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        fetcher.put_get(
            board_url,
            Ok(json!({
                "jobs": [{
                    "title": "Platform Engineer",
                    "absolute_url": "https://boards.greenhouse.io/acme/jobs/1",
                    "first_published": Utc::now().to_rfc3339(),
                    "location": {"name": "Remote"},
                    "content": "Remote role"
                }]
            })),
        );

        let (sender, mut receiver) = mpsc::channel::<Result<Bytes, Infallible>>(32);
        run_discovery_with_fetcher(
            test_state(&data_root),
            ExploreFilters::parse(&json!({"ats":["greenhouse"],"positive":["platform"]})),
            sender,
            fetcher,
        )
        .await;
        let mut events = Vec::new();
        while let Some(Ok(bytes)) = receiver.recv().await {
            events.push(serde_json::from_slice::<Value>(&bytes).unwrap());
        }

        let kinds = events
            .iter()
            .filter_map(|event| event["kind"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                "start", "atsStart", "offer", "progress", "atsDone", "summary", "done"
            ]
        );
        assert_eq!(events[0]["sinceDays"], 7);
        assert_eq!(events[2]["offer"]["matchedKeyword"], "platform");
        assert_eq!(events[2]["offer"]["fit"]["band"], "strong");
        assert_eq!(events[2]["offer"]["source"], "greenhouse-full");
        assert_eq!(events[5]["companiesScanned"], 1);
        assert_eq!(events[5]["companiesAvailable"], 1);
        assert_eq!(events[5]["incomplete"], Value::Null);
        assert_eq!(events[6]["count"], 1);
        assert_eq!(events[6]["cost"], json!({"tokens":0,"usd":0}));
        assert!(!data_root.join("data/pipeline.md").exists());
        assert!(!data_root.join("data/scan-history.tsv").exists());
    }

    #[tokio::test]
    async fn ac_328_china_preset_streams_selected_provider_offers_and_outcomes() {
        let fetcher = Arc::new(FixtureFetcher::default());
        fetcher.put_get(
            "https://careers.tencent.com/tencentcareer/api/post/Query",
            Ok(json!({"Data":{"Count":1,"Posts":[{
                "RecruitPostName":"Engineer",
                "PostId":"t-1",
                "LocationName":"Beijing",
                "LastUpdateTime":"2026年12月10日"
            }]}})),
        );
        fetcher.put_post(
            "https://jobs.bytedance.com/api/v1/search/job/posts",
            Ok(json!({"code":0,"data":{"count":1,"job_post_list":[{
                "title":"Engineer",
                "id":"bd-1",
                "city_list":[{"name":"Beijing"}],
                "publish_time":Utc::now().timestamp_millis()
            }]}})),
        );
        fetcher.put_post(
            "https://zhaopin.meituan.com/api/official/job/getJobList",
            Ok(json!({"data":{"page":{"totalCount":1},"list":[{
                "name":"Engineer",
                "jobUnionId":"mt-1",
                "cityList":[{"name":"Beijing"}],
                "refreshTime":"2026-12-10T00:00:00Z"
            }]}})),
        );

        let events = china_events(
            ChinaRequest {
                employers: CHINA_EMPLOYERS.iter().map(|id| (*id).to_owned()).collect(),
                positive: vec!["Engineer".to_owned()],
                allow: vec!["Beijing".to_owned()],
            },
            fetcher,
        )
        .await;
        assert_eq!(events[0]["kind"], "start");
        assert_eq!(events[0]["ats"], json!(CHINA_EMPLOYERS));
        assert_eq!(events[0]["sinceDays"], 0);
        assert_eq!(events[0]["limit"], 0);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["kind"] == "atsStart")
                .count(),
            3
        );
        let offers = events
            .iter()
            .filter(|event| event["kind"] == "offer")
            .collect::<Vec<_>>();
        assert_eq!(offers.len(), 3);
        assert_eq!(
            offers
                .iter()
                .filter_map(|event| event["offer"]["source"].as_str())
                .collect::<HashSet<_>>(),
            HashSet::from(["tencent", "bytedance", "meituan"])
        );
        assert!(
            offers
                .iter()
                .all(|event| event["offer"]["location"] == "Beijing")
        );
        let summary = events
            .iter()
            .find(|event| event["kind"] == "summary")
            .unwrap();
        assert_eq!(summary["employerOutcome"]["state"], "complete");
        assert_eq!(summary["companiesScanned"], 3);
        assert_eq!(summary["unreachable"], 0);
        let done = events.last().unwrap();
        assert_eq!(done["kind"], "done");
        assert_eq!(done["count"], 3);
        assert_eq!(done["cost"], json!({"tokens":0,"usd":0}));
    }

    #[tokio::test]
    async fn ac_328_china_preset_filters_by_positive_and_location_and_reports_caps() {
        let filters = ChinaRequest {
            employers: vec!["tencent".to_owned()],
            positive: vec!["Engineer".to_owned()],
            allow: vec!["Beijing".to_owned()],
        };
        let fetcher = FixtureFetcher::default();
        fetcher.put_get(
            "https://careers.tencent.com/tencentcareer/api/post/Query",
            Ok(json!({"Data":{"Count":3,"Posts":[
                {"RecruitPostName":"Engineer","PostId":"one","LocationName":"Beijing"},
                {"RecruitPostName":"Designer","PostId":"two","LocationName":"Beijing"},
                {"RecruitPostName":"Engineer","PostId":"three","LocationName":"Shanghai"}
            ]}})),
        );
        let filtered = scan_china_source("tencent", &filters, &fetcher).await;
        assert_eq!(filtered.state, "complete");
        assert_eq!(filtered.offers.len(), 1);
        assert!(filtered.offers[0].url.ends_with("postId=one"));

        let capped_fetcher = FixtureFetcher::default();
        capped_fetcher.put_get(
            "https://careers.tencent.com/tencentcareer/api/post/Query",
            Ok(json!({"Data":{"Count":1100,"Posts":[
                {"RecruitPostName":"Engineer","PostId":"one","LocationName":"Beijing"}
            ]}})),
        );
        let capped = scan_china_source("tencent", &filters, &capped_fetcher).await;
        assert_eq!(capped.state, "incomplete");
        assert_eq!(capped.reason, "page cap (10 pages) limits coverage");
        assert_eq!(capped.offers.len(), 1);
    }

    #[tokio::test]
    async fn ac_328_china_preset_retains_partial_offers_and_fails_all_failed_sources() {
        let partial_fetcher = Arc::new(FixtureFetcher::default());
        partial_fetcher.put_get(
            "https://careers.tencent.com/tencentcareer/api/post/Query",
            Ok(json!({"Data":{"Count":1,"Posts":[{
                "RecruitPostName":"Engineer",
                "PostId":"t-1",
                "LocationName":"Beijing"
            }]}})),
        );
        let partial = china_events(
            ChinaRequest {
                employers: vec!["tencent".to_owned(), "meituan".to_owned()],
                positive: Vec::new(),
                allow: Vec::new(),
            },
            partial_fetcher,
        )
        .await;
        assert_eq!(
            partial
                .iter()
                .find(|event| event["kind"] == "offer")
                .unwrap()["offer"]["source"],
            "tencent"
        );
        let summary = partial
            .iter()
            .find(|event| event["kind"] == "summary")
            .unwrap();
        assert_eq!(summary["employerOutcome"]["state"], "partial");
        assert_eq!(summary["incomplete"], json!(["meituan"]));
        assert!(!partial.iter().any(|event| event["kind"] == "error"));

        let failed = china_events(
            ChinaRequest {
                employers: vec!["tencent".to_owned(), "meituan".to_owned()],
                positive: Vec::new(),
                allow: Vec::new(),
            },
            Arc::new(FixtureFetcher::default()),
        )
        .await;
        let summary = failed
            .iter()
            .find(|event| event["kind"] == "summary")
            .unwrap();
        assert_eq!(summary["employerOutcome"]["state"], "failed");
        assert_eq!(
            failed
                .iter()
                .filter(|event| event["kind"] == "error")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn ac_327_directory_cache_uses_fresh_and_stale_entries_and_rejects_bad_rows() {
        let root = TestRoot::new();
        let data_root = root.0.join("data-root");
        let fetcher = FixtureFetcher::default();
        let url = dataset_url("greenhouse").unwrap();
        fetcher.put_get(&url, Ok(json!(["acme", "bad/slug"])));

        let (fresh, status, error) = load_directory("greenhouse", &data_root, &fetcher).await;
        assert_eq!(status, "ok");
        assert_eq!(fresh.len(), 2);
        assert!(error.is_none());
        assert_eq!(board_targets("greenhouse", &fresh).len(), 1);

        let cached_path = ensure_cache_directory(&data_root)
            .unwrap()
            .join("greenhouse.json");
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&cached_path)
            .unwrap();
        file.set_times(
            fs::FileTimes::new().set_modified(SystemTime::now() - DIRECTORY_TTL.saturating_mul(2)),
        )
        .unwrap();
        fetcher.put_get(&url, Err("offline".to_owned()));
        let (stale, status, error) = load_directory("greenhouse", &data_root, &fetcher).await;
        assert_eq!(status, "stale");
        assert_eq!(stale, fresh);
        assert_eq!(error.as_deref(), Some("offline"));
    }
}
