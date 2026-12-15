use std::{future::Future, time::Duration};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::AppState;

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_URL_UTF16_UNITS: usize = 8 * 1024;
const MAX_API_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const ASHBY_TIMEOUT: Duration = Duration::from_secs(20);
const GREENHOUSE_API_BASE: &str = "https://boards-api.greenhouse.io/v1/boards";
const USER_AGENT: &str =
    "Mozilla/5.0 (compatible; career-ops/1.0; +https://github.com/career-ops-hq/career-ops)";

static GREENHOUSE_JOB_PATH: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"^/([A-Za-z0-9._-]+)/jobs/([0-9]+)/?$")
        .expect("valid Greenhouse posting path expression")
});
static SMART_RECRUITERS_POSTING_PATH: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(
            r"(?i)^/([^/]+)/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[A-Za-z0-9]+)(?:-[^/]*)?/?$",
        )
        .expect("valid SmartRecruiters posting path expression")
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckRequest {
    url: String,
}

#[derive(Clone, Copy)]
enum Provider {
    Greenhouse,
    Lever,
    Workable,
    Ashby,
    SmartRecruiters,
    Workday,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Self::Greenhouse => "greenhouse",
            Self::Lever => "lever",
            Self::Workable => "workable",
            Self::Ashby => "ashby",
            Self::SmartRecruiters => "smartrecruiters",
            Self::Workday => "workday",
        }
    }
}

enum FollowUp {
    GreenhouseEmbed { job_id: String },
    WorkableShort { shortcode: String },
}

struct ApiTarget {
    provider: Provider,
    api_url: String,
    job_id: Option<String>,
    follow_up: Option<FollowUp>,
    read_body: bool,
    read_body_status: Option<u16>,
    timeout: Duration,
}

struct ApiRequest {
    url: String,
    read_body: bool,
    read_body_status: Option<u16>,
    timeout: Duration,
}

struct ApiResponse {
    status: u16,
    location: Option<String>,
    body: Option<Vec<u8>>,
}

pub async fn post(State(_state): State<AppState>, request: Request<Body>) -> Response {
    let body = match to_bytes(request.into_body(), MAX_REQUEST_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return input_error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
        }
    };
    let input: CheckRequest = match serde_json::from_slice(&body) {
        Ok(input) => input,
        Err(_) => return input_error(StatusCode::BAD_REQUEST, "url is required"),
    };
    if input.url.encode_utf16().count() > MAX_URL_UTF16_UNITS {
        return input_error(StatusCode::BAD_REQUEST, "url is too long");
    }

    Json(check_api(&input.url).await).into_response()
}

fn input_error(status: StatusCode, error: &'static str) -> Response {
    (status, Json(json!({"error": error}))).into_response()
}

async fn check_api(raw_url: &str) -> Value {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok();
    let Some(client) = client else {
        return api_unavailable(raw_url);
    };
    check_with_response(raw_url, move |api_request| {
        let client = client.clone();
        async move {
            let response = client
                .get(&api_request.url)
                .timeout(api_request.timeout)
                .header(reqwest::header::ACCEPT, "application/json")
                .header(reqwest::header::USER_AGENT, USER_AGENT)
                .send()
                .await
                .map_err(|_| ())?;
            let status = response.status().as_u16();
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = if api_request.read_body && api_request.read_body_status == Some(status) {
                read_bounded_body(response).await?
            } else {
                None
            };
            Ok(ApiResponse {
                status,
                location,
                body,
            })
        }
    })
    .await
}

