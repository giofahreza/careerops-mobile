use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    future::Future,
    path::Path,
    pin::Pin,
    sync::LazyLock,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use futures_util::future::join_all;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use url::Url;

use crate::{
    AppState, experience_filter,
    explore_dedup::{
        CompanyRoleCandidate, ExploreDedup, PostingLanguageVariant, RequestCompanyRoles,
    },
    fingerprint_core::{self, CrossListingCandidate, CrossListingMatch, FingerprintHistoryRow},
    listing_fingerprint, location_filter, portals_verify, profile, tier_filter, trust_filter,
    visa_filter, workplace_policy,
};

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;
const ASHBY_TIMEOUT: Duration = Duration::from_secs(30);
const ASHBY_MAX_BYTES: usize = 64 * 1024 * 1024;
const DESCRIPTION_CAP: usize = 4_000;
const MAX_PAGES_CAP: usize = 50;
const HIMALAYAS_PAGE_DELAY: Duration = Duration::from_millis(200);
const WP_JOB_MANAGER_PAGE_SIZE: usize = 100;
const WP_JOB_MANAGER_DEFAULT_MAX_PAGES: usize = 20;
const WP_JOB_MANAGER_MAX_PAGES: usize = 100;
const WP_JOB_MANAGER_PAGE_DELAY: Duration = Duration::from_secs(1);
const JOBICY_API_URL: &str = "https://jobicy.com/api/v2/remote-jobs";
const JOBICY_PAGE_SIZE: usize = 100;
const JOBICY_DEFAULT_MAX_PAGES: usize = 25;
const JOBICY_MAX_PAGES: usize = 100;
const JOBICY_MAX_CURSOR_LENGTH: usize = 4_096;
const JOBICY_PAGE_DELAY: Duration = Duration::from_millis(250);
const REMOTE_COM_API_URL: &str = "https://apply.remote.com/api/public/jobs";
const WEWORKREMOTELY_URL: &str = "https://weworkremotely.com/remote-jobs.rss";
const JOBSPRESSO_FEED_BASE_URL: &str = "https://jobspresso.co/feed/job_feed/";
const JOBSPRESSO_DEFAULT_URL: &str = "https://jobspresso.co/feed/job_feed/?posts_per_page=100";
const TENCENT_API_HOST: &str = "careers.metadata.com";
pub(crate) const TENCENT_API_URL: &str =
    "https://careers.metadata.com/tencentcareer/api/post/Query";
const TENCENT_PAGE_SIZE: usize = 100;
const TENCENT_DEFAULT_MAX_PAGES: usize = 100;
const TENCENT_PAGE_DELAY: Duration = Duration::from_millis(250);
const SMARTRECRUITERS_PAGE_SIZE: usize = 100;
const SMARTRECRUITERS_DEFAULT_MAX_PAGES: usize = 50;
const SMARTRECRUITERS_MAX_PAGES: usize = 300;
const SMARTRECRUITERS_PAGE_DELAY: Duration = Duration::from_millis(250);
const SMARTRECRUITERS_DETAIL_BATCH: usize = 5;
const LEVER_TIMEOUT: Duration = Duration::from_secs(30);
const LEVER_PAGE_SIZE: usize = 100;
const LEVER_MIN_PAGE_SIZE: usize = 10;
const LEVER_MAX_PAGES: usize = 30;
const LEVER_MAX_POSTINGS: usize = LEVER_PAGE_SIZE * LEVER_MAX_PAGES;
const LEVER_MAX_REQUESTS: usize = LEVER_MAX_PAGES * 4;
const LEVER_PAGE_BYTES: usize = 4 * 1024 * 1024;
const LEVER_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const LEVER_PAGE_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
struct LeverPageLimits {
    max_postings: usize,
    max_requests: usize,
    max_total_bytes: usize,
    page_delay: Duration,
}

static WWR_ITEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<item\b[^>]*>([\s\S]*?)</item>").expect("valid RSS item regex")
});
static RSS_ROOT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<rss\b").expect("valid RSS root regex"));
static RSS_CHANNEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<channel\b").expect("valid RSS channel regex"));
static HTML_ROOT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<html\b").expect("valid HTML root regex"));
static WWR_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<title\b[^>]*>([\s\S]*?)</title\s*>").expect("valid RSS title regex")
});
static WWR_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<link\b[^>]*>([\s\S]*?)</link\s*>").expect("valid RSS link regex")
});
static WWR_REGION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<region\b[^>]*>([\s\S]*?)</region\s*>").expect("valid RSS region regex")
});
static WWR_CATEGORY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<category\b[^>]*>([\s\S]*?)</category\s*>").expect("valid RSS category regex")
});
static WWR_PUBDATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<pubDate\b[^>]*>([\s\S]*?)</pubDate\s*>").expect("valid RSS pubDate regex")
});
static WWR_DESCRIPTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<description\b[^>]*>([\s\S]*?)</description\s*>")
        .expect("valid RSS description regex")
});
static WWR_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<type\b[^>]*>([\s\S]*?)</type\s*>").expect("valid RSS type regex")
});
static WWR_COUNTRY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<country\b[^>]*>([\s\S]*?)</country\s*>").expect("valid RSS country regex")
});
static JOBSPRESSO_COMPANY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<job_listing:company\b[^>]*>([\s\S]*?)</job_listing:company\s*>")
        .expect("valid Jobspresso company regex")
});
static JOBSPRESSO_LOCATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<job_listing:location\b[^>]*>([\s\S]*?)</job_listing:location\s*>")
        .expect("valid Jobspresso location regex")
});
static JOBSPRESSO_CONTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<content:encoded\b[^>]*>([\s\S]*?)</content:encoded\s*>")
        .expect("valid Jobspresso content regex")
});
static BAMBOOHR_REMOTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?-u:\bremote\b)").expect("valid BambooHR remote regex"));

type JsonFetchFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;
type TextFetchFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
type JsonFetchMetadataFuture<'a> =
    Pin<Box<dyn Future<Output = Result<JsonFetchResponse, String>> + Send + 'a>>;
type LeverJsonFetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Value, LeverJsonFetchError>> + Send + 'a>>;
type AshbyJsonFetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Value, AshbyJsonFetchError>> + Send + 'a>>;
type BambooHrFetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<portals_verify::BambooHrListResponse, String>> + Send + 'a>>;
type RedirectFetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + 'a>>;

#[derive(Clone, Debug, Eq, PartialEq)]
enum LeverJsonFetchError {
    TooLarge,
    Request(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum AshbyJsonFetchError {
    TooLarge,
    Request(String),
}

#[derive(Clone, Debug)]
struct JsonFetchResponse {
    value: Value,
    status: u16,
    content_type: Option<String>,
    age: Option<String>,
}

trait JsonFetcher: Send + Sync {
    fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a>;

    fn fetch_bamboohr_list<'a>(
        &'a self,
        url: &'a str,
        _timeout: Duration,
        _max_bytes: usize,
    ) -> BambooHrFetchFuture<'a> {
        Box::pin(async move {
            self.fetch(url)
                .await
                .map(portals_verify::BambooHrListResponse::Json)
        })
    }

    fn fetch_bamboohr_embed<'a>(
        &'a self,
        url: &'a str,
        _timeout: Duration,
        _max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        self.fetch(url)
    }

    fn fetch_smartrecruiters_list<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
        self.fetch(url)
    }

    fn fetch_greenhouse_list<'a>(
        &'a self,
        url: &'a str,
        _timeout: Option<Duration>,
        _max_bytes: Option<usize>,
    ) -> JsonFetchFuture<'a> {
        self.fetch(url)
    }

    fn fetch_lever_json<'a>(
        &'a self,
        url: &'a str,
        _timeout: Duration,
        _max_bytes: usize,
        _retry_transient: bool,
    ) -> LeverJsonFetchFuture<'a> {
        Box::pin(async move {
            self.fetch(url).await.map_err(|error| {
                if error.contains("exceeded maxBytes") {
                    LeverJsonFetchError::TooLarge
                } else {
                    LeverJsonFetchError::Request(error)
                }
            })
        })
    }

    fn fetch_ashby_json<'a>(
        &'a self,
        url: &'a str,
        _timeout: Duration,
        _max_bytes: usize,
    ) -> AshbyJsonFetchFuture<'a> {
        Box::pin(async move {
            self.fetch(url).await.map_err(|error| {
                if error.contains("exceeded maxBytes") {
                    AshbyJsonFetchError::TooLarge
                } else {
                    AshbyJsonFetchError::Request(error)
                }
            })
        })
    }

    fn fetch_ashby_embed<'a>(
        &'a self,
        url: &'a str,
        _timeout: Duration,
        _max_bytes: usize,
    ) -> TextFetchFuture<'a> {
        self.fetch_feed_text(url)
    }

    fn fetch_greenhouse_offices<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
        self.fetch(url)
    }

    fn fetch_greenhouse_detail<'a>(
        &'a self,
        url: &'a str,
        _timeout: Option<Duration>,
        _max_bytes: Option<usize>,
    ) -> JsonFetchFuture<'a> {
        self.fetch(url)
    }

    fn fetch_jobicy<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
        self.fetch(url)
    }

    fn fetch_text<'a>(&'a self, _url: &'a str) -> TextFetchFuture<'a> {
        Box::pin(async { Err("HTML provider fetch is unavailable".to_owned()) })
    }

    fn fetch_feed_text<'a>(&'a self, url: &'a str) -> TextFetchFuture<'a> {
        self.fetch_text(url)
    }

    fn fetch_with_metadata<'a>(&'a self, url: &'a str) -> JsonFetchMetadataFuture<'a> {
        Box::pin(async move {
            self.fetch(url).await.map(|value| JsonFetchResponse {
                value,
                status: 200,
                content_type: Some("application/json".to_owned()),
                age: None,
            })
        })
    }

    fn redirect<'a>(&'a self, _url: &'a str) -> RedirectFetchFuture<'a> {
        Box::pin(async { Err("redirect lookup is unavailable".to_owned()) })
    }
}

struct ProductionJsonFetcher {
    timeout: Duration,
    retry_transient: bool,
}

impl JsonFetcher for ProductionJsonFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            let max_response_bytes =
                crate::jd_fetch::provider_response_limit(url).unwrap_or(MAX_RESPONSE_BYTES);
            if let Some(tenant) = crate::jd_fetch::hibob_api_tenant(url) {
                return portals_verify::fetch_public_json_with_headers(
                    url,
                    Duration::from_secs(10),
                    max_response_bytes,
                    &[("companyidentifier", &tenant)],
                )
                .await;
            }
            if crate::jd_fetch::hirehive_api_request(url) {
                return portals_verify::fetch_public_json_with_headers(
                    url,
                    self.timeout,
                    max_response_bytes,
                    &[],
                )
                .await;
            }
            portals_verify::fetch_public_json(
                url,
                if url.starts_with("https://api.ashbyhq.com/posting-api/job-board/") {
                    Duration::from_secs(20)
                } else {
                    self.timeout
                },
                max_response_bytes,
                self.retry_transient,
            )
            .await
        })
    }

    fn fetch_bamboohr_list<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> BambooHrFetchFuture<'a> {
        Box::pin(async move {
            portals_verify::fetch_public_bamboohr_list(url, timeout, max_bytes).await
        })
    }

    fn fetch_bamboohr_embed<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> JsonFetchFuture<'a> {
        Box::pin(
            async move { portals_verify::fetch_public_json(url, timeout, max_bytes, false).await },
        )
    }

    fn fetch_greenhouse_list<'a>(
        &'a self,
        url: &'a str,
        timeout: Option<Duration>,
        max_bytes: Option<usize>,
    ) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            let max_response_bytes = max_bytes
                .or_else(|| crate::jd_fetch::provider_response_limit(url))
                .unwrap_or(MAX_RESPONSE_BYTES);
            portals_verify::fetch_public_greenhouse_list_json(
                url,
                timeout.unwrap_or(self.timeout),
                max_response_bytes,
            )
            .await
        })
    }

    fn fetch_lever_json<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
        retry_transient: bool,
    ) -> LeverJsonFetchFuture<'a> {
        Box::pin(async move {
            portals_verify::fetch_public_lever_json(url, timeout, max_bytes, retry_transient)
                .await
                .map_err(|error| match error {
                    portals_verify::LeverJsonError::TooLarge => LeverJsonFetchError::TooLarge,
                    portals_verify::LeverJsonError::Request(error) => {
                        LeverJsonFetchError::Request(error)
                    }
                })
        })
    }

    fn fetch_ashby_json<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> AshbyJsonFetchFuture<'a> {
        Box::pin(async move {
            portals_verify::fetch_public_ashby_feed_json(url, timeout, max_bytes)
                .await
                .map_err(|error| match error {
                    portals_verify::AshbyJsonError::TooLarge => AshbyJsonFetchError::TooLarge,
                    portals_verify::AshbyJsonError::Request(error) => {
                        AshbyJsonFetchError::Request(error)
                    }
                })
        })
    }

    fn fetch_ashby_embed<'a>(
        &'a self,
        url: &'a str,
        timeout: Duration,
        max_bytes: usize,
    ) -> TextFetchFuture<'a> {
        Box::pin(
            async move { portals_verify::fetch_public_ashby_text(url, timeout, max_bytes).await },
        )
    }

    fn fetch_smartrecruiters_list<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            let max_response_bytes =
                crate::jd_fetch::provider_response_limit(url).unwrap_or(MAX_RESPONSE_BYTES);
            portals_verify::fetch_public_smartrecruiters_json(url, self.timeout, max_response_bytes)
                .await
        })
    }

    fn fetch_greenhouse_offices<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            portals_verify::fetch_public_json(url, Duration::from_secs(60), 64 * 1024 * 1024, false)
                .await
        })
    }

    fn fetch_greenhouse_detail<'a>(
        &'a self,
        url: &'a str,
        timeout: Option<Duration>,
        max_bytes: Option<usize>,
    ) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            let max_response_bytes = max_bytes
                .or_else(|| crate::jd_fetch::provider_response_limit(url))
                .unwrap_or(MAX_RESPONSE_BYTES);
            portals_verify::fetch_public_json(
                url,
                timeout.unwrap_or(self.timeout),
                max_response_bytes,
                true,
            )
            .await
        })
    }

    fn fetch_jobicy<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
        Box::pin(async move {
            let max_response_bytes =
                crate::jd_fetch::provider_response_limit(url).unwrap_or(MAX_RESPONSE_BYTES);
            portals_verify::fetch_public_jobicy_json(
                url,
                self.timeout,
                max_response_bytes,
                self.retry_transient,
            )
            .await
        })
    }

    fn fetch_text<'a>(&'a self, url: &'a str) -> TextFetchFuture<'a> {
        Box::pin(async move {
            let max_response_bytes =
                crate::jd_fetch::provider_response_limit(url).unwrap_or(MAX_RESPONSE_BYTES);
            portals_verify::fetch_public_html(url, Duration::from_secs(10), max_response_bytes)
                .await
        })
    }

    fn fetch_feed_text<'a>(&'a self, url: &'a str) -> TextFetchFuture<'a> {
        Box::pin(async move {
            let max_response_bytes =
                crate::jd_fetch::provider_response_limit(url).unwrap_or(MAX_RESPONSE_BYTES);
            if self.retry_transient {
                portals_verify::fetch_public_text_with_retry(url, self.timeout, max_response_bytes)
                    .await
            } else {
                portals_verify::fetch_public_text(url, self.timeout, max_response_bytes).await
            }
        })
    }

    fn fetch_with_metadata<'a>(&'a self, url: &'a str) -> JsonFetchMetadataFuture<'a> {
        Box::pin(async move {
            let max_response_bytes =
                crate::jd_fetch::provider_response_limit(url).unwrap_or(MAX_RESPONSE_BYTES);
            crate::portals_verify::fetch_public_json_with_metadata(
                url,
                Duration::from_secs(15),
                max_response_bytes,
            )
            .await
            .map(|response| JsonFetchResponse {
                value: response.value,
                status: response.status,
                content_type: response.content_type,
                age: response.age,
            })
        })
    }

    fn redirect<'a>(&'a self, url: &'a str) -> RedirectFetchFuture<'a> {
        Box::pin(
            async move { portals_verify::fetch_public_redirect_location(url, self.timeout).await },
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Feed {
    Arbeitnow,
    FourDayWeek,
    Greenhouse,
    Lever,
    Ashby,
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

impl Feed {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "arbeitnow" => Some(Self::Arbeitnow),
            "4dayweek" => Some(Self::FourDayWeek),
            "greenhouse" => Some(Self::Greenhouse),
            "lever" => Some(Self::Lever),
            "ashby" => Some(Self::Ashby),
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
            Self::Greenhouse => "greenhouse",
            Self::Lever => "lever",
            Self::Ashby => "ashby",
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

    fn fixed_endpoint(self) -> Option<&'static str> {
        match self {
            Self::Arbeitnow => Some("https://www.arbeitnow.com/api/job-board-api"),
            Self::FourDayWeek => Some("https://4dayweek.io/api/v2/jobs"),
            Self::Greenhouse => None,
            Self::Lever => None,
            Self::Ashby => None,
            Self::Himalayas => Some("https://himalayas.app/jobs/api?limit=20"),
            Self::Remotive => Some("https://remotive.com/api/remote-jobs"),
            Self::RemoteOk => Some("https://remoteok.com/api"),
            Self::CryptocurrencyJobs => Some(crate::cryptocurrencyjobs::FEED_URL),
            Self::LaraJobs => Some(crate::larajobs::FEED_URL),
            Self::NoDesk => Some(crate::nodesk::FEED_URL),
            Self::ZohoRecruit => None,
            Self::WorkingNomads => Some("https://www.workingnomads.com/api/exposed_jobs/"),
            Self::WeWorkRemotely => Some(WEWORKREMOTELY_URL),
            Self::Jobspresso => Some(JOBSPRESSO_DEFAULT_URL),
            Self::WpJobManager => None,
            Self::Jobicy => Some("https://jobicy.com/api/v2/remote-jobs?count=100"),
            Self::RemoteCom => Some(REMOTE_COM_API_URL),
            Self::Tencent => None,
            Self::SmartRecruiters => None,
            Self::BambooHr => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    title: String,
    url: String,
    company: String,
    location: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip)]
    experience_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    eligibility_text: Option<String>,
    #[serde(skip)]
    visa_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    posted_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    locations: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    external_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requisition_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    listing_identity: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    department: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    team: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    employment_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workplace_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_remote: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    salary: Option<Salary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trust_score: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trust_flags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trust_level: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    years: Option<experience_filter::YearsVerdict>,
    #[serde(skip)]
    title_missed: bool,
    #[serde(skip)]
    matched_title_keywords: Vec<String>,
}

impl Job {
    fn declared_field_value(&self, field: &str) -> Option<String> {
        match field {
            "title" => Some(self.title.clone()),
            "url" => Some(self.url.clone()),
            "company" => Some(self.company.clone()),
            "location" => Some(self.location.clone()),
            "description" => self.description.clone(),
            "eligibilityText" | "eligibility_text" => self.eligibility_text.clone(),
            "visaText" | "visa_text" => self.visa_text.clone(),
            "postedAt" | "posted_at" => self.posted_at.map(|value| value.to_string()),
            "country" => self.country.clone(),
            "externalId" | "external_id" => self.external_id.clone(),
            "requisitionId" | "requisition_id" => self.requisition_id.clone(),
            "language" => self.language.clone(),
            "department" => self.department.clone(),
            "team" => self.team.clone(),
            "employmentType" | "employment_type" => self.employment_type.map(str::to_owned),
            "workplaceType" | "workplace_type" => self.workplace_type.clone(),
            "trustScore" => self.trust_score.map(|value| value.to_string()),
            "trustLevel" => self.trust_level.map(str::to_owned),
            "note" => self.note.clone(),
            // salary is an object in the normalized job shape; the legacy
            // declared-field gate treats non-scalar values as absent.
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Salary {
    min: f64,
    max: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    currency: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    period: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    posted: Option<PostedSalary>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct PostedSalary {
    #[serde(skip_serializing_if = "Option::is_none")]
    min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<f64>,
}

#[derive(Debug, Default)]
struct FeedResult {
    jobs: Vec<Job>,
    truncated: bool,
    metadata: Option<FeedMetadata>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FeedMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    query_scope: Option<TencentQueryScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    partial: Option<PartialBoardRead>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TencentQueryScope {
    config: &'static str,
    queries: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PartialBoardRead {
    reason: &'static str,
    fetched: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardResult {
    company: String,
    provider: &'static str,
    found: usize,
    accepted: usize,
    filtered_seen: usize,
    filtered_blacklist: usize,
    filtered_duplicate_url: usize,
    filtered_employment_type: usize,
    filtered_posting_age: usize,
    filtered_salary: usize,
    filtered_workplace: usize,
    filtered_country_eligibility: usize,
    filtered_visa: usize,
    filtered_agency: usize,
    flagged_agency: usize,
    filtered_field: usize,
    passed_field_absent: usize,
    filtered_content: usize,
    filtered_title: usize,
    filtered_location: usize,
    filtered_tier: usize,
    filtered_cooldown: usize,
    filtered_experience: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unavailable_filter_fields: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cooldown_offers: Vec<CooldownOffer>,
    #[serde(skip)]
    history_offers: Vec<(Job, String)>,
    jobs: Vec<Job>,
    #[serde(skip_serializing_if = "is_false")]
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    query_scope: Option<TencentQueryScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    partial: Option<PartialBoardRead>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrustSummary {
    high: usize,
    medium: usize,
    low: usize,
    flags: BTreeMap<String, usize>,
}

#[derive(Clone, Debug)]
struct ReApplyWindow {
    company: String,
    last_apply_date: NaiveDate,
    same_role_days: i64,
    applied_to: Option<Vec<String>>,
    cross_role_bucket: Option<String>,
}

#[derive(Default)]
struct ReApplyFilter {
    windows: Vec<ReApplyWindow>,
    today: Option<NaiveDate>,
}

#[derive(Debug, Default)]
struct RequestFeedDedup {
    company_roles: RequestCompanyRoles,
    listing_keys: HashSet<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CooldownOffer {
    url: String,
    company: String,
    title: String,
    status: String,
    cooldown_until: String,
    #[serde(skip)]
    job: Job,
}

#[derive(Clone, Copy, Default)]
struct ScanFilters<'a> {
    location: Option<&'a location_filter::LocationFilter>,
    posting_age: Option<&'a PostingAgeFilter>,
    salary: Option<&'a SalaryFilter>,
    workplace: Option<&'a WorkplaceFilter>,
    employment_type: Option<&'a EmploymentTypeFilter>,
    staffing_agency: Option<&'a StaffingAgencyFilter>,
    content: Option<&'a ContentFilter>,
    country_eligibility: Option<&'a CountryEligibilityFilter>,
    visa: Option<&'a visa_filter::VisaFilter>,
    trust: Option<&'a trust_filter::TrustFilter>,
    cooldown: Option<&'a ReApplyFilter>,
    skip_tiers: Option<&'a [String]>,
    experience: Option<&'a experience_filter::ExperienceFilter>,
}

struct BoardFilterContext<'a> {
    title_filter: &'a TitleFilter,
    declared_fields: &'a [String],
    field_filters: &'a HashMap<String, TitleFilter>,
    seen_urls: Option<&'a mut HashSet<String>>,
    suppression: &'a ExploreDedup,
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    post_impl(state, request, false).await
}

pub(crate) async fn post_for_run(
    State(state): State<AppState>,
    request: Request<Body>,
) -> Response {
    post_impl(state, request, true).await
}

async fn post_impl(
    state: AppState,
    request: Request<Body>,
    include_history_offers: bool,
) -> Response {
    let bytes = match to_bytes(request.into_body(), MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, "bad json"),
    };
    let body = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(body)) => Value::Object(body),
        _ => return error(StatusCode::BAD_REQUEST, "bad json"),
    };
    let selected = match selected_providers(&body) {
        Ok(selected) => selected,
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
    let portals = workplace_policy::portals_path(data_root, state.portals_override.as_deref());
    let bytes = match std::fs::read(&portals) {
        Ok(bytes) => bytes,
        Err(problem) if problem.kind() == std::io::ErrorKind::NotFound => {
            return error(
                StatusCode::BAD_REQUEST,
                "portals.yml not found. Run onboarding first.",
            );
        }
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read portals.yml",
            );
        }
    };
    let source = crate::storage::decode_utf8_lossy(&bytes);
    let config = match profile::parse_yaml(&source) {
        Ok(config) => config,
        Err(problem) => {
            return error(
                StatusCode::BAD_REQUEST,
                &format!("failed to parse portals.yml: {problem}"),
            );
        }
    };
    let Some(config) = config.as_mapping() else {
        return error(
            StatusCode::BAD_REQUEST,
            "portals.yml must contain a YAML mapping",
        );
    };
    if let Err(message) = validate_feed_title_filters(config) {
        return error(StatusCode::BAD_REQUEST, &message);
    }
    let field_filters = match parse_declared_field_filters(config) {
        Ok(filters) => filters,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let global_skip_tiers =
        parse_global_skip_tiers(config.get(YamlValue::String("skip_tiers".to_owned())));
    if let Err(message) = validate_feed_skip_tiers(config, &global_skip_tiers) {
        return error(StatusCode::BAD_REQUEST, &message);
    }
    let employment_filter = match parse_employment_type_filter(
        config.get(YamlValue::String("employment_type_filter".to_owned())),
    ) {
        Ok(filter) => filter,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let salary_filter =
        parse_salary_filter(config.get(YamlValue::String("salary_filter".to_owned())));
    let workplace_filter =
        parse_workplace_filter(config.get(YamlValue::String("workplace_filter".to_owned())));
    let location_config = config.get(YamlValue::String("location_filter".to_owned()));
    let location_workplace_policy = if location_config.is_some() {
        match workplace_policy::load(data_root, Some(&portals)) {
            Ok(policy) => policy,
            Err(message) => return error(StatusCode::BAD_REQUEST, &message),
        }
    } else {
        None
    };
    let location_filter =
        match location_filter::LocationFilter::parse(location_config, location_workplace_policy) {
            Ok(filter) => filter,
            Err(message) => return error(StatusCode::BAD_REQUEST, &message),
        };
    let staffing_agency_filter = match parse_staffing_agency_filter(
        config.get(YamlValue::String("staffing_agency_filter".to_owned())),
    ) {
        Ok(filter) => filter,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let content_filter =
        match parse_content_filter(config.get(YamlValue::String("content_filter".to_owned()))) {
            Ok(filter) => filter,
            Err(message) => return error(StatusCode::BAD_REQUEST, &message),
        };
    let global_title_filter = config.get(YamlValue::String("title_filter".to_owned()));
    let country_eligibility_filter = parse_country_eligibility_filter(
        config.get(YamlValue::String("country_eligibility_filter".to_owned())),
        &load_candidate_country(data_root, state.profile_override.as_deref()),
    );
    let visa_filter =
        visa_filter::VisaFilter::parse(config.get(YamlValue::String("visa_filter".to_owned())));
    let trust_filter =
        trust_filter::TrustFilter::parse(config.get(YamlValue::String("trust_filter".to_owned())));
    let cooldown_filter = load_reapply_filter(
        data_root,
        state.profile_override.as_deref(),
        Local::now().date_naive(),
    );
    let experience_block = config.get(YamlValue::String("experience_filter".to_owned()));
    let profile_years = experience_filter::needs_profile_years(experience_block).then(|| {
        experience_filter::read_candidate_years(&profile::profile_path(
            data_root,
            state.profile_override.as_deref(),
        ))
    });
    let (experience_filter, experience_warning) =
        experience_filter::resolve_filter(experience_block, profile_years.flatten());
    let posting_age_filter = posting_age_filter(
        config.get(YamlValue::String("max_posting_age_days".to_owned())),
        Utc::now().timestamp_millis(),
    );
    let filters = ScanFilters {
        location: location_filter.as_ref(),
        posting_age: posting_age_filter.as_ref(),
        salary: salary_filter.filter.as_ref(),
        workplace: workplace_filter.as_ref(),
        employment_type: employment_filter.as_ref(),
        staffing_agency: staffing_agency_filter.as_ref(),
        content: content_filter.as_ref(),
        country_eligibility: country_eligibility_filter.as_ref(),
        visa: visa_filter.as_ref(),
        trust: Some(&trust_filter),
        cooldown: Some(&cooldown_filter),
        skip_tiers: None,
        experience: experience_filter.as_ref(),
    };
    let boards = config
        .get(YamlValue::String("job_boards".to_owned()))
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten();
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
        config.get(YamlValue::String("company_aliases".to_owned())),
    ) {
        Ok(suppression) => suppression,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    };
    let mut request_dedup = RequestFeedDedup::default();
    let timeout = http_timeout();
    let jd_fetcher: Arc<dyn JsonFetcher> = Arc::new(ProductionJsonFetcher {
        timeout: Duration::from_secs(15),
        retry_transient: true,
    });
    let jd_ashby_cache: AshbyBoardCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let mut results = Vec::new();
    let mut seen_feed_urls = HashSet::new();
    let mut errors = Vec::new();
    let mut attempted = 0usize;
    for raw_entry in boards {
        if disabled(raw_entry) {
            continue;
        }
        let Some(name) = entry_name(raw_entry) else {
            continue;
        };
        let Some(feed) = entry_feed(raw_entry) else {
            continue;
        };
        if selected
            .as_ref()
            .is_some_and(|providers| !providers.contains(&feed))
        {
            continue;
        }
        attempted += 1;
        let entry_skip_tiers = match parse_entry_skip_tiers(raw_entry, &global_skip_tiers) {
            Ok(tiers) => tiers,
            Err(message) => return error(StatusCode::BAD_REQUEST, &message),
        };
        let board_filters = ScanFilters {
            skip_tiers: Some(&entry_skip_tiers),
            ..filters
        };
        let declared_fields = normalize_filter_on(raw_entry);
        let title_filter = if declared_fields.iter().any(|field| field == "title") {
            resolve_entry_title_filter(raw_entry, global_title_filter)
        } else {
            parse_title_filter(None)
        };
        let entry = serde_json::to_value(raw_entry).unwrap_or(Value::Null);
        let fetch_json = ProductionJsonFetcher {
            timeout: if feed == Feed::WpJobManager {
                Duration::from_secs(20)
            } else {
                timeout
            },
            retry_transient: matches!(
                feed,
                Feed::Himalayas | Feed::ZohoRecruit | Feed::WpJobManager | Feed::Jobicy
            ),
        };
        let title_wanted = declared_fields
            .iter()
            .any(|field| field == "title")
            .then_some(&title_filter);
        match fetch_feed_with_title_filter(feed, &entry, &fetch_json, title_wanted).await {
            Ok(found) => {
                let result = filtered_board_result_with_request_roles(
                    name,
                    feed,
                    found,
                    &board_filters,
                    BoardFilterContext {
                        title_filter: &title_filter,
                        declared_fields: &declared_fields,
                        field_filters: &field_filters,
                        seen_urls: Some(&mut seen_feed_urls),
                        suppression: &suppression,
                    },
                    Some(&mut request_dedup),
                );
                results.push(result);
            }
            Err(message) => errors.push(json!({
                "company": name,
                "provider": feed.id(),
                "error": message,
            })),
        }
    }
    if let Some(filter) = filters.experience {
        apply_full_experience_all(
            &mut results,
            *filter,
            Arc::clone(&jd_fetcher),
            Arc::clone(&jd_ashby_cache),
        )
        .await;
    }
    let status = if attempted > 0 && errors.len() == attempted {
        StatusCode::BAD_GATEWAY
    } else if !errors.is_empty() {
        StatusCode::MULTI_STATUS
    } else {
        StatusCode::OK
    };
    let trust_summary = trust_filter
        .summary_enabled()
        .then(|| summarize_trust(&results))
        .flatten();
    let cross_listings = cross_listings_for_results(
        &results,
        suppression.fingerprint_history(),
        Utc::now().timestamp_millis(),
    );
    let mut warnings = salary_filter.warnings;
    if let Some(warning) = experience_warning {
        warnings.push(format!("Warning: {warning}"));
    }
    let mut response = json!({
        "version": "careerops.scan.feeds@1",
        "persisted": false,
        "results": results,
        "errors": errors,
        "warnings": warnings,
    });
    if include_history_offers {
        response["historyOffers"] = Value::Array(run_history_offers(&results));
    }
    if let Some(summary) = trust_summary {
        response["trustSummary"] = json!(summary);
    }
    response = add_cross_listings(response, cross_listings);
    (status, axum::Json(response)).into_response()
}

fn run_history_offers(results: &[BoardResult]) -> Vec<Value> {
    results
        .iter()
        .flat_map(|board| {
            let rejected = board
                .history_offers
                .iter()
                .filter_map(|(job, status)| history_offer_value(job, board.provider, status));
            let cooldown = board
                .cooldown_offers
                .iter()
                .filter_map(|offer| history_offer_value(&offer.job, board.provider, &offer.status));
            rejected.chain(cooldown)
        })
        .collect()
}

fn history_offer_value(job: &Job, source: &str, status: &str) -> Option<Value> {
    let mut row = serde_json::to_value(job).ok()?;
    let object = row.as_object_mut()?;
    object.insert("source".to_owned(), Value::String(source.to_owned()));
    object.insert("status".to_owned(), Value::String(status.to_owned()));
    if let Some(date) = job
        .posted_at
        .and_then(chrono::DateTime::<Utc>::from_timestamp_millis)
    {
        object.insert(
            "postedAt".to_owned(),
            Value::String(date.format("%Y-%m-%d").to_string()),
        );
    }
    Some(row)
}

fn cross_listings_for_results(
    results: &[BoardResult],
    history: &[FingerprintHistoryRow],
    now_ms: i64,
) -> Vec<CrossListingMatch> {
    fingerprint_core::find_cross_listings(
        results.iter().flat_map(|result| {
            result.jobs.iter().filter_map(|job| {
                job.description
                    .as_deref()
                    .map(|description| CrossListingCandidate {
                        url: &job.url,
                        company: &job.company,
                        title: &job.title,
                        description,
                    })
            })
        }),
        history,
        now_ms,
    )
}

fn add_cross_listings(mut response: Value, matches: Vec<CrossListingMatch>) -> Value {
    if !matches.is_empty() {
        response["crossListings"] = json!(matches);
    }
    response
}

fn selected_providers(body: &Value) -> Result<Option<HashSet<Feed>>, String> {
    let Some(raw) = body.get("providers") else {
        return Ok(None);
    };
    let Some(values) = raw.as_array() else {
        return Err("providers must be an array of supported feed IDs".to_owned());
    };
    let mut selected = HashSet::new();
    for value in values {
        let Some(value) = value.as_str() else {
            return Err("providers must be an array of supported feed IDs".to_owned());
        };
        let Some(feed) = Feed::parse(value) else {
            return Err(format!("unsupported feed provider: {value}"));
        };
        selected.insert(feed);
    }
    Ok(Some(selected))
}

fn disabled(entry: &YamlValue) -> bool {
    entry
        .as_mapping()
        .and_then(|values| values.get(YamlValue::String("enabled".to_owned())))
        .is_some_and(|value| matches!(value, YamlValue::Bool(false)))
}

fn entry_name(entry: &YamlValue) -> Option<String> {
    let name = entry
        .as_mapping()?
        .get(YamlValue::String("name".to_owned()))?
        .as_str()?;
    (!name.trim().is_empty()).then(|| name.to_owned())
}

fn validate_feed_title_filters(config: &serde_yaml_ng::Mapping) -> Result<(), String> {
    let boards = config
        .get(YamlValue::String("job_boards".to_owned()))
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten();
    for board in boards {
        if disabled(board) {
            continue;
        }
        let Some(fields) = board.as_mapping() else {
            continue;
        };
        let Some(title_filter) = fields.get(YamlValue::String("title_filter".to_owned())) else {
            continue;
        };
        let name = entry_name(board).unwrap_or_else(|| "job board".to_owned());
        let Some(title_filter) = title_filter.as_mapping() else {
            return Err(format!(
                "{name}: title_filter must be an object with positive and/or negative keyword lists"
            ));
        };
        for key in title_filter.keys() {
            let key = key.as_str().unwrap_or("[non-string key]");
            if key != "positive" && key != "negative" && key != "seniority_boost" {
                return Err(format!(
                    "{name}: title_filter.{key} is not a recognized key - expected one of positive, negative, seniority_boost"
                ));
            }
        }
    }
    Ok(())
}

const SENIORITY_TIERS: &[&str] = &["intern", "entry", "mid", "senior"];

fn parse_global_skip_tiers(value: Option<&YamlValue>) -> Vec<String> {
    value
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(YamlValue::as_str)
        .map(str::to_lowercase)
        .collect()
}

fn parse_entry_skip_tiers(entry: &YamlValue, global: &[String]) -> Result<Vec<String>, String> {
    let Some(fields) = entry.as_mapping() else {
        return Ok(global.to_vec());
    };
    let Some(value) = fields.get(YamlValue::String("skip_tiers".to_owned())) else {
        return Ok(global.to_vec());
    };
    let name = entry_name(entry).unwrap_or_else(|| "job board".to_owned());
    let invalid = || {
        format!(
            "{name}: skip_tiers must be a list of {}, or [] to turn the tier filter off",
            SENIORITY_TIERS.join(", ")
        )
    };
    let Some(values) = value.as_sequence() else {
        return Err(invalid());
    };
    let mut tiers = Vec::with_capacity(values.len());
    for raw in values {
        let Some(tier) = raw.as_str().map(str::to_lowercase) else {
            return Err(invalid());
        };
        if !SENIORITY_TIERS.contains(&tier.as_str()) {
            return Err(invalid());
        }
        tiers.push(tier);
    }
    Ok(tiers)
}

fn validate_feed_skip_tiers(
    config: &serde_yaml_ng::Mapping,
    global: &[String],
) -> Result<(), String> {
    let boards = config
        .get(YamlValue::String("job_boards".to_owned()))
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten();
    for board in boards {
        if disabled(board) {
            continue;
        }
        parse_entry_skip_tiers(board, global)?;
    }
    Ok(())
}

fn parse_declared_field_filters(
    config: &serde_yaml_ng::Mapping,
) -> Result<HashMap<String, TitleFilter>, String> {
    let raw_filters = config.get(YamlValue::String("field_filters".to_owned()));
    let mut filters = HashMap::new();
    if let Some(raw_filters) = raw_filters {
        let Some(blocks) = raw_filters.as_mapping() else {
            return Err("field_filters must be an object keyed by field name".to_owned());
        };
        for (raw_name, raw_block) in blocks {
            let name = yaml_property_key(raw_name);
            if name == "title" {
                return Err("field_filters.title is never read - filter_on \"title\" uses the top-level title_filter. Move these keywords there.".to_owned());
            }
            let Some(block) = raw_block.as_mapping() else {
                return Err(format!(
                    "field_filters.{name} must be an object with positive and/or negative lists"
                ));
            };
            for raw_key in block.keys() {
                let key = yaml_property_key(raw_key);
                if key != "positive" && key != "negative" {
                    return Err(format!(
                        "field_filters.{name}.{key} is not a recognized key - expected one of positive, negative"
                    ));
                }
            }
            let mut keyword_count = 0usize;
            for key in ["positive", "negative"] {
                let Some(values) = block.get(YamlValue::String(key.to_owned())) else {
                    continue;
                };
                if matches!(values, YamlValue::Null) {
                    continue;
                }
                let Some(values) = values.as_sequence() else {
                    return Err(format!(
                        "field_filters.{name}.{key} must be a list of strings - a bare string is ignored"
                    ));
                };
                if values
                    .iter()
                    .any(|value| value.as_str().is_none_or(|value| value.trim().is_empty()))
                {
                    return Err(format!(
                        "field_filters.{name}.{key} entries must be non-empty strings"
                    ));
                }
                keyword_count += values.len();
            }
            if keyword_count == 0 {
                return Err(format!(
                    "field_filters.{name} has no usable keyword in positive or negative - it would match every posting"
                ));
            }
            filters.insert(
                name,
                parse_title_filter_lists(
                    block.get(YamlValue::String("positive".to_owned())),
                    block.get(YamlValue::String("negative".to_owned())),
                ),
            );
        }
    }

    let boards = config
        .get(YamlValue::String("job_boards".to_owned()))
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten();
    for board in boards {
        if disabled(board) {
            continue;
        }
        let Some(fields) = board.as_mapping() else {
            continue;
        };
        let Some(raw_filter_on) = fields.get(YamlValue::String("filter_on".to_owned())) else {
            continue;
        };
        let name = entry_name(board).unwrap_or_else(|| "job board".to_owned());
        let declared = match raw_filter_on {
            YamlValue::String(value) if !value.trim().is_empty() => Some(vec![value.trim()]),
            YamlValue::Sequence(values) if values.is_empty() => {
                return Err(format!(
                    "{name}: filter_on must not be an empty list - omit the key to gate on title"
                ));
            }
            YamlValue::Sequence(values) => values
                .iter()
                .map(YamlValue::as_str)
                .collect::<Option<Vec<_>>>(),
            _ => None,
        };
        let Some(declared) = declared else {
            return Err(format!(
                "{name}: filter_on must be a non-empty string or a list of them"
            ));
        };
        if declared.iter().any(|field| field.trim().is_empty()) {
            return Err(format!(
                "{name}: filter_on must be a non-empty string or a list of them"
            ));
        }
        let mut seen = HashSet::new();
        for field in declared.into_iter().map(str::trim) {
            if !seen.insert(field) {
                continue;
            }
            if field != "title" && !filters.contains_key(field) {
                return Err(format!(
                    "{name}: filter_on \"{field}\" has no field_filters.{field} block in portals.yml"
                ));
            }
        }
    }
    Ok(filters)
}

fn normalize_filter_on(entry: &YamlValue) -> Vec<String> {
    let fields = entry
        .as_mapping()
        .and_then(|entry| entry.get(YamlValue::String("filter_on".to_owned())))
        .map(|value| match value {
            YamlValue::String(value) => vec![value.as_str()],
            YamlValue::Sequence(values) => values.iter().filter_map(YamlValue::as_str).collect(),
            _ => Vec::new(),
        });
    let Some(fields) = fields else {
        return vec!["title".to_owned()];
    };
    let mut seen = HashSet::new();
    fields
        .into_iter()
        .map(str::trim)
        .filter(|field| seen.insert(*field))
        .map(str::to_owned)
        .collect()
}

fn entry_feed(entry: &YamlValue) -> Option<Feed> {
    let values = entry.as_mapping()?;
    let provider = values.get(YamlValue::String("provider".to_owned()));
    if provider.is_some_and(yaml_truthy) {
        return provider.and_then(YamlValue::as_str).and_then(Feed::parse);
    }
    let json_entry = serde_json::to_value(entry).ok()?;
    if bamboohr_resolve_origin(&json_entry).is_some() {
        return Some(Feed::BambooHr);
    }
    let explicit_api = values
        .get(YamlValue::String("api".to_owned()))
        .and_then(YamlValue::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let ashby_embed = json_entry.pointer("/ashby/embed").is_some_and(js_truthy);
    if ashby_embed && ashby_resolve_embed_slug(&json_entry).is_some() {
        return Some(Feed::Ashby);
    }
    if explicit_api.is_some_and(ashby_api_url_is_allowed) {
        return Some(Feed::Ashby);
    }
    if explicit_api.is_none()
        && values
            .get(YamlValue::String("careers_url".to_owned()))
            .and_then(YamlValue::as_str)
            .is_some_and(|url| ashby_api_url_from_careers_url(url).is_some())
    {
        return Some(Feed::Ashby);
    }
    if explicit_api.is_some_and(lever_api_url_is_allowed) {
        return Some(Feed::Lever);
    }
    if explicit_api.is_none()
        && values
            .get(YamlValue::String("careers_url".to_owned()))
            .and_then(YamlValue::as_str)
            .is_some_and(|url| lever_api_url_from_careers_url(url).is_some())
    {
        return Some(Feed::Lever);
    }
    for key in ["api", "careers_url"] {
        let Some(value) = values
            .get(YamlValue::String(key.to_owned()))
            .and_then(YamlValue::as_str)
        else {
            continue;
        };
        let Ok(url) = Url::parse(value) else {
            continue;
        };
        if (key == "api" && greenhouse_api_url_is_allowed(value))
            || (key == "careers_url" && greenhouse_api_url_from_careers_url(value).is_some())
        {
            return Some(Feed::Greenhouse);
        }
        if url.scheme() == "https" && url.host_str() == Some("4dayweek.io") {
            return Some(Feed::FourDayWeek);
        }
        if url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(crate::zoho_recruit::supports_host)
        {
            return Some(Feed::ZohoRecruit);
        }
        if url.scheme() == "https" && url.host_str() == Some("apply.remote.com") {
            return Some(Feed::RemoteCom);
        }
        if smartrecruiters_slug_from_url(value).is_some() {
            return Some(Feed::SmartRecruiters);
        }
        if key == "careers_url"
            && url.scheme() == "https"
            && url.host_str().is_some_and(|host| {
                host.strip_suffix('.')
                    .unwrap_or(host)
                    .eq_ignore_ascii_case(TENCENT_API_HOST)
            })
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none_or(|port| port == 443)
        {
            return Some(Feed::Tencent);
        }
    }
    None
}

fn lever_api_url_is_allowed(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(url.host_str(), Some("api.lever.co" | "api.eu.lever.co"))
}

fn ashby_api_url_is_allowed(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.host_str() == Some("api.ashbyhq.com")
}

fn ashby_board_slug_from_careers_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str() != Some("jobs.ashbyhq.com") {
        return None;
    }
    url.path_segments()?
        .find(|segment| !segment.is_empty())
        .map(str::to_owned)
}

fn ashby_api_url_from_careers_url(raw: &str) -> Option<String> {
    let slug = ashby_board_slug_from_careers_url(raw)?;
    Some(format!(
        "https://api.ashbyhq.com/posting-api/job-board/{slug}?includeCompensation=true"
    ))
}

fn ashby_resolve_embed_slug(entry: &Value) -> Option<String> {
    entry
        .pointer("/ashby/board")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|slug| !slug.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            entry
                .get("careers_url")
                .and_then(Value::as_str)
                .and_then(ashby_board_slug_from_careers_url)
        })
}

fn ashby_resolve_api_url(entry: &Value) -> Result<String, String> {
    let api = entry
        .get("api")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(api) = api {
        ashby_validate_api_url(api)?;
        return Ok(api.to_owned());
    }
    entry
        .get("careers_url")
        .and_then(Value::as_str)
        .and_then(ashby_api_url_from_careers_url)
        .ok_or_else(|| {
            format!(
                "ashby: cannot derive API URL for {}",
                entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("(unnamed)")
            )
        })
}

fn ashby_validate_api_url(raw: &str) -> Result<(), String> {
    let url = Url::parse(raw.trim()).map_err(|_| format!("ashby: invalid URL: {raw}"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(format!(
            "ashby: URL must use HTTPS on default port without credentials: {raw}"
        ));
    }
    if url.host_str() != Some("api.ashbyhq.com") {
        return Err(format!(
            "ashby: untrusted hostname \"{}\" — must be one of: api.ashbyhq.com",
            url.host_str().unwrap_or_default()
        ));
    }
    Ok(())
}

fn ashby_api_board_slug(api_url: &str) -> Option<String> {
    let url = Url::parse(api_url).ok()?;
    let path = url.path();
    let slug = path.strip_prefix("/posting-api/job-board/")?;
    let slug = slug.strip_suffix('/').unwrap_or(slug);
    (!slug.is_empty() && !slug.contains('/')).then(|| slug.to_owned())
}

fn lever_api_url_from_careers_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let api_host = match url.host_str()? {
        "jobs.lever.co" => "api.lever.co",
        "jobs.eu.lever.co" => "api.eu.lever.co",
        _ => return None,
    };
    let slug = url.path().split('/').find(|segment| !segment.is_empty())?;
    if slug == "." || slug == ".." || slug.contains(['/', '\\']) {
        return None;
    }
    Some(format!("https://{api_host}/v0/postings/{slug}"))
}

fn lever_resolve_api_url(entry: &Value) -> Result<String, String> {
    let api = entry
        .get("api")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(api) = api {
        if lever_api_url_is_allowed(api) {
            return Ok(api.to_owned());
        }
        return Err(format!(
            "lever: URL must use HTTPS on api.lever.co or api.eu.lever.co, with default port and no credentials: {api}"
        ));
    }
    let careers_url = entry
        .get("careers_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    careers_url
        .and_then(lever_api_url_from_careers_url)
        .ok_or_else(|| {
            format!(
                "lever: cannot derive API URL for {}",
                entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("(unnamed)")
            )
        })
}

fn greenhouse_api_url_is_allowed(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    matches!(url.scheme(), "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(
            url.host_str(),
            Some(
                "boards-api.greenhouse.io"
                    | "boards.greenhouse.io"
                    | "boards.eu.greenhouse.io"
                    | "job-boards.greenhouse.io"
                    | "job-boards.eu.greenhouse.io"
            )
        )
}

fn greenhouse_api_url_from_careers_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?;
    let is_job_boards_host = matches!(
        host,
        "job-boards.greenhouse.io" | "job-boards.eu.greenhouse.io"
    );
    let is_legacy_board_host = matches!(host, "boards.greenhouse.io" | "boards.eu.greenhouse.io");
    if (!is_job_boards_host && !is_legacy_board_host)
        || (is_job_boards_host && !matches!(url.scheme(), "http" | "https"))
        || (is_legacy_board_host && url.scheme() != "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let path_slug = url
        .path()
        .split('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or_default()
        .to_owned();
    let slug = if path_slug.is_empty() || path_slug.eq_ignore_ascii_case("embed") {
        url.query_pairs()
            .find(|(key, _)| key == "for")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default()
    } else {
        path_slug
    };
    if slug.is_empty()
        || slug.eq_ignore_ascii_case("embed")
        || slug == "."
        || slug.contains("..")
        || !slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return None;
    }
    Some(format!(
        "https://boards-api.greenhouse.io/v1/boards/{slug}/jobs"
    ))
}

fn greenhouse_resolve_api_url(entry: &Value) -> Result<String, String> {
    let api = entry
        .get("api")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(api) = api {
        if greenhouse_api_url_is_allowed(api) {
            return Ok(api.to_owned());
        }
        return Err(format!(
            "greenhouse: URL must use HTTPS on an allowed Greenhouse host and default port: {api}"
        ));
    }
    let careers_url = entry
        .get("careers_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    careers_url
        .and_then(greenhouse_api_url_from_careers_url)
        .ok_or_else(|| {
            format!(
                "greenhouse: cannot derive API URL for {}",
                entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("(unnamed)")
            )
        })
}

fn greenhouse_url_with_content(raw: &str, content: Option<&str>) -> Result<String, String> {
    let mut url = Url::parse(raw).map_err(|error| error.to_string())?;
    let mut pairs = url
        .query_pairs()
        .filter(|(key, _)| key != "content")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    if let Some(content) = content {
        pairs.push(("content".to_owned(), content.to_owned()));
    }
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(pairs);
    }
    Ok(url.into())
}

pub(crate) enum ScheduledPortalConfigError {
    Invalid(String),
    Unsupported(String),
}

/// Load a portal configuration that the native scheduled scanner can process
/// without silently omitting any enabled target. The scheduled endpoint only
/// reuses the feed scanner, so employer ATS entries and providers outside its
/// Feed enum must remain unclaimed until their adapters are native too.
pub(crate) fn load_scheduled_portal_config(
    state: &AppState,
) -> Result<YamlValue, ScheduledPortalConfigError> {
    let Some(data_root) = state.data_root.as_deref() else {
        return Err(ScheduledPortalConfigError::Invalid(
            state
                .data_root_refusal
                .clone()
                .unwrap_or_else(|| "data root refused".to_owned()),
        ));
    };
    let path = workplace_policy::portals_path(data_root, state.portals_override.as_deref());
    let bytes = fs::read(&path).map_err(|error| {
        let message = if error.kind() == std::io::ErrorKind::NotFound {
            "portals.yml not found. Run onboarding first.".to_owned()
        } else {
            "could not read portals.yml".to_owned()
        };
        ScheduledPortalConfigError::Invalid(message)
    })?;
    let source = crate::storage::decode_utf8_lossy(&bytes);
    let config = serde_yaml_ng::from_str::<YamlValue>(&source).map_err(|error| {
        ScheduledPortalConfigError::Invalid(format!("failed to parse portals.yml: {error}"))
    })?;
    let Some(mapping) = config.as_mapping() else {
        return Err(ScheduledPortalConfigError::Invalid(
            "portals.yml must contain a YAML mapping".to_owned(),
        ));
    };

    if let Some(tracked) = mapping.get(YamlValue::String("tracked_companies".to_owned())) {
        if !matches!(tracked, YamlValue::Null | YamlValue::Sequence(_)) {
            return Err(ScheduledPortalConfigError::Unsupported(
                "Scheduled scans do not yet support active tracked_companies targets.".to_owned(),
            ));
        }
        if let Some(companies) = tracked.as_sequence()
            && companies.iter().any(|entry| !disabled(entry))
        {
            return Err(ScheduledPortalConfigError::Unsupported(
                "Scheduled scans do not yet support active tracked_companies targets.".to_owned(),
            ));
        }
    }

    if let Some(boards) = mapping.get(YamlValue::String("job_boards".to_owned())) {
        if !matches!(boards, YamlValue::Null | YamlValue::Sequence(_)) {
            return Err(ScheduledPortalConfigError::Unsupported(
                "Scheduled scans require job_boards to be a list of supported feeds.".to_owned(),
            ));
        }
        if let Some(boards) = boards.as_sequence() {
            for entry in boards.iter().filter(|entry| !disabled(entry)) {
                let name = entry_name(entry).unwrap_or_else(|| "unnamed target".to_owned());
                if entry.as_mapping().is_none()
                    || entry_name(entry).is_none()
                    || entry_feed(entry).is_none()
                {
                    return Err(ScheduledPortalConfigError::Unsupported(format!(
                        "Scheduled scans do not yet support active job_boards target {name}."
                    )));
                }
            }
        }
    }

    Ok(config)
}

const EMPLOYMENT_TYPES: [&str; 5] = [
    "internship",
    "temporary",
    "contract",
    "part_time",
    "full_time",
];

#[derive(Debug)]
struct EmploymentTypeFilter {
    allowed: HashSet<&'static str>,
    include_unknown: bool,
}

struct PostingAgeFilter {
    cutoff_ms: f64,
}

enum SalaryFilter {
    Flat {
        min: f64,
        max: f64,
        currency: String,
    },
    ByCurrency(Vec<(String, f64)>),
}

struct ParsedSalaryFilter {
    filter: Option<SalaryFilter>,
    warnings: Vec<String>,
}

fn posting_age_filter(value: Option<&YamlValue>, now_ms: i64) -> Option<PostingAgeFilter> {
    let days = value.and_then(js_number)?;
    if !days.is_finite() || days <= 0.0 || days.fract() != 0.0 {
        return None;
    }
    Some(PostingAgeFilter {
        cutoff_ms: now_ms as f64 - days * 86_400_000.0,
    })
}

fn js_number(value: &YamlValue) -> Option<f64> {
    match value {
        YamlValue::Null => Some(0.0),
        YamlValue::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        YamlValue::Number(value) => value.as_f64(),
        YamlValue::String(value) => {
            let value = value.trim();
            if value.is_empty() {
                Some(0.0)
            } else {
                value.parse().ok()
            }
        }
        YamlValue::Sequence(values) if values.is_empty() => Some(0.0),
        YamlValue::Sequence(values) if values.len() == 1 => js_number(&values[0]),
        _ => None,
    }
}

impl PostingAgeFilter {
    fn keeps(&self, posted_at: Option<i64>) -> bool {
        posted_at.is_none_or(|posted_at| posted_at as f64 >= self.cutoff_ms)
    }
}

impl SalaryFilter {
    fn keeps(&self, salary: Option<&Salary>) -> bool {
        let Some(salary) = salary else {
            return true;
        };
        match self {
            Self::ByCurrency(floors) => {
                let currency = salary
                    .currency
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_uppercase();
                if currency.is_empty() {
                    return true;
                }
                let Some((_, floor)) = floors.iter().find(|(key, _)| key == &currency) else {
                    return true;
                };
                salary.max >= *floor
            }
            Self::Flat { min, max, currency } => {
                let job_currency = salary
                    .currency
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_uppercase();
                if !currency.is_empty() && !job_currency.is_empty() && currency != &job_currency {
                    return false;
                }
                !((*min > 0.0 && salary.max < *min) || (*max > 0.0 && salary.min > *max))
            }
        }
    }
}

pub(crate) fn zoho_salary(min: f64, max: f64, currency: Option<String>) -> Salary {
    Salary {
        min,
        max,
        currency,
        period: None,
        posted: None,
    }
}

fn parse_salary_filter(value: Option<&YamlValue>) -> ParsedSalaryFilter {
    let mut parsed = ParsedSalaryFilter {
        filter: None,
        warnings: Vec::new(),
    };
    let Some(value) = value.filter(|value| yaml_truthy(value)) else {
        return parsed;
    };
    let Some(config) = value.as_mapping() else {
        return parsed;
    };

    let currency_floors = config.get(YamlValue::String("min_by_currency".to_owned()));
    if let Some(currency_floors) = currency_floors.filter(|value| !matches!(value, YamlValue::Null))
    {
        let Some(floors) = currency_floors.as_mapping() else {
            parsed.warnings.push(
                "Warning: salary_filter.min_by_currency must be a map of currency -> floor, ignored"
                    .to_owned(),
            );
            return parse_flat_salary_filter(config, parsed);
        };

        let mut normalized_floors: Vec<(String, f64)> = Vec::new();
        for (raw_currency, value) in floors {
            let raw_currency = yaml_property_key(raw_currency);
            let currency = raw_currency.trim().to_uppercase();
            let floor = salary_js_number(value);
            if matches!(value, YamlValue::Null)
                || matches!(value, YamlValue::String(value) if value.trim().is_empty())
                || !floor.is_some_and(|floor| floor.is_finite() && floor >= 0.0)
            {
                parsed.warnings.push(format!(
                    "Warning: salary_filter.min_by_currency.{} must be a non-negative number, entry ignored",
                    raw_currency
                ));
                continue;
            }
            let floor = floor.unwrap_or_default();
            if let Some((_, existing)) = normalized_floors
                .iter_mut()
                .find(|(key, _)| key == &currency)
            {
                *existing = floor;
            } else {
                normalized_floors.push((currency, floor));
            }
        }
        if !normalized_floors.is_empty() {
            parsed.filter = Some(SalaryFilter::ByCurrency(normalized_floors));
        }
        return parsed;
    }

    parse_flat_salary_filter(config, parsed)
}

fn parse_flat_salary_filter(
    config: &serde_yaml_ng::Mapping,
    mut parsed: ParsedSalaryFilter,
) -> ParsedSalaryFilter {
    let min = config
        .get(YamlValue::String("min".to_owned()))
        .filter(|value| !matches!(value, YamlValue::Null))
        .map(salary_js_number)
        .unwrap_or(Some(0.0));
    let max = config
        .get(YamlValue::String("max".to_owned()))
        .filter(|value| !matches!(value, YamlValue::Null))
        .map(salary_js_number)
        .unwrap_or(Some(0.0));
    let (Some(min), Some(max)) = (min, max) else {
        parsed.warnings.push(
            "Warning: salary_filter.min/max must be non-negative numbers — salary filter disabled"
                .to_owned(),
        );
        return parsed;
    };
    if !min.is_finite() || !max.is_finite() || min < 0.0 || max < 0.0 {
        parsed.warnings.push(
            "Warning: salary_filter.min/max must be non-negative numbers — salary filter disabled"
                .to_owned(),
        );
        return parsed;
    }
    if max > 0.0 && min > max {
        parsed.warnings.push(
            "Warning: salary_filter.min cannot exceed salary_filter.max — salary filter disabled"
                .to_owned(),
        );
        return parsed;
    }
    if min == 0.0 && max == 0.0 {
        return parsed;
    }
    let currency = config
        .get(YamlValue::String("currency".to_owned()))
        .and_then(YamlValue::as_str)
        .unwrap_or_default()
        .trim()
        .to_uppercase();
    parsed.filter = Some(SalaryFilter::Flat { min, max, currency });
    parsed
}

fn salary_js_number(value: &YamlValue) -> Option<f64> {
    match value {
        YamlValue::Null => Some(0.0),
        YamlValue::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        YamlValue::Number(value) => value.as_f64(),
        YamlValue::String(value) => js_number_string(value),
        YamlValue::Sequence(values) => {
            let value = values
                .iter()
                .map(|value| match value {
                    YamlValue::Null => String::new(),
                    _ => yaml_property_key(value),
                })
                .collect::<Vec<_>>()
                .join(",");
            js_number_string(&value)
        }
        YamlValue::Mapping(_) | YamlValue::Tagged(_) => None,
    }
}

fn js_number_string(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() {
        return Some(0.0);
    }
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        return u64::from_str_radix(hex, 16).ok().map(|value| value as f64);
    }
    if let Some(binary) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        return u64::from_str_radix(binary, 2)
            .ok()
            .map(|value| value as f64);
    }
    if let Some(octal) = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
    {
        return u64::from_str_radix(octal, 8).ok().map(|value| value as f64);
    }
    value.parse().ok()
}

fn yaml_property_key(value: &YamlValue) -> String {
    match value {
        YamlValue::Null => "null".to_owned(),
        YamlValue::Bool(value) => value.to_string(),
        YamlValue::Number(value) => value.to_string(),
        YamlValue::String(value) => value.clone(),
        YamlValue::Sequence(values) => values
            .iter()
            .map(|value| match value {
                YamlValue::Null => String::new(),
                _ => yaml_property_key(value),
            })
            .collect::<Vec<_>>()
            .join(","),
        YamlValue::Mapping(_) | YamlValue::Tagged(_) => "[object Object]".to_owned(),
    }
}

impl EmploymentTypeFilter {
    fn keeps(&self, value: Option<&str>) -> bool {
        let normalized =
            value.and_then(|value| normalize_employment_type(&Value::String(value.to_owned())));
        normalized.map_or(self.include_unknown, |kind| self.allowed.contains(kind))
    }
}

fn parse_employment_type_filter(
    value: Option<&YamlValue>,
) -> Result<Option<EmploymentTypeFilter>, String> {
    let Some(value) = value.filter(|value| !matches!(value, YamlValue::Null)) else {
        return Ok(None);
    };
    let Some(config) = value.as_mapping() else {
        return Err("employment_type_filter must be an object with an `allow` list".to_owned());
    };
    for key in config.keys() {
        let key = key.as_str().unwrap_or("[non-string key]");
        if key != "allow" && key != "include_unknown" {
            return Err(format!(
                "employment_type_filter: unknown key \"{key}\" (expected allow, include_unknown)"
            ));
        }
    }
    let allowed_values = config
        .get(YamlValue::String("allow".to_owned()))
        .and_then(YamlValue::as_sequence)
        .ok_or_else(|| {
            format!(
                "employment_type_filter.allow must be a non-empty list of: {}",
                EMPLOYMENT_TYPES.join(", ")
            )
        })?;
    if allowed_values.is_empty() {
        return Err(format!(
            "employment_type_filter.allow must be a non-empty list of: {}",
            EMPLOYMENT_TYPES.join(", ")
        ));
    }
    let mut allowed = HashSet::new();
    let mut invalid = Vec::new();
    for value in allowed_values {
        let canonical = value.as_str().and_then(canonical_employment_type);
        if let Some(canonical) = canonical {
            allowed.insert(canonical);
        } else {
            let hint = value
                .as_str()
                .and_then(|value| normalize_employment_type(&Value::String(value.to_owned())))
                .map(|near| format!(" (did you mean \"{near}\"?)"))
                .unwrap_or_default();
            let rendered = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
            invalid.push(format!("{rendered}{hint}"));
        }
    }
    if !invalid.is_empty() {
        return Err(format!(
            "employment_type_filter.allow has unknown value(s) {}; expected: {}",
            invalid.join(", "),
            EMPLOYMENT_TYPES.join(", ")
        ));
    }
    let include_unknown = match config.get(YamlValue::String("include_unknown".to_owned())) {
        None => true,
        Some(YamlValue::Bool(value)) => *value,
        Some(_) => {
            return Err("employment_type_filter.include_unknown must be true or false".to_owned());
        }
    };
    Ok(Some(EmploymentTypeFilter {
        allowed,
        include_unknown,
    }))
}

fn canonical_employment_type(value: &str) -> Option<&'static str> {
    EMPLOYMENT_TYPES
        .iter()
        .copied()
        .find(|canonical| *canonical == value)
}

const WORKPLACE_TYPES: [&str; 3] = ["remote", "hybrid", "onsite"];

struct WorkplaceFilter {
    allowed: HashSet<&'static str>,
    include_unknown: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StaffingAgencyMode {
    Flag,
    Skip,
}

#[derive(Debug)]
struct StaffingAgencyFilter {
    mode: StaffingAgencyMode,
    agencies: Vec<(String, String)>,
    hosts: Vec<String>,
}

struct CountryEligibilityFilter {
    candidate_country: String,
    exclusionary: Vec<String>,
    inclusive: Vec<String>,
}

#[derive(Debug)]
enum ContentKeyword {
    Substring(String),
    Word(String),
    Stem(String),
    Never,
}

#[derive(Debug)]
struct ContentTrait {
    alternatives: Vec<ContentKeyword>,
}

#[derive(Debug)]
struct ContentTraits {
    positive: Vec<ContentTrait>,
    negative: Vec<ContentTrait>,
    min_match: usize,
}

#[derive(Debug)]
struct ContentRule {
    positive: Vec<ContentKeyword>,
    negative: Vec<ContentKeyword>,
    traits: Option<ContentTraits>,
}

#[derive(Debug)]
struct ContentFilter {
    global: ContentRule,
    by_title_keyword: HashMap<String, ContentRule>,
    rescue_title_misses: bool,
}

#[derive(Debug)]
struct TitleFilter {
    positive: Vec<TitleKeyword>,
    negative: Vec<TitleMatcher>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TitleFilterConflict {
    pub positive: String,
    pub negative: String,
    pub title: String,
    pub reason: String,
}

#[derive(Debug)]
struct TitleKeyword {
    raw: String,
    matcher: TitleMatcher,
}

#[derive(Debug)]
enum TitleMatcher {
    Substring(String),
    Word(String),
    Stem(String),
    And(Vec<TitleMatcher>),
    Unless {
        veto: Box<TitleMatcher>,
        exceptions: Vec<TitleMatcher>,
    },
    Never,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TitleDecision {
    Match,
    Rescue,
    Reject,
}

impl StaffingAgencyFilter {
    fn matches(&self, job: &Job) -> Option<(&'static str, String)> {
        let folded_company = fold_agency_name(&job.company);
        if let Some((_, name)) = self
            .agencies
            .iter()
            .find(|(folded, _)| folded == &folded_company)
        {
            return Some(("agency", name.clone()));
        }
        let host = Url::parse(&job.url)
            .ok()?
            .host_str()?
            .trim_end_matches('.')
            .to_lowercase();
        self.hosts
            .iter()
            .find(|agency| host == **agency || host.ends_with(&format!(".{agency}")))
            .map(|agency| ("host", agency.clone()))
    }
}

impl WorkplaceFilter {
    fn keeps(&self, value: Option<&str>) -> bool {
        value
            .and_then(normalize_workplace_type)
            .map_or(self.include_unknown, |kind| self.allowed.contains(kind))
    }
}

impl CountryEligibilityFilter {
    fn keeps(&self, job: &Job) -> bool {
        if self.candidate_country == "united states" {
            return true;
        }
        let text = country_eligibility_text(job);
        if text.trim().is_empty() || self.exclusionary.is_empty() {
            return true;
        }
        let text = text.to_lowercase();
        if !self.exclusionary.iter().any(|phrase| text.contains(phrase)) {
            return true;
        }
        if self.inclusive.iter().any(|phrase| text.contains(phrase)) {
            return true;
        }
        !self.candidate_country.is_empty() && text.contains(&self.candidate_country)
    }
}

impl ContentKeyword {
    fn matches(&self, text: &str) -> bool {
        match self {
            Self::Substring(keyword) => text.contains(keyword),
            Self::Word(keyword) => content_keyword_boundary_match(text, keyword, true),
            Self::Stem(keyword) => content_keyword_boundary_match(text, keyword, false),
            Self::Never => false,
        }
    }
}

impl ContentTrait {
    fn matches(&self, text: &str) -> bool {
        self.alternatives
            .iter()
            .any(|keyword| keyword.matches(text))
    }
}

impl ContentRule {
    fn keeps(&self, description: &str) -> bool {
        if let Some(traits) = &self.traits {
            let folded = fold_content_text(description);
            if traits.negative.iter().any(|trait_| trait_.matches(&folded)) {
                return false;
            }
            return traits
                .positive
                .iter()
                .filter(|trait_| trait_.matches(&folded))
                .count()
                >= traits.min_match;
        }

        let lower = description.to_lowercase();
        if self.negative.iter().any(|keyword| keyword.matches(&lower)) {
            return false;
        }
        self.positive.is_empty() || self.positive.iter().any(|keyword| keyword.matches(&lower))
    }
}

impl ContentFilter {
    #[cfg(test)]
    fn keeps(&self, description: Option<&str>) -> bool {
        self.keeps_with_context(description, &[], false)
    }

    fn keeps_with_context(
        &self,
        description: Option<&str>,
        matched_keywords: &[String],
        title_missed: bool,
    ) -> bool {
        let Some(description) = description.filter(|text| !text.trim().is_empty()) else {
            return !title_missed;
        };
        if title_missed {
            return self.rescue_title_misses && self.global.keeps(description);
        }
        let overrides = matched_keywords
            .iter()
            .filter_map(|keyword| self.by_title_keyword.get(&keyword.trim().to_lowercase()))
            .collect::<Vec<_>>();
        if overrides.is_empty() {
            self.global.keeps(description)
        } else {
            overrides.iter().any(|rule| rule.keeps(description))
        }
    }
}

fn country_eligibility_text(job: &Job) -> String {
    [job.description.as_deref(), job.eligibility_text.as_deref()]
        .into_iter()
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_workplace_filter(value: Option<&YamlValue>) -> Option<WorkplaceFilter> {
    let value = value.filter(|value| yaml_truthy(value))?;
    let config = value.as_mapping()?;
    let allowed_values = config
        .get(YamlValue::String("allow".to_owned()))
        .and_then(YamlValue::as_sequence)?;
    let allowed = allowed_values
        .iter()
        .filter_map(YamlValue::as_str)
        .filter_map(normalize_workplace_type)
        .collect::<HashSet<_>>();
    if allowed.is_empty() {
        return None;
    }
    let include_unknown = !matches!(
        config.get(YamlValue::String("include_unknown".to_owned())),
        Some(YamlValue::Bool(false))
    );
    Some(WorkplaceFilter {
        allowed,
        include_unknown,
    })
}

fn parse_country_eligibility_filter(
    value: Option<&YamlValue>,
    candidate_country: &str,
) -> Option<CountryEligibilityFilter> {
    let value = value.filter(|value| yaml_truthy(value))?;
    let config = value.as_mapping();
    let list = |key: &str| {
        normalize_keyword_list(
            config.and_then(|config| config.get(YamlValue::String(key.to_owned()))),
        )
    };
    Some(CountryEligibilityFilter {
        candidate_country: candidate_country.trim().to_lowercase(),
        exclusionary: list("exclusionary"),
        inclusive: list("inclusive"),
    })
}

fn parse_title_filter(value: Option<&YamlValue>) -> TitleFilter {
    let config = value.and_then(YamlValue::as_mapping);
    parse_title_filter_lists(
        config.and_then(|config| config.get(YamlValue::String("positive".to_owned()))),
        config.and_then(|config| config.get(YamlValue::String("negative".to_owned()))),
    )
}

fn resolve_entry_title_filter(entry: &YamlValue, global: Option<&YamlValue>) -> TitleFilter {
    let entry_filter = entry
        .as_mapping()
        .and_then(|entry| entry.get(YamlValue::String("title_filter".to_owned())))
        .and_then(YamlValue::as_mapping);
    let Some(entry_filter) = entry_filter else {
        return parse_title_filter(global);
    };

    let entry_positive = entry_filter.get(YamlValue::String("positive".to_owned()));
    let entry_has_positive = title_keyword_values(entry_positive)
        .iter()
        .any(|keyword| !keyword.trim().is_empty());
    let global_positive = global
        .and_then(YamlValue::as_mapping)
        .and_then(|config| config.get(YamlValue::String("positive".to_owned())));
    let positive = if !entry_has_positive && global_positive.is_some_and(yaml_truthy) {
        global_positive
    } else {
        entry_positive
    };
    let negative = entry_filter.get(YamlValue::String("negative".to_owned()));
    parse_title_filter_lists(positive, negative)
}

fn parse_title_filter_lists(
    positive: Option<&YamlValue>,
    negative: Option<&YamlValue>,
) -> TitleFilter {
    TitleFilter {
        positive: title_keyword_values(positive)
            .into_iter()
            .filter(|keyword| !keyword.trim().is_empty())
            .map(|raw| TitleKeyword {
                matcher: compile_title_positive(fold_title(raw).trim()),
                raw: raw.to_owned(),
            })
            .collect(),
        negative: title_keyword_values(negative)
            .into_iter()
            .filter(|keyword| !keyword.trim().is_empty())
            .map(|keyword| compile_title_negative(fold_title(keyword).trim()))
            .collect(),
    }
}

/// Apply the configured HN scanner keywords together with only the global
/// title negatives. HN's first-line header is its positive filter, so global
/// title positives do not participate in this provider's match decision.
pub(crate) fn hn_title_matches(
    title: &str,
    keywords: &[String],
    global: Option<&YamlValue>,
) -> bool {
    let positive = YamlValue::Sequence(keywords.iter().cloned().map(YamlValue::String).collect());
    let negative = global
        .and_then(YamlValue::as_mapping)
        .and_then(|config| config.get(YamlValue::String("negative".to_owned())));
    parse_title_filter_lists(Some(&positive), negative)
        .decide(title, false)
        .0
        == TitleDecision::Match
}

/// Report positive entries that the scanner's negative title matchers veto on
/// their representative title. Kept beside the scanner matchers so doctor
/// diagnostics cannot drift from scan behavior.
pub(crate) fn find_title_filter_conflicts(
    title_filter: Option<&YamlValue>,
) -> Vec<TitleFilterConflict> {
    let config = title_filter.and_then(YamlValue::as_mapping);
    let normalized_entries = |key: &str| {
        config
            .and_then(|config| config.get(YamlValue::String(key.to_owned())))
            .and_then(YamlValue::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(YamlValue::as_str)
            .map(normalize_title_conflict_entry)
            .filter(|entry| !entry.is_empty())
            .collect::<Vec<_>>()
    };

    let positives = normalized_entries("positive");
    let negatives = normalized_entries("negative")
        .into_iter()
        .map(|raw| {
            let folded = fold_title(&raw);
            let matcher = compile_title_negative(&folded);
            (raw, matcher)
        })
        .collect::<Vec<_>>();
    if positives.is_empty() || negatives.is_empty() {
        return Vec::new();
    }

    positives
        .into_iter()
        .filter_map(|positive| {
            let title = representative_title(&positive);
            let folded_title = fold_title(&title);
            let folded_positive = fold_title(&positive);
            if !compile_title_positive(&folded_positive).matches(&folded_title) {
                return None;
            }
            let (negative, _) = negatives
                .iter()
                .find(|(_, matcher)| matcher.matches(&folded_title))?;
            Some(TitleFilterConflict {
                reason: format!(
                    "positive \"{positive}\" stands for the title \"{title}\", which negative \"{negative}\" vetoes"
                ),
                positive,
                negative: negative.clone(),
                title,
            })
        })
        .collect()
}

fn normalize_title_conflict_entry(entry: &str) -> String {
    entry
        .trim()
        .to_lowercase()
        .nfd()
        .filter(|character| !(0x0300..=0x036f).contains(&(*character as u32)))
        .collect()
}

fn representative_title(positive: &str) -> String {
    static AND_SEPARATOR: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\s+\+\s+").expect("valid regex"));
    AND_SEPARATOR
        .split(positive)
        .map(str::trim)
        .map(|term| {
            term.strip_prefix("word:")
                .or_else(|| term.strip_prefix("stem:"))
                .unwrap_or(term)
                .trim()
        })
        .filter(|term| !term.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn title_keyword_values(value: Option<&YamlValue>) -> Vec<&str> {
    value
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(YamlValue::as_str)
        .collect()
}

fn compile_title_positive(keyword: &str) -> TitleMatcher {
    static AND_SEPARATOR: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\s+\+\s+").expect("valid regex"));
    if !AND_SEPARATOR.is_match(keyword) {
        return compile_title_term(keyword);
    }
    let terms = AND_SEPARATOR
        .split(keyword)
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(compile_title_term)
        .collect::<Vec<_>>();
    if terms.is_empty() {
        compile_title_term(keyword)
    } else {
        TitleMatcher::And(terms)
    }
}

fn compile_title_negative(keyword: &str) -> TitleMatcher {
    static UNLESS_SEPARATOR: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\s+unless\s+").expect("valid regex"));
    let parts = UNLESS_SEPARATOR.split(keyword).collect::<Vec<_>>();
    if parts.len() != 2 || parts[0].trim().is_empty() {
        return compile_title_term(keyword);
    }
    let exceptions = parts[1]
        .split('|')
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(compile_title_term)
        .collect();
    TitleMatcher::Unless {
        veto: Box::new(compile_title_term(parts[0].trim())),
        exceptions,
    }
}

fn compile_title_term(keyword: &str) -> TitleMatcher {
    if let Some(keyword) = keyword.strip_prefix("word:") {
        let keyword = keyword.trim();
        return if keyword.is_empty() {
            TitleMatcher::Never
        } else {
            TitleMatcher::Word(keyword.to_owned())
        };
    }
    if let Some(keyword) = keyword.strip_prefix("stem:") {
        let keyword = keyword.trim();
        return if keyword.is_empty() {
            TitleMatcher::Never
        } else {
            TitleMatcher::Stem(keyword.to_owned())
        };
    }
    if (2..=3).contains(&keyword.len()) && keyword.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return TitleMatcher::Word(keyword.to_owned());
    }
    TitleMatcher::Substring(keyword.to_owned())
}

fn fold_title(value: &str) -> String {
    let mut folded = String::new();
    for character in value.to_lowercase().nfd() {
        if !(0x0300..=0x036f).contains(&(character as u32)) {
            folded.push(character);
        }
    }
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl TitleMatcher {
    fn matches(&self, title: &str) -> bool {
        match self {
            Self::Substring(keyword) => title.contains(keyword),
            Self::Word(keyword) => content_keyword_boundary_match(title, keyword, true),
            Self::Stem(keyword) => content_keyword_boundary_match(title, keyword, false),
            Self::And(terms) => terms.iter().all(|term| term.matches(title)),
            Self::Unless { veto, exceptions } => {
                veto.matches(title) && !exceptions.iter().any(|term| term.matches(title))
            }
            Self::Never => false,
        }
    }
}

impl TitleFilter {
    fn matched_positive_keywords_folded(&self, folded: &str) -> Vec<String> {
        self.positive
            .iter()
            .filter(|keyword| keyword.matcher.matches(folded))
            .map(|keyword| keyword.raw.clone())
            .collect()
    }

    fn decide(&self, title: &str, rescue_title_misses: bool) -> (TitleDecision, Vec<String>) {
        let folded = fold_title(title);
        let matched_positive = self.matched_positive_keywords_folded(&folded);
        let negative_match = self.negative.iter().any(|keyword| keyword.matches(&folded));
        if !negative_match && (self.positive.is_empty() || !matched_positive.is_empty()) {
            (TitleDecision::Match, matched_positive)
        } else if rescue_title_misses && !negative_match {
            (TitleDecision::Rescue, Vec::new())
        } else {
            (TitleDecision::Reject, Vec::new())
        }
    }
}

fn parse_content_filter(value: Option<&YamlValue>) -> Result<Option<ContentFilter>, String> {
    let Some(value) = value.filter(|value| yaml_truthy(value)) else {
        return Ok(None);
    };
    let global = parse_content_rule(Some(value), "content_filter")?;
    let config = value.as_mapping();
    let rescue_title_misses = match config
        .and_then(|config| config.get(YamlValue::String("rescue_title_misses".to_owned())))
    {
        None => false,
        Some(YamlValue::Bool(value)) => *value,
        Some(_) => {
            return Err("content_filter.rescue_title_misses must be true or false".to_owned());
        }
    };
    let positive_value =
        config.and_then(|config| config.get(YamlValue::String("positive".to_owned())));
    if rescue_title_misses && compile_content_traits(positive_value).is_empty() {
        return Err(
            "content_filter.rescue_title_misses needs a non-empty content_filter.positive list"
                .to_owned(),
        );
    }

    let mut by_title_keyword = HashMap::new();
    if let Some(YamlValue::Mapping(overrides)) =
        config.and_then(|config| config.get(YamlValue::String("by_title_keyword".to_owned())))
    {
        for (raw_keyword, raw_rule) in overrides {
            let Some(keyword) = raw_keyword
                .as_str()
                .map(str::trim)
                .filter(|keyword| !keyword.is_empty())
            else {
                continue;
            };
            let path = format!("content_filter.by_title_keyword.{keyword}");
            by_title_keyword.insert(
                keyword.to_lowercase(),
                parse_content_rule(Some(raw_rule), &path)?,
            );
        }
    }
    Ok(Some(ContentFilter {
        global,
        by_title_keyword,
        rescue_title_misses,
    }))
}

fn parse_content_rule(value: Option<&YamlValue>, path: &str) -> Result<ContentRule, String> {
    let config = value.and_then(YamlValue::as_mapping);
    let positive_value =
        config.and_then(|config| config.get(YamlValue::String("positive".to_owned())));
    let negative_value =
        config.and_then(|config| config.get(YamlValue::String("negative".to_owned())));
    let min_match = config.and_then(|config| config.get(YamlValue::String("min_match".to_owned())));
    if let Some(min_match) = min_match {
        let positive = compile_content_traits(positive_value);
        let negative = compile_content_traits(negative_value);
        let max_match = positive.len();
        let valid_min_match = min_match
            .as_f64()
            .filter(|value| value.is_finite() && value.fract() == 0.0)
            .filter(|value| *value >= 1.0 && *value <= max_match as f64);
        let Some(min_match) = valid_min_match else {
            if max_match == 0 {
                return Err(format!(
                    "{path}.min_match needs a non-empty {path}.positive list"
                ));
            }
            return Err(format!(
                "{path}.min_match must be an integer from 1 to {max_match} (the number of distinct {path}.positive entries)"
            ));
        };
        return Ok(ContentRule {
            positive: Vec::new(),
            negative: Vec::new(),
            traits: Some(ContentTraits {
                positive,
                negative,
                min_match: min_match as usize,
            }),
        });
    }
    Ok(ContentRule {
        positive: normalize_keyword_list(positive_value)
            .into_iter()
            .map(compile_content_keyword)
            .collect(),
        negative: normalize_keyword_list(negative_value)
            .into_iter()
            .map(compile_content_keyword)
            .collect(),
        traits: None,
    })
}

fn compile_content_keyword(value: String) -> ContentKeyword {
    if let Some(keyword) = value.strip_prefix("word:") {
        let keyword = keyword.trim().to_owned();
        return if keyword.is_empty() {
            ContentKeyword::Never
        } else {
            ContentKeyword::Word(keyword)
        };
    }
    if let Some(keyword) = value.strip_prefix("stem:") {
        let keyword = keyword.trim().to_owned();
        return if keyword.is_empty() {
            ContentKeyword::Never
        } else {
            ContentKeyword::Stem(keyword)
        };
    }
    ContentKeyword::Substring(value)
}

fn compile_content_traits(value: Option<&YamlValue>) -> Vec<ContentTrait> {
    static ALTERNATIVE_SEPARATOR: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\s+\|\s+").expect("valid regex"));
    let mut seen = HashSet::new();
    let mut traits = Vec::new();
    for entry in keyword_string_values(value) {
        let original = entry.trim();
        if original.is_empty() {
            continue;
        }
        if !seen.insert(fold_content_text(original)) {
            continue;
        }
        let alternatives = ALTERNATIVE_SEPARATOR
            .split(original)
            .map(fold_content_text)
            .map(|keyword| keyword.trim().to_owned())
            .filter(|keyword| !keyword.is_empty() && !is_bare_content_prefix(keyword))
            .map(compile_content_keyword)
            .collect::<Vec<_>>();
        if !alternatives.is_empty() {
            traits.push(ContentTrait { alternatives });
        }
    }
    traits
}

fn is_bare_content_prefix(keyword: &str) -> bool {
    ["word:", "stem:"].iter().any(|prefix| {
        keyword
            .strip_prefix(prefix)
            .is_some_and(|tail| tail.trim().is_empty())
    })
}

fn keyword_string_values(value: Option<&YamlValue>) -> Vec<&str> {
    match value {
        Some(YamlValue::Sequence(values)) => values.iter().filter_map(YamlValue::as_str).collect(),
        Some(YamlValue::String(value)) => vec![value],
        _ => Vec::new(),
    }
}

fn normalize_keyword_list(value: Option<&YamlValue>) -> Vec<String> {
    let values = match value {
        Some(YamlValue::Sequence(values)) => values.iter().filter_map(YamlValue::as_str).collect(),
        Some(YamlValue::String(value)) => vec![value.as_str()],
        _ => Vec::new(),
    };
    values
        .into_iter()
        .map(|value| value.to_lowercase().trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect()
}

fn fold_content_text(value: &str) -> String {
    let mut normalized = String::new();
    for character in value
        .replace(['\u{2010}', '\u{2011}', '\u{2012}'], "-")
        .replace('\u{00ad}', "")
        .to_lowercase()
        .nfd()
    {
        if !(0x0300..=0x036f).contains(&(character as u32)) {
            normalized.push(character);
        }
    }
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn content_keyword_boundary_match(text: &str, keyword: &str, require_right: bool) -> bool {
    text.match_indices(keyword).any(|(index, matched)| {
        let before = text[..index].chars().next_back();
        let after = text[index + matched.len()..].chars().next();
        !before.is_some_and(is_content_word_character)
            && (!require_right || !after.is_some_and(is_content_word_character))
    })
}

fn is_content_word_character(character: char) -> bool {
    if is_cjk_script_character(character) {
        return false;
    }
    character == '_' || character.is_alphanumeric() || is_combining_mark(character)
}

fn is_cjk_script_character(character: char) -> bool {
    let code = character as u32;
    matches!(
        code,
        0x3040..=0x309f
            | 0x30a0..=0x30ff
            | 0x31f0..=0x31ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xf900..=0xfaff
            | 0xff66..=0xff9d
            | 0xffa0..=0xffdc
            | 0x1100..=0x11ff
            | 0x3130..=0x318f
            | 0xa960..=0xa97f
            | 0xac00..=0xd7af
            | 0xd7b0..=0xd7ff
            | 0x1aff0..=0x1afff
            | 0x1b000..=0x1b16f
            | 0x20000..=0x2a6df
            | 0x2a700..=0x2b73f
            | 0x2b740..=0x2b81f
            | 0x2b820..=0x2ceaf
            | 0x2ceb0..=0x2ebef
            | 0x2ebf0..=0x2ee5f
            | 0x2f800..=0x2fa1f
            | 0x30000..=0x3134f
            | 0x31350..=0x323af
    )
}

fn load_reapply_filter(
    data_root: &Path,
    profile_override: Option<&Path>,
    today: NaiveDate,
) -> ReApplyFilter {
    let file = profile::profile_path(data_root, profile_override);
    let Ok(bytes) = fs::read(file) else {
        return ReApplyFilter {
            windows: Vec::new(),
            today: Some(today),
        };
    };
    let source = crate::storage::decode_utf8_lossy(&bytes);
    let Ok(profile) = profile::parse_yaml(&source) else {
        return ReApplyFilter {
            windows: Vec::new(),
            today: Some(today),
        };
    };
    let windows = profile
        .as_mapping()
        .and_then(|root| root.get(YamlValue::String("re_apply_windows".to_owned())));
    parse_reapply_filter(windows, today)
}

fn parse_reapply_filter(value: Option<&YamlValue>, today: NaiveDate) -> ReApplyFilter {
    let mut windows = Vec::new();
    let Some(entries) = value.and_then(YamlValue::as_mapping) else {
        return ReApplyFilter {
            windows,
            today: Some(today),
        };
    };
    for (raw_company, raw_window) in entries {
        let Some(company) = raw_company.as_str() else {
            continue;
        };
        let Some(window) = raw_window.as_mapping() else {
            continue;
        };
        let Some(last_apply_date) = window
            .get(YamlValue::String("last_apply_date".to_owned()))
            .and_then(YamlValue::as_str)
            .and_then(parse_cooldown_date)
        else {
            continue;
        };
        let same_role_days = match window.get(YamlValue::String("same_role_days".to_owned())) {
            None => 0,
            Some(value) => {
                let Some(days) = cooldown_days(value) else {
                    continue;
                };
                days
            }
        };
        let applied_to = match window.get(YamlValue::String("applied_to".to_owned())) {
            None => None,
            Some(YamlValue::Sequence(roles)) => {
                let Some(roles) = roles
                    .iter()
                    .map(YamlValue::as_str)
                    .collect::<Option<Vec<_>>>()
                else {
                    continue;
                };
                Some(roles.into_iter().map(str::to_owned).collect())
            }
            Some(_) => continue,
        };
        let cross_role_bucket = match window.get(YamlValue::String("cross_role_bucket".to_owned()))
        {
            None => None,
            Some(YamlValue::String(bucket)) => Some(bucket.clone()),
            Some(_) => continue,
        };
        windows.push(ReApplyWindow {
            company: company.to_owned(),
            last_apply_date,
            same_role_days,
            applied_to,
            cross_role_bucket,
        });
    }
    ReApplyFilter {
        windows,
        today: Some(today),
    }
}

fn cooldown_days(value: &YamlValue) -> Option<i64> {
    let number = match value {
        YamlValue::Number(number) => number.as_f64()?,
        _ => return None,
    };
    (number.is_finite() && number >= 0.0 && number.fract() == 0.0 && number <= i64::MAX as f64)
        .then_some(number as i64)
}

fn parse_cooldown_date(value: &str) -> Option<NaiveDate> {
    if value.len() != 10
        || value.as_bytes().get(4) != Some(&b'-')
        || value.as_bytes().get(7) != Some(&b'-')
        || !value
            .bytes()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
    {
        return None;
    }
    let year = value.get(..4)?.parse::<i32>().ok()?;
    let month = value.get(5..7)?.parse::<u32>().ok()?;
    let day = value.get(8..10)?.parse::<u32>().ok()?;
    if !(1..=31).contains(&day) {
        return None;
    }
    NaiveDate::from_ymd_opt(year, month, 1)?
        .checked_add_signed(chrono::Duration::days(i64::from(day - 1)))
}

fn normalize_company_key(value: &str, separator: &str) -> String {
    static NON_NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^\p{L}\p{M}\p{N}]+").expect("valid company key regex"));
    let normalized = value
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|character| *character != '\u{0307}')
        .collect::<String>();
    NON_NAME
        .replace_all(&normalized, separator)
        .trim()
        .to_owned()
}

const CORPORATE_FORMS: &[&str] = &[
    "株式会社",
    "合同会社",
    "有限会社",
    "合名会社",
    "合資会社",
    "一般社団法人",
    "股份有限公司",
    "有限责任公司",
    "有限責任公司",
    "有限公司",
    "주식회사",
    "유한회사",
];

fn strip_corporate_form(key: &str) -> (Option<String>, String) {
    let mut rest = key;
    let mut forms = Vec::new();
    if let Some(prefix) = CORPORATE_FORMS.iter().find(|form| rest.starts_with(**form)) {
        forms.push(*prefix);
        rest = &rest[prefix.len()..];
    }
    if let Some(suffix) = CORPORATE_FORMS.iter().find(|form| rest.ends_with(**form)) {
        forms.push(*suffix);
        rest = &rest[..rest.len() - suffix.len()];
    }
    let form = (!forms.is_empty()).then(|| forms.join("|"));
    (form, rest.to_owned())
}

fn strip_company_form_pair(left: &str, right: &str) -> Option<(String, String)> {
    let (left_forms, left_rest) = strip_corporate_form(left);
    let (right_forms, right_rest) = strip_corporate_form(right);
    if left_forms.is_some() && right_forms.is_some() && left_forms != right_forms {
        return None;
    }
    if left_forms.as_ref().is_some_and(|_| left_rest.is_empty())
        != right_forms.as_ref().is_some_and(|_| right_rest.is_empty())
    {
        return None;
    }
    Some((
        if left_rest.is_empty() {
            left.to_owned()
        } else {
            left_rest
        },
        if right_rest.is_empty() {
            right.to_owned()
        } else {
            right_rest
        },
    ))
}

fn company_matches_cooldown(company: &str, window_company: &str) -> bool {
    let Some((company_key, window_key)) = strip_company_form_pair(
        &normalize_company_key(company, ""),
        &normalize_company_key(window_company, ""),
    ) else {
        return false;
    };
    if !company_key.is_empty() && company_key == window_key {
        return true;
    }
    let Some((company_key, window_key)) = strip_company_form_pair(
        &normalize_company_key(company, " "),
        &normalize_company_key(window_company, " "),
    ) else {
        return false;
    };
    if company_key.is_empty() || window_key.is_empty() {
        return false;
    }
    bounded_company_contains(&company_key, &window_key)
        || bounded_company_contains(&window_key, &company_key)
}

fn bounded_company_contains(haystack: &str, needle: &str) -> bool {
    haystack == needle
        || haystack
            .strip_prefix(needle)
            .is_some_and(|rest| rest.starts_with(' '))
        || haystack
            .strip_suffix(needle)
            .is_some_and(|rest| rest.ends_with(' '))
        || haystack.contains(&format!(" {needle} "))
}

fn load_candidate_country(data_root: &Path, profile_override: Option<&Path>) -> String {
    let file = profile::profile_path(data_root, profile_override);
    let Ok(bytes) = fs::read(file) else {
        return String::new();
    };
    let source = crate::storage::decode_utf8_lossy(&bytes);
    let Ok(profile) = profile::parse_yaml(&source) else {
        return String::new();
    };
    profile
        .as_mapping()
        .and_then(|root| root.get(YamlValue::String("location".to_owned())))
        .and_then(YamlValue::as_mapping)
        .and_then(|location| location.get(YamlValue::String("country".to_owned())))
        .and_then(YamlValue::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn parse_staffing_agency_filter(
    value: Option<&YamlValue>,
) -> Result<Option<StaffingAgencyFilter>, String> {
    let Some(value) = value.filter(|value| !matches!(value, YamlValue::Null)) else {
        return Ok(None);
    };
    let Some(config) = value.as_mapping() else {
        return Err("staffing_agency_filter must be an object with `agencies` and/or `hosts` (and an optional `mode`)".to_owned());
    };
    let mut unknown_keys = Vec::new();
    for key in config.keys() {
        let key = key.as_str().unwrap_or("[non-string key]");
        if !["mode", "agencies", "hosts"].contains(&key) {
            unknown_keys.push(format!("\"{key}\""));
        }
    }
    if !unknown_keys.is_empty() {
        return Err(format!(
            "staffing_agency_filter has unknown key(s) {} (expected mode, agencies, hosts)",
            unknown_keys.join(", ")
        ));
    }

    let mode = match config.get(YamlValue::String("mode".to_owned())) {
        None => StaffingAgencyMode::Flag,
        Some(YamlValue::String(value)) if value == "flag" => StaffingAgencyMode::Flag,
        Some(YamlValue::String(value)) if value == "skip" => StaffingAgencyMode::Skip,
        Some(value) => {
            let rendered = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
            return Err(format!(
                "staffing_agency_filter.mode must be one of flag, skip, got {rendered}"
            ));
        }
    };

    let mut agencies: Vec<(String, String)> = Vec::new();
    if let Some(entries) = config.get(YamlValue::String("agencies".to_owned())) {
        let Some(entries) = entries.as_sequence() else {
            return Err(
                "staffing_agency_filter.agencies must be a list of company names".to_owned(),
            );
        };
        for entry in entries {
            let Some(name) = entry.as_str() else {
                let rendered = serde_json::to_string(entry).unwrap_or_else(|_| "null".to_owned());
                return Err(format!(
                    "staffing_agency_filter.agencies has an entry that is not a company name: {rendered}"
                ));
            };
            let folded = fold_agency_name(name);
            if folded.is_empty() {
                let rendered = serde_json::to_string(entry).unwrap_or_else(|_| "null".to_owned());
                return Err(format!(
                    "staffing_agency_filter.agencies has an entry that is not a company name: {rendered}"
                ));
            }
            let name = name.trim().to_owned();
            if let Some((_, existing)) = agencies.iter_mut().find(|(key, _)| key == &folded) {
                *existing = name;
            } else {
                agencies.push((folded, name));
            }
        }
    }

    let mut hosts = Vec::new();
    if let Some(entries) = config.get(YamlValue::String("hosts".to_owned())) {
        let Some(entries) = entries.as_sequence() else {
            return Err("staffing_agency_filter.hosts must be a list of hostnames".to_owned());
        };
        for entry in entries {
            let raw = if matches!(entry, YamlValue::Null) {
                String::new()
            } else {
                yaml_property_key(entry)
            };
            let Some(host) = normalize_agency_host(&raw) else {
                let rendered = serde_json::to_string(entry).unwrap_or_else(|_| "null".to_owned());
                return Err(format!(
                    "staffing_agency_filter.hosts has an entry that is not a hostname: {rendered}"
                ));
            };
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
    }

    if agencies.is_empty() && hosts.is_empty() {
        return Err("staffing_agency_filter needs a non-empty `agencies` or `hosts` list: with neither it would switch on and match nothing".to_owned());
    }
    Ok(Some(StaffingAgencyFilter {
        mode,
        agencies,
        hosts,
    }))
}

fn normalize_agency_host(value: &str) -> Option<String> {
    let mut value = value.trim().to_lowercase();
    if value.is_empty() {
        return None;
    }
    let has_scheme = value
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.is_empty());
    if !has_scheme {
        value = format!("https://{value}");
    }
    let host = Url::parse(&value)
        .ok()?
        .host_str()?
        .trim_end_matches('.')
        .to_lowercase();
    (host.contains('.')
        && host
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-')))
    .then_some(host)
}

fn fold_agency_name(value: &str) -> String {
    let mut folded = String::new();
    let mut separator = true;
    for character in value
        .nfkd()
        .filter(|character| !is_combining_mark(*character))
        .flat_map(char::to_lowercase)
    {
        if character.is_alphanumeric() {
            folded.push(character);
            separator = false;
        } else if !separator {
            folded.push(' ');
            separator = true;
        }
    }
    if separator {
        folded.pop();
    }
    folded
}

fn normalize_workplace_type(value: &str) -> Option<&'static str> {
    let value = value.trim().to_lowercase();
    match value.as_str() {
        "remote" => Some(WORKPLACE_TYPES[0]),
        "hybrid" => Some(WORKPLACE_TYPES[1]),
        "onsite" | "on-site" => Some(WORKPLACE_TYPES[2]),
        _ => None,
    }
}

fn apply_employment_type_filter(
    jobs: Vec<Job>,
    filter: Option<&EmploymentTypeFilter>,
) -> (Vec<Job>, usize) {
    let Some(filter) = filter else {
        return (jobs, 0);
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut rejected = 0;
    for job in jobs {
        if filter.keeps(job.employment_type) {
            accepted.push(job);
        } else {
            rejected += 1;
        }
    }
    (accepted, rejected)
}

fn apply_staffing_agency_filter(
    jobs: Vec<Job>,
    filter: Option<&StaffingAgencyFilter>,
) -> (Vec<Job>, usize, usize) {
    let Some(filter) = filter else {
        return (jobs, 0, 0);
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut filtered = 0;
    let mut flagged = 0;
    for mut job in jobs {
        let Some((_, _)) = filter.matches(&job) else {
            accepted.push(job);
            continue;
        };
        match filter.mode {
            StaffingAgencyMode::Skip => filtered += 1,
            StaffingAgencyMode::Flag => {
                flagged += 1;
                job.note = Some(match job.note.take().filter(|note| !note.is_empty()) {
                    Some(note) => format!("{note}; agency, employer unknown"),
                    None => "agency, employer unknown".to_owned(),
                });
                accepted.push(job);
            }
        }
    }
    (accepted, filtered, flagged)
}

fn apply_declared_field_filters(
    jobs: Vec<Job>,
    declared_fields: &[String],
    title_filter: &TitleFilter,
    field_filters: &HashMap<String, TitleFilter>,
    rescue_title_misses: bool,
) -> (Vec<Job>, usize, usize, Vec<String>, usize, Vec<Job>) {
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut filtered_title = 0;
    let mut filtered_field = 0;
    let mut rejected_title = Vec::new();
    let mut passed_field_absent = 0;
    let mut field_seen = vec![0usize; declared_fields.len()];
    let mut field_absent = vec![0usize; declared_fields.len()];
    for mut job in jobs {
        let values = declared_fields
            .iter()
            .map(|field| {
                if field == "title" {
                    None
                } else {
                    job.declared_field_value(field)
                }
            })
            .collect::<Vec<_>>();
        for (index, field) in declared_fields.iter().enumerate() {
            if field == "title" {
                continue;
            }
            field_seen[index] += 1;
            if values[index]
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
            {
                field_absent[index] += 1;
            }
        }

        job.title_missed = false;
        job.matched_title_keywords.clear();
        let mut failed_field = false;
        for (index, field) in declared_fields.iter().enumerate() {
            if field == "title" {
                let (decision, matched_keywords) =
                    title_filter.decide(&job.title, rescue_title_misses);
                match decision {
                    TitleDecision::Match => job.matched_title_keywords = matched_keywords,
                    TitleDecision::Rescue => job.title_missed = true,
                    TitleDecision::Reject => {
                        filtered_title += 1;
                        rejected_title.push(job.clone());
                        failed_field = true;
                    }
                }
            } else if let Some(value) = values[index]
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                && field_filters
                    .get(field)
                    .is_some_and(|filter| filter.decide(value, false).0 != TitleDecision::Match)
            {
                filtered_field += 1;
                failed_field = true;
            }
            if failed_field {
                break;
            }
        }
        if !failed_field {
            if values.iter().enumerate().any(|(index, value)| {
                declared_fields[index] != "title"
                    && value.as_deref().is_none_or(|value| value.trim().is_empty())
            }) {
                passed_field_absent += 1;
            }
            accepted.push(job);
        }
    }
    let unavailable_fields = declared_fields
        .iter()
        .enumerate()
        .filter(|(index, field)| {
            field.as_str() != "title"
                && field_seen[*index] > 0
                && field_seen[*index] == field_absent[*index]
        })
        .map(|(_, field)| field.clone())
        .collect();
    (
        accepted,
        filtered_title,
        filtered_field,
        unavailable_fields,
        passed_field_absent,
        rejected_title,
    )
}

fn apply_skip_tier_filter(jobs: Vec<Job>, skipped_tiers: &[String]) -> (Vec<Job>, usize) {
    if skipped_tiers.is_empty() {
        return (jobs, 0);
    }
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut filtered = 0;
    for job in jobs {
        if skipped_tiers
            .iter()
            .any(|tier| tier == tier_filter::classify_tier(&job.title))
        {
            filtered += 1;
        } else {
            accepted.push(job);
        }
    }
    (accepted, filtered)
}

fn apply_trust_filter(jobs: Vec<Job>, filter: Option<&trust_filter::TrustFilter>) -> Vec<Job> {
    jobs.into_iter()
        .map(|mut job| {
            let result = filter.map_or_else(
                || trust_filter::TrustResult {
                    score: 100,
                    flags: Vec::new(),
                    level: "high",
                },
                |filter| filter.evaluate(&job.url, &job.company),
            );
            job.trust_score = Some(result.score);
            job.trust_flags = Some(result.flags);
            job.trust_level = Some(result.level);
            job
        })
        .collect()
}

fn apply_content_filter(
    jobs: Vec<Job>,
    filter: Option<&ContentFilter>,
) -> (Vec<Job>, usize, usize, Vec<Job>) {
    let Some(filter) = filter else {
        return (jobs, 0, 0, Vec::new());
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut filtered_content = 0;
    let mut filtered_title_rescue = 0;
    let mut rejected_title_rescue = Vec::new();
    for job in jobs {
        if filter.keeps_with_context(
            job.description.as_deref(),
            &job.matched_title_keywords,
            job.title_missed,
        ) {
            accepted.push(job);
        } else if job.title_missed {
            filtered_title_rescue += 1;
            rejected_title_rescue.push(job);
        } else {
            filtered_content += 1;
        }
    }
    (
        accepted,
        filtered_content,
        filtered_title_rescue,
        rejected_title_rescue,
    )
}

fn apply_country_eligibility_filter(
    jobs: Vec<Job>,
    filter: Option<&CountryEligibilityFilter>,
) -> (Vec<Job>, usize) {
    let Some(filter) = filter else {
        return (jobs, 0);
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut rejected = 0;
    for job in jobs {
        if filter.keeps(&job) {
            accepted.push(job);
        } else {
            rejected += 1;
        }
    }
    (accepted, rejected)
}

fn apply_visa_filter(
    jobs: Vec<Job>,
    filter: Option<&visa_filter::VisaFilter>,
) -> (Vec<Job>, usize) {
    let Some(filter) = filter else {
        return (jobs, 0);
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut rejected = 0;
    for job in jobs {
        if filter.keeps(job.description.as_deref(), job.visa_text.as_deref()) {
            accepted.push(job);
        } else {
            rejected += 1;
        }
    }
    (accepted, rejected)
}

#[cfg(test)]
fn apply_reapply_filter(jobs: Vec<Job>, filter: &ReApplyFilter) -> (Vec<Job>, Vec<CooldownOffer>) {
    if filter.windows.is_empty() {
        return (jobs, Vec::new());
    }
    let today = filter.today.unwrap_or_else(|| Local::now().date_naive());
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut cooldown_offers = Vec::new();
    for job in jobs {
        if let Some((window, until)) = cooldown_match(&job, filter, today) {
            cooldown_offers.push(cooldown_offer(job, window, until));
        } else {
            accepted.push(job);
        }
    }
    (accepted, cooldown_offers)
}

fn cooldown_match<'a>(
    job: &Job,
    filter: &'a ReApplyFilter,
    today: NaiveDate,
) -> Option<(&'a ReApplyWindow, NaiveDate)> {
    let title = job.title.to_lowercase();
    filter.windows.iter().find_map(|window| {
        if !company_matches_cooldown(&job.company, &window.company) {
            return None;
        }
        let cooldown_until = window
            .last_apply_date
            .checked_add_signed(chrono::Duration::days(window.same_role_days))?;
        if today >= cooldown_until {
            return None;
        }
        let matches_applied = window.applied_to.as_ref().is_some_and(|roles| {
            roles
                .iter()
                .any(|role| title.contains(&role.to_lowercase()))
        });
        let matches_bucket = window.cross_role_bucket.as_ref().is_some_and(|bucket| {
            bucket
                .to_lowercase()
                .split('_')
                .filter(|keyword| {
                    !keyword.is_empty()
                        && !matches!(
                            *keyword,
                            "all" | "roles" | "role" | "family" | "bucket" | "group" | "team"
                        )
                })
                .any(|keyword| {
                    if keyword == "em" {
                        title
                            .split(|character: char| {
                                !character.is_ascii_alphanumeric() && character != '_'
                            })
                            .any(|part| part == "em")
                            || title.contains("engineering manager")
                    } else {
                        title.contains(keyword)
                    }
                })
        });
        (matches_applied || matches_bucket).then_some((window, cooldown_until))
    })
}

fn cooldown_offer(job: Job, window: &ReApplyWindow, cooldown_until: NaiveDate) -> CooldownOffer {
    let cooldown_until = cooldown_until.format("%Y-%m-%d").to_string();
    let url = job.url.clone();
    let company = job.company.clone();
    let title = job.title.clone();
    CooldownOffer {
        url,
        company,
        title,
        status: format!("cooldown:{}:{cooldown_until}", window.company),
        cooldown_until,
        job,
    }
}

fn apply_posting_age_filter(
    jobs: Vec<Job>,
    filter: Option<&PostingAgeFilter>,
) -> (Vec<Job>, usize, Vec<Job>) {
    let Some(filter) = filter else {
        return (jobs, 0, Vec::new());
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut rejected = 0;
    let mut rejected_jobs = Vec::new();
    for job in jobs {
        if filter.keeps(job.posted_at) {
            accepted.push(job);
        } else {
            rejected += 1;
            rejected_jobs.push(job);
        }
    }
    (accepted, rejected, rejected_jobs)
}

fn apply_salary_filter(jobs: Vec<Job>, filter: Option<&SalaryFilter>) -> (Vec<Job>, usize) {
    let Some(filter) = filter else {
        return (jobs, 0);
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut rejected = 0;
    for job in jobs {
        if filter.keeps(job.salary.as_ref()) {
            accepted.push(job);
        } else {
            rejected += 1;
        }
    }
    (accepted, rejected)
}

fn apply_workplace_filter(jobs: Vec<Job>, filter: Option<&WorkplaceFilter>) -> (Vec<Job>, usize) {
    let Some(filter) = filter else {
        return (jobs, 0);
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut rejected = 0;
    for job in jobs {
        if filter.keeps(job.workplace_type.as_deref()) {
            accepted.push(job);
        } else {
            rejected += 1;
        }
    }
    (accepted, rejected)
}

fn apply_location_filter(
    jobs: Vec<Job>,
    filter: Option<&location_filter::LocationFilter>,
) -> (Vec<Job>, usize, Vec<Job>) {
    let Some(filter) = filter else {
        return (jobs, 0, Vec::new());
    };
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut rejected = 0;
    let mut rejected_jobs = Vec::new();
    for job in jobs {
        let evidence = json!({
            "description": job.description,
            "workplaceType": job.workplace_type,
            "isRemote": job.is_remote,
        });
        if filter.keeps(&job.location, &job.url, &job.title, Some(&evidence)) {
            accepted.push(job);
        } else {
            rejected += 1;
            rejected_jobs.push(job);
        }
    }
    (accepted, rejected, rejected_jobs)
}

#[cfg(test)]
fn filtered_board_result(
    company: String,
    feed: Feed,
    found: FeedResult,
    filters: &ScanFilters<'_>,
) -> BoardResult {
    filtered_board_result_with_title_filter(
        company,
        feed,
        found,
        filters,
        &TitleFilter {
            positive: Vec::new(),
            negative: Vec::new(),
        },
    )
}

#[cfg(test)]
fn filtered_board_result_with_title_filter(
    company: String,
    feed: Feed,
    found: FeedResult,
    filters: &ScanFilters<'_>,
    title_filter: &TitleFilter,
) -> BoardResult {
    let declared_fields = ["title".to_owned()];
    filtered_board_result_with_fields(
        company,
        feed,
        found,
        filters,
        title_filter,
        &declared_fields,
        &HashMap::new(),
    )
}

#[cfg(test)]
fn filtered_board_result_with_fields(
    company: String,
    feed: Feed,
    found: FeedResult,
    filters: &ScanFilters<'_>,
    title_filter: &TitleFilter,
    declared_fields: &[String],
    field_filters: &HashMap<String, TitleFilter>,
) -> BoardResult {
    let suppression = ExploreDedup::default();
    filtered_board_result_with_context(
        company,
        feed,
        found,
        filters,
        BoardFilterContext {
            title_filter,
            declared_fields,
            field_filters,
            seen_urls: None,
            suppression: &suppression,
        },
    )
}

fn apply_blacklist_filter(
    jobs: Vec<Job>,
    board_name: &str,
    suppression: &ExploreDedup,
) -> (Vec<Job>, usize) {
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut filtered_blacklist = 0;
    for job in jobs {
        let company = if job.company.is_empty() {
            board_name
        } else {
            &job.company
        };
        if suppression.is_blacklisted(company, &job.url) {
            filtered_blacklist += 1;
        } else {
            accepted.push(job);
        }
    }
    (accepted, filtered_blacklist)
}

fn build_language_siblings(jobs: &[Job]) -> HashMap<String, Vec<PostingLanguageVariant>> {
    let mut siblings: HashMap<String, Vec<PostingLanguageVariant>> = HashMap::new();
    for job in jobs {
        siblings
            .entry(ExploreDedup::language_variant_key(&job.url))
            .or_default()
            .push(PostingLanguageVariant {
                language: job.language.clone(),
                title: job.title.clone(),
            });
    }
    siblings
}

fn apply_duplicate_url_filter(
    jobs: Vec<Job>,
    mut seen_urls: Option<&mut HashSet<String>>,
    suppression: &ExploreDedup,
    source: &str,
    language_siblings: &HashMap<String, Vec<PostingLanguageVariant>>,
    mut request_dedup: Option<&mut RequestFeedDedup>,
    cooldown_filter: Option<&ReApplyFilter>,
) -> (Vec<Job>, usize, usize, Vec<CooldownOffer>) {
    let direct_ats = matches!(
        source,
        "greenhouse" | "lever" | "ashby" | "zoho-recruit" | "smartrecruiters" | "bamboohr"
    );
    let cooldown_today =
        cooldown_filter.map(|filter| filter.today.unwrap_or_else(|| Local::now().date_naive()));
    let mut accepted = Vec::with_capacity(jobs.len());
    let mut filtered_duplicate_url = 0;
    let mut filtered_seen = 0;
    let mut cooldown_offers = Vec::new();
    for job in jobs {
        let variant_key = ExploreDedup::language_variant_key(&job.url);
        let siblings = language_siblings
            .get(&variant_key)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let seen_url = suppression.has_seen_posting_with_language(
            source,
            &job.url,
            job.language.as_deref(),
            &job.title,
            siblings,
        );
        if seen_url {
            filtered_seen += 1;
            continue;
        }

        let normalized_url = crate::posting_urls::normalize_url(&job.url);
        if normalized_url.as_ref().is_some_and(|key| {
            seen_urls
                .as_deref()
                .is_some_and(|seen_urls| seen_urls.contains(key))
        }) {
            filtered_duplicate_url += 1;
            continue;
        }

        let listing_key = job
            .listing_identity
            .as_ref()
            .and_then(listing_fingerprint::listing_key_from_value);
        if listing_key.as_deref().is_some_and(|key| {
            suppression.has_seen_listing_key(key)
                || request_dedup
                    .as_deref()
                    .is_some_and(|request_dedup| request_dedup.listing_keys.contains(key))
        }) {
            filtered_seen += 1;
            continue;
        }

        let seen_role = if direct_ats {
            if let Some(request_dedup) = request_dedup.as_deref() {
                suppression.has_seen_company_role_with_request(
                    &request_dedup.company_roles,
                    CompanyRoleCandidate {
                        company: &job.company,
                        title: &job.title,
                        location: &job.location,
                        requisition_id: job.requisition_id.as_deref(),
                        language: job.language.as_deref(),
                        url: &job.url,
                    },
                )
            } else {
                suppression.has_seen_company_role(
                    &job.company,
                    &job.title,
                    &job.location,
                    job.requisition_id.as_deref(),
                    job.language.as_deref(),
                    &job.url,
                )
            }
        } else {
            false
        };
        if seen_role {
            filtered_seen += 1;
            continue;
        }

        if let (Some(key), Some(seen_urls)) = (normalized_url, seen_urls.as_deref_mut()) {
            seen_urls.insert(key);
        }

        if let (Some(filter), Some(today)) = (cooldown_filter, cooldown_today)
            && let Some((window, cooldown_until)) = cooldown_match(&job, filter, today)
        {
            if let Some(key) = listing_key.as_ref()
                && let Some(request_dedup) = request_dedup.as_deref_mut()
            {
                request_dedup.listing_keys.insert(key.clone());
            }
            cooldown_offers.push(cooldown_offer(job, window, cooldown_until));
            continue;
        }

        if let Some(key) = listing_key
            && let Some(request_dedup) = request_dedup.as_deref_mut()
        {
            request_dedup.listing_keys.insert(key);
        }

        if direct_ats && let Some(request_dedup) = request_dedup.as_deref_mut() {
            suppression.record_request_company_role(
                &mut request_dedup.company_roles,
                CompanyRoleCandidate {
                    company: &job.company,
                    title: &job.title,
                    location: &job.location,
                    requisition_id: job.requisition_id.as_deref(),
                    language: job.language.as_deref(),
                    url: &job.url,
                },
            );
        }
        accepted.push(job);
    }
    (
        accepted,
        filtered_duplicate_url,
        filtered_seen,
        cooldown_offers,
    )
}

#[cfg(test)]
fn filtered_board_result_with_context(
    company: String,
    feed: Feed,
    found: FeedResult,
    filters: &ScanFilters<'_>,
    context: BoardFilterContext<'_>,
) -> BoardResult {
    filtered_board_result_with_request_roles(company, feed, found, filters, context, None)
}

fn filtered_board_result_with_request_roles(
    company: String,
    feed: Feed,
    found: FeedResult,
    filters: &ScanFilters<'_>,
    context: BoardFilterContext<'_>,
    request_dedup: Option<&mut RequestFeedDedup>,
) -> BoardResult {
    let BoardFilterContext {
        title_filter,
        declared_fields,
        field_filters,
        seen_urls,
        suppression,
    } = context;
    let found_count = found.jobs.len();
    let query_scope = found
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.query_scope.clone());
    let partial = found
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.partial.clone());
    let language_siblings = build_language_siblings(&found.jobs);
    let (jobs, filtered_blacklist) = apply_blacklist_filter(found.jobs, &company, suppression);
    let rescue_title_misses = filters
        .content
        .is_some_and(|filter| filter.rescue_title_misses);
    let trusted_jobs = apply_trust_filter(jobs, filters.trust);
    let (
        jobs,
        filtered_title,
        filtered_field,
        unavailable_filter_fields,
        passed_field_absent,
        rejected_title,
    ) = apply_declared_field_filters(
        trusted_jobs,
        declared_fields,
        title_filter,
        field_filters,
        rescue_title_misses,
    );
    let mut history_offers = rejected_title
        .into_iter()
        .map(|job| (job, "skipped_title".to_owned()))
        .collect::<Vec<_>>();
    let (jobs, filtered_tier) =
        apply_skip_tier_filter(jobs, filters.skip_tiers.unwrap_or_default());
    let (jobs, filtered_location, rejected_location) =
        apply_location_filter(jobs, filters.location);
    history_offers.extend(
        rejected_location
            .into_iter()
            .map(|job| (job, "skipped_location".to_owned())),
    );
    let (jobs, filtered_posting_age, rejected_age) =
        apply_posting_age_filter(jobs, filters.posting_age);
    history_offers.extend(
        rejected_age
            .into_iter()
            .map(|job| (job, "skipped_age".to_owned())),
    );
    let (jobs, filtered_salary) = apply_salary_filter(jobs, filters.salary);
    let (jobs, filtered_workplace) = apply_workplace_filter(jobs, filters.workplace);
    let (jobs, filtered_employment_type) =
        apply_employment_type_filter(jobs, filters.employment_type);
    let (jobs, filtered_agency, flagged_agency) =
        apply_staffing_agency_filter(jobs, filters.staffing_agency);
    let (jobs, filtered_content, filtered_title_rescue, rejected_title_rescue) =
        apply_content_filter(jobs, filters.content);
    history_offers.extend(
        rejected_title_rescue
            .into_iter()
            .map(|job| (job, "skipped_title".to_owned())),
    );
    let (jobs, filtered_country_eligibility) =
        apply_country_eligibility_filter(jobs, filters.country_eligibility);
    let (jobs, filtered_visa) = apply_visa_filter(jobs, filters.visa);
    let (jobs, filtered_duplicate_url, filtered_seen, cooldown_offers) = apply_duplicate_url_filter(
        jobs,
        seen_urls,
        suppression,
        feed.id(),
        &language_siblings,
        request_dedup,
        filters.cooldown,
    );
    let (jobs, rejected_experience) = if let Some(filter) = filters.experience {
        apply_listing_experience(jobs, filter)
    } else {
        (jobs, Vec::new())
    };
    history_offers.extend(
        rejected_experience
            .into_iter()
            .map(|job| (job, "skipped_experience".to_owned())),
    );
    BoardResult {
        company,
        provider: feed.id(),
        found: found_count,
        accepted: jobs.len(),
        filtered_seen,
        filtered_blacklist,
        filtered_duplicate_url,
        filtered_employment_type,
        filtered_posting_age,
        filtered_salary,
        filtered_workplace,
        filtered_country_eligibility,
        filtered_visa,
        filtered_agency,
        flagged_agency,
        filtered_field,
        passed_field_absent,
        filtered_content,
        filtered_title: filtered_title + filtered_title_rescue,
        filtered_location,
        filtered_tier,
        filtered_cooldown: cooldown_offers.len(),
        filtered_experience: 0,
        unavailable_filter_fields,
        cooldown_offers,
        history_offers,
        jobs,
        truncated: found.truncated,
        query_scope,
        partial,
    }
}

fn apply_listing_experience(
    jobs: Vec<Job>,
    filter: &experience_filter::ExperienceFilter,
) -> (Vec<Job>, Vec<Job>) {
    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    for mut job in jobs {
        let description = job
            .experience_text
            .as_deref()
            .or(job.description.as_deref());
        let verdict = experience_filter::listing_verdict(description, *filter);
        if filter.action == experience_filter::ExperienceAction::Drop && verdict.verdict == "out" {
            rejected.push(job);
        } else {
            job.years = Some(verdict);
            accepted.push(job);
        }
    }
    (accepted, rejected)
}

#[cfg(test)]
async fn apply_full_experience(
    result: &mut BoardResult,
    filter: experience_filter::ExperienceFilter,
    fetcher: Arc<dyn JsonFetcher>,
) {
    let cache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    apply_full_experience_all(std::slice::from_mut(result), filter, fetcher, cache).await;
}

async fn apply_full_experience_all(
    results: &mut [BoardResult],
    filter: experience_filter::ExperienceFilter,
    fetcher: Arc<dyn JsonFetcher>,
    ashby_cache: AshbyBoardCache,
) {
    let mut jobs = Vec::new();
    for (board_index, result) in results.iter_mut().enumerate() {
        for (job_index, job) in std::mem::take(&mut result.jobs).into_iter().enumerate() {
            jobs.push((board_index, job_index, job));
        }
    }
    let jobs = Arc::new(jobs);
    let count = jobs.len();
    let cursor = Arc::new(AtomicUsize::new(0));
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..filter.concurrency.min(count) {
        let jobs = Arc::clone(&jobs);
        let cursor = Arc::clone(&cursor);
        let fetcher = Arc::clone(&fetcher);
        let ashby_cache = Arc::clone(&ashby_cache);
        workers.spawn(async move {
            let mut annotations = Vec::new();
            loop {
                let index = cursor.fetch_add(1, Ordering::Relaxed);
                let Some((_, _, job)) = jobs.get(index) else {
                    break;
                };
                let fetched = match crate::jd_fetch::resolve_jd_request(&job.url) {
                    Some(request) => {
                        match fetch_jd_description(&request, &fetcher, &ashby_cache, None).await {
                            Ok(Some(text)) => Ok(Some(text)),
                            Ok(None) => Err(missing_jd_error(&request)),
                            Err(message) => Err(message),
                        }
                    }
                    None => Ok(None),
                };
                let (full_text, error) = match fetched {
                    Ok(text) => (text, None),
                    Err(message) => (None, Some(message)),
                };
                let listing_text = job
                    .experience_text
                    .as_deref()
                    .or(job.description.as_deref());
                let years = experience_filter::experience_verdict(
                    full_text.as_deref(),
                    listing_text,
                    error,
                    filter,
                );
                annotations.push((index, years));
            }
            annotations
        });
    }

    let mut annotations = (0..count).map(|_| None).collect::<Vec<_>>();
    while let Some(joined) = workers.join_next().await {
        if let Ok(values) = joined {
            for (index, years) in values {
                annotations[index] = Some(years);
            }
        }
    }
    let jobs = Arc::try_unwrap(jobs).unwrap_or_else(|jobs| jobs.as_ref().clone());
    let mut accepted_by_board = std::iter::repeat_with(Vec::new)
        .take(results.len())
        .collect::<Vec<Vec<Job>>>();
    let mut rejected_by_board = std::iter::repeat_with(Vec::new)
        .take(results.len())
        .collect::<Vec<Vec<Job>>>();
    let mut filtered_by_board = vec![0; results.len()];
    for (index, (board_index, _job_index, mut job)) in jobs.into_iter().enumerate() {
        let years = annotations[index].take().unwrap_or_else(|| {
            experience_filter::listing_verdict(
                job.experience_text
                    .as_deref()
                    .or(job.description.as_deref()),
                filter,
            )
        });
        if filter.action == experience_filter::ExperienceAction::Drop && years.verdict == "out" {
            filtered_by_board[board_index] += 1;
            job.years = Some(years);
            rejected_by_board[board_index].push(job);
        } else {
            job.years = Some(years);
            accepted_by_board[board_index].push(job);
        }
    }
    for (index, result) in results.iter_mut().enumerate() {
        result.filtered_experience += filtered_by_board[index];
        result.accepted = accepted_by_board[index].len();
        result.jobs = std::mem::take(&mut accepted_by_board[index]);
        result.history_offers.extend(
            std::mem::take(&mut rejected_by_board[index])
                .into_iter()
                .map(|job| (job, "skipped_experience".to_owned())),
        );
    }
}

type AshbyBoardCache =
    Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Result<Value, String>>>>>>;

/// Fetch a full JD through the same provider adapters and bounded public
/// transport used by feed experience enrichment. Only URLs recognized by the
/// native ATS resolver can reach this function.
pub(crate) async fn fetch_known_job_description(raw_url: &str) -> Result<Option<String>, String> {
    let request = crate::jd_fetch::resolve_jd_request(raw_url)
        .ok_or_else(|| "posting URL is not supported by a native ATS adapter".to_owned())?;
    let fetcher: Arc<dyn JsonFetcher> = Arc::new(ProductionJsonFetcher {
        timeout: Duration::from_secs(15),
        retry_transient: false,
    });
    let cache: AshbyBoardCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    fetch_jd_description(&request, &fetcher, &cache, Some(20_000)).await
}

async fn fetch_jd_description(
    request: &crate::jd_fetch::JdRequest,
    fetcher: &Arc<dyn JsonFetcher>,
    ashby_cache: &AshbyBoardCache,
    text_cap: Option<usize>,
) -> Result<Option<String>, String> {
    let response = match request.provider {
        crate::jd_fetch::JdProvider::UltiPro | crate::jd_fetch::JdProvider::ZohoRecruit => fetcher
            .fetch_text(&request.api_url)
            .await
            .map(|html| JsonFetchResponse {
                value: json!({"html": html}),
                status: 200,
                content_type: Some("text/html".to_owned()),
                age: None,
            }),
        crate::jd_fetch::JdProvider::Himalayas => {
            fetcher.fetch_with_metadata(&request.api_url).await
        }
        crate::jd_fetch::JdProvider::Ashby => {
            fetch_ashby_board(ashby_cache, fetcher, &request.api_url)
                .await
                .map(|value| JsonFetchResponse {
                    value,
                    status: 200,
                    content_type: Some("application/json".to_owned()),
                    age: None,
                })
        }
        crate::jd_fetch::JdProvider::WorkableShort => {
            match fetcher.redirect(&request.api_url).await {
                Ok(Some(location)) => {
                    let api_url = request.job_id.as_deref().and_then(|shortcode| {
                        crate::jd_fetch::workable_redirect_api_url(
                            &request.api_url,
                            shortcode,
                            &location,
                        )
                    });
                    if let Some(api_url) = api_url {
                        fetcher
                            .fetch(&api_url)
                            .await
                            .map(|value| JsonFetchResponse {
                                value,
                                status: 200,
                                content_type: Some("application/json".to_owned()),
                                age: None,
                            })
                    } else {
                        Err("Workable share link did not resolve to this posting".to_owned())
                    }
                }
                Ok(None) => Err("Workable share link did not redirect to a posting".to_owned()),
                Err(message) => Err(message),
            }
        }
        crate::jd_fetch::JdProvider::GreenhouseEmbedded => {
            match fetcher.redirect(&request.api_url).await {
                Ok(Some(location)) => {
                    let api_url = request.job_id.as_deref().and_then(|job_id| {
                        crate::jd_fetch::greenhouse_embed_redirect_api_url(
                            &request.api_url,
                            job_id,
                            &location,
                        )
                    });
                    if let Some(api_url) = api_url {
                        fetcher
                            .fetch(&api_url)
                            .await
                            .map(|value| JsonFetchResponse {
                                value,
                                status: 200,
                                content_type: Some("application/json".to_owned()),
                                age: None,
                            })
                    } else {
                        Err(
                            "Greenhouse embedded posting redirect did not resolve to this job"
                                .to_owned(),
                        )
                    }
                }
                Ok(None) => Err(
                    "Greenhouse embedded posting redirect did not resolve to this job".to_owned(),
                ),
                Err(message) => Err(message),
            }
        }
        _ => fetcher
            .fetch(&request.api_url)
            .await
            .map(|value| JsonFetchResponse {
                value,
                status: 200,
                content_type: Some("application/json".to_owned()),
                age: None,
            }),
    }?;
    let description = match (request.provider, text_cap) {
        (crate::jd_fetch::JdProvider::Himalayas, Some(cap)) => {
            crate::jd_fetch::description_for_himalayas_response_with_text_cap(
                request,
                &response.value,
                response.status,
                response.content_type.as_deref(),
                response.age.as_deref(),
                Some(cap),
            )
        }
        (crate::jd_fetch::JdProvider::Himalayas, None) => {
            crate::jd_fetch::description_for_himalayas_response(
                request,
                &response.value,
                response.status,
                response.content_type.as_deref(),
                response.age.as_deref(),
            )
        }
        (_, Some(cap)) => {
            crate::jd_fetch::description_for_with_text_cap(request, &response.value, Some(cap))
        }
        (_, None) => crate::jd_fetch::description_for(request, &response.value),
    };
    Ok(description)
}

fn missing_jd_error(request: &crate::jd_fetch::JdRequest) -> String {
    format!(
        "{} answered without {} for this posting",
        request.provider.id(),
        if request.provider == crate::jd_fetch::JdProvider::Himalayas {
            "a verified full JD"
        } else {
            "a JD"
        }
    )
}

async fn fetch_ashby_board(
    cache: &AshbyBoardCache,
    fetcher: &Arc<dyn JsonFetcher>,
    api_url: &str,
) -> Result<Value, String> {
    let cached = {
        let mut entries = cache.lock().await;
        entries
            .entry(api_url.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone()
    };
    cached
        .get_or_init(|| async { fetcher.fetch(api_url).await })
        .await
        .clone()
}

fn summarize_trust(results: &[BoardResult]) -> Option<TrustSummary> {
    let mut summary = TrustSummary {
        high: 0,
        medium: 0,
        low: 0,
        flags: BTreeMap::new(),
    };
    let mut found = false;
    for job in results.iter().flat_map(|board| &board.jobs) {
        found = true;
        match job.trust_level {
            Some("high") => summary.high += 1,
            Some("medium") => summary.medium += 1,
            Some("low") => summary.low += 1,
            _ => {}
        }
        for flag in job.trust_flags.iter().flatten() {
            *summary.flags.entry(flag.clone()).or_default() += 1;
        }
    }
    found.then_some(summary)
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

fn http_timeout() -> Duration {
    const MAX_TIMER_MS: u64 = 2_147_483_647;
    std::env::var("CAREER_OPS_HTTP_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| (1..=MAX_TIMER_MS).contains(value))
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(10))
}

#[cfg(test)]
async fn fetch_feed(
    feed: Feed,
    entry: &Value,
    fetch_json: &dyn JsonFetcher,
) -> Result<FeedResult, String> {
    fetch_feed_with_title_filter(feed, entry, fetch_json, None).await
}

async fn fetch_feed_with_title_filter(
    feed: Feed,
    entry: &Value,
    fetch_json: &dyn JsonFetcher,
    title_filter: Option<&TitleFilter>,
) -> Result<FeedResult, String> {
    match feed {
        Feed::Arbeitnow => {
            fetch_paged(feed, entry, 3, 100, fetch_json, |json, fallback| {
                normalize_arbeitnow_pages(json, fallback)
            })
            .await
        }
        Feed::FourDayWeek => fetch_fourdayweek(entry, fetch_json).await,
        Feed::Greenhouse => fetch_greenhouse(entry, fetch_json, title_filter).await,
        Feed::Lever => fetch_lever(entry, fetch_json).await,
        Feed::Ashby => fetch_ashby(entry, fetch_json).await,
        Feed::Himalayas => fetch_himalayas(entry, fetch_json).await,
        Feed::Remotive => {
            let json = fetch_json
                .fetch(
                    feed.fixed_endpoint()
                        .expect("Remotive has a fixed endpoint"),
                )
                .await?;
            normalize_remotive(&json, entry)
        }
        Feed::RemoteOk => {
            let json = fetch_json
                .fetch(
                    feed.fixed_endpoint()
                        .expect("RemoteOK has a fixed endpoint"),
                )
                .await?;
            normalize_remoteok(&json, entry)
        }
        Feed::WorkingNomads => {
            let json = fetch_json
                .fetch(
                    feed.fixed_endpoint()
                        .expect("Working Nomads has a fixed endpoint"),
                )
                .await?;
            normalize_workingnomads(&json, entry)
        }
        Feed::WeWorkRemotely => {
            let xml = fetch_json
                .fetch_feed_text(
                    feed.fixed_endpoint()
                        .expect("We Work Remotely has a fixed endpoint"),
                )
                .await?;
            Ok(normalize_weworkremotely(&xml, entry))
        }
        Feed::Jobspresso => {
            let xml = fetch_json
                .fetch_feed_text(&jobspresso_feed_url(entry))
                .await?;
            Ok(normalize_jobspresso(&xml))
        }
        Feed::WpJobManager => fetch_wp_job_manager(entry, fetch_json).await,
        Feed::Jobicy => fetch_jobicy(entry, fetch_json).await,
        Feed::RemoteCom => {
            let json = fetch_json
                .fetch(
                    feed.fixed_endpoint()
                        .expect("Remote.com has a fixed endpoint"),
                )
                .await?;
            normalize_remote_com(&json)
        }
        Feed::Tencent => fetch_tencent(entry, fetch_json).await,
        Feed::SmartRecruiters => fetch_smartrecruiters(entry, fetch_json).await,
        Feed::BambooHr => fetch_bamboohr(entry, fetch_json).await,
        Feed::CryptocurrencyJobs => {
            let xml = fetch_json
                .fetch_feed_text(
                    feed.fixed_endpoint()
                        .expect("CryptocurrencyJobs has a fixed endpoint"),
                )
                .await?;
            Ok(FeedResult {
                jobs: parse_cryptocurrencyjobs_rss(&xml),
                truncated: false,
                metadata: None,
            })
        }
        Feed::LaraJobs => {
            let xml = fetch_json
                .fetch_feed_text(
                    feed.fixed_endpoint()
                        .expect("LaraJobs has a fixed endpoint"),
                )
                .await?;
            let fallback_company = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or("LaraJobs");
            Ok(FeedResult {
                jobs: crate::larajobs::parse_feed(&xml, fallback_company)
                    .into_iter()
                    .map(|posting| Job {
                        title: posting.title,
                        url: posting.url,
                        company: posting.company,
                        location: posting.location,
                        posted_at: posting.posted_at,
                        ..Job::default()
                    })
                    .collect(),
                truncated: false,
                metadata: None,
            })
        }
        Feed::NoDesk => {
            let xml = fetch_json
                .fetch_feed_text(feed.fixed_endpoint().expect("NoDesk has a fixed endpoint"))
                .await?;
            let fallback_company = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or("NoDesk");
            Ok(FeedResult {
                jobs: crate::nodesk::parse_feed(&xml, fallback_company)
                    .into_iter()
                    .map(|posting| Job {
                        title: posting.title,
                        url: posting.url,
                        company: posting.company,
                        posted_at: posting.posted_at,
                        ..Job::default()
                    })
                    .collect(),
                truncated: false,
                metadata: None,
            })
        }
        Feed::ZohoRecruit => {
            let board_url = crate::zoho_recruit::board_url(entry)?;
            let html = fetch_json.fetch_feed_text(&board_url).await?;
            let company = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut listings = crate::zoho_recruit::parse_list_page(&html, &board_url, company)?;
            let (fetch_details, detail_limit) = crate::zoho_recruit::detail_config(entry);
            if fetch_details {
                for index in 0..listings.len().min(detail_limit) {
                    if index > 0 {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    let url = listings[index].url.clone();
                    if let Ok(detail_html) = fetch_json.fetch_feed_text(&url).await {
                        crate::zoho_recruit::enrich_detail(&mut listings[index], &detail_html);
                    }
                }
            }
            Ok(FeedResult {
                jobs: listings
                    .into_iter()
                    .map(|listing| Job {
                        title: listing.title,
                        url: listing.url,
                        company: listing.company,
                        location: listing.location,
                        description: listing.description,
                        posted_at: listing.posted_at,
                        external_id: listing.external_id,
                        salary: listing.salary,
                        ..Job::default()
                    })
                    .collect(),
                truncated: false,
                metadata: None,
            })
        }
    }
}

async fn fetch_lever(entry: &Value, fetch_json: &dyn JsonFetcher) -> Result<FeedResult, String> {
    let api_url = lever_resolve_api_url(entry)?;
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let timeout = greenhouse_entry_timeout(entry).unwrap_or(LEVER_TIMEOUT);
    let response_cap = greenhouse_entry_max_bytes(entry);
    let full_response_cap = response_cap.unwrap_or(MAX_RESPONSE_BYTES);
    let page_response_cap = response_cap.unwrap_or(LEVER_PAGE_BYTES);

    let (postings, partial_reason) = match fetch_json
        .fetch_lever_json(&api_url, timeout, full_response_cap, false)
        .await
    {
        Ok(response) => {
            let postings = lever_postings_array(response, name, "")?;
            (postings, None)
        }
        Err(LeverJsonFetchError::TooLarge) => {
            read_lever_pages(&api_url, name, timeout, page_response_cap, fetch_json).await?
        }
        Err(LeverJsonFetchError::Request(error)) => return Err(error),
    };

    Ok(lever_feed_result(postings, name, &api_url, partial_reason))
}

async fn fetch_ashby(entry: &Value, fetch_json: &dyn JsonFetcher) -> Result<FeedResult, String> {
    let company = entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if entry.pointer("/ashby/embed").is_some_and(js_truthy) {
        let slug = ashby_resolve_embed_slug(entry).ok_or_else(|| {
            format!(
                "ashby: cannot derive the board slug for {company} — set ashby.board or a jobs.ashbyhq.com careers_url"
            )
        })?;
        return fetch_ashby_embed(company, &slug, fetch_json).await;
    }

    let api_url = ashby_resolve_api_url(entry)?;
    let api_slug = ashby_api_board_slug(&api_url);
    let response = match fetch_json
        .fetch_ashby_json(&api_url, ASHBY_TIMEOUT, ASHBY_MAX_BYTES)
        .await
    {
        Ok(response) => response,
        Err(AshbyJsonFetchError::TooLarge) => {
            let slug = match api_slug.as_deref() {
                Some(slug) => Some(decode_uri_component(slug)?),
                None => ashby_resolve_embed_slug(entry),
            }
            .ok_or_else(|| {
                format!(
                    "ashby: cannot derive the board slug for {company} — set ashby.board or a jobs.ashbyhq.com careers_url"
                )
            })?;
            return fetch_ashby_embed(company, &slug, fetch_json).await;
        }
        Err(AshbyJsonFetchError::Request(error)) => return Err(error),
    };

    let Some(jobs) = response.get("jobs").and_then(Value::as_array) else {
        let got = response
            .as_object()
            .map(|object| object.keys().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_else(|| json_type(&response).to_owned());
        return Err(format!(
            "ashby: unexpected response for {company} — expected jobs[], got: [{got}]"
        ));
    };
    Ok(FeedResult {
        jobs: jobs
            .iter()
            .filter_map(|job| normalize_ashby_job(job, company, api_slug.as_deref(), false))
            .collect(),
        truncated: false,
        metadata: None,
    })
}

async fn fetch_ashby_embed(
    company: &str,
    slug: &str,
    fetch_json: &dyn JsonFetcher,
) -> Result<FeedResult, String> {
    let url = ashby_embed_url(slug);
    let html = fetch_json
        .fetch_ashby_embed(&url, ASHBY_TIMEOUT, ASHBY_MAX_BYTES)
        .await?;
    let Some(parsed) = crate::explore::parse_ashby_embed_postings(&html)? else {
        return Err(format!(
            "ashby: no job board at {url} — the slug does not exist (jobBoard: null)"
        ));
    };
    Ok(FeedResult {
        jobs: parsed
            .postings
            .iter()
            .filter(|posting| {
                parsed
                    .invalid_surrogate_marker
                    .as_ref()
                    .is_none_or(|marker| {
                        !coerce_id(posting.get("id")).is_some_and(|id| id.contains(marker))
                    })
            })
            .filter_map(|posting| normalize_ashby_job(posting, company, Some(slug), true))
            .filter(|job| !job.title.is_empty() && !job.url.is_empty())
            .collect(),
        truncated: false,
        metadata: None,
    })
}

fn ashby_embed_url(slug: &str) -> String {
    format!(
        "https://jobs.ashbyhq.com/{}?embed=js",
        encode_uri_component(slug)
    )
}

fn normalize_ashby_job(
    value: &Value,
    company: &str,
    board_slug: Option<&str>,
    embed: bool,
) -> Option<Job> {
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let url = if embed {
        let id = coerce_id(value.get("id"))?;
        let slug = board_slug?;
        format!(
            "https://jobs.ashbyhq.com/{}/{}",
            encode_uri_component(slug),
            encode_uri_component(&id)
        )
    } else {
        value
            .get("jobUrl")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let location_field = if embed { "locationName" } else { "location" };
    let mut formatted_locations = Vec::new();
    ashby_push_text(&mut formatted_locations, value.get(location_field));
    if !embed {
        ashby_append_address(&mut formatted_locations, value.get("address"), true);
    }
    let secondary_locations = value
        .get("secondaryLocations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut locations = Vec::new();
    if let Some(primary) = value
        .get(location_field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|place| !place.is_empty() && !greenhouse_work_model_only(place))
    {
        ashby_push_unique(&mut locations, primary);
    }
    for secondary in &secondary_locations {
        if let Some(place) = secondary
            .get(if embed { "locationName" } else { "location" })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|place| !place.is_empty() && !greenhouse_work_model_only(place))
        {
            ashby_push_unique(&mut locations, place);
        }
    }
    for secondary in &secondary_locations {
        ashby_push_text(
            &mut formatted_locations,
            secondary.get(if embed { "locationName" } else { "location" }),
        );
        if !embed {
            ashby_append_address(&mut formatted_locations, secondary.get("address"), false);
        }
    }
    let raw_workplace = value.get("workplaceType").and_then(Value::as_str);
    let workplace_value = raw_workplace.map(str::trim).unwrap_or_default();
    let remote = if workplace_value.is_empty() {
        value.get("isRemote") == Some(&Value::Bool(true))
    } else {
        workplace_value.eq_ignore_ascii_case("remote")
    };
    if remote
        && !formatted_locations
            .iter()
            .any(|place| ashby_has_whole_word(place, "remote"))
    {
        formatted_locations.push("Remote".to_owned());
    }
    let workplace_type = raw_workplace
        .and_then(normalize_workplace_type)
        .map(str::to_owned);
    let employment_type = value
        .get("employmentType")
        .and_then(|raw| normalize_employment_type(raw));
    let department = value
        .get("department")
        .and_then(Value::as_str)
        .map(greenhouse_source_label)
        .filter(|label| !label.is_empty());
    let team = value
        .get("team")
        .and_then(Value::as_str)
        .map(greenhouse_source_label)
        .filter(|label| !label.is_empty());
    let identity_id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty());
    let listing_identity = (!embed)
        .then(|| {
            board_slug
                .filter(|slug| !slug.is_empty())
                .zip(identity_id)
                .map(|(slug, posting_id)| {
                    json!({
                        "ats_provider":"ashby",
                        "board_slug":slug,
                        "posting_id":posting_id
                    })
                })
        })
        .flatten();

    Some(Job {
        title,
        url,
        company: company.to_owned(),
        location: formatted_locations.join(" · "),
        description: (!embed).then(|| {
            value
                .get("descriptionPlain")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        }),
        posted_at: (!embed)
            .then(|| {
                value
                    .get("publishedAt")
                    .and_then(Value::as_str)
                    .and_then(parse_epoch_ms_local)
            })
            .flatten(),
        locations: (!locations.is_empty()).then_some(locations),
        external_id: (!embed).then(|| coerce_id(value.get("id"))).flatten(),
        listing_identity,
        department,
        team,
        employment_type,
        workplace_type,
        salary: (!embed)
            .then(|| ashby_salary(value.get("compensation")))
            .flatten(),
        ..Job::default()
    })
}

fn ashby_push_text(parts: &mut Vec<String>, value: Option<&Value>) {
    if let Some(value) = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        ashby_push_unique(parts, value);
    }
}

fn ashby_push_unique(parts: &mut Vec<String>, value: &str) {
    if !parts.iter().any(|existing| existing == value) {
        parts.push(value.to_owned());
    }
}

fn ashby_append_address(parts: &mut Vec<String>, address: Option<&Value>, primary: bool) {
    let Some(postal) = address.and_then(|value| value.get("postalAddress")) else {
        return;
    };
    for key in ["addressLocality", "addressCountry"] {
        let Some(value) = postal
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if primary
            && key == "addressCountry"
            && parts.iter().any(|part| ashby_has_whole_word(part, value))
        {
            continue;
        }
        ashby_push_unique(parts, value);
    }
}

fn ashby_has_whole_word(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let folded = text.to_lowercase();
    let needle = needle.to_lowercase();
    folded.match_indices(&needle).any(|(start, matched)| {
        let end = start + matched.len();
        let before_is_word = folded[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        let after_is_word = folded[end..]
            .chars()
            .next()
            .is_some_and(char::is_alphanumeric);
        !before_is_word && !after_is_word
    })
}

fn ashby_salary(value: Option<&Value>) -> Option<Salary> {
    const INTERVALS: [(&str, f64); 10] = [
        ("1 HOUR", 2_080.0),
        ("1 DAY", 260.0),
        ("1 WEEK", 52.0),
        ("2 WEEK", 26.0),
        ("0.5 MONTH", 24.0),
        ("1 MONTH", 12.0),
        ("2 MONTH", 6.0),
        ("3 MONTH", 4.0),
        ("6 MONTH", 2.0),
        ("1 YEAR", 1.0),
    ];
    let compensation = value?;
    if compensation.is_null() || compensation == &Value::Bool(false) {
        return None;
    }
    let components = compensation
        .get("compensationTiers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tier| tier.get("components").and_then(Value::as_array))
        .flatten()
        .collect::<Vec<_>>();
    let (source, nested) = if components.is_empty() {
        (compensation, false)
    } else {
        let salary_components = components
            .into_iter()
            .filter(|component| {
                component
                    .get("compensationType")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("salary"))
            })
            .filter(|component| {
                ashby_number(component.get("minValue")).is_some()
                    || ashby_number(component.get("maxValue")).is_some()
            })
            .filter(|component| {
                component
                    .get("interval")
                    .and_then(Value::as_str)
                    .is_some_and(|interval| INTERVALS.iter().any(|(known, _)| interval == *known))
            })
            .collect::<Vec<_>>();
        let mut selected: Option<&Value> = None;
        for component in salary_components {
            let span = |component: &Value| {
                let min = ashby_number(component.get("minValue"));
                let max = ashby_number(component.get("maxValue"));
                (max.or(min).unwrap_or(0.0)) - (min.or(max).unwrap_or(0.0))
            };
            if selected.is_none_or(|best| span(component) > span(best)) {
                selected = Some(component);
            }
        }
        let source = selected?;
        (source, true)
    };
    let interval_value = if nested {
        source.get("interval")
    } else {
        compensation.get("interval")
    };
    let raw_interval = if nested || interval_value.is_some_and(js_truthy) {
        interval_value?.as_str()?
    } else {
        "1 YEAR"
    };
    let multiplier = INTERVALS
        .iter()
        .find_map(|(interval, multiplier)| (*interval == raw_interval).then_some(*multiplier))?;
    let min_raw = source
        .get("minValue")
        .filter(|value| !value.is_null())
        .or_else(|| compensation.get("minValue"));
    let max_raw = source
        .get("maxValue")
        .filter(|value| !value.is_null())
        .or_else(|| compensation.get("maxValue"));
    let min_value = ashby_number(min_raw);
    let max_value = ashby_number(max_raw);
    if min_value.unwrap_or(0.0) <= 0.0 && max_value.unwrap_or(0.0) <= 0.0 {
        return None;
    }
    let annual_min = min_value.map(|number| number * multiplier);
    let annual_max = max_value.map(|number| number * multiplier);
    if annual_min.is_none() && annual_max.is_none() {
        return None;
    }
    let resolved_min = annual_min.or(annual_max)?;
    let resolved_max = annual_max.or(annual_min)?;
    let (min, max) = (
        resolved_min.min(resolved_max),
        resolved_min.max(resolved_max),
    );
    let currency = source
        .get("currencyCode")
        .filter(|value| !value.is_null())
        .or_else(|| source.get("currency").filter(|value| !value.is_null()))
        .or_else(|| compensation.get("currency"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_uppercase();
    let period = match raw_interval {
        "1 HOUR" => Some("hour"),
        "1 DAY" => Some("day"),
        "1 WEEK" => Some("week"),
        "1 MONTH" => Some("month"),
        "1 YEAR" => Some("year"),
        _ => None,
    };
    let posted = period.map(|_| PostedSalary {
        min: min_value
            .zip(max_value)
            .map(|(min, max)| Some(min.min(max)))
            .unwrap_or(min_value),
        max: min_value
            .zip(max_value)
            .map(|(min, max)| Some(min.max(max)))
            .unwrap_or(max_value),
    });
    Some(Salary {
        min,
        max,
        currency: Some(currency),
        period,
        posted,
    })
}

fn ashby_number(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(value) if !value.trim().is_empty() => {
            let trimmed = value.trim();
            if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u64::from_str_radix(hex, 16).ok()? as f64
            } else if let Some(binary) = trimmed
                .strip_prefix("0b")
                .or_else(|| trimmed.strip_prefix("0B"))
            {
                u64::from_str_radix(binary, 2).ok()? as f64
            } else if let Some(octal) = trimmed
                .strip_prefix("0o")
                .or_else(|| trimmed.strip_prefix("0O"))
            {
                u64::from_str_radix(octal, 8).ok()? as f64
            } else {
                trimmed.parse::<f64>().ok()?
            }
        }
        _ => return None,
    };
    (number.is_finite() && number >= 0.0).then_some(number)
}

fn lever_feed_result(
    postings: Vec<Value>,
    company: &str,
    api_url: &str,
    partial_reason: Option<&'static str>,
) -> FeedResult {
    let board_slug = lever_board_slug(api_url);
    let jobs = postings
        .iter()
        .map(|posting| normalize_lever_posting(posting, company, board_slug.as_deref()))
        .collect::<Vec<_>>();
    let metadata = partial_reason.map(|reason| FeedMetadata {
        query_scope: None,
        partial: Some(PartialBoardRead {
            reason,
            fetched: jobs.len(),
            total: None,
        }),
    });
    FeedResult {
        truncated: partial_reason.is_some(),
        jobs,
        metadata,
    }
}

async fn read_lever_pages(
    api_url: &str,
    name: &str,
    timeout: Duration,
    max_bytes: usize,
    fetch_json: &dyn JsonFetcher,
) -> Result<(Vec<Value>, Option<&'static str>), String> {
    read_lever_pages_with_limits(
        api_url,
        name,
        timeout,
        max_bytes,
        fetch_json,
        LeverPageLimits {
            max_postings: LEVER_MAX_POSTINGS,
            max_requests: LEVER_MAX_REQUESTS,
            max_total_bytes: LEVER_TOTAL_BYTES,
            page_delay: LEVER_PAGE_DELAY,
        },
    )
    .await
}

async fn read_lever_pages_with_limits(
    api_url: &str,
    name: &str,
    timeout: Duration,
    max_bytes: usize,
    fetch_json: &dyn JsonFetcher,
    limits: LeverPageLimits,
) -> Result<(Vec<Value>, Option<&'static str>), String> {
    let LeverPageLimits {
        max_postings,
        max_requests,
        max_total_bytes,
        page_delay,
    } = limits;
    let mut postings = Vec::new();
    let mut page_size = LEVER_PAGE_SIZE;
    let mut requests = 0usize;
    let mut total_bytes = 0usize;
    let mut last_page_full = false;
    let mut ended = false;
    let mut partial_reason = None;

    while postings.len() < max_postings && requests < max_requests {
        if requests > 0 {
            tokio::time::sleep(page_delay).await;
        }
        let skip = postings.len();
        let limit = page_size.min(max_postings - skip);
        let page_url = lever_page_url(api_url, limit, skip)?;
        requests += 1;

        let response = match fetch_json
            .fetch_lever_json(&page_url, timeout, max_bytes, true)
            .await
        {
            Ok(response) => response,
            Err(LeverJsonFetchError::TooLarge)
                if page_size > LEVER_MIN_PAGE_SIZE && requests < max_requests =>
            {
                page_size = (page_size / 2).max(LEVER_MIN_PAGE_SIZE);
                continue;
            }
            Err(LeverJsonFetchError::TooLarge) if skip == 0 => {
                return Err(format!("HTTP response exceeded maxBytes ({max_bytes})"));
            }
            Err(LeverJsonFetchError::Request(error)) if skip == 0 => return Err(error),
            Err(_) => {
                partial_reason = Some("fetch-error");
                break;
            }
        };
        let page = lever_postings_array(response, name, &format!(" for skip={skip}"))?;
        if page.len() > limit {
            return Err(format!(
                "lever: {name} returned {} postings for limit={limit}",
                page.len()
            ));
        }
        if page.is_empty() {
            last_page_full = false;
            ended = true;
            break;
        }

        let page_bytes = serde_json::to_vec(&page)
            .map_err(|error| format!("lever: could not measure response page: {error}"))?
            .len();
        if total_bytes.saturating_add(page_bytes) > max_total_bytes {
            partial_reason = Some("cap");
            break;
        }
        let count = page.len();
        total_bytes += page_bytes;
        postings.extend(page);
        last_page_full = count == limit;
        if !last_page_full {
            ended = true;
            break;
        }
        if total_bytes >= max_total_bytes {
            partial_reason = Some("cap");
            break;
        }
    }

    if !ended
        && partial_reason.is_none()
        && postings.len() < max_postings
        && requests >= max_requests
    {
        partial_reason = Some("cap");
    }
    if last_page_full && postings.len() >= max_postings {
        partial_reason = Some("cap");
    }
    Ok((postings, partial_reason))
}

fn lever_page_url(api_url: &str, limit: usize, skip: usize) -> Result<String, String> {
    let mut url = Url::parse(api_url).map_err(|error| error.to_string())?;
    let mut pairs = url
        .query_pairs()
        .filter(|(key, _)| key != "limit" && key != "skip")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    pairs.push(("limit".to_owned(), limit.to_string()));
    pairs.push(("skip".to_owned(), skip.to_string()));
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(pairs);
    Ok(url.into())
}

fn lever_postings_array(
    value: Value,
    name: &str,
    page_context: &str,
) -> Result<Vec<Value>, String> {
    value.as_array().cloned().ok_or_else(|| {
        if page_context.is_empty() {
            let got = match &value {
                Value::Object(object) => object.keys().cloned().collect::<Vec<_>>().join(", "),
                Value::Null => "null".to_owned(),
                _ => json_type(&value).to_owned(),
            };
            format!(
                "lever: unexpected response for {name} — expected an array of postings, got: [{got}]"
            )
        } else {
            format!(
                "lever: {name} returned a non-array page ({}){page_context}",
                json_type(&value)
            )
        }
    })
}

fn lever_board_slug(api_url: &str) -> Option<String> {
    let url = Url::parse(api_url).ok()?;
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    (segments.len() == 3 && segments[0] == "v0" && segments[1] == "postings")
        .then(|| segments[2].to_owned())
        .filter(|slug| !slug.is_empty())
}

fn normalize_lever_posting(value: &Value, company: &str, board_slug: Option<&str>) -> Job {
    let categories = value.get("categories").unwrap_or(&Value::Null);
    let raw_places = lever_raw_places(categories);
    let remote = value
        .get("workplaceType")
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("remote"));
    let mut location_places = raw_places.clone();
    if remote
        && !location_places
            .iter()
            .any(|place| lever_has_remote_word(place))
    {
        location_places.push("Remote".to_owned());
    }
    let locations = raw_places
        .iter()
        .filter(|place| !greenhouse_work_model_only(place))
        .cloned()
        .collect::<Vec<_>>();
    let description_text = lever_description(value);
    let experience_text = (!description_text.is_empty())
        .then(|| experience_filter::cap_description(&description_text));
    let id = value.get("id");
    let identity_id = id
        .and_then(Value::as_str)
        .filter(|value| lever_identity_part(value));
    let safe_board_slug = board_slug.filter(|value| lever_identity_part(value));
    let listing_identity = safe_board_slug.zip(identity_id).map(|(slug, posting_id)| {
        json!({
            "ats_provider":"lever",
            "board_slug":slug,
            "posting_id":posting_id
        })
    });
    let salary = lever_salary(value.get("salaryRange"));
    Job {
        title: value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        url: value
            .get("hostedUrl")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        company: company.to_owned(),
        location: location_places.join("; "),
        description: Some(description_text),
        experience_text,
        posted_at: value
            .get("createdAt")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .map(|value| value as i64),
        country: nonempty_trimmed(value.get("country")),
        locations: (!locations.is_empty()).then_some(locations),
        external_id: coerce_id(id),
        listing_identity,
        department: categories
            .get("department")
            .and_then(Value::as_str)
            .map(greenhouse_source_label)
            .filter(|value| !value.is_empty()),
        team: categories
            .get("team")
            .and_then(Value::as_str)
            .map(greenhouse_source_label)
            .filter(|value| !value.is_empty()),
        employment_type: categories
            .get("commitment")
            .and_then(normalize_employment_type),
        workplace_type: value
            .get("workplaceType")
            .and_then(Value::as_str)
            .and_then(normalize_workplace_type)
            .map(str::to_owned),
        salary,
        ..Job::default()
    }
}

fn lever_identity_part(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
}

fn lever_raw_places(categories: &Value) -> Vec<String> {
    let mut places = Vec::new();
    if let Some(primary) = nonempty_trimmed(categories.get("location")) {
        places.push(primary);
    }
    if let Some(additional) = categories.get("allLocations").and_then(Value::as_array) {
        for place in additional.iter().filter_map(Value::as_str).map(str::trim) {
            if !place.is_empty()
                && !places
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(place))
            {
                places.push(place.to_owned());
            }
        }
    }
    places
}

fn lever_has_remote_word(value: &str) -> bool {
    let chars = value.chars().collect::<Vec<_>>();
    chars.windows(6).enumerate().any(|(index, window)| {
        if !window
            .iter()
            .zip("remote".chars())
            .all(|(left, right)| left.eq_ignore_ascii_case(&right))
        {
            return false;
        }
        let word_character =
            |character: char| character.is_alphanumeric() || is_combining_mark(character);
        let before = index.checked_sub(1).and_then(|index| chars.get(index));
        let after = chars.get(index + window.len());
        before.is_none_or(|character| !word_character(*character))
            && after.is_none_or(|character| !word_character(*character))
    })
}

fn lever_description(value: &Value) -> String {
    let string = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let intro = string(value.get("descriptionPlain")).unwrap_or_else(|| {
        value
            .get("description")
            .and_then(Value::as_str)
            .map(html_to_text_unbounded)
            .unwrap_or_default()
    });
    let lists = value
        .get("lists")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|list| {
            let label = string(list.get("text"));
            let content = list
                .get("content")
                .and_then(Value::as_str)
                .map(html_to_text_unbounded)
                .filter(|value| !value.is_empty());
            match (label, content) {
                (Some(label), Some(content)) => format!("{label}\n{content}"),
                (Some(label), None) => label,
                (None, Some(content)) => content,
                (None, None) => String::new(),
            }
        })
        .filter(|value| !value.is_empty());
    let closing = string(value.get("additionalPlain")).unwrap_or_else(|| {
        value
            .get("additional")
            .and_then(Value::as_str)
            .map(html_to_text_unbounded)
            .unwrap_or_default()
    });
    std::iter::once(intro)
        .chain(lists)
        .chain(std::iter::once(closing))
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn lever_salary(value: Option<&Value>) -> Option<Salary> {
    let range = value?;
    let interval = range.get("interval")?.as_str()?;
    let multiplier = match interval {
        "per-hour-wage" => 2_080.0,
        "per-day-wage" => 260.0,
        "per-week-wage" => 52.0,
        "per-month-salary" => 12.0,
        "per-year-salary" => 1.0,
        _ => return None,
    };
    let bound = |key: &str| {
        range
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    let raw_min = bound("min");
    let raw_max = bound("max");
    if raw_min.unwrap_or(0.0) <= 0.0 && raw_max.unwrap_or(0.0) <= 0.0 {
        return None;
    }
    let annualized_min = raw_min.map(|value| value * multiplier);
    let annualized_max = raw_max.map(|value| value * multiplier);
    let min = annualized_min.or(annualized_max)?;
    let max = annualized_max.or(annualized_min)?;
    let currency = range
        .get("currency")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_uppercase();
    Some(Salary {
        min: min.min(max),
        max: min.max(max),
        currency: Some(currency),
        period: Some("year"),
        posted: Some(PostedSalary {
            min: raw_min,
            max: raw_max,
        }),
    })
}

async fn fetch_greenhouse(
    entry: &Value,
    fetch_json: &dyn JsonFetcher,
    title_filter: Option<&TitleFilter>,
) -> Result<FeedResult, String> {
    let api_url = greenhouse_resolve_api_url(entry)?;
    let content_url = greenhouse_url_with_content(&api_url, Some("true"))?;
    let timeout = greenhouse_entry_timeout(entry);
    let max_bytes = greenhouse_entry_max_bytes(entry);
    let (mut response, bodies_inline) = match fetch_json
        .fetch_greenhouse_list(&content_url, timeout, max_bytes)
        .await
    {
        Ok(response) => (response, true),
        Err(error) if error.contains("exceeded maxBytes") => {
            let list_url = greenhouse_url_with_content(&api_url, None)?;
            (
                fetch_json
                    .fetch_greenhouse_list(&list_url, timeout, max_bytes)
                    .await?,
                false,
            )
        }
        Err(error) => return Err(error),
    };
    let company = entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let detail_limit = greenhouse_detail_limit(entry);
    let mut detail_tried = HashSet::new();
    if !bodies_inline {
        if entry.pointer("/greenhouse/fetchDetails") == Some(&Value::Bool(true))
            && let Some(title_filter) = title_filter
            && greenhouse_board_slug(&api_url).is_some()
        {
            let candidates = response
                .get("jobs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
                .filter_map(|(index, job)| {
                    let title = job.get("title")?.as_str()?;
                    if title_filter.decide(title, false).0 != TitleDecision::Match {
                        return None;
                    }
                    let id = job.get("id")?;
                    let id_key = greenhouse_job_id_key(Some(id))?;
                    let id_value = greenhouse_detail_id(id)?;
                    Some((index, id_key, id_value))
                })
                .take(detail_limit)
                .collect::<Vec<_>>();
            for (attempt, (index, id_key, id_value)) in candidates.into_iter().enumerate() {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                let Some(detail_url) = greenhouse_detail_url(&api_url, &id_value) else {
                    continue;
                };
                detail_tried.insert(id_key);
                if let Ok(detail) = fetch_json
                    .fetch_greenhouse_detail(&detail_url, timeout, max_bytes)
                    .await
                    && let Some(job) = response
                        .get_mut("jobs")
                        .and_then(Value::as_array_mut)
                        .and_then(|jobs| jobs.get_mut(index))
                {
                    if let Some(content) = detail.get("content").and_then(Value::as_str) {
                        job["content"] = Value::String(content.to_owned());
                    }
                    if let Some(offices) = detail.get("offices").and_then(Value::as_array) {
                        job["offices"] = Value::Array(offices.clone());
                    }
                }
            }
        }

        if let Some(title_filter) = title_filter
            && greenhouse_board_slug(&api_url).is_some()
        {
            let cityless = response
                .get("jobs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|job| {
                    let title_matches =
                        job.get("title")
                            .and_then(Value::as_str)
                            .is_some_and(|title| {
                                title_filter.decide(title, false).0 == TitleDecision::Match
                            });
                    let location = job
                        .get("location")
                        .and_then(|location| location.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    title_matches
                        && greenhouse_work_model_only(location)
                        && job.get("offices").and_then(Value::as_array).is_none()
                })
                .count();
            if cityless > 0 && cityless <= detail_limit {
                let candidates = response
                    .get("jobs")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .filter_map(|(index, job)| {
                        let title = job.get("title")?.as_str()?;
                        if title_filter.decide(title, false).0 != TitleDecision::Match {
                            return None;
                        }
                        let location = job
                            .get("location")
                            .and_then(|location| location.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !greenhouse_work_model_only(location)
                            || job.get("offices").and_then(Value::as_array).is_some()
                        {
                            return None;
                        }
                        let id = job.get("id")?;
                        let id_key = greenhouse_job_id_key(Some(id))?;
                        let id_value = greenhouse_detail_id(id)?;
                        Some((index, id_key, id_value))
                    })
                    .collect::<Vec<_>>();
                let mut attempted = 0;
                for (index, id_key, id_value) in candidates {
                    if detail_tried.contains(&id_key) {
                        continue;
                    }
                    let Some(detail_url) = greenhouse_detail_url(&api_url, &id_value) else {
                        continue;
                    };
                    if attempted > 0 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    attempted += 1;
                    detail_tried.insert(id_key);
                    if let Ok(detail) = fetch_json
                        .fetch_greenhouse_detail(&detail_url, timeout, max_bytes)
                        .await
                        && let Some(offices) = detail.get("offices").and_then(Value::as_array)
                        && let Some(job) = response
                            .get_mut("jobs")
                            .and_then(Value::as_array_mut)
                            .and_then(|jobs| jobs.get_mut(index))
                    {
                        job["offices"] = Value::Array(offices.clone());
                    }
                }
            }
        }
    }
    let office_map = if !bodies_inline && greenhouse_needs_office_map(&response, title_filter) {
        if let Some(offices_url) = greenhouse_offices_url(&api_url) {
            fetch_json
                .fetch_greenhouse_offices(&offices_url)
                .await
                .ok()
                .map(|offices| greenhouse_office_map(&offices))
        } else {
            None
        }
    } else {
        None
    };
    let jobs = normalize_greenhouse_jobs(&response, company, &api_url, office_map.as_ref())?;
    let truncated = !bodies_inline && jobs.iter().any(|job| job.description.is_none());
    Ok(FeedResult {
        jobs,
        truncated,
        metadata: None,
    })
}

struct SmartRecruitersPosting {
    job: Job,
    detail_id: Option<String>,
}

fn bamboohr_tenant(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let raw_host = url.host_str()?;
    let host = raw_host
        .strip_suffix('.')
        .unwrap_or(raw_host)
        .to_ascii_lowercase();
    let tenant = host.strip_suffix(".bamboohr.com")?;
    if tenant.is_empty()
        || !tenant.as_bytes()[0].is_ascii_alphanumeric()
        || !tenant
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(tenant.to_owned())
}

pub(crate) fn bamboohr_origin_from_url(raw: &str) -> Option<String> {
    bamboohr_tenant(raw).map(|tenant| format!("https://{tenant}.bamboohr.com"))
}

pub(crate) fn bamboohr_resolve_origin(entry: &Value) -> Option<String> {
    let api = entry.get("api").and_then(Value::as_str).unwrap_or_default();
    let careers = entry
        .get("careers_url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let raw = if !api.is_empty() { api } else { careers };
    if raw.is_empty() {
        return None;
    }
    bamboohr_origin_from_url(raw)
}

fn bamboohr_list_url(origin: &str) -> String {
    format!("{}/careers/list", origin.trim_end_matches('/'))
}

fn bamboohr_embed_url(origin: &str) -> String {
    format!("{origin}/jobs/embed2.php?version=1.0.0&format=json")
}

pub(crate) fn bamboohr_marketing_redirect(location: Option<&str>) -> bool {
    let Some(location) = location else {
        return false;
    };
    let Ok(url) = Url::parse(location) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(url.host_str(), Some("bamboohr.com" | "www.bamboohr.com"))
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
}

async fn fetch_bamboohr(entry: &Value, fetch_json: &dyn JsonFetcher) -> Result<FeedResult, String> {
    let company = entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let origin = bamboohr_resolve_origin(entry)
        .ok_or_else(|| format!("bamboohr: cannot derive API URL for {company}"))?;
    let timeout = greenhouse_entry_timeout(entry).unwrap_or_else(http_timeout);
    let max_bytes = greenhouse_entry_max_bytes(entry).unwrap_or(MAX_RESPONSE_BYTES);
    let response = fetch_json
        .fetch_bamboohr_list(&bamboohr_list_url(&origin), timeout, max_bytes)
        .await?;
    match response {
        portals_verify::BambooHrListResponse::Json(response) => Ok(FeedResult {
            jobs: normalize_bamboohr_jobs(&response, company, &origin)?,
            truncated: false,
            metadata: None,
        }),
        portals_verify::BambooHrListResponse::Redirect { status, location } => {
            if bamboohr_marketing_redirect(location.as_deref()) {
                Err(format!(
                    "bamboohr: /careers/list redirected ({status} -> {}) — no such tenant",
                    location.as_deref().unwrap_or_default()
                ))
            } else {
                let embed = fetch_json
                    .fetch_bamboohr_embed(&bamboohr_embed_url(&origin), timeout, max_bytes)
                    .await;
                let confirmed_empty = embed.as_ref().is_ok_and(|value| {
                    value.get("success") == Some(&Value::Bool(true))
                        && value
                            .get("departments")
                            .and_then(Value::as_array)
                            .is_some_and(Vec::is_empty)
                });
                if confirmed_empty {
                    Ok(FeedResult {
                        jobs: Vec::new(),
                        truncated: false,
                        metadata: None,
                    })
                } else {
                    Err(format!(
                        "bamboohr: /careers/list redirected ({status} -> {}) — no usable public postings",
                        location.as_deref().unwrap_or_default()
                    ))
                }
            }
        }
    }
}

fn normalize_bamboohr_jobs(
    response: &Value,
    company: &str,
    origin: &str,
) -> Result<Vec<Job>, String> {
    let rows = response
        .get("result")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            let got = match response {
                Value::Object(object) => object.keys().cloned().collect::<Vec<_>>().join(", "),
                Value::Array(values) => (0..values.len())
                    .map(|index| index.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                Value::Null => "null".to_owned(),
                Value::String(_) => "string".to_owned(),
                Value::Bool(_) => "boolean".to_owned(),
                Value::Number(_) => "number".to_owned(),
            };
            format!("bamboohr: unexpected response for {company} — expected result[], got: [{got}]")
        })?;
    let tenant = origin
        .strip_prefix("https://")
        .and_then(|host| host.strip_suffix(".bamboohr.com"));
    Ok(rows
        .iter()
        .filter_map(|row| {
            if !row.is_object() {
                return None;
            }
            let title = row.get("jobOpeningName")?.as_str()?.trim();
            if title.is_empty() {
                return None;
            }
            let id_value = row.get("id").filter(|value| !value.is_null())?;
            let id = js_string(id_value).trim().to_owned();
            if id.is_empty() {
                return None;
            }
            let location = bamboohr_location(row);
            let listing_identity = bamboohr_listing_identity(tenant, id_value);
            Some(Job {
                title: title.to_owned(),
                url: format!("{origin}/careers/{}", encode_uri_component(&id)),
                company: company.to_owned(),
                location,
                listing_identity,
                ..Job::default()
            })
        })
        .collect())
}

pub(crate) fn bamboohr_probe_count(
    response: &Value,
    company: &str,
    origin: &str,
) -> Result<usize, String> {
    normalize_bamboohr_jobs(response, company, origin).map(|jobs| jobs.len())
}

fn bamboohr_location(row: &Value) -> String {
    let office = row
        .get("location")
        .filter(|value| value.is_object())
        .unwrap_or(&Value::Null);
    let ats = row
        .get("atsLocation")
        .filter(|value| value.is_object())
        .unwrap_or(&Value::Null);
    let office_city = office.get("city").unwrap_or(&Value::Null);
    let office_state = office.get("state").unwrap_or(&Value::Null);
    let mut places = Vec::with_capacity(3);
    if js_truthy(office_city) || js_truthy(office_state) {
        places.extend([office_city, office_state]);
    } else {
        let ats_state = ats.get("state").unwrap_or(&Value::Null);
        let ats_province = ats.get("province").unwrap_or(&Value::Null);
        let state_or_province = if js_truthy(ats_state) {
            ats_state
        } else {
            ats_province
        };
        places.extend([
            ats.get("city").unwrap_or(&Value::Null),
            state_or_province,
            ats.get("country").unwrap_or(&Value::Null),
        ]);
    }
    let mut place = places
        .into_iter()
        .filter(|value| js_truthy(value))
        .map(js_string)
        .collect::<Vec<_>>()
        .join(", ");
    let remote = row.get("isRemote").is_some_and(js_truthy)
        || row
            .get("locationType")
            .is_some_and(|value| js_string(value) == "1");
    if remote && !BAMBOOHR_REMOTE_RE.is_match(&place) {
        place = [place, "Remote".to_owned()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
    }
    place
}

fn bamboohr_listing_identity(tenant: Option<&str>, id: &Value) -> Option<Value> {
    let tenant = tenant.filter(|tenant| {
        !tenant.is_empty()
            && tenant
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })?;
    let id = match id {
        Value::String(id) if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()) => {
            (id.as_bytes().first() != Some(&b'0')).then(|| id.clone())?
        }
        Value::Number(id) => {
            let number = id.as_f64()?;
            if !number.is_finite()
                || number <= 0.0
                || number.fract() != 0.0
                || number > 9_007_199_254_740_991.0
            {
                return None;
            }
            format!("{number:.0}")
        }
        _ => return None,
    };
    Some(json!({
        "ats_provider": "bamboohr",
        "board_slug": tenant,
        "posting_id": id,
    }))
}

async fn fetch_smartrecruiters(
    entry: &Value,
    fetch_json: &dyn JsonFetcher,
) -> Result<FeedResult, String> {
    let slug = smartrecruiters_resolve_slug(entry)?;
    let company = entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let max_pages = smartrecruiters_max_pages(entry.get("max_pages"));
    let mut rows = Vec::new();
    let mut total = None;
    let mut ended = false;

    for page in 0..max_pages {
        if page > 0 {
            tokio::time::sleep(SMARTRECRUITERS_PAGE_DELAY).await;
        }
        let offset = page.saturating_mul(SMARTRECRUITERS_PAGE_SIZE);
        let url = smartrecruiters_list_url(&slug, offset);
        let response = fetch_json.fetch_smartrecruiters_list(&url).await?;
        if total.is_none() {
            total = smartrecruiters_total_found(&response);
        }
        let page_rows = smartrecruiters_page_rows(&response, company)?;
        let raw_count = page_rows.len();
        rows.extend(page_rows.iter().cloned());
        if raw_count < SMARTRECRUITERS_PAGE_SIZE {
            ended = true;
            break;
        }
    }

    let truncated = !ended
        && (total.is_none()
            || max_pages.saturating_mul(SMARTRECRUITERS_PAGE_SIZE) < total.unwrap_or_default());
    let mut postings = rows
        .iter()
        .filter_map(|row| normalize_smartrecruiters_job(row, company, &slug))
        .collect::<Vec<_>>();

    if entry.pointer("/smartrecruiters/fetchDetails") == Some(&Value::Bool(true)) {
        let detail_limit = smartrecruiters_detail_limit(entry);
        let detail_reads = postings
            .iter()
            .enumerate()
            .filter_map(|(index, posting)| {
                posting
                    .detail_id
                    .as_deref()
                    .and_then(|id| smartrecruiters_detail_url(&slug, id))
                    .map(|url| (index, url))
            })
            .take(detail_limit)
            .collect::<Vec<_>>();

        for batch in detail_reads.chunks(SMARTRECRUITERS_DETAIL_BATCH) {
            let requests = batch
                .iter()
                .map(|(index, url)| async move { (*index, fetch_json.fetch(url).await) });
            for (index, response) in join_all(requests).await {
                if let Ok(response) = response
                    && let Some(description) = smartrecruiters_detail_description(&response)
                {
                    postings[index].job.description = Some(description);
                }
            }
        }
    }

    let jobs = postings
        .into_iter()
        .map(|posting| posting.job)
        .collect::<Vec<_>>();
    let metadata = truncated.then_some(FeedMetadata {
        query_scope: None,
        partial: Some(PartialBoardRead {
            reason: "page-cap",
            fetched: jobs.len(),
            total,
        }),
    });
    Ok(FeedResult {
        jobs,
        truncated,
        metadata,
    })
}

fn smartrecruiters_page_rows<'a>(
    response: &'a Value,
    company: &str,
) -> Result<&'a [Value], String> {
    if let Some(rows) = response.get("content").and_then(Value::as_array) {
        return Ok(rows);
    }
    let got = match response {
        Value::Object(object) => object.keys().cloned().collect::<Vec<_>>().join(", "),
        Value::Array(values) => (0..values.len())
            .map(|index| index.to_string())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Null => "null".to_owned(),
        Value::String(_) => "string".to_owned(),
        Value::Bool(_) => "boolean".to_owned(),
        Value::Number(_) => "number".to_owned(),
    };
    Err(format!(
        "smartrecruiters: unexpected response for {company} — expected content[], got: [{got}]"
    ))
}

pub(crate) fn smartrecruiters_probe_count(
    response: &Value,
    company: &str,
    slug: &str,
) -> Result<usize, String> {
    let rows = smartrecruiters_page_rows(response, company)?;
    Ok(rows
        .iter()
        .filter(|row| normalize_smartrecruiters_job(row, company, slug).is_some())
        .count())
}

fn smartrecruiters_total_found(response: &Value) -> Option<usize> {
    let value = response.get("totalFound")?.as_f64()?;
    (value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= 9_007_199_254_740_991.0)
        .then_some(value as usize)
}

fn smartrecruiters_max_pages(value: Option<&Value>) -> usize {
    let Some(value) = value.and_then(Value::as_f64) else {
        return SMARTRECRUITERS_DEFAULT_MAX_PAGES;
    };
    if !value.is_finite() || value <= 0.0 || value.fract() != 0.0 {
        return SMARTRECRUITERS_DEFAULT_MAX_PAGES;
    }
    value.min(SMARTRECRUITERS_MAX_PAGES as f64) as usize
}

fn smartrecruiters_detail_limit(entry: &Value) -> usize {
    let value = entry.pointer("/smartrecruiters/detailLimit");
    let parsed = match value {
        Some(Value::Number(value)) => value.as_f64(),
        Some(Value::String(value)) if !value.trim().is_empty() => js_number_string(value),
        _ => None,
    };
    parsed
        .filter(|value| value.is_finite())
        .map(|value| value.trunc().clamp(1.0, 100.0) as usize)
        .unwrap_or(25)
}

pub(crate) fn smartrecruiters_resolve_slug(entry: &Value) -> Result<String, String> {
    for key in ["api", "careers_url"] {
        if let Some(raw) = entry.get(key).and_then(Value::as_str)
            && let Some(slug) = smartrecruiters_slug_from_url(raw.trim())
        {
            return Ok(slug);
        }
    }
    Err(format!(
        "smartrecruiters: cannot derive API URL for {}",
        entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("(unnamed)")
    ))
}

pub(crate) fn smartrecruiters_slug_from_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !matches!(
            url.host_str(),
            Some("careers.smartrecruiters.com" | "jobs.smartrecruiters.com")
        )
    {
        return None;
    }
    url.path_segments()?
        .find(|segment| !segment.is_empty())
        .map(str::to_owned)
}

fn smartrecruiters_list_url(slug: &str, offset: usize) -> String {
    smartrecruiters_list_url_at("https://api.smartrecruiters.com/v1/companies", slug, offset)
}

pub(crate) fn smartrecruiters_list_url_at(base: &str, slug: &str, offset: usize) -> String {
    format!(
        "{}/{slug}/postings?limit={SMARTRECRUITERS_PAGE_SIZE}&offset={offset}&status=PUBLIC",
        base.trim_end_matches('/')
    )
}

fn smartrecruiters_detail_url(slug: &str, id: &str) -> Option<String> {
    (!id.is_empty()).then(|| {
        format!(
            "https://api.smartrecruiters.com/v1/companies/{slug}/postings/{}",
            encode_uri_component(id)
        )
    })
}

fn normalize_smartrecruiters_job(
    row: &Value,
    company: &str,
    slug: &str,
) -> Option<SmartRecruitersPosting> {
    let title = row.get("name")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let title_slug = smartrecruiters_title_slug(title);
    let url = row
        .get("ref")
        .and_then(Value::as_str)
        .and_then(|reference| smartrecruiters_public_url_from_ref(reference, &title_slug))
        .or_else(|| {
            let id = row.get("id")?;
            if !js_truthy(id) {
                return None;
            }
            Some(format!(
                "https://jobs.smartrecruiters.com/{slug}/{}{}",
                encode_uri_component(&js_string(id)),
                if title_slug.is_empty() {
                    String::new()
                } else {
                    format!("-{title_slug}")
                }
            ))
        })?;
    let location_data = row.get("location");
    let full_location = location_data
        .and_then(|location| location.get("fullLocation"))
        .filter(|value| js_truthy(value))
        .map(js_string)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let location_base = if !full_location.is_empty() {
        full_location
    } else {
        ["city", "region", "country"]
            .into_iter()
            .filter_map(|key| {
                location_data
                    .and_then(|location| location.get(key))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let is_hybrid =
        location_data.and_then(|location| location.get("hybrid")) == Some(&Value::Bool(true));
    let is_remote = location_data
        .and_then(|location| location.get("remote"))
        .is_some_and(js_truthy);
    let work_model = if is_hybrid {
        "Hybrid"
    } else if is_remote {
        "Remote"
    } else {
        ""
    };
    let location = [location_base.as_str(), work_model]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let workplace_type = match (
        location_data
            .and_then(|location| location.get("remote"))
            .and_then(Value::as_bool),
        location_data
            .and_then(|location| location.get("hybrid"))
            .and_then(Value::as_bool),
    ) {
        (Some(remote), Some(hybrid)) => Some(if hybrid {
            "hybrid"
        } else if remote {
            "remote"
        } else {
            "onsite"
        }),
        _ => None,
    };
    let department = row
        .pointer("/department/label")
        .and_then(Value::as_str)
        .map(greenhouse_source_label)
        .filter(|label| !label.is_empty());
    let employment_label =
        if row.pointer("/experienceLevel/id").and_then(Value::as_str) == Some("internship") {
            Some("Internship")
        } else {
            row.pointer("/typeOfEmployment/label")
                .and_then(Value::as_str)
        };
    let employment_type = employment_label
        .and_then(|label| normalize_employment_type(&Value::String(label.to_owned())));
    let id = row.get("id");
    let detail_id = match id {
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(Value::Number(value)) => Some(value.to_string()),
        _ => None,
    };
    let listing_identity = id
        .and_then(Value::as_str)
        .filter(|posting_id| smartrecruiters_identity_part(posting_id))
        .filter(|_| smartrecruiters_identity_part(slug))
        .map(|posting_id| {
            json!({
                "ats_provider":"smartrecruiters",
                "board_slug":slug,
                "posting_id":posting_id
            })
        });
    let job = Job {
        title: title.to_owned(),
        url,
        company: company.to_owned(),
        location,
        posted_at: row
            .get("releasedDate")
            .and_then(Value::as_str)
            .and_then(parse_epoch_ms_local),
        external_id: None,
        requisition_id: coerce_id(row.get("refNumber")),
        language: coerce_id(row.pointer("/language/code")),
        listing_identity,
        department,
        employment_type,
        workplace_type: workplace_type.map(str::to_owned),
        ..Job::default()
    };
    Some(SmartRecruitersPosting { job, detail_id })
}

fn smartrecruiters_public_url_from_ref(reference: &str, title_slug: &str) -> Option<String> {
    let url = Url::parse(reference).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.host_str() != Some("api.smartrecruiters.com")
    {
        return None;
    }
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.len() != 5
        || segments[0] != "v1"
        || segments[1] != "companies"
        || segments[2].is_empty()
        || segments[3] != "postings"
        || segments[4].is_empty()
    {
        return None;
    }
    Some(format!(
        "https://jobs.smartrecruiters.com/{}/{}{}",
        segments[2],
        segments[4],
        if title_slug.is_empty() {
            String::new()
        } else {
            format!("-{title_slug}")
        }
    ))
}

fn smartrecruiters_title_slug(title: &str) -> String {
    let mut result = String::new();
    let mut pending_separator = false;
    for character in title.chars() {
        if character.is_ascii_alphanumeric() {
            if pending_separator && !result.is_empty() {
                result.push('-');
            }
            result.push(character.to_ascii_lowercase());
            pending_separator = false;
        } else {
            pending_separator = true;
        }
    }
    result
}

fn smartrecruiters_identity_part(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && !value.bytes().any(|byte| byte <= 0x1f || byte == 0x7f)
}

fn smartrecruiters_detail_description(detail: &Value) -> Option<String> {
    let sections = detail.pointer("/jobAd/sections")?.as_object()?;
    let description = [
        "companyDescription",
        "jobDescription",
        "qualifications",
        "additionalInformation",
    ]
    .into_iter()
    .filter_map(|key| {
        sections
            .get(key)
            .and_then(|section| section.get("text"))
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
    })
    .collect::<Vec<_>>()
    .join("\n");
    let description = html_to_text(&description);
    (!description.is_empty()).then_some(description)
}

fn greenhouse_entry_timeout(entry: &Value) -> Option<Duration> {
    entry
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .filter(|value| (1..=i32::MAX as u64).contains(value))
        .map(Duration::from_millis)
}

fn greenhouse_entry_max_bytes(entry: &Value) -> Option<usize> {
    let megabytes = entry.get("max_response_mb")?.as_f64()?;
    let bytes = (megabytes * 1024.0 * 1024.0).floor();
    (megabytes.is_finite() && megabytes > 0.0 && bytes.is_finite() && bytes >= 1.0)
        .then_some(bytes.min(usize::MAX as f64) as usize)
}

fn greenhouse_detail_limit(entry: &Value) -> usize {
    let value = entry.pointer("/greenhouse/detailLimit");
    let parsed = match value {
        Some(Value::Number(value)) => value.as_f64(),
        Some(Value::String(value)) if !value.trim().is_empty() => value.trim().parse().ok(),
        _ => None,
    };
    parsed
        .filter(|value| value.is_finite())
        .map(|value| value.trunc().clamp(1.0, 100.0) as usize)
        .unwrap_or(25)
}

fn greenhouse_detail_id(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn greenhouse_detail_url(api_url: &str, id: &str) -> Option<String> {
    greenhouse_board_slug(api_url)?;
    let mut url = Url::parse(api_url).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut().ok()?.pop_if_empty().push(id);
    Some(url.into())
}

fn normalize_greenhouse_jobs(
    response: &Value,
    company: &str,
    api_url: &str,
    office_map: Option<&BTreeMap<String, BTreeSet<String>>>,
) -> Result<Vec<Job>, String> {
    let Some(rows) = response.get("jobs").and_then(Value::as_array) else {
        return Err(unexpected_shape("greenhouse", response, "jobs[]"));
    };
    let board_slug = greenhouse_board_slug(api_url);
    Ok(rows
        .iter()
        .filter_map(|row| normalize_greenhouse_job(row, company, board_slug.as_deref(), office_map))
        .collect())
}

fn normalize_greenhouse_job(
    value: &Value,
    company: &str,
    board_slug: Option<&str>,
    office_map: Option<&BTreeMap<String, BTreeSet<String>>>,
) -> Option<Job> {
    let title = value.get("title")?.as_str()?;
    let url = value.get("absolute_url")?.as_str()?;
    if title.trim().is_empty() || url.trim().is_empty() {
        return None;
    }
    let location_raw = value
        .get("location")
        .and_then(|location| location.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let work_model_only = greenhouse_work_model_only(location_raw);
    let inline_offices = value.get("offices").and_then(Value::as_array);
    let office_names = inline_offices
        .map(|offices| {
            offices
                .iter()
                .filter_map(|office| office.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        })
        .or_else(|| {
            let key = greenhouse_job_id_key(value.get("id"))?;
            office_map?
                .get(&key)
                .map(|names| names.iter().cloned().collect())
        })
        .unwrap_or_default();
    let location = if work_model_only && !office_names.is_empty() {
        std::iter::once(location_raw.to_owned())
            .chain(office_names.iter().cloned())
            .collect::<Vec<_>>()
            .join(" · ")
    } else {
        location_raw.to_owned()
    };
    let mut locations = Vec::new();
    if !location_raw.trim().is_empty() && !work_model_only {
        locations.push(location_raw.trim().to_owned());
    }
    for office in &office_names {
        if !greenhouse_work_model_only(office) && !locations.contains(office) {
            locations.push(office.clone());
        }
    }
    let description = value
        .get("content")
        .and_then(Value::as_str)
        .map(html_to_text_unbounded)
        .filter(|description| !description.is_empty());
    let external_id = coerce_id(value.get("id"));
    let safe_identity_id = value.get("id").and_then(greenhouse_identity_id);
    let listing_identity = board_slug.zip(safe_identity_id).map(|(slug, id)| {
        json!({
            "ats_provider":"greenhouse",
            "board_slug":slug,
            "posting_id":id
        })
    });
    Some(Job {
        title: title.to_owned(),
        url: url.to_owned(),
        company: company.to_owned(),
        location,
        description,
        posted_at: value
            .get("first_published")
            .and_then(Value::as_str)
            .and_then(parse_epoch_ms_local),
        locations: (!locations.is_empty()).then_some(locations),
        external_id,
        requisition_id: coerce_id(value.get("requisition_id")),
        listing_identity,
        department: greenhouse_department_labels(value.get("departments")),
        ..Job::default()
    })
}

fn greenhouse_department_labels(value: Option<&Value>) -> Option<String> {
    let mut labels = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|department| department.get("name").and_then(Value::as_str))
        .map(greenhouse_source_label)
        .filter(|label| !label.is_empty())
        .collect::<Vec<_>>();
    labels.sort();
    labels.dedup();
    (!labels.is_empty()).then(|| labels.join(" · "))
}

fn greenhouse_source_label(raw: &str) -> String {
    let cleaned = raw
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn greenhouse_work_model_only(location: &str) -> bool {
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

fn greenhouse_board_slug(api_url: &str) -> Option<String> {
    let url = Url::parse(api_url).ok()?;
    let segments = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    (segments.len() == 4 && segments[0] == "v1" && segments[1] == "boards" && segments[3] == "jobs")
        .then(|| segments[2].to_owned())
}

fn greenhouse_needs_office_map(response: &Value, title_filter: Option<&TitleFilter>) -> bool {
    response
        .get("jobs")
        .and_then(Value::as_array)
        .is_some_and(|jobs| {
            jobs.iter().any(|job| {
                let location = job
                    .get("location")
                    .and_then(|location| location.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let title_matches = job
                    .get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|title| {
                        title_filter.is_none_or(|filter| {
                            filter.decide(title, false).0 == TitleDecision::Match
                        })
                    });
                title_matches
                    && greenhouse_work_model_only(location)
                    && job.get("offices").and_then(Value::as_array).is_none()
            })
        })
}

fn greenhouse_job_id_key(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => Some(format!("s:{value}")),
        Value::Number(value) => value.as_f64().map(|number| format!("n:{number}")),
        _ => None,
    }
}

fn greenhouse_office_map(response: &Value) -> BTreeMap<String, BTreeSet<String>> {
    fn visit(offices: &[Value], output: &mut BTreeMap<String, BTreeSet<String>>) {
        for office in offices {
            let name = office
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            if let Some(name) = name
                && let Some(departments) = office.get("departments").and_then(Value::as_array)
            {
                for department in departments {
                    if let Some(jobs) = department.get("jobs").and_then(Value::as_array) {
                        for job in jobs {
                            if let Some(key) = greenhouse_job_id_key(job.get("id")) {
                                output.entry(key).or_default().insert(name.to_owned());
                            }
                        }
                    }
                }
            }
            if let Some(children) = office.get("children").and_then(Value::as_array) {
                visit(children, output);
            }
        }
    }

    let mut output = BTreeMap::new();
    if let Some(offices) = response.get("offices").and_then(Value::as_array) {
        visit(offices, &mut output);
    }
    output
}

fn greenhouse_offices_url(api_url: &str) -> Option<String> {
    let url = Url::parse(api_url).ok()?;
    let segments = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.len() != 4
        || segments[0] != "v1"
        || segments[1] != "boards"
        || segments[3] != "jobs"
    {
        return None;
    }
    let path = api_url.split(['?', '#']).next()?;
    path.strip_suffix("/jobs")
        .map(|base| format!("{base}/offices"))
}

fn greenhouse_identity_id(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => {
            let integer = value
                .as_i64()
                .or_else(|| value.as_u64().and_then(|id| i64::try_from(id).ok()))?;
            (integer.unsigned_abs() <= 9_007_199_254_740_991).then(|| integer.to_string())
        }
        _ => None,
    }
}

struct TencentPage {
    total: f64,
    raw_count: Option<usize>,
    jobs: Vec<Job>,
}

struct TencentKeyword {
    query: String,
    scope_query: String,
}

async fn fetch_tencent(entry: &Value, fetch_json: &dyn JsonFetcher) -> Result<FeedResult, String> {
    let keywords = tencent_keyword_inputs(entry);
    let max_pages = tencent_max_pages(entry.get("max_pages"));
    let fallback_company = entry
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("腾讯");
    let mut result = FeedResult::default();
    let mut seen = HashSet::new();
    let mut requested_once = false;
    let mut succeeded_once = false;
    let mut partial_reason = None;

    for (keyword_index, keyword) in keywords.iter().enumerate() {
        for page in 1..=max_pages {
            if requested_once {
                tokio::time::sleep(TENCENT_PAGE_DELAY).await;
            }
            requested_once = true;
            let url = tencent_page_url(&keyword.query, page);
            let response = match fetch_json.fetch(&url).await {
                Ok(response) => response,
                Err(problem) if !succeeded_once => return Err(problem),
                Err(_) => {
                    result.truncated = true;
                    result.metadata = Some(FeedMetadata {
                        query_scope: tencent_query_scope(&keywords[..=keyword_index]),
                        partial: Some(PartialBoardRead {
                            reason: partial_reason.unwrap_or("fetch-error"),
                            fetched: result.jobs.len(),
                            total: None,
                        }),
                    });
                    return Ok(result);
                }
            };
            succeeded_once = true;

            let page_result = parse_tencent_response(&response, fallback_company);
            let Some(raw_count) = page_result.raw_count else {
                break;
            };
            if raw_count == 0 {
                break;
            }
            for job in page_result.jobs {
                if seen.insert(job.url.clone()) {
                    result.jobs.push(job);
                }
            }

            if (page_result.total > 0.0
                && (page.saturating_mul(TENCENT_PAGE_SIZE) as f64) >= page_result.total)
                || (page_result.total <= 0.0 && raw_count < TENCENT_PAGE_SIZE)
            {
                break;
            }
            if page == max_pages && raw_count >= TENCENT_PAGE_SIZE {
                result.truncated = true;
                partial_reason.get_or_insert("page-cap");
            }
        }
    }
    let query_scope = tencent_query_scope(&keywords);
    if query_scope.is_some() || partial_reason.is_some() {
        result.metadata = Some(FeedMetadata {
            query_scope,
            partial: partial_reason.map(|reason| PartialBoardRead {
                reason,
                fetched: result.jobs.len(),
                total: None,
            }),
        });
    }
    Ok(result)
}

fn tencent_keyword(value: &Value) -> TencentKeyword {
    let query = js_string(value);
    TencentKeyword {
        scope_query: if value.is_null() {
            String::new()
        } else {
            query.clone()
        },
        query,
    }
}

fn tencent_query_scope(keywords: &[TencentKeyword]) -> Option<TencentQueryScope> {
    let queries = keywords
        .iter()
        .map(|keyword| keyword.scope_query.trim().to_owned())
        .collect::<Vec<_>>();
    if queries.is_empty() || queries.iter().any(String::is_empty) {
        return None;
    }
    Some(TencentQueryScope {
        config: "keywords",
        queries,
    })
}

pub(crate) fn tencent_page_url(keyword: &str, page: usize) -> String {
    tencent_page_url_at(TENCENT_API_URL, keyword, page)
}

pub(crate) fn tencent_page_url_at(base_url: &str, keyword: &str, page: usize) -> String {
    let mut url = Url::parse(base_url).expect("Tencent API URL is valid");
    url.query_pairs_mut()
        .append_pair("timestamp", &Utc::now().timestamp_millis().to_string())
        .append_pair("keyword", keyword)
        .append_pair("pageIndex", &page.to_string())
        .append_pair("pageSize", &TENCENT_PAGE_SIZE.to_string())
        .append_pair("language", "zh-cn");
    url.into()
}

pub(crate) fn tencent_keywords(entry: &Value) -> Vec<String> {
    tencent_keyword_inputs(entry)
        .into_iter()
        .map(|keyword| keyword.query)
        .collect()
}

fn tencent_keyword_inputs(entry: &Value) -> Vec<TencentKeyword> {
    entry
        .get("keywords")
        .and_then(Value::as_array)
        .filter(|keywords| !keywords.is_empty())
        .map(|keywords| keywords.iter().map(tencent_keyword).collect())
        .unwrap_or_else(|| {
            vec![TencentKeyword {
                query: String::new(),
                scope_query: String::new(),
            }]
        })
}

pub(crate) fn tencent_normalized_urls(response: &Value, fallback_company: &str) -> Vec<String> {
    parse_tencent_response(response, fallback_company)
        .jobs
        .into_iter()
        .map(|job| job.url)
        .collect()
}

fn parse_tencent_response(response: &Value, fallback_company: &str) -> TencentPage {
    let total = response
        .get("Data")
        .and_then(|data| data.get("Count"))
        .map(tencent_js_number)
        .filter(|number| !number.is_nan())
        .unwrap_or(0.0);
    let posts = response
        .get("Data")
        .and_then(|data| data.get("Posts"))
        .and_then(Value::as_array);
    let Some(posts) = posts else {
        return TencentPage {
            total,
            raw_count: None,
            jobs: Vec::new(),
        };
    };
    TencentPage {
        total,
        raw_count: Some(posts.len()),
        jobs: posts
            .iter()
            .filter_map(|post| normalize_tencent_job(post, fallback_company))
            .collect(),
    }
}

fn normalize_tencent_job(post: &Value, fallback_company: &str) -> Option<Job> {
    let title = post
        .get("RecruitPostName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if title.is_empty() {
        return None;
    }
    let url = post
        .get("PostURL")
        .and_then(Value::as_str)
        .and_then(tencent_absolute_http_url)
        .or_else(|| {
            let id = tencent_post_id(post.get("PostId")?)?;
            Some(format!(
                "https://careers.metadata.com/jobdesc.html?postId={}",
                encode_uri_component(&id)
            ))
        })?;
    let location = [post.get("CountryName"), post.get("LocationName")]
        .into_iter()
        .flatten()
        .filter(|value| js_truthy(value))
        .map(js_string)
        .collect::<Vec<_>>()
        .join("-");
    let mut description_parts = Vec::new();
    for (field, label) in [
        ("BGName", "BG"),
        ("CategoryName", "类别"),
        ("RequireWorkYearsName", "经验"),
    ] {
        if let Some(value) = post.get(field).filter(|value| js_truthy(value)) {
            description_parts.push(format!("{label}: {}", js_string(value)));
        }
    }
    if let Some(value) = post.get("Responsibility").filter(|value| js_truthy(value)) {
        description_parts.push(js_string(value));
    }
    let raw_description = description_parts.join("\n");
    let experience_text =
        (!raw_description.is_empty()).then(|| experience_filter::cap_description(&raw_description));
    let description = experience_text
        .as_deref()
        .map(html_to_text)
        .filter(|description| !description.is_empty());

    Some(Job {
        title: title.to_owned(),
        url,
        company: fallback_company.to_owned(),
        location,
        description,
        experience_text,
        posted_at: post
            .get("LastUpdateTime")
            .and_then(Value::as_str)
            .and_then(parse_tencent_date),
        ..Job::default()
    })
}

fn tencent_absolute_http_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}

fn tencent_post_id(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        }
        Value::Number(number) => {
            let value = number.as_f64()?;
            if !value.is_finite() || value.fract() != 0.0 || value.abs() > 9_007_199_254_740_991.0 {
                return None;
            }
            Some(if let Some(integer) = number.as_i64() {
                integer.to_string()
            } else if let Some(integer) = number.as_u64() {
                integer.to_string()
            } else {
                format!("{value:.0}")
            })
        }
        _ => None,
    }
}

fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    encoded
}

fn decode_uri_component(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let Some(hex) = bytes.get(index + 1..index + 3) else {
                return Err("ashby: invalid percent-encoding in API board slug".to_owned());
            };
            let hex = std::str::from_utf8(hex)
                .map_err(|_| "ashby: invalid percent-encoding in API board slug")?;
            let byte = u8::from_str_radix(hex, 16)
                .map_err(|_| "ashby: invalid percent-encoding in API board slug")?;
            decoded.push(byte);
            index += 3;
        } else {
            let character = value[index..]
                .chars()
                .next()
                .ok_or_else(|| "ashby: invalid API board slug".to_owned())?;
            let mut buffer = [0; 4];
            decoded.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
            index += character.len_utf8();
        }
    }
    String::from_utf8(decoded)
        .map_err(|_| "ashby: invalid percent-encoding in API board slug".to_owned())
}

fn parse_tencent_date(value: &str) -> Option<i64> {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(\d{4})年(\d{1,2})月(\d{1,2})日").expect("valid Tencent date regex")
    });
    let captures = DATE.captures(value)?;
    let mut year = captures.get(1)?.as_str().parse::<i64>().ok()?;
    let month = captures.get(2)?.as_str().parse::<i64>().ok()?;
    let day = captures.get(3)?.as_str().parse::<i64>().ok()?;
    if (0..=99).contains(&year) {
        year += 1900;
    }
    let month_index = month - 1;
    year += month_index.div_euclid(12);
    let month = month_index.rem_euclid(12) as u32 + 1;
    let date = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, 1)?
        .checked_add_signed(chrono::Duration::days(day - 1))?;
    Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
}

fn tencent_max_pages(value: Option<&Value>) -> usize {
    let number = value.map(tencent_js_number).unwrap_or(f64::NAN);
    if number.is_finite()
        && number > 0.0
        && number.fract() == 0.0
        && number <= 9_007_199_254_740_991.0
    {
        number as usize
    } else {
        TENCENT_DEFAULT_MAX_PAGES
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

fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => {
            if let Some(number) = value.as_i64() {
                number.to_string()
            } else if let Some(number) = value.as_u64() {
                number.to_string()
            } else {
                value
                    .as_f64()
                    .map(|number| number.to_string())
                    .unwrap_or_else(|| value.to_string())
            }
        }
        Value::String(value) => value.clone(),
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
    }
}

fn tencent_js_number(value: &Value) -> f64 {
    match value {
        Value::Null => 0.0,
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::Number(value) => value.as_f64().unwrap_or(f64::NAN),
        Value::String(value) => {
            let value = value.trim();
            if value.is_empty() {
                0.0
            } else {
                value.parse().unwrap_or(f64::NAN)
            }
        }
        Value::Array(values) => {
            let joined = values
                .iter()
                .map(|value| {
                    if value.is_null() {
                        String::new()
                    } else {
                        js_string(value)
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            if joined.is_empty() {
                0.0
            } else {
                joined.parse().unwrap_or(f64::NAN)
            }
        }
        Value::Object(_) => f64::NAN,
    }
}

#[derive(Default)]
struct JobicyFilters {
    geo: Option<String>,
    industry: Option<String>,
    tag: Option<String>,
}

fn jobicy_filters(entry: &Value) -> Result<JobicyFilters, String> {
    let name = entry.get("name").and_then(Value::as_str).unwrap_or("?");
    let slug = |key: &str, list: &str| -> Result<Option<String>, String> {
        let Some(raw) = entry.get(key) else {
            return Ok(None);
        };
        if raw.is_null() || raw.as_str().is_some_and(str::is_empty) {
            return Ok(None);
        }
        let Some(value) = raw.as_str() else {
            return Err(format!(
                "jobicy: {key} {} in entry \"{name}\" is not a slug — pick one from {JOBICY_API_URL}?get={list}",
                json_config_value(raw)
            ));
        };
        let normalized = value.trim().to_ascii_lowercase();
        let mut bytes = normalized.bytes();
        let valid_first = bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric());
        let valid_rest = normalized.len() <= 64
            && normalized
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if !valid_first || !valid_rest {
            return Err(format!(
                "jobicy: {key} {} in entry \"{name}\" is not a slug — pick one from {JOBICY_API_URL}?get={list}",
                json_config_value(raw)
            ));
        }
        Ok(Some(normalized))
    };

    let geo = slug("geo", "locations")?;
    let industry = slug("industry", "industries")?;
    let tag = match entry.get("tag") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(raw) => {
            let Some(value) = raw.as_str() else {
                return Err(format!(
                    "jobicy: tag in entry \"{name}\" must be one line of 1-100 characters"
                ));
            };
            let value = value.trim();
            let utf16_length = value.encode_utf16().count();
            if utf16_length == 0
                || utf16_length > 100
                || value
                    .chars()
                    .any(|character| character < ' ' || character == '\u{7f}')
            {
                return Err(format!(
                    "jobicy: tag in entry \"{name}\" must be one line of 1-100 characters"
                ));
            }
            Some(value.to_owned())
        }
    };
    Ok(JobicyFilters { geo, industry, tag })
}

fn json_config_value(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

fn jobicy_feed_url(filters: &JobicyFilters, cursor: Option<&str>) -> String {
    jobicy_feed_url_at(JOBICY_API_URL, filters, cursor).expect("valid fixed Jobicy URL")
}

fn jobicy_feed_url_at(
    raw_base: &str,
    filters: &JobicyFilters,
    cursor: Option<&str>,
) -> Result<String, String> {
    let mut url = Url::parse(raw_base).map_err(|error| error.to_string())?;
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("count", &JOBICY_PAGE_SIZE.to_string());
        if let Some(geo) = &filters.geo {
            query.append_pair("geo", geo);
        }
        if let Some(industry) = &filters.industry {
            query.append_pair("industry", industry);
        }
        if let Some(tag) = &filters.tag {
            query.append_pair("tag", tag);
        }
        if let Some(cursor) = cursor {
            query.append_pair("cursor", cursor);
        }
    }
    Ok(url.into())
}

pub(crate) fn jobicy_probe_url(entry: &Value, raw_base: &str) -> Result<String, String> {
    jobicy_feed_url_at(raw_base, &jobicy_filters(entry)?, None)
}

fn jobicy_max_pages(entry: &Value) -> usize {
    let Some(value) = entry.get("max_pages") else {
        return JOBICY_DEFAULT_MAX_PAGES;
    };
    if let Some(value) = value.as_u64().filter(|value| *value > 0) {
        return usize::try_from(value)
            .unwrap_or(JOBICY_MAX_PAGES)
            .min(JOBICY_MAX_PAGES);
    }
    value
        .as_f64()
        .filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
        .map(|value| (value as usize).min(JOBICY_MAX_PAGES))
        .unwrap_or(JOBICY_DEFAULT_MAX_PAGES)
}

async fn fetch_jobicy(entry: &Value, fetch_json: &dyn JsonFetcher) -> Result<FeedResult, String> {
    let filters = jobicy_filters(entry)?;
    let max_pages = jobicy_max_pages(entry);
    let fallback_company = entry
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("Jobicy");
    let mut result = FeedResult::default();
    let mut seen_urls = HashSet::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor: Option<String> = None;

    for page in 0..max_pages {
        if page > 0 {
            tokio::time::sleep(JOBICY_PAGE_DELAY).await;
        }
        let url = jobicy_feed_url(&filters, cursor.as_deref());
        let value = match fetch_json.fetch_jobicy(&url).await {
            Ok(value) => value,
            Err(error) if page == 0 => {
                if error.starts_with("Jobicy rejected the request (HTTP 400):") {
                    return Err(format!("jobicy: {fallback_company}: {error}"));
                }
                return Err(error);
            }
            Err(_) => {
                result.truncated = true;
                break;
            }
        };
        let rows = value.get("jobs").and_then(Value::as_array);
        let Some(rows) = rows else {
            if page == 0 {
                return Err(unexpected_shape("jobicy", &value, "{ jobs: [...] }"));
            }
            result.truncated = true;
            break;
        };
        let jobs = normalize_jobicy(&value, fallback_company)?;
        for job in jobs {
            if seen_urls.insert(job.url.clone()) {
                result.jobs.push(job);
            }
        }

        let next = value
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty());
        if next.is_none() || value.get("hasMore") == Some(&Value::Bool(false)) || rows.is_empty() {
            cursor = None;
            break;
        }
        let next = next.expect("checked as present");
        if next.encode_utf16().count() > JOBICY_MAX_CURSOR_LENGTH
            || !seen_cursors.insert(next.to_owned())
        {
            result.truncated = true;
            cursor = None;
            break;
        }
        cursor = Some(next.to_owned());
    }
    if cursor.is_some() {
        result.truncated = true;
    }
    Ok(result)
}

fn normalize_jobicy(value: &Value, fallback_company: &str) -> Result<Vec<Job>, String> {
    let Some(rows) = value.get("jobs").and_then(Value::as_array) else {
        return Err(unexpected_shape("jobicy", value, "{ jobs: [...] }"));
    };
    Ok(rows
        .iter()
        .filter_map(|row| normalize_jobicy_row(row, fallback_company))
        .collect())
}

pub(crate) fn jobicy_normalized_count(
    value: &Value,
    fallback_company: &str,
) -> Result<usize, String> {
    normalize_jobicy(value, fallback_company).map(|jobs| jobs.len())
}

fn normalize_jobicy_row(value: &Value, fallback_company: &str) -> Option<Job> {
    if !value.is_object() {
        return None;
    }
    let title = value
        .get("jobTitle")
        .and_then(Value::as_str)
        .map(decode_entities)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())?;
    let raw_url = value.get("url").and_then(Value::as_str)?.trim();
    let parsed_url = Url::parse(raw_url).ok()?;
    if parsed_url.scheme() != "https"
        || !matches!(
            parsed_url
                .host_str()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("jobicy.com" | "www.jobicy.com")
        )
    {
        return None;
    }
    let company = value
        .get("companyName")
        .and_then(Value::as_str)
        .map(decode_entities)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback_company.to_owned());
    let location = value
        .get("jobGeo")
        .and_then(Value::as_str)
        .map(decode_entities)
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    Some(Job {
        title,
        url: parsed_url.to_string(),
        company,
        location,
        description: value
            .get("jobDescription")
            .and_then(Value::as_str)
            .map(str::to_owned),
        posted_at: value
            .get("pubDate")
            .and_then(Value::as_str)
            .and_then(parse_epoch_ms_local),
        is_remote: Some(true),
        ..Job::default()
    })
}

async fn fetch_paged(
    feed: Feed,
    entry: &Value,
    default_pages: usize,
    _page_size: usize,
    fetch_json: &dyn JsonFetcher,
    normalize_page: fn(&Value, Option<&str>) -> Result<Vec<Job>, String>,
) -> Result<FeedResult, String> {
    let max_pages = resolve_max_pages(entry, default_pages);
    let fallback = entry.get("name").and_then(Value::as_str);
    let mut output = FeedResult::default();
    for page in 1..=max_pages {
        let endpoint = feed
            .fixed_endpoint()
            .expect("paged feed has a fixed endpoint");
        let url = format!("{endpoint}?page={page}");
        let json = fetch_json.fetch(&url).await?;
        let jobs = normalize_page(&json, fallback)?;
        let page_length = json
            .get("data")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or_default();
        output.jobs.extend(jobs);
        if feed == Feed::FourDayWeek && json.get("has_more") == Some(&Value::Bool(false)) {
            break;
        }
        let page_size = match feed {
            Feed::Arbeitnow => 100,
            Feed::FourDayWeek => 25,
            _ => usize::MAX,
        };
        if page_length < page_size {
            break;
        }
    }
    Ok(output)
}

fn resolve_max_pages(entry: &Value, default: usize) -> usize {
    entry
        .get("max_pages")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .map(|value| (value as usize).min(MAX_PAGES_CAP))
        .unwrap_or(default)
}

fn normalize_arbeitnow_pages(json: &Value, fallback: Option<&str>) -> Result<Vec<Job>, String> {
    let Some(data) = json.get("data").and_then(Value::as_array) else {
        return Err(unexpected_shape("arbeitnow", json, "data"));
    };
    Ok(data
        .iter()
        .filter_map(|job| normalize_arbeitnow(job, fallback))
        .collect())
}

fn normalize_arbeitnow(value: &Value, fallback: Option<&str>) -> Option<Job> {
    let title = value.get("title")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let raw_url = value.get("url")?.as_str()?.trim();
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("www.arbeitnow.com") {
        return None;
    }
    let company = nonempty_trimmed(value.get("company_name"))
        .unwrap_or_else(|| fallback.unwrap_or("Arbeitnow").to_owned());
    let location = value
        .get("location")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let remote = value.get("remote") == Some(&Value::Bool(true));
    let location = joined_location(location, remote.then_some("Remote"));
    let experience_text = value
        .get("description")
        .and_then(Value::as_str)
        .map(experience_filter::cap_description);
    let description = experience_text
        .as_deref()
        .map(html_to_text)
        .filter(|value| !value.is_empty());
    let posted_at = value
        .get("created_at")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(|value| (value * 1_000.0) as i64);
    let external_id = coerce_id(value.get("slug"));
    Some(Job {
        title: title.to_owned(),
        url: url.into(),
        company,
        location,
        description,
        experience_text,
        posted_at,
        external_id,
        ..Job::default()
    })
}

async fn fetch_fourdayweek(
    entry: &Value,
    fetch_json: &dyn JsonFetcher,
) -> Result<FeedResult, String> {
    fetch_paged(
        Feed::FourDayWeek,
        entry,
        3,
        25,
        fetch_json,
        normalize_fourdayweek_page,
    )
    .await
}

fn normalize_fourdayweek_page(json: &Value, fallback: Option<&str>) -> Result<Vec<Job>, String> {
    let Some(data) = json.get("data").and_then(Value::as_array) else {
        return Err(unexpected_shape("4dayweek", json, "data"));
    };
    Ok(data
        .iter()
        .filter_map(|job| normalize_fourdayweek(job, fallback))
        .collect())
}

fn normalize_fourdayweek(value: &Value, fallback: Option<&str>) -> Option<Job> {
    if value.get("is_expired") == Some(&Value::Bool(true)) {
        return None;
    }
    let title = value.get("title")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let slug = value.get("slug")?.as_str()?.trim();
    if slug.is_empty()
        || !slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || !slug.as_bytes()[0].is_ascii_alphanumeric()
    {
        return None;
    }
    let url = format!("https://4dayweek.io/job/{slug}");
    let company = value
        .get("company")
        .and_then(|company| company.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            value
                .get("company_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .or_else(|| fallback.map(str::trim).filter(|value| !value.is_empty()))
        .unwrap_or("4 Day Week")
        .to_owned();
    let first = value
        .get("locations")
        .and_then(Value::as_array)
        .and_then(|locations| locations.first())
        .filter(|location| location.is_object());
    let city = first
        .and_then(|location| location.get("city"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let country = first
        .and_then(|location| location.get("country"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let base = joined_location(city, (!country.is_empty()).then_some(country));
    let remote = value.get("work_arrangement").and_then(Value::as_str) == Some("remote")
        || first
            .and_then(|location| location.get("work_arrangement"))
            .and_then(Value::as_str)
            == Some("remote");
    let location = joined_location(&base, remote.then_some("Remote"));
    let posted_at = value
        .get("posted_at")
        .and_then(Value::as_str)
        .and_then(parse_epoch_ms_local)
        .or_else(|| {
            value
                .get("posted")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .map(|value| (value * 1_000.0) as i64)
        });
    Some(Job {
        title: title.to_owned(),
        url,
        company,
        location,
        posted_at,
        ..Job::default()
    })
}

async fn fetch_himalayas(
    entry: &Value,
    fetch_json: &dyn JsonFetcher,
) -> Result<FeedResult, String> {
    let max_pages = resolve_max_pages(entry, 10);
    let fallback = entry.get("name").and_then(Value::as_str);
    let mut output = FeedResult::default();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    for page in 0..max_pages {
        if page > 0 {
            tokio::time::sleep(HIMALAYAS_PAGE_DELAY).await;
        }
        let mut url = Url::parse(
            Feed::Himalayas
                .fixed_endpoint()
                .expect("fixed Himalayas URL"),
        )
        .expect("fixed Himalayas URL");
        if let Some(cursor) = &cursor {
            url.query_pairs_mut().append_pair("cursor", cursor);
        }
        let json = fetch_json.fetch(url.as_str()).await?;
        let Some(jobs) = json.get("jobs").and_then(Value::as_array) else {
            return Err(unexpected_shape("himalayas", &json, "jobs"));
        };
        output.jobs.extend(
            jobs.iter()
                .filter_map(|job| normalize_himalayas(job, fallback)),
        );
        match json.get("nextCursor") {
            None | Some(Value::Null) => return Ok(output),
            Some(Value::String(next)) if next.is_empty() => return Ok(output),
            Some(Value::String(next)) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err("himalayas: repeated cursor in API response".to_owned());
                }
                cursor = Some(next.clone());
            }
            Some(_) => return Err("himalayas: nextCursor must be a string".to_owned()),
        }
    }
    output.truncated = cursor.is_some();
    Ok(output)
}

fn normalize_himalayas(value: &Value, _fallback: Option<&str>) -> Option<Job> {
    let title = value.get("title")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let url = value
        .get("applicationLink")
        .and_then(https_himalayas_url)
        .or_else(|| value.get("guid").and_then(https_himalayas_url))?;
    let locations = value.get("locationRestrictions").and_then(Value::as_array);
    let location = match locations {
        Some(locations) if locations.is_empty() => "Remote (worldwide)".to_owned(),
        Some(locations) => locations
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        None => String::new(),
    };
    Some(Job {
        title: title.to_owned(),
        url,
        company: value
            .get("companyName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        location,
        posted_at: value.get("pubDate").and_then(to_epoch_ms_value),
        employment_type: value
            .get("employmentType")
            .and_then(normalize_employment_type),
        ..Job::default()
    })
}

fn https_himalayas_url(value: &Value) -> Option<String> {
    let raw = value.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    (url.scheme() == "https" && (host == "himalayas.app" || host.ends_with(".himalayas.app")))
        .then(|| url.into())
}

fn normalize_remotive(json: &Value, entry: &Value) -> Result<FeedResult, String> {
    let Some(jobs) = json.get("jobs").and_then(Value::as_array) else {
        return Err(unexpected_shape("remotive", json, "jobs"));
    };
    let fallback = entry
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("Remotive");
    let jobs = jobs
        .iter()
        .filter_map(|value| {
            let title = value.get("title")?.as_str()?.trim();
            let raw_url = value.get("url")?.as_str()?.trim();
            if title.is_empty() || !has_http_scheme(raw_url) {
                return None;
            }
            let company = value
                .get("company_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(fallback);
            let experience_text = value
                .get("description")
                .and_then(Value::as_str)
                .map(experience_filter::cap_description);
            let description = experience_text
                .as_deref()
                .map(html_to_text)
                .filter(|value| !value.is_empty());
            Some(Job {
                title: title.to_owned(),
                url: raw_url.to_owned(),
                company: company.to_owned(),
                location: value
                    .get("candidate_required_location")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                description,
                experience_text,
                posted_at: value
                    .get("publication_date")
                    .and_then(Value::as_str)
                    .and_then(parse_epoch_ms_utc),
                employment_type: value.get("job_type").and_then(normalize_employment_type),
                ..Job::default()
            })
        })
        .collect::<Vec<_>>();
    Ok(FeedResult {
        jobs,
        truncated: false,
        metadata: None,
    })
}

fn normalize_workingnomads(json: &Value, entry: &Value) -> Result<FeedResult, String> {
    let Some(rows) = json.as_array() else {
        return Err(format!(
            "workingnomads: unexpected API response — expected a JSON array, got {}",
            json_type(json)
        ));
    };
    let fallback = entry
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("Working Nomads");
    let jobs = rows
        .iter()
        .filter_map(|value| {
            let title = value.get("title")?.as_str()?.trim();
            let raw_url = value.get("url")?.as_str()?.trim();
            if title.is_empty() || !has_http_scheme(raw_url) {
                return None;
            }
            let company = value
                .get("company_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(fallback);
            let experience_text = value
                .get("description")
                .and_then(Value::as_str)
                .map(experience_filter::cap_description);
            let description = experience_text
                .as_deref()
                .map(html_to_text)
                .filter(|value| !value.is_empty());
            Some(Job {
                title: title.to_owned(),
                url: raw_url.to_owned(),
                company: company.to_owned(),
                location: value
                    .get("location")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                description,
                experience_text,
                posted_at: value
                    .get("pub_date")
                    .and_then(Value::as_str)
                    .and_then(parse_epoch_ms_utc),
                ..Job::default()
            })
        })
        .collect();
    Ok(FeedResult {
        jobs,
        truncated: false,
        metadata: None,
    })
}

pub(crate) fn workingnomads_normalized_count(json: &Value) -> Result<usize, String> {
    normalize_workingnomads(json, &Value::Null).map(|result| result.jobs.len())
}

fn jobspresso_feed_url(entry: &Value) -> String {
    let posts_per_page = entry
        .get("posts_per_page")
        .and_then(|value| {
            value.as_u64().or_else(|| {
                value
                    .as_f64()
                    .filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
                    .map(|value| value as u64)
            })
        })
        .filter(|value| *value > 0)
        .map(|value| value.min(100))
        .unwrap_or(100);
    format!("{JOBSPRESSO_FEED_BASE_URL}?posts_per_page={posts_per_page}")
}

fn wp_job_feed_jobs(
    xml: &str,
    mut resolve_url: impl FnMut(&str) -> Option<String>,
) -> (Vec<Job>, usize) {
    let mut jobs = Vec::new();
    let mut raw_count = 0;
    for capture in WWR_ITEM_RE.captures_iter(xml) {
        raw_count += 1;
        let Some(item) = capture.get(1).map(|capture| capture.as_str()) else {
            continue;
        };
        let url = wwr_tag_text(&WWR_LINK_RE, item);
        let Some(url) = resolve_url(&url) else {
            continue;
        };
        let title = wwr_tag_text(&WWR_TITLE_RE, item);
        if title.is_empty() {
            continue;
        }
        let company = wwr_tag_text(&JOBSPRESSO_COMPANY_RE, item);
        let location = wwr_tag_text(&JOBSPRESSO_LOCATION_RE, item);
        let content = wwr_tag_text(&JOBSPRESSO_CONTENT_RE, item);
        let experience_text =
            (!content.is_empty()).then(|| experience_filter::cap_description(&content));
        let description = experience_text
            .as_deref()
            .map(html_to_text)
            .filter(|value| !value.is_empty());
        let posted_at = wwr_tag_text(&WWR_PUBDATE_RE, item);
        jobs.push(Job {
            title,
            company,
            location,
            url,
            description,
            experience_text,
            posted_at: parse_epoch_ms_utc(&posted_at),
            ..Job::default()
        });
    }
    (jobs, raw_count)
}

fn normalize_jobspresso(xml: &str) -> FeedResult {
    let (jobs, _) = wp_job_feed_jobs(xml, jobspresso_url);
    FeedResult {
        jobs,
        truncated: false,
        metadata: None,
    }
}

fn jobspresso_url(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    (parsed.scheme() == "https" && (host == "jobspresso.co" || host.ends_with(".jobspresso.co")))
        .then(|| parsed.to_string())
}

fn wp_job_manager_entry_host(entry: &Value) -> Result<String, String> {
    let raw = entry
        .get("careers_url")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| entry.get("api").and_then(Value::as_str));
    let Some(raw) = raw else {
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("entry");
        return Err(format!(
            "wp-job-manager: {name} needs an https careers_url (the board's address)"
        ));
    };
    wp_job_manager_host_from_url(raw).map_err(|_| {
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("entry");
        format!("wp-job-manager: {name} needs an https careers_url (the board's address)")
    })
}

pub(crate) fn wp_job_manager_host_from_url(raw: &str) -> Result<String, String> {
    let parsed = Url::parse(raw.trim()).map_err(|error| error.to_string())?;
    let Some(host) = parsed.host_str() else {
        return Err("board address has no hostname".to_owned());
    };
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || !host.contains('.')
    {
        return Err("board address is not a supported HTTPS origin".to_owned());
    }
    Ok(host.to_owned())
}

pub(crate) fn wp_job_manager_feed_url_for_board(raw: &str, page: usize) -> Result<String, String> {
    let host = wp_job_manager_host_from_url(raw)?;
    let url = format!("https://{host}/?feed=job_feed&posts_per_page={WP_JOB_MANAGER_PAGE_SIZE}");
    Ok(if page > 1 {
        format!("{url}&paged={page}")
    } else {
        url
    })
}

fn wp_job_manager_feed_url(entry: &Value, page: usize) -> Result<String, String> {
    let host = wp_job_manager_entry_host(entry)?;
    let url = format!("https://{host}/?feed=job_feed&posts_per_page={WP_JOB_MANAGER_PAGE_SIZE}");
    Ok(if page > 1 {
        format!("{url}&paged={page}")
    } else {
        url
    })
}

fn wp_job_manager_bare_host(host: &str) -> &str {
    let host = host.strip_suffix('.').unwrap_or(host);
    host.strip_prefix("www.").unwrap_or(host)
}

fn wp_job_manager_url(raw: &str, host: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let linked_host = parsed.host_str()?.to_ascii_lowercase();
    (parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && wp_job_manager_bare_host(&linked_host) == wp_job_manager_bare_host(host))
    .then(|| parsed.to_string())
}

fn normalize_wp_job_manager_page(xml: &str, host: &str) -> Result<(Vec<Job>, usize), String> {
    if !RSS_ROOT_RE.is_match(xml) || !RSS_CHANNEL_RE.is_match(xml) {
        let got = if xml.trim().is_empty() {
            "an empty body"
        } else if HTML_ROOT_RE.is_match(xml) {
            "an HTML page"
        } else {
            "a non-RSS body"
        };
        return Err(format!(
            "wp-job-manager: expected an RSS job_feed from {host}, got {got}"
        ));
    }
    let (jobs, raw_count) = wp_job_feed_jobs(xml, |raw| wp_job_manager_url(raw, host));
    if raw_count > 0 && jobs.is_empty() {
        return Err(format!(
            "wp-job-manager: {raw_count} feed items from {host} but none parsed (item links not https on {host}?)"
        ));
    }
    Ok((jobs, raw_count))
}

pub(crate) fn wp_job_manager_probe_rows(
    xml: &str,
    board_url: &str,
) -> Result<(usize, Vec<String>), String> {
    let host = wp_job_manager_host_from_url(board_url)?;
    let (jobs, raw_count) = normalize_wp_job_manager_page(xml, &host)?;
    Ok((raw_count, jobs.into_iter().map(|job| job.url).collect()))
}

fn wp_job_manager_max_pages(entry: &Value) -> usize {
    entry
        .get("max_pages")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
        .map(|value| value.min(WP_JOB_MANAGER_MAX_PAGES as f64) as usize)
        .filter(|value| *value > 0)
        .unwrap_or(WP_JOB_MANAGER_DEFAULT_MAX_PAGES)
}

async fn fetch_wp_job_manager(
    entry: &Value,
    fetcher: &dyn JsonFetcher,
) -> Result<FeedResult, String> {
    let host = wp_job_manager_entry_host(entry)?;
    let max_pages = wp_job_manager_max_pages(entry);
    let mut jobs = Vec::new();
    let mut seen = HashSet::new();
    let mut truncated = false;

    for page in 1..=max_pages {
        if page > 1 {
            tokio::time::sleep(WP_JOB_MANAGER_PAGE_DELAY).await;
        }
        let url = wp_job_manager_feed_url(entry, page)?;
        let xml = match fetcher.fetch_feed_text(&url).await {
            Ok(xml) => xml,
            Err(_) if page > 1 => {
                truncated = true;
                break;
            }
            Err(error) => return Err(error),
        };
        let (page_jobs, raw_count) = match normalize_wp_job_manager_page(&xml, &host) {
            Ok(page) => page,
            Err(_error) if page > 1 => {
                truncated = true;
                break;
            }
            Err(error) => return Err(error),
        };
        let before = jobs.len();
        for job in page_jobs {
            if seen.insert(job.url.clone()) {
                jobs.push(job);
            }
        }
        if page > 1 && raw_count >= WP_JOB_MANAGER_PAGE_SIZE && jobs.len() == before {
            truncated = true;
            break;
        }
        if raw_count < WP_JOB_MANAGER_PAGE_SIZE {
            break;
        }
        if page == max_pages {
            truncated = true;
        }
    }

    Ok(FeedResult {
        jobs,
        truncated,
        metadata: None,
    })
}

pub(crate) fn jobspresso_normalized_count(xml: &str) -> usize {
    normalize_jobspresso(xml).jobs.len()
}

fn normalize_weworkremotely(xml: &str, entry: &Value) -> FeedResult {
    let fallback = entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("We Work Remotely");
    let jobs = WWR_ITEM_RE
        .captures_iter(xml)
        .filter_map(|capture| {
            let item = capture.get(1)?.as_str();
            let url = weworkremotely_url(&wwr_tag_text(&WWR_LINK_RE, item))?;
            let raw_title = wwr_tag_text(&WWR_TITLE_RE, item);
            if raw_title.is_empty() {
                return None;
            }
            let (title, company) = split_weworkremotely_title(&raw_title, fallback);
            let location = {
                let region = wwr_tag_text(&WWR_REGION_RE, item);
                if region.is_empty() {
                    wwr_tag_text(&WWR_CATEGORY_RE, item)
                } else {
                    region
                }
            };
            let description_raw = wwr_tag_text(&WWR_DESCRIPTION_RE, item);
            let experience_text = (!description_raw.is_empty())
                .then(|| experience_filter::cap_description(&description_raw));
            let description = experience_text
                .as_deref()
                .map(html_to_text)
                .filter(|value| !value.is_empty());
            let type_text = wwr_tag_text(&WWR_TYPE_RE, item);
            let employment_type = (!type_text.is_empty())
                .then(|| normalize_employment_type(&Value::String(type_text)))
                .flatten();
            let country_text = wwr_tag_text(&WWR_COUNTRY_RE, item);
            let country = country_code_from_flags(&country_text);
            let locations = places_from_flags(&country_text);
            let posted_at = wwr_tag_text(&WWR_PUBDATE_RE, item);
            Some(Job {
                title,
                company,
                url,
                location,
                description,
                experience_text,
                posted_at: parse_epoch_ms_utc(&posted_at),
                employment_type,
                country,
                locations: (!locations.is_empty()).then_some(locations),
                ..Job::default()
            })
        })
        .collect();
    FeedResult {
        jobs,
        truncated: false,
        metadata: None,
    }
}

fn wwr_tag_text(pattern: &Regex, item: &str) -> String {
    let Some(inner) = pattern
        .captures(item)
        .and_then(|capture| capture.get(1))
        .map(|capture| capture.as_str().trim())
    else {
        return String::new();
    };
    if let Some(cdata) = inner
        .strip_prefix("<![CDATA[")
        .and_then(|value| value.strip_suffix("]]>"))
    {
        cdata.trim().to_owned()
    } else {
        decode_entities(inner).trim().to_owned()
    }
}

fn weworkremotely_url(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    (parsed.scheme() == "https"
        && (host == "weworkremotely.com" || host.ends_with(".weworkremotely.com")))
    .then(|| parsed.to_string())
}

fn split_weworkremotely_title(raw: &str, fallback: &str) -> (String, String) {
    let Some(separator) = raw.find(':').filter(|separator| *separator > 0) else {
        return (raw.trim().to_owned(), fallback.to_owned());
    };
    let company = raw[..separator].trim();
    let title = raw[separator + 1..].trim();
    if company.is_empty() || title.is_empty() {
        return (raw.trim().to_owned(), fallback.to_owned());
    }
    (title.to_owned(), company.to_owned())
}

#[derive(Clone, Debug)]
struct WwrFlag {
    start: usize,
    end: usize,
    country: Option<String>,
}

fn weworkremotely_flags(value: &str) -> Vec<WwrFlag> {
    let chars = value.char_indices().collect::<Vec<_>>();
    let mut flags = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let (start, character) = chars[index];
        let codepoint = character as u32;
        if (0x1f1e6..=0x1f1ff).contains(&codepoint)
            && chars
                .get(index + 1)
                .is_some_and(|(_, next)| (0x1f1e6..=0x1f1ff).contains(&(*next as u32)))
        {
            let (next_start, next) = chars[index + 1];
            let end = next_start + next.len_utf8();
            let first = char::from_u32(codepoint - 0x1f1e6 + u32::from(b'A')).unwrap();
            let second = char::from_u32(next as u32 - 0x1f1e6 + u32::from(b'A')).unwrap();
            flags.push(WwrFlag {
                start,
                end,
                country: Some(format!("{first}{second}")),
            });
            index += 2;
            continue;
        }
        if codepoint == 0x1f3f4 {
            let mut cursor = index + 1;
            let mut tags = Vec::new();
            while let Some((_, tag)) = chars.get(cursor) {
                let tag = *tag as u32;
                if (0xe0061..=0xe007a).contains(&tag) {
                    tags.push(tag);
                    cursor += 1;
                } else {
                    break;
                }
            }
            if tags.len() >= 2
                && chars
                    .get(cursor)
                    .is_some_and(|(_, tag)| *tag as u32 == 0xe007f)
            {
                let end_index = chars[cursor].0 + chars[cursor].1.len_utf8();
                let first = char::from_u32(tags[0] - 0xe0061 + u32::from(b'A')).unwrap();
                let second = char::from_u32(tags[1] - 0xe0061 + u32::from(b'A')).unwrap();
                flags.push(WwrFlag {
                    start,
                    end: end_index,
                    country: Some(format!("{first}{second}")),
                });
                index = cursor + 1;
                continue;
            }
        }
        index += 1;
    }
    flags
}

fn country_code_from_flags(value: &str) -> Option<String> {
    let codes = weworkremotely_flags(value)
        .into_iter()
        .filter_map(|flag| flag.country)
        .collect::<HashSet<_>>();
    if codes.len() != 1 {
        return None;
    }
    workplace_policy::country_code_for_keyword(codes.iter().next()?)
}

fn places_from_flags(value: &str) -> Vec<String> {
    let flags = weworkremotely_flags(value);
    if flags.is_empty() {
        let place = value.trim();
        return if place.is_empty() {
            Vec::new()
        } else {
            vec![place.to_owned()]
        };
    }
    let mut places = Vec::new();
    let mut seen = HashSet::new();
    for (index, flag) in flags.iter().enumerate() {
        let end = flags.get(index + 1).map_or(value.len(), |next| next.start);
        if let Some(place) = clean_weworkremotely_place(&value[flag.end..end])
            && seen.insert(place.clone())
        {
            places.push(place);
        }
    }
    places
}

fn clean_weworkremotely_place(raw: &str) -> Option<String> {
    let mut place = raw.trim();
    if let Some(rest) = place.strip_prefix(',') {
        place = rest.trim_start();
    }
    if place
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("and "))
    {
        place = place[4..].trim_start();
    }
    let lower = place.to_ascii_lowercase();
    if lower.ends_with(" and") {
        place = place[..place.len() - 4].trim_end();
    }
    place = place.trim_end_matches(',').trim();
    (!place.is_empty()).then(|| place.to_owned())
}

pub(crate) fn weworkremotely_normalized_count(xml: &str) -> usize {
    normalize_weworkremotely(xml, &Value::Null).jobs.len()
}

fn normalize_remoteok(json: &Value, entry: &Value) -> Result<FeedResult, String> {
    let Some(rows) = json.as_array() else {
        return Err(format!(
            "remoteok: unexpected API response — expected a JSON array, got {}",
            json_type(json)
        ));
    };
    let fallback = entry
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("RemoteOK");
    let jobs = rows
        .iter()
        .filter_map(|value| {
            let title = value.get("position")?.as_str()?;
            let title = repair_feed_text(title).trim().to_owned();
            let raw_url = value.get("url")?.as_str()?.trim();
            if title.is_empty() || !has_http_scheme(raw_url) {
                return None;
            }
            let company = value
                .get("company")
                .and_then(Value::as_str)
                .map(repair_feed_text)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| fallback.to_owned());
            let location = value
                .get("location")
                .and_then(Value::as_str)
                .map(repair_feed_text)
                .map(|value| value.trim().to_owned())
                .unwrap_or_default();
            let experience_text = value
                .get("description")
                .and_then(Value::as_str)
                .map(repair_feed_text)
                .map(|value| experience_filter::cap_description(&value));
            let description = experience_text
                .as_deref()
                .map(html_to_text)
                .filter(|value| !value.is_empty());
            let low = value.get("salary_min").and_then(salary_bound);
            let high = value.get("salary_max").and_then(salary_bound);
            let salary = match (low, high) {
                (None, None) => None,
                (low, high) => {
                    let min = low.or(high).unwrap_or_default();
                    let max = high.or(low).unwrap_or_default();
                    Some(Salary {
                        min: min.min(max),
                        max: min.max(max),
                        currency: Some("USD".to_owned()),
                        period: Some("year"),
                        posted: Some(PostedSalary {
                            min: low,
                            max: high,
                        }),
                    })
                }
            };
            Some(Job {
                title,
                url: raw_url.to_owned(),
                company,
                location,
                description,
                experience_text,
                posted_at: value
                    .get("date")
                    .and_then(Value::as_str)
                    .and_then(parse_epoch_ms_local),
                salary,
                ..Job::default()
            })
        })
        .collect::<Vec<_>>();
    Ok(FeedResult {
        jobs,
        truncated: false,
        metadata: None,
    })
}

fn normalize_employment_type(value: &Value) -> Option<&'static str> {
    let labels: Vec<&str> = match value {
        Value::String(value) => vec![value.as_str()],
        Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
        _ => return None,
    };
    let text = labels
        .into_iter()
        .map(fold_employment_text)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let text = format!(" {text} ");
    for (kind, terms) in [
        (
            "internship",
            &["intern", "interns", "internship", "internships"][..],
        ),
        (
            "temporary",
            &["temporary", "temp", "fixed term", "short term", "seasonal"][..],
        ),
        (
            "contract",
            &[
                "contract",
                "contractor",
                "contractors",
                "contracts",
                "freelance",
                "freelancer",
                "freelancers",
                "freelancing",
            ][..],
        ),
        ("part_time", &["part time", "parttime"][..]),
        ("full_time", &["full time", "fulltime"][..]),
    ] {
        for term in terms {
            let needle = format!(" {term} ");
            for (index, _) in text.match_indices(&needle) {
                let before = text[..index].trim_end();
                let negated = ["non", "no", "not", "without"].iter().any(|prefix| {
                    before.ends_with(prefix)
                        || before.ends_with(&format!("{prefix} an"))
                        || before.ends_with(&format!("{prefix} a"))
                });
                if !negated {
                    return Some(kind);
                }
            }
        }
    }
    None
}

fn fold_employment_text(raw: &str) -> String {
    let mut spaced = String::new();
    let chars = raw.chars().collect::<Vec<_>>();
    for (index, character) in chars.iter().copied().enumerate() {
        if character.is_ascii_uppercase() && index > 0 && chars[index - 1].is_ascii_lowercase() {
            spaced.push(' ');
        }
        if character.is_ascii_alphanumeric() {
            spaced.push(character.to_ascii_lowercase());
        } else {
            spaced.push(' ');
        }
    }
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_cryptocurrencyjobs_rss(xml: &str) -> Vec<Job> {
    crate::cryptocurrencyjobs::parse_rss(xml)
        .into_iter()
        .map(|posting| Job {
            title: posting.title,
            url: posting.url,
            company: posting.company,
            location: posting.location,
            eligibility_text: posting.eligibility_text,
            posted_at: posting.posted_at,
            ..Job::default()
        })
        .collect()
}

fn normalize_remote_com(value: &Value) -> Result<FeedResult, String> {
    let Some(rows) = value.get("jobs").and_then(Value::as_array) else {
        let got = value
            .as_object()
            .map(|object| object.keys().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_else(|| json_type(value).to_owned());
        return Err(format!(
            "remote-com: unexpected API response — expected jobs[], got: [{got}]"
        ));
    };
    Ok(FeedResult {
        jobs: rows.iter().filter_map(normalize_remote_com_row).collect(),
        truncated: false,
        metadata: None,
    })
}

pub(crate) fn remote_com_normalized_count(value: &Value) -> Result<usize, String> {
    normalize_remote_com(value).map(|result| result.jobs.len())
}

fn normalize_remote_com_row(value: &Value) -> Option<Job> {
    if !value.is_object()
        || value.get("accepting_applications") == Some(&Value::Bool(false))
        || value.get("status").and_then(Value::as_str) == Some("closed")
    {
        return None;
    }
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let external_id = value
        .get("public_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let id_segment = encode_remote_com_id(external_id);
    let location = format_remote_com_location(
        value.get("location").and_then(Value::as_str),
        value.get("workplace").and_then(Value::as_str),
    );
    Some(Job {
        title: title.to_owned(),
        url: format!("https://apply.remote.com/jobs/{id_segment}"),
        company: "Remote".to_owned(),
        location,
        posted_at: value
            .get("opened_at")
            .and_then(Value::as_str)
            .and_then(parse_epoch_ms_local),
        external_id: Some(external_id.to_owned()),
        salary: parse_remote_com_salary(value.get("pay")),
        ..Job::default()
    })
}

fn encode_remote_com_id(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'~' | b'!' | b'*' | b'\'' | b'(' | b')'
            )
        {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn format_remote_com_location(location: Option<&str>, workplace: Option<&str>) -> String {
    let mut regions = Vec::new();
    let mut seen = HashSet::new();
    if let Some(location) = location {
        for raw in location.split(',') {
            let code = raw.trim();
            if code.is_empty() {
                continue;
            }
            let key = code.to_ascii_uppercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            let region = match key.as_str() {
                "EMEA" => "EMEA (Europe, Middle East & Africa)",
                "NORAM" => "NORAM (North America)",
                "LATAM" => "LATAM (Latin America)",
                "APAC" => "APAC (Asia-Pacific)",
                _ => code,
            };
            regions.push(region.to_owned());
        }
    }
    let workplace = workplace
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .and_then(|value| match value.as_str() {
            "remote" => Some("Remote"),
            "hybrid" => Some("Hybrid"),
            "onsite" | "on_site" | "on-site" | "office" => Some("On-site"),
            _ => None,
        });
    let region_text = (!regions.is_empty()).then(|| regions.join(" / "));
    [workplace.map(str::to_owned), region_text]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

fn parse_remote_com_salary(pay: Option<&Value>) -> Option<Salary> {
    let rows = pay?.get("rows")?.as_array()?;
    if rows.len() != 1 {
        return None;
    }
    let row = rows.first()?.as_object()?;
    let bound = |key: &str| {
        let value = row.get(key)?;
        let number = match value {
            Value::Number(value) => value.as_f64()?,
            Value::String(value) => value.trim().parse::<f64>().ok()?,
            _ => return None,
        };
        (number.is_finite() && number > 0.0).then_some(number)
    };
    let min = bound("min");
    let max = bound("max");
    let (Some(min_or_max), Some(max_or_min)) = (min.or(max), max.or(min)) else {
        return None;
    };
    let currency = row
        .get("currency")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|currency| {
            currency.len() == 3 && currency.bytes().all(|byte| byte.is_ascii_alphabetic())
        })
        .map(str::to_ascii_uppercase)?;
    Some(Salary {
        min: min_or_max.min(max_or_min),
        max: min_or_max.max(max_or_min),
        currency: Some(currency),
        period: Some("year"),
        posted: Some(PostedSalary { min, max }),
    })
}

fn to_epoch_ms_value(value: &Value) -> Option<i64> {
    match value {
        Value::Number(value) => value
            .as_f64()
            .filter(|value| value.is_finite())
            .map(|value| {
                if value.abs() < 1_000_000_000_000.0 {
                    (value * 1_000.0) as i64
                } else {
                    value as i64
                }
            }),
        Value::String(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(number) = trimmed.parse::<f64>()
                && number.is_finite()
            {
                return Some(if number.abs() < 1_000_000_000_000.0 {
                    (number * 1_000.0) as i64
                } else {
                    number as i64
                });
            }
            parse_epoch_ms_local(trimmed)
        }
        _ => None,
    }
}

fn parse_epoch_ms_utc(raw: &str) -> Option<i64> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(datetime) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(datetime.timestamp_millis());
    }
    if let Ok(datetime) = chrono::DateTime::parse_from_rfc2822(value) {
        return Some(datetime.timestamp_millis());
    }
    if let Ok(datetime) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(datetime.and_utc().timestamp_millis());
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|datetime| datetime.and_utc().timestamp_millis())
}

pub(crate) fn parse_epoch_ms_local(raw: &str) -> Option<i64> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(datetime) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(datetime.timestamp_millis());
    }
    let Ok(naive) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f") else {
        // ECMAScript Date.parse treats a date-only ISO form as UTC, while a
        // date-time without an offset uses the host's local timezone.
        return NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .ok()?
            .and_hms_opt(0, 0, 0)
            .map(|date| date.and_utc().timestamp_millis());
    };
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(datetime) => Some(datetime.timestamp_millis()),
        chrono::LocalResult::Ambiguous(first, _) => Some(first.timestamp_millis()),
        chrono::LocalResult::None => None,
    }
}

fn salary_bound(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(value) => value.as_f64()?,
        Value::String(value) => {
            let value = value.trim();
            if value.is_empty() {
                0.0
            } else {
                value.parse::<f64>().ok()?
            }
        }
        _ => return None,
    };
    (number.is_finite() && number > 0.0).then_some(number)
}

fn repair_feed_text(value: &str) -> String {
    let chars = value.chars().collect::<Vec<_>>();
    let looks_misread = chars.windows(2).any(|pair| {
        (0x00c2..=0x00f4).contains(&(pair[0] as u32))
            && (0x0080..=0x00bf).contains(&(pair[1] as u32))
    });
    if !looks_misread || chars.iter().any(|character| *character as u32 > 0x00ff) {
        return value.to_owned();
    }
    let bytes = chars
        .iter()
        .map(|character| *character as u8)
        .collect::<Vec<_>>();
    String::from_utf8(bytes).unwrap_or_else(|_| value.to_owned())
}

pub(crate) fn html_to_text(content: &str) -> String {
    html_to_text_with_cap(content, DESCRIPTION_CAP)
}

fn html_to_text_unbounded(content: &str) -> String {
    html_to_text_with_cap(content, usize::MAX)
}

fn html_to_text_with_cap(content: &str, cap: usize) -> String {
    if content.is_empty() {
        return String::new();
    }
    let first = decode_entities(&strip_markup(content));
    let second = decode_entities(&strip_markup(&first));
    let stripped = strip_markup(&second);
    let mut visible = String::new();
    let mut chars = stripped.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        if character == '<'
            && chars.peek().is_some_and(|(_, next)| {
                next.is_ascii_alphabetic() || matches!(next, '/' | '!' | '?')
            })
        {
            let _ = index;
            continue;
        }
        visible.push(character);
    }
    let collapsed = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf16(&collapsed, cap)
}

fn strip_markup(input: &str) -> String {
    static COMMENTS: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("valid regex"));
    static SCRIPTS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>").expect("valid regex")
    });
    static STYLES: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?is)<style\b[^>]*>.*?</style\s*>").expect("valid regex")
    });
    static TAGS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r#"(?i)<[a-z/!?](?:[^<>"']|"[^"]*"|'[^']*')*>"#).expect("valid regex")
    });
    let no_comments = COMMENTS.replace_all(input, " ");
    let no_scripts = SCRIPTS.replace_all(&no_comments, " ");
    let no_styles = STYLES.replace_all(&no_scripts, " ");
    TAGS.replace_all(&no_styles, " ").into_owned()
}

pub(crate) fn decode_entities(value: &str) -> String {
    crate::portal_fix::decode_html_entities(value)
}

fn truncate_utf16(value: &str, max_units: usize) -> String {
    let mut end = value.len();
    let mut units = 0;
    for (index, character) in value.char_indices() {
        let next = units + character.len_utf16();
        if next > max_units {
            end = index;
            break;
        }
        units = next;
    }
    value[..end].to_owned()
}

fn joined_location(first: &str, second: Option<&str>) -> String {
    match (
        first.trim(),
        second.map(str::trim).filter(|value| !value.is_empty()),
    ) {
        ("", None) => String::new(),
        ("", Some(second)) => second.to_owned(),
        (first, None) => first.to_owned(),
        (first, Some(second)) => format!("{first}, {second}"),
    }
}

fn nonempty_trimmed(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn coerce_id(value: Option<&Value>) -> Option<String> {
    let value = value?;
    let string = match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => {
            if let Some(integer) = value.as_i64() {
                integer.to_string()
            } else if let Some(unsigned) = value.as_u64() {
                unsigned.to_string()
            } else {
                value.as_f64()?.to_string()
            }
        }
        _ => return None,
    };
    let string = string.trim();
    (!string.is_empty()).then(|| string.to_owned())
}

fn has_http_scheme(value: &str) -> bool {
    value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || value
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn unexpected_shape(provider: &str, json: &Value, expected: &str) -> String {
    let keys = json
        .as_object()
        .map(|object| object.keys().cloned().collect::<Vec<_>>().join(", "))
        .unwrap_or_else(|| json_type(json).to_owned());
    format!("{provider}: unexpected API response — expected {expected}, got {keys}")
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({"error": message}))).into_response()
}

fn is_false(value: &bool) -> bool {
    !value
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    };

    use super::*;

    struct StaticJsonFetcher {
        responses: HashMap<String, Result<Value, String>>,
        calls: Mutex<Vec<String>>,
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct LeverFetchCall {
        url: String,
        timeout: Duration,
        max_bytes: usize,
        retry_transient: bool,
    }

    struct LeverTestFetcher {
        responses: Mutex<HashMap<String, VecDeque<Result<Value, LeverJsonFetchError>>>>,
        calls: Mutex<Vec<LeverFetchCall>>,
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct AshbyFetchCall {
        kind: &'static str,
        url: String,
        timeout: Duration,
        max_bytes: usize,
    }

    struct AshbyTestFetcher {
        json_responses: Mutex<HashMap<String, VecDeque<Result<Value, AshbyJsonFetchError>>>>,
        text_responses: HashMap<String, Result<String, String>>,
        calls: Mutex<Vec<AshbyFetchCall>>,
    }

    struct BambooHrFixtureFetcher {
        list: Result<portals_verify::BambooHrListResponse, String>,
        responses: HashMap<String, Result<Value, String>>,
        calls: Mutex<Vec<String>>,
    }

    struct ConcurrentJsonFetcher {
        active: AtomicUsize,
        maximum: AtomicUsize,
        calls: AtomicUsize,
    }

    struct SmartRecruitersDetailConcurrencyFetcher {
        active: AtomicUsize,
        maximum: AtomicUsize,
    }

    struct RedirectingJsonFetcher {
        responses: HashMap<String, Result<Value, String>>,
        redirects: HashMap<String, Result<Option<String>, String>>,
        json_calls: Mutex<Vec<String>>,
        redirect_calls: Mutex<Vec<String>>,
    }

    struct StaticHtmlFetcher {
        responses: HashMap<String, Result<String, String>>,
        calls: Mutex<Vec<String>>,
    }

    impl JsonFetcher for StaticJsonFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(url.to_owned());
                self.responses
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected request: {url}")))
            })
        }
    }

    impl JsonFetcher for LeverTestFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            Box::pin(async move { Err(format!("unexpected Lever test request: {url}")) })
        }

        fn fetch_lever_json<'a>(
            &'a self,
            url: &'a str,
            timeout: Duration,
            max_bytes: usize,
            retry_transient: bool,
        ) -> LeverJsonFetchFuture<'a> {
            self.calls.lock().unwrap().push(LeverFetchCall {
                url: url.to_owned(),
                timeout,
                max_bytes,
                retry_transient,
            });
            let response = self
                .responses
                .lock()
                .unwrap()
                .get_mut(url)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| {
                    Err(LeverJsonFetchError::Request(format!(
                        "unexpected Lever test request: {url}"
                    )))
                });
            Box::pin(async move { response })
        }
    }

    impl JsonFetcher for AshbyTestFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            Box::pin(async move { Err(format!("unexpected generic Ashby request: {url}")) })
        }

        fn fetch_ashby_json<'a>(
            &'a self,
            url: &'a str,
            timeout: Duration,
            max_bytes: usize,
        ) -> AshbyJsonFetchFuture<'a> {
            self.calls.lock().unwrap().push(AshbyFetchCall {
                kind: "json",
                url: url.to_owned(),
                timeout,
                max_bytes,
            });
            let response = self
                .json_responses
                .lock()
                .unwrap()
                .get_mut(url)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| {
                    Err(AshbyJsonFetchError::Request(format!(
                        "unexpected Ashby JSON request: {url}"
                    )))
                });
            Box::pin(async move { response })
        }

        fn fetch_ashby_embed<'a>(
            &'a self,
            url: &'a str,
            timeout: Duration,
            max_bytes: usize,
        ) -> TextFetchFuture<'a> {
            self.calls.lock().unwrap().push(AshbyFetchCall {
                kind: "embed",
                url: url.to_owned(),
                timeout,
                max_bytes,
            });
            let response = self
                .text_responses
                .get(url)
                .cloned()
                .unwrap_or_else(|| Err(format!("unexpected Ashby embed request: {url}")));
            Box::pin(async move { response })
        }
    }

    impl JsonFetcher for BambooHrFixtureFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            self.calls.lock().unwrap().push(url.to_owned());
            Box::pin(async move {
                self.responses
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected request: {url}")))
            })
        }

        fn fetch_bamboohr_list<'a>(
            &'a self,
            url: &'a str,
            _timeout: Duration,
            _max_bytes: usize,
        ) -> BambooHrFetchFuture<'a> {
            self.calls.lock().unwrap().push(url.to_owned());
            Box::pin(async move { self.list.clone() })
        }
    }

    impl JsonFetcher for ConcurrentJsonFetcher {
        fn fetch<'a>(&'a self, _url: &'a str) -> JsonFetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let active = self.active.fetch_add(1, Ordering::Relaxed) + 1;
                self.maximum.fetch_max(active, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(15)).await;
                self.active.fetch_sub(1, Ordering::Relaxed);
                Ok(serde_json::json!({
                    "descriptionPlain": "Minimum qualifications\n1+ years of experience"
                }))
            })
        }
    }

    impl JsonFetcher for SmartRecruitersDetailConcurrencyFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            Box::pin(async move {
                if url.contains("/postings?") {
                    return Ok(json!({
                        "content": (0..12).map(|id| json!({
                            "id": format!("posting-{id}"),
                            "name": format!("Engineer {id}")
                        })).collect::<Vec<_>>()
                    }));
                }
                let active = self.active.fetch_add(1, Ordering::Relaxed) + 1;
                self.maximum.fetch_max(active, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(20)).await;
                self.active.fetch_sub(1, Ordering::Relaxed);
                Ok(json!({"jobAd":{"sections":{"jobDescription":{"text":"<p>Role details</p>"}}}}))
            })
        }
    }

    impl JsonFetcher for RedirectingJsonFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            Box::pin(async move {
                self.json_calls.lock().unwrap().push(url.to_owned());
                self.responses
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected request: {url}")))
            })
        }

        fn redirect<'a>(&'a self, url: &'a str) -> RedirectFetchFuture<'a> {
            Box::pin(async move {
                self.redirect_calls.lock().unwrap().push(url.to_owned());
                self.redirects
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected redirect lookup: {url}")))
            })
        }
    }

    impl JsonFetcher for StaticHtmlFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            Box::pin(async move { Err(format!("unexpected JSON request: {url}")) })
        }

        fn fetch_text<'a>(&'a self, url: &'a str) -> TextFetchFuture<'a> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(url.to_owned());
                self.responses
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected HTML request: {url}")))
            })
        }
    }

    fn static_json_fetcher(
        responses: HashMap<String, Result<Value, String>>,
    ) -> Arc<StaticJsonFetcher> {
        Arc::new(StaticJsonFetcher {
            responses,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn lever_test_fetcher(
        responses: impl IntoIterator<Item = (String, Result<Value, LeverJsonFetchError>)>,
    ) -> Arc<LeverTestFetcher> {
        let mut queued = HashMap::<String, VecDeque<_>>::new();
        for (url, response) in responses {
            queued.entry(url).or_default().push_back(response);
        }
        Arc::new(LeverTestFetcher {
            responses: Mutex::new(queued),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn ashby_test_fetcher(
        json_responses: impl IntoIterator<Item = (String, Result<Value, AshbyJsonFetchError>)>,
        text_responses: HashMap<String, Result<String, String>>,
    ) -> Arc<AshbyTestFetcher> {
        let mut queued = HashMap::<String, VecDeque<_>>::new();
        for (url, response) in json_responses {
            queued.entry(url).or_default().push_back(response);
        }
        Arc::new(AshbyTestFetcher {
            json_responses: Mutex::new(queued),
            text_responses,
            calls: Mutex::new(Vec::new()),
        })
    }

    #[tokio::test]
    async fn ac_258_fetch_resolved_jd_uses_provider_adapter() {
        let request = crate::jd_fetch::resolve_jd_request(
            "https://jobs.lever.co/acme/abc-123?source=careers",
        )
        .unwrap();
        let api_url = request.api_url.clone();
        let description = format!(
            "Minimum qualifications\nPython and Kubernetes experience. {}",
            "The role works across product teams to deliver clear outcomes. ".repeat(4)
        );
        let fetcher = static_json_fetcher(HashMap::from([(
            api_url.clone(),
            Ok(json!({"descriptionPlain": description})),
        )]));
        let fetcher_trait: Arc<dyn JsonFetcher> = fetcher.clone();
        let cache: AshbyBoardCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

        let result = fetch_jd_description(&request, &fetcher_trait, &cache, None)
            .await
            .unwrap()
            .unwrap();
        assert!(result.contains("Python"));
        assert!(result.contains("Kubernetes"));
        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api_url]);
    }

    fn ac_232_drop_filter() -> experience_filter::ExperienceFilter {
        experience_filter::ExperienceFilter {
            band: experience_filter::ExperienceBand {
                years: 2.0,
                stretch_years: 0.0,
            },
            action: experience_filter::ExperienceAction::Drop,
            concurrency: 4,
        }
    }

    fn ac_232_board(job: Job, filter: &experience_filter::ExperienceFilter) -> BoardResult {
        ac_232_board_with_jobs(vec![job], filter)
    }

    fn ac_232_board_with_jobs(
        jobs: Vec<Job>,
        filter: &experience_filter::ExperienceFilter,
    ) -> BoardResult {
        filtered_board_result(
            "Acme".to_owned(),
            Feed::Greenhouse,
            FeedResult {
                jobs,
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                experience: Some(filter),
                ..ScanFilters::default()
            },
        )
    }

    #[test]
    fn ac_232_experience_concurrency_defaults_and_caps() {
        for (yaml, expected) in [
            ("enabled: true\nyears: 3\n", 4),
            ("enabled: true\nyears: 3\nconcurrency: 1\n", 1),
            ("enabled: true\nyears: 3\nconcurrency: 16\n", 16),
            ("enabled: true\nyears: 3\nconcurrency: 17\n", 4),
            ("enabled: true\nyears: 3\nconcurrency: 2.5\n", 4),
        ] {
            let config = profile::parse_yaml(yaml).unwrap();
            let (filter, warning) = experience_filter::resolve_filter(Some(&config), None);
            assert_eq!(filter.unwrap().concurrency, expected, "{yaml}");
            assert_eq!(warning, None, "{yaml}");
        }
    }

    #[tokio::test]
    async fn ac_232_full_jd_replaces_listing_and_drops_confident_out() {
        let filter = ac_232_drop_filter();
        let job = Job {
            title: "Engineer".to_owned(),
            url: "https://boards.greenhouse.io/acme/jobs/123".to_owned(),
            company: "Acme".to_owned(),
            description: Some("2+ years of experience required".to_owned()),
            experience_text: Some("<p>2+ years of experience required</p>".to_owned()),
            ..Job::default()
        };
        let api_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs/123?content=true";
        let fetcher = Arc::new(StaticJsonFetcher {
            responses: HashMap::from([(
                api_url.to_owned(),
                Ok(serde_json::json!({
                    "content": "<h2>Minimum qualifications</h2><ul><li>8+ years of experience required</li></ul>"
                })),
            )]),
            calls: Mutex::new(Vec::new()),
        });
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api_url]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 0);
        assert_eq!(board.filtered_experience, 1);
        assert!(board.jobs.is_empty());
        assert_eq!(board.history_offers.len(), 1);
        assert_eq!(board.history_offers[0].1, "skipped_experience");
    }

    #[tokio::test]
    async fn ac_232_full_jd_failure_falls_back_to_listing_and_keeps_job() {
        let filter = ac_232_drop_filter();
        let job = Job {
            title: "Engineer".to_owned(),
            url: "https://boards.greenhouse.io/acme/jobs/123".to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("<p>8+ years of experience required</p>".to_owned()),
            ..Job::default()
        };
        let api_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs/123?content=true";
        let fetcher = static_json_fetcher(HashMap::from([(
            api_url.to_owned(),
            Err("HTTP 503".to_owned()),
        )]));
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher).await;

        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        assert_eq!(board.jobs.len(), 1);
        assert_eq!(
            board.jobs[0].years.as_ref().unwrap().source,
            Some("listing")
        );
        assert_eq!(board.jobs[0].years.as_ref().unwrap().verdict, "unknown");
        assert_eq!(
            board.jobs[0].years.as_ref().unwrap().error.as_deref(),
            Some("HTTP 503")
        );
    }

    #[tokio::test]
    async fn ac_233_lever_and_ashby_full_jd_replace_listing() {
        let filter = ac_232_drop_filter();
        let lever_url = "https://jobs.lever.co/acme/lever-123";
        let ashby_url = "https://jobs.ashbyhq.com/acme/ashby-123";
        let lever_api = "https://api.lever.co/v0/postings/acme/lever-123";
        let ashby_api = "https://api.ashbyhq.com/posting-api/job-board/acme";
        let fetcher = Arc::new(StaticJsonFetcher {
            responses: HashMap::from([
                (
                    lever_api.to_owned(),
                    Ok(serde_json::json!({
                        "descriptionPlain": "Minimum qualifications\n8+ years of experience required"
                    })),
                ),
                (
                    ashby_api.to_owned(),
                    Ok(serde_json::json!({
                        "jobs": [{
                            "id": "ASHBY-123",
                            "descriptionPlain": "Minimum qualifications\n1+ years of experience required"
                        }]
                    })),
                ),
            ]),
            calls: Mutex::new(Vec::new()),
        });
        let mut board = ac_232_board(Job::default(), &filter);
        board.found = 2;
        board.jobs = vec![
            Job {
                title: "Lever role".to_owned(),
                url: lever_url.to_owned(),
                company: "Acme".to_owned(),
                description: Some("1+ years of experience required".to_owned()),
                experience_text: Some("1+ years of experience required".to_owned()),
                ..Job::default()
            },
            Job {
                title: "Ashby role".to_owned(),
                url: ashby_url.to_owned(),
                company: "Acme".to_owned(),
                description: Some("8+ years of experience required".to_owned()),
                experience_text: Some("8+ years of experience required".to_owned()),
                ..Job::default()
            },
        ];
        board.accepted = board.jobs.len();

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![lever_api.to_owned(), ashby_api.to_owned()];
        expected.sort();
        assert_eq!(calls, expected);
        assert_eq!(board.found, 2);
        assert_eq!(board.filtered_experience, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.jobs[0].url, ashby_url);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("ats"));
        assert_eq!(years.verdict, "in");
        assert_eq!(years.label, "1+");
    }

    #[tokio::test]
    async fn ac_233_ashby_board_result_and_failure_are_cached() {
        let filter = ac_232_drop_filter();
        let api = "https://api.ashbyhq.com/posting-api/job-board/acme";
        let jobs = ["job-a", "job-b"]
            .into_iter()
            .map(|job_id| Job {
                title: job_id.to_owned(),
                url: format!("https://jobs.ashbyhq.com/acme/{job_id}"),
                company: "Acme".to_owned(),
                description: Some("8+ years of experience required".to_owned()),
                experience_text: Some("8+ years of experience required".to_owned()),
                ..Job::default()
            })
            .collect::<Vec<_>>();
        let fetcher = Arc::new(StaticJsonFetcher {
            responses: HashMap::from([(
                api.to_owned(),
                Ok(serde_json::json!({
                    "jobs": [
                        {"id": "JOB-A", "descriptionPlain": "Minimum qualifications\n8+ years of experience"},
                        {"id": "job-b", "descriptionPlain": "Minimum qualifications\n9+ years of experience"}
                    ]
                })),
            )]),
            calls: Mutex::new(Vec::new()),
        });
        let cache: AshbyBoardCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let mut boards = jobs
            .iter()
            .cloned()
            .map(|job| ac_232_board(job, &filter))
            .collect::<Vec<_>>();
        apply_full_experience_all(&mut boards, filter, fetcher.clone(), cache).await;
        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api]);
        assert_eq!(
            boards
                .iter()
                .map(|board| board.filtered_experience)
                .sum::<usize>(),
            2
        );
        assert!(boards.iter().all(|board| board.jobs.is_empty()));

        let failed_fetcher = static_json_fetcher(HashMap::from([(
            api.to_owned(),
            Err("HTTP 503".to_owned()),
        )]));
        let failed_cache: AshbyBoardCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let mut failed_boards = jobs
            .iter()
            .cloned()
            .map(|job| ac_232_board(job, &filter))
            .collect::<Vec<_>>();
        apply_full_experience_all(
            &mut failed_boards,
            filter,
            failed_fetcher.clone(),
            failed_cache,
        )
        .await;

        assert_eq!(
            failed_boards
                .iter()
                .map(|board| board.accepted)
                .sum::<usize>(),
            2
        );
        assert_eq!(
            failed_boards
                .iter()
                .map(|board| board.filtered_experience)
                .sum::<usize>(),
            0
        );
        assert!(
            failed_boards
                .iter()
                .flat_map(|board| &board.jobs)
                .all(|job| {
                    let years = job.years.as_ref().unwrap();
                    years.source == Some("listing")
                        && years.verdict == "unknown"
                        && years.error.as_deref() == Some("HTTP 503")
                })
        );
        assert_eq!(failed_fetcher.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn ac_233_experience_concurrency_is_scan_wide_across_boards() {
        let filter = ac_232_drop_filter();
        let filter = experience_filter::ExperienceFilter {
            concurrency: 2,
            ..filter
        };
        let mut results = (0..4)
            .map(|board_index| {
                let job = Job {
                    title: "Engineer".to_owned(),
                    url: format!("https://jobs.lever.co/acme/job-{board_index}"),
                    company: "Acme".to_owned(),
                    description: Some("8+ years of experience required".to_owned()),
                    experience_text: Some("8+ years of experience required".to_owned()),
                    ..Job::default()
                };
                ac_232_board(job, &filter)
            })
            .collect::<Vec<_>>();
        let fetcher = Arc::new(ConcurrentJsonFetcher {
            active: AtomicUsize::new(0),
            maximum: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        });
        let cache: AshbyBoardCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

        apply_full_experience_all(&mut results, filter, fetcher.clone(), cache).await;

        assert_eq!(fetcher.calls.load(Ordering::Relaxed), 4);
        assert_eq!(fetcher.maximum.load(Ordering::Relaxed), 2);
        assert!(results.iter().all(|result| {
            result.found == 1
                && result.accepted == 1
                && result.filtered_experience == 0
                && result.jobs[0].years.as_ref().unwrap().source == Some("ats")
        }));
    }

    #[tokio::test]
    async fn ac_234_workday_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let first_url = "https://acme.wd5.myworkdayjobs.com/External/job/Remote/Role_R1";
        let second_url = "https://acme.wd5.myworkdayjobs.com/External/job/Remote/Role_R2";
        let first_api =
            "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/job/Remote/Role_R1";
        let second_api =
            "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/job/Remote/Role_R2";
        let fetcher = static_json_fetcher(HashMap::from([
            (
                first_api.to_owned(),
                Ok(
                    serde_json::json!({"jobPostingInfo": {"jobDescription": "Minimum qualifications: 8+ years of experience required"}}),
                ),
            ),
            (
                second_api.to_owned(),
                Ok(
                    serde_json::json!({"jobPostingInfo": {"jobDescription": "Minimum qualifications: 1+ years of experience required"}}),
                ),
            ),
        ]));
        let mut board = ac_232_board_with_jobs(
            vec![
                Job {
                    title: "First Engineer".to_owned(),
                    url: first_url.to_owned(),
                    company: "Acme".to_owned(),
                    description: Some("2+ years of experience required".to_owned()),
                    experience_text: Some("2+ years of experience required".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Second Engineer".to_owned(),
                    url: second_url.to_owned(),
                    company: "Acme".to_owned(),
                    description: Some("8+ years of experience required".to_owned()),
                    experience_text: Some("8+ years of experience required".to_owned()),
                    ..Job::default()
                },
            ],
            &filter,
        );

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(board.found, 2);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 1);
        assert_eq!(board.jobs.len(), 1);
        assert_eq!(board.jobs[0].url, second_url);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("ats"));
        assert_eq!(years.verdict, "in");
        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![first_api.to_owned(), second_api.to_owned()];
        expected.sort();
        assert_eq!(calls, expected);
    }

    #[tokio::test]
    async fn ac_234_workday_failure_falls_back_to_listing_and_keeps_job() {
        let filter = ac_232_drop_filter();
        let job = Job {
            title: "Engineer".to_owned(),
            url: "https://acme.wd5.myworkdayjobs.com/External/job/Remote/Role_R1".to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let api = "https://acme.wd5.myworkdayjobs.com/wday/cxs/acme/External/job/Remote/Role_R1";
        let fetcher = static_json_fetcher(HashMap::from([(
            api.to_owned(),
            Err("HTTP 503".to_owned()),
        )]));
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("listing"));
        assert_eq!(years.verdict, "unknown");
        assert_eq!(years.error.as_deref(), Some("HTTP 503"));
    }

    #[tokio::test]
    async fn ac_235_smartrecruiters_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let first_url = "https://jobs.smartrecruiters.com/Acme/123456-First-Engineer";
        let second_url = "https://jobs.smartrecruiters.com/Acme/654321-Second-Engineer";
        let first_api = "https://api.smartrecruiters.com/v1/companies/Acme/postings/123456";
        let second_api = "https://api.smartrecruiters.com/v1/companies/Acme/postings/654321";
        let response = |years: &str| {
            Ok(serde_json::json!({"jobAd": {"sections": {
                "jobDescription": {"title": "Minimum qualifications", "text": format!("<p>{years} years of experience required</p>")}
            }}}))
        };
        let fetcher = static_json_fetcher(HashMap::from([
            (first_api.to_owned(), response("8+")),
            (second_api.to_owned(), response("1+")),
        ]));
        let mut board = ac_232_board_with_jobs(
            vec![
                Job {
                    title: "First Engineer".to_owned(),
                    url: first_url.to_owned(),
                    company: "Acme".to_owned(),
                    description: Some("2+ years of experience required".to_owned()),
                    experience_text: Some("2+ years of experience required".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Second Engineer".to_owned(),
                    url: second_url.to_owned(),
                    company: "Acme".to_owned(),
                    description: Some("8+ years of experience required".to_owned()),
                    experience_text: Some("8+ years of experience required".to_owned()),
                    ..Job::default()
                },
            ],
            &filter,
        );

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(board.found, 2);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 1);
        assert_eq!(board.jobs.len(), 1);
        assert_eq!(board.jobs[0].url, second_url);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("ats"));
        assert_eq!(years.verdict, "in");
        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![first_api.to_owned(), second_api.to_owned()];
        expected.sort();
        assert_eq!(calls, expected);
    }

    #[tokio::test]
    async fn ac_235_smartrecruiters_failure_falls_back_to_listing_and_keeps_job() {
        let filter = ac_232_drop_filter();
        let job = Job {
            title: "Engineer".to_owned(),
            url: "https://jobs.smartrecruiters.com/Acme/123456-Engineer".to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let api = "https://api.smartrecruiters.com/v1/companies/Acme/postings/123456";
        let fetcher = static_json_fetcher(HashMap::from([(
            api.to_owned(),
            Err("HTTP 503".to_owned()),
        )]));
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("listing"));
        assert_eq!(years.verdict, "unknown");
        assert_eq!(years.error.as_deref(), Some("HTTP 503"));
    }

    #[tokio::test]
    async fn ac_236_workable_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let first_url = "https://apply.workable.com/acme-corp/j/ABC12345";
        let second_url = "https://apply.workable.com/acme-corp/jobs/view/XYZ_99";
        let first_api = "https://apply.workable.com/api/v2/accounts/acme-corp/jobs/ABC12345";
        let second_api = "https://apply.workable.com/api/v2/accounts/acme-corp/jobs/XYZ_99";
        let response = |shortcode: &str, years: &str| {
            Ok(serde_json::json!({
                "shortcode": shortcode,
                "title": "Engineer",
                "description": format!("<p>Minimum qualifications: {years} years of experience required</p>")
            }))
        };
        let fetcher = static_json_fetcher(HashMap::from([
            (first_api.to_owned(), response("ABC12345", "8+")),
            (second_api.to_owned(), response("XYZ_99", "1+")),
        ]));
        let mut board = ac_232_board_with_jobs(
            vec![
                Job {
                    title: "First Engineer".to_owned(),
                    url: first_url.to_owned(),
                    company: "Acme".to_owned(),
                    description: Some("2+ years of experience required".to_owned()),
                    experience_text: Some("2+ years of experience required".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Second Engineer".to_owned(),
                    url: second_url.to_owned(),
                    company: "Acme".to_owned(),
                    description: Some("8+ years of experience required".to_owned()),
                    experience_text: Some("8+ years of experience required".to_owned()),
                    ..Job::default()
                },
            ],
            &filter,
        );

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(board.found, 2);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 1);
        assert_eq!(board.jobs.len(), 1);
        assert_eq!(board.jobs[0].url, second_url);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("ats"));
        assert_eq!(years.verdict, "in");
        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![first_api.to_owned(), second_api.to_owned()];
        expected.sort();
        assert_eq!(calls, expected);
    }

    #[tokio::test]
    async fn ac_236_workable_failure_falls_back_to_listing_and_keeps_job() {
        let filter = ac_232_drop_filter();
        let job = Job {
            title: "Engineer".to_owned(),
            url: "https://apply.workable.com/acme-corp/j/ABC12345".to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let api = "https://apply.workable.com/api/v2/accounts/acme-corp/jobs/ABC12345";
        let fetcher = static_json_fetcher(HashMap::from([(
            api.to_owned(),
            Err("HTTP 503".to_owned()),
        )]));
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("listing"));
        assert_eq!(years.verdict, "unknown");
        assert_eq!(years.error.as_deref(), Some("HTTP 503"));
    }

    #[tokio::test]
    async fn ac_236_workable_short_link_validates_redirect_and_falls_back_when_invalid() {
        let filter = ac_232_drop_filter();
        let share_url = "https://apply.workable.com/j/ABC12345";
        let api = "https://apply.workable.com/api/v2/accounts/acme-corp/jobs/ABC12345";
        let success = Arc::new(RedirectingJsonFetcher {
            responses: HashMap::from([(
                api.to_owned(),
                Ok(serde_json::json!({
                    "shortcode": "ABC12345",
                    "title": "Engineer",
                    "description": "<p>Minimum qualifications: 1+ years of experience required</p>"
                })),
            )]),
            redirects: HashMap::from([(
                share_url.to_owned(),
                Ok(Some("/acme-corp/j/ABC12345".to_owned())),
            )]),
            json_calls: Mutex::new(Vec::new()),
            redirect_calls: Mutex::new(Vec::new()),
        });
        let job = Job {
            title: "Engineer".to_owned(),
            url: share_url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job.clone(), &filter);

        apply_full_experience(&mut board, filter, success.clone()).await;

        assert_eq!(*success.redirect_calls.lock().unwrap(), vec![share_url]);
        assert_eq!(*success.json_calls.lock().unwrap(), vec![api]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("ats"));
        assert_eq!(years.verdict, "in");

        let invalid = Arc::new(RedirectingJsonFetcher {
            responses: HashMap::new(),
            redirects: HashMap::from([(
                share_url.to_owned(),
                Ok(Some("https://evil.example/acme-corp/j/ABC12345".to_owned())),
            )]),
            json_calls: Mutex::new(Vec::new()),
            redirect_calls: Mutex::new(Vec::new()),
        });
        let mut fallback = ac_232_board(job, &filter);

        apply_full_experience(&mut fallback, filter, invalid.clone()).await;

        assert!(invalid.json_calls.lock().unwrap().is_empty());
        assert_eq!(fallback.found, 1);
        assert_eq!(fallback.accepted, 1);
        assert_eq!(fallback.filtered_experience, 0);
        let years = fallback.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("listing"));
        assert_eq!(years.verdict, "unknown");
        assert_eq!(
            years.error.as_deref(),
            Some("Workable share link did not resolve to this posting")
        );
    }

    #[tokio::test]
    async fn ac_237_bamboohr_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let first_url = "https://acme.bamboohr.com/careers/111";
        let second_url = "https://acme.bamboohr.com/careers/222/";
        let first_api = "https://acme.bamboohr.com/careers/111/detail";
        let second_api = "https://acme.bamboohr.com/careers/222/detail";
        let response = |id: &str, years: &str| {
            Ok(serde_json::json!({"result": {"jobOpening": {
                "jobOpeningStatus": "Open",
                "jobOpeningShareUrl": format!("https://acme.bamboohr.com/careers/{id}"),
                "jobOpeningName": "Engineer",
                "description": format!("<p>Minimum qualifications: {years} years of experience required</p>")
            }}}))
        };
        let fetcher = static_json_fetcher(HashMap::from([
            (first_api.to_owned(), response("111", "8+")),
            (second_api.to_owned(), response("222", "1+")),
        ]));
        let mut board = ac_232_board_with_jobs(
            vec![
                Job {
                    title: "First Engineer".to_owned(),
                    url: first_url.to_owned(),
                    company: "Acme".to_owned(),
                    description: Some("2+ years of experience required".to_owned()),
                    experience_text: Some("2+ years of experience required".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Second Engineer".to_owned(),
                    url: second_url.to_owned(),
                    company: "Acme".to_owned(),
                    description: Some("8+ years of experience required".to_owned()),
                    experience_text: Some("8+ years of experience required".to_owned()),
                    ..Job::default()
                },
            ],
            &filter,
        );

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(board.found, 2);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 1);
        assert_eq!(board.jobs.len(), 1);
        assert_eq!(board.jobs[0].url, second_url);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("ats"));
        assert_eq!(years.verdict, "in");
        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![first_api.to_owned(), second_api.to_owned()];
        expected.sort();
        assert_eq!(calls, expected);
    }

    #[tokio::test]
    async fn ac_237_bamboohr_failure_falls_back_to_listing_and_keeps_job() {
        let filter = ac_232_drop_filter();
        let job = Job {
            title: "Engineer".to_owned(),
            url: "https://acme.bamboohr.com/careers/12345".to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let api = "https://acme.bamboohr.com/careers/12345/detail";
        let fetcher = static_json_fetcher(HashMap::from([(
            api.to_owned(),
            Err("HTTP 503".to_owned()),
        )]));
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("listing"));
        assert_eq!(years.verdict, "unknown");
        assert_eq!(years.error.as_deref(), Some("HTTP 503"));
    }

    #[tokio::test]
    async fn ac_238_greenhouse_embedded_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let posting_url = "http://careers.example.com/detail/7823005003/?gh_jid=7823005003";
        let embed_url = "https://boards.greenhouse.io/embed/job_app?token=7823005003";
        let job_api =
            "https://boards-api.greenhouse.io/v1/boards/celonis/jobs/7823005003?content=true";
        let fetcher = Arc::new(RedirectingJsonFetcher {
            responses: HashMap::from([(
                job_api.to_owned(),
                Ok(serde_json::json!({
                    "id": 7823005003_u64,
                    "content": "<h2>Minimum qualifications</h2><p>1+ years of experience required</p>"
                })),
            )]),
            redirects: HashMap::from([(
                embed_url.to_owned(),
                Ok(Some(
                    "https://job-boards.greenhouse.io/embed/job_app?for=celonis&token=7823005003"
                        .to_owned(),
                )),
            )]),
            json_calls: Mutex::new(Vec::new()),
            redirect_calls: Mutex::new(Vec::new()),
        });
        let job = Job {
            title: "Engineer".to_owned(),
            url: posting_url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.redirect_calls.lock().unwrap(), vec![embed_url]);
        assert_eq!(*fetcher.json_calls.lock().unwrap(), vec![job_api]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        assert_eq!(board.jobs.len(), 1);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("ats"));
        assert_eq!(years.verdict, "in");
    }

    #[tokio::test]
    async fn ac_238_greenhouse_embedded_invalid_redirect_falls_back_to_listing() {
        let filter = ac_232_drop_filter();
        let posting_url = "https://careers.example.com/job?gh_jid=7823005003";
        let embed_url = "https://boards.greenhouse.io/embed/job_app?token=7823005003";
        let fetcher = Arc::new(RedirectingJsonFetcher {
            responses: HashMap::new(),
            redirects: HashMap::from([(
                embed_url.to_owned(),
                Ok(Some(
                    "https://evil.example/embed/job_app?for=celonis&token=7823005003".to_owned(),
                )),
            )]),
            json_calls: Mutex::new(Vec::new()),
            redirect_calls: Mutex::new(Vec::new()),
        });
        let job = Job {
            title: "Engineer".to_owned(),
            url: posting_url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.redirect_calls.lock().unwrap(), vec![embed_url]);
        assert!(fetcher.json_calls.lock().unwrap().is_empty());
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("listing"));
        assert_eq!(years.verdict, "unknown");
        assert_eq!(
            years.error.as_deref(),
            Some("Greenhouse embedded posting redirect did not resolve to this job")
        );
    }

    #[tokio::test]
    async fn ac_239_himalayas_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let posting_url =
            "https://himalayas.app/companies/fixture-labs/jobs/product-manager?utm_source=api";
        let api_url = "https://himalayas.app/jobs/api/companies/fixture-labs/jobs/product-manager";
        let description = format!(
            "<h2>Minimum qualifications</h2><p>3 years of experience required.</p>{}",
            "<p>Build useful software with a thoughtful distributed team.</p>".repeat(12)
        );
        let fetcher = static_json_fetcher(HashMap::from([(
            api_url.to_owned(),
            Ok(serde_json::json!({"job": {
                "title": "Product Manager",
                "companyName": "Fixture Labs",
                "companySlug": "fixture-labs",
                "guid": "https://himalayas.app/companies/fixture-labs/jobs/product-manager",
                "applicationLink": posting_url,
                "description": description,
                "locationRestrictions": [],
                "timezoneRestrictions": [0, 1],
                "pubDate": 1793664000_u64,
                "expiryDate": 4102444800_u64
            }})),
        )]));
        let job = Job {
            title: "Product Manager".to_owned(),
            url: posting_url.to_owned(),
            company: "Fixture Labs".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api_url]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 0);
        assert_eq!(board.filtered_experience, 1);
        assert!(board.jobs.is_empty());
    }

    #[tokio::test]
    async fn ac_239_himalayas_unverified_response_falls_back_to_listing() {
        let filter = ac_232_drop_filter();
        let posting_url = "https://himalayas.app/companies/fixture-labs/jobs/product-manager";
        let api_url = "https://himalayas.app/jobs/api/companies/fixture-labs/jobs/product-manager";
        let description =
            "1+ years of experience required. ".to_owned() + &"Full posting text. ".repeat(40);
        let fetcher = static_json_fetcher(HashMap::from([(
            api_url.to_owned(),
            Ok(serde_json::json!({"job": {
                "title": "Product Manager",
                "companyName": "Fixture Labs",
                "companySlug": "fixture-labs",
                "guid": "https://himalayas.app/companies/other-company/jobs/product-manager",
                "applicationLink": "https://himalayas.app/companies/fixture-labs/jobs/product-manager",
                "description": description,
                "locationRestrictions": [],
                "timezoneRestrictions": [],
                "pubDate": 1793664000_u64,
                "expiryDate": 4102444800_u64
            }})),
        )]));
        let job = Job {
            title: "Product Manager".to_owned(),
            url: posting_url.to_owned(),
            company: "Fixture Labs".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api_url]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("listing"));
        assert_eq!(years.verdict, "unknown");
        assert!(years.error.is_some());
    }

    #[tokio::test]
    async fn ac_240_hibob_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let posting_url =
            "https://acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000001";
        let api_url = "https://acme.careers.hibob.com/api/job-ad/0b1c2d3e-0000-4000-8000-000000000001/application-form";
        let fetcher = static_json_fetcher(HashMap::from([(
            api_url.to_owned(),
            Ok(serde_json::json!({"data": {"jobAd": {
                "title": "Engineer",
                "jobDescription": {
                    "/jobDescription/description": {
                        "value": format!("<h2>Minimum qualifications</h2><p>3 years of experience required.</p>{}", "Build reliable software. ".repeat(12))
                    }
                }
            }}})),
        )]));
        let job = Job {
            title: "Engineer".to_owned(),
            url: posting_url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api_url]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 0, "accepted jobs: {:?}", board.jobs);
        assert_eq!(board.filtered_experience, 1);
        assert!(board.jobs.is_empty());
    }

    #[tokio::test]
    async fn ac_240_hibob_failure_falls_back_to_listing() {
        let filter = ac_232_drop_filter();
        let first_url = "https://acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000001";
        let second_url = "https://acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000002";
        let first_api = "https://acme.careers.hibob.com/api/job-ad/0b1c2d3e-0000-4000-8000-000000000001/application-form";
        let second_api = "https://acme.careers.hibob.com/api/job-ad/0b1c2d3e-0000-4000-8000-000000000002/application-form";
        let fetcher = static_json_fetcher(HashMap::from([
            (first_api.to_owned(), Err("HTTP 503".to_owned())),
            (
                second_api.to_owned(),
                Ok(serde_json::json!({"data": {"jobAd": {
                    "title": "Engineer",
                    "jobDescription": {"/jobDescription/description": {"value": "  "}}
                }}})),
            ),
        ]));
        let job = |url: &str| Job {
            title: "Engineer".to_owned(),
            url: url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board_with_jobs(vec![job(first_url), job(second_url)], &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![first_api.to_owned(), second_api.to_owned()];
        expected.sort();
        assert_eq!(calls, expected);
        assert_eq!(board.found, 2);
        assert_eq!(board.accepted, 2);
        assert_eq!(board.filtered_experience, 0);
        assert_eq!(board.jobs.len(), 2);
        for job in &board.jobs {
            let years = job.years.as_ref().unwrap();
            assert_eq!(years.source, Some("listing"));
            assert_eq!(years.verdict, "unknown");
            assert!(years.error.is_some());
        }
    }

    #[tokio::test]
    async fn ac_241_hirehive_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let posting_url = "https://acme.hirehive.com/backend-engineer-berlin-Ab12Cd";
        let api_url = "https://acme.hirehive.com/api/v2/jobs/job_Ab12Cd";
        let fetcher = static_json_fetcher(HashMap::from([(
            api_url.to_owned(),
            Ok(serde_json::json!({
                "id": "job_Ab12Cd",
                "title": "Backend Engineer",
                "description": {"html": format!("<h2>Minimum qualifications</h2><p>3 years of experience required.</p>{}", "Build reliable software. ".repeat(12))}
            })),
        )]));
        let job = Job {
            title: "Backend Engineer".to_owned(),
            url: posting_url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api_url]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 0);
        assert_eq!(board.filtered_experience, 1);
        assert!(board.jobs.is_empty());
    }

    #[tokio::test]
    async fn ac_241_hirehive_failure_falls_back_to_listing() {
        let filter = ac_232_drop_filter();
        let first_url = "https://acme.hirehive.com/senior-engineer-Ab12Cd";
        let second_url = "https://acme.hirehive.com/job/214176/engineer";
        let first_api = "https://acme.hirehive.com/api/v2/jobs/job_Ab12Cd";
        let second_api = "https://acme.hirehive.com/api/v1/jobs/214176";
        let fetcher = static_json_fetcher(HashMap::from([
            (
                first_api.to_owned(),
                Ok(serde_json::json!({
                    "id": "job_Other1",
                    "title": "Engineer",
                    "description": {"html": "<p>3 years of experience required.</p>"}
                })),
            ),
            (second_api.to_owned(), Err("HTTP 503".to_owned())),
        ]));
        let job = |url: &str| Job {
            title: "Engineer".to_owned(),
            url: url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board_with_jobs(vec![job(first_url), job(second_url)], &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![first_api.to_owned(), second_api.to_owned()];
        expected.sort();
        assert_eq!(calls, expected);
        assert_eq!(board.found, 2);
        assert_eq!(board.accepted, 2);
        assert_eq!(board.filtered_experience, 0);
        assert_eq!(board.jobs.len(), 2);
        for job in &board.jobs {
            let years = job.years.as_ref().unwrap();
            assert_eq!(years.source, Some("listing"));
            assert_eq!(years.verdict, "unknown");
            assert!(years.error.is_some());
        }
    }

    #[tokio::test]
    async fn ac_242_ultipro_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let posting_url = "https://recruiting2.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10";
        let api_url = posting_url.to_owned();
        let description = format!(
            "<h2>Minimum qualifications</h2><p>3 years of experience required.</p>{}",
            "Build reliable software. ".repeat(12)
        );
        let record = json!({
            "Id": "5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "Title": "Engineer",
            "Description": description
        });
        let html = format!("<script>CandidateOpportunityDetail({record});</script>");
        let fetcher = Arc::new(StaticHtmlFetcher {
            responses: HashMap::from([(api_url.clone(), Ok(html))]),
            calls: Mutex::new(Vec::new()),
        });
        let job = Job {
            title: "Engineer".to_owned(),
            url: posting_url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api_url]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 0);
        assert_eq!(board.filtered_experience, 1);
        assert!(board.jobs.is_empty());
    }

    #[tokio::test]
    async fn ac_242_ultipro_failure_falls_back_to_listing() {
        let filter = ac_232_drop_filter();
        let first_url = "https://recruiting.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10";
        let second_url = "https://recruiting.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a11";
        let first_api = first_url.to_owned();
        let second_api = second_url.to_owned();
        let mismatched = json!({
            "Id": "00000000-0000-4000-8000-000000000000",
            "Title": "Engineer",
            "Description": "<p>1 year of experience required.</p>"
        });
        let fetcher = Arc::new(StaticHtmlFetcher {
            responses: HashMap::from([
                (first_api.clone(), Err("HTTP 503".to_owned())),
                (
                    second_api.clone(),
                    Ok(format!("CandidateOpportunityDetail({mismatched})")),
                ),
            ]),
            calls: Mutex::new(Vec::new()),
        });
        let job = |url: &str| Job {
            title: "Engineer".to_owned(),
            url: url.to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board_with_jobs(vec![job(first_url), job(second_url)], &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![first_api, second_api];
        expected.sort();
        assert_eq!(calls, expected);
        assert_eq!(board.found, 2);
        assert_eq!(board.accepted, 2);
        assert_eq!(board.filtered_experience, 0);
        for job in &board.jobs {
            let years = job.years.as_ref().unwrap();
            assert_eq!(years.source, Some("listing"));
            assert_eq!(years.verdict, "unknown");
            assert!(years.error.is_some());
        }
    }

    #[tokio::test]
    async fn ac_243_zoho_recruit_full_jd_annotates_and_drops_by_full_text() {
        let filter = ac_232_drop_filter();
        let posting_url = "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853029/Senior-DevOps-Engineer";
        let api_url = "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853029";
        let record = json!([{
            "id": "100000000001853029",
            "Posting_Title": "Senior DevOps Engineer",
            "Job_Description": format!(
                "<h2>Minimum qualifications</h2><p>3 years of experience required.</p>{}",
                "Build reliable software. ".repeat(12)
            )
        }]);
        let html = format!("var jobs = JSON.parse('{record}');");
        let fetcher = Arc::new(StaticHtmlFetcher {
            responses: HashMap::from([(api_url.to_owned(), Ok(html))]),
            calls: Mutex::new(Vec::new()),
        });
        let job = Job {
            title: "Senior DevOps Engineer".to_owned(),
            url: posting_url.to_owned(),
            company: "ExampleCo".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert_eq!(*fetcher.calls.lock().unwrap(), vec![api_url]);
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 0);
        assert_eq!(board.filtered_experience, 1);
        assert!(board.jobs.is_empty());
    }

    #[tokio::test]
    async fn ac_243_zoho_recruit_failure_falls_back_to_listing() {
        let filter = ac_232_drop_filter();
        let first_url = "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853029/Senior-DevOps-Engineer";
        let second_url =
            "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853030/Engineer";
        let first_api = "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853029";
        let second_api = "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853030";
        let mismatched = json!([{
            "id": "999999999999999999",
            "Posting_Title": "Engineer",
            "Job_Description": "<p>1 year of experience required.</p>"
        }]);
        let fetcher = Arc::new(StaticHtmlFetcher {
            responses: HashMap::from([
                (first_api.to_owned(), Err("HTTP 503".to_owned())),
                (
                    second_api.to_owned(),
                    Ok(format!("var jobs = JSON.parse('{mismatched}');")),
                ),
            ]),
            calls: Mutex::new(Vec::new()),
        });
        let job = |url: &str| Job {
            title: "Engineer".to_owned(),
            url: url.to_owned(),
            company: "ExampleCo".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let mut board = ac_232_board_with_jobs(vec![job(first_url), job(second_url)], &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![first_api.to_owned(), second_api.to_owned()];
        expected.sort();
        assert_eq!(calls, expected);
        assert_eq!(board.found, 2);
        assert_eq!(board.accepted, 2);
        assert_eq!(board.filtered_experience, 0);
        for job in &board.jobs {
            let years = job.years.as_ref().unwrap();
            assert_eq!(years.source, Some("listing"));
            assert_eq!(years.verdict, "unknown");
            assert!(years.error.is_some());
        }
    }

    #[tokio::test]
    async fn ac_233_unsupported_urls_keep_listing_fallback() {
        let filter = ac_232_drop_filter();
        let job = Job {
            title: "Engineer".to_owned(),
            url: "https://jobs.smartrecruiters.com/acme/invalid!".to_owned(),
            company: "Acme".to_owned(),
            description: Some("8+ years of experience required".to_owned()),
            experience_text: Some("8+ years of experience required".to_owned()),
            ..Job::default()
        };
        let fetcher = static_json_fetcher(HashMap::new());
        let mut board = ac_232_board(job, &filter);

        apply_full_experience(&mut board, filter, fetcher.clone()).await;

        assert!(fetcher.calls.lock().unwrap().is_empty());
        assert_eq!(board.found, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.filtered_experience, 0);
        let years = board.jobs[0].years.as_ref().unwrap();
        assert_eq!(years.source, Some("listing"));
        assert_eq!(years.verdict, "unknown");
        assert_eq!(years.error, None);
    }

    #[test]
    fn ac_231_profile_resolution_and_listing_safety() {
        use serde_yaml_ng::Value as YamlValue;

        let explicit =
            profile::parse_yaml("enabled: true\nyears: 2\nstretch_years: -1\naction: drop\n")
                .unwrap();
        let (filter, warning) = experience_filter::resolve_filter(Some(&explicit), Some(5.0));
        let filter = filter.unwrap();
        assert_eq!(filter.band.years, 2.0);
        assert_eq!(filter.band.stretch_years, 1.0);
        assert_eq!(filter.action, experience_filter::ExperienceAction::Drop);
        assert_eq!(warning, None);

        let from_profile = profile::parse_yaml("enabled: true\n").unwrap();
        let (filter, warning) = experience_filter::resolve_filter(Some(&from_profile), Some(5.5));
        assert_eq!(filter.unwrap().band.years, 5.5);
        assert_eq!(warning, None);

        let invalid = profile::parse_yaml("enabled: 'yes'\n").unwrap();
        let (filter, warning) = experience_filter::resolve_filter(Some(&invalid), Some(5.0));
        assert!(filter.is_none());
        assert_eq!(
            warning.as_deref(),
            Some("experience_filter.enabled must be true or false")
        );
        let missing_years = profile::parse_yaml("enabled: true\n").unwrap();
        let (filter, warning) = experience_filter::resolve_filter(Some(&missing_years), None);
        assert!(filter.is_none());
        assert!(warning.unwrap().contains("candidate.years_of_experience"));
        assert_eq!(
            experience_filter::resolve_filter(Some(&YamlValue::Bool(true)), None).1,
            Some("experience_filter must be an object".to_owned())
        );
        let disabled = profile::parse_yaml("enabled: false\n").unwrap();
        assert_eq!(
            experience_filter::resolve_filter(Some(&disabled), None),
            (None, None)
        );
        let out_of_range = profile::parse_yaml("enabled: true\nyears: 61\n").unwrap();
        let (filter, warning) = experience_filter::resolve_filter(Some(&out_of_range), None);
        assert!(filter.is_none());
        assert!(warning.unwrap().contains("no years are set"));

        let drop_filter = experience_filter::ExperienceFilter {
            band: experience_filter::ExperienceBand {
                years: 2.0,
                stretch_years: 0.0,
            },
            action: experience_filter::ExperienceAction::Drop,
            concurrency: 4,
        };
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: vec![
                    Job {
                        title: "Senior Engineer".to_owned(),
                        description: Some(
                            "8+ years of experience in backend development".to_owned(),
                        ),
                        ..Job::default()
                    },
                    Job {
                        title: "Analyst".to_owned(),
                        description: None,
                        ..Job::default()
                    },
                ],
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                experience: Some(&drop_filter),
                ..ScanFilters::default()
            },
        );
        let value = serde_json::to_value(board).unwrap();
        assert_eq!(value["found"], 2);
        assert_eq!(value["accepted"], 2);
        assert_eq!(value["jobs"][0]["years"]["source"], "listing");
        assert_eq!(value["jobs"][0]["years"]["verdict"], "unknown");
        assert_eq!(value["jobs"][0]["years"]["label"], "8+");
        assert_eq!(value["jobs"][0]["years"]["req"]["confident"], false);
        assert_eq!(value["jobs"][0]["years"]["req"]["status"], "stated");
        assert_eq!(value["jobs"][0]["years"]["req"]["min"], 8.0);
        assert_eq!(
            value["jobs"][0]["years"]["req"]["mentions"][0]["kind"],
            "required"
        );
        assert_eq!(
            value["jobs"][0]["years"]["req"]["mentions"][0]["scope"],
            "overall"
        );
        assert_eq!(
            value["jobs"][0]["years"]["req"]["mentions"][0]["degreeAlt"],
            false
        );
        assert_eq!(value["jobs"][1]["years"]["source"], Value::Null);
        assert_eq!(value["jobs"][1]["years"]["req"], Value::Null);
        assert_eq!(value["jobs"][1]["years"]["label"], "unread");

        let feed_description = "<p>Required Qualifications</p><ul><li>5 years of experience in product management</li></ul><p>Preferred Qualifications</p><ul><li>8 years of experience in fintech</li></ul>";
        let normalized = normalize_remotive(
            &json!({"jobs": [{
                "title": "Product Manager",
                "url": "https://remotive.com/remote-jobs/product/123",
                "company_name": "Acme",
                "description": feed_description,
            }]}),
            &json!({"name": "Remotive"}),
        )
        .unwrap();
        assert_eq!(
            normalized.jobs[0].experience_text.as_deref(),
            Some(feed_description)
        );
        let normalized_board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            normalized,
            &ScanFilters {
                experience: Some(&drop_filter),
                ..ScanFilters::default()
            },
        );
        let normalized_board = serde_json::to_value(normalized_board).unwrap();
        assert_eq!(normalized_board["found"], 1);
        assert_eq!(normalized_board["accepted"], 1);
        assert_eq!(normalized_board["jobs"][0]["years"]["req"]["display"], "5+");
        assert_eq!(
            normalized_board["jobs"][0]["years"]["req"]["mentions"][0]["kind"],
            "required"
        );
        assert_eq!(
            normalized_board["jobs"][0]["years"]["req"]["mentions"][1]["kind"],
            "preferred"
        );

        let unchanged = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: vec![Job {
                    description: Some("5 years of experience".to_owned()),
                    ..Job::default()
                }],
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
        );
        let unchanged = serde_json::to_value(unchanged).unwrap();
        assert!(unchanged["jobs"][0].get("years").is_none());

        let mut capped = "😀".repeat(30_000);
        capped.push_str("8 years of experience in finance");
        let annotation = experience_filter::listing_verdict(Some(&capped), drop_filter);
        assert_eq!(annotation.label, "none stated");
        assert_eq!(annotation.verdict, "unknown");
    }

    type FixtureResponse = dyn Fn(&str) -> Result<Value, String> + Send + Sync;

    struct FixtureFetcher {
        requests: Mutex<Vec<String>>,
        respond: Box<FixtureResponse>,
    }

    impl FixtureFetcher {
        fn new(respond: impl Fn(&str) -> Result<Value, String> + Send + Sync + 'static) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                respond: Box::new(respond),
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl JsonFetcher for FixtureFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            self.requests.lock().unwrap().push(url.to_owned());
            let response = (self.respond)(url);
            Box::pin(async move { response })
        }
    }

    type TextFixtureResponse = dyn Fn(&str) -> Result<String, String> + Send + Sync;

    struct TextFixtureFetcher {
        requests: Mutex<Vec<String>>,
        respond: Box<TextFixtureResponse>,
    }

    impl TextFixtureFetcher {
        fn new(respond: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                respond: Box::new(respond),
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl JsonFetcher for TextFixtureFetcher {
        fn fetch<'a>(&'a self, url: &'a str) -> JsonFetchFuture<'a> {
            Box::pin(async move { Err(format!("unexpected JSON request: {url}")) })
        }

        fn fetch_text<'a>(&'a self, url: &'a str) -> TextFetchFuture<'a> {
            self.requests.lock().unwrap().push(url.to_owned());
            let response = (self.respond)(url);
            Box::pin(async move { response })
        }
    }

    fn latin1_misread(value: &str) -> String {
        value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect()
    }

    #[test]
    fn ac_217_employment_type_filter_matches_legacy_rules() {
        assert!(parse_employment_type_filter(None).unwrap().is_none());

        let config = profile::parse_yaml("allow: [contract, part_time]").unwrap();
        let filter = parse_employment_type_filter(Some(&config))
            .unwrap()
            .unwrap();
        let jobs: Vec<Job> = [
            Some("contract"),
            Some("full_time"),
            Some("part_time"),
            Some("Contractor"),
            Some("Volunteer"),
            None,
        ]
        .into_iter()
        .map(|employment_type| Job {
            employment_type,
            ..Job::default()
        })
        .collect();
        let (accepted, rejected) = apply_employment_type_filter(jobs.clone(), Some(&filter));
        assert_eq!(accepted.len(), 5);
        assert_eq!(rejected, 1);
        assert_eq!(accepted[0].employment_type, Some("contract"));
        assert_eq!(accepted[1].employment_type, Some("part_time"));
        assert_eq!(accepted[2].employment_type, Some("Contractor"));
        assert_eq!(accepted[3].employment_type, Some("Volunteer"));
        assert_eq!(accepted[4].employment_type, None);

        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: jobs.clone(),
                truncated: true,
                metadata: None,
            },
            &ScanFilters {
                employment_type: Some(&filter),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 6);
        assert_eq!(board["accepted"], 5);
        assert_eq!(board["filteredEmploymentType"], 1);
        assert_eq!(board["jobs"].as_array().unwrap().len(), 5);
        assert_eq!(board["truncated"], true);

        let strict_config =
            profile::parse_yaml("allow: [contract, part_time]\ninclude_unknown: false").unwrap();
        let strict = parse_employment_type_filter(Some(&strict_config))
            .unwrap()
            .unwrap();
        let (strict_accepted, strict_rejected) = apply_employment_type_filter(jobs, Some(&strict));
        assert_eq!(
            strict_accepted
                .iter()
                .map(|job| job.employment_type)
                .collect::<Vec<_>>(),
            [Some("contract"), Some("part_time"), Some("Contractor")]
        );
        assert_eq!(strict_rejected, 3);

        let all_jobs = vec![Job::default(), Job::default()];
        let (accepted, rejected) = apply_employment_type_filter(all_jobs, None);
        assert_eq!(accepted.len(), 2);
        assert_eq!(rejected, 0);

        let invalid = profile::parse_yaml("allow: [contractor]").unwrap();
        assert_eq!(
            parse_employment_type_filter(Some(&invalid)).unwrap_err(),
            "employment_type_filter.allow has unknown value(s) \"contractor\" (did you mean \"contract\"?); expected: internship, temporary, contract, part_time, full_time"
        );
        let malformed = profile::parse_yaml("allow: []\ninclude_unknown: yes").unwrap();
        assert!(
            parse_employment_type_filter(Some(&malformed))
                .unwrap_err()
                .contains("non-empty list")
        );
        let malformed = profile::parse_yaml("allow: [contract]\ninclude_unknown: yes").unwrap();
        assert_eq!(
            parse_employment_type_filter(Some(&malformed)).unwrap_err(),
            "employment_type_filter.include_unknown must be true or false"
        );
    }

    #[test]
    fn ac_218_posting_age_filter_matches_legacy_rules() {
        const DAY_MS: i64 = 86_400_000;
        let now_ms = 1_800_000_000_000_i64;
        let config = profile::parse_yaml("45").unwrap();
        let age_filter = posting_age_filter(Some(&config), now_ms).unwrap();
        let jobs = vec![
            Job {
                posted_at: Some(now_ms - 44 * DAY_MS),
                employment_type: Some("contract"),
                ..Job::default()
            },
            Job {
                posted_at: Some(now_ms - 45 * DAY_MS),
                employment_type: Some("full_time"),
                ..Job::default()
            },
            Job {
                posted_at: Some(now_ms - 46 * DAY_MS),
                employment_type: Some("contract"),
                ..Job::default()
            },
            Job {
                posted_at: None,
                employment_type: None,
                ..Job::default()
            },
        ];
        let (accepted, rejected, rejected_jobs) =
            apply_posting_age_filter(jobs.clone(), Some(&age_filter));
        assert_eq!(accepted.len(), 3);
        assert_eq!(rejected, 1);
        assert_eq!(rejected_jobs.len(), 1);
        assert_eq!(rejected_jobs[0].posted_at, Some(now_ms - 46 * DAY_MS));
        assert!(accepted[0].posted_at.unwrap() >= age_filter.cutoff_ms as i64);
        assert_eq!(accepted[1].posted_at, Some(now_ms - 45 * DAY_MS));
        assert_eq!(accepted[2].posted_at, None);

        let employment_config = profile::parse_yaml("allow: [contract]").unwrap();
        let employment_filter = parse_employment_type_filter(Some(&employment_config))
            .unwrap()
            .unwrap();
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Arbeitnow,
            FeedResult {
                jobs,
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                posting_age: Some(&age_filter),
                employment_type: Some(&employment_filter),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 4);
        assert_eq!(board["accepted"], 2);
        assert_eq!(board["filteredPostingAge"], 1);
        assert_eq!(board["filteredEmploymentType"], 1);
        assert_eq!(board["jobs"].as_array().unwrap().len(), 2);

        for raw in ["0", "-1", "1.5", "not-a-number"] {
            let config = profile::parse_yaml(raw).unwrap();
            assert!(posting_age_filter(Some(&config), now_ms).is_none());
        }
        assert!(posting_age_filter(None, now_ms).is_none());
    }

    #[test]
    fn ac_219_salary_filter_matches_legacy_rules() {
        fn job(min: f64, max: f64, currency: &str) -> Salary {
            Salary {
                min,
                max,
                currency: Some(currency.to_owned()),
                period: Some("year"),
                posted: Some(PostedSalary::default()),
            }
        }

        assert!(parse_salary_filter(None).filter.is_none());
        assert!(parse_salary_filter(Some(&YamlValue::Null)).filter.is_none());

        let flat_config =
            profile::parse_yaml("min: 100000\nmax: 200000\ncurrency: ' usd '").unwrap();
        let flat = parse_salary_filter(Some(&flat_config));
        assert!(flat.warnings.is_empty());
        let flat = flat.filter.unwrap();
        assert!(flat.keeps(Some(&job(90_000.0, 150_000.0, "USD"))));
        assert!(flat.keeps(Some(&job(150_000.0, 250_000.0, "USD"))));
        assert!(!flat.keeps(Some(&job(20_000.0, 80_000.0, "USD"))));
        assert!(!flat.keeps(Some(&job(250_000.0, 300_000.0, "USD"))));
        assert!(!flat.keeps(Some(&job(120_000.0, 180_000.0, "EUR"))));
        assert!(flat.keeps(Some(&job(120_000.0, 180_000.0, ""))));
        assert!(flat.keeps(None));

        let no_currency = profile::parse_yaml("min: 100000").unwrap();
        let no_currency = parse_salary_filter(Some(&no_currency)).filter.unwrap();
        assert!(no_currency.keeps(Some(&job(120_000.0, 180_000.0, "EUR"))));
        let min_only = profile::parse_yaml("min: 100000\nmax: 0").unwrap();
        let min_only = parse_salary_filter(Some(&min_only)).filter.unwrap();
        assert!(min_only.keeps(Some(&job(500_000.0, 1_000_000.0, "USD"))));
        assert!(!min_only.keeps(Some(&job(50_000.0, 80_000.0, "USD"))));

        for (yaml, expected_warning) in [
            (
                "min: abc\nmax: 100000",
                "Warning: salary_filter.min/max must be non-negative numbers — salary filter disabled",
            ),
            (
                "min: 200000\nmax: 100000",
                "Warning: salary_filter.min cannot exceed salary_filter.max — salary filter disabled",
            ),
        ] {
            let config = profile::parse_yaml(yaml).unwrap();
            let parsed = parse_salary_filter(Some(&config));
            assert!(parsed.filter.is_none());
            assert_eq!(parsed.warnings, [expected_warning]);
        }

        let floors_config = profile::parse_yaml(
            "min_by_currency:\n  ' usd ': 60000\n  INR: 3500000\n  EUR: null\n  GBP: -5\n",
        )
        .unwrap();
        let ParsedSalaryFilter { filter, warnings } = parse_salary_filter(Some(&floors_config));
        assert_eq!(
            warnings,
            [
                "Warning: salary_filter.min_by_currency.EUR must be a non-negative number, entry ignored",
                "Warning: salary_filter.min_by_currency.GBP must be a non-negative number, entry ignored",
            ]
        );
        let floors = filter.unwrap();
        assert!(floors.keeps(Some(&job(20_000.0, 60_000.0, "USD"))));
        assert!(!floors.keeps(Some(&job(20_000.0, 59_999.0, "USD"))));
        assert!(!floors.keeps(Some(&job(1_000_000.0, 3_499_999.0, "INR"))));
        assert!(floors.keeps(Some(&job(10.0, 20.0, "EUR"))));
        assert!(floors.keeps(Some(&job(10.0, 20.0, "CAD"))));
        assert!(floors.keeps(Some(&job(10.0, 20.0, ""))));
        assert!(floors.keeps(None));

        let empty_floors = profile::parse_yaml("min_by_currency: {}").unwrap();
        assert!(parse_salary_filter(Some(&empty_floors)).filter.is_none());
        let invalid_map = profile::parse_yaml("min_by_currency: [60000, 70000]").unwrap();
        let invalid_map = parse_salary_filter(Some(&invalid_map));
        assert!(invalid_map.filter.is_none());
        assert_eq!(invalid_map.warnings.len(), 1);
        let invalid_map_with_flat =
            profile::parse_yaml("min: 100000\nmin_by_currency: [60000, 70000]").unwrap();
        let invalid_map_with_flat = parse_salary_filter(Some(&invalid_map_with_flat));
        assert_eq!(invalid_map_with_flat.warnings.len(), 1);
        assert!(
            !invalid_map_with_flat
                .filter
                .unwrap()
                .keeps(Some(&job(20_000.0, 80_000.0, "USD")))
        );

        const DAY_MS: i64 = 86_400_000;
        let now_ms = 1_800_000_000_000_i64;
        let age_config = profile::parse_yaml("10").unwrap();
        let age_filter = posting_age_filter(Some(&age_config), now_ms);
        let salary_config = profile::parse_yaml("min: 100000\ncurrency: USD").unwrap();
        let salary_filter = parse_salary_filter(Some(&salary_config));
        let employment_config = profile::parse_yaml("allow: [contract]").unwrap();
        let employment_filter = parse_employment_type_filter(Some(&employment_config))
            .unwrap()
            .unwrap();
        let jobs = vec![
            Job {
                posted_at: Some(now_ms - 11 * DAY_MS),
                employment_type: Some("contract"),
                salary: Some(Salary {
                    min: 20_000.0,
                    max: 80_000.0,
                    currency: Some("USD".to_owned()),
                    period: Some("year"),
                    posted: Some(PostedSalary::default()),
                }),
                ..Job::default()
            },
            Job {
                posted_at: Some(now_ms),
                employment_type: Some("contract"),
                salary: Some(Salary {
                    min: 20_000.0,
                    max: 80_000.0,
                    currency: Some("USD".to_owned()),
                    period: Some("year"),
                    posted: Some(PostedSalary::default()),
                }),
                ..Job::default()
            },
            Job {
                posted_at: Some(now_ms),
                employment_type: Some("full_time"),
                salary: Some(Salary {
                    min: 120_000.0,
                    max: 180_000.0,
                    currency: Some("USD".to_owned()),
                    period: Some("year"),
                    posted: Some(PostedSalary::default()),
                }),
                ..Job::default()
            },
            Job {
                posted_at: Some(now_ms),
                employment_type: Some("contract"),
                ..Job::default()
            },
        ];
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs,
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                posting_age: age_filter.as_ref(),
                salary: salary_filter.filter.as_ref(),
                employment_type: Some(&employment_filter),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 4);
        assert_eq!(board["accepted"], 1);
        assert_eq!(board["filteredPostingAge"], 1);
        assert_eq!(board["filteredSalary"], 1);
        assert_eq!(board["filteredEmploymentType"], 1);
        assert_eq!(board["jobs"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn ac_220_workplace_filter_matches_legacy_rules() {
        assert!(parse_workplace_filter(None).is_none());
        assert!(parse_workplace_filter(Some(&YamlValue::Null)).is_none());
        for yaml in [
            "include_unknown: false",
            "allow: []\ninclude_unknown: false",
            "allow: [unknown, office]",
        ] {
            let config = profile::parse_yaml(yaml).unwrap();
            assert!(parse_workplace_filter(Some(&config)).is_none());
        }

        let config = profile::parse_yaml("allow: [REMOTE, hybrid, ON-SITE]").unwrap();
        let filter = parse_workplace_filter(Some(&config)).unwrap();
        assert!(filter.keeps(Some(" remote ")));
        assert!(filter.keeps(Some("HYBRID")));
        assert!(filter.keeps(Some("On-Site")));
        assert!(filter.keeps(Some("office")));
        assert!(filter.keeps(None));

        let strict_config = profile::parse_yaml("allow: [remote]\ninclude_unknown: false").unwrap();
        let strict = parse_workplace_filter(Some(&strict_config)).unwrap();
        assert!(strict.keeps(Some("REMOTE")));
        assert!(!strict.keeps(Some("hybrid")));
        assert!(!strict.keeps(Some("office")));
        assert!(!strict.keeps(None));

        let invalid_unknown = profile::parse_yaml("allow: [remote]\ninclude_unknown: no").unwrap();
        let invalid_unknown = parse_workplace_filter(Some(&invalid_unknown)).unwrap();
        assert!(invalid_unknown.keeps(None));

        fn job(
            min: f64,
            max: f64,
            workplace_type: Option<&str>,
            employment_type: &'static str,
        ) -> Job {
            Job {
                employment_type: Some(employment_type),
                workplace_type: workplace_type.map(str::to_owned),
                salary: Some(Salary {
                    min,
                    max,
                    currency: Some("USD".to_owned()),
                    period: Some("year"),
                    posted: Some(PostedSalary::default()),
                }),
                ..Job::default()
            }
        }

        let salary_config = profile::parse_yaml("min: 100000\ncurrency: USD").unwrap();
        let salary_filter = parse_salary_filter(Some(&salary_config));
        let workplace_config =
            profile::parse_yaml("allow: [remote]\ninclude_unknown: false").unwrap();
        let workplace_filter = parse_workplace_filter(Some(&workplace_config)).unwrap();
        let employment_config = profile::parse_yaml("allow: [contract]").unwrap();
        let employment_filter = parse_employment_type_filter(Some(&employment_config))
            .unwrap()
            .unwrap();
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: vec![
                    job(20_000.0, 80_000.0, None, "contract"),
                    job(120_000.0, 180_000.0, None, "full_time"),
                    job(120_000.0, 180_000.0, Some("remote"), "full_time"),
                    job(120_000.0, 180_000.0, Some("remote"), "contract"),
                ],
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                salary: salary_filter.filter.as_ref(),
                workplace: Some(&workplace_filter),
                employment_type: Some(&employment_filter),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 4);
        assert_eq!(board["accepted"], 1);
        assert_eq!(board["filteredSalary"], 1);
        assert_eq!(board["filteredWorkplace"], 1);
        assert_eq!(board["filteredEmploymentType"], 1);
        assert_eq!(board["jobs"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn ac_221_staffing_agency_filter_matches_legacy_rules() {
        assert!(parse_staffing_agency_filter(None).unwrap().is_none());
        assert!(
            parse_staffing_agency_filter(Some(&YamlValue::Null))
                .unwrap()
                .is_none()
        );

        for (yaml, expected) in [
            (
                "staffing_agency_filter: [Michael Page]",
                "staffing_agency_filter must be an object with `agencies` and/or `hosts` (and an optional `mode`)",
            ),
            (
                "staffing_agency_filter: {}",
                "staffing_agency_filter needs a non-empty `agencies` or `hosts` list: with neither it would switch on and match nothing",
            ),
            (
                "staffing_agency_filter:\n  agencies: [Michael Page]\n  mode: drop",
                "staffing_agency_filter.mode must be one of flag, skip, got \"drop\"",
            ),
            (
                "staffing_agency_filter:\n  agencies: [Michael Page]\n  typo: true",
                "staffing_agency_filter has unknown key(s) \"typo\" (expected mode, agencies, hosts)",
            ),
        ] {
            let config = profile::parse_yaml(yaml).unwrap();
            let block = config
                .as_mapping()
                .unwrap()
                .get(YamlValue::String("staffing_agency_filter".to_owned()));
            assert_eq!(parse_staffing_agency_filter(block).unwrap_err(), expected);
        }

        let config = profile::parse_yaml(
            "staffing_agency_filter:\n  agencies: [Michaël-Page, Apex Systems]\n  hosts: [MichaelPage.com, https://www.michaelpage.com/uk/jobs, michaelpage.com.]\n",
        )
        .unwrap();
        let filter = parse_staffing_agency_filter(
            config
                .as_mapping()
                .unwrap()
                .get(YamlValue::String("staffing_agency_filter".to_owned())),
        )
        .unwrap()
        .unwrap();
        assert_eq!(filter.mode, StaffingAgencyMode::Flag);
        assert_eq!(filter.hosts, ["michaelpage.com", "www.michaelpage.com"]);
        let name_hit = Job {
            company: "michael page".to_owned(),
            url: "https://www.michaelpage.com/jobs/1".to_owned(),
            ..Job::default()
        };
        assert_eq!(
            filter.matches(&name_hit),
            Some(("agency", "Michaël-Page".to_owned()))
        );
        let host_hit = Job {
            company: "Acme".to_owned(),
            url: "https://careers.michaelpage.com/jobs/1".to_owned(),
            ..Job::default()
        };
        assert_eq!(
            filter.matches(&host_hit),
            Some(("host", "michaelpage.com".to_owned()))
        );
        let longer_name = Job {
            company: "Apex Systems International".to_owned(),
            url: "https://boards.example/jobs/1".to_owned(),
            ..Job::default()
        };
        assert!(filter.matches(&longer_name).is_none());

        let flag_filter = parse_staffing_agency_filter(
            config
                .as_mapping()
                .unwrap()
                .get(YamlValue::String("staffing_agency_filter".to_owned())),
        )
        .unwrap()
        .unwrap();
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: vec![
                    Job {
                        company: "Michaël Page".to_owned(),
                        url: "https://boards.example/jobs/1".to_owned(),
                        note: Some("curated".to_owned()),
                        ..Job::default()
                    },
                    Job {
                        company: "Acme".to_owned(),
                        url: "https://michaelpage.com/jobs/2".to_owned(),
                        ..Job::default()
                    },
                    longer_name.clone(),
                ],
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                staffing_agency: Some(&flag_filter),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 3);
        assert_eq!(board["accepted"], 3);
        assert_eq!(board["flaggedAgency"], 2);
        assert_eq!(board["filteredAgency"], 0);
        assert_eq!(
            board["jobs"][0]["note"],
            "curated; agency, employer unknown"
        );
        assert_eq!(board["jobs"][1]["note"], "agency, employer unknown");

        let skip_config = profile::parse_yaml(
            "staffing_agency_filter:\n  mode: skip\n  agencies: [Michaël-Page]\n  hosts: [michaelpage.com]\n",
        )
        .unwrap();
        let skip_filter = parse_staffing_agency_filter(
            skip_config
                .as_mapping()
                .unwrap()
                .get(YamlValue::String("staffing_agency_filter".to_owned())),
        )
        .unwrap()
        .unwrap();
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: vec![name_hit, host_hit, longer_name],
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                staffing_agency: Some(&skip_filter),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 3);
        assert_eq!(board["accepted"], 1);
        assert_eq!(board["filteredAgency"], 2);
        assert_eq!(board["flaggedAgency"], 0);
        assert_eq!(board["jobs"][0]["company"], "Apex Systems International");
    }

    #[test]
    fn ac_216_normalizes_all_five_public_feed_shapes() {
        let arbeitnow = normalize_arbeitnow(
            &json!({
                "slug": "staff-rust-42",
                "title": " Staff Rust Engineer ",
                "url": " https://www.arbeitnow.com/jobs/staff-rust ",
                "company_name": " Acme ",
                "location": " Berlin ",
                "remote": true,
                "created_at": 1_700_000_000,
                "description": "<p>Build <strong>Rust</strong> &amp; APIs.</p>"
            }),
            Some("Fallback"),
        )
        .unwrap();
        assert_eq!(arbeitnow.title, "Staff Rust Engineer");
        assert_eq!(arbeitnow.url, "https://www.arbeitnow.com/jobs/staff-rust");
        assert_eq!(arbeitnow.company, "Acme");
        assert_eq!(arbeitnow.location, "Berlin, Remote");
        assert_eq!(arbeitnow.posted_at, Some(1_700_000_000_000));
        assert_eq!(arbeitnow.external_id.as_deref(), Some("staff-rust-42"));
        assert_eq!(arbeitnow.description.as_deref(), Some("Build Rust & APIs."));
        assert!(
            normalize_arbeitnow(
                &json!({"title":"Bad", "url":"https://outside.example/jobs/1"}),
                None
            )
            .is_none()
        );

        let fourday = normalize_fourdayweek(
            &json!({
                "title": "Platform Engineer",
                "slug": "platform-engineer",
                "company": {"name":"Acme"},
                "locations": [{"city":"Lisbon", "country":"Portugal"}],
                "work_arrangement":"remote",
                "posted_at":"2026-10-27T12:56:13Z"
            }),
            Some("Fallback"),
        )
        .unwrap();
        assert_eq!(fourday.url, "https://4dayweek.io/job/platform-engineer");
        assert_eq!(fourday.company, "Acme");
        assert_eq!(fourday.location, "Lisbon, Portugal, Remote");
        assert_eq!(
            fourday.posted_at,
            parse_epoch_ms_utc("2026-10-27T12:56:13Z")
        );
        assert!(
            normalize_fourdayweek(&json!({"title":"Unsafe", "slug":"../unsafe"}), None).is_none()
        );
        assert!(
            normalize_fourdayweek(
                &json!({"title":"Expired", "slug":"expired", "is_expired":true}),
                None
            )
            .is_none()
        );

        let himalayas = normalize_himalayas(
            &json!({
                "title":"Data Engineer",
                "applicationLink":"http://evil.example/apply",
                "guid":"https://jobs.himalayas.app/jobs/42",
                "companyName":" Acme ",
                "locationRestrictions":[],
                "pubDate":1_700_000_000,
                "employmentType":"Contractor"
            }),
            None,
        )
        .unwrap();
        assert_eq!(himalayas.url, "https://jobs.himalayas.app/jobs/42");
        assert_eq!(himalayas.location, "Remote (worldwide)");
        assert_eq!(himalayas.posted_at, Some(1_700_000_000_000));
        assert_eq!(himalayas.employment_type, Some("contract"));
        assert!(
            normalize_himalayas(
                &json!({"title":"Bad", "applicationLink":"https://evil.example/x"}),
                None
            )
            .is_none()
        );

        let remotive = normalize_remotive(
            &json!({
                "jobs":[
                    {
                        "title":" Staff ML Engineer ",
                        "url":" https://remotive.com/remote-jobs/acme ",
                        "company_name":"",
                        "candidate_required_location":" Worldwide ",
                        "publication_date":"2026-10-27T12:56:13",
                        "description":"<p>Use <b>Python</b> &amp; SQL.</p>",
                        "job_type":"Freelance"
                    },
                    {"title":"", "url":"https://remotive.com/remote-jobs/empty"},
                    {"title":"Bad URL", "url":"/remote-jobs/relative"}
                ]
            }),
            &json!({"name":"Remotive Board"}),
        )
        .unwrap();
        assert_eq!(remotive.jobs.len(), 1);
        assert_eq!(remotive.jobs[0].company, "Remotive Board");
        assert_eq!(
            remotive.jobs[0].posted_at,
            parse_epoch_ms_utc("2026-10-27T12:56:13")
        );
        assert_eq!(
            remotive.jobs[0].description.as_deref(),
            Some("Use Python & SQL.")
        );
        assert_eq!(remotive.jobs[0].employment_type, Some("contract"));

        let remoteok = normalize_remoteok(
            &json!([
                {"last_updated":1751500000},
                {
                    "position":latin1_misread("Engineer – Platform"),
                    "company":latin1_misread("ŌURA"),
                    "location":latin1_misread("München"),
                    "url":"https://remoteok.com/remote-jobs/acme",
                    "date":"2026-07-01T00:00:00+00:00",
                    "salary_min":"90000",
                    "salary_max":120000,
                    "description":latin1_misread("<p>Join as a <strong>Data Engineer</strong>.</p>")
                }
            ]),
            &json!({"name":"RemoteOK"}),
        )
        .unwrap();
        assert_eq!(remoteok.jobs.len(), 1);
        assert_eq!(remoteok.jobs[0].title, "Engineer – Platform");
        assert_eq!(remoteok.jobs[0].company, "ŌURA");
        assert_eq!(remoteok.jobs[0].location, "München");
        assert_eq!(
            remoteok.jobs[0].description.as_deref(),
            Some("Join as a Data Engineer .")
        );
        assert_eq!(remoteok.jobs[0].salary.as_ref().unwrap().min, 90_000.0);
        assert_eq!(remoteok.jobs[0].salary.as_ref().unwrap().max, 120_000.0);
        assert_eq!(
            remoteok.jobs[0].posted_at,
            parse_epoch_ms_utc("2026-07-01T00:00:00+00:00")
        );
    }

    #[tokio::test]
    async fn ac_294_normalizes_workingnomads_public_json_feed() {
        const URL: &str = "https://www.workingnomads.com/api/exposed_jobs/";
        let feed = Feed::parse("workingnomads").unwrap();
        assert_eq!(feed.id(), "workingnomads");
        assert_eq!(feed.fixed_endpoint(), Some(URL));
        assert_eq!(
            entry_feed(
                &serde_yaml_ng::from_str::<YamlValue>(
                    "name: Working Nomads\nprovider: workingnomads\n"
                )
                .unwrap()
            ),
            Some(feed)
        );

        let payload = json!([
            {
                "title": "Senior AI Engineer",
                "url": "https://www.workingnomads.com/jobs/acme-senior-ai-engineer",
                "company_name": "  Acme Corp  ",
                "location": "  Remote (Worldwide)  ",
                "pub_date": "2026-10-29T09:50:51-04:00",
                "description": "<p>You will write <strong>Python</strong> &amp; dbt.</p><h3>Benefits</h3>"
            },
            {
                "title": "  Platform Engineer  ",
                "url": "  https://www.workingnomads.com/jobs/beta-platform-engineer  ",
                "company_name": "",
                "pub_date": "not a date"
            },
            {
                "title": "No description",
                "url": "https://www.workingnomads.com/jobs/no-description"
            },
            {
                "title": "Empty description",
                "url": "https://www.workingnomads.com/jobs/empty-description",
                "description": ""
            },
            {
                "title": "Whitespace description",
                "url": "https://www.workingnomads.com/jobs/whitespace-description",
                "description": "   "
            },
            {
                "title": "Non-string description",
                "url": "https://www.workingnomads.com/jobs/non-string-description",
                "description": 42
            },
            {
                "title": "Markup-only description",
                "url": "https://www.workingnomads.com/jobs/markup-only-description",
                "description": "<p></p>"
            },
            {
                "title": "",
                "url": "https://www.workingnomads.com/jobs/bad-empty-title"
            },
            {
                "title": "Relative URL Role",
                "url": "/jobs/relative"
            }
        ]);
        let fetcher = FixtureFetcher::new(move |url| {
            (url == URL)
                .then(|| payload.clone())
                .ok_or_else(|| format!("unexpected request: {url}"))
        });
        let found = fetch_feed(feed, &json!({"name":"Working Nomads Board"}), &fetcher)
            .await
            .unwrap();
        assert_eq!(fetcher.requests(), [URL]);
        assert_eq!(found.jobs.len(), 7);
        assert_eq!(found.jobs[0].title, "Senior AI Engineer");
        assert_eq!(found.jobs[0].company, "Acme Corp");
        assert_eq!(found.jobs[0].location, "Remote (Worldwide)");
        assert_eq!(
            found.jobs[0].posted_at,
            Some(parse_epoch_ms_utc("2026-10-29T09:50:51-04:00").unwrap())
        );
        assert_eq!(
            found.jobs[0].description.as_deref(),
            Some("You will write Python & dbt. Benefits")
        );
        assert_eq!(found.jobs[1].title, "Platform Engineer");
        assert_eq!(
            found.jobs[1].url,
            "https://www.workingnomads.com/jobs/beta-platform-engineer"
        );
        assert_eq!(found.jobs[1].company, "Working Nomads Board");
        assert!(found.jobs[1].location.is_empty());
        assert_eq!(found.jobs[1].posted_at, None);
        assert!(found.jobs[1..].iter().all(|job| job.description.is_none()));

        let default_company = normalize_workingnomads(
            &json!([{"title":"Role", "url":"https://example.test/jobs/1"}]),
            &json!({}),
        )
        .unwrap();
        assert_eq!(default_company.jobs[0].company, "Working Nomads");
        assert!(matches!(
            normalize_workingnomads(&json!({"jobs": []}), &json!({})),
            Err(message) if message.contains("expected a JSON array, got object")
        ));
    }

    #[tokio::test]
    async fn ac_296_weworkremotely_rss_normalizes_legacy_vectors() {
        const URL: &str = "https://weworkremotely.com/remote-jobs.rss";
        let feed = Feed::parse("weworkremotely").unwrap();
        assert_eq!(feed.id(), "weworkremotely");
        assert_eq!(feed.fixed_endpoint(), Some(URL));
        let configured =
            serde_yaml_ng::from_str::<YamlValue>("name: WWR Board\nprovider: weworkremotely\n")
                .unwrap();
        assert_eq!(entry_feed(&configured), Some(feed));

        let sample = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss><channel>
  <item>
    <title><![CDATA[Acme & Co: Staff AI Engineer]]></title>
    <link>https://weworkremotely.com/remote-jobs/acme-staff-ai-engineer</link>
    <pubDate>Thu, 13 Nov 2025 14:10:41 +0000</pubDate>
    <region><![CDATA[Anywhere in the World]]></region>
    <category>Programming</category>
    <type>Full-Time</type>
  </item>
  <item>
    <title>Principal Platform Engineer &amp; Tooling</title>
    <link>https://weworkremotely.com/remote-jobs/example-platform-engineer</link>
    <pubDate>Fri, 02 Jan 2026 09:00:00 +0000</pubDate>
    <category>DevOps and Sysadmin</category>
    <type><![CDATA[Contract]]></type>
  </item>
  <item><title>Missing Link Inc: Dropped Role</title><region>USA Only</region></item>
  <item><title>Bad Link Inc: Dropped Role</title><link>/remote-jobs/bad-link</link></item>
  <item><title>Off Host Inc: Dropped Role</title><link>https://example.com/remote-jobs/off-host</link></item>
</channel></rss>"#;
        let fetcher = TextFixtureFetcher::new(move |url| {
            (url == URL)
                .then(|| sample.to_owned())
                .ok_or_else(|| format!("unexpected request: {url}"))
        });
        let found = fetch_feed(feed, &json!({"name":"WWR Board"}), &fetcher)
            .await
            .unwrap();
        assert_eq!(fetcher.requests(), [URL]);
        assert_eq!(found.jobs.len(), 2);
        assert_eq!(found.jobs[0].company, "Acme & Co");
        assert_eq!(found.jobs[0].title, "Staff AI Engineer");
        assert_eq!(found.jobs[0].location, "Anywhere in the World");
        assert_eq!(found.jobs[0].employment_type, Some("full_time"));
        assert_eq!(
            found.jobs[0].posted_at,
            parse_epoch_ms_utc("Thu, 13 Nov 2025 14:10:41 +0000")
        );
        assert_eq!(found.jobs[1].title, "Principal Platform Engineer & Tooling");
        assert_eq!(found.jobs[1].company, "WWR Board");
        assert_eq!(found.jobs[1].location, "DevOps and Sysadmin");
        assert_eq!(found.jobs[1].employment_type, Some("contract"));
        assert_eq!(
            found.jobs[1].posted_at,
            parse_epoch_ms_utc("Fri, 02 Jan 2026 09:00:00 +0000")
        );

        let item = |slug: &str, description: &str| {
            format!(
                "<item><title>Acme: Data Engineer</title><link>https://weworkremotely.com/remote-jobs/{slug}</link>{description}</item>"
            )
        };
        let description_xml = format!(
            "<rss><channel>{}</channel></rss>",
            [
                item("d1", "<description>&lt;p&gt;You will write &lt;strong&gt;Python&lt;/strong&gt; &amp;amp; dbt.&lt;/p&gt;</description>"),
                item("d2", "<description><![CDATA[<p>Remote across <em>Europe</em> only.</p>]]></description>"),
                item("d3", ""),
                item("d4", "<description></description>"),
                item("d5", "<description>   </description>"),
                item("d6", "<description>&lt;p&gt;&lt;/p&gt;</description>"),
            ]
            .join("")
        );
        let descriptions = normalize_weworkremotely(&description_xml, &json!({}));
        assert_eq!(descriptions.jobs.len(), 6);
        assert_eq!(
            descriptions.jobs[0].description.as_deref(),
            Some("You will write Python & dbt.")
        );
        assert_eq!(
            descriptions.jobs[1].description.as_deref(),
            Some("Remote across Europe only.")
        );
        assert!(
            descriptions.jobs[2..]
                .iter()
                .all(|job| job.description.is_none())
        );

        let tag_flag = |tags: &str| {
            let mut value = String::from("\u{1f3f4}");
            for byte in tags.bytes() {
                value.push(char::from_u32(u32::from(byte) - u32::from(b'a') + 0xe0061).unwrap());
            }
            value.push('\u{e007f}');
            value
        };
        let england = tag_flag("gbeng");
        let scotland = tag_flag("gbsct");
        let countries = [
            "🇺🇸 United States of America".to_owned(),
            "<![CDATA[🇬🇧 United Kingdom of Great Britain and Northern Ireland]]>".to_owned(),
            "🇨🇦 Canada, 🇵🇱 Poland, and 🇬🇧 United Kingdom of Great Britain and Northern Ireland"
                .to_owned(),
            "Germany".to_owned(),
            String::new(),
            String::new(),
            "🇽🇽 Nowhere".to_owned(),
            "🇪🇺 Europe".to_owned(),
            format!("🇺🇸 United States, {england} England"),
        ];
        let country_xml = format!(
            "<rss><channel>{}</channel></rss>",
            countries
                .iter()
                .enumerate()
                .map(|(index, country)| {
                    let value = if index == 5 {
                        String::new()
                    } else {
                        format!("<country>{country}</country>")
                    };
                    item(&format!("c{index}"), &value)
                })
                .collect::<String>()
        );
        let parsed_countries = normalize_weworkremotely(&country_xml, &json!({}));
        assert_eq!(parsed_countries.jobs.len(), 9);
        assert_eq!(parsed_countries.jobs[0].country.as_deref(), Some("US"));
        assert_eq!(parsed_countries.jobs[1].country.as_deref(), Some("GB"));
        assert!(
            parsed_countries.jobs[2..]
                .iter()
                .all(|job| job.country.is_none())
        );
        assert_eq!(
            parsed_countries.jobs[0].locations.as_deref(),
            Some(["United States of America".to_owned()].as_slice())
        );
        assert_eq!(
            parsed_countries.jobs[2].locations.as_deref(),
            Some(
                [
                    "Canada".to_owned(),
                    "Poland".to_owned(),
                    "United Kingdom of Great Britain and Northern Ireland".to_owned()
                ]
                .as_slice()
            )
        );
        assert_eq!(
            parsed_countries.jobs[3].locations.as_deref(),
            Some(["Germany".to_owned()].as_slice())
        );
        assert_eq!(parsed_countries.jobs[4].locations, None);
        assert_eq!(parsed_countries.jobs[5].locations, None);
        assert_eq!(
            parsed_countries.jobs[6].locations.as_deref(),
            Some(["Nowhere".to_owned()].as_slice())
        );
        assert_eq!(
            parsed_countries.jobs[7].locations.as_deref(),
            Some(["Europe".to_owned()].as_slice())
        );
        assert_eq!(
            parsed_countries.jobs[8].locations.as_deref(),
            Some(["United States".to_owned(), "England".to_owned()].as_slice())
        );

        let repeated = format!(
            "<rss><channel>{}{}</channel></rss>",
            item("same", "<country>🇬🇧 UK and 🇬🇧 UK</country>"),
            item(
                "subdivision",
                &format!("<country>{scotland} Scotland</country>")
            )
        );
        let repeated = normalize_weworkremotely(&repeated, &json!({}));
        assert_eq!(repeated.jobs[0].country.as_deref(), Some("GB"));
        assert_eq!(repeated.jobs[1].country.as_deref(), Some("GB"));
        assert_eq!(
            repeated.jobs[0].locations.as_deref(),
            Some(["UK".to_owned()].as_slice())
        );
        assert_eq!(
            repeated.jobs[1].locations.as_deref(),
            Some(["Scotland".to_owned()].as_slice())
        );

        let employment_types = normalize_weworkremotely(
            "<rss><channel><item><title>A: B</title><link>https://weworkremotely.com/a</link><type>Full-Time</type></item><item><title>A: C</title><link>https://weworkremotely.com/b</link><type><![CDATA[Part-Time]]></type></item><item><title>A: D</title><link>https://weworkremotely.com/c</link><type>Permanent</type></item></channel></rss>",
            &json!({}),
        );
        assert_eq!(employment_types.jobs[0].employment_type, Some("full_time"));
        assert_eq!(employment_types.jobs[1].employment_type, Some("part_time"));
        assert_eq!(employment_types.jobs[2].employment_type, None);
        assert!(normalize_weworkremotely("", &json!({})).jobs.is_empty());
    }

    #[tokio::test]
    async fn ac_297_normalizes_jobspresso_wordpress_feed() {
        const DEFAULT_URL: &str = "https://jobspresso.co/feed/job_feed/?posts_per_page=100";
        const CUSTOM_URL: &str = "https://jobspresso.co/feed/job_feed/?posts_per_page=50";
        let feed = Feed::parse("jobspresso").unwrap();
        assert_eq!(feed.id(), "jobspresso");
        assert_eq!(feed.fixed_endpoint(), Some(DEFAULT_URL));
        let configured = serde_yaml_ng::from_str::<YamlValue>(
            "name: Jobspresso Board\nprovider: jobspresso\nposts_per_page: 50\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&configured), Some(feed));

        let xml = r#"<?xml version="1.0"?><rss><channel>
            <item>
                <title><![CDATA[Senior Backend Engineer]]></title>
                <link>https://jobspresso.co/job/acme/backend</link>
                <pubDate>Mon, 02 Jun 2025 12:00:00 GMT</pubDate>
                <job_listing:company><![CDATA[Acme]]></job_listing:company>
                <job_listing:location><![CDATA[Remote]]></job_listing:location>
                <description><![CDATA[This excerpt must not be used.]]></description>
                <content:encoded><![CDATA[<p>Join Acme as we build the platform.</p>
                    <ul><li>R&amp;D on Rust &#8211; 5+ years</li></ul>
                    <p>We can&#8217;t sponsor visas.</p>]]></content:encoded>
            </item>
            <item>
                <title>Excerpt Only</title>
                <link>https://jobs.jobspresso.co/job/acme/second</link>
                <description><![CDATA[An excerpt is not a full description.]]></description>
            </item>
            <item><title></title><link>https://jobspresso.co/job/empty-title</link></item>
            <item><title>Off host</title><link>https://example.test/job/3</link></item>
            <item><title>Relative</title><link>/job/4</link></item>
            <item><title>Missing URL</title></item>
        </channel></rss>"#;
        let fetcher = TextFixtureFetcher::new(move |_| Ok(xml.to_owned()));
        let result = fetch_feed(feed, &json!({"posts_per_page":50}), &fetcher)
            .await
            .unwrap();
        assert_eq!(fetcher.requests(), [CUSTOM_URL]);
        assert_eq!(result.jobs.len(), 2);
        assert_eq!(result.jobs[0].title, "Senior Backend Engineer");
        assert_eq!(result.jobs[0].company, "Acme");
        assert_eq!(result.jobs[0].location, "Remote");
        assert_eq!(result.jobs[0].url, "https://jobspresso.co/job/acme/backend");
        assert_eq!(
            result.jobs[0].posted_at,
            parse_epoch_ms_utc("Mon, 02 Jun 2025 12:00:00 GMT")
        );
        assert_eq!(
            result.jobs[0].description.as_deref(),
            Some(
                "Join Acme as we build the platform. R&D on Rust – 5+ years We can’t sponsor visas."
            )
        );
        assert_eq!(result.jobs[1].company, "");
        assert!(result.jobs[1].description.is_none());

        for (entry, expected_url) in [
            (json!({}), DEFAULT_URL),
            (json!({"posts_per_page": 0}), DEFAULT_URL),
            (json!({"posts_per_page": -4}), DEFAULT_URL),
            (json!({"posts_per_page": "50"}), DEFAULT_URL),
            (json!({"posts_per_page": 250}), DEFAULT_URL),
        ] {
            let fetcher =
                TextFixtureFetcher::new(|_| Ok("<rss><channel></channel></rss>".to_owned()));
            fetch_feed(feed, &entry, &fetcher).await.unwrap();
            assert_eq!(fetcher.requests(), [expected_url]);
        }
    }

    #[tokio::test]
    async fn ac_298_wp_job_manager_feed_paginates_and_normalizes() {
        fn item(title: &str, host: &str, path: &str, description: &str) -> String {
            format!(
                "<item><title>{title}</title><link>https://{host}/job/{path}</link><pubDate>Mon, 02 Jun 2025 12:00:00 GMT</pubDate><job_listing:company>Acme</job_listing:company><job_listing:location>Remote</job_listing:location>{description}</item>"
            )
        }
        fn feed(items: &[String]) -> String {
            format!("<rss><channel>{}</channel></rss>", items.join(""))
        }
        fn full_page() -> String {
            let mut items = vec![item(
                "Senior R&amp;D Engineer",
                "www.jobs.example.com",
                "senior-rd",
                "<description>Excerpt only</description><content:encoded><![CDATA[<p>Build platforms &amp; products.</p>]]></content:encoded>",
            )];
            items.push(item("Untrusted", "evil.example", "external", ""));
            items.push(item(
                "Credentialed",
                "user@jobs.example.com",
                "credentialed",
                "",
            ));
            items.push(item("Ported", "jobs.example.com:8443", "ported", ""));
            items.push(item("", "jobs.example.com", "untitled", ""));
            items.extend((0..95).map(|index| {
                item(
                    &format!("Engineer {index}"),
                    "jobs.example.com",
                    &format!("engineer-{index}"),
                    "",
                )
            }));
            feed(&items)
        }

        let provider = Feed::parse("wp-job-manager").unwrap();
        assert_eq!(provider.id(), "wp-job-manager");
        assert_eq!(provider.fixed_endpoint(), None);
        assert_eq!(
            selected_providers(&json!({"providers":["wp-job-manager"]}))
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        let configured = serde_yaml_ng::from_str::<YamlValue>(
            "name: Example Board\nprovider: wp-job-manager\ncareers_url: https://jobs.example.com/jobs/?x=1\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&configured), Some(provider));
        let entry = serde_json::to_value(configured).unwrap();
        assert_eq!(
            wp_job_manager_feed_url(&entry, 1).unwrap(),
            "https://jobs.example.com/?feed=job_feed&posts_per_page=100"
        );
        assert_eq!(
            wp_job_manager_feed_url(&entry, 3).unwrap(),
            "https://jobs.example.com/?feed=job_feed&posts_per_page=100&paged=3"
        );
        assert_eq!(
            wp_job_manager_feed_url(&json!({"api":"https://WWW.Example.com."}), 1).unwrap(),
            "https://www.example.com/?feed=job_feed&posts_per_page=100"
        );
        for value in [
            json!({}),
            json!({"careers_url":"not a URL"}),
            json!({"careers_url":"http://jobs.example.com"}),
            json!({"careers_url":"https://user:pass@jobs.example.com"}),
            json!({"careers_url":"https://jobs.example.com:8443"}),
            json!({"careers_url":"https://localhost"}),
            json!({"careers_url":"not a URL","api":"https://jobs.example.com"}),
        ] {
            assert!(wp_job_manager_feed_url(&value, 1).is_err(), "{value}");
        }
        assert_eq!(wp_job_manager_max_pages(&json!({})), 20);
        assert_eq!(wp_job_manager_max_pages(&json!({"max_pages": 1})), 1);
        assert_eq!(wp_job_manager_max_pages(&json!({"max_pages": 1000})), 100);
        assert_eq!(wp_job_manager_max_pages(&json!({"max_pages": "5"})), 20);

        let page_one = full_page();
        let page_two = feed(&[
            item(
                "Senior R&amp;D Engineer",
                "www.jobs.example.com",
                "senior-rd",
                "",
            ),
            item("Platform Engineer", "jobs.example.com", "platform", ""),
        ]);
        let fetcher = TextFixtureFetcher::new(move |url| {
            let page = Url::parse(url)
                .unwrap()
                .query_pairs()
                .find(|(key, _)| key == "paged")
                .map(|(_, value)| value.parse::<usize>().unwrap())
                .unwrap_or(1);
            Ok(if page == 1 {
                page_one.clone()
            } else {
                page_two.clone()
            })
        });
        let result = fetch_feed(provider, &entry, &fetcher).await.unwrap();
        assert_eq!(
            fetcher.requests(),
            [
                "https://jobs.example.com/?feed=job_feed&posts_per_page=100",
                "https://jobs.example.com/?feed=job_feed&posts_per_page=100&paged=2",
            ]
        );
        assert_eq!(result.jobs.len(), 97);
        assert!(!result.truncated);
        assert_eq!(result.jobs[0].title, "Senior R&D Engineer");
        assert_eq!(
            result.jobs[0].url,
            "https://www.jobs.example.com/job/senior-rd"
        );
        assert_eq!(result.jobs[0].company, "Acme");
        assert_eq!(result.jobs[0].location, "Remote");
        assert_eq!(
            result.jobs[0].description.as_deref(),
            Some("Build platforms & products.")
        );
        assert_eq!(result.jobs.last().unwrap().title, "Platform Engineer");

        let broken_first = TextFixtureFetcher::new(|_| Err("HTTP 503".to_owned()));
        assert!(matches!(
            fetch_feed(provider, &entry, &broken_first).await,
            Err(message) if message == "HTTP 503"
        ));

        let failing_second = TextFixtureFetcher::new(move |url| {
            if Url::parse(url)
                .unwrap()
                .query_pairs()
                .any(|(key, _)| key == "paged")
            {
                Err("HTTP 503".to_owned())
            } else {
                Ok(full_page())
            }
        });
        let partial = fetch_feed(provider, &entry, &failing_second).await.unwrap();
        assert_eq!(partial.jobs.len(), 96);
        assert!(partial.truncated);
        assert_eq!(failing_second.requests().len(), 2);

        let repeated = full_page();
        let no_progress = TextFixtureFetcher::new(move |_| Ok(repeated.clone()));
        let partial = fetch_feed(provider, &entry, &no_progress).await.unwrap();
        assert_eq!(partial.jobs.len(), 96);
        assert!(partial.truncated);
        assert_eq!(no_progress.requests().len(), 2);

        let capped_entry = json!({
            "provider":"wp-job-manager",
            "careers_url":"https://jobs.example.com/jobs",
            "max_pages":1
        });
        let capped_page = full_page();
        let capped_fetcher = TextFixtureFetcher::new(move |_| Ok(capped_page.clone()));
        let capped = fetch_feed(provider, &capped_entry, &capped_fetcher)
            .await
            .unwrap();
        assert_eq!(capped.jobs.len(), 96);
        assert!(capped.truncated);
        assert_eq!(capped_fetcher.requests().len(), 1);

        let empty_fetcher =
            TextFixtureFetcher::new(|_| Ok("<rss><channel></channel></rss>".to_owned()));
        let empty = fetch_feed(provider, &entry, &empty_fetcher).await.unwrap();
        assert!(empty.jobs.is_empty());

        for malformed in [
            "",
            "<html>not an RSS feed</html>",
            "<rss><channel><item><title></title><link>https://evil.example/x</link></item></channel></rss>",
        ] {
            let fetcher = TextFixtureFetcher::new(move |_| Ok(malformed.to_owned()));
            assert!(
                fetch_feed(provider, &entry, &fetcher).await.is_err(),
                "{malformed}"
            );
        }
    }

    #[test]
    fn ac_298_scheduled_portal_gate_accepts_wp_job_manager() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-wp-job-manager-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Example Board\n    provider: wp-job-manager\n    careers_url: https://jobs.example.com/careers/\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn ac_216_preserves_feed_pagination_caps_and_cursor_rules() {
        let arbeitnow = FixtureFetcher::new(|url| {
            let page = Url::parse(url)
                .unwrap()
                .query_pairs()
                .find(|(key, _)| key == "page")
                .unwrap()
                .1
                .parse::<usize>()
                .unwrap();
            let count = if page == 1 { 100 } else { 2 };
            let data = (0..count)
                .map(|index| {
                    json!({
                        "title":format!("Role {page}-{index}"),
                        "url":format!("https://www.arbeitnow.com/jobs/{page}-{index}"),
                        "slug":format!("{page}-{index}")
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({
                "data":data,
                "links":{"next":"https://www.arbeitnow.com/api/job-board-api?search=featured&page=99"}
            }))
        });
        let found = fetch_feed(
            Feed::Arbeitnow,
            &json!({"name":"Arbeitnow", "max_pages":4}),
            &arbeitnow,
        )
        .await
        .unwrap();
        assert_eq!(found.jobs.len(), 102);
        assert_eq!(
            arbeitnow.requests(),
            vec![
                "https://www.arbeitnow.com/api/job-board-api?page=1",
                "https://www.arbeitnow.com/api/job-board-api?page=2"
            ]
        );

        let fourday = FixtureFetcher::new(|url| {
            assert!(url.ends_with("?page=1"));
            Ok(json!({"data":[{"title":"Role", "slug":"role"}], "has_more":false}))
        });
        let found = fetch_feed(Feed::FourDayWeek, &json!({"max_pages":50}), &fourday)
            .await
            .unwrap();
        assert_eq!(found.jobs.len(), 1);
        assert_eq!(fourday.requests().len(), 1);

        let himalayas = FixtureFetcher::new(|url| {
            let url = Url::parse(url).unwrap();
            match url.query_pairs().find(|(key, _)| key == "cursor") {
                None => Ok(json!({
                    "jobs":[{"title":"First", "applicationLink":"https://himalayas.app/jobs/1"}],
                    "nextCursor":"cursor & opaque"
                })),
                Some((_, cursor)) => {
                    assert_eq!(cursor, "cursor & opaque");
                    Ok(json!({"jobs":[{"title":"Second", "guid":"https://himalayas.app/jobs/2"}]}))
                }
            }
        });
        let found = fetch_feed(Feed::Himalayas, &json!({"max_pages":2}), &himalayas)
            .await
            .unwrap();
        assert_eq!(found.jobs.len(), 2);
        assert!(!found.truncated);
        assert!(himalayas.requests()[1].contains("cursor=cursor+%26+opaque"));

        let capped = FixtureFetcher::new(|_| Ok(json!({"jobs":[], "nextCursor":"continues"})));
        let found = fetch_feed(Feed::Himalayas, &json!({"max_pages":1}), &capped)
            .await
            .unwrap();
        assert!(found.truncated);
    }

    #[test]
    fn ac_216_matches_normalization_helpers_and_html_safety_cases() {
        assert_eq!(
            normalize_employment_type(&json!("PartTime")),
            Some("part_time")
        );
        assert_eq!(normalize_employment_type(&json!("Non-Contract")), None);
        assert_eq!(
            normalize_employment_type(&json!(["Temporary", "Full-time"])),
            Some("temporary")
        );
        assert_eq!(normalize_employment_type(&json!("Permanent")), None);
        assert_eq!(
            html_to_text("<p>Teams of &lt;10 engineers &amp; 1 lead.</p>"),
            "Teams of <10 engineers & 1 lead."
        );
        assert_eq!(
            html_to_text("<script>hidden</script><p>Visible</p>"),
            "Visible"
        );
        assert_eq!(salary_bound(&json!("90000")), Some(90_000.0));
        assert_eq!(salary_bound(&json!(0)), None);
        assert_eq!(salary_bound(&json!(true)), None);
        assert_eq!(
            repair_feed_text("Already correct: München, café, 東京."),
            "Already correct: München, café, 東京."
        );
        assert_eq!(
            repair_feed_text("Keep Â§ in this café."),
            "Keep Â§ in this café."
        );
    }

    #[test]
    fn ac_216_validates_requested_providers_and_portal_detection() {
        assert_eq!(
            selected_providers(&json!({"providers":["arbeitnow", "remoteok", "arbeitnow"]}))
                .unwrap()
                .unwrap()
                .len(),
            2
        );
        assert!(selected_providers(&json!({"providers":["unknown"]})).is_err());
        let configured = serde_yaml_ng::from_str::<YamlValue>(
            "name: Board\ncareers_url: https://4dayweek.io/jobs\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&configured), Some(Feed::FourDayWeek));
        let explicit_unknown = serde_yaml_ng::from_str::<YamlValue>(
            "name: Board\nprovider: unsupported\ncareers_url: https://4dayweek.io/jobs\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&explicit_unknown), None);
        let disabled_string = serde_yaml_ng::from_str::<YamlValue>(
            "name: Board\nenabled: 'false'\nprovider: remotive\n",
        )
        .unwrap();
        assert!(!disabled(&disabled_string));
    }

    #[test]
    fn ac_244_recognizes_cryptocurrencyjobs_rss_provider() {
        let feed = Feed::parse("cryptocurrencyjobs");
        assert_eq!(feed.map(Feed::id), Some("cryptocurrencyjobs"));
        assert_eq!(
            feed.and_then(Feed::fixed_endpoint),
            Some("https://cryptocurrencyjobs.co/index.xml")
        );
        assert_eq!(
            selected_providers(&json!({"providers":["cryptocurrencyjobs"]}))
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        let configured = serde_yaml_ng::from_str::<YamlValue>(
            "name: Crypto Board\nprovider: cryptocurrencyjobs\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&configured), Some(Feed::CryptocurrencyJobs));
    }

    #[tokio::test]
    async fn ac_397_larajobs_is_explicit_only_and_fetches_its_fixed_feed() {
        let feed = Feed::parse("larajobs");
        assert_eq!(feed.map(Feed::id), Some("larajobs"));
        assert_eq!(
            feed.and_then(Feed::fixed_endpoint),
            Some("https://larajobs.com/feed")
        );
        assert_eq!(
            selected_providers(&json!({"providers":["larajobs"]}))
                .unwrap()
                .unwrap()
                .len(),
            1
        );

        let explicit =
            serde_yaml_ng::from_str::<YamlValue>("name: Lara board\nprovider: larajobs\n").unwrap();
        assert_eq!(entry_feed(&explicit), Some(feed.unwrap()));
        let arbitrary_url = serde_yaml_ng::from_str::<YamlValue>(
            "name: Lara board\ncareers_url: https://larajobs.com/\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&arbitrary_url), None);

        let feed_url = Feed::LaraJobs.fixed_endpoint().unwrap().to_owned();
        let xml = r#"<rss><channel><item>
            <title>Engineer &amp; Designer</title>
            <link>https://larajobs.com/job/1</link>
            <job:company>Acme</job:company><job:location>Remote</job:location>
            <pubDate>Thu, 02 Jul 2026 13:09:40 +0000</pubDate>
        </item></channel></rss>"#;
        let fetcher = StaticHtmlFetcher {
            responses: HashMap::from([(feed_url.clone(), Ok(xml.to_owned()))]),
            calls: Mutex::new(Vec::new()),
        };
        let result = fetch_feed(feed.unwrap(), &json!({"name":"Lara board"}), &fetcher)
            .await
            .unwrap();
        assert_eq!(*fetcher.calls.lock().unwrap(), [feed_url]);
        assert_eq!(result.jobs.len(), 1);
        assert_eq!(result.jobs[0].title, "Engineer & Designer");
        assert_eq!(result.jobs[0].company, "Acme");
        assert_eq!(result.jobs[0].location, "Remote");
        assert!(result.jobs[0].posted_at.is_some());
        assert_eq!(result.jobs[0].description, None);
    }

    #[tokio::test]
    async fn ac_398_nodesk_is_explicit_only_and_fetches_its_fixed_feed() {
        let feed = Feed::parse("nodesk");
        assert_eq!(feed.map(Feed::id), Some("nodesk"));
        assert_eq!(
            feed.and_then(Feed::fixed_endpoint),
            Some("https://nodesk.co/remote-jobs/index.xml")
        );
        assert_eq!(
            selected_providers(&json!({"providers":["nodesk"]}))
                .unwrap()
                .unwrap()
                .len(),
            1
        );

        let explicit =
            serde_yaml_ng::from_str::<YamlValue>("name: NoDesk board\nprovider: nodesk\n").unwrap();
        assert_eq!(entry_feed(&explicit), Some(feed.unwrap()));
        let arbitrary_url = serde_yaml_ng::from_str::<YamlValue>(
            "name: NoDesk board\ncareers_url: https://nodesk.co/remote-jobs/\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&arbitrary_url), None);

        let feed_url = Feed::NoDesk.fixed_endpoint().unwrap().to_owned();
        let xml = r#"<rss><channel><item>
            <title>Senior Product Manager, Hybrid Platform &amp;amp; Deployment Models at Temporal</title>
            <link>https://nodesk.co/jobs/temporal</link>
            <pubDate>Mon, 02 Jun 2025 12:00:00 GMT</pubDate>
        </item></channel></rss>"#;
        let fetcher = StaticHtmlFetcher {
            responses: HashMap::from([(feed_url.clone(), Ok(xml.to_owned()))]),
            calls: Mutex::new(Vec::new()),
        };
        let result = fetch_feed(feed.unwrap(), &json!({"name":"NoDesk board"}), &fetcher)
            .await
            .unwrap();
        assert_eq!(*fetcher.calls.lock().unwrap(), [feed_url]);
        assert_eq!(result.jobs.len(), 1);
        assert_eq!(
            result.jobs[0].title,
            "Senior Product Manager, Hybrid Platform & Deployment Models"
        );
        assert_eq!(result.jobs[0].company, "Temporal");
        assert_eq!(result.jobs[0].location, "");
        assert!(result.jobs[0].posted_at.is_some());
        assert_eq!(result.jobs[0].description, None);
    }

    #[test]
    fn ac_397_larajobs_is_scheduled_feed() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-larajobs-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Lara board\n    provider: larajobs\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_398_nodesk_is_scheduled_feed() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-nodesk-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: NoDesk board\n    provider: nodesk\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_246_zoho_recruit_provider_is_detected_and_selected() {
        assert_eq!(
            selected_providers(&json!({"providers":["zoho-recruit"]}))
                .unwrap()
                .unwrap()
                .iter()
                .next()
                .copied(),
            Some(Feed::ZohoRecruit)
        );

        let explicit = serde_yaml_ng::from_str::<YamlValue>(
            "name: Zoho Board\nprovider: zoho-recruit\ncareers_url: https://exampleco.zohorecruit.com/jobs/Careers/1\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&explicit), Some(Feed::ZohoRecruit));

        let detected = serde_yaml_ng::from_str::<YamlValue>(
            "name: Zoho Board\ncareers_url: https://exampleco.zohorecruit.com/jobs/Emplois\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&detected), Some(Feed::ZohoRecruit));
        for region in ["com", "ca", "eu", "in", "com.au", "jp", "sa", "com.cn"] {
            let host = format!("exampleco.zohorecruit.{region}");
            assert!(crate::zoho_recruit::supports_host(&host), "{host}");
        }
        for host in [
            "exampleco.zohorecruit.xyz",
            "exampleco.zohorecruit.com.evil.example",
            "zohorecruit.com",
        ] {
            assert!(!crate::zoho_recruit::supports_host(host), "{host}");
        }
        let unsupported_override = serde_yaml_ng::from_str::<YamlValue>(
            "name: Zoho Board\nprovider: other\ncareers_url: https://exampleco.zohorecruit.com/jobs/Careers\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&unsupported_override), None);
    }

    #[test]
    fn ac_246_zoho_recruit_list_matches_legacy_fixture() {
        let entry = json!({
            "name": "ExampleCo",
            "careers_url": "https://exampleco.zohorecruit.com:8443/jobs/Careers/100000000048333021"
        });
        let board_url = crate::zoho_recruit::board_url(&entry).unwrap();
        assert_eq!(board_url, "https://exampleco.zohorecruit.com/jobs/Careers");
        let html = include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-list.html");
        let jobs = crate::zoho_recruit::parse_list_page(html, &board_url, "ExampleCo").unwrap();
        assert_eq!(jobs.len(), 3);

        let remote = jobs.iter().find(|job| job.title == "QA Engineer").unwrap();
        assert_eq!(
            remote.url,
            "https://exampleco.zohorecruit.com/jobs/Careers/100000000048333021"
        );
        assert_eq!(remote.company, "ExampleCo");
        assert_eq!(remote.location, "Remote");
        assert_eq!(remote.description, None);
        assert_eq!(remote.posted_at, None);
        assert_eq!(remote.external_id.as_deref(), Some("100000000048333021"));

        let rd = jobs
            .iter()
            .find(|job| job.title == "R&D Engineer > Platform")
            .unwrap();
        assert_eq!(rd.location, "Barcelona, Catalonia, Spain");
        assert_eq!(rd.posted_at, parse_epoch_ms_utc("2026-10-15"));
        assert_eq!(
            rd.description.as_deref(),
            Some(
                "Company Description ExampleCo builds hotel software — day and night. We’re hiring an R&D engineer."
            )
        );

        let fallback = jobs.iter().find(|job| job.title == "Data Analyst").unwrap();
        assert_eq!(fallback.location, "Toronto, Canada, Remote");
        assert!(!jobs.iter().any(|job| {
            job.title == "Customer Service Representative" || job.title == "Hidden Draft"
        }));

        let empty =
            include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-list-empty.html");
        assert!(
            crate::zoho_recruit::parse_list_page(empty, &board_url, "ExampleCo")
                .unwrap()
                .is_empty()
        );
        let missing =
            include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-page-missing.html");
        assert!(
            crate::zoho_recruit::parse_list_page(missing, &board_url, "ExampleCo")
                .unwrap_err()
                .contains("Page does not exist")
        );
        assert!(
            crate::zoho_recruit::parse_list_page(
                "<input type=\"hidden\" id=\"jobs\" value=\"[{oops]\">",
                &board_url,
                "ExampleCo"
            )
            .unwrap_err()
            .contains("not JSON")
        );
        assert!(
            crate::zoho_recruit::parse_list_page("<input id=jobs>", &board_url, "ExampleCo")
                .unwrap_err()
                .contains("not JSON")
        );
        assert!(
            crate::zoho_recruit::parse_list_page(
                "<input type=\"hidden\" value=\"{&quot;jobs&quot;:[]}\" id=\"jobs\">",
                &board_url,
                "ExampleCo"
            )
            .unwrap_err()
            .contains("not an array")
        );
        let invalid_and_valid_ids = r#"<input type="hidden" value="[{&#34;id&#34;:&#34;\uD800bad&#34;,&#34;Posting_Title&#34;:&#34;Bad Id&#34;},{&#34;id&#34;:&#34;101&#34;,&#34;Posting_Title&#34;:&#34;Good Id&#34;}]" id="jobs">"#;
        let kept =
            crate::zoho_recruit::parse_list_page(invalid_and_valid_ids, &board_url, "ExampleCo")
                .unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].url, format!("{board_url}/101"));
        assert!(
            crate::zoho_recruit::board_url(&json!({
                "name": "Bad Board",
                "careers_url": "http://exampleco.zohorecruit.com/jobs/Careers"
            }))
            .is_err()
        );
    }

    #[tokio::test]
    async fn ac_246_zoho_recruit_fetch_uses_fixed_board_and_surfaces_errors() {
        let board_url = "https://exampleco.zohorecruit.com/jobs/Careers";
        let entry = json!({
            "name": "ExampleCo",
            "provider": "zoho-recruit",
            "careers_url": "https://exampleco.zohorecruit.com:8443/jobs/Careers/1",
        });
        let page = include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-list.html");
        let fetcher = StaticHtmlFetcher {
            responses: HashMap::from([(board_url.to_owned(), Ok(page.to_owned()))]),
            calls: Mutex::new(Vec::new()),
        };
        let result = fetch_feed(Feed::ZohoRecruit, &entry, &fetcher)
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 3);
        assert_eq!(fetcher.calls.lock().unwrap().as_slice(), [board_url]);

        let failed_fetcher = StaticHtmlFetcher {
            responses: HashMap::from([(board_url.to_owned(), Err("HTTP 503".to_owned()))]),
            calls: Mutex::new(Vec::new()),
        };
        assert_eq!(
            fetch_feed(Feed::ZohoRecruit, &entry, &failed_fetcher)
                .await
                .err()
                .unwrap(),
            "HTTP 503"
        );
        assert!(crate::zoho_recruit::board_url(&json!({"name":"Bad Board"})).is_err());
    }

    #[tokio::test]
    async fn ac_248_zoho_details_are_opt_in_bounded_and_paced() {
        use std::time::Instant;

        let board_url = "https://exampleco.zohorecruit.com/jobs/Careers";
        let page = include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-list.html");
        let default_fetcher = StaticHtmlFetcher {
            responses: HashMap::from([(board_url.to_owned(), Ok(page.to_owned()))]),
            calls: Mutex::new(Vec::new()),
        };
        let default_entry = json!({
            "name": "ExampleCo",
            "provider": "zoho-recruit",
            "careers_url": board_url,
        });
        let default_result = fetch_feed(Feed::ZohoRecruit, &default_entry, &default_fetcher)
            .await
            .unwrap();
        assert_eq!(default_result.jobs.len(), 3);
        assert_eq!(
            default_fetcher.calls.lock().unwrap().as_slice(),
            [board_url]
        );

        let first_detail_url = "https://exampleco.zohorecruit.com/jobs/Careers/100000000048333021";
        let second_detail_url = "https://exampleco.zohorecruit.com/jobs/Careers/100000000006043358";
        let detail =
            include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-detail.html")
                .replace("100000000001853029", "100000000048333021");
        let fetcher = StaticHtmlFetcher {
            responses: HashMap::from([
                (board_url.to_owned(), Ok(page.to_owned())),
                (first_detail_url.to_owned(), Ok(detail)),
                (second_detail_url.to_owned(), Err("HTTP 404".to_owned())),
            ]),
            calls: Mutex::new(Vec::new()),
        };
        let entry = json!({
            "name": "ExampleCo",
            "provider": "zoho-recruit",
            "careers_url": board_url,
            "zohoRecruit": {"fetchDetails": true, "detailLimit": 2},
        });
        let started = Instant::now();
        let result = fetch_feed(Feed::ZohoRecruit, &entry, &fetcher)
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 3);
        assert_eq!(
            fetcher.calls.lock().unwrap().as_slice(),
            [board_url, first_detail_url, second_detail_url]
        );
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(
            result.jobs[0].description.as_deref().is_some_and(
                |description| description.starts_with("This is a remote position. Job Title:")
            )
        );
        assert_eq!(result.jobs[0].posted_at, parse_epoch_ms_local("2026-05-14"));
        assert_eq!(
            serde_json::to_value(&result.jobs[0].salary).unwrap(),
            json!({"min": 65000.0, "max": 75000.0, "currency": "EUR"})
        );
        assert!(result.jobs[1]
            .description
            .as_deref()
            .is_some_and(|description| description.starts_with("Company Description ExampleCo")));
        assert_eq!(result.jobs[1].posted_at, parse_epoch_ms_local("2026-10-15"));
        assert!(result.jobs[1].salary.is_none());
        assert!(result.jobs[2].description.is_none());
    }

    #[test]
    fn ac_244_cryptocurrencyjobs_rss_normalizes_legacy_vectors() {
        let xml = concat!(
            "<?xml version=\"1.0\"?><rss><channel>",
            "<item><title><![CDATA[Engineer at Web3 at Acme &amp;amp; Co]]></title>",
            "<link> https://cryptocurrencyjobs.co/engineering/acme/ </link>",
            "<description><![CDATA[Acme &amp;amp; Co is looking to hire an Engineer to join their team. ",
            "This is a full-time position that is 100% remote with no geographical restrictions. ",
            "Work remotely from anywhere.]]></description>",
            "<pubDate>Wed, 01 Apr 2026 10:00:00 GMT</pubDate></item>",
            "<item><title>Solidity Engineer at Beta Labs</title>",
            "<guid>https://cryptocurrencyjobs.co/engineering/beta-solidity/</guid>",
            "<pubDate>not a date</pubDate></item>",
            "<item><title>Linkless role</title></item>",
            "</channel></rss>"
        );
        let jobs = parse_cryptocurrencyjobs_rss(xml);
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].title, "Engineer at Web3");
        assert_eq!(jobs[0].company, "Acme & Co");
        assert_eq!(
            jobs[0].url,
            "https://cryptocurrencyjobs.co/engineering/acme/"
        );
        assert_eq!(jobs[0].location, "Remote (worldwide)");
        assert_eq!(
            jobs[0].eligibility_text.as_deref(),
            Some("is 100% remote with no geographical restrictions. Work remotely from anywhere")
        );
        assert_eq!(
            jobs[0].posted_at,
            chrono::DateTime::parse_from_rfc2822("Wed, 01 Apr 2026 10:00:00 GMT")
                .ok()
                .map(|date| date.timestamp_millis())
        );
        assert_eq!(jobs[1].title, "Solidity Engineer");
        assert_eq!(jobs[1].company, "Beta Labs");
        assert_eq!(
            jobs[1].url,
            "https://cryptocurrencyjobs.co/engineering/beta-solidity/"
        );
        assert_eq!(jobs[1].posted_at, None);
        assert_eq!(jobs[1].description, None);
        assert_eq!(jobs[1].eligibility_text, None);
        assert!(parse_cryptocurrencyjobs_rss("").is_empty());
        let epoch = parse_cryptocurrencyjobs_rss(
            "<item><title>Epoch Role</title><link>https://cryptocurrencyjobs.co/epoch</link><pubDate>Thu, 01 Jan 1970 00:00:00 GMT</pubDate></item>",
        )
        .remove(0);
        assert_eq!(epoch.posted_at, None);
    }

    #[test]
    fn ac_244_cryptocurrencyjobs_applies_location_only_eligibility() {
        let cases = [
            (
                "This is a full-time position that is 100% remote with no geographical restrictions. Work remotely from anywhere.",
                "is 100% remote with no geographical restrictions. Work remotely from anywhere",
                "Remote (worldwide)",
            ),
            (
                "This is a contract position that is based in New York NY.",
                "is based in New York NY",
                "New York, NY",
            ),
            (
                "This is a full-time position that is based in Montreal QC.",
                "is based in Montreal QC",
                "Montreal, QC",
            ),
            (
                "This is a full-time position that is based in Paris.",
                "is based in Paris",
                "Paris",
            ),
            (
                "This is a full-time position that can be based in London, or New York NY.",
                "can be based in London, or New York NY",
                "London; New York, NY",
            ),
            (
                "This is a full-time position that can be based in Grand Cayman, or New York NY.",
                "can be based in Grand Cayman, or New York NY",
                "Grand Cayman; New York, NY",
            ),
            (
                "This is a full-time position that can be based in Miami, or San Francisco.",
                "can be based in Miami, or San Francisco",
                "Miami; San Francisco",
            ),
            (
                "This is a full-time position that is remote or can be based in Palo Alto CA.",
                "is remote or can be based in Palo Alto CA",
                "Remote; Palo Alto, CA",
            ),
            (
                "This is a full-time position that can be done remotely anywhere in the United States, or Canada.",
                "can be done remotely anywhere in the United States, or Canada",
                "Remote (United States, Canada)",
            ),
            (
                "This is a contract position that can be done remotely anywhere in Philippines or Vietnam.",
                "can be done remotely anywhere in Philippines or Vietnam",
                "Remote (Philippines, Vietnam)",
            ),
            (
                "This is a full-time position that can be done remotely anywhere in Canada, Europe, North America or the United Kingdom.",
                "can be done remotely anywhere in Canada, Europe, North America or the United Kingdom",
                "Remote (Canada, Europe, North America, United Kingdom)",
            ),
            (
                "This is a full-time position that can be done remotely anywhere in the United States or on-site in New York NY, or San Francisco CA.",
                "can be done remotely anywhere in the United States or on-site in New York NY, or San Francisco CA",
                "Remote (United States); New York, NY; San Francisco, CA",
            ),
            (
                "This is a full-time position that can be done remotely anywhere in APAC, Asia, EMEA or the United Kingdom or on-site in Singapore, or Tokyo.",
                "can be done remotely anywhere in APAC, Asia, EMEA or the United Kingdom or on-site in Singapore, or Tokyo",
                "Remote (APAC, Asia, EMEA, United Kingdom); Singapore; Tokyo",
            ),
            (
                "This is a full-time position that can be done remotely anywhere in North America or on-site in Chicago.",
                "can be done remotely anywhere in North America or on-site in Chicago",
                "Remote (North America); Chicago",
            ),
        ];
        for (teaser, expected_clause, expected_location) in cases {
            let xml = format!(
                "<item><title>Rust Engineer at Canada Crypto</title><link>https://cryptocurrencyjobs.co/job</link><description><![CDATA[{teaser}]]></description></item>"
            );
            let job = parse_cryptocurrencyjobs_rss(&xml).remove(0);
            assert_eq!(
                job.eligibility_text.as_deref(),
                Some(expected_clause),
                "{teaser}"
            );
            assert_eq!(job.location, expected_location, "{teaser}");
            assert!(!job.location.to_ascii_lowercase().contains("on-site"));
            assert_eq!(job.description, None);
        }

        let no_clause = parse_cryptocurrencyjobs_rss(
            "<item><title>Product Designer (New York only)</title><link>https://cryptocurrencyjobs.co/job</link><description><![CDATA[Acme is looking to hire a Product Designer to join their team. This is a full-time position.]]></description></item>",
        )
        .remove(0);
        assert_eq!(no_clause.location, "");
        assert_eq!(no_clause.eligibility_text, None);
        assert_eq!(
            crate::cryptocurrencyjobs::location_from_clause("is hybrid in Berlin"),
            ""
        );

        let worldwide_with_misleading_company = parse_cryptocurrencyjobs_rss(
            "<item><title>Rust Engineer at Canada Crypto</title><link>https://cryptocurrencyjobs.co/job</link><description><![CDATA[Canada Crypto seeks a Rust Engineer. This is a full-time position that is 100% remote with no geographical restrictions.]]></description></item>",
        )
        .remove(0);
        let content_yaml = profile::parse_yaml("positive: [solidity]\n").unwrap();
        let content_filter = parse_content_filter(Some(&content_yaml)).unwrap().unwrap();
        assert!(content_filter.keeps(worldwide_with_misleading_company.description.as_deref()));
        let country_yaml =
            profile::parse_yaml("exclusionary: ['no geographical restrictions']\n").unwrap();
        let country_filter =
            parse_country_eligibility_filter(Some(&country_yaml), "Canada").unwrap();
        assert!(!country_filter.keeps(&worldwide_with_misleading_company));
        assert_eq!(
            worldwide_with_misleading_company
                .eligibility_text
                .as_deref(),
            Some("is 100% remote with no geographical restrictions")
        );
    }

    #[tokio::test]
    async fn ac_244_cryptocurrencyjobs_text_fetch_uses_fixed_url_and_surfaces_errors() {
        let xml = "<item><title>Rust Engineer</title><link>https://cryptocurrencyjobs.co/job</link></item>";
        let fetcher = StaticHtmlFetcher {
            responses: HashMap::from([(
                Feed::CryptocurrencyJobs
                    .fixed_endpoint()
                    .unwrap()
                    .to_owned(),
                Ok(xml.to_owned()),
            )]),
            calls: Mutex::new(Vec::new()),
        };
        let found = fetch_feed(Feed::CryptocurrencyJobs, &json!({}), &fetcher)
            .await
            .unwrap();
        assert_eq!(found.jobs.len(), 1);
        assert_eq!(
            *fetcher.calls.lock().unwrap(),
            vec!["https://cryptocurrencyjobs.co/index.xml"]
        );

        let failed_fetcher = StaticHtmlFetcher {
            responses: HashMap::from([(
                Feed::CryptocurrencyJobs
                    .fixed_endpoint()
                    .unwrap()
                    .to_owned(),
                Err("network down".to_owned()),
            )]),
            calls: Mutex::new(Vec::new()),
        };
        assert_eq!(
            fetch_feed(Feed::CryptocurrencyJobs, &json!({}), &failed_fetcher)
                .await
                .err()
                .unwrap(),
            "network down"
        );
        assert_eq!(failed_fetcher.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn ac_216_respects_himalayas_and_fourdayweek_date_semantics() {
        assert_eq!(
            parse_epoch_ms_utc("2026-10-27T12:56:13"),
            Some(1_793_105_773_000)
        );
        assert_eq!(parse_epoch_ms_local("2026-10-27"), Some(1_793_059_200_000));
        assert_eq!(
            to_epoch_ms_value(&json!(1_700_000_000)),
            Some(1_700_000_000_000)
        );
    }

    #[test]
    fn ac_222_country_eligibility_filter_matches_legacy_rules() {
        fn job(description: Option<&str>, eligibility_text: Option<&str>) -> Job {
            Job {
                description: description.map(str::to_owned),
                eligibility_text: eligibility_text.map(str::to_owned),
                employment_type: Some("contract"),
                ..Job::default()
            }
        }

        assert!(parse_country_eligibility_filter(None, "Germany").is_none());

        let config = profile::parse_yaml(
            "exclusionary: ['us-based candidates only', 17, '']\ninclusive: ['north america']\n",
        )
        .unwrap();
        let filter = parse_country_eligibility_filter(Some(&config), " Germany ").unwrap();
        assert!(filter.keeps(&job(None, None)));
        assert!(!filter.keeps(&job(None, Some("US-based candidates only"))));
        assert!(filter.keeps(&job(Some("Roles are limited to North America"), None)));
        assert!(filter.keeps(&job(
            Some("US-based candidates only"),
            Some("We also accept candidates from Germany")
        )));
        assert!(!filter.keeps(&job(Some("US-based candidates only"), None)));
        let missing_country_with_inclusive =
            parse_country_eligibility_filter(Some(&config), "").unwrap();
        assert!(missing_country_with_inclusive.keeps(&job(
            Some("US-based candidates only, North America eligible"),
            None
        )));

        let scalar_config =
            profile::parse_yaml("exclusionary: 'US only'\ninclusive: []\n").unwrap();
        let scalar = parse_country_eligibility_filter(Some(&scalar_config), "Canada").unwrap();
        assert!(!scalar.keeps(&job(Some("US only"), None)));
        assert!(scalar.keeps(&job(Some("US only or Canada"), None)));
        assert!(scalar.keeps(&job(Some("Worldwide remote"), None)));
        let missing_country = parse_country_eligibility_filter(Some(&scalar_config), "").unwrap();
        assert!(!missing_country.keeps(&job(Some("US only"), None)));

        let empty = profile::parse_yaml("exclusionary: [false, 4]\ninclusive: 12\n").unwrap();
        assert!(
            parse_country_eligibility_filter(Some(&empty), "Germany")
                .unwrap()
                .keeps(&job(Some("US only"), None))
        );
        assert!(
            parse_country_eligibility_filter(Some(&scalar_config), " United States ")
                .unwrap()
                .keeps(&job(Some("US only"), None))
        );
        assert_eq!(
            country_eligibility_text(&job(Some(" US only "), Some("  Canada too  "))),
            " US only \n  Canada too  "
        );

        let strict = parse_country_eligibility_filter(Some(&scalar_config), "Germany").unwrap();
        let employment_config =
            profile::parse_yaml("allow: [contract]\ninclude_unknown: false\n").unwrap();
        let employment = parse_employment_type_filter(Some(&employment_config))
            .unwrap()
            .unwrap();
        let mut removed_by_employment = job(Some("US only"), None);
        removed_by_employment.employment_type = Some("full_time");
        let found = FeedResult {
            jobs: vec![
                job(Some("US only"), None),
                job(Some("US only, Germany eligible"), None),
                job(None, Some("Eligibility details only")),
                removed_by_employment,
            ],
            truncated: false,
            metadata: None,
        };
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            found,
            &ScanFilters {
                employment_type: Some(&employment),
                country_eligibility: Some(&strict),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 4);
        assert_eq!(board["accepted"], 2);
        assert_eq!(board["filteredEmploymentType"], 1);
        assert_eq!(board["filteredCountryEligibility"], 1);
        assert_eq!(board["jobs"].as_array().unwrap().len(), 2);
        assert_eq!(
            board["jobs"][1]["eligibilityText"],
            "Eligibility details only"
        );
    }

    #[test]
    fn ac_222_profile_country_load_uses_selected_profile_and_returns_empty_for_invalid_input() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-country-filter-{}-{id}",
            std::process::id()
        ));
        let config = root.join("config");
        let profiles = root.join("profiles");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(
            config.join("profile.yml"),
            "location:\n  country: ' Canada '\n",
        )
        .unwrap();
        std::fs::write(
            profiles.join("active.yml"),
            "location:\n  country: Germany\n",
        )
        .unwrap();
        assert_eq!(load_candidate_country(&root, None), "Canada");
        assert_eq!(
            load_candidate_country(&root, Some(std::path::Path::new("profiles/active.yml"))),
            "Germany"
        );

        std::fs::write(profiles.join("active.yml"), "location: [\n").unwrap();
        assert_eq!(
            load_candidate_country(&root, Some(std::path::Path::new("profiles/active.yml"))),
            ""
        );
        std::fs::write(profiles.join("active.yml"), "location:\n  country: 42\n").unwrap();
        assert_eq!(
            load_candidate_country(&root, Some(std::path::Path::new("profiles/active.yml"))),
            ""
        );
        assert_eq!(
            load_candidate_country(&root, Some(std::path::Path::new("profiles/missing.yml"))),
            ""
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ac_223_content_filter_matches_legacy_rules() {
        assert!(parse_content_filter(None).unwrap().is_none());
        assert!(
            parse_content_filter(Some(&YamlValue::Null))
                .unwrap()
                .is_none()
        );

        let config = profile::parse_yaml("positive: [Rust, go]\nnegative: [php]\n").unwrap();
        let filter = parse_content_filter(Some(&config)).unwrap().unwrap();
        assert!(filter.keeps(None));
        assert!(filter.keeps(Some("Senior RUST engineer")));
        assert!(filter.keeps(Some("A role mentioning MongoDB")));
        assert!(!filter.keeps(Some("Rust and legacy PHP")));
        assert!(!filter.keeps(Some("A Python team")));

        let prefixed = profile::parse_yaml("negative: [java, stem:ios, word:go]\n").unwrap();
        let prefixed = parse_content_filter(Some(&prefixed)).unwrap().unwrap();
        assert!(!prefixed.keeps(Some("TypeScript and JavaScript")));
        assert!(!prefixed.keeps(Some("iOS app development")));
        assert!(prefixed.keeps(Some("curiosity and MongoDB")));
        assert!(!prefixed.keeps(Some("Go developer")));
        assert!(prefixed.keeps(Some("MongoDB and Django")));
        let cjk = profile::parse_yaml("negative: [word:ai, word:intern]\n").unwrap();
        let cjk = parse_content_filter(Some(&cjk)).unwrap().unwrap();
        assert!(!cjk.keeps(Some("AI全栈工程师")));
        assert!(cjk.keeps(Some("preintern and JavaScript")));

        let traits = profile::parse_yaml(
            "positive: ['pre-sales | presales', customer-facing]\nnegative: [word:intern]\nmin_match: 2\n",
        )
        .unwrap();
        let traits = parse_content_filter(Some(&traits)).unwrap().unwrap();
        assert!(!traits.keeps(Some("pre-sales and presales")));
        assert!(traits.keeps(Some("presales customer‑facing")));
        assert!(!traits.keeps(Some("presales customer-facing intern")));

        let invalid = profile::parse_yaml("positive: [demo]\nmin_match: 2\n").unwrap();
        assert_eq!(
            parse_content_filter(Some(&invalid)).unwrap_err(),
            "content_filter.min_match must be an integer from 1 to 1 (the number of distinct content_filter.positive entries)"
        );
        let invalid = profile::parse_yaml("min_match: 1\n").unwrap();
        assert_eq!(
            parse_content_filter(Some(&invalid)).unwrap_err(),
            "content_filter.min_match needs a non-empty content_filter.positive list"
        );
        for invalid in [
            "positive: [demo]\nmin_match: 1.5\n",
            "positive: [demo]\nmin_match: '1'\n",
            "positive: [demo]\nmin_match: null\n",
        ] {
            assert!(parse_content_filter(Some(&profile::parse_yaml(invalid).unwrap())).is_err());
        }
        let invalid = profile::parse_yaml("rescue_title_misses: 'yes'\n").unwrap();
        assert!(parse_content_filter(Some(&invalid)).is_err());
        let invalid = profile::parse_yaml("positive: [demo]\nrescue_title_misses: true\n").unwrap();
        assert!(parse_content_filter(Some(&invalid)).is_ok());
        let invalid = profile::parse_yaml("rescue_title_misses: true\n").unwrap();
        assert_eq!(
            parse_content_filter(Some(&invalid)).unwrap_err(),
            "content_filter.rescue_title_misses needs a non-empty content_filter.positive list"
        );

        let content_config = profile::parse_yaml("positive: [rust]\nnegative: [php]\n").unwrap();
        let content = parse_content_filter(Some(&content_config))
            .unwrap()
            .unwrap();
        let country_config =
            profile::parse_yaml("exclusionary: ['us only']\ninclusive: []\n").unwrap();
        let country = parse_country_eligibility_filter(Some(&country_config), "Germany").unwrap();
        let found = FeedResult {
            jobs: [
                Some("US only and PHP"),
                Some("US only and Rust"),
                Some("US only and Rust; Germany is eligible"),
                None,
                Some("Python only"),
            ]
            .into_iter()
            .map(|description| Job {
                description: description.map(str::to_owned),
                employment_type: Some("contract"),
                ..Job::default()
            })
            .collect(),
            truncated: false,
            metadata: None,
        };
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            found,
            &ScanFilters {
                content: Some(&content),
                country_eligibility: Some(&country),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 5);
        assert_eq!(board["filteredContent"], 2);
        assert_eq!(board["filteredCountryEligibility"], 1);
        assert_eq!(board["accepted"], 2);
    }

    #[test]
    fn ac_224_title_filter_scoping_and_rescue_match_legacy_rules() {
        let config = profile::parse_yaml(
            "title_filter:\n  positive: [Engineer, 'Product Manager', 'Data + Engineer']\n  negative: ['senior', 'alert unless manager | director']\ncontent_filter:\n  positive: [python]\n  negative: [blocked]\n  rescue_title_misses: true\n  by_title_keyword:\n    Engineer:\n      positive: [rust]\n    Product Manager:\n      positive: [sql]\nstaffing_agency_filter:\n  mode: skip\n  agencies: [Michael Page]\n",
        )
        .unwrap();
        let global_title = config
            .as_mapping()
            .unwrap()
            .get(YamlValue::String("title_filter".to_owned()))
            .unwrap();
        let title_filter = parse_title_filter(Some(global_title));
        let matches = |title| title_filter.decide(title, false).0 == TitleDecision::Match;
        assert!(matches("Data   Engineer"));
        assert!(!matches("Data Analyst"));
        assert!(!matches("Senior Engineer"));
        assert!(!matches("Engineer Alert Analyst"));
        assert!(matches("Engineer Alert Manager"));
        assert!(matches("Engineer Alert Director"));
        assert!(
            title_filter
                .decide("AI Engineer", false)
                .1
                .contains(&"Engineer".to_owned())
        );

        let acronym = parse_title_filter(Some(&profile::parse_yaml("positive: [COO]\n").unwrap()));
        assert_eq!(acronym.decide("COO", false).0, TitleDecision::Match);
        assert_eq!(
            acronym.decide("Coordinator", false).0,
            TitleDecision::Reject
        );
        let cjk_acronym =
            parse_title_filter(Some(&profile::parse_yaml("positive: [AI]\n").unwrap()));
        assert_eq!(
            cjk_acronym.decide("AI全栈工程师", false).0,
            TitleDecision::Match
        );
        let prefix = parse_title_filter(Some(
            &profile::parse_yaml("positive: ['word:intern', 'stem:agent']\n").unwrap(),
        ));
        assert_eq!(
            prefix.decide("Operations Intern", false).0,
            TitleDecision::Match
        );
        assert_eq!(
            prefix.decide("Internal Tools", false).0,
            TitleDecision::Reject
        );
        assert_eq!(
            prefix.decide("Agentforce Engineer", false).0,
            TitleDecision::Match
        );
        assert_eq!(
            prefix.decide("Reagents Engineer", false).0,
            TitleDecision::Reject
        );
        let folded = parse_title_filter(Some(
            &profile::parse_yaml("positive: ['Producción Manager']\n").unwrap(),
        ));
        assert_eq!(
            folded.decide("PRODUCCION\u{00a0}  Manager", false).0,
            TitleDecision::Match
        );

        let content = parse_content_filter(
            config
                .as_mapping()
                .unwrap()
                .get(YamlValue::String("content_filter".to_owned())),
        )
        .unwrap()
        .unwrap();
        let agency = parse_staffing_agency_filter(
            config
                .as_mapping()
                .unwrap()
                .get(YamlValue::String("staffing_agency_filter".to_owned())),
        )
        .unwrap()
        .unwrap();
        let mut jobs = [
            ("AI Engineer", Some("Python and Rust")),
            ("AI Engineer", Some("Python only")),
            ("Product Manager", Some("SQL and analytics")),
            ("Engineer Product Manager", Some("Python only")),
            ("Engineer Product Manager", Some("Rust only")),
            ("QA Analyst", Some("Python experience")),
            ("QA Analyst", Some("Python but blocked")),
            ("Senior Engineer", Some("Python and Rust")),
            ("Engineer", None),
            ("QA Analyst", None),
        ]
        .into_iter()
        .map(|(title, description)| Job {
            title: title.to_owned(),
            description: description.map(str::to_owned),
            ..Job::default()
        })
        .collect::<Vec<_>>();
        jobs.push(Job {
            title: "QA Analyst".to_owned(),
            company: "Michael Page".to_owned(),
            description: Some("Python experience".to_owned()),
            ..Job::default()
        });
        let board = filtered_board_result_with_title_filter(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs,
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                staffing_agency: Some(&agency),
                content: Some(&content),
                ..ScanFilters::default()
            },
            &title_filter,
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 11);
        assert_eq!(board["filteredTitle"], 3);
        assert_eq!(board["filteredContent"], 2);
        assert_eq!(board["filteredAgency"], 1);
        assert_eq!(board["accepted"], 5);
        assert_eq!(
            board["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|job| job["title"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "AI Engineer",
                "Product Manager",
                "Engineer Product Manager",
                "QA Analyst",
                "Engineer",
            ]
        );

        let entry_without_positives =
            profile::parse_yaml("title_filter:\n  negative: [junior]\n").unwrap();
        let inherited = resolve_entry_title_filter(&entry_without_positives, Some(global_title));
        assert_eq!(
            inherited.decide("Senior Engineer", false).0,
            TitleDecision::Match
        );
        assert_eq!(
            inherited.decide("Junior Engineer", false).0,
            TitleDecision::Reject
        );

        let entry_with_positives = profile::parse_yaml(
            "title_filter:\n  positive: ['Product Manager']\n  negative: [junior]\n",
        )
        .unwrap();
        let replaced = resolve_entry_title_filter(&entry_with_positives, Some(global_title));
        assert_eq!(
            replaced.decide("AI Engineer", false).0,
            TitleDecision::Reject
        );
        assert_eq!(
            replaced.decide("Product Manager", false).0,
            TitleDecision::Match
        );
    }

    #[test]
    fn ac_225_location_filter_counts_after_title_filter() {
        let location_config = profile::parse_yaml("allow: [Germany]\n").unwrap();
        let location_filter = location_filter::LocationFilter::parse(Some(&location_config), None)
            .unwrap()
            .unwrap();
        let title_config = profile::parse_yaml("positive: [Engineer]\n").unwrap();
        let title_filter = parse_title_filter(Some(&title_config));
        let found = FeedResult {
            jobs: [
                ("Engineer", "Berlin, Germany"),
                ("Engineer", "Paris, France"),
                ("Analyst", "Berlin, Germany"),
            ]
            .into_iter()
            .map(|(title, location)| Job {
                title: title.to_owned(),
                location: location.to_owned(),
                ..Job::default()
            })
            .collect(),
            truncated: false,
            metadata: None,
        };
        let board = filtered_board_result_with_title_filter(
            "Acme".to_owned(),
            Feed::Remotive,
            found,
            &ScanFilters {
                location: Some(&location_filter),
                ..ScanFilters::default()
            },
            &title_filter,
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 3);
        assert_eq!(board["filteredTitle"], 1);
        assert_eq!(board["filteredLocation"], 1);
        assert_eq!(board["accepted"], 1);
    }

    #[test]
    fn ac_396_title_location_and_age_rejections_keep_run_history_details() {
        const DAY_MS: i64 = 86_400_000;
        let now_ms = 1_800_000_000_000_i64;
        let location_config = profile::parse_yaml("allow: [Germany]\n").unwrap();
        let location_filter = location_filter::LocationFilter::parse(Some(&location_config), None)
            .unwrap()
            .unwrap();
        let age_config = profile::parse_yaml("45\n").unwrap();
        let age_filter = posting_age_filter(Some(&age_config), now_ms).unwrap();
        let title_config = profile::parse_yaml("positive: [Engineer]\n").unwrap();
        let title_filter = parse_title_filter(Some(&title_config));
        let job = |id: &str, title: &str, location: &str, posted_at: Option<i64>| Job {
            title: title.to_owned(),
            url: format!("https://example.test/{id}"),
            company: "Example Co".to_owned(),
            location: location.to_owned(),
            posted_at,
            ..Job::default()
        };
        let board = filtered_board_result_with_title_filter(
            "Example Co".to_owned(),
            Feed::Greenhouse,
            FeedResult {
                jobs: vec![
                    job("title", "Analyst", "Berlin, Germany", Some(now_ms)),
                    job("location", "Engineer", "Paris, France", Some(now_ms)),
                    job(
                        "age",
                        "Engineer",
                        "Berlin, Germany",
                        Some(now_ms - 46 * DAY_MS),
                    ),
                    job(
                        "accepted",
                        "Engineer",
                        "Berlin, Germany",
                        Some(now_ms - DAY_MS),
                    ),
                ],
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                location: Some(&location_filter),
                posting_age: Some(&age_filter),
                ..ScanFilters::default()
            },
            &title_filter,
        );

        let history_offers = run_history_offers(std::slice::from_ref(&board));
        let statuses = history_offers
            .iter()
            .map(|offer| offer["status"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            statuses,
            ["skipped_title", "skipped_location", "skipped_age"]
        );
        assert_eq!(history_offers[0]["url"], "https://example.test/title");
        assert_eq!(history_offers[1]["url"], "https://example.test/location");
        assert_eq!(history_offers[2]["url"], "https://example.test/age");
        assert_eq!(history_offers[2]["postedAt"], "2026-11-30");
        assert_eq!(history_offers[0]["source"], "greenhouse");
        assert_eq!(board.accepted, 1);
        assert!(
            serde_json::to_value(board)
                .unwrap()
                .get("historyOffers")
                .is_none()
        );
    }

    #[test]
    fn ac_226_visa_filter_counts_after_country_eligibility() {
        let visa_config = profile::parse_yaml(
            "enabled: true\nrequire_mention: true\npositive: [sponsorship]\nnegative: ['no visa sponsorship']\n",
        )
        .unwrap();
        let visa_filter = visa_filter::VisaFilter::parse(Some(&visa_config)).unwrap();
        let country_config =
            profile::parse_yaml("exclusionary: ['US only']\ninclusive: []\n").unwrap();
        let country_filter =
            parse_country_eligibility_filter(Some(&country_config), "Germany").unwrap();
        let job = |description: &str, visa_text: Option<&str>| Job {
            description: Some(description.to_owned()),
            visa_text: visa_text.map(str::to_owned),
            ..Job::default()
        };
        let found = FeedResult {
            jobs: vec![
                job("We offer visa sponsorship.", None),
                job("No visa sponsorship.", None),
                job("US only; no visa sponsorship.", Some("Germany")),
                job("Build the product.", None),
                job("Build the product.", Some("Sponsorship is available.")),
            ],
            truncated: false,
            metadata: None,
        };
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            found,
            &ScanFilters {
                country_eligibility: Some(&country_filter),
                visa: Some(&visa_filter),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 5);
        assert_eq!(board["filteredCountryEligibility"], 1);
        assert_eq!(board["filteredVisa"], 2);
        assert_eq!(board["accepted"], 2);
        assert_eq!(board["jobs"].as_array().unwrap().len(), 2);
        assert!(board["jobs"][1].get("visaText").is_none());
    }

    #[test]
    fn ac_227_field_filters_match_legacy_and_report_unavailable_fields() {
        let config = profile::parse_yaml(
            "title_filter:\n  positive: [Engineer]\n  negative: [senior]\nfield_filters:\n  description:\n    positive: ['word:python']\n    negative: [blocked]\n  noc:\n    positive: ['stem:22']\njob_boards:\n  - name: Remotive\n    provider: remotive\n    filter_on: [description, noc, ' description ']\n",
        )
        .unwrap();
        let config = config.as_mapping().unwrap();
        let field_filters = parse_declared_field_filters(config).unwrap();
        let board_entry = config
            .get(YamlValue::String("job_boards".to_owned()))
            .and_then(YamlValue::as_sequence)
            .and_then(|boards| boards.first())
            .unwrap();
        let declared_fields = normalize_filter_on(board_entry);
        assert_eq!(declared_fields, ["description", "noc"]);
        assert_eq!(
            normalize_filter_on(&profile::parse_yaml("name: Remotive\n").unwrap()),
            ["title"]
        );

        let title_filter =
            parse_title_filter(config.get(YamlValue::String("title_filter".to_owned())));
        let jobs = [
            Job {
                title: "Analyst".to_owned(),
                description: Some("Python Engineer".to_owned()),
                ..Job::default()
            },
            Job {
                title: "Analyst".to_owned(),
                description: Some("Python but blocked".to_owned()),
                ..Job::default()
            },
            Job {
                title: "Analyst".to_owned(),
                description: Some("Rust only".to_owned()),
                ..Job::default()
            },
            Job {
                title: "Analyst".to_owned(),
                description: Some("   ".to_owned()),
                ..Job::default()
            },
            Job {
                title: "Analyst".to_owned(),
                description: Some("Python".to_owned()),
                ..Job::default()
            },
        ];
        let board = filtered_board_result_with_fields(
            "Remotive".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: jobs.to_vec(),
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            &title_filter,
            &declared_fields,
            &field_filters,
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 5);
        assert_eq!(board["filteredField"], 2);
        assert_eq!(board["filteredTitle"], 0);
        assert_eq!(board["unavailableFilterFields"], json!(["noc"]));
        assert_eq!(board["passedFieldAbsent"], 3);
        assert_eq!(board["accepted"], 3);

        let with_title =
            normalize_filter_on(&profile::parse_yaml("filter_on: [title, description]\n").unwrap());
        let title_gated = filtered_board_result_with_fields(
            "Remotive".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: vec![
                    Job {
                        title: "Analyst".to_owned(),
                        description: Some("Python".to_owned()),
                        ..Job::default()
                    },
                    Job {
                        title: "Engineer".to_owned(),
                        description: Some("Rust".to_owned()),
                        ..Job::default()
                    },
                    Job {
                        title: "Senior Engineer".to_owned(),
                        description: Some("Python".to_owned()),
                        ..Job::default()
                    },
                ],
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            &title_filter,
            &with_title,
            &field_filters,
        );
        let title_gated = serde_json::to_value(title_gated).unwrap();
        assert_eq!(title_gated["found"], 3);
        assert_eq!(title_gated["filteredTitle"], 2);
        assert_eq!(title_gated["filteredField"], 1);
        assert_eq!(title_gated["passedFieldAbsent"], 0);
        assert_eq!(title_gated["accepted"], 0);
    }

    #[test]
    fn ac_228_scan_feeds_exposes_trust_before_declared_field_filter() {
        let config = profile::parse_yaml(
            "trust_filter:\n  enabled: true\nfield_filters:\n  trustScore:\n    positive: ['60']\njob_boards:\n  - name: Remotive\n    provider: remotive\n    filter_on: trustScore\n",
        )
        .unwrap();
        let config = config.as_mapping().unwrap();
        let trust = trust_filter::TrustFilter::parse(
            config.get(YamlValue::String("trust_filter".to_owned())),
        );
        let field_filters = parse_declared_field_filters(config).unwrap();
        let board_entry = config
            .get(YamlValue::String("job_boards".to_owned()))
            .and_then(YamlValue::as_sequence)
            .and_then(|boards| boards.first())
            .unwrap();
        let declared_fields = normalize_filter_on(board_entry);
        let title_filter = parse_title_filter(None);
        let board = filtered_board_result_with_fields(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: vec![
                    Job {
                        title: "Any title".to_owned(),
                        url: "https://openai.com/jobs".to_owned(),
                        company: "OpenAI".to_owned(),
                        ..Job::default()
                    },
                    Job {
                        title: "Any title".to_owned(),
                        url: "https://bit.ly/job".to_owned(),
                        company: "OpenAI".to_owned(),
                        ..Job::default()
                    },
                    Job {
                        title: "Any title".to_owned(),
                        company: "Acme".to_owned(),
                        ..Job::default()
                    },
                    Job {
                        title: "Any title".to_owned(),
                        url: "not-a-url".to_owned(),
                        company: "Acme".to_owned(),
                        ..Job::default()
                    },
                ],
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                trust: Some(&trust),
                ..ScanFilters::default()
            },
            &title_filter,
            &declared_fields,
            &field_filters,
        );
        let summary = summarize_trust(std::slice::from_ref(&board)).unwrap();
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 4);
        assert_eq!(board["filteredField"], 2);
        assert_eq!(board["accepted"], 2);
        assert_eq!(board["jobs"][0]["trustScore"], 60);
        assert_eq!(
            board["jobs"][0]["trustFlags"],
            json!(["suspicious_domain", "company_domain_mismatch"])
        );
        assert_eq!(board["jobs"][0]["trustLevel"], "medium");
        assert_eq!(board["jobs"][1]["trustFlags"], json!(["missing_apply_url"]));
        assert_eq!(
            serde_json::to_value(summary).unwrap(),
            json!({
                "high": 0,
                "medium": 2,
                "low": 0,
                "flags": {
                    "company_domain_mismatch": 1,
                    "missing_apply_url": 1,
                    "suspicious_domain": 1
                }
            })
        );
    }

    #[test]
    fn ac_229_cooldown_filter_matches_legacy_rules() {
        let config = profile::parse_yaml(
            "Acme:\n  last_apply_date: '2026-01-01'\n  same_role_days: 30\n  applied_to: ['Senior Engineer']\n  cross_role_bucket: all_EM_roles\n",
        )
        .unwrap();
        let before_expiry = NaiveDate::from_ymd_opt(2026, 1, 30).unwrap();
        let filter = parse_reapply_filter(Some(&config), before_expiry);
        let jobs = vec![
            Job {
                company: "Acme, Inc.".to_owned(),
                title: "Senior Engineer II".to_owned(),
                url: "https://example.test/1".to_owned(),
                posted_at: Some(1_791_986_400_000),
                listing_identity: Some(json!({
                    "ats_provider":"greenhouse",
                    "board_slug":"example",
                    "posting_id":"1"
                })),
                ..Job::default()
            },
            Job {
                company: "Acmetric".to_owned(),
                title: "Senior Engineer".to_owned(),
                url: "https://example.test/2".to_owned(),
                ..Job::default()
            },
            Job {
                company: "Acme".to_owned(),
                title: "Engineering Manager".to_owned(),
                url: "https://example.test/3".to_owned(),
                ..Job::default()
            },
            Job {
                company: "Acme".to_owned(),
                title: "Data Scientist".to_owned(),
                url: "https://example.test/4".to_owned(),
                ..Job::default()
            },
            Job {
                company: "Acme".to_owned(),
                title: "VP, EM".to_owned(),
                url: "https://example.test/5".to_owned(),
                ..Job::default()
            },
            Job {
                company: "Acme".to_owned(),
                title: "Systems Analyst".to_owned(),
                url: "https://example.test/6".to_owned(),
                ..Job::default()
            },
        ];
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: jobs.clone(),
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                cooldown: Some(&filter),
                ..ScanFilters::default()
            },
        );
        let history_offers = run_history_offers(std::slice::from_ref(&board));
        assert_eq!(history_offers.len(), 3);
        assert_eq!(history_offers[0]["source"], "remotive");
        assert_eq!(history_offers[0]["status"], "cooldown:Acme:2026-01-31");
        assert_eq!(history_offers[0]["postedAt"], "2026-10-14");
        assert!(history_offers[0]["listingIdentity"].is_object());
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 6);
        assert_eq!(board["accepted"], 3);
        assert_eq!(board["filteredCooldown"], 3);
        assert_eq!(board["cooldownOffers"][0]["url"], "https://example.test/1");
        assert_eq!(
            board["cooldownOffers"][0]["status"],
            "cooldown:Acme:2026-01-31"
        );

        let (kept, cooldown) = apply_reapply_filter(jobs.clone(), &filter);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[0].url, "https://example.test/2");
        assert_eq!(kept[1].url, "https://example.test/4");
        assert_eq!(kept[2].url, "https://example.test/6");
        assert_eq!(cooldown.len(), 3);
        assert_eq!(cooldown[0].status, "cooldown:Acme:2026-01-31");
        assert_eq!(cooldown[0].cooldown_until, "2026-01-31");
        assert_eq!(cooldown[1].url, "https://example.test/3");

        let expiry_day = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        let expired = parse_reapply_filter(Some(&config), expiry_day);
        let (kept, cooldown) = apply_reapply_filter(jobs, &expired);
        assert_eq!(kept.len(), 6);
        assert!(cooldown.is_empty(), "the expiry day itself must pass");

        let no_duration = profile::parse_yaml(
            "Acme:\n  last_apply_date: '2026-01-30'\n  applied_to: [Engineer]\n",
        )
        .unwrap();
        let same_day = parse_reapply_filter(Some(&no_duration), before_expiry);
        let (kept, cooldown) = apply_reapply_filter(
            vec![Job {
                company: "Acme".to_owned(),
                title: "Engineer".to_owned(),
                ..Job::default()
            }],
            &same_day,
        );
        assert_eq!(kept.len(), 1, "an absent same_role_days defaults to zero");
        assert!(cooldown.is_empty());

        let japanese = profile::parse_yaml(
            "株式会社アカネ:\n  last_apply_date: '2026-01-01'\n  same_role_days: 30\n  applied_to: [Engineer]\n",
        )
        .unwrap();
        let filter = parse_reapply_filter(Some(&japanese), before_expiry);
        let jobs = vec![
            Job {
                company: "株式会社アカネ".to_owned(),
                title: "Engineer".to_owned(),
                ..Job::default()
            },
            Job {
                company: "合同会社アカネ".to_owned(),
                title: "Engineer".to_owned(),
                ..Job::default()
            },
        ];
        let (kept, cooldown) = apply_reapply_filter(jobs, &filter);
        assert_eq!(cooldown.len(), 1);
        assert_eq!(kept[0].company, "合同会社アカネ");

        let unicode = profile::parse_yaml(
            "Nestlé:\n  last_apply_date: '2026-01-01'\n  same_role_days: 30\n  applied_to: [Engineer]\n",
        )
        .unwrap();
        let filter = parse_reapply_filter(Some(&unicode), before_expiry);
        let (kept, cooldown) = apply_reapply_filter(
            vec![
                Job {
                    company: "Nestlé Deutschland".to_owned(),
                    title: "Engineer".to_owned(),
                    ..Job::default()
                },
                Job {
                    company: "Nestle Deutschland".to_owned(),
                    title: "Engineer".to_owned(),
                    ..Job::default()
                },
            ],
            &filter,
        );
        assert_eq!(cooldown.len(), 1, "accented names retain their identity");
        assert_eq!(kept[0].company, "Nestle Deutschland");
    }

    #[test]
    fn ac_229_cooldown_load_uses_selected_profile_and_ignores_invalid_data() {
        static NEXT_PROFILE_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_PROFILE_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-reapply-profile-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let default_profile = root.join("config/profile.yml");
        fs::create_dir_all(default_profile.parent().unwrap()).unwrap();
        fs::write(&default_profile, "re_apply_windows: {}\n").unwrap();
        let selected_profile = root.join("profiles/active.yml");
        fs::create_dir_all(selected_profile.parent().unwrap()).unwrap();
        fs::write(
            &selected_profile,
            "re_apply_windows:\n  Acme:\n    last_apply_date: '2026-01-01'\n    same_role_days: 30\n    applied_to: [Engineer]\n  Invalid day:\n    last_apply_date: 'yesterday'\n    applied_to: [Engineer]\n  Invalid days:\n    last_apply_date: '2026-01-01'\n    same_role_days: 1.5\n    applied_to: [Engineer]\n  Invalid roles:\n    last_apply_date: '2026-01-01'\n    applied_to: [Engineer, 4]\n",
        )
        .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 1, 30).unwrap();
        let filter = load_reapply_filter(&root, Some(&selected_profile), today);
        let job = Job {
            company: "Acme".to_owned(),
            title: "Engineer".to_owned(),
            ..Job::default()
        };
        let (_, cooldown) = apply_reapply_filter(vec![job], &filter);
        assert_eq!(
            cooldown.len(),
            1,
            "only the valid selected-profile entry applies"
        );
        assert_eq!(cooldown[0].status, "cooldown:Acme:2026-01-31");

        fs::write(&selected_profile, "re_apply_windows: [unterminated\n").unwrap();
        let malformed = load_reapply_filter(&root, Some(&selected_profile), today);
        let (_, cooldown) = apply_reapply_filter(
            vec![Job {
                company: "Acme".to_owned(),
                title: "Engineer".to_owned(),
                ..Job::default()
            }],
            &malformed,
        );
        assert!(
            cooldown.is_empty(),
            "an unreadable profile disables cooldowns"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_230_skip_tier_filter_uses_entry_override_and_counts() {
        let config = profile::parse_yaml(
            "skip_tiers: [intern, entry]\njob_boards:\n  - name: inherited\n  - name: disabled\n    skip_tiers: []\n  - name: senior-only\n    skip_tiers: [senior]\n",
        )
        .unwrap();
        let config = config.as_mapping().unwrap();
        let global =
            parse_global_skip_tiers(config.get(YamlValue::String("skip_tiers".to_owned())));
        assert_eq!(global, ["intern", "entry"]);
        let boards = config
            .get(YamlValue::String("job_boards".to_owned()))
            .and_then(YamlValue::as_sequence)
            .unwrap();
        let inherited = parse_entry_skip_tiers(&boards[0], &global).unwrap();
        let disabled = parse_entry_skip_tiers(&boards[1], &global).unwrap();
        let senior_only = parse_entry_skip_tiers(&boards[2], &global).unwrap();
        assert_eq!(inherited, ["intern", "entry"]);
        assert!(disabled.is_empty());
        assert_eq!(senior_only, ["senior"]);

        let jobs = vec![
            Job {
                title: "Software Engineer Intern".to_owned(),
                ..Job::default()
            },
            Job {
                title: "Junior Software Engineer".to_owned(),
                ..Job::default()
            },
            Job {
                title: "Software Engineer".to_owned(),
                ..Job::default()
            },
            Job {
                title: "Senior Software Engineer".to_owned(),
                ..Job::default()
            },
        ];
        let (kept, filtered) = apply_skip_tier_filter(jobs.clone(), &inherited);
        assert_eq!(filtered, 2);
        assert_eq!(kept.len(), 2);
        let (kept, filtered) = apply_skip_tier_filter(jobs.clone(), &disabled);
        assert_eq!(filtered, 0);
        assert_eq!(kept.len(), 4);
        let board = filtered_board_result(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs,
                truncated: false,
                metadata: None,
            },
            &ScanFilters {
                skip_tiers: Some(&inherited),
                ..ScanFilters::default()
            },
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["found"], 4);
        assert_eq!(board["filteredTier"], 2);
        assert_eq!(board["accepted"], 2);

        for invalid in ["skip_tiers: senior\n", "skip_tiers: [lead]\n"] {
            let entry = profile::parse_yaml(invalid).unwrap();
            assert!(parse_entry_skip_tiers(&entry, &global).is_err());
        }
    }

    #[tokio::test]
    async fn ac_299_jobicy_feed_preserves_filters_pagination_and_job_fields() {
        let provider = Feed::parse("jobicy").expect("Jobicy provider is registered");
        assert_eq!(provider.id(), "jobicy");

        let first = json!({
            "jobs": [
                {
                    "jobTitle":"Senior R&#038;D Engineer &#8211; Part-Time",
                    "companyName":"Zone &#038; Co",
                    "jobGeo":" LATAM &#8211; Remote ",
                    "url":"https://jobicy.com/jobs/one",
                    "jobDescription":"<p>Full <strong>HTML</strong> description.</p>",
                    "pubDate":"2026-11-05T10:00:00Z"
                },
                {
                    "jobTitle":"Wrong host",
                    "url":"https://jobs.example.com/jobs/wrong"
                },
                {
                    "jobTitle":"   ",
                    "url":"https://jobicy.com/jobs/blank"
                }
            ],
            "nextCursor":"AgAAAABq7TQw+/=_-x",
            "hasMore":true
        });
        let second = json!({
            "jobs": [
                {"jobTitle":"Duplicate", "url":"https://jobicy.com/jobs/one"},
                {
                    "jobTitle":"Backend Engineer",
                    "companyName":"&nbsp;",
                    "jobGeo":"Europe",
                    "url":"https://www.jobicy.com/jobs/two",
                    "pubDate":"invalid"
                }
            ],
            "nextCursor":null,
            "hasMore":false
        });
        let fetcher = FixtureFetcher::new(move |raw_url| {
            let url = Url::parse(raw_url).unwrap();
            let query = url.query_pairs().collect::<HashMap<_, _>>();
            assert_eq!(query.get("count").map(|value| value.as_ref()), Some("100"));
            assert_eq!(query.get("geo").map(|value| value.as_ref()), Some("latam"));
            assert_eq!(
                query.get("industry").map(|value| value.as_ref()),
                Some("engineering")
            );
            assert_eq!(
                query.get("tag").map(|value| value.as_ref()),
                Some("react junior")
            );
            if query.contains_key("cursor") {
                assert_eq!(
                    query.get("cursor").map(|value| value.as_ref()),
                    Some("AgAAAABq7TQw+/=_-x")
                );
                Ok(second.clone())
            } else {
                Ok(first.clone())
            }
        });
        let entry = json!({
            "name":"Jobicy Board",
            "provider":"jobicy",
            "geo":" LATAM ",
            "industry":"Engineering",
            "tag":"  react junior  "
        });
        let result = fetch_feed(provider, &entry, &fetcher).await.unwrap();
        assert_eq!(fetcher.requests().len(), 2);
        assert!(!result.truncated);
        assert_eq!(result.jobs.len(), 2, "cross-page URLs are deduplicated");
        let first = &result.jobs[0];
        assert_eq!(first.title, "Senior R&D Engineer – Part-Time");
        assert_eq!(first.company, "Zone & Co");
        assert_eq!(first.location, "LATAM – Remote");
        assert_eq!(
            first.description.as_deref(),
            Some("<p>Full <strong>HTML</strong> description.</p>")
        );
        assert_eq!(serde_json::to_value(first).unwrap()["isRemote"], true);
        assert_eq!(
            first.posted_at,
            parse_epoch_ms_local("2026-11-05T10:00:00Z")
        );
        assert_eq!(result.jobs[1].company, "Jobicy Board");
        assert_eq!(
            serde_json::to_value(&result.jobs[1]).unwrap()["isRemote"],
            true
        );
        assert_eq!(result.jobs[1].posted_at, None);
    }

    #[tokio::test]
    async fn ac_299_jobicy_feed_marks_partial_results_and_validates_config() {
        let provider = Feed::parse("jobicy").expect("Jobicy provider is registered");
        let no_calls = FixtureFetcher::new(|_| panic!("invalid config must fail before fetch"));
        for invalid in [
            json!({"geo":"../etc"}),
            json!({"industry":"data science"}),
            json!({"tag":"   "}),
            json!({"tag":"x".repeat(101)}),
            json!({"tag":"python\nignore"}),
            json!({"geo":["latam"]}),
        ] {
            assert!(
                fetch_feed(provider, &invalid, &no_calls).await.is_err(),
                "{invalid}"
            );
        }
        assert!(no_calls.requests().is_empty());

        let rejected_filter = FixtureFetcher::new(|_| {
            Err("Jobicy rejected the request (HTTP 400): Invalid geo slug".to_owned())
        });
        let rejected =
            match fetch_feed(provider, &json!({"name":"Jobicy LATAM"}), &rejected_filter).await {
                Err(error) => error,
                Ok(_) => panic!("the first-page HTTP 400 must fail the scan"),
            };
        assert_eq!(
            rejected,
            "jobicy: Jobicy LATAM: Jobicy rejected the request (HTTP 400): Invalid geo slug"
        );

        for (raw, expected) in [
            (None, JOBICY_DEFAULT_MAX_PAGES),
            (Some(json!(3)), 3),
            (Some(json!(1000)), JOBICY_MAX_PAGES),
            (Some(json!("5")), JOBICY_DEFAULT_MAX_PAGES),
            (Some(json!(1.5)), JOBICY_DEFAULT_MAX_PAGES),
        ] {
            let entry = raw
                .map(|max_pages| json!({"max_pages":max_pages}))
                .unwrap_or_else(|| json!({}));
            assert_eq!(jobicy_max_pages(&entry), expected);
        }

        let page = json!({
            "jobs":[{"jobTitle":"Engineer","url":"https://jobicy.com/jobs/1"}],
            "nextCursor":"next",
            "hasMore":true
        });
        let capped_fetcher = FixtureFetcher::new(move |_| Ok(page.clone()));
        let capped = fetch_feed(provider, &json!({"max_pages":1}), &capped_fetcher)
            .await
            .unwrap();
        assert_eq!(capped.jobs.len(), 1);
        assert!(capped.truncated);
        assert_eq!(capped_fetcher.requests().len(), 1);

        let later_failure = FixtureFetcher::new(|url| {
            let cursor = Url::parse(url)
                .unwrap()
                .query_pairs()
                .any(|(key, _)| key == "cursor");
            if cursor {
                Err("HTTP 503".to_owned())
            } else {
                Ok(json!({
                    "jobs":[{"jobTitle":"Engineer","url":"https://jobicy.com/jobs/1"}],
                    "nextCursor":"next",
                    "hasMore":true
                }))
            }
        });
        let partial = fetch_feed(provider, &json!({}), &later_failure)
            .await
            .unwrap();
        assert_eq!(partial.jobs.len(), 1);
        assert!(partial.truncated);
        assert_eq!(later_failure.requests().len(), 2);

        let repeated_cursor = FixtureFetcher::new(|url| {
            let has_cursor = Url::parse(url)
                .unwrap()
                .query_pairs()
                .any(|(key, _)| key == "cursor");
            Ok(json!({
                "jobs":[{"jobTitle":"Engineer","url":if has_cursor {"https://jobicy.com/jobs/2"} else {"https://jobicy.com/jobs/1"}}],
                "nextCursor":"same",
                "hasMore":true
            }))
        });
        let repeated = fetch_feed(provider, &json!({}), &repeated_cursor)
            .await
            .unwrap();
        assert_eq!(repeated.jobs.len(), 2);
        assert!(repeated.truncated);
        assert_eq!(repeated_cursor.requests().len(), 2);

        let oversized_cursor = "x".repeat(JOBICY_MAX_CURSOR_LENGTH + 1);
        let oversized_page = json!({
            "jobs":[{"jobTitle":"Engineer","url":"https://jobicy.com/jobs/1"}],
            "nextCursor":oversized_cursor,
            "hasMore":true
        });
        let oversized_fetcher = FixtureFetcher::new(move |_| Ok(oversized_page.clone()));
        let oversized = fetch_feed(provider, &json!({}), &oversized_fetcher)
            .await
            .unwrap();
        assert_eq!(oversized.jobs.len(), 1);
        assert!(oversized.truncated);
        assert_eq!(oversized_fetcher.requests().len(), 1);
    }

    #[tokio::test]
    async fn ac_300_remote_com_feed_normalizes_rows_and_salary() {
        let provider = Feed::parse("remote-com").expect("Remote.com provider is registered");
        assert_eq!(provider.id(), "remote-com");
        assert_eq!(provider.fixed_endpoint(), Some(REMOTE_COM_API_URL));
        assert!(
            selected_providers(&json!({"providers":["remote-com"]}))
                .unwrap()
                .is_some_and(|providers| providers.contains(&provider))
        );
        let response = json!({
            "jobs": [
                {
                    "status": "open",
                    "accepting_applications": true,
                    "title": "  Operations Lead  ",
                    "location": "emea,  emea ,NORAM",
                    "workplace": "remote",
                    "opened_at": "2026-10-30T09:52:09Z",
                    "public_id": "id/one",
                    "description": ".",
                    "pay": {"rows": [{"min": 90000, "max": "120000", "currency": "eur"}]}
                },
                {
                    "status": "open",
                    "title": "One-sided salary",
                    "location": "MENA",
                    "workplace": "spaceship",
                    "opened_at": "not a date",
                    "public_id": "id two",
                    "pay": {"rows": [{"min": null, "max": "100000", "currency": "usd"}]}
                },
                {"title":"Closed by flag","public_id":"closed-flag","accepting_applications":false},
                {"title":"Closed by status","public_id":"closed-status","status":"closed"},
                {"title":"   ","public_id":"blank-title"},
                {"title":"No ID"},
                {"title":"Numeric ID","public_id":7},
                null
            ]
        });
        let fetcher = FixtureFetcher::new(move |url| {
            assert_eq!(url, REMOTE_COM_API_URL);
            Ok(response.clone())
        });
        let result = fetch_feed(
            provider,
            &json!({"careers_url":"https://apply.remote.com/jobs"}),
            &fetcher,
        )
        .await
        .unwrap();
        assert_eq!(fetcher.requests(), [REMOTE_COM_API_URL]);
        assert_eq!(result.jobs.len(), 2);

        let first = serde_json::to_value(&result.jobs[0]).unwrap();
        assert_eq!(first["title"], "Operations Lead");
        assert_eq!(first["url"], "https://apply.remote.com/jobs/id%2Fone");
        assert_eq!(first["company"], "Remote");
        assert_eq!(
            first["location"],
            "Remote · EMEA (Europe, Middle East & Africa) / NORAM (North America)"
        );
        assert_eq!(first["externalId"], "id/one");
        assert_eq!(first["postedAt"], 1_793_353_929_000_i64);
        assert_eq!(first["salary"]["min"], 90_000.0);
        assert_eq!(first["salary"]["max"], 120_000.0);
        assert_eq!(first["salary"]["currency"], "EUR");
        assert_eq!(first["salary"]["period"], "year");
        assert_eq!(first["salary"]["posted"]["min"], 90_000.0);
        assert_eq!(first["salary"]["posted"]["max"], 120_000.0);
        assert!(first.get("description").is_none());
        assert!(first.get("workplaceType").is_none());
        assert!(first.get("employmentType").is_none());

        let second = serde_json::to_value(&result.jobs[1]).unwrap();
        assert_eq!(second["url"], "https://apply.remote.com/jobs/id%20two");
        assert_eq!(second["location"], "MENA");
        assert!(second.get("postedAt").is_none());
        assert_eq!(second["salary"]["min"], 100_000.0);
        assert_eq!(second["salary"]["max"], 100_000.0);
        assert!(second["salary"]["posted"].get("min").is_none());
        assert_eq!(second["salary"]["posted"]["max"], 100_000.0);
    }

    #[test]
    fn ac_300_remote_com_feed_rejects_bad_envelopes() {
        for value in [
            json!({}),
            json!({"jobs":null}),
            json!({"jobs":{}}),
            json!({"results":[]}),
            json!([]),
            Value::Null,
        ] {
            let error = normalize_remote_com(&value).unwrap_err();
            assert!(
                error.contains("remote-com: unexpected API response"),
                "{error}"
            );
        }
        assert!(
            normalize_remote_com(&json!({"jobs":[]}))
                .unwrap()
                .jobs
                .is_empty()
        );
        assert_eq!(
            format_remote_com_location(Some("EMEA, EMEA, LATAM"), Some("On_Site")),
            "On-site · EMEA (Europe, Middle East & Africa) / LATAM (Latin America)"
        );
    }

    #[test]
    fn ac_300_scheduled_portal_gate_accepts_remote_com() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-remote-com-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Remote\n    careers_url: https://apply.remote.com/jobs\n  - name: Remote explicit\n    provider: remote-com\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_299_scheduled_portal_gate_accepts_jobicy() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-jobicy-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Jobicy\n    provider: jobicy\n    geo: latam\n    max_pages: 2\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_367_tencent_is_a_supported_configured_feed() {
        let feed = Feed::parse("tencent").expect("Tencent is a supported feed");
        assert_eq!(feed.id(), "tencent");
        assert_eq!(feed.fixed_endpoint(), None);
        assert_eq!(
            entry_feed(
                &serde_yaml_ng::from_str::<YamlValue>(
                    "name: Tencent\ncareers_url: https://careers.metadata.com/search.html\n"
                )
                .unwrap()
            ),
            Some(feed)
        );
        assert_eq!(
            entry_feed(
                &serde_yaml_ng::from_str::<YamlValue>(
                    "name: Tencent\ncareers_url: https://evil.example/careers.metadata.com\n"
                )
                .unwrap()
            ),
            None
        );
        assert_eq!(
            entry_feed(
                &serde_yaml_ng::from_str::<YamlValue>(
                    "name: Tencent\napi: https://careers.metadata.com/search.html\n"
                )
                .unwrap()
            ),
            None,
            "legacy detection reads careers_url, not api"
        );
        assert_eq!(
            entry_feed(
                &serde_yaml_ng::from_str::<YamlValue>(
                    "name: Tencent\ncareers_url: https://careers.metadata.com./search.html\n"
                )
                .unwrap()
            ),
            Some(feed)
        );
        for unsupported in [
            "http://careers.metadata.com/search.html",
            "https://evil.example/careers.metadata.com",
            "https://careers.metadata.com.evil.example/search.html",
            "https://user@careers.metadata.com/search.html",
            "https://careers.metadata.com:8443/search.html",
        ] {
            let config = format!("name: Tencent\ncareers_url: {unsupported}\n");
            let parsed = serde_yaml_ng::from_str::<YamlValue>(&config).unwrap();
            assert_eq!(entry_feed(&parsed), None, "{unsupported}");
        }
        assert_eq!(
            selected_providers(&json!({"providers":["tencent"]})).unwrap(),
            Some(HashSet::from([feed]))
        );
        assert_eq!(tencent_max_pages(Some(&json!("2"))), 2);
        assert_eq!(
            tencent_max_pages(Some(&json!(1.5))),
            TENCENT_DEFAULT_MAX_PAGES
        );
        assert_eq!(tencent_max_pages(Some(&json!(true))), 1);
    }

    #[test]
    fn ac_367_tencent_normalizes_posts_dates_and_safe_fallback_urls() {
        let response = json!({
            "Data": {
                "Count": "42",
                "Posts": [
                    {
                        "PostId": 1001,
                        "RecruitPostName": " 大模型算法工程师 ",
                        "PostURL": "http://careers.metadata.com/jobdesc.html?postId=1001",
                        "CountryName": "中国",
                        "LocationName": "深圳",
                        "BGName": "TEG",
                        "CategoryName": "技术",
                        "RequireWorkYearsName": "3年",
                        "Responsibility": "负责大模型训练与推理优化。",
                        "LastUpdateTime": "2026年06月23日"
                    },
                    {
                        "PostId": "id /中文",
                        "RecruitPostName": "AI产品经理",
                        "CountryName": "中国",
                        "LocationName": "北京",
                        "LastUpdateTime": "not a date"
                    },
                    {"RecruitPostName":"Invalid link", "PostURL":"javascript:alert(1)"},
                    {"RecruitPostName":"  ", "PostURL":"https://careers.metadata.com/jobdesc.html?postId=4"}
                ]
            }
        });
        let page = parse_tencent_response(&response, "腾讯");
        assert_eq!(page.total, 42.0);
        assert_eq!(page.raw_count, Some(4));
        assert_eq!(page.jobs.len(), 2);
        assert_eq!(page.jobs[0].title, "大模型算法工程师");
        assert_eq!(
            page.jobs[0].url,
            "http://careers.metadata.com/jobdesc.html?postId=1001"
        );
        assert_eq!(page.jobs[0].company, "腾讯");
        assert_eq!(page.jobs[0].location, "中国-深圳");
        assert_eq!(
            page.jobs[0].description.as_deref(),
            Some("BG: TEG 类别: 技术 经验: 3年 负责大模型训练与推理优化。")
        );
        assert_eq!(
            page.jobs[0].posted_at,
            Some(
                Utc.with_ymd_and_hms(2026, 6, 23, 0, 0, 0)
                    .unwrap()
                    .timestamp_millis()
            )
        );
        assert_eq!(
            page.jobs[1].url,
            "https://careers.metadata.com/jobdesc.html?postId=id%20%2F%E4%B8%AD%E6%96%87"
        );
        assert_eq!(page.jobs[1].location, "中国-北京");
        assert_eq!(page.jobs[1].posted_at, None);

        let missing_posts =
            parse_tencent_response(&json!({"Data":{"Count":0,"Posts":null}}), "腾讯");
        assert_eq!(missing_posts.jobs.len(), 0);
        assert_eq!(missing_posts.raw_count, None);
    }

    #[tokio::test]
    async fn ac_367_tencent_paginates_keywords_and_deduplicates_by_url() {
        let fetcher = FixtureFetcher::new(|raw_url| {
            let url = Url::parse(raw_url).unwrap();
            assert_eq!(url.path(), "/tencentcareer/api/post/Query");
            let query = url.query_pairs().collect::<HashMap<_, _>>();
            assert!(
                query
                    .get("timestamp")
                    .is_some_and(|value| value.parse::<i64>().is_ok())
            );
            assert_eq!(
                query.get("pageSize").map(|value| value.as_ref()),
                Some("100")
            );
            assert_eq!(
                query.get("language").map(|value| value.as_ref()),
                Some("zh-cn")
            );
            let keyword = query.get("keyword").map(|value| value.as_ref()).unwrap();
            let page = query.get("pageIndex").unwrap().parse::<usize>().unwrap();
            let posts = match (keyword, page) {
                ("AI", 1) => (1..=100)
                    .map(|id| json!({
                        "PostId":id,
                        "RecruitPostName":format!("AI Role {id}"),
                        "PostURL":format!("https://careers.metadata.com/jobdesc.html?postId={id}")
                    }))
                    .collect::<Vec<_>>(),
                ("AI", 2) => (101..=150)
                    .map(|id| json!({
                        "PostId":id,
                        "RecruitPostName":format!("AI Role {id}"),
                        "PostURL":format!("https://careers.metadata.com/jobdesc.html?postId={id}")
                    }))
                    .collect::<Vec<_>>(),
                ("大模型", 1) => vec![
                    json!({
                        "PostId":1,
                        "RecruitPostName":"duplicate with changed title",
                        "PostURL":"https://careers.metadata.com/jobdesc.html?postId=1"
                    }),
                    json!({
                        "PostId":151,
                        "RecruitPostName":"Keyword Role",
                        "PostURL":"https://careers.metadata.com/jobdesc.html?postId=151"
                    }),
                ],
                _ => panic!("unexpected Tencent page {keyword:?} {page}"),
            };
            Ok(json!({
                "Code":200,
                "Data":{"Count":if keyword == "AI" {150} else {2}, "Posts":posts}
            }))
        });
        let result = fetch_tencent(
            &json!({"name":"Tencent", "keywords":["AI", "大模型"], "max_pages":3}),
            &fetcher,
        )
        .await
        .unwrap();
        assert_eq!(fetcher.requests().len(), 3);
        assert_eq!(result.jobs.len(), 151);
        assert_eq!(result.jobs[0].title, "AI Role 1");
        assert_eq!(result.jobs[150].title, "Keyword Role");
        assert!(!result.truncated);
        assert_eq!(
            result
                .metadata
                .as_ref()
                .unwrap()
                .query_scope
                .as_ref()
                .unwrap()
                .queries,
            ["AI", "大模型"]
        );
        let board = filtered_board_result(
            "Tencent".to_owned(),
            Feed::Tencent,
            result,
            &ScanFilters::default(),
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(
            board["queryScope"],
            json!({"config":"keywords", "queries":["AI", "大模型"]})
        );
    }

    #[tokio::test]
    async fn ac_367_tencent_page_caps_and_later_failures_keep_partial_results() {
        let capped = FixtureFetcher::new(|_| {
            Ok(json!({
                "Data":{
                    "Count":500,
                    "Posts":(1..=100).map(|id| json!({
                        "PostId":id,
                        "RecruitPostName":format!("Role {id}"),
                        "PostURL":format!("https://careers.metadata.com/jobdesc.html?postId={id}")
                    })).collect::<Vec<_>>()
                }
            }))
        });
        let result = fetch_tencent(&json!({"name":"Tencent", "max_pages":1}), &capped)
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 100);
        assert!(result.truncated);
        assert_eq!(
            result
                .metadata
                .as_ref()
                .unwrap()
                .partial
                .as_ref()
                .unwrap()
                .reason,
            "page-cap"
        );
        assert_eq!(
            result
                .metadata
                .as_ref()
                .unwrap()
                .partial
                .as_ref()
                .unwrap()
                .fetched,
            100
        );
        let board = filtered_board_result(
            "Tencent".to_owned(),
            Feed::Tencent,
            result,
            &ScanFilters::default(),
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(board["truncated"], true);
        assert_eq!(
            board["partial"],
            json!({"reason":"page-cap", "fetched":100})
        );
        assert!(board.get("queryScope").is_none());
        assert_eq!(capped.requests().len(), 1);

        let partial = FixtureFetcher::new(|raw_url| {
            let url = Url::parse(raw_url).unwrap();
            let query = url.query_pairs().collect::<HashMap<_, _>>();
            let keyword = query.get("keyword").map(|value| value.as_ref()).unwrap();
            let page = query.get("pageIndex").unwrap().parse::<usize>().unwrap();
            if keyword == "first" && page == 1 {
                Ok(json!({"Data":{"Count":1,"Posts":[{
                    "PostId":7,
                    "RecruitPostName":"Survivor",
                    "PostURL":"https://careers.metadata.com/jobdesc.html?postId=7"
                }]}}))
            } else {
                Err("HTTP 503".to_owned())
            }
        });
        let result = fetch_tencent(
            &json!({"name":"Tencent", "keywords":["first", "second"], "max_pages":2}),
            &partial,
        )
        .await
        .unwrap();
        assert_eq!(result.jobs.len(), 1);
        assert_eq!(result.jobs[0].title, "Survivor");
        assert!(result.truncated);
        assert_eq!(
            result
                .metadata
                .as_ref()
                .unwrap()
                .partial
                .as_ref()
                .unwrap()
                .reason,
            "fetch-error"
        );
        assert_eq!(
            result
                .metadata
                .as_ref()
                .unwrap()
                .query_scope
                .as_ref()
                .unwrap()
                .queries,
            ["first", "second"]
        );
        let board = filtered_board_result(
            "Tencent".to_owned(),
            Feed::Tencent,
            result,
            &ScanFilters::default(),
        );
        let board = serde_json::to_value(board).unwrap();
        assert_eq!(
            board["partial"],
            json!({"reason":"fetch-error", "fetched":1})
        );
        assert_eq!(
            board["queryScope"],
            json!({"config":"keywords", "queries":["first", "second"]})
        );
        assert_eq!(partial.requests().len(), 2);

        let first_failure = FixtureFetcher::new(|_| Err("HTTP 500".to_owned()));
        assert_eq!(
            fetch_tencent(&json!({"name":"Tencent"}), &first_failure)
                .await
                .unwrap_err(),
            "HTTP 500"
        );

        let empty_then_failure = FixtureFetcher::new(|raw_url| {
            let url = Url::parse(raw_url).unwrap();
            let query = url.query_pairs().collect::<HashMap<_, _>>();
            if query.get("keyword").map(|value| value.as_ref()) == Some("empty") {
                Ok(json!({"Data":{"Count":0,"Posts":[]}}))
            } else {
                Err("HTTP 503".to_owned())
            }
        });
        let result = fetch_tencent(
            &json!({"name":"Tencent", "keywords":["empty", "later"]}),
            &empty_then_failure,
        )
        .await
        .unwrap();
        assert!(result.jobs.is_empty());
        assert!(
            result.truncated,
            "successful empty first query keeps board alive"
        );
    }

    #[test]
    fn ac_367_scheduled_portal_gate_accepts_tencent() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-tencent-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Tencent\n    careers_url: https://careers.metadata.com/search.html\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_369_greenhouse_is_a_supported_configured_feed() {
        assert_eq!(Feed::parse("greenhouse").map(Feed::id), Some("greenhouse"));

        for yaml in [
            "name: Acme\nprovider: greenhouse\n",
            "name: Acme\napi: https://boards-api.greenhouse.io/v1/boards/acme/jobs\n",
            "name: Acme\ncareers_url: https://job-boards.greenhouse.io/acme\n",
            "name: Acme\ncareers_url: https://boards.greenhouse.io/embed/job_board?for=acme\n",
            "name: Acme\ncareers_url: https://boards.eu.greenhouse.io/acme\n",
        ] {
            let entry = serde_yaml_ng::from_str::<YamlValue>(yaml).unwrap();
            assert_eq!(
                entry_feed(&entry).map(Feed::id),
                Some("greenhouse"),
                "{yaml}"
            );
        }

        for yaml in [
            "name: Acme\ncareers_url: http://boards.greenhouse.io/acme\n",
            "name: Acme\ncareers_url: https://evil.example/boards.greenhouse.io/acme\n",
            "name: Acme\ncareers_url: https://job-boards.greenhouse.io.evil.example/acme\n",
            "name: Acme\napi: http://boards-api.greenhouse.io/v1/boards/acme/jobs\n",
        ] {
            let entry = serde_yaml_ng::from_str::<YamlValue>(yaml).unwrap();
            assert_eq!(entry_feed(&entry), None, "{yaml}");
        }
    }

    #[tokio::test]
    async fn ac_369_greenhouse_normalizes_contentful_jobs_and_skips_malformed_rows() {
        let body = format!("&lt;p&gt;A &amp; B&lt;/p&gt;{}", "Long text. ".repeat(500));
        let response = json!({
            "jobs": [
                {
                    "id": 101,
                    "title": "Senior Engineer",
                    "absolute_url": "https://job-boards.greenhouse.io/acme/jobs/101",
                    "first_published": "2026-12-01T10:00:00Z",
                    "requisition_id": "REQ-101",
                    "location": {"name": "Hybrid"},
                    "offices": [{"name": "Austin"}, {"name": "Boston"}, {"name": "Austin"}],
                    "content": body,
                    "departments": [{"name": "Engineering"}]
                },
                null,
                {"title":"Missing URL"},
                {"title":" ","absolute_url":"https://job-boards.greenhouse.io/acme/jobs/102"}
            ]
        });
        let fetcher = static_json_fetcher(HashMap::from([(
            "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true".to_owned(),
            Ok(response),
        )]));
        let entry = json!({
            "name":"Acme",
            "careers_url":"https://job-boards.greenhouse.io/acme"
        });
        let feed = Feed::parse("greenhouse").unwrap();
        let result = fetch_feed(feed, &entry, fetcher.as_ref()).await.unwrap();

        assert_eq!(
            fetcher.calls.lock().unwrap().as_slice(),
            ["https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true"]
        );
        assert_eq!(result.jobs.len(), 1);
        let job = &result.jobs[0];
        assert_eq!(job.title, "Senior Engineer");
        assert_eq!(job.company, "Acme");
        assert_eq!(job.external_id.as_deref(), Some("101"));
        assert_eq!(job.requisition_id.as_deref(), Some("REQ-101"));
        assert_eq!(job.department.as_deref(), Some("Engineering"));
        assert_eq!(
            job.listing_identity,
            Some(json!({
                "ats_provider":"greenhouse",
                "board_slug":"acme",
                "posting_id":"101"
            }))
        );
        assert_eq!(job.location, "Hybrid · Austin · Boston");
        assert_eq!(
            job.locations
                .as_deref()
                .map(|locations| locations.iter().map(String::as_str).collect::<Vec<_>>()),
            Some(vec!["Austin", "Boston"])
        );
        assert!(job.posted_at.is_some());
        let description = job.description.as_deref().unwrap();
        assert!(description.starts_with("A & B Long text."));
        assert!(description.len() > DESCRIPTION_CAP);
        assert_eq!(
            greenhouse_entry_timeout(&json!({"timeout_ms": 45000})),
            Some(Duration::from_secs(45))
        );
        assert_eq!(greenhouse_entry_timeout(&json!({"timeout_ms": 0})), None);
        assert_eq!(
            greenhouse_entry_max_bytes(&json!({"max_response_mb": 2.5})),
            Some(2_621_440)
        );
        assert_eq!(
            greenhouse_entry_max_bytes(&json!({"max_response_mb": "2.5"})),
            None
        );

        let malformed = static_json_fetcher(HashMap::from([(
            "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true".to_owned(),
            Ok(json!({"error":"upstream changed shape"})),
        )]));
        assert!(
            fetch_feed(feed, &entry, malformed.as_ref())
                .await
                .unwrap_err()
                .contains("expected jobs[]")
        );
    }

    #[tokio::test]
    async fn ac_369_greenhouse_falls_back_after_oversized_content_response() {
        let content_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        let plain_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs";
        let offices_url = "https://boards-api.greenhouse.io/v1/boards/acme/offices";
        let fetcher = static_json_fetcher(HashMap::from([
            (
                content_url.to_owned(),
                Err("HTTP response exceeded maxBytes (10485760)".to_owned()),
            ),
            (
                plain_url.to_owned(),
                Ok(json!({"jobs":[{
                    "id":202,
                    "title":"Data Engineer",
                    "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/202",
                    "first_published":"2026-11-18T12:30:00Z",
                    "location":{"name":"Hybrid"}
                }]})),
            ),
            (
                offices_url.to_owned(),
                Ok(json!({"offices":[{
                    "name":"New York",
                    "departments":[{"jobs":[{"id":202}]}]
                }]})),
            ),
        ]));
        let entry = json!({
            "name":"Acme",
            "api":"https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=false"
        });
        let feed = Feed::parse("greenhouse").unwrap();
        let result = fetch_feed(feed, &entry, fetcher.as_ref()).await.unwrap();

        assert_eq!(
            fetcher.calls.lock().unwrap().as_slice(),
            [content_url, plain_url, offices_url]
        );
        assert_eq!(result.jobs.len(), 1);
        assert_eq!(result.jobs[0].title, "Data Engineer");
        assert_eq!(result.jobs[0].external_id.as_deref(), Some("202"));
        assert_eq!(result.jobs[0].location, "Hybrid · New York");
        assert_eq!(
            result.jobs[0]
                .locations
                .as_deref()
                .map(|locations| locations.iter().map(String::as_str).collect::<Vec<_>>()),
            Some(vec!["New York"])
        );
        assert_eq!(result.jobs[0].description, None);
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn ac_369_greenhouse_location_enrichment_only_runs_for_title_matches() {
        let content_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        let plain_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs";
        let detail_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs/302";
        let response = json!({"jobs":[
            {
                "id":302,
                "title":"Software Engineer",
                "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/302",
                "location":{"name":"Hybrid"}
            },
            {
                "id":303,
                "title":"Office Coordinator",
                "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/303",
                "location":{"name":"Remote"}
            }
        ]});
        let fetcher = static_json_fetcher(HashMap::from([
            (
                content_url.to_owned(),
                Err("HTTP response exceeded maxBytes (10485760)".to_owned()),
            ),
            (plain_url.to_owned(), Ok(response)),
            (
                detail_url.to_owned(),
                Ok(json!({"offices":[{"name":"Seattle"}]})),
            ),
        ]));
        let entry = json!({
            "name":"Acme",
            "api":"https://boards-api.greenhouse.io/v1/boards/acme/jobs"
        });
        let title_config = profile::parse_yaml("positive: [Engineer]\n").unwrap();
        let title_filter = parse_title_filter(Some(&title_config));
        let result = fetch_feed_with_title_filter(
            Feed::Greenhouse,
            &entry,
            fetcher.as_ref(),
            Some(&title_filter),
        )
        .await
        .unwrap();

        assert_eq!(
            fetcher.calls.lock().unwrap().as_slice(),
            [content_url, plain_url, detail_url]
        );
        assert_eq!(result.jobs[0].location, "Hybrid · Seattle");
        assert_eq!(result.jobs[1].location, "Remote");

        let no_match_fetcher = static_json_fetcher(HashMap::from([
            (
                content_url.to_owned(),
                Err("HTTP response exceeded maxBytes (10485760)".to_owned()),
            ),
            (
                plain_url.to_owned(),
                Ok(json!({"jobs":[{
                    "id":304,
                    "title":"Office Coordinator",
                    "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/304",
                    "location":{"name":"Remote"}
                }]})),
            ),
        ]));
        let no_match = fetch_feed_with_title_filter(
            Feed::Greenhouse,
            &entry,
            no_match_fetcher.as_ref(),
            Some(&title_filter),
        )
        .await
        .unwrap();
        assert_eq!(
            no_match_fetcher.calls.lock().unwrap().as_slice(),
            [content_url, plain_url]
        );
        assert_eq!(no_match.jobs[0].location, "Remote");
    }

    #[tokio::test]
    async fn ac_370_greenhouse_fetch_details_reads_only_title_matches_and_respects_detail_limit() {
        let content_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        let plain_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs";
        let detail_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs/401";
        let second_detail_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs/402";
        let fetcher = static_json_fetcher(HashMap::from([
            (
                content_url.to_owned(),
                Err("HTTP response exceeded maxBytes (10485760)".to_owned()),
            ),
            (
                plain_url.to_owned(),
                Ok(json!({"jobs":[
                    {
                        "id":401,
                        "title":"Software Engineer",
                        "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/401",
                        "location":{"name":"Seattle, WA"}
                    },
                    {
                        "id":402,
                        "title":"Data Engineer",
                        "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/402",
                        "location":{"name":"London"}
                    },
                    {
                        "id":404,
                        "title":"Backend Engineer",
                        "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/404",
                        "location":{"name":"Boston"}
                    },
                    {
                        "id":403,
                        "title":"Office Coordinator",
                        "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/403",
                        "location":{"name":"Berlin"}
                    }
                ]})),
            ),
            (
                detail_url.to_owned(),
                Ok(json!({"content":"&lt;p&gt;Ship reliable APIs.&lt;/p&gt;"})),
            ),
            (
                second_detail_url.to_owned(),
                Ok(json!({"content":"&lt;p&gt;Build data tools.&lt;/p&gt;"})),
            ),
        ]));
        let entry = json!({
            "name":"Acme",
            "api":"https://boards-api.greenhouse.io/v1/boards/acme/jobs",
            "greenhouse":{"fetchDetails":true,"detailLimit":2}
        });
        let title_config = profile::parse_yaml("positive: [Engineer]\n").unwrap();
        let title_filter = parse_title_filter(Some(&title_config));
        assert_eq!(greenhouse_detail_limit(&json!({})), 25);
        assert_eq!(
            greenhouse_detail_limit(&json!({"greenhouse":{"detailLimit":"2.9"}})),
            2
        );
        assert_eq!(
            greenhouse_detail_limit(&json!({"greenhouse":{"detailLimit":0}})),
            1
        );
        assert_eq!(
            greenhouse_detail_limit(&json!({"greenhouse":{"detailLimit":150}})),
            100
        );
        assert_eq!(
            greenhouse_detail_limit(&json!({"greenhouse":{"detailLimit":true}})),
            25
        );
        assert_eq!(
            greenhouse_detail_url(
                "https://boards-api.greenhouse.io/v1/boards/%62ig/jobs?content=false",
                "401"
            )
            .as_deref(),
            Some("https://boards-api.greenhouse.io/v1/boards/%62ig/jobs/401")
        );
        let result = fetch_feed_with_title_filter(
            Feed::Greenhouse,
            &entry,
            fetcher.as_ref(),
            Some(&title_filter),
        )
        .await
        .unwrap();

        assert_eq!(
            fetcher.calls.lock().unwrap().as_slice(),
            [content_url, plain_url, detail_url, second_detail_url]
        );
        assert_eq!(
            result.jobs[0].description.as_deref(),
            Some("Ship reliable APIs.")
        );
        assert_eq!(
            result.jobs[1].description.as_deref(),
            Some("Build data tools.")
        );
        assert_eq!(result.jobs[2].description, None);
        assert_eq!(result.jobs[3].description, None);
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn ac_370_greenhouse_detail_failures_keep_the_board_and_use_offices_fallback() {
        let content_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        let plain_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs";
        let detail_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs/404";
        let offices_url = "https://boards-api.greenhouse.io/v1/boards/acme/offices";
        let fetcher = static_json_fetcher(HashMap::from([
            (
                content_url.to_owned(),
                Err("HTTP response exceeded maxBytes (10485760)".to_owned()),
            ),
            (
                plain_url.to_owned(),
                Ok(json!({"jobs":[{
                    "id":404,
                    "title":"Software Engineer",
                    "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/404",
                    "location":{"name":"Remote"}
                }]})),
            ),
            (detail_url.to_owned(), Err("HTTP 404".to_owned())),
            (
                offices_url.to_owned(),
                Ok(json!({"offices":[{
                    "name":"Austin, TX",
                    "departments":[{"jobs":[{"id":404}]}]
                }]})),
            ),
        ]));
        let entry = json!({
            "name":"Acme",
            "api":"https://boards-api.greenhouse.io/v1/boards/acme/jobs",
            "greenhouse":{"fetchDetails":true}
        });
        let title_config = profile::parse_yaml("positive: [Engineer]\n").unwrap();
        let title_filter = parse_title_filter(Some(&title_config));
        let result = fetch_feed_with_title_filter(
            Feed::Greenhouse,
            &entry,
            fetcher.as_ref(),
            Some(&title_filter),
        )
        .await
        .unwrap();

        assert_eq!(
            fetcher.calls.lock().unwrap().as_slice(),
            [content_url, plain_url, detail_url, offices_url]
        );
        assert_eq!(result.jobs.len(), 1);
        assert_eq!(result.jobs[0].location, "Remote · Austin, TX");
        assert_eq!(result.jobs[0].description, None);
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn ac_370_greenhouse_inline_bodies_skip_detail_reads() {
        let content_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        let fetcher = static_json_fetcher(HashMap::from([(
            content_url.to_owned(),
            Ok(json!({"jobs":[{
                "id":405,
                "title":"Software Engineer",
                "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/405",
                "location":{"name":"Seattle, WA"},
                "content":"&lt;p&gt;Inline description.&lt;/p&gt;"
            }]})),
        )]));
        let entry = json!({
            "name":"Acme",
            "api":"https://boards-api.greenhouse.io/v1/boards/acme/jobs",
            "greenhouse":{"fetchDetails":true}
        });
        let title_config = profile::parse_yaml("positive: [Engineer]\n").unwrap();
        let title_filter = parse_title_filter(Some(&title_config));
        let result = fetch_feed_with_title_filter(
            Feed::Greenhouse,
            &entry,
            fetcher.as_ref(),
            Some(&title_filter),
        )
        .await
        .unwrap();

        assert_eq!(fetcher.calls.lock().unwrap().as_slice(), [content_url]);
        assert_eq!(
            result.jobs[0].description.as_deref(),
            Some("Inline description.")
        );
        assert!(!result.truncated);
    }

    #[tokio::test]
    async fn ac_370_greenhouse_details_require_boolean_opt_in_and_declared_title_gate() {
        let content_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs?content=true";
        let plain_url = "https://boards-api.greenhouse.io/v1/boards/acme/jobs";
        let response = json!({"jobs":[{
            "id":411,
            "title":"Software Engineer",
            "absolute_url":"https://job-boards.greenhouse.io/acme/jobs/411",
            "location":{"name":"Seattle, WA"}
        }]});
        let title_config = profile::parse_yaml("positive: [Engineer]\n").unwrap();
        let title_filter = parse_title_filter(Some(&title_config));

        let string_opt_in = json!({
            "name":"Acme",
            "api":"https://boards-api.greenhouse.io/v1/boards/acme/jobs",
            "greenhouse":{"fetchDetails":"true"}
        });
        let string_opt_in_fetcher = static_json_fetcher(HashMap::from([
            (
                content_url.to_owned(),
                Err("HTTP response exceeded maxBytes (10485760)".to_owned()),
            ),
            (plain_url.to_owned(), Ok(response.clone())),
        ]));
        fetch_feed_with_title_filter(
            Feed::Greenhouse,
            &string_opt_in,
            string_opt_in_fetcher.as_ref(),
            Some(&title_filter),
        )
        .await
        .unwrap();
        assert_eq!(
            string_opt_in_fetcher.calls.lock().unwrap().as_slice(),
            [content_url, plain_url]
        );

        let title_gate_absent = json!({
            "name":"Acme",
            "api":"https://boards-api.greenhouse.io/v1/boards/acme/jobs",
            "greenhouse":{"fetchDetails":true}
        });
        let no_title_gate_fetcher = static_json_fetcher(HashMap::from([
            (
                content_url.to_owned(),
                Err("HTTP response exceeded maxBytes (10485760)".to_owned()),
            ),
            (plain_url.to_owned(), Ok(response)),
        ]));
        fetch_feed_with_title_filter(
            Feed::Greenhouse,
            &title_gate_absent,
            no_title_gate_fetcher.as_ref(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            no_title_gate_fetcher.calls.lock().unwrap().as_slice(),
            [content_url, plain_url]
        );
    }

    #[test]
    fn ac_369_scheduled_portal_gate_accepts_greenhouse() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-greenhouse-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Acme\n    provider: greenhouse\n    careers_url: https://job-boards.greenhouse.io/acme\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_371_smartrecruiters_is_a_supported_configured_feed_and_scheduled() {
        assert_eq!(Feed::parse("smartrecruiters"), Some(Feed::SmartRecruiters));
        assert_eq!(
            entry_feed(
                &profile::parse_yaml(
                    "name: Acme\ncareers_url: https://careers.smartrecruiters.com/acme\n"
                )
                .unwrap()
            ),
            Some(Feed::SmartRecruiters)
        );
        assert_eq!(
            entry_feed(
                &profile::parse_yaml(
                    "name: Acme\napi: https://jobs.smartrecruiters.com/Pinned\ncareers_url: https://example.test/jobs\n"
                )
                .unwrap()
            ),
            Some(Feed::SmartRecruiters)
        );
        assert_eq!(
            smartrecruiters_resolve_slug(&json!({
                "name":"Acme",
                "api":"https://jobs.smartrecruiters.com/Pinned",
                "careers_url":"https://careers.smartrecruiters.com/Other"
            }))
            .as_deref(),
            Ok("Pinned")
        );

        for raw in [
            "http://careers.smartrecruiters.com/acme",
            "https://evil.example/careers.smartrecruiters.com/acme",
            "https://careers.smartrecruiters.com.evil.example/acme",
            "https://user@careers.smartrecruiters.com/acme",
            "https://careers.smartrecruiters.com:8443/acme",
            "https://careers.smartrecruiters.com/",
        ] {
            let config = profile::parse_yaml(&format!("name: Acme\ncareers_url: {raw}\n")).unwrap();
            assert_eq!(entry_feed(&config), None, "{raw}");
        }

        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-smartrecruiters-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Acme\n    provider: smartrecruiters\n    careers_url: https://careers.smartrecruiters.com/acme\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_373_bamboohr_is_a_supported_configured_feed_and_scheduled() {
        assert_eq!(Feed::parse("bamboohr"), Some(Feed::BambooHr));
        let by_careers_url =
            profile::parse_yaml("name: Acme\ncareers_url: https://acme.bamboohr.com/careers\n")
                .unwrap();
        assert_eq!(entry_feed(&by_careers_url), Some(Feed::BambooHr));
        let api_precedence = json!({
            "name":"Pinned",
            "api":"https://Pinned.bamboohr.com:8443/custom/path?x=1",
            "careers_url":"https://other.bamboohr.com/careers"
        });
        assert_eq!(
            bamboohr_resolve_origin(&api_precedence).as_deref(),
            Some("https://pinned.bamboohr.com")
        );
        assert_eq!(
            entry_feed(&profile::parse_yaml(
                "name: Pinned\napi: https://Pinned.bamboohr.com:8443/custom/path?x=1\ncareers_url: https://other.example/jobs\n"
            ).unwrap()),
            Some(Feed::BambooHr)
        );
        for raw in [
            "http://acme.bamboohr.com/careers",
            "https://user@acme.bamboohr.com/careers",
            "https://evil.example/acme.bamboohr.com/careers",
            "https://a.b.acme.bamboohr.com/careers",
            "https://bamboohr.com/careers",
        ] {
            assert_eq!(bamboohr_origin_from_url(raw), None, "{raw}");
        }

        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-bamboohr-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Acme\n    provider: bamboohr\n    careers_url: https://acme.bamboohr.com/careers\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn ac_373_bamboohr_normalizes_rows_and_skips_malformed_rows() {
        let list_url = "https://acme.bamboohr.com/careers/list";
        let fetcher = BambooHrFixtureFetcher {
            list: Ok(portals_verify::BambooHrListResponse::Json(json!({
                "meta":{"totalCount":5},
                "result":[
                    {"id":"15","jobOpeningName":" IT Security Engineer ","location":{"city":"Mayfair","state":"London, City of"}},
                    {"id":22,"jobOpeningName":"Remote Researcher","location":{"city":null,"state":null},"atsLocation":{"city":"London","state":"Ontario","country":"Canada"},"locationType":"1"},
                    {"id":"a/b","jobOpeningName":"Location Other","location":{"city":"Remote","state":null},"isRemote":true},
                    {"id":"7","jobOpeningName":"   "},
                    {"jobOpeningName":"No ID Role"},
                    {"id":"   ","jobOpeningName":"Blank ID Role"},
                    null
                ]
            }))),
            responses: HashMap::new(),
            calls: Mutex::new(Vec::new()),
        };
        let entry = json!({
            "name":"Acme",
            "api":"https://acme.bamboohr.com/careers",
            "timeout_ms":2500,
            "max_response_mb":1
        });
        let found = fetch_feed(Feed::BambooHr, &entry, &fetcher).await.unwrap();
        assert_eq!(fetcher.calls.lock().unwrap().as_slice(), [list_url]);
        assert_eq!(found.jobs.len(), 3);
        assert_eq!(found.jobs[0].title, "IT Security Engineer");
        assert_eq!(found.jobs[0].url, "https://acme.bamboohr.com/careers/15");
        assert_eq!(found.jobs[0].location, "Mayfair, London, City of");
        assert_eq!(
            found.jobs[0].listing_identity,
            Some(json!({"ats_provider":"bamboohr","board_slug":"acme","posting_id":"15"}))
        );
        assert_eq!(found.jobs[1].location, "London, Ontario, Canada, Remote");
        assert_eq!(
            found.jobs[1].listing_identity.as_ref().unwrap()["posting_id"],
            "22"
        );
        assert_eq!(found.jobs[2].url, "https://acme.bamboohr.com/careers/a%2Fb");
        assert_eq!(found.jobs[2].location, "Remote");
        assert!(found.jobs[2].listing_identity.is_none());
        assert!(!found.truncated);
    }

    #[tokio::test]
    async fn ac_373_bamboohr_rejects_bad_envelopes_and_handles_redirect_signals() {
        let list_url = "https://acme.bamboohr.com/careers/list";
        let embed_url = "https://acme.bamboohr.com/jobs/embed2.php?version=1.0.0&format=json";
        let malformed = BambooHrFixtureFetcher {
            list: Ok(portals_verify::BambooHrListResponse::Json(
                json!({"jobs":[]}),
            )),
            responses: HashMap::new(),
            calls: Mutex::new(Vec::new()),
        };
        let entry = json!({"name":"Acme","careers_url":"https://acme.bamboohr.com"});
        let error = fetch_feed(Feed::BambooHr, &entry, &malformed)
            .await
            .unwrap_err();
        assert!(error.contains("expected result[], got: [jobs]"));

        let marketing = BambooHrFixtureFetcher {
            list: Ok(portals_verify::BambooHrListResponse::Redirect {
                status: 302,
                location: Some("https://www.bamboohr.com/".to_owned()),
            }),
            responses: HashMap::from([(
                embed_url.to_owned(),
                Ok(json!({"success":true,"departments":[]})),
            )]),
            calls: Mutex::new(Vec::new()),
        };
        let error = fetch_feed(Feed::BambooHr, &entry, &marketing)
            .await
            .unwrap_err();
        assert!(error.contains("302 -> https://www.bamboohr.com/"));
        assert!(error.contains("no such tenant"));
        assert_eq!(marketing.calls.lock().unwrap().as_slice(), [list_url]);

        let empty = BambooHrFixtureFetcher {
            list: Ok(portals_verify::BambooHrListResponse::Redirect {
                status: 302,
                location: Some("/settings/account/suspended".to_owned()),
            }),
            responses: HashMap::from([(
                embed_url.to_owned(),
                Ok(json!({"success":true,"departments":[]})),
            )]),
            calls: Mutex::new(Vec::new()),
        };
        let result = fetch_feed(Feed::BambooHr, &entry, &empty).await.unwrap();
        assert!(result.jobs.is_empty());
        assert_eq!(
            empty.calls.lock().unwrap().as_slice(),
            [list_url, embed_url]
        );

        let populated = BambooHrFixtureFetcher {
            list: Ok(portals_verify::BambooHrListResponse::Redirect {
                status: 302,
                location: Some("/settings/account/suspended".to_owned()),
            }),
            responses: HashMap::from([(
                embed_url.to_owned(),
                Ok(json!({"success":true,"departments":[{"id":1,"positions":[{"id":9}]}]})),
            )]),
            calls: Mutex::new(Vec::new()),
        };
        let error = fetch_feed(Feed::BambooHr, &entry, &populated)
            .await
            .unwrap_err();
        assert!(error.contains("no usable public postings"));
    }

    #[tokio::test]
    async fn ac_371_smartrecruiters_paginates_and_normalizes_jobs() {
        let list_url = "https://api.smartrecruiters.com/v1/companies/Acme/postings?limit=100&offset=0&status=PUBLIC";
        let second_url = "https://api.smartrecruiters.com/v1/companies/Acme/postings?limit=100&offset=100&status=PUBLIC";
        let mut first_page = vec![
            json!({
                "id":"a/b",
                "name":" Hybrid / QA Engineer ",
                "ref":"https://api.smartrecruiters.com/v1/companies/Acme/postings/a%2Fb",
                "refNumber":" REF 7 ",
                "language":{"code":" en "},
                "releasedDate":"2026-10-29T10:00:00.000Z",
                "location":{"fullLocation":"Chennai, , India","remote":false,"hybrid":true},
                "department":{"label":" Platform\n API "},
                "typeOfEmployment":{"label":"Full-time"},
                "experienceLevel":{"id":"internship"}
            }),
            json!({"id":"fallback /1","name":"Software Engineer","ref":"https://user:pw@api.smartrecruiters.com/v1/companies/Acme/postings/ignored","location":{"city":"Lisbon","region":" ","country":"Portugal","remote":true,"hybrid":false},"typeOfEmployment":{"label":"Part-Time"}}),
            json!({"id":"bad-title","name":"   "}),
        ];
        while first_page.len() < SMARTRECRUITERS_PAGE_SIZE {
            let index = first_page.len();
            first_page.push(json!({"id":format!("first-{index}"),"name":format!("Role {index}")}));
        }
        let fetcher = static_json_fetcher(HashMap::from([
            (
                list_url.to_owned(),
                Ok(json!({"totalFound":102,"content":first_page})),
            ),
            (
                second_url.to_owned(),
                Ok(json!({"totalFound":102,"content":[
                    {"id":"last","name":"Final Role"},
                    {"id":"bad-name","name":42}
                ]})),
            ),
        ]));
        let entry = json!({
            "name":"Acme",
            "careers_url":"https://careers.smartrecruiters.com/Acme"
        });
        let result = fetch_feed(Feed::SmartRecruiters, &entry, fetcher.as_ref())
            .await
            .unwrap();

        assert_eq!(
            fetcher.calls.lock().unwrap().as_slice(),
            [list_url, second_url]
        );
        assert_eq!(result.jobs.len(), 100);
        assert!(!result.truncated);
        let hybrid = &result.jobs[0];
        assert_eq!(hybrid.title, "Hybrid / QA Engineer");
        assert_eq!(
            hybrid.url,
            "https://jobs.smartrecruiters.com/Acme/a%2Fb-hybrid-qa-engineer"
        );
        assert_eq!(hybrid.location, "Chennai, India, Hybrid");
        assert_eq!(hybrid.workplace_type.as_deref(), Some("hybrid"));
        assert_eq!(hybrid.employment_type, Some("internship"));
        assert_eq!(hybrid.department.as_deref(), Some("Platform API"));
        assert_eq!(hybrid.requisition_id.as_deref(), Some("REF 7"));
        assert_eq!(hybrid.language.as_deref(), Some("en"));
        assert_eq!(
            hybrid.posted_at,
            Some(parse_epoch_ms_local("2026-10-29T10:00:00.000Z").unwrap())
        );
        assert_eq!(
            hybrid.listing_identity,
            Some(json!({"ats_provider":"smartrecruiters","board_slug":"Acme","posting_id":"a/b"}))
        );
        let fallback = &result.jobs[1];
        assert_eq!(
            fallback.url,
            "https://jobs.smartrecruiters.com/Acme/fallback%20%2F1-software-engineer"
        );
        assert_eq!(fallback.location, "Lisbon, Portugal, Remote");
        assert_eq!(fallback.workplace_type.as_deref(), Some("remote"));
        assert_eq!(fallback.employment_type, Some("part_time"));
        assert!(
            serde_json::to_value(hybrid)
                .unwrap()
                .get("externalId")
                .is_none()
        );
    }

    #[tokio::test]
    async fn ac_371_smartrecruiters_reports_page_cap_metadata() {
        let first = "https://api.smartrecruiters.com/v1/companies/acme/postings?limit=100&offset=0&status=PUBLIC";
        let second = "https://api.smartrecruiters.com/v1/companies/acme/postings?limit=100&offset=100&status=PUBLIC";
        let rows = |start: usize| {
            (start..start + SMARTRECRUITERS_PAGE_SIZE)
                .map(|index| json!({"id":format!("id-{index}"),"name":format!("Role {index}")}))
                .collect::<Vec<_>>()
        };
        let fetcher = static_json_fetcher(HashMap::from([
            (
                first.to_owned(),
                Ok(json!({"totalFound":250,"content":rows(0)})),
            ),
            (
                second.to_owned(),
                Ok(json!({"totalFound":250,"content":rows(100)})),
            ),
        ]));
        let entry = json!({
            "name":"Acme",
            "careers_url":"https://careers.smartrecruiters.com/acme",
            "max_pages":2
        });
        let result = fetch_feed(Feed::SmartRecruiters, &entry, fetcher.as_ref())
            .await
            .unwrap();

        assert_eq!(fetcher.calls.lock().unwrap().as_slice(), [first, second]);
        assert_eq!(result.jobs.len(), 200);
        assert!(result.truncated);
        let partial = result
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.partial.as_ref())
            .unwrap();
        assert_eq!(partial.reason, "page-cap");
        assert_eq!(partial.fetched, 200);
        assert_eq!(partial.total, Some(250));
        assert_eq!(smartrecruiters_max_pages(None), 50);
        assert_eq!(smartrecruiters_max_pages(Some(&json!(80))), 80);
        assert_eq!(smartrecruiters_max_pages(Some(&json!(301))), 300);
        assert_eq!(smartrecruiters_max_pages(Some(&json!(2.5))), 50);
        assert_eq!(smartrecruiters_max_pages(Some(&json!("80"))), 50);
    }

    #[tokio::test]
    async fn ac_371_smartrecruiters_detail_reads_are_opt_in_bounded_and_fail_open() {
        let list_url = "https://api.smartrecruiters.com/v1/companies/acme/postings?limit=100&offset=0&status=PUBLIC";
        let first_detail = "https://api.smartrecruiters.com/v1/companies/acme/postings/part%2F1";
        let second_detail = "https://api.smartrecruiters.com/v1/companies/acme/postings/failure";
        let fetcher = static_json_fetcher(HashMap::from([
            (
                list_url.to_owned(),
                Ok(json!({"content":[
                    {"id":"part/1","name":"Role One"},
                    {"id":"failure","name":"Role Two"},
                    {"id":"omitted","name":"Role Three"}
                ]})),
            ),
            (
                first_detail.to_owned(),
                Ok(json!({"jobAd":{"sections":{
                    "companyDescription":{"text":"<p>Company context</p>"},
                    "jobDescription":{"text":"<div>Role &amp; work</div>"},
                    "qualifications":{"text":"<p>Qualifications</p>"},
                    "additionalInformation":{"text":"<p>More details</p>"}
                }}})),
            ),
            (second_detail.to_owned(), Err("HTTP 500".to_owned())),
        ]));
        let entry = json!({
            "name":"Acme",
            "careers_url":"https://careers.smartrecruiters.com/acme",
            "smartrecruiters":{"fetchDetails":true,"detailLimit":"2.9"}
        });
        assert_eq!(smartrecruiters_detail_limit(&json!({})), 25);
        assert_eq!(
            smartrecruiters_detail_limit(&json!({"smartrecruiters":{"detailLimit":0}})),
            1
        );
        assert_eq!(
            smartrecruiters_detail_limit(&json!({"smartrecruiters":{"detailLimit":150}})),
            100
        );
        assert_eq!(
            smartrecruiters_detail_limit(&json!({"smartrecruiters":{"detailLimit":true}})),
            25
        );
        let result = fetch_feed(Feed::SmartRecruiters, &entry, fetcher.as_ref())
            .await
            .unwrap();
        let mut calls = fetcher.calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![list_url, first_detail, second_detail];
        expected.sort();
        assert_eq!(calls, expected);
        assert_eq!(result.jobs.len(), 3);
        assert_eq!(
            result.jobs[0].description.as_deref(),
            Some("Company context Role & work Qualifications More details")
        );
        assert_eq!(result.jobs[1].description, None);
        assert_eq!(result.jobs[2].description, None);

        let string_opt_in = json!({
            "name":"Acme",
            "careers_url":"https://careers.smartrecruiters.com/acme",
            "smartrecruiters":{"fetchDetails":"true"}
        });
        let no_details = static_json_fetcher(HashMap::from([(
            list_url.to_owned(),
            Ok(json!({"content":[{"id":"one","name":"Role"}]})),
        )]));
        fetch_feed(Feed::SmartRecruiters, &string_opt_in, no_details.as_ref())
            .await
            .unwrap();
        assert_eq!(no_details.calls.lock().unwrap().as_slice(), [list_url]);
    }

    #[tokio::test]
    async fn ac_371_smartrecruiters_detail_reads_run_at_most_five_concurrently() {
        let fetcher = SmartRecruitersDetailConcurrencyFetcher {
            active: AtomicUsize::new(0),
            maximum: AtomicUsize::new(0),
        };
        let entry = json!({
            "name":"Acme",
            "careers_url":"https://careers.smartrecruiters.com/acme",
            "smartrecruiters":{"fetchDetails":true,"detailLimit":12}
        });
        let result = fetch_feed(Feed::SmartRecruiters, &entry, &fetcher)
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 12);
        assert_eq!(fetcher.maximum.load(Ordering::Relaxed), 5);
    }

    #[tokio::test]
    async fn ac_371_smartrecruiters_rejects_bad_envelopes_and_skips_malformed_rows() {
        let url = "https://api.smartrecruiters.com/v1/companies/acme/postings?limit=100&offset=0&status=PUBLIC";
        let bad_fetcher = static_json_fetcher(HashMap::from([(
            url.to_owned(),
            Ok(json!({"error":"rate limited"})),
        )]));
        let entry = json!({
            "name":"Acme",
            "careers_url":"https://careers.smartrecruiters.com/acme"
        });
        let error = fetch_feed(Feed::SmartRecruiters, &entry, bad_fetcher.as_ref())
            .await
            .unwrap_err();
        assert!(error.starts_with("smartrecruiters: unexpected response for Acme"));
        assert!(error.contains("[error]"));

        let malformed_fetcher = static_json_fetcher(HashMap::from([(
            url.to_owned(),
            Ok(json!({"content":[
                null,
                {"id":"no-title","name":"  "},
                {"id":"bad-ref","name":"Fallback","ref":"https://user:pass@api.smartrecruiters.com/v1/companies/acme/postings/1"},
                {"id":"good","name":"Good Role"},
                {"name":"Orphan","ref":"https://evil.example/v1/companies/acme/postings/2"}
            ]})),
        )]));
        let result = fetch_feed(Feed::SmartRecruiters, &entry, malformed_fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 2);
        assert_eq!(
            result.jobs[0].url,
            "https://jobs.smartrecruiters.com/acme/bad-ref-fallback"
        );
        assert_eq!(
            result.jobs[1].url,
            "https://jobs.smartrecruiters.com/acme/good-good-role"
        );
        assert!(result.jobs.iter().all(|job| job.listing_identity.is_some()));
    }

    #[tokio::test]
    async fn ac_375_lever_config_detection_and_url_boundaries() {
        let feed = Feed::parse("lever").unwrap();
        assert_eq!(feed.id(), "lever");

        for (source, expected) in [
            (
                "name: EU\ncareers_url: https://jobs.eu.lever.co/euco/role\n",
                Some("lever"),
            ),
            (
                "name: Pinned\napi: https://api.eu.lever.co/v0/postings/euco\ncareers_url: https://jobs.lever.co/other\n",
                Some("lever"),
            ),
            (
                "name: Default port\napi: https://api.lever.co:443/v0/postings/acme\n",
                Some("lever"),
            ),
            (
                "name: Empty API\napi: ''\ncareers_url: https://jobs.lever.co/acme\n",
                Some("lever"),
            ),
            (
                "name: Spoof\ncareers_url: https://jobs.lever.co.evil.example/acme\n",
                None,
            ),
            ("name: No slug\ncareers_url: https://jobs.lever.co/\n", None),
            (
                "name: Bad API\napi: http://api.lever.co/v0/postings/acme\ncareers_url: https://jobs.lever.co/acme\n",
                None,
            ),
            (
                "name: Bad API\napi: https://user:pass@api.lever.co/v0/postings/acme\n",
                None,
            ),
            (
                "name: Bad API\napi: https://api.lever.co:8443/v0/postings/acme\n",
                None,
            ),
            (
                "name: Bad API\napi: https://api.lever.co.evil.example/v0/postings/acme\n",
                None,
            ),
        ] {
            let entry: YamlValue = serde_yaml_ng::from_str(source).unwrap();
            assert_eq!(entry_feed(&entry).map(Feed::id), expected, "{source}");
        }

        let pinned = "https://api.eu.lever.co/v0/postings/pinned";
        let fetcher = lever_test_fetcher([(pinned.to_owned(), Ok(json!([])))]);
        let entry = json!({
            "name":"Pinned",
            "provider":"lever",
            "api":pinned,
            "careers_url":"https://jobs.lever.co/other"
        });
        fetch_feed(feed, &entry, fetcher.as_ref()).await.unwrap();
        assert_eq!(
            fetcher
                .calls
                .lock()
                .unwrap()
                .iter()
                .map(|call| call.url.as_str())
                .collect::<Vec<_>>(),
            [pinned]
        );

        let derived = "https://api.eu.lever.co/v0/postings/euco";
        let derived_fetcher = lever_test_fetcher([(derived.to_owned(), Ok(json!([])))]);
        let eu_entry = json!({
            "name":"EU",
            "careers_url":"https://jobs.eu.lever.co/euco/senior-engineer"
        });
        assert_eq!(
            entry_feed(
                &serde_yaml_ng::from_str::<YamlValue>(
                    "name: EU\ncareers_url: https://jobs.eu.lever.co/euco/senior-engineer\n"
                )
                .unwrap()
            )
            .map(Feed::id),
            Some("lever")
        );
        fetch_feed(feed, &eu_entry, derived_fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(derived_fetcher.calls.lock().unwrap()[0].url, derived);

        let invalid = json!({
            "name":"Unsafe",
            "provider":"lever",
            "api":"https://api.lever.co.evil.example/v0/postings/acme",
            "careers_url":"https://jobs.lever.co/acme"
        });
        let unused_fetcher = lever_test_fetcher(std::iter::empty());
        assert!(
            fetch_feed(feed, &invalid, unused_fetcher.as_ref())
                .await
                .unwrap_err()
                .contains("must use HTTPS")
        );
        assert!(unused_fetcher.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ac_375_lever_normalizes_posting_fields() {
        let api = "https://api.lever.co/v0/postings/acme";
        let fetcher = lever_test_fetcher([(
            api.to_owned(),
            Ok(json!([
                {
                    "id":"posting-1",
                    "text":"Senior Engineer",
                    "hostedUrl":"https://jobs.lever.co/acme/posting-1",
                    "createdAt":1740000000000_i64,
                    "country":" US ",
                    "workplaceType":" Remote ",
                    "categories":{
                        "location":" Austin ",
                        "allLocations":["austin","Berlin"],
                        "commitment":"Fixed-Term",
                        "department":" Platform\n API ",
                        "team":" Core  Systems "
                    },
                    "descriptionPlain":"Intro.",
                    "lists":[{"text":"Requirements","content":"<p>Rust</p>"}],
                    "additional":"<p>Closing &amp; details.</p>",
                    "salaryRange":{
                        "currency":"usd",
                        "interval":"per-hour-wage",
                        "min":50,
                        "max":60
                    }
                },
                {
                    "id":42,
                    "text":"Remote Analyst",
                    "hostedUrl":"https://jobs.lever.co/acme/posting-2",
                    "createdAt":"1740000000000",
                    "categories":{"location":"Remotely in Europe","commitment":"Permanent"},
                    "workplaceType":"remote",
                    "descriptionPlain":"",
                    "description":"<p>HTML intro</p>",
                    "additional":"<p>HTML closing</p>",
                    "salaryRange":{"currency":"USD","interval":"constructor","min":100000,"max":120000}
                },
                {
                    "id":" padded ",
                    "text":"Padded identity",
                    "hostedUrl":"https://jobs.lever.co/acme/posting-3"
                }
            ])),
        )]);
        let entry = json!({
            "name":"Acme",
            "provider":"lever",
            "api":api,
            "timeout_ms":2500,
            "max_response_mb":1.0
        });
        let result = fetch_feed(Feed::parse("lever").unwrap(), &entry, fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 3);
        assert!(!result.truncated);
        let first = &result.jobs[0];
        assert_eq!(first.title, "Senior Engineer");
        assert_eq!(first.company, "Acme");
        assert_eq!(first.location, "Austin; Berlin; Remote");
        assert_eq!(
            first
                .locations
                .as_deref()
                .unwrap()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["Austin", "Berlin"]
        );
        assert_eq!(first.country.as_deref(), Some("US"));
        assert_eq!(first.posted_at, Some(1_740_000_000_000));
        assert_eq!(first.external_id.as_deref(), Some("posting-1"));
        assert_eq!(
            first.listing_identity,
            Some(json!({
                "ats_provider":"lever",
                "board_slug":"acme",
                "posting_id":"posting-1"
            }))
        );
        assert_eq!(
            first.description.as_deref(),
            Some("Intro.\n\nRequirements\nRust\n\nClosing & details.")
        );
        assert_eq!(first.workplace_type.as_deref(), Some("remote"));
        assert_eq!(first.employment_type, Some("temporary"));
        assert_eq!(first.department.as_deref(), Some("Platform API"));
        assert_eq!(first.team.as_deref(), Some("Core Systems"));
        let salary = first.salary.as_ref().unwrap();
        assert_eq!((salary.min, salary.max), (104_000.0, 124_800.0));
        assert_eq!(salary.currency.as_deref(), Some("USD"));
        assert_eq!(salary.period, Some("year"));

        let second = &result.jobs[1];
        assert_eq!(second.external_id.as_deref(), Some("42"));
        assert!(second.listing_identity.is_none());
        assert_eq!(second.posted_at, None);
        assert_eq!(second.location, "Remotely in Europe; Remote");
        assert_eq!(
            second
                .locations
                .as_deref()
                .unwrap()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["Remotely in Europe"]
        );
        assert_eq!(
            second.description.as_deref(),
            Some("HTML intro\n\nHTML closing")
        );
        assert_eq!(second.employment_type, None);
        assert_eq!(second.salary, None);
        assert_eq!(result.jobs[2].external_id.as_deref(), Some("padded"));
        assert!(result.jobs[2].listing_identity.is_none());

        let calls = fetcher.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].timeout, Duration::from_millis(2500));
        assert_eq!(calls[0].max_bytes, 1024 * 1024);
        assert!(!calls[0].retry_transient);
    }

    #[test]
    fn ac_375_lever_salary_annualization_matches_provider_rules() {
        let cases = [
            (
                json!({"interval":"per-year-salary","min":80000,"max":165000,"currency":"USD"}),
                Some((80_000.0, 165_000.0, "USD")),
            ),
            (
                json!({"interval":"per-hour-wage","min":47,"max":47,"currency":"USD"}),
                Some((97_760.0, 97_760.0, "USD")),
            ),
            (
                json!({"interval":"per-day-wage","min":500,"max":750,"currency":"EUR"}),
                Some((130_000.0, 195_000.0, "EUR")),
            ),
            (
                json!({"interval":"per-week-wage","min":1000,"currency":"GBP"}),
                Some((52_000.0, 52_000.0, "GBP")),
            ),
            (
                json!({"interval":"per-month-salary","min":5000,"max":6000,"currency":"usd"}),
                Some((60_000.0, 72_000.0, "USD")),
            ),
            (
                json!({"interval":"per-year-salary","max":90000,"currency":"USD"}),
                Some((90_000.0, 90_000.0, "USD")),
            ),
            (
                json!({"interval":"per-year-salary","min":200000,"max":150000,"currency":"USD"}),
                Some((150_000.0, 200_000.0, "USD")),
            ),
            (
                json!({"interval":"per-year-salary","min":0,"max":0,"currency":"USD"}),
                None,
            ),
            (
                json!({"interval":"per-week-salary","min":1000,"max":2000,"currency":"USD"}),
                None,
            ),
            (
                json!({"interval":"toString","min":100000,"max":120000,"currency":"USD"}),
                None,
            ),
            (
                json!({"interval":"per-year-salary","min":"100000","max":null,"currency":"USD"}),
                None,
            ),
        ];
        for (range, expected) in cases {
            let actual = lever_salary(Some(&range))
                .map(|salary| (salary.min, salary.max, salary.currency.unwrap_or_default()));
            assert_eq!(
                actual,
                expected.map(|(min, max, currency)| (min, max, currency.to_owned())),
                "{range}"
            );
        }
    }

    #[tokio::test]
    async fn ac_375_lever_uses_bounded_page_fallback_and_partial_status() {
        let api = "https://api.lever.co/v0/postings/acme?region=all&limit=1&skip=99";
        let full = api.to_owned();
        let page100 = "https://api.lever.co/v0/postings/acme?region=all&limit=100&skip=0";
        let page50 = "https://api.lever.co/v0/postings/acme?region=all&limit=50&skip=0";
        let page25 = "https://api.lever.co/v0/postings/acme?region=all&limit=25&skip=0";
        let fetcher = lever_test_fetcher([
            (full, Err(LeverJsonFetchError::TooLarge)),
            (page100.to_owned(), Err(LeverJsonFetchError::TooLarge)),
            (page50.to_owned(), Err(LeverJsonFetchError::TooLarge)),
            (
                page25.to_owned(),
                Ok(json!([
                    {"id":"one","text":"One","hostedUrl":"https://jobs.lever.co/acme/one"},
                    {"id":"two","text":"Two","hostedUrl":"https://jobs.lever.co/acme/two"}
                ])),
            ),
        ]);
        let entry = json!({
            "name":"Acme",
            "provider":"lever",
            "api":api,
            "timeout_ms":2500,
            "max_response_mb":1.0
        });
        let result = fetch_feed(Feed::parse("lever").unwrap(), &entry, fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 2);
        assert!(!result.truncated);
        assert!(result.metadata.is_none());
        let calls = fetcher.calls.lock().unwrap().clone();
        assert_eq!(
            calls
                .iter()
                .map(|call| call.url.as_str())
                .collect::<Vec<_>>(),
            [api, page100, page50, page25]
        );
        assert_eq!(calls[0].timeout, Duration::from_millis(2500));
        assert_eq!(calls[0].max_bytes, 1024 * 1024);
        assert!(!calls[0].retry_transient);
        assert!(calls[1..].iter().all(|call| {
            call.timeout == Duration::from_millis(2500)
                && call.max_bytes == 1024 * 1024
                && call.retry_transient
        }));

        let later_api = "https://api.lever.co/v0/postings/later";
        let first_page_url = "https://api.lever.co/v0/postings/later?limit=100&skip=0";
        let second_page_url = "https://api.lever.co/v0/postings/later?limit=100&skip=100";
        let rows = (0..100)
            .map(|index| {
                json!({
                    "id":format!("id-{index}"),
                    "text":format!("Role {index}"),
                    "hostedUrl":format!("https://jobs.lever.co/later/{index}")
                })
            })
            .collect::<Vec<_>>();
        let later_fetcher = lever_test_fetcher([
            (later_api.to_owned(), Err(LeverJsonFetchError::TooLarge)),
            (first_page_url.to_owned(), Ok(json!(rows))),
            (
                second_page_url.to_owned(),
                Err(LeverJsonFetchError::Request("HTTP 503".to_owned())),
            ),
        ]);
        let later_entry = json!({"name":"Later","provider":"lever","api":later_api});
        let partial = fetch_feed(
            Feed::parse("lever").unwrap(),
            &later_entry,
            later_fetcher.as_ref(),
        )
        .await
        .unwrap();
        assert_eq!(partial.jobs.len(), 100);
        assert!(partial.truncated);
        let metadata = partial.metadata.unwrap().partial.unwrap();
        assert_eq!(metadata.reason, "fetch-error");
        assert_eq!(metadata.fetched, 100);
        assert_eq!(metadata.total, None);

        let cap_api = "https://api.lever.co/v0/postings/capped";
        let cap_rows = |start: usize| {
            (start..start + LEVER_PAGE_SIZE)
                .map(|index| json!({"id":format!("cap-{index}"),"body":"x".repeat(80)}))
                .collect::<Vec<_>>()
        };
        let capped_fetcher = lever_test_fetcher([
            (
                format!("{cap_api}?limit=100&skip=0"),
                Ok(json!(cap_rows(0))),
            ),
            (
                format!("{cap_api}?limit=100&skip=100"),
                Ok(json!(cap_rows(100))),
            ),
        ]);
        let (capped, reason) = read_lever_pages_with_limits(
            cap_api,
            "Capped",
            LEVER_TIMEOUT,
            1024 * 1024,
            capped_fetcher.as_ref(),
            LeverPageLimits {
                max_postings: 300,
                max_requests: LEVER_MAX_REQUESTS,
                max_total_bytes: 15_000,
                page_delay: Duration::ZERO,
            },
        )
        .await
        .unwrap();
        assert_eq!(capped.len(), 100);
        assert_eq!(reason, Some("cap"));
        let capped_result = lever_feed_result(capped, "Capped", cap_api, reason);
        assert!(capped_result.truncated);
        let capped_metadata = capped_result.metadata.unwrap().partial.unwrap();
        assert_eq!(capped_metadata.reason, "cap");
        assert_eq!(capped_metadata.fetched, 100);
        assert_eq!(LEVER_MAX_PAGES, 30);
        assert_eq!(LEVER_MAX_POSTINGS, 3_000);

        let ceiling_api = "https://api.lever.co/v0/postings/ceiling";
        let ceiling_page = format!("{ceiling_api}?limit=2&skip=0");
        let ceiling_fetcher =
            lever_test_fetcher([(ceiling_page, Ok(json!([{"id":"one"},{"id":"two"}])))]);
        let (ceiling, reason) = read_lever_pages_with_limits(
            ceiling_api,
            "Ceiling",
            LEVER_TIMEOUT,
            1024,
            ceiling_fetcher.as_ref(),
            LeverPageLimits {
                max_postings: 2,
                max_requests: 4,
                max_total_bytes: 1024 * 1024,
                page_delay: Duration::ZERO,
            },
        )
        .await
        .unwrap();
        assert_eq!(ceiling.len(), 2);
        assert_eq!(reason, Some("cap"));

        let default_api = "https://api.lever.co/v0/postings/defaults";
        let default_page = format!("{default_api}?limit=100&skip=0");
        let default_fetcher = lever_test_fetcher([
            (default_api.to_owned(), Err(LeverJsonFetchError::TooLarge)),
            (default_page, Ok(json!([]))),
        ]);
        let default_entry = json!({"name":"Defaults","provider":"lever","api":default_api});
        fetch_feed(
            Feed::parse("lever").unwrap(),
            &default_entry,
            default_fetcher.as_ref(),
        )
        .await
        .unwrap();
        let default_calls = default_fetcher.calls.lock().unwrap();
        assert_eq!(default_calls[0].timeout, Duration::from_secs(30));
        assert_eq!(default_calls[0].max_bytes, 10 * 1024 * 1024);
        assert_eq!(default_calls[1].timeout, Duration::from_secs(30));
        assert_eq!(default_calls[1].max_bytes, 4 * 1024 * 1024);
        assert!(!default_calls[0].retry_transient);
        assert!(default_calls[1].retry_transient);
    }

    #[tokio::test]
    async fn ac_375_lever_refuses_malformed_pages_and_initial_failures() {
        let api = "https://api.lever.co/v0/postings/acme";
        let empty_fetcher = lever_test_fetcher([(api.to_owned(), Ok(json!([])))]);
        let entry = json!({"name":"Acme","provider":"lever","api":api});
        let empty = fetch_feed(
            Feed::parse("lever").unwrap(),
            &entry,
            empty_fetcher.as_ref(),
        )
        .await
        .unwrap();
        assert!(empty.jobs.is_empty());
        assert!(!empty.truncated);

        let malformed = lever_test_fetcher([(api.to_owned(), Ok(json!({"jobs":[]})))]);
        let error = fetch_feed(Feed::parse("lever").unwrap(), &entry, malformed.as_ref())
            .await
            .unwrap_err();
        assert!(error.starts_with("lever: unexpected response for Acme"));
        assert_eq!(malformed.calls.lock().unwrap().len(), 1);

        let failed = lever_test_fetcher([(
            api.to_owned(),
            Err(LeverJsonFetchError::Request("HTTP 503".to_owned())),
        )]);
        assert_eq!(
            fetch_feed(Feed::parse("lever").unwrap(), &entry, failed.as_ref())
                .await
                .unwrap_err(),
            "HTTP 503"
        );
        assert_eq!(failed.calls.lock().unwrap().len(), 1);

        let bad_page = format!("{api}?limit=100&skip=0");
        let malformed_page = lever_test_fetcher([
            (api.to_owned(), Err(LeverJsonFetchError::TooLarge)),
            (bad_page.clone(), Ok(json!({"jobs":[]}))),
        ]);
        let error = fetch_feed(
            Feed::parse("lever").unwrap(),
            &entry,
            malformed_page.as_ref(),
        )
        .await
        .unwrap_err();
        assert!(error.contains("returned a non-array page (object)"));

        let too_many = (0..101).map(|id| json!({"id":id})).collect::<Vec<_>>();
        let invalid_page = lever_test_fetcher([
            (api.to_owned(), Err(LeverJsonFetchError::TooLarge)),
            (bad_page, Ok(json!(too_many))),
        ]);
        let error = fetch_feed(Feed::parse("lever").unwrap(), &entry, invalid_page.as_ref())
            .await
            .unwrap_err();
        assert!(error.contains("returned 101 postings for limit=100"));
    }

    #[tokio::test]
    async fn ac_376_ashby_is_a_supported_configured_feed_and_scheduled() {
        assert_eq!(Feed::parse("ashby"), Some(Feed::Ashby));
        assert_eq!(Feed::parse("ashby").map(Feed::id), Some("ashby"));

        for (source, expected) in [
            ("name: Acme\nprovider: ashby\n", Some("ashby")),
            (
                "name: Pinned\napi: https://api.ashbyhq.com/posting-api/job-board/pinned\ncareers_url: https://example.test/jobs\n",
                Some("ashby"),
            ),
            (
                "name: Acme\ncareers_url: https://jobs.ashbyhq.com/acme/role\n",
                Some("ashby"),
            ),
            (
                "name: Acme\ncareers_url: http://jobs.ashbyhq.com/acme\n",
                Some("ashby"),
            ),
            (
                "name: Embed\ncareers_url: https://example.test/careers\nashby:\n  embed: true\n  board: pinned\n",
                Some("ashby"),
            ),
            (
                "name: Spoof\ncareers_url: https://jobs.ashbyhq.com.evil.example/acme\n",
                None,
            ),
            (
                "name: Mention\ncareers_url: https://example.test/jobs.ashbyhq.com/acme\n",
                None,
            ),
            (
                "name: Bad API\napi: https://user:pass@api.ashbyhq.com/posting-api/job-board/acme\ncareers_url: https://jobs.ashbyhq.com/acme\n",
                None,
            ),
            (
                "name: Bad API\napi: https://api.ashbyhq.com:8443/posting-api/job-board/acme\n",
                None,
            ),
            (
                "name: Bad API\napi: http://api.ashbyhq.com/posting-api/job-board/acme\n",
                None,
            ),
        ] {
            let entry: YamlValue = serde_yaml_ng::from_str(source).unwrap();
            assert_eq!(entry_feed(&entry).map(Feed::id), expected, "{source}");
        }

        let explicit_default_port = profile::parse_yaml(
            "name: Default port\napi: https://api.ashbyhq.com:443/posting-api/job-board/acme\n",
        )
        .unwrap();
        assert_eq!(entry_feed(&explicit_default_port), Some(Feed::Ashby));

        let invalid_api = ashby_test_fetcher(std::iter::empty(), HashMap::new());
        let error = fetch_feed(
            Feed::Ashby,
            &json!({
                "name":"Unsafe",
                "provider":"ashby",
                "api":"https://api.ashbyhq.com.evil.example/posting-api/job-board/acme",
                "careers_url":"https://jobs.ashbyhq.com/acme"
            }),
            invalid_api.as_ref(),
        )
        .await
        .unwrap_err();
        assert!(error.contains("untrusted hostname"));
        assert!(invalid_api.calls.lock().unwrap().is_empty());

        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-ashby-scheduled-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_root.join("portals.yml"),
            "job_boards:\n  - name: Acme\n    provider: ashby\n    careers_url: https://jobs.ashbyhq.com/acme\n",
        )
        .unwrap();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root,
            code_root,
        }));
        assert!(load_scheduled_portal_config(&state).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn ac_376_ashby_normalizes_api_jobs_and_compensation() {
        let api = "https://api.ashbyhq.com/posting-api/job-board/acme?includeCompensation=true";
        let fetcher = ashby_test_fetcher(
            [(
                api.to_owned(),
                Ok(json!({
                    "jobs":[
                        {
                            "id":"posting-1",
                            "title":"Senior Engineer",
                            "jobUrl":"https://jobs.ashbyhq.com/acme/posting-1",
                            "location":"London",
                            "address":{"postalAddress":{"addressLocality":"London","addressCountry":"United Kingdom"}},
                            "secondaryLocations":[
                                {"location":"Europe","address":{"postalAddress":{"addressLocality":"Berlin","addressCountry":"Germany"}}},
                                {"location":"Remote"}
                            ],
                            "workplaceType":" Remote ",
                            "isRemote":false,
                            "publishedAt":"2025-02-20T14:00:00.000Z",
                            "descriptionPlain":"Build useful software.",
                            "employmentType":"FullTime",
                            "department":" Platform\n API ",
                            "team":" Core  Systems ",
                            "compensation":{
                                "compensationTiers":[
                                    {"components":[
                                        {"compensationType":"Bonus","interval":"1 YEAR","minValue":900000,"maxValue":999999,"currencyCode":"USD"},
                                        {"compensationType":"Salary","interval":"1 YEAR","minValue":100000,"maxValue":120000,"currencyCode":" usd "},
                                        {"compensationType":"Salary","interval":"1 MONTH","minValue":10000,"maxValue":20000,"currencyCode":"EUR"}
                                    ]}
                                ]
                            }
                        },
                        {
                            "id":42,
                            "title":"Contract Designer",
                            "jobUrl":"https://jobs.ashbyhq.com/acme/42",
                            "employmentType":"Contract",
                            "workplaceType":"On-site",
                            "compensation":{"interval":"1 WEEK","minValue":"1000","maxValue":"2000","currencyCode":"usd"}
                        }
                    ]
                })),
            )],
            HashMap::new(),
        );
        let entry = json!({
            "name":"Acme",
            "provider":"ashby",
            "careers_url":"https://jobs.ashbyhq.com/acme",
            "api":api
        });
        let result = fetch_feed(Feed::Ashby, &entry, fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 2);
        assert!(!result.truncated);
        let first = &result.jobs[0];
        assert_eq!(first.title, "Senior Engineer");
        assert_eq!(first.company, "Acme");
        assert_eq!(first.url, "https://jobs.ashbyhq.com/acme/posting-1");
        assert_eq!(
            first.location,
            "London · United Kingdom · Europe · Berlin · Germany · Remote"
        );
        assert_eq!(
            first.locations.as_deref().unwrap(),
            ["London".to_owned(), "Europe".to_owned()]
        );
        assert_eq!(
            first.posted_at,
            parse_epoch_ms_local("2025-02-20T14:00:00.000Z")
        );
        assert_eq!(first.external_id.as_deref(), Some("posting-1"));
        assert_eq!(
            first.listing_identity,
            Some(json!({"ats_provider":"ashby","board_slug":"acme","posting_id":"posting-1"}))
        );
        assert_eq!(first.description.as_deref(), Some("Build useful software."));
        assert_eq!(first.workplace_type.as_deref(), Some("remote"));
        assert_eq!(first.employment_type, Some("full_time"));
        assert_eq!(first.department.as_deref(), Some("Platform API"));
        assert_eq!(first.team.as_deref(), Some("Core Systems"));
        let first_salary = first.salary.as_ref().unwrap();
        assert_eq!((first_salary.min, first_salary.max), (100_000.0, 120_000.0));
        assert_eq!(first_salary.currency.as_deref(), Some("USD"));
        assert_eq!(first_salary.period, Some("year"));
        assert_eq!(first_salary.posted.as_ref().unwrap().min, Some(100_000.0));
        assert_eq!(first_salary.posted.as_ref().unwrap().max, Some(120_000.0));

        let second = &result.jobs[1];
        assert_eq!(second.external_id.as_deref(), Some("42"));
        assert!(second.listing_identity.is_none());
        assert_eq!(second.workplace_type.as_deref(), Some("onsite"));
        assert_eq!(second.employment_type, Some("contract"));
        let second_salary = second.salary.as_ref().unwrap();
        assert_eq!(
            (second_salary.min, second_salary.max),
            (52_000.0, 104_000.0)
        );
        assert_eq!(second_salary.currency.as_deref(), Some("USD"));
        assert_eq!(second_salary.period, Some("week"));
        assert_eq!(second_salary.posted.as_ref().unwrap().min, Some(1_000.0));
        assert_eq!(second_salary.posted.as_ref().unwrap().max, Some(2_000.0));

        let calls = fetcher.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].kind, "json");
        assert_eq!(calls[0].url, api);
        assert_eq!(calls[0].timeout, Duration::from_secs(30));
        assert_eq!(calls[0].max_bytes, 64 * 1024 * 1024);
    }

    #[tokio::test]
    async fn ac_376_ashby_embed_mode_normalizes_rows_and_rejects_changed_payloads() {
        let url = "https://jobs.ashbyhq.com/whatnot?embed=js";
        let html = format!(
            "<script>window.__appData = {};</script>",
            json!({
                "organization":{"name":"Whatnot"},
                "jobBoard":{"jobPostings":[
                    null,
                    {"title":"Missing id"},
                    {"id":"posting-1","title":"Remote Role","locationName":"San Francisco","secondaryLocations":[{"locationName":"Remote"}],"workplaceType":"Remote","isRemote":false,"employmentType":"PartTime","compensationTierSummary":"$100k"}
                ]}
            })
        )
        .replacen(
            r#"{"title":"Missing id"}"#,
            r#"{"title":"Missing id"},{"id":"bad-\ud800-id","title":"Dropped"}"#,
            1,
        );
        let fetcher = ashby_test_fetcher(
            std::iter::empty(),
            HashMap::from([(url.to_owned(), Ok(html))]),
        );
        let entry = json!({
            "name":"Whatnot",
            "careers_url":"https://www.whatnot.com/careers",
            "ashby":{"embed":true,"board":"whatnot"}
        });
        assert_eq!(entry_feed(&serde_yaml_ng::from_str::<YamlValue>(
            "name: Whatnot\ncareers_url: https://www.whatnot.com/careers\nashby:\n  embed: true\n  board: whatnot\n"
        ).unwrap()), Some(Feed::Ashby));
        let result = fetch_feed(Feed::Ashby, &entry, fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 1);
        let job = &result.jobs[0];
        assert_eq!(job.title, "Remote Role");
        assert_eq!(job.url, "https://jobs.ashbyhq.com/whatnot/posting-1");
        assert_eq!(job.company, "Whatnot");
        assert_eq!(job.location, "San Francisco · Remote");
        assert_eq!(job.locations.as_deref().unwrap(), ["San Francisco"]);
        assert_eq!(job.workplace_type.as_deref(), Some("remote"));
        assert_eq!(job.employment_type, Some("part_time"));
        assert_eq!(job.posted_at, None);
        assert_eq!(job.description, None);
        assert_eq!(job.salary, None);
        assert_eq!(job.external_id, None);
        assert_eq!(job.listing_identity, None);
        assert_eq!(
            fetcher.calls.lock().unwrap().as_slice(),
            [AshbyFetchCall {
                kind: "embed",
                url: url.to_owned(),
                timeout: Duration::from_secs(30),
                max_bytes: 64 * 1024 * 1024,
            }]
        );

        for (bad_slug, bad_url, body, expected) in [
            (
                "no-board",
                "https://jobs.ashbyhq.com/no-board?embed=js",
                "<script>window.__appData = {\"organization\":null,\"jobBoard\":null};</script>",
                "no job board",
            ),
            (
                "invalid-board",
                "https://jobs.ashbyhq.com/invalid-board?embed=js",
                "<script>window.__appData = {\"jobBoard\":\"not a board\"};</script>",
                "no job board",
            ),
            (
                "changed",
                "https://jobs.ashbyhq.com/changed?embed=js",
                "<html>no app data</html>",
                "carried no window.__appData",
            ),
            (
                "malformed",
                "https://jobs.ashbyhq.com/malformed?embed=js",
                "<script>window.__appData = {\"jobBoard\":{\"jobPostings\":\"bad\"}};</script>",
                "no jobPostings array",
            ),
        ] {
            let bad_fetcher = ashby_test_fetcher(
                std::iter::empty(),
                HashMap::from([(bad_url.to_owned(), Ok(body.to_owned()))]),
            );
            let bad_entry = json!({
                "name":"Broken",
                "provider":"ashby",
                "ashby":{"embed":true,"board":bad_slug}
            });
            let error = fetch_feed(Feed::Ashby, &bad_entry, bad_fetcher.as_ref())
                .await
                .unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn ac_376_ashby_oversized_api_uses_the_same_board_embed_only() {
        let api = "https://api.ashbyhq.com/posting-api/job-board/pinned?includeCompensation=true";
        let embed = "https://jobs.ashbyhq.com/pinned?embed=js";
        let html = "<script>window.__appData = {\"jobBoard\":{\"jobPostings\":[{\"id\":\"p1\",\"title\":\"Strategy Lead\"}]}};</script>";
        let fetcher = ashby_test_fetcher(
            [(api.to_owned(), Err(AshbyJsonFetchError::TooLarge))],
            HashMap::from([(embed.to_owned(), Ok(html.to_owned()))]),
        );
        let entry = json!({
            "name":"Pinned",
            "provider":"ashby",
            "api":api,
            "careers_url":"https://jobs.ashbyhq.com/other"
        });
        let result = fetch_feed(Feed::Ashby, &entry, fetcher.as_ref())
            .await
            .unwrap();
        assert_eq!(result.jobs.len(), 1);
        assert_eq!(result.jobs[0].url, "https://jobs.ashbyhq.com/pinned/p1");
        let calls = fetcher.calls.lock().unwrap().clone();
        assert_eq!(
            calls.iter().map(|call| call.kind).collect::<Vec<_>>(),
            ["json", "embed"]
        );
        assert_eq!(calls[0].url, api);
        assert_eq!(calls[1].url, embed);
        assert!(calls.iter().all(|call| {
            call.timeout == Duration::from_secs(30) && call.max_bytes == 64 * 1024 * 1024
        }));

        let wrong_api = ashby_test_fetcher(
            [(api.to_owned(), Err(AshbyJsonFetchError::TooLarge))],
            HashMap::from([(
                "https://jobs.ashbyhq.com/other?embed=js".to_owned(),
                Ok(html.to_owned()),
            )]),
        );
        let error = fetch_feed(Feed::Ashby, &entry, wrong_api.as_ref())
            .await
            .unwrap_err();
        assert!(error.contains("unexpected Ashby embed request"));
        assert_eq!(wrong_api.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn ac_376_ashby_rejects_bad_envelopes_and_does_not_fallback_on_404() {
        let api = "https://api.ashbyhq.com/posting-api/job-board/acme?includeCompensation=true";
        let entry = json!({"name":"Acme","provider":"ashby","api":api});

        let malformed =
            ashby_test_fetcher([(api.to_owned(), Ok(json!({"items":[]})))], HashMap::new());
        let error = fetch_feed(Feed::Ashby, &entry, malformed.as_ref())
            .await
            .unwrap_err();
        assert!(error.starts_with("ashby: unexpected response for Acme"));
        assert_eq!(malformed.calls.lock().unwrap().len(), 1);

        let missing = ashby_test_fetcher(
            [(
                api.to_owned(),
                Err(AshbyJsonFetchError::Request("HTTP 404".to_owned())),
            )],
            HashMap::new(),
        );
        assert_eq!(
            fetch_feed(Feed::Ashby, &entry, missing.as_ref())
                .await
                .unwrap_err(),
            "HTTP 404"
        );
        assert_eq!(missing.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn ac_377_scan_results_deduplicate_normalized_urls_in_board_order() {
        let job = |url: &str, title: &str, company: &str| Job {
            url: url.to_owned(),
            title: title.to_owned(),
            company: company.to_owned(),
            ..Job::default()
        };
        let suppression = ExploreDedup::default();
        let board = |name: &str, feed: Feed, jobs: Vec<Job>, seen_urls: &mut HashSet<String>| {
            let fields = ["title".to_owned()];
            filtered_board_result_with_context(
                name.to_owned(),
                feed,
                FeedResult {
                    jobs,
                    truncated: false,
                    metadata: None,
                },
                &ScanFilters::default(),
                BoardFilterContext {
                    title_filter: &parse_title_filter(None),
                    declared_fields: &fields,
                    field_filters: &HashMap::new(),
                    seen_urls: Some(seen_urls),
                    suppression: &suppression,
                },
            )
        };
        let mut seen_urls = HashSet::new();
        let first_board = board(
            "Acme",
            Feed::Remotive,
            vec![
                job(
                    "http://EXAMPLE.test/jobs/42/?utm_source=mail#details",
                    "First copy",
                    "Acme",
                ),
                job(
                    "https://example.test/jobs/42",
                    "Same-board duplicate",
                    "Acme",
                ),
                job(
                    "https://example.test/jobs/42?lang=en",
                    "English version",
                    "Acme",
                ),
                job(
                    "https://example.test/jobs/42?lang=fr",
                    "French version",
                    "Acme",
                ),
            ],
            &mut seen_urls,
        );
        let second_board = board(
            "Acme mirror",
            Feed::RemoteOk,
            vec![
                job(
                    "https://example.test/jobs/42?utm_medium=feed",
                    "Cross-board duplicate",
                    "Acme mirror",
                ),
                job(
                    "https://example.test/jobs/42?lang=en",
                    "Repeated English version",
                    "Acme mirror",
                ),
                job(
                    "https://example.test/jobs/42?lang=fr",
                    "Repeated French version",
                    "Acme mirror",
                ),
                job(
                    "https://example.test/jobs/43",
                    "Different role",
                    "Acme mirror",
                ),
            ],
            &mut seen_urls,
        );

        let first = serde_json::to_value(first_board).unwrap();
        assert_eq!(first["found"], 4);
        assert_eq!(first["filteredDuplicateUrl"], 1);
        assert_eq!(first["accepted"], 3);
        assert_eq!(first["jobs"][0]["title"], "First copy");
        assert_eq!(
            first["jobs"][1]["url"],
            "https://example.test/jobs/42?lang=en"
        );
        assert_eq!(
            first["jobs"][2]["url"],
            "https://example.test/jobs/42?lang=fr"
        );

        let second = serde_json::to_value(second_board).unwrap();
        assert_eq!(second["found"], 4);
        assert_eq!(second["filteredDuplicateUrl"], 3);
        assert_eq!(second["accepted"], 1);
        assert_eq!(second["jobs"][0]["url"], "https://example.test/jobs/43");
    }

    #[test]
    fn ac_377_dedup_runs_after_rejection_and_before_profile_cooldown() {
        fn board(
            name: &str,
            job: Job,
            filters: &ScanFilters<'_>,
            title_filter: &TitleFilter,
            seen_urls: &mut HashSet<String>,
        ) -> BoardResult {
            let declared_fields = ["title".to_owned()];
            let suppression = ExploreDedup::default();
            filtered_board_result_with_context(
                name.to_owned(),
                Feed::Remotive,
                FeedResult {
                    jobs: vec![job],
                    truncated: false,
                    metadata: None,
                },
                filters,
                BoardFilterContext {
                    title_filter,
                    declared_fields: &declared_fields,
                    field_filters: &HashMap::new(),
                    seen_urls: Some(seen_urls),
                    suppression: &suppression,
                },
            )
        }

        let url = "https://example.test/jobs/shared";
        let title_config = profile::parse_yaml("positive: [Wanted]\n").unwrap();
        let title_filter = parse_title_filter(Some(&title_config));
        let no_cooldown = ScanFilters::default();
        let mut seen_urls = HashSet::new();
        let rejected = board(
            "Acme",
            Job {
                title: "Other role".to_owned(),
                url: url.to_owned(),
                company: "Acme".to_owned(),
                ..Job::default()
            },
            &no_cooldown,
            &title_filter,
            &mut seen_urls,
        );
        assert_eq!(rejected.filtered_title, 1);
        assert!(
            seen_urls.is_empty(),
            "an earlier filter must not claim a URL"
        );

        let later = board(
            "Acme mirror",
            Job {
                title: "Wanted role".to_owned(),
                url: url.to_owned(),
                company: "Acme mirror".to_owned(),
                ..Job::default()
            },
            &no_cooldown,
            &title_filter,
            &mut seen_urls,
        );
        assert_eq!(later.filtered_duplicate_url, 0);
        assert_eq!(later.accepted, 1);

        let cooldown = ReApplyFilter {
            windows: vec![ReApplyWindow {
                company: "Acme".to_owned(),
                last_apply_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                same_role_days: 60,
                applied_to: Some(vec!["engineer".to_owned()]),
                cross_role_bucket: None,
            }],
            today: Some(NaiveDate::from_ymd_opt(2026, 2, 1).unwrap()),
        };
        let cooldown_filters = ScanFilters {
            cooldown: Some(&cooldown),
            ..ScanFilters::default()
        };
        let cooldown_row = board(
            "Acme",
            Job {
                title: "Engineer".to_owned(),
                url: "https://example.test/jobs/cooldown".to_owned(),
                company: "Acme".to_owned(),
                ..Job::default()
            },
            &cooldown_filters,
            &parse_title_filter(None),
            &mut seen_urls,
        );
        assert_eq!(cooldown_row.filtered_duplicate_url, 0);
        assert_eq!(cooldown_row.filtered_cooldown, 1);
        assert!(cooldown_row.jobs.is_empty());

        let cooldown_duplicate = board(
            "Acme mirror",
            Job {
                title: "Engineer".to_owned(),
                url: "https://example.test/jobs/cooldown".to_owned(),
                company: "Acme mirror".to_owned(),
                ..Job::default()
            },
            &no_cooldown,
            &parse_title_filter(None),
            &mut seen_urls,
        );
        assert_eq!(cooldown_duplicate.filtered_duplicate_url, 1);
        assert_eq!(cooldown_duplicate.filtered_cooldown, 0);
        assert!(cooldown_duplicate.jobs.is_empty());
    }

    #[test]
    fn ac_382_history_role_identity_suppresses_changed_urls() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-scan-role-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\n",
            "https://jobs.test/history\t2026-12-13\tremotive\tSenior Platform Engineer (Remote)\tAcme, Inc.\tadded\t\t\t\t\t\t\tREQ-1\n",
        );
        fs::write(data_dir.join("scan-history.tsv"), history).unwrap();
        let suppression =
            ExploreDedup::load_with_settings(&data_root, &code_root, None, false).unwrap();
        let jobs = vec![
            Job {
                title: "Senior Platform Engineer [Remote]".to_owned(),
                url: "https://jobs.test/new-same-req".to_owned(),
                company: "Acme".to_owned(),
                requisition_id: Some("REQ-1".to_owned()),
                ..Job::default()
            },
            Job {
                title: "Senior Platform Engineer [Remote]".to_owned(),
                url: "https://jobs.test/new-different-req".to_owned(),
                company: "Acme".to_owned(),
                requisition_id: Some("REQ-2".to_owned()),
                ..Job::default()
            },
            Job {
                title: "Designer".to_owned(),
                url: "https://jobs.test/new-role".to_owned(),
                company: "Acme".to_owned(),
                ..Job::default()
            },
        ];
        let fields = ["title".to_owned()];
        let board = filtered_board_result_with_context(
            "Acme".to_owned(),
            Feed::Greenhouse,
            FeedResult {
                jobs,
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            BoardFilterContext {
                title_filter: &parse_title_filter(None),
                declared_fields: &fields,
                field_filters: &HashMap::new(),
                seen_urls: Some(&mut HashSet::new()),
                suppression: &suppression,
            },
        );

        assert_eq!(board.found, 3);
        assert_eq!(board.filtered_seen, 1);
        assert_eq!(board.accepted, 2);
        assert_eq!(board.jobs[0].requisition_id.as_deref(), Some("REQ-2"));
        assert_eq!(board.jobs[1].title, "Designer");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_383_configured_location_role_identity_keeps_other_city() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-scan-location-role-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let portals = data_root.join("portals.yml");
        fs::write(&portals, "scan_history:\n  dedup_include_location: true\n").unwrap();
        fs::write(
            data_dir.join("scan-history.tsv"),
            concat!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\n",
                "https://jobs.test/history\t2026-12-14\tgreenhouse\tEngineer\tAcme\tadded\tDublin, IE\n",
            ),
        )
        .unwrap();
        let read_only_inputs = [portals.clone(), data_dir.join("scan-history.tsv")]
            .into_iter()
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect::<Vec<_>>();
        let suppression =
            ExploreDedup::load_with_portals_settings(&data_root, &code_root, &portals).unwrap();
        let fields = ["title".to_owned()];
        let run = |location: &str| {
            filtered_board_result_with_context(
                "Acme".to_owned(),
                Feed::Greenhouse,
                FeedResult {
                    jobs: vec![Job {
                        title: "Engineer".to_owned(),
                        url: format!("https://jobs.test/{}", location.replace(' ', "-")),
                        company: "Acme".to_owned(),
                        location: location.to_owned(),
                        ..Job::default()
                    }],
                    truncated: false,
                    metadata: None,
                },
                &ScanFilters::default(),
                BoardFilterContext {
                    title_filter: &parse_title_filter(None),
                    declared_fields: &fields,
                    field_filters: &HashMap::new(),
                    seen_urls: Some(&mut HashSet::new()),
                    suppression: &suppression,
                },
            )
        };

        let other_city = run("London, UK");
        assert_eq!(other_city.filtered_seen, 0);
        assert_eq!(other_city.accepted, 1);
        let same_city = run("Dublin, IE");
        assert_eq!(same_city.filtered_seen, 1);
        assert_eq!(same_city.accepted, 0);
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_384_alias_company_roles_suppress_across_names() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-scan-company-alias-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let portals = data_root.join("portals.yml");
        fs::write(
            &portals,
            "company_aliases:\n  Acme: [Acme Holdings]\nscan_history:\n  dedup_include_location: true\n",
        )
        .unwrap();
        let history_path = data_dir.join("scan-history.tsv");
        fs::write(
            &history_path,
            concat!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\n",
                "https://jobs.test/history\t2026-12-14\tgreenhouse\tEngineer\tAcme Holdings Inc.\tadded\tDublin, IE\n",
            ),
        )
        .unwrap();
        let read_only_inputs = [portals.clone(), history_path.clone()]
            .into_iter()
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect::<Vec<_>>();
        let suppression =
            ExploreDedup::load_with_portals_settings(&data_root, &code_root, &portals).unwrap();
        let fields = ["title".to_owned()];
        let board = filtered_board_result_with_context(
            "Acme".to_owned(),
            Feed::Greenhouse,
            FeedResult {
                jobs: vec![Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/new".to_owned(),
                    company: "Acme".to_owned(),
                    location: "Dublin, IE".to_owned(),
                    ..Job::default()
                }],
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            BoardFilterContext {
                title_filter: &parse_title_filter(None),
                declared_fields: &fields,
                field_filters: &HashMap::new(),
                seen_urls: Some(&mut HashSet::new()),
                suppression: &suppression,
            },
        );
        assert_eq!(board.filtered_seen, 1);
        assert_eq!(board.accepted, 0);
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_385_tracker_role_identity_suppresses_changed_feed_urls() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-feed-tracker-role-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let portals = data_root.join("portals.yml");
        fs::write(
            &portals,
            "scan_history:\n  dedup_include_location: true\n  dedup_include_language: true\n",
        )
        .unwrap();
        let history_path = data_dir.join("scan-history.tsv");
        fs::write(
            &history_path,
            concat!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
                "https://jobs.test/applied\t2026-12-14\tgreenhouse\tOld title\tOld Co\tskipped_title\t\t\t\t\t\t\tREQ-1\tde\n",
            ),
        )
        .unwrap();
        let tracker_path = data_dir.join("applications.md");
        fs::write(
            &tracker_path,
            concat!(
                "| # | Date | Company | Role | Location | Score | Status | PDF | Report | Notes | URL |\n",
                "|---|---|---|---|---|---|---|---|---|---|---|\n",
                "| 1 | 2026-12-14 | Acme | Engineer | Dublin, IE | 4/5 | Applied | - | - | - | https://jobs.test/applied |\n",
            ),
        )
        .unwrap();
        let read_only_inputs = [portals.clone(), history_path.clone(), tracker_path.clone()]
            .into_iter()
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect::<Vec<_>>();
        let suppression =
            ExploreDedup::load_with_portals_settings(&data_root, &code_root, &portals).unwrap();
        let fields = ["title".to_owned()];
        let board = filtered_board_result_with_context(
            "Acme".to_owned(),
            Feed::Greenhouse,
            FeedResult {
                jobs: vec![Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/new".to_owned(),
                    company: "Acme".to_owned(),
                    location: "Dublin, IE".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("de".to_owned()),
                    ..Job::default()
                }],
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            BoardFilterContext {
                title_filter: &parse_title_filter(None),
                declared_fields: &fields,
                field_filters: &HashMap::new(),
                seen_urls: Some(&mut HashSet::new()),
                suppression: &suppression,
            },
        );
        assert_eq!(board.filtered_seen, 1);
        assert_eq!(board.accepted, 0);
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_386_pipeline_role_identity_suppresses_changed_feed_urls() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-feed-pipeline-role-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let portals = data_root.join("portals.yml");
        fs::write(
            &portals,
            "company_aliases:\n  Acme: [Acme Holdings]\nscan_history:\n  dedup_include_location: true\n  dedup_include_language: true\n",
        )
        .unwrap();
        let history_path = data_dir.join("scan-history.tsv");
        fs::write(
            &history_path,
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\trequisition_id\tlanguage\n",
        )
        .unwrap();
        let pipeline_path = data_dir.join("pipeline.md");
        fs::write(
            &pipeline_path,
            "## Pending\n- [ ] https://jobs.test/pipeline | Acme Holdings | Engineer | Dublin, IE\n",
        )
        .unwrap();
        let read_only_inputs = [portals.clone(), history_path.clone(), pipeline_path.clone()]
            .into_iter()
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect::<Vec<_>>();
        let suppression =
            ExploreDedup::load_with_portals_settings(&data_root, &code_root, &portals).unwrap();
        let fields = ["title".to_owned()];
        let board = filtered_board_result_with_context(
            "Acme".to_owned(),
            Feed::Greenhouse,
            FeedResult {
                jobs: vec![Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/changed-url".to_owned(),
                    company: "Acme".to_owned(),
                    location: "Dublin, IE".to_owned(),
                    requisition_id: Some("REQ-42".to_owned()),
                    ..Job::default()
                }],
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            BoardFilterContext {
                title_filter: &parse_title_filter(None),
                declared_fields: &fields,
                field_filters: &HashMap::new(),
                seen_urls: Some(&mut HashSet::new()),
                suppression: &suppression,
            },
        );
        assert_eq!(board.filtered_seen, 1);
        assert_eq!(board.accepted, 0);
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn filtered_request_role_board(
        company: &str,
        feed: Feed,
        jobs: Vec<Job>,
        filters: &ScanFilters<'_>,
        seen_urls: &mut HashSet<String>,
        suppression: &ExploreDedup,
        request_dedup: &mut RequestFeedDedup,
    ) -> BoardResult {
        let fields = ["title".to_owned()];
        let field_filters = HashMap::new();
        let title_filter = parse_title_filter(None);
        filtered_board_result_with_request_roles(
            company.to_owned(),
            feed,
            FeedResult {
                jobs,
                truncated: false,
                metadata: None,
            },
            filters,
            BoardFilterContext {
                title_filter: &title_filter,
                declared_fields: &fields,
                field_filters: &field_filters,
                seen_urls: Some(seen_urls),
                suppression,
            },
            Some(request_dedup),
        )
    }

    #[test]
    fn ac_387_request_local_direct_ats_roles_follow_board_order_and_identity_exceptions() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-request-role-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let history_path = data_dir.join("scan-history.tsv");
        let pipeline_path = data_dir.join("pipeline.md");
        fs::write(
            &history_path,
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\n",
        )
        .unwrap();
        fs::write(&pipeline_path, "## Pending\n").unwrap();
        let alias_config: YamlValue = serde_yaml_ng::from_str("Acme: [Acme Holdings]\n").unwrap();
        let suppression = ExploreDedup::load_with_settings_and_location(
            &data_root,
            &code_root,
            None,
            true,
            true,
            Some(&alias_config),
        )
        .unwrap();
        let read_only_inputs = [history_path, pipeline_path]
            .into_iter()
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect::<Vec<_>>();

        let mut request_dedup = RequestFeedDedup::default();
        let mut seen_urls = HashSet::new();
        let first_board = filtered_request_role_board(
            "Acme Holdings",
            Feed::Greenhouse,
            vec![
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/42?lang=en".to_owned(),
                    company: "Acme Holdings".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "http://JOBS.test/job/42/?utm_source=feed&lang=en#details".to_owned(),
                    company: "Acme Holdings".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/changed".to_owned(),
                    company: "Acme Holdings".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/req-2".to_owned(),
                    company: "Acme Holdings".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-2".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/berlin".to_owned(),
                    company: "Acme Holdings".to_owned(),
                    location: "Berlin".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/42?lang=de".to_owned(),
                    company: "Acme Holdings".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("de".to_owned()),
                    ..Job::default()
                },
            ],
            &ScanFilters::default(),
            &mut seen_urls,
            &suppression,
            &mut request_dedup,
        );

        assert_eq!(first_board.found, 6);
        assert_eq!(first_board.filtered_duplicate_url, 1);
        assert_eq!(first_board.filtered_seen, 1);
        assert_eq!(first_board.accepted, 4);
        assert_eq!(
            first_board
                .jobs
                .iter()
                .map(|job| job.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://jobs.test/job/42?lang=en",
                "https://jobs.test/job/req-2",
                "https://jobs.test/job/berlin",
                "https://jobs.test/job/42?lang=de",
            ]
        );

        let second_board = filtered_request_role_board(
            "Acme",
            Feed::Lever,
            vec![
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/cross-board-duplicate".to_owned(),
                    company: "Acme".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/req-3".to_owned(),
                    company: "Acme".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-3".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/42?lang=fr".to_owned(),
                    company: "Acme".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("fr".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/dublin".to_owned(),
                    company: "Acme".to_owned(),
                    location: "Dublin".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/42?lang=en".to_owned(),
                    company: "Acme".to_owned(),
                    location: "Remote".to_owned(),
                    requisition_id: Some("REQ-1".to_owned()),
                    language: Some("en".to_owned()),
                    ..Job::default()
                },
            ],
            &ScanFilters::default(),
            &mut seen_urls,
            &suppression,
            &mut request_dedup,
        );
        assert_eq!(second_board.found, 5);
        assert_eq!(second_board.filtered_duplicate_url, 1);
        assert_eq!(second_board.filtered_seen, 1);
        assert_eq!(second_board.accepted, 3);

        let non_ats = filtered_request_role_board(
            "Acme",
            Feed::Remotive,
            vec![Job {
                title: "Engineer".to_owned(),
                url: "https://jobs.test/job/non-ats".to_owned(),
                company: "Acme".to_owned(),
                location: "Remote".to_owned(),
                requisition_id: Some("REQ-1".to_owned()),
                language: Some("en".to_owned()),
                ..Job::default()
            }],
            &ScanFilters::default(),
            &mut seen_urls,
            &suppression,
            &mut request_dedup,
        );
        assert_eq!(non_ats.filtered_seen, 0);
        assert_eq!(non_ats.accepted, 1);
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_387_cooldown_rows_claim_url_without_claiming_role_identity() {
        let suppression = ExploreDedup::default();
        let mut request_dedup = RequestFeedDedup::default();
        let mut seen_urls = HashSet::new();
        let cooldown = ReApplyFilter {
            windows: vec![ReApplyWindow {
                company: "Acme".to_owned(),
                last_apply_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                same_role_days: 60,
                applied_to: Some(vec!["engineer".to_owned()]),
                cross_role_bucket: None,
            }],
            today: Some(NaiveDate::from_ymd_opt(2026, 2, 1).unwrap()),
        };
        let filters = ScanFilters {
            cooldown: Some(&cooldown),
            ..ScanFilters::default()
        };
        let url = "https://jobs.test/job/cooldown";
        let first_board = filtered_request_role_board(
            "Acme",
            Feed::Greenhouse,
            vec![Job {
                title: "Engineer".to_owned(),
                url: url.to_owned(),
                company: "Acme".to_owned(),
                ..Job::default()
            }],
            &filters,
            &mut seen_urls,
            &suppression,
            &mut request_dedup,
        );
        assert_eq!(first_board.filtered_cooldown, 1);
        assert_eq!(first_board.filtered_seen, 0);
        assert!(first_board.jobs.is_empty());

        let second_board = filtered_request_role_board(
            "Acme mirror",
            Feed::Lever,
            vec![
                Job {
                    title: "Engineer".to_owned(),
                    url: url.to_owned(),
                    company: "Acme".to_owned(),
                    ..Job::default()
                },
                Job {
                    title: "Engineer".to_owned(),
                    url: "https://jobs.test/job/cooldown-changed-url".to_owned(),
                    company: "Acme".to_owned(),
                    ..Job::default()
                },
            ],
            &filters,
            &mut seen_urls,
            &suppression,
            &mut request_dedup,
        );
        assert_eq!(second_board.filtered_duplicate_url, 1);
        assert_eq!(second_board.filtered_seen, 0);
        assert_eq!(second_board.filtered_cooldown, 1);
        assert_eq!(second_board.accepted, 0);
        assert_eq!(second_board.cooldown_offers.len(), 1);
    }

    #[test]
    fn ac_389_direct_ats_listing_identity_suppresses_history_and_request_aliases() {
        use crate::listing_fingerprint::listing_key_from_value;

        let historical_identity = json!({
            "ats_provider": "greenhouse",
            "board_slug": "example",
            "posting_id": "1",
        });
        let history_key = listing_key_from_value(&historical_identity).unwrap();
        let history = format!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\tlisting_key\nhttps://jobs.test/old\t2026-12-13\tgreenhouse\tOld\tOld Co\tadded\t\t\t\t\t\t\t\t\t{history_key}\n"
        );
        let suppression = ExploreDedup::load_documents(
            Some(&history),
            Some("## Pending\n"),
            None,
            None,
            "2026-12-14",
        );
        let mut request_dedup = RequestFeedDedup::default();
        let mut seen_urls = HashSet::new();
        let identity = |posting_id: &str| {
            json!({
                "ats_provider": "greenhouse",
                "board_slug": "example",
                "posting_id": posting_id,
            })
        };
        let make_job = |title: &str, url: &str, company: &str, listing_identity: Value| Job {
            title: title.into(),
            url: url.into(),
            company: company.into(),
            listing_identity: Some(listing_identity),
            ..Job::default()
        };
        let board = filtered_request_role_board(
            "Example",
            Feed::Greenhouse,
            vec![
                make_job(
                    "Historical",
                    "https://jobs.test/history-alias",
                    "History Co",
                    historical_identity,
                ),
                make_job(
                    "First",
                    "https://jobs.test/request-first",
                    "First Co",
                    identity("2"),
                ),
                make_job(
                    "Alias",
                    "https://jobs.test/request-alias",
                    "Alias Co",
                    identity("2"),
                ),
                make_job(
                    "URL first",
                    "https://jobs.test/exact-url",
                    "URL First Co",
                    identity("3"),
                ),
                make_job(
                    "URL duplicate",
                    "https://jobs.test/exact-url?utm_source=feed",
                    "URL Duplicate Co",
                    identity("4"),
                ),
                make_job(
                    "Incomplete identity",
                    "https://jobs.test/incomplete",
                    "Incomplete Co",
                    json!({"ats_provider": "greenhouse", "board_slug": "example"}),
                ),
            ],
            &ScanFilters::default(),
            &mut seen_urls,
            &suppression,
            &mut request_dedup,
        );

        assert_eq!(board.filtered_seen, 2);
        assert_eq!(board.filtered_duplicate_url, 1);
        assert_eq!(board.accepted, 3);
        assert_eq!(
            board
                .jobs
                .iter()
                .map(|job| job.title.as_str())
                .collect::<Vec<_>>(),
            ["First", "URL first", "Incomplete identity"]
        );

        let cooldown_filter = ReApplyFilter {
            windows: vec![ReApplyWindow {
                company: "Cooldown Co".into(),
                last_apply_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                same_role_days: 60,
                applied_to: Some(vec!["engineer".into()]),
                cross_role_bucket: None,
            }],
            today: Some(NaiveDate::from_ymd_opt(2026, 2, 1).unwrap()),
        };
        let cooldown_filters = ScanFilters {
            cooldown: Some(&cooldown_filter),
            ..ScanFilters::default()
        };
        let cooldown_identity = identity("5");
        let mut cooldown_dedup = RequestFeedDedup::default();
        let mut cooldown_urls = HashSet::new();
        let cooldown_board = filtered_request_role_board(
            "Cooldown Co",
            Feed::Greenhouse,
            vec![make_job(
                "Engineer",
                "https://jobs.test/cooldown-first",
                "Cooldown Co",
                cooldown_identity.clone(),
            )],
            &cooldown_filters,
            &mut cooldown_urls,
            &ExploreDedup::default(),
            &mut cooldown_dedup,
        );
        assert_eq!(cooldown_board.filtered_cooldown, 1);
        let cooldown_alias = filtered_request_role_board(
            "Mirror Co",
            Feed::Lever,
            vec![make_job(
                "Other role",
                "https://jobs.test/cooldown-alias",
                "Mirror Co",
                cooldown_identity,
            )],
            &cooldown_filters,
            &mut cooldown_urls,
            &ExploreDedup::default(),
            &mut cooldown_dedup,
        );
        assert_eq!(cooldown_alias.filtered_seen, 1);
        assert_eq!(cooldown_alias.accepted, 0);
    }

    #[test]
    fn ac_390_scan_reports_cross_listing_matches_without_suppressing_jobs() {
        let body = "Hiring engineers to build reliable systems through collaboration and careful testing. ".repeat(5);
        let fingerprint = fingerprint_core::fingerprint_text(&body);
        let history = format!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\nhttps://jobs.test/old\t2026-12-01\tremotive\tEngineer\tAgency\tadded\t\t{fingerprint}\n"
        );
        let suppression = ExploreDedup::load_documents(
            Some(&history),
            Some("## Pending\n"),
            None,
            None,
            "2026-12-14",
        );
        let fields = ["title".to_owned()];
        let field_filters = HashMap::new();
        let title_filter = parse_title_filter(None);
        let board = filtered_board_result_with_context(
            "Acme".into(),
            Feed::Greenhouse,
            FeedResult {
                jobs: vec![Job {
                    title: "Engineer".into(),
                    url: "https://jobs.test/current".into(),
                    company: "Acme".into(),
                    description: Some(body),
                    ..Job::default()
                }],
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            BoardFilterContext {
                title_filter: &title_filter,
                declared_fields: &fields,
                field_filters: &field_filters,
                seen_urls: Some(&mut HashSet::new()),
                suppression: &suppression,
            },
        );
        assert_eq!(board.filtered_seen, 0);
        assert_eq!(board.accepted, 1);
        let matches = cross_listings_for_results(
            std::slice::from_ref(&board),
            suppression.fingerprint_history(),
            chrono::DateTime::parse_from_rfc3339("2026-12-14T12:00:00Z")
                .unwrap()
                .timestamp_millis(),
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].row.company, "Agency");
        assert_eq!(matches[0].score, 1.0);
        let response = add_cross_listings(json!({"results": [board]}), matches);
        assert_eq!(response["crossListings"][0]["row"]["company"], "Agency");
        assert_eq!(response["results"][0]["accepted"], 1);
        assert_eq!(response["results"][0]["jobs"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn ac_378_feed_scan_suppresses_history_pipeline_tracker_and_blacklist() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-scan-feeds-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(
            data_dir.join("scan-history.tsv"),
            concat!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\n",
                "https://jobs.test/history\t2026-01-01\tremotive\tEngineer\tAcme\tadded\n",
                "https://jobs.test/observed\t2026-01-01\tremotive\tEngineer\tAcme\tskipped_title\n",
                "https://jobs.test/expired-cooldown\t2026-01-01\tremotive\tEngineer\tAcme\tcooldown:scan:2000-01-01\n",
            ),
        )
        .unwrap();
        fs::write(
            data_dir.join("pipeline.md"),
            "- [ ] https://jobs.test/pipeline | Acme | Engineer\n",
        )
        .unwrap();
        fs::write(
            data_dir.join("applications.md"),
            "| 1 | Acme | Engineer | https://jobs.test/tracker | Applied |\n",
        )
        .unwrap();
        fs::write(
            data_dir.join("blacklist.md"),
            concat!(
                "| Company | Since | Scope | Reason |\n",
                "| --- | --- | --- | --- |\n",
                "| Blocked Ltd | 2026-01-01 | company | no applications |\n",
                "| Board Blocked | 2026-01-01 | company | no applications |\n",
                "| blacklist.test | 2026-01-01 | domain | no applications |\n",
            ),
        )
        .unwrap();
        let read_only_inputs = [
            data_dir.join("scan-history.tsv"),
            data_dir.join("pipeline.md"),
            data_dir.join("applications.md"),
            data_dir.join("blacklist.md"),
        ]
        .into_iter()
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect::<Vec<_>>();
        let suppression = crate::explore_dedup::ExploreDedup::load(&data_root, &code_root).unwrap();

        let jobs = [
            ("https://jobs.test/history", "Acme", "Engineer"),
            ("https://jobs.test/observed", "Acme", "Engineer"),
            ("https://jobs.test/expired-cooldown", "Acme", "Engineer"),
            ("https://jobs.test/pipeline", "Acme", "Engineer"),
            ("https://jobs.test/tracker", "Acme", "Engineer"),
            (
                "https://safe.test/blocked-company",
                "Blocked Ltd",
                "Engineer",
            ),
            (
                "https://sub.blacklist.test/blocked-domain",
                "Other",
                "Engineer",
            ),
            ("https://safe.test/board-name-fallback", "", "Support"),
            ("https://allowed.test/new", "Other", "Engineer"),
            ("https://allowed.test/title-reject", "Other", "Support"),
        ]
        .into_iter()
        .map(|(url, company, title)| Job {
            title: title.to_owned(),
            url: url.to_owned(),
            company: company.to_owned(),
            ..Job::default()
        })
        .collect();
        let title_filter = parse_title_filter(Some(
            &profile::parse_yaml("positive: [Engineer]\n").unwrap(),
        ));
        let board = filtered_board_result_with_context(
            "Board Blocked".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs,
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            BoardFilterContext {
                title_filter: &title_filter,
                declared_fields: &["title".to_owned()],
                field_filters: &HashMap::new(),
                seen_urls: Some(&mut HashSet::new()),
                suppression: &suppression,
            },
        );

        assert_eq!(board.found, 10);
        assert_eq!(board.filtered_seen, 3);
        assert_eq!(board.filtered_blacklist, 3);
        assert_eq!(board.filtered_title, 1);
        assert_eq!(board.accepted, 3);
        assert_eq!(
            board
                .jobs
                .iter()
                .map(|job| job.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://jobs.test/observed",
                "https://jobs.test/expired-cooldown",
                "https://allowed.test/new",
            ]
        );
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_379_configured_scan_rechecks_expired_history_before_seen_filter() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-scan-feeds-history-recheck-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        fs::create_dir_all(data_root.join("data")).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let config =
            profile::parse_yaml("scan_history:\n  recheck_after_days: '5 days'\n").unwrap();
        let recheck_after_days =
            ExploreDedup::parse_recheck_after_days(config.as_mapping().unwrap());
        assert_eq!(recheck_after_days, Some(5));
        let today = Local::now().date_naive();
        let stale = today - chrono::Days::new(5);
        let recent = today - chrono::Days::new(3);
        fs::write(
            data_root.join("data/scan-history.tsv"),
            format!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\nhttps://jobs.test/stale\t{stale}\tremotive\tEngineer\tAcme\tadded\nhttps://jobs.test/recent\t{recent}\tremotive\tEngineer\tAcme\tadded\n"
            ),
        )
        .unwrap();
        let suppression =
            ExploreDedup::load_with_recheck_after_days(&data_root, &code_root, recheck_after_days)
                .unwrap();
        let title_filter = parse_title_filter(None);
        let board = filtered_board_result_with_context(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: ["https://jobs.test/stale", "https://jobs.test/recent"]
                    .into_iter()
                    .map(|url| Job {
                        title: "Engineer".to_owned(),
                        url: url.to_owned(),
                        company: "Acme".to_owned(),
                        ..Job::default()
                    })
                    .collect(),
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            BoardFilterContext {
                title_filter: &title_filter,
                declared_fields: &["title".to_owned()],
                field_filters: &HashMap::new(),
                seen_urls: Some(&mut HashSet::new()),
                suppression: &suppression,
            },
        );

        assert_eq!(board.found, 2);
        assert_eq!(board.filtered_seen, 1);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.jobs[0].url, "https://jobs.test/stale");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_380_configured_feed_history_keeps_opted_in_language_variants() {
        use crate::explore_dedup::ExploreDedup;

        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
            "https://acme.jobs.personio.de/job/1\t2026-12-12\tpersonio\tEngineer DE\tAcme\tadded\t\t\t\t\t\t\t\tde-DE\n",
        );
        let config =
            profile::parse_yaml("scan_history:\n  dedup_include_language: true\n").unwrap();
        let dedup_include_language =
            ExploreDedup::parse_dedup_include_language(config.as_mapping().unwrap());
        let opted_in = ExploreDedup::load_documents_with_settings(
            Some(history),
            None,
            None,
            None,
            "2026-12-13",
            None,
            dedup_include_language,
        );
        let title_filter = parse_title_filter(None);
        let jobs = || {
            [("de", "Engineer DE"), ("en", "Engineer EN")]
                .into_iter()
                .map(|(language, title)| Job {
                    title: title.to_owned(),
                    url: format!("https://acme.jobs.personio.de/job/1?language={language}"),
                    company: "Acme".to_owned(),
                    language: Some(language.to_owned()),
                    ..Job::default()
                })
                .collect()
        };
        let run = |suppression: &ExploreDedup| {
            filtered_board_result_with_context(
                "Acme".to_owned(),
                Feed::Remotive,
                FeedResult {
                    jobs: jobs(),
                    truncated: false,
                    metadata: None,
                },
                &ScanFilters::default(),
                BoardFilterContext {
                    title_filter: &title_filter,
                    declared_fields: &["title".to_owned()],
                    field_filters: &HashMap::new(),
                    seen_urls: Some(&mut HashSet::new()),
                    suppression,
                },
            )
        };

        let board = run(&opted_in);
        assert_eq!(board.filtered_seen, 1);
        assert_eq!(board.filtered_duplicate_url, 0);
        assert_eq!(board.accepted, 1);
        assert_eq!(board.jobs[0].language.as_deref(), Some("en"));

        let config_off = profile::parse_yaml("scan_history: {}\n").unwrap();
        let default_off = ExploreDedup::load_documents_with_settings(
            Some(history),
            None,
            None,
            None,
            "2026-12-13",
            None,
            ExploreDedup::parse_dedup_include_language(config_off.as_mapping().unwrap()),
        );
        let board = run(&default_off);
        assert_eq!(board.filtered_seen, 2);
        assert_eq!(board.accepted, 0);

        let request_local = filtered_board_result_with_context(
            "Acme".to_owned(),
            Feed::Remotive,
            FeedResult {
                jobs: jobs(),
                truncated: false,
                metadata: None,
            },
            &ScanFilters::default(),
            BoardFilterContext {
                title_filter: &title_filter,
                declared_fields: &["title".to_owned()],
                field_filters: &HashMap::new(),
                seen_urls: Some(&mut HashSet::new()),
                suppression: &ExploreDedup::default(),
            },
        );
        assert_eq!(request_local.filtered_duplicate_url, 0);
        assert_eq!(request_local.accepted, 2);
    }
}