async fn read_bounded_body(mut response: reqwest::Response) -> Result<Option<Vec<u8>>, ()> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if body.len().saturating_add(chunk.len()) > MAX_API_RESPONSE_BYTES {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

#[cfg(test)]
async fn check_with<F, Fut>(raw_url: &str, fetch: F) -> Value
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<u16, ()>>,
{
    let mut fetch = Some(fetch);
    check_with_response(raw_url, move |api_request| {
        let fetch = fetch
            .take()
            .expect("the status-only adapter makes one request");
        async move {
            fetch(api_request.url).await.map(|status| ApiResponse {
                status,
                location: None,
                body: None,
            })
        }
    })
    .await
}

async fn check_with_response<F, Fut>(raw_url: &str, mut fetch: F) -> Value
where
    F: FnMut(ApiRequest) -> Fut,
    Fut: Future<Output = Result<ApiResponse, ()>>,
{
    let Some(target) = resolve_api_target(raw_url) else {
        return json!({
            "provider": null,
            "result": "inconclusive",
            "code": "no_api_adapter",
            "reason": "No API liveness adapter matched this URL; browser verification is required",
            "fallbackRequired": true,
            "httpStatus": null
        });
    };
    let provider = target.provider;

    let response = match fetch(ApiRequest {
        url: target.api_url,
        read_body: target.read_body,
        read_body_status: target.read_body_status,
        timeout: target.timeout,
    })
    .await
    {
        Ok(response) => response,
        Err(()) => {
            return api_unavailable_for(provider);
        }
    };
    if let Some(follow_up) = target.follow_up {
        let detail_url = match (&follow_up, response.location.as_deref()) {
            (FollowUp::GreenhouseEmbed { job_id }, Some(location))
                if matches!(response.status, 301 | 302) =>
            {
                resolve_greenhouse_embed_redirect(location, job_id)
            }
            (FollowUp::WorkableShort { shortcode }, Some(location))
                if matches!(response.status, 301 | 302) =>
            {
                resolve_workable_short_redirect(location, shortcode)
            }
            _ => None,
        };
        let Some(detail_url) = detail_url else {
            let (code, reason) = if response.status == 301 || response.status == 302 {
                (
                    match &follow_up {
                        FollowUp::GreenhouseEmbed { .. } => "greenhouse_embed_untrusted_redirect",
                        FollowUp::WorkableShort { .. } => "workable_short_untrusted_redirect",
                    },
                    "ATS redirect did not identify a safe matching posting; browser verification is required",
                )
            } else {
                (
                    match &follow_up {
                        FollowUp::GreenhouseEmbed { .. } => "greenhouse_embed_no_redirect",
                        FollowUp::WorkableShort { .. } => "workable_short_no_redirect",
                    },
                    "ATS share URL did not redirect to a posting; browser verification is required",
                )
            };
            return api_result(
                provider,
                "inconclusive",
                code,
                reason,
                true,
                Some(response.status),
            );
        };
        let detail = match fetch(ApiRequest {
            url: detail_url,
            read_body: matches!(provider, Provider::Workable),
            read_body_status: Some(200),
            timeout: REQUEST_TIMEOUT,
        })
        .await
        {
            Ok(response) => response,
            Err(()) => return api_unavailable_for(provider),
        };
        return classify_status(
            provider,
            detail.status,
            detail.body.as_deref(),
            target.job_id.as_deref(),
        );
    }

    classify_status(
        provider,
        response.status,
        response.body.as_deref(),
        target.job_id.as_deref(),
    )
}

fn api_unavailable(raw_url: &str) -> Value {
    match resolve_api_target(raw_url) {
        Some(target) => api_unavailable_for(target.provider),
        None => json!({
            "provider": null,
            "result": "inconclusive",
            "code": "no_api_adapter",
            "reason": "No API liveness adapter matched this URL; browser verification is required",
            "fallbackRequired": true,
            "httpStatus": null
        }),
    }
}

fn api_unavailable_for(provider: Provider) -> Value {
    api_result(
        provider,
        "inconclusive",
        &format!("{}_api_unavailable", provider.name()),
        &format!(
            "{} API request failed; browser verification is required",
            provider.name()
        ),
        true,
        None,
    )
}

fn classify_status(
    provider: Provider,
    response: u16,
    body: Option<&[u8]>,
    job_id: Option<&str>,
) -> Value {
    match (provider, response) {
        (Provider::Greenhouse | Provider::Lever, 200) => api_result(
            provider,
            "active",
            &format!("{}_api_ok", provider.name()),
            "ATS API returns the posting (live)",
            false,
            Some(response),
        ),
        (Provider::Greenhouse | Provider::Workable | Provider::Workday, 404 | 410) => api_result(
            provider,
            "expired",
            &format!("{}_api_gone", provider.name()),
            &format!("ATS API {response} — posting removed"),
            false,
            Some(response),
        ),
        (Provider::Workable, 200) => classify_workable_body(body, response),
        (Provider::Ashby, 200) => classify_ashby_body(body, job_id, response),
        (Provider::SmartRecruiters, 200) => classify_smartrecruiters_body(body, job_id, response),
        (Provider::Workday, 200) => api_result(
            provider,
            "active",
            "workday_api_ok",
            "Workday CXS returns the posting (live)",
            false,
            Some(response),
        ),
        (Provider::Workday, 403) => classify_workday_body(body, response),
        _ => api_result(
            provider,
            "inconclusive",
            &format!("{}_api_inconclusive", provider.name()),
            &format!("ATS API {response} — browser verification is required"),
            true,
            Some(response),
        ),
    }
}

fn classify_workable_body(body: Option<&[u8]>, status: u16) -> Value {
    let Some(posting) = body.and_then(|body| serde_json::from_slice::<Value>(body).ok()) else {
        return api_result(
            Provider::Workable,
            "inconclusive",
            "workable_api_unreadable",
            "Workable returned an unreadable posting; browser verification is required",
            true,
            Some(status),
        );
    };
    if posting.is_null() || (!posting.is_object() && !posting.is_array()) {
        return api_result(
            Provider::Workable,
            "inconclusive",
            "workable_api_unreadable",
            "Workable returned an unreadable posting; browser verification is required",
            true,
            Some(status),
        );
    }
    if posting.get("state").and_then(Value::as_str) == Some("published") {
        return api_result(
            Provider::Workable,
            "active",
            "workable_api_published",
            "Workable reports the posting published (live)",
            false,
            Some(status),
        );
    }
    api_result(
        Provider::Workable,
        "inconclusive",
        "workable_state_unrecognized",
        "Workable returned an unrecognized posting state; this API rung cannot classify it",
        false,
        Some(status),
    )
}

fn classify_ashby_body(body: Option<&[u8]>, job_id: Option<&str>, status: u16) -> Value {
    let Some(board) = body.and_then(|body| serde_json::from_slice::<Value>(body).ok()) else {
        return api_result(
            Provider::Ashby,
            "inconclusive",
            "ashby_api_unreadable",
            "Ashby returned an unreadable job board; browser verification is required",
            true,
            Some(status),
        );
    };
    let Some(jobs) = board.get("jobs").and_then(Value::as_array) else {
        return api_result(
            Provider::Ashby,
            "inconclusive",
            "ashby_api_unreadable",
            "Ashby returned an unrecognized job board; browser verification is required",
            true,
            Some(status),
        );
    };
    let Some(job_id) = job_id else {
        return api_result(
            Provider::Ashby,
            "inconclusive",
            "ashby_api_unresolved",
            "Ashby posting ID was not resolved; browser verification is required",
            true,
            Some(status),
        );
    };
    let listed = jobs.iter().find(|job| {
        job.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case(job_id))
    });
    match listed {
        Some(job) if job.get("isListed") != Some(&Value::Bool(false)) => api_result(
            Provider::Ashby,
            "active",
            "ashby_api_ok",
            "Ashby posting is listed on the board (live)",
            false,
            Some(status),
        ),
        _ => api_result(
            Provider::Ashby,
            "expired",
            "ashby_api_unlisted",
            "Ashby posting is not listed on the board — removed or unlisted",
            false,
            Some(status),
        ),
    }
}

fn classify_smartrecruiters_body(
    body: Option<&[u8]>,
    requested_id: Option<&str>,
    status: u16,
) -> Value {
    let Some(posting) = body.and_then(|body| serde_json::from_slice::<Value>(body).ok()) else {
        return api_result(
            Provider::SmartRecruiters,
            "inconclusive",
            "smartrecruiters_api_unreadable",
            "SmartRecruiters returned an unreadable posting; browser verification is required",
            true,
            Some(status),
        );
    };
    let Some(requested_id) = requested_id else {
        return api_result(
            Provider::SmartRecruiters,
            "inconclusive",
            "smartrecruiters_api_unresolved",
            "SmartRecruiters posting ID was not resolved; browser verification is required",
            true,
            Some(status),
        );
    };
    let posting_id = posting.get("id").and_then(json_scalar_string);
    let posting_uuid = posting.get("uuid").and_then(json_scalar_string);
    let same_id = if requested_id.contains('-') {
        posting_uuid
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(requested_id))
            || posting_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(requested_id))
    } else {
        posting_id.as_deref() == Some(requested_id)
    };
    let Some(active) = posting.get("active").and_then(Value::as_bool) else {
        return api_result(
            Provider::SmartRecruiters,
            "inconclusive",
            "smartrecruiters_api_unrecognized",
            "SmartRecruiters response does not identify this posting's active state; browser verification is required",
            true,
            Some(status),
        );
    };
    if !same_id {
        return api_result(
            Provider::SmartRecruiters,
            "inconclusive",
            "smartrecruiters_api_id_mismatch",
            "SmartRecruiters response does not match the requested posting; browser verification is required",
            true,
            Some(status),
        );
    }
    if active {
        api_result(
            Provider::SmartRecruiters,
            "active",
            "smartrecruiters_api_active",
            "SmartRecruiters marks the posting active",
            false,
            Some(status),
        )
    } else {
        api_result(
            Provider::SmartRecruiters,
            "expired",
            "smartrecruiters_api_inactive",
            "SmartRecruiters marks the posting inactive",
            false,
            Some(status),
        )
    }
}

fn classify_workday_body(body: Option<&[u8]>, status: u16) -> Value {
    let withdrawn = body
        .and_then(|body| serde_json::from_slice::<Value>(body).ok())
        .is_some_and(|json| {
            json.get("httpStatus").and_then(Value::as_u64) == Some(403)
                && json.get("errorCode").and_then(Value::as_str) == Some("S22")
        });
    if withdrawn {
        api_result(
            Provider::Workday,
            "expired",
            "workday_api_withdrawn",
            "Workday CXS answers 403 S22 — posting withdrawn",
            false,
            Some(status),
        )
    } else {
        api_result(
            Provider::Workday,
            "inconclusive",
            "workday_api_inconclusive",
            "Workday CXS 403 did not identify a withdrawn posting; browser verification is required",
            true,
            Some(status),
        )
    }
}

fn json_scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

fn api_result(
    provider: Provider,
    result: &str,
    code: &str,
    reason: &str,
    fallback_required: bool,
    http_status: Option<u16>,
) -> Value {
    json!({
        "provider": provider.name(),
        "result": result,
        "code": code,
        "reason": reason,
        "fallbackRequired": fallback_required,
        "httpStatus": http_status
    })
}

fn resolve_api_target(raw_url: &str) -> Option<ApiTarget> {
    resolve_greenhouse(raw_url)
        .or_else(|| resolve_lever(raw_url))
        .or_else(|| resolve_workable(raw_url))
        .or_else(|| resolve_ashby(raw_url))
        .or_else(|| resolve_smartrecruiters(raw_url))
        .or_else(|| resolve_workday(raw_url))
        .or_else(|| resolve_greenhouse_embedded(raw_url))
}

fn valid_https_posting_url(raw_url: &str) -> Option<Url> {
    if raw_url.is_empty()
        || raw_url.trim() != raw_url
        || raw_url.bytes().any(|byte| byte <= b' ' || byte == b'\\')
        || raw_url.encode_utf16().count() > MAX_URL_UTF16_UNITS
    {
        return None;
    }

    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(url)
}

fn resolve_greenhouse(raw_url: &str) -> Option<ApiTarget> {
    let url = valid_https_posting_url(raw_url)?;
    if !matches!(
        url.host_str()?.to_ascii_lowercase().as_str(),
        "boards.greenhouse.io"
            | "boards.eu.greenhouse.io"
            | "job-boards.greenhouse.io"
            | "job-boards.eu.greenhouse.io"
    ) {
        return None;
    }

    let (board, job_id) = if let Some(captures) = GREENHOUSE_JOB_PATH.captures(url.path()) {
        let board = captures.get(1)?.as_str();
        let job_id = captures.get(2)?.as_str();
        if board.eq_ignore_ascii_case("embed") {
            return None;
        }
        (board.to_owned(), job_id.to_owned())
    } else {
        if !matches!(url.path(), "/embed/job_app" | "/embed/job_app/") {
            return None;
        }
        let query_value = |name: &str| {
            url.query_pairs()
                .find_map(|(key, value)| (key == name).then(|| value.into_owned()))
        };
        let board = query_value("for")?;
        let job_id = query_value("token")?;
        if !safe_ats_path_segment(&board)
            || board.eq_ignore_ascii_case("embed")
            || !job_id.bytes().all(|byte| byte.is_ascii_digit())
            || job_id.is_empty()
        {
            return None;
        }
        (board, job_id)
    };

    if !safe_ats_path_segment(&board) {
        return None;
    }

    Some(ApiTarget {
        provider: Provider::Greenhouse,
        api_url: format!("{GREENHOUSE_API_BASE}/{board}/jobs/{job_id}"),
        job_id: None,
        follow_up: None,
        read_body: false,
        read_body_status: None,
        timeout: REQUEST_TIMEOUT,
    })
}

fn resolve_greenhouse_embedded(raw_url: &str) -> Option<ApiTarget> {
    let url = Url::parse(raw_url).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let greenhouse_domain = host == "greenhouse.io" || host.ends_with(".greenhouse.io");
    let job_id = if is_greenhouse_board_host(&host) {
        if url.scheme() != "https" || !matches!(url.path(), "/embed/job_app" | "/embed/job_app/") {
            return None;
        }
        let has_board = url.query_pairs().any(|(key, _)| key == "for");
        if has_board {
            return None;
        }
        url.query_pairs()
            .find_map(|(key, value)| (key == "token").then(|| value.into_owned()))?
    } else {
        if greenhouse_domain {
            return None;
        }
        url.query_pairs()
            .find_map(|(key, value)| (key == "gh_jid").then(|| value.into_owned()))?
    };
    if job_id.is_empty() || !job_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(ApiTarget {
        provider: Provider::Greenhouse,
        api_url: format!("https://boards.greenhouse.io/embed/job_app?token={job_id}"),
        job_id: Some(job_id.clone()),
        follow_up: Some(FollowUp::GreenhouseEmbed { job_id }),
        read_body: false,
        read_body_status: None,
        timeout: REQUEST_TIMEOUT,
    })
}

fn is_greenhouse_board_host(host: &str) -> bool {
    matches!(
        host,
        "boards.greenhouse.io"
            | "boards.eu.greenhouse.io"
            | "job-boards.greenhouse.io"
            | "job-boards.eu.greenhouse.io"
    )
}

fn resolve_greenhouse_embed_redirect(location: &str, job_id: &str) -> Option<String> {
    let base = Url::parse("https://boards.greenhouse.io").ok()?;
    let target = base.join(location).ok()?;
    if target.scheme() != "https"
        || !target.username().is_empty()
        || target.password().is_some()
        || target.port().is_some()
    {
        return None;
    }
    let host = target.host_str()?.to_ascii_lowercase();
    if host != "greenhouse.io" && !host.ends_with(".greenhouse.io") {
        return None;
    }
    let board = target
        .query_pairs()
        .find_map(|(key, value)| (key == "for").then(|| value.into_owned()))?;
    let token = target
        .query_pairs()
        .find_map(|(key, value)| (key == "token").then(|| value.into_owned()))?;
    if token != job_id || !safe_ats_path_segment(&board) || board.contains('/') {
        return None;
    }
    Some(format!("{GREENHOUSE_API_BASE}/{board}/jobs/{job_id}"))
}

fn resolve_lever(raw_url: &str) -> Option<ApiTarget> {
    let url = valid_https_posting_url(raw_url)?;
    let api_host = match url.host_str()?.to_ascii_lowercase().as_str() {
        "jobs.lever.co" => "api.lever.co",
        "jobs.eu.lever.co" => "api.eu.lever.co",
        _ => return None,
    };

    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    if segments.last() == Some(&"apply") {
        segments.pop();
    }
    let [board, posting_id] = segments.as_slice() else {
        return None;
    };
    if !safe_ats_path_segment(board)
        || !safe_ats_path_segment(posting_id)
        || posting_id.eq_ignore_ascii_case("apply")
    {
        return None;
    }

    Some(ApiTarget {
        provider: Provider::Lever,
        api_url: format!("https://{api_host}/v0/postings/{board}/{posting_id}"),
        job_id: None,
        follow_up: None,
        read_body: false,
        read_body_status: None,
        timeout: REQUEST_TIMEOUT,
    })
}

fn resolve_workable(raw_url: &str) -> Option<ApiTarget> {
    let url = valid_https_posting_url(raw_url)?;
    if url.host_str()?.eq_ignore_ascii_case("apply.workable.com") {
        let mut segments = url.path_segments()?.collect::<Vec<_>>();
        if segments.last() == Some(&"") {
            segments.pop();
        }
        if segments.last() == Some(&"apply") {
            segments.pop();
            let share_shape = segments.len() == 2 && segments[0] == "j";
            let direct_shape = segments.len() == 3 && segments[1] == "j";
            if !share_shape && !direct_shape {
                return None;
            }
        }
        if let [account, kind, shortcode] = segments.as_slice()
            && *kind == "j"
        {
            if !safe_workable_account(account)
                || !safe_workable_shortcode(shortcode)
                || shortcode.eq_ignore_ascii_case("apply")
            {
                return None;
            }
            return Some(ApiTarget {
                provider: Provider::Workable,
                api_url: format!(
                    "https://apply.workable.com/api/v2/accounts/{account}/jobs/{shortcode}"
                ),
                job_id: None,
                follow_up: None,
                read_body: true,
                read_body_status: Some(200),
                timeout: REQUEST_TIMEOUT,
            });
        }
        if let [account, jobs, view, shortcode] = segments.as_slice()
            && *jobs == "jobs"
            && *view == "view"
        {
            if !safe_workable_account(account)
                || !safe_workable_shortcode(shortcode)
                || shortcode.eq_ignore_ascii_case("apply")
            {
                return None;
            }
            return Some(ApiTarget {
                provider: Provider::Workable,
                api_url: format!(
                    "https://apply.workable.com/api/v2/accounts/{account}/jobs/{shortcode}"
                ),
                job_id: None,
                follow_up: None,
                read_body: true,
                read_body_status: Some(200),
                timeout: REQUEST_TIMEOUT,
            });
        }
        if let [kind, shortcode] = segments.as_slice()
            && *kind == "j"
        {
            if !safe_workable_shortcode(shortcode) || shortcode.eq_ignore_ascii_case("apply") {
                return None;
            }
            return Some(ApiTarget {
                provider: Provider::Workable,
                api_url: format!("https://apply.workable.com/j/{shortcode}"),
                job_id: Some((*shortcode).to_owned()),
                follow_up: Some(FollowUp::WorkableShort {
                    shortcode: (*shortcode).to_owned(),
                }),
                read_body: false,
                read_body_status: None,
                timeout: REQUEST_TIMEOUT,
            });
        }
    }
    None
}

fn resolve_workable_short_redirect(location: &str, shortcode: &str) -> Option<String> {
    let base = Url::parse("https://apply.workable.com").ok()?;
    let target = base.join(location).ok()?;
    if target.scheme() != "https"
        || !target.username().is_empty()
        || target.password().is_some()
        || target.port().is_some()
        || !target
            .host_str()?
            .eq_ignore_ascii_case("apply.workable.com")
    {
        return None;
    }
    let mut segments = target.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let [account, kind, redirected_shortcode] = segments.as_slice() else {
        return None;
    };
    if *kind != "j" {
        return None;
    }
    if !safe_ats_path_segment(account)
        || !safe_workable_shortcode(redirected_shortcode)
        || *redirected_shortcode != shortcode
    {
        return None;
    }
    Some(format!(
        "https://apply.workable.com/api/v2/accounts/{account}/jobs/{shortcode}"
    ))
}

fn resolve_ashby(raw_url: &str) -> Option<ApiTarget> {
    let url = valid_https_posting_url(raw_url)?;
    if !url.host_str()?.eq_ignore_ascii_case("jobs.ashbyhq.com") {
        return None;
    }
    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    if segments.last() == Some(&"application") {
        segments.pop();
    }
    let [org, job_id] = segments.as_slice() else {
        return None;
    };
    if !safe_ats_path_segment(org) || !safe_ats_path_segment(job_id) {
        return None;
    }
    Some(ApiTarget {
        provider: Provider::Ashby,
        api_url: format!("https://api.ashbyhq.com/posting-api/job-board/{org}"),
        job_id: Some((*job_id).to_owned()),
        follow_up: None,
        read_body: true,
        read_body_status: Some(200),
        timeout: ASHBY_TIMEOUT,
    })
}

fn resolve_smartrecruiters(raw_url: &str) -> Option<ApiTarget> {
    let url = valid_https_posting_url(raw_url)?;
    if !url
        .host_str()?
        .eq_ignore_ascii_case("jobs.smartrecruiters.com")
    {
        return None;
    }
    let captures = SMART_RECRUITERS_POSTING_PATH.captures(url.path())?;
    let company = captures.get(1)?.as_str();
    let raw_id = captures.get(2)?.as_str();
    let posting_id = if raw_id.contains('-') {
        raw_id.to_ascii_lowercase()
    } else {
        raw_id.to_owned()
    };
    if !safe_ats_path_segment(company) || !safe_ats_path_segment(&posting_id) {
        return None;
    }
    Some(ApiTarget {
        provider: Provider::SmartRecruiters,
        api_url: format!(
            "https://api.smartrecruiters.com/v1/companies/{company}/postings/{posting_id}"
        ),
        job_id: Some(posting_id),
        follow_up: None,
        read_body: true,
        read_body_status: Some(200),
        timeout: REQUEST_TIMEOUT,
    })
}

fn resolve_workday(raw_url: &str) -> Option<ApiTarget> {
    let url = valid_https_posting_url(raw_url)?;
    let host = url.host_str()?.to_ascii_lowercase();
    let host_parts = host.split('.').collect::<Vec<_>>();
    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let (api_host, tenant, site, job_start, host_kind) = if host_parts.len() == 4
        && host_parts[2] == "myworkdayjobs"
        && host_parts[3] == "com"
        && safe_workday_identifier(host_parts[0])
        && host_parts[1].starts_with("wd")
        && safe_workday_identifier(host_parts[1])
    {
        let mut path_start = usize::from(
            segments
                .first()
                .is_some_and(|segment| is_workday_locale(segment)),
        );
        let site = *segments.get(path_start)?;
        path_start += 1;
        if segments.get(path_start) != Some(&"job") || !safe_workday_segment(site) {
            return None;
        }
        let job_start = path_start + 1;
        (
            format!("{}.{}.myworkdayjobs.com", host_parts[0], host_parts[1]),
            host_parts[0].to_owned(),
            site.to_owned(),
            job_start,
            "jobs",
        )
    } else if host_parts.len() == 3
        && host_parts[1] == "myworkdaysite"
        && host_parts[2] == "com"
        && host_parts[0].starts_with("wd")
        && safe_workday_identifier(host_parts[0])
    {
        let mut path_start = usize::from(
            segments
                .first()
                .is_some_and(|segment| is_workday_locale(segment)),
        );
        if segments.get(path_start) != Some(&"recruiting") {
            return None;
        }
        let tenant = *segments.get(path_start + 1)?;
        let site = *segments.get(path_start + 2)?;
        let job_marker = path_start + 3;
        path_start = job_marker + 1;
        if segments.get(job_marker) != Some(&"job")
            || !safe_workday_identifier(tenant)
            || !safe_workday_segment(site)
        {
            return None;
        }
        (
            format!("{}.myworkdaysite.com", host_parts[0]),
            tenant.to_ascii_lowercase(),
            site.to_owned(),
            path_start,
            "site",
        )
    } else {
        return None;
    };
    let job_path = segments.get(job_start..)?;
    if job_path.is_empty() || !job_path.iter().all(|segment| safe_workday_segment(segment)) {
        return None;
    }
    let job_path = job_path.join("/");
    let api_url = match host_kind {
        "jobs" => format!("https://{api_host}/wday/cxs/{tenant}/{site}/job/{job_path}"),
        "site" => format!("https://{api_host}/wday/cxs/{tenant}/{site}/job/{job_path}"),
        _ => return None,
    };
    Some(ApiTarget {
        provider: Provider::Workday,
        api_url,
        job_id: None,
        follow_up: None,
        read_body: true,
        read_body_status: Some(403),
        timeout: REQUEST_TIMEOUT,
    })
}

fn is_workday_locale(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 5
        && bytes[0].is_ascii_lowercase()
        && bytes[1].is_ascii_lowercase()
        && bytes[2] == b'-'
        && bytes[3].is_ascii_uppercase()
        && bytes[4].is_ascii_uppercase()
}

fn safe_workday_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn safe_workday_segment(value: &str) -> bool {
    !value.is_empty() && !value.contains("..") && {
        let bytes = value.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index..].starts_with(b"%20") {
                index += 3;
            } else if bytes[index].is_ascii_alphanumeric()
                || matches!(bytes[index], b'.' | b'_' | b'-')
            {
                index += 1;
            } else {
                return false;
            }
        }
        true
    }
}

fn safe_ats_path_segment(value: &str) -> bool {
    !value.is_empty()
        && !value.contains("..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn safe_workable_shortcode(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn safe_workable_account(value: &str) -> bool {
    safe_ats_path_segment(value) && !matches!(value.to_ascii_lowercase().as_str(), "j" | "api")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_399_resolves_direct_and_embedded_greenhouse_urls_to_fixed_api_host() {
        for (input, expected) in [
            (
                "https://boards.greenhouse.io/acme/jobs/12345?gh_src=tracking",
                "https://boards-api.greenhouse.io/v1/boards/acme/jobs/12345",
            ),
            (
                "https://boards.eu.greenhouse.io/acme-labs/jobs/987",
                "https://boards-api.greenhouse.io/v1/boards/acme-labs/jobs/987",
            ),
            (
                "https://job-boards.greenhouse.io/acme/jobs/6",
                "https://boards-api.greenhouse.io/v1/boards/acme/jobs/6",
            ),
            (
                "https://job-boards.eu.greenhouse.io/embed/job_app?for=acme&token=55",
                "https://boards-api.greenhouse.io/v1/boards/acme/jobs/55",
            ),
        ] {
            assert_eq!(
                resolve_greenhouse(input).map(|target| target.api_url),
                Some(expected.to_owned()),
                "{input}"
            );
        }
    }

    #[test]
    fn ac_399_rejects_non_greenhouse_and_unsafe_posting_urls() {
        for input in [
            "http://boards.greenhouse.io/acme/jobs/123",
            "https://boards.greenhouse.io.evil.test/acme/jobs/123",
            "https://sub.boards.greenhouse.io/acme/jobs/123",
            "https://boards.greenhouse.io:8443/acme/jobs/123",
            "https://user@boards.greenhouse.io/acme/jobs/123",
            "https://boards.greenhouse.io/acme/jobs/abc",
            "https://boards.greenhouse.io/embed/jobs/123",
            "https://boards.greenhouse.io/embed/job_app?for=acme%2Fother&token=123",
            "https://boards.greenhouse.io/acme/jobs/123/apply",
        ] {
            assert!(resolve_greenhouse(input).is_none(), "{input}");
        }
    }

    #[tokio::test]
    async fn ac_399_uses_fixed_api_target_and_maps_statuses_conservatively() {
        let direct = "https://boards.greenhouse.io/acme/jobs/123?source=listing";
        for status in [200, 404, 410, 301, 302, 429, 500] {
            let result = check_with(direct, |api_url| async move {
                assert_eq!(
                    api_url,
                    "https://boards-api.greenhouse.io/v1/boards/acme/jobs/123"
                );
                Ok(status)
            })
            .await;
            assert_eq!(result["httpStatus"], status, "{status}");
            match status {
                200 => {
                    assert_eq!(result["result"], "active");
                    assert_eq!(result["code"], "greenhouse_api_ok");
                    assert_eq!(result["fallbackRequired"], false);
                }
                404 | 410 => {
                    assert_eq!(result["result"], "expired");
                    assert_eq!(result["code"], "greenhouse_api_gone");
                    assert_eq!(result["fallbackRequired"], false);
                }
                _ => {
                    assert_eq!(result["result"], "inconclusive");
                    assert_eq!(result["fallbackRequired"], true);
                }
            }
        }

        let unavailable = check_with(direct, |_| async { Err(()) }).await;
        assert_eq!(unavailable["result"], "inconclusive");
        assert_eq!(unavailable["code"], "greenhouse_api_unavailable");
        assert_eq!(unavailable["httpStatus"], Value::Null);
        assert_eq!(unavailable["fallbackRequired"], true);
    }

    #[tokio::test]
    async fn ac_399_unknown_url_never_calls_the_provider_fetcher() {
        for url in [
            "https://jobs.example.test/1",
            "https://boards.greenhouse.io/acme/jobs/not-a-number",
        ] {
            let result = check_with(url, |_| async {
                panic!("unknown or malformed URLs must not produce an outbound request")
            })
            .await;
            assert_eq!(result["provider"], Value::Null);
            assert_eq!(result["result"], "inconclusive");
            assert_eq!(result["fallbackRequired"], true);
        }
    }

    #[tokio::test]
    async fn ac_400_resolves_us_eu_and_apply_lever_urls_to_fixed_api_targets() {
        for (input, expected) in [
            (
                "https://jobs.lever.co/acme/abc-123",
                "https://api.lever.co/v0/postings/acme/abc-123",
            ),
            (
                "https://jobs.eu.lever.co/acme/abc-123/apply",
                "https://api.eu.lever.co/v0/postings/acme/abc-123",
            ),
        ] {
            let result = check_with(input, |api_url| async move {
                assert_eq!(api_url, expected);
                Ok(200)
            })
            .await;
            assert_eq!(result["provider"], "lever");
            assert_eq!(result["result"], "active");
            assert_eq!(result["fallbackRequired"], false);
        }
    }

    #[tokio::test]
    async fn ac_400_keeps_lever_404_410_and_transport_failures_inconclusive() {
        for status in [404, 410, 429, 500] {
            let result = check_with("https://jobs.lever.co/acme/abc-123", |api_url| async move {
                assert_eq!(api_url, "https://api.lever.co/v0/postings/acme/abc-123");
                Ok(status)
            })
            .await;
            assert_eq!(result["provider"], "lever", "{status}");
            assert_eq!(result["result"], "inconclusive", "{status}");
            assert_eq!(result["fallbackRequired"], true, "{status}");
            assert_eq!(result["httpStatus"], status, "{status}");
        }

        let failed = check_with("https://jobs.lever.co/acme/abc-123", |_| async { Err(()) }).await;
        assert_eq!(failed["provider"], "lever");
        assert_eq!(failed["result"], "inconclusive");
        assert_eq!(failed["fallbackRequired"], true);
    }

    #[tokio::test]
    async fn ac_400_rejects_noncanonical_lever_urls_without_an_outbound_request() {
        for url in [
            "http://jobs.lever.co/acme/abc-123",
            "https://jobs.lever.co.evil.test/acme/abc-123",
            "https://jobs.lever.co/acme/abc%2F123",
            "https://jobs.lever.co/acme/apply",
            "https://jobs.lever.co/acme/abc-123/extra",
        ] {
            let result = check_with(url, |_| async {
                panic!("invalid Lever URLs must not produce an outbound request")
            })
            .await;
            assert_eq!(result["provider"], Value::Null, "{url}");
            assert_eq!(result["result"], "inconclusive", "{url}");
            assert_eq!(result["fallbackRequired"], true, "{url}");
        }
    }
}
