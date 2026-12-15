use regex::Regex;
use serde_json::Value;
use std::{
    sync::LazyLock,
    time::{SystemTime, UNIX_EPOCH},
};
use url::Url;

const GREENHOUSE_HOSTS: &[&str] = &[
    "boards.greenhouse.io",
    "boards.eu.greenhouse.io",
    "job-boards.greenhouse.io",
    "job-boards.eu.greenhouse.io",
];
const LEVER_HOSTS: &[&str] = &["jobs.lever.co", "jobs.eu.lever.co"];
static WORKABLE_CHROME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)<nav\b[^>]*>.*?</nav\s*>|<header\b[^>]*>.*?</header\s*>|<footer\b[^>]*>.*?</footer\s*>",
    )
    .expect("valid Workable chrome expression")
});
static HIMALAYAS_CHALLENGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)cf-chl-|/cdn-cgi/challenge-platform|enable javascript and cookies|<title>\s*just a moment")
        .expect("valid Himalayas challenge expression")
});
static HIMALAYAS_JSON_CONTENT_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^application/(?:[a-z0-9.+-]+\+)?json(?:\s*;|$)")
        .expect("valid Himalayas JSON content-type expression")
});
static HIMALAYAS_TITLE_WALL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:just a moment|access denied|sign in|log in|forbidden)\b")
        .expect("valid Himalayas title wall expression")
});
static HIMALAYAS_SCRIPT_STYLE_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<(script|style)\b[^>]*>")
        .expect("valid Himalayas script/style opener expression")
});
static JD_HTML_COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("valid JD HTML comment expression"));
static JD_HTML_SCRIPT_STYLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>|<style\b[^>]*>.*?</style\s*>")
        .expect("valid JD HTML script/style expression")
});
static JD_HTML_BR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>").expect("valid JD HTML br expression"));
static JD_HTML_LI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<li\b[^>]*>").expect("valid JD HTML li expression"));
static JD_HTML_BLOCK_END_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</(p|div|ul|ol|h[1-6]|tr|section|article|blockquote)\s*>")
        .expect("valid JD HTML block-end expression")
});
static JD_HTML_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<[a-z/!?](?:[^<>\"']|\"[^\"]*\"|'[^']*')*>"#)
        .expect("valid JD HTML tag expression")
});
static JD_HTML_HORIZONTAL_SPACE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ \t\x{00a0}]+").expect("valid JD HTML horizontal-space expression")
});
static JD_HTML_NEWLINE_SPACE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ \t\x{00a0}]*\n[ \t\x{00a0}]*").expect("valid JD HTML newline-space expression")
});
static JD_HTML_MANY_NEWLINES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid JD HTML newline expression"));
static HIREHIVE_NUMBER_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/job/([0-9]+)(?:/[^/]*)?/?$").expect("valid HireHive numeric path expression")
});
static HIREHIVE_SLUG_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/[^/]*-([A-Za-z0-9]+)/?$").expect("valid HireHive slug path expression")
});
static ULTIPRO_HOST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^recruiting[0-9]*\.ultipro\.(?:com|ca)$")
        .expect("valid UltiPro host expression")
});
static ZOHO_HOST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[a-z0-9][a-z0-9-]*\.zohorecruit\.(?:com|ca|eu|in|com\.au|jp|sa|com\.cn)$")
        .expect("valid Zoho Recruit host expression")
});
static ZOHO_POSTING_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/jobs/([^/]+)/([0-9]+)(?:/[^/]*)?/?$")
        .expect("valid Zoho Recruit posting path expression")
});
static ZOHO_JOBS_ASSIGNMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)\bjobs\s*=\s*JSON\.parse\(\s*'((?:[^'\\]|\\[\s\S])*)'\s*\)")
        .expect("valid Zoho Recruit record assignment expression")
});

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JdProvider {
    Greenhouse,
    GreenhouseEmbedded,
    Lever,
    Ashby,
    Workday,
    SmartRecruiters,
    Workable,
    WorkableShort,
    BambooHr,
    Himalayas,
    Hibob,
    HireHive,
    UltiPro,
    ZohoRecruit,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JdRequest {
    pub(crate) provider: JdProvider,
    pub(crate) api_url: String,
    pub(crate) job_id: Option<String>,
}

impl JdProvider {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Greenhouse => "greenhouse",
            Self::GreenhouseEmbedded => "greenhouse-embedded",
            Self::Lever => "lever",
            Self::Ashby => "ashby",
            Self::Workday => "workday",
            Self::SmartRecruiters => "smartrecruiters",
            Self::Workable => "workable",
            Self::WorkableShort => "workable-short",
            Self::BambooHr => "bamboohr",
            Self::Himalayas => "himalayas",
            Self::Hibob => "hibob",
            Self::HireHive => "hirehive",
            Self::UltiPro => "ultipro",
            Self::ZohoRecruit => "zoho-recruit",
        }
    }
}

/// Resolve the supported full-JD routes to fixed public API hosts.
pub(crate) fn resolve_jd_request(raw_url: &str) -> Option<JdRequest> {
    if let Some(api_url) = himalayas_api_url(raw_url) {
        let job_id = Url::parse(raw_url)
            .ok()?
            .path_segments()?
            .nth(3)?
            .to_owned();
        return Some(JdRequest {
            provider: JdProvider::Himalayas,
            api_url,
            job_id: Some(job_id),
        });
    }

    if let Some((api_url, job_id)) = bamboohr_request(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::BambooHr,
            api_url,
            job_id: Some(job_id),
        });
    }

    if let Some((api_url, job_id)) = hibob_request(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::Hibob,
            api_url,
            job_id: Some(job_id),
        });
    }

    if let Some((api_url, job_id)) = hirehive_request(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::HireHive,
            api_url,
            job_id: Some(job_id),
        });
    }

    if let Some((api_url, job_id)) = ultipro_request(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::UltiPro,
            api_url,
            job_id: Some(job_id),
        });
    }

    if let Some((api_url, job_id)) = zoho_recruit_request(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::ZohoRecruit,
            api_url,
            job_id: Some(job_id),
        });
    }

    if let Some((api_url, job_id)) = greenhouse_embedded_request(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::GreenhouseEmbedded,
            api_url,
            job_id: Some(job_id),
        });
    }

    if let Some(api_url) = greenhouse_api_url(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::Greenhouse,
            api_url,
            job_id: None,
        });
    }

    if let Some(api_url) = workday_api_url(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::Workday,
            api_url,
            job_id: None,
        });
    }

    if let Some(api_url) = smartrecruiters_api_url(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::SmartRecruiters,
            api_url,
            job_id: None,
        });
    }

    if let Some((api_url, shortcode)) = workable_request(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::Workable,
            api_url,
            job_id: Some(shortcode),
        });
    }

    if let Some((api_url, shortcode)) = workable_short_request(raw_url) {
        return Some(JdRequest {
            provider: JdProvider::WorkableShort,
            api_url,
            job_id: Some(shortcode),
        });
    }

    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    match host {
        host if LEVER_HOSTS.contains(&host) => {
            let (board, job_id) = match segments.as_slice() {
                [board, job_id] => (*board, *job_id),
                [board, job_id, "apply"] => (*board, *job_id),
                _ => return None,
            };
            if !safe_segment(board) || !safe_segment(job_id) || job_id.eq_ignore_ascii_case("apply")
            {
                return None;
            }
            let api_host = if host == "jobs.eu.lever.co" {
                "api.eu.lever.co"
            } else {
                "api.lever.co"
            };
            Some(JdRequest {
                provider: JdProvider::Lever,
                api_url: format!("https://{api_host}/v0/postings/{board}/{job_id}"),
                job_id: None,
            })
        }
        "jobs.ashbyhq.com" => {
            let (board, job_id) = match segments.as_slice() {
                [board, job_id] => (*board, *job_id),
                [board, job_id, "application"] => (*board, *job_id),
                _ => return None,
            };
            if !safe_segment(board) || !safe_segment(job_id) {
                return None;
            }
            Some(JdRequest {
                provider: JdProvider::Ashby,
                api_url: format!("https://api.ashbyhq.com/posting-api/job-board/{board}"),
                job_id: Some(job_id.to_owned()),
            })
        }
        _ => None,
    }
}

fn bamboohr_request(raw_url: &str) -> Option<(String, String)> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let tenant = host.strip_suffix(".bamboohr.com")?;
    if tenant.contains('.')
        || tenant.is_empty()
        || !tenant.as_bytes()[0].is_ascii_alphanumeric()
        || !tenant
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    let segments = url.path_segments()?.collect::<Vec<_>>();
    let job_id = match segments.as_slice() {
        ["careers", job_id] | ["careers", job_id, ""] => *job_id,
        _ => return None,
    };
    if job_id.is_empty() || !job_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((
        format!("https://{tenant}.bamboohr.com/careers/{job_id}/detail"),
        job_id.to_owned(),
    ))
}

fn hibob_request(raw_url: &str) -> Option<(String, String)> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let tenant = host.strip_suffix(".careers.hibob.com")?;
    if !safe_hibob_tenant(tenant) {
        return None;
    }
    let segments = url.path_segments()?.collect::<Vec<_>>();
    let job_id = match segments.as_slice() {
        ["jobs", job_id]
        | ["jobs", job_id, ""]
        | ["jobs", job_id, "apply"]
        | ["jobs", job_id, "apply", ""] => *job_id,
        _ => return None,
    };
    if !safe_hibob_uuid(job_id) {
        return None;
    }
    Some((
        format!("https://{tenant}.careers.hibob.com/api/job-ad/{job_id}/application-form"),
        job_id.to_owned(),
    ))
}

pub(crate) fn hibob_api_tenant(raw_url: &str) -> Option<String> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let tenant = host.strip_suffix(".careers.hibob.com")?;
    if !safe_hibob_tenant(tenant) {
        return None;
    }
    let segments = url.path_segments()?.collect::<Vec<_>>();
    matches!(segments.as_slice(), ["api", "job-ad", job_id, "application-form"] if safe_hibob_uuid(job_id))
        .then(|| tenant.to_owned())
}

fn safe_hibob_tenant(tenant: &str) -> bool {
    let bytes = tenant.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && (bytes[bytes.len() - 1].is_ascii_lowercase() || bytes[bytes.len() - 1].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn safe_hibob_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23]
            .into_iter()
            .all(|index| bytes[index] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| [8, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
}

fn hirehive_request(raw_url: &str) -> Option<(String, String)> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let tenant = url.host_str()?.strip_suffix(".hirehive.com")?;
    if !safe_hirehive_tenant(tenant) {
        return None;
    }
    let (version, id) = if let Some(captures) = HIREHIVE_NUMBER_PATH_RE.captures(url.path()) {
        ("v1", captures.get(1)?.as_str().to_owned())
    } else {
        let captures = HIREHIVE_SLUG_PATH_RE.captures(url.path())?;
        ("v2", format!("job_{}", captures.get(1)?.as_str()))
    };
    Some((
        format!("https://{tenant}.hirehive.com/api/{version}/jobs/{id}"),
        id,
    ))
}

fn safe_hirehive_tenant(tenant: &str) -> bool {
    const VENDOR_LABELS: &[&str] = &["www", "app", "accounts", "apply"];
    let bytes = tenant.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && (bytes[bytes.len() - 1].is_ascii_lowercase() || bytes[bytes.len() - 1].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        && !VENDOR_LABELS.contains(&tenant)
}

fn ultipro_request(raw_url: &str) -> Option<(String, String)> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !ULTIPRO_HOST_RE.is_match(url.host_str()?)
    {
        return None;
    }
    let segments = url.path_segments()?.collect::<Vec<_>>();
    let segments = if segments.last() == Some(&"") {
        &segments[..segments.len() - 1]
    } else {
        segments.as_slice()
    };
    let [tenant, "JobBoard", board_id, "OpportunityDetail"] = segments else {
        return None;
    };
    if tenant.is_empty() || board_id.is_empty() {
        return None;
    }
    let id = url
        .query_pairs()
        .find(|(key, _)| key == "opportunityId")
        .map(|(_, value)| value.into_owned())?;
    if !safe_hibob_uuid(&id) {
        return None;
    }
    let host = url.host_str()?;
    let id = id.to_ascii_lowercase();
    Some((
        format!("https://{host}/{tenant}/JobBoard/{board_id}/OpportunityDetail?opportunityId={id}"),
        id,
    ))
}

fn ultipro_detail_url(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query_pairs().count() != 1
        || url.fragment().is_some()
        || !ULTIPRO_HOST_RE.is_match(url.host_str().unwrap_or_default())
    {
        return false;
    }
    let segments = url
        .path_segments()
        .map(|segments| segments.collect::<Vec<_>>())
        .unwrap_or_default();
    let [tenant, "JobBoard", board_id, "OpportunityDetail"] = segments.as_slice() else {
        return false;
    };
    let id = url
        .query_pairs()
        .find(|(key, _)| key == "opportunityId")
        .map(|(_, value)| value.into_owned());
    !tenant.is_empty() && !board_id.is_empty() && id.as_deref().is_some_and(safe_hibob_uuid)
}

fn zoho_recruit_request(raw_url: &str) -> Option<(String, String)> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !ZOHO_HOST_RE.is_match(url.host_str()?)
    {
        return None;
    }
    let captures = ZOHO_POSTING_PATH_RE.captures(url.path())?;
    let portal = captures.get(1)?.as_str();
    let id = captures.get(2)?.as_str();
    Some((
        format!("https://{}/jobs/{portal}/{id}", url.host_str()?),
        id.to_owned(),
    ))
}

fn zoho_recruit_detail_url(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !ZOHO_HOST_RE.is_match(url.host_str().unwrap_or_default())
    {
        return false;
    }
    let Some(segments) = url.path_segments() else {
        return false;
    };
    let segments = segments.collect::<Vec<_>>();
    matches!(segments.as_slice(), ["jobs", portal, id] if !portal.is_empty() && !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(crate) fn hirehive_api_request(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some(tenant) = url
        .host_str()
        .and_then(|host| host.strip_suffix(".hirehive.com"))
    else {
        return false;
    };
    if !safe_hirehive_tenant(tenant) {
        return false;
    }
    let Some(segments) = url.path_segments() else {
        return false;
    };
    let segments = segments.collect::<Vec<_>>();
    match segments.as_slice() {
        ["api", "v1", "jobs", id] => !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()),
        ["api", "v2", "jobs", id] => id.strip_prefix("job_").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }),
        _ => false,
    }
}

fn himalayas_api_url(raw_url: &str) -> Option<String> {
    if raw_url.encode_utf16().count() > 8192
        || raw_url.trim() != raw_url
        || raw_url.bytes().any(|byte| byte <= b' ' || byte == b'\\')
    {
        return None;
    }
    let raw_path = raw_url.split(['?', '#']).next()?;
    if raw_path.split('/').any(|segment| {
        matches!(segment, "." | "..") || segment.to_ascii_lowercase().contains("%2e")
    }) {
        return None;
    }
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.host_str()? != "himalayas.app"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query_pairs().any(|(key, _)| {
            !key.strip_prefix("utm_").is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            })
        })
    {
        return None;
    }
    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let ["companies", company, "jobs", job] = segments.as_slice() else {
        return None;
    };
    if !safe_himalayas_slug(company) || !safe_himalayas_slug(job) {
        return None;
    }
    Some(format!(
        "https://himalayas.app/jobs/api/companies/{company}/jobs/{job}"
    ))
}

fn safe_himalayas_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 256
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn greenhouse_embedded_request(raw_url: &str) -> Option<(String, String)> {
    let url = Url::parse(raw_url).ok()?;
    let host = url.host_str().unwrap_or_default();
    let is_greenhouse_board = GREENHOUSE_HOSTS.contains(&host);
    let job_id = if is_greenhouse_board {
        if url.scheme() != "https"
            || !matches!(url.path(), "/embed/job_app" | "/embed/job_app/")
            || url.query_pairs().any(|(key, _)| key == "for")
        {
            return None;
        }
        url.query_pairs()
            .find(|(key, _)| key == "token")
            .map(|(_, value)| value.into_owned())?
    } else {
        if is_greenhouse_owned_host(host) {
            return None;
        }
        url.query_pairs()
            .find(|(key, _)| key == "gh_jid")
            .map(|(_, value)| value.into_owned())?
    };
    if job_id.is_empty() || !job_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((
        format!("https://boards.greenhouse.io/embed/job_app?token={job_id}"),
        job_id,
    ))
}

fn is_greenhouse_owned_host(host: &str) -> bool {
    host == "greenhouse.io" || host.ends_with(".greenhouse.io")
}

pub(crate) fn greenhouse_embed_redirect_api_url(
    embed_url: &str,
    job_id: &str,
    location: &str,
) -> Option<String> {
    if job_id.is_empty() || !job_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let base = Url::parse(embed_url).ok()?;
    let target = base.join(location).ok()?;
    if target.scheme() != "https" || !is_greenhouse_owned_host(target.host_str()?) {
        return None;
    }
    let board = target
        .query_pairs()
        .find(|(key, _)| key == "for")
        .map(|(_, value)| value.into_owned())?;
    let redirected_id = target
        .query_pairs()
        .find(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())?;
    if redirected_id != job_id || !safe_segment(&board) || board.contains('/') {
        return None;
    }
    Some(format!(
        "https://boards-api.greenhouse.io/v1/boards/{board}/jobs/{job_id}?content=true"
    ))
}

pub(crate) fn provider_response_limit(raw_url: &str) -> Option<usize> {
    const BAMBOOHR_RESPONSE_LIMIT: usize = 1024 * 1024;
    const HIMALAYAS_RESPONSE_LIMIT: usize = 1024 * 1024;
    const HIBOB_RESPONSE_LIMIT: usize = 10 * 1024 * 1024;
    const HIREHIVE_RESPONSE_LIMIT: usize = 10 * 1024 * 1024;
    const ULTIPRO_RESPONSE_LIMIT: usize = 10 * 1024 * 1024;
    const ZOHO_RECRUIT_RESPONSE_LIMIT: usize = 10 * 1024 * 1024;

    if himalayas_api_request(raw_url) {
        return Some(HIMALAYAS_RESPONSE_LIMIT);
    }
    if hibob_api_tenant(raw_url).is_some() {
        return Some(HIBOB_RESPONSE_LIMIT);
    }
    if hirehive_api_request(raw_url) {
        return Some(HIREHIVE_RESPONSE_LIMIT);
    }
    if ultipro_detail_url(raw_url) {
        return Some(ULTIPRO_RESPONSE_LIMIT);
    }
    if zoho_recruit_detail_url(raw_url) {
        return Some(ZOHO_RECRUIT_RESPONSE_LIMIT);
    }

    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let tenant = url.host_str()?.strip_suffix(".bamboohr.com")?;
    if tenant.contains('.')
        || tenant.is_empty()
        || !tenant.as_bytes()[0].is_ascii_alphanumeric()
        || !tenant
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    let segments = url.path_segments()?.collect::<Vec<_>>();
    if matches!(segments.as_slice(), ["careers", job_id, "detail"] if !job_id.is_empty() && job_id.bytes().all(|byte| byte.is_ascii_digit()))
    {
        Some(BAMBOOHR_RESPONSE_LIMIT)
    } else {
        None
    }
}

fn himalayas_api_request(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    if url.scheme() != "https"
        || url.host_str() != Some("himalayas.app")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
    {
        return false;
    }
    let Some(segments) = url.path_segments() else {
        return false;
    };
    matches!(segments.collect::<Vec<_>>().as_slice(), ["jobs", "api", "companies", company, "jobs", job]
        if safe_himalayas_slug(company) && safe_himalayas_slug(job))
}

fn safe_segment(value: &str) -> bool {
    if value.is_empty() || value.contains("..") {
        return false;
    }
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'.' | b'_' | b'-') {
            index += 1;
        } else if bytes.get(index..index + 3) == Some(b"%20") {
            index += 3;
        } else {
            return false;
        }
    }
    true
}

fn workday_locale(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 5
        && bytes[0].is_ascii_lowercase()
        && bytes[1].is_ascii_lowercase()
        && bytes[2] == b'-'
        && bytes[3].is_ascii_uppercase()
        && bytes[4].is_ascii_uppercase()
}

/// Resolve the same per-posting Workday CXS routes as `workdayCxsUrl`.
/// The API host is derived only from validated tenant, shard, and path parts.
fn workday_api_url(raw_url: &str) -> Option<String> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }

    if let Some(host) = host.strip_suffix(".myworkdayjobs.com") {
        let (tenant, shard) = host.split_once('.')?;
        if shard.contains('.')
            || !shard.starts_with("wd")
            || !safe_workday_host_label(tenant)
            || !safe_workday_host_label(shard)
        {
            return None;
        }
        let (site, job_path) = parse_workdayjobs_route(&segments)?;
        Some(format!(
            "https://{tenant}.{shard}.myworkdayjobs.com/wday/cxs/{tenant}/{site}/job/{job_path}"
        ))
    } else if let Some(shard) = host.strip_suffix(".myworkdaysite.com") {
        if shard.contains('.') || !shard.starts_with("wd") || !safe_workday_host_label(shard) {
            return None;
        }
        let (tenant, site, job_path) = parse_workdaysite_route(&segments)?;
        Some(format!(
            "https://{shard}.myworkdaysite.com/wday/cxs/{tenant}/{site}/job/{job_path}"
        ))
    } else {
        None
    }
}

fn parse_workdayjobs_route<'a>(segments: &[&'a str]) -> Option<(&'a str, String)> {
    let offset = usize::from(
        segments
            .first()
            .is_some_and(|segment| workday_locale(segment)),
    );
    let site = *segments.get(offset)?;
    if !safe_segment(site) || segments.get(offset + 1)? != &"job" {
        return None;
    }
    let job_path = segments.get(offset + 2..)?.join("/");
    if job_path.is_empty() || !job_path.split('/').all(safe_segment) {
        return None;
    }
    Some((site, job_path))
}

fn parse_workdaysite_route<'a>(segments: &[&'a str]) -> Option<(String, &'a str, String)> {
    let offset = usize::from(
        segments
            .first()
            .is_some_and(|segment| workday_locale(segment)),
    );
    if segments.get(offset)? != &"recruiting" {
        return None;
    }
    let tenant = *segments.get(offset + 1)?;
    let site = *segments.get(offset + 2)?;
    if !safe_segment(tenant) || !safe_segment(site) || segments.get(offset + 3)? != &"job" {
        return None;
    }
    let job_path = segments.get(offset + 4..)?.join("/");
    if job_path.is_empty() || !job_path.split('/').all(safe_segment) {
        return None;
    }
    Some((tenant.to_lowercase(), site, job_path))
}

fn safe_workday_host_label(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// SmartRecruiters job pages may add a title slug after the posting id; only
/// the id is sent to its fixed public per-posting API.
fn smartrecruiters_api_url(raw_url: &str) -> Option<String> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" || url.host_str()? != "jobs.smartrecruiters.com" {
        return None;
    }
    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let [company, posting] = segments.as_slice() else {
        return None;
    };
    if !safe_segment(company) {
        return None;
    }
    let (id, uuid) = smartrecruiters_posting_id(posting)?;
    if !safe_segment(id) {
        return None;
    }
    let id = if uuid {
        id.to_ascii_lowercase()
    } else {
        id.to_owned()
    };
    Some(format!(
        "https://api.smartrecruiters.com/v1/companies/{company}/postings/{id}"
    ))
}

fn smartrecruiters_posting_id(segment: &str) -> Option<(&str, bool)> {
    if segment.len() >= 36 {
        let candidate = segment.get(..36)?;
        let suffix = segment.get(36..)?;
        if smartrecruiters_uuid(candidate) && (suffix.is_empty() || suffix.starts_with('-')) {
            return Some((candidate, true));
        }
    }
    let length = segment
        .bytes()
        .take_while(u8::is_ascii_alphanumeric)
        .count();
    let id = segment.get(..length)?;
    let suffix = segment.get(length..)?;
    (!id.is_empty() && (suffix.is_empty() || suffix.starts_with('-'))).then_some((id, false))
}

fn smartrecruiters_uuid(value: &str) -> bool {
    if value.len() != 36 {
        return false;
    }
    value.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

fn workable_request(raw_url: &str) -> Option<(String, String)> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" || url.host_str()? != "apply.workable.com" {
        return None;
    }
    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let (account, shortcode) = match segments.as_slice() {
        [account, "j", shortcode] | [account, "j", shortcode, "apply"] => (*account, *shortcode),
        [account, "jobs", "view", shortcode] => (*account, *shortcode),
        _ => return None,
    };
    if matches!(account.to_ascii_lowercase().as_str(), "j" | "api")
        || shortcode.eq_ignore_ascii_case("apply")
        || !safe_segment(account)
        || !safe_workable_segment(shortcode)
    {
        return None;
    }
    Some((
        format!("https://apply.workable.com/api/v2/accounts/{account}/jobs/{shortcode}"),
        shortcode.to_owned(),
    ))
}

fn safe_workable_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn workable_short_request(raw_url: &str) -> Option<(String, String)> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" || url.host_str()? != "apply.workable.com" {
        return None;
    }
    let mut segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let shortcode = match segments.as_slice() {
        ["j", shortcode] | ["j", shortcode, "apply"] => *shortcode,
        _ => return None,
    };
    if shortcode.eq_ignore_ascii_case("apply") || !safe_workable_segment(shortcode) {
        return None;
    }
    Some((
        format!("https://apply.workable.com/j/{shortcode}"),
        shortcode.to_owned(),
    ))
}

pub(crate) fn workable_redirect_api_url(
    share_url: &str,
    shortcode: &str,
    location: &str,
) -> Option<String> {
    if !safe_workable_segment(shortcode) {
        return None;
    }
    let base = Url::parse(share_url).ok()?;
    let target = base.join(location).ok()?;
    if target.scheme() != "https" || target.host_str()? != "apply.workable.com" {
        return None;
    }
    let mut segments = target.path_segments()?.collect::<Vec<_>>();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let [account, "j", redirected_shortcode] = segments.as_slice() else {
        return None;
    };
    if *redirected_shortcode != shortcode || !safe_segment(account) {
        return None;
    }
    Some(format!(
        "https://apply.workable.com/api/v2/accounts/{account}/jobs/{shortcode}"
    ))
}

/// Resolve canonical and board-embedded Greenhouse job URLs to the fixed API host.
/// The returned URL never contains user-provided hosts or path separators.
pub(crate) fn greenhouse_api_url(raw_url: &str) -> Option<String> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !GREENHOUSE_HOSTS.contains(&url.host_str()?)
    {
        return None;
    }
    if matches!(url.path(), "/embed/job_app" | "/embed/job_app/") {
        let board = url
            .query_pairs()
            .find(|(key, _)| key == "for")
            .map(|(_, value)| value.into_owned())?;
        let job_id = url
            .query_pairs()
            .find(|(key, _)| key == "token")
            .map(|(_, value)| value.into_owned())?;
        if !safe_segment(&board)
            || !job_id.bytes().all(|byte| byte.is_ascii_digit())
            || job_id.is_empty()
        {
            return None;
        }
        return Some(format!(
            "https://boards-api.greenhouse.io/v1/boards/{board}/jobs/{job_id}?content=true"
        ));
    }
    let mut segments = url.path_segments()?;
    let board = segments.next()?;
    if segments.next()? != "jobs" {
        return None;
    }
    let id = segments.next()?;
    if segments.next().is_some_and(|segment| !segment.is_empty()) {
        return None;
    }
    if board.is_empty()
        || matches!(board, "." | "..")
        || !board
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        || id.is_empty()
        || !id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(format!(
        "https://boards-api.greenhouse.io/v1/boards/{board}/jobs/{id}?content=true"
    ))
}

/// Return the posting's raw HTML body for the shared JD parser.
pub(crate) fn greenhouse_description(value: &Value) -> Option<String> {
    let description = value.get("content")?.as_str()?.trim();
    (!description.is_empty())
        .then(|| crate::experience_filter::normalize_description(description))
        .filter(|text| !text.trim().is_empty())
}

/// Normalize a supported ATS response to the text consumed by the experience parser.
pub(crate) fn description_for(request: &JdRequest, value: &Value) -> Option<String> {
    description_for_with_text_cap(request, value, None)
}

/// Normalize a known ATS result with the caller's text cap. The keyword-match
/// CLI supplies a 20,000 UTF-16-unit cap, while scan experience enrichment
/// retains each provider's existing cap.
pub(crate) fn description_for_with_text_cap(
    request: &JdRequest,
    value: &Value,
    text_cap: Option<usize>,
) -> Option<String> {
    let text = match request.provider {
        JdProvider::Greenhouse | JdProvider::GreenhouseEmbedded => {
            let text = greenhouse_description(value)?;
            return Some(match text_cap {
                Some(cap) => compact_jd_text(&text, cap),
                None => text,
            });
        }
        JdProvider::Lever => lever_description(value)?,
        JdProvider::Ashby => ashby_description(value, request.job_id.as_deref()?)?,
        JdProvider::Workday => workday_description(value)?,
        JdProvider::SmartRecruiters => smartrecruiters_description(value)?,
        JdProvider::Workable | JdProvider::WorkableShort => {
            workable_description(value, request.job_id.as_deref()?)?
        }
        JdProvider::BambooHr => bamboohr_description(request, value)?,
        JdProvider::Hibob => return hibob_description(value, text_cap.unwrap_or(12_000)),
        JdProvider::HireHive => {
            return hirehive_description(request, value, text_cap.unwrap_or(12_000));
        }
        JdProvider::UltiPro => {
            return ultipro_description(request, value, text_cap.unwrap_or(12_000));
        }
        JdProvider::ZohoRecruit => {
            return zoho_recruit_description(request, value, text_cap.unwrap_or(12_000));
        }
        JdProvider::Himalayas => {
            return description_for_himalayas_response_with_text_cap(
                request,
                value,
                200,
                Some("application/json"),
                None,
                text_cap,
            );
        }
    };
    let text = match text_cap {
        Some(cap) => compact_jd_text(&text, cap),
        None => crate::experience_filter::cap_description(&text),
    };
    (!text.trim().is_empty()).then_some(text)
}

fn hibob_description(value: &Value, text_cap: usize) -> Option<String> {
    let ad = value.get("data")?.get("jobAd")?.as_object()?;
    let fields = ad.get("jobDescription").and_then(Value::as_object);
    let field = |name: &str| hibob_field(fields, name);
    let section_labels = field("sectionLabels").and_then(Value::as_object);
    let mut blocks = Vec::new();
    for (name, fallback) in [
        ("description", "Description"),
        ("responsibilities", "Responsibilities"),
        ("requirements", "Requirements"),
        ("benefits", "Benefits"),
    ] {
        let body = field(name)
            .and_then(Value::as_str)
            .map(jd_html_to_text)
            .unwrap_or_default();
        if body.is_empty() {
            continue;
        }
        let label = section_labels
            .and_then(|labels| labels.get(name))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(fallback);
        blocks.push(format!("{label}:\n{body}"));
    }
    if blocks.is_empty() {
        return None;
    }

    let mut metadata = Vec::new();
    for (key, label) in [
        ("site", "Location"),
        ("workspaceType", "Work model"),
        ("employmentType", "Type"),
    ] {
        if let Some(value) = ad
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            metadata.push(format!("{label}: {value}"));
        }
    }
    let salary = [
        hibob_salary_number(field("payTransparencyMinSalary")),
        hibob_salary_number(field("payTransparencyMaxSalary")),
    ]
    .into_iter()
    .flatten()
    .map(format_en_us_number)
    .collect::<Vec<_>>();
    if !salary.is_empty() {
        let mut parts = vec![salary.join(" – ")];
        for key in [
            "payTransparencySalaryCurrency",
            "payTransparencySalaryPayPeriod",
        ] {
            if let Some(value) = field(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                parts.push(value.to_owned());
            }
        }
        metadata.push(format!("Salary: {}", parts.join(" ")));
    }

    let sections = [
        (!metadata.is_empty()).then(|| metadata.join("\n")),
        Some(blocks.join("\n\n")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let text = compact_jd_text(&sections.join("\n\n"), text_cap);
    (!text.is_empty()).then_some(text)
}

fn hirehive_description(request: &JdRequest, value: &Value, text_cap: usize) -> Option<String> {
    let expected_id = request.job_id.as_deref()?;
    if !hirehive_id_matches(value.get("id")?, expected_id) {
        return None;
    }
    let description = value.get("description");
    let html = description
        .and_then(|description| description.get("html"))
        .and_then(Value::as_str)
        .map(jd_html_to_text)
        .filter(|text| !text.is_empty());
    let body = html.or_else(|| {
        description
            .and_then(|description| description.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })?;

    let mut metadata = Vec::new();
    let location = value
        .get("location")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let country = value
        .get("country")
        .and_then(|country| country.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let location = match (location.is_empty(), country.is_empty()) {
        (true, true) => String::new(),
        (false, true) => location.to_owned(),
        (true, false) => country.to_owned(),
        (false, false) if has_whole_word_case_insensitive(location, country) => location.to_owned(),
        (false, false) => format!("{location}, {country}"),
    };
    if !location.is_empty() {
        metadata.push(format!("Location: {location}"));
    }
    if let Some(job_type) = value
        .get("type")
        .and_then(|job_type| job_type.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|job_type| !job_type.is_empty())
    {
        metadata.push(format!("Job type: {job_type}"));
    }
    if let Some(posted) = hirehive_posted_date(value) {
        metadata.push(format!("Posted: {posted}"));
    }

    let sections = [
        (!metadata.is_empty()).then(|| metadata.join("\n")),
        Some(body),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let text = compact_jd_text(&sections.join("\n\n"), text_cap);
    (!text.is_empty()).then_some(text)
}

fn ultipro_description(request: &JdRequest, value: &Value, text_cap: usize) -> Option<String> {
    let expected_id = request.job_id.as_deref()?;
    let html = value.get("html")?.as_str()?;
    let record = extract_ultipro_detail(html, expected_id)?;
    let body = record
        .get("Description")
        .and_then(Value::as_str)
        .map(jd_html_to_text)
        .filter(|text| !text.is_empty())?;

    let mut metadata = Vec::new();
    let location = ultipro_locations(record.get("Locations"));
    if !location.is_empty() {
        metadata.push(format!("Location: {location}"));
    }
    let work_model = match record.get("JobLocationType") {
        Some(Value::Number(number)) => number
            .as_f64()
            .map(format_ultipro_number)
            .unwrap_or_default(),
        Some(Value::String(value)) => value.clone(),
        _ => String::new(),
    };
    let work_model = match work_model.as_str() {
        "0" => Some("Hybrid"),
        "1" => Some("On-site"),
        "2" => Some("Remote"),
        _ => None,
    };
    if let Some(work_model) = work_model {
        metadata.push(format!("Work model: {work_model}"));
    }
    if let Some(full_time) = record.get("FullTime").and_then(Value::as_bool) {
        metadata.push(format!(
            "Job type: {}",
            if full_time { "Full time" } else { "Part time" }
        ));
    }
    if let Some(category) = ultipro_string(record.get("JobCategoryName")) {
        metadata.push(format!("Job category: {category}"));
    }

    if record.get("PayRangeVisible") == Some(&Value::Bool(true)) {
        let pay = record.get("PayRange");
        let minimum = ultipro_string(pay.and_then(|pay| pay.get("PayRangeMinimum")));
        let maximum = ultipro_string(pay.and_then(|pay| pay.get("PayRangeMaximum")));
        if let (Some(minimum), Some(maximum)) = (minimum, maximum) {
            let currency = ultipro_string(record.get("PayRangeCurrencyCode")).unwrap_or_default();
            let line = format!("Pay range: {minimum} to {maximum} {currency}")
                .trim()
                .to_owned();
            metadata.push(line);
        }
    }
    let amount = record.get("CompensationAmount");
    if let Some(value) = ultipro_string(amount.and_then(|amount| amount.get("Value"))) {
        let code = ultipro_string(amount.and_then(|amount| amount.get("Code")));
        let salaried = record.get("Salaried") == Some(&Value::Bool(true));
        let mut parts = vec![value];
        parts.extend(code);
        if salaried {
            parts.push("per year".to_owned());
        }
        metadata.push(format!(
            "{}: {}",
            if salaried { "Salary" } else { "Pay" },
            parts.join(" ")
        ));
    }
    if let Some(travel_required) = record.get("TravelRequired").and_then(Value::as_bool) {
        let travel = ultipro_string(record.get("TravelDescription"));
        metadata.push(format!(
            "Travel required: {}{}",
            if travel_required { "Yes" } else { "No" },
            travel
                .map(|value| format!(" ({value})"))
                .unwrap_or_default()
        ));
    }
    if let Some(posted) = ultipro_string(record.get("PostedDate"))
        && is_ultipro_posted_date(&posted)
    {
        metadata.push(format!("Posted: {}", &posted[..10]));
    }
    if let Some(requisition) = ultipro_string(record.get("RequisitionNumber")) {
        metadata.push(format!("Req ID: {requisition}"));
    }
    if record.get("OpportunityIsClosed") == Some(&Value::Bool(true)) {
        metadata.push("Applications closed (OpportunityIsClosed: true)".to_owned());
    }

    let qualifications = ultipro_qualifications(&record);
    let sections = [
        (!metadata.is_empty()).then(|| metadata.join("\n")),
        (!qualifications.is_empty())
            .then(|| format!("Qualifications:\n{}", qualifications.join("\n"))),
        Some(body),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let text = compact_jd_text(&sections.join("\n\n"), text_cap);
    (!text.is_empty()).then_some(text)
}

fn extract_ultipro_detail(html: &str, expected_id: &str) -> Option<Value> {
    const MARKER: &str = "CandidateOpportunityDetail(";
    let marker = html.find(MARKER)?;
    let start = marker + MARKER.len() + html[marker + MARKER.len()..].find('{')?;
    let bytes = html.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth = depth.checked_add(1)?,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    let record: Value = serde_json::from_slice(&bytes[start..=offset]).ok()?;
                    let id = record.get("Id").and_then(Value::as_str)?;
                    let title = record.get("Title")?;
                    if id != expected_id || !ultipro_truthy(title) {
                        return None;
                    }
                    return Some(record);
                }
            }
            _ => {}
        }
    }
    None
}

fn ultipro_qualifications(record: &Value) -> Vec<String> {
    let categories = [
        ("SkillCriteria", "Skill"),
        ("BehaviorCriteria", "Behavior"),
        ("MotivationCriteria", "Motivation"),
        ("EducationCriteria", "Education"),
        ("WorkExperienceCriteria", "Experience"),
        (
            "LicenseAndCertificationCriteria",
            "License or certification",
        ),
    ];
    let mut qualifications = Vec::new();
    for (key, label) in categories {
        let Some(items) = record.get(key).and_then(Value::as_array) else {
            continue;
        };
        for required in [true, false] {
            for item in items {
                let Some(item) = item.as_object() else {
                    continue;
                };
                if (item.get("Required").and_then(Value::as_bool) == Some(true)) != required {
                    continue;
                }
                let words = ultipro_qualification_words(key, item);
                let text = words
                    .into_iter()
                    .flatten()
                    .map(|word| word.trim().to_owned())
                    .filter(|word| !word.is_empty())
                    .collect::<Vec<_>>()
                    .join(": ");
                if !text.is_empty() {
                    qualifications.push(format!(
                        "- {label} ({}): {text}",
                        if required { "required" } else { "preferred" }
                    ));
                }
            }
        }
    }
    qualifications
}

fn ultipro_qualification_words(
    category: &str,
    item: &serde_json::Map<String, Value>,
) -> Vec<Option<String>> {
    let get = |key: &str| item.get(key);
    let string = |key: &str| ultipro_string(get(key));
    match category {
        "SkillCriteria" => {
            let scale = get("MinimumScaleValueCode");
            let scale_description = if ultipro_truthy_opt(scale)
                && scale.and_then(ultipro_js_string) != Some("NONE".to_owned())
            {
                string("MinimumScaleValueDescription")
            } else {
                None
            };
            vec![
                string("SkillName"),
                scale_description,
                string("SkillDescription"),
            ]
        }
        "BehaviorCriteria" => vec![string("BehaviorName"), string("BehaviorDescription")],
        "MotivationCriteria" => {
            vec![string("MotivationName"), string("MotivationDescription")]
        }
        "EducationCriteria" => {
            let degree = get("DegreeName").filter(|value| ultipro_truthy(value));
            let Some(degree) = degree.and_then(ultipro_js_string) else {
                return vec![None];
            };
            let major = get("MajorName").filter(|value| ultipro_truthy(value));
            let mut text = format!("{degree} or better");
            if let Some(major) = major.and_then(ultipro_js_string) {
                text.push_str(" in ");
                text.push_str(&major);
                if get("Related").is_some_and(ultipro_truthy) {
                    text.push_str(" or related field");
                }
            }
            vec![Some(text)]
        }
        "WorkExperienceCriteria" => {
            let minimum = get("MinimumRequiredYears")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite());
            let maximum = get("MaximumRequiredYears")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite());
            let years = match (minimum, maximum) {
                (Some(minimum), Some(maximum)) => Some(format!(
                    "{}-{} years",
                    format_ultipro_number(minimum),
                    format_ultipro_number(maximum)
                )),
                (Some(minimum), None) => Some(format!("{} years", format_ultipro_number(minimum))),
                (None, Some(maximum)) => {
                    Some(format!("Up to {} years", format_ultipro_number(maximum)))
                }
                (None, None) => None,
            };
            vec![years, string("Description")]
        }
        "LicenseAndCertificationCriteria" => vec![string("LicenseAndCertificationName")],
        _ => Vec::new(),
    }
}

fn ultipro_locations(value: Option<&Value>) -> String {
    let Some(locations) = value.and_then(Value::as_array) else {
        return String::new();
    };
    let mut output = Vec::new();
    for location in locations {
        let label = if let Some(location) = location.as_str() {
            location.trim().to_owned()
        } else if location.is_object() {
            let address = location.get("Address");
            let city = address
                .and_then(|address| address.get("City"))
                .filter(|value| ultipro_truthy(value))
                .and_then(ultipro_js_string)
                .unwrap_or_default()
                .trim()
                .to_owned();
            let state = address
                .and_then(|address| address.get("State"))
                .and_then(|state| state.get("Code"))
                .filter(|value| ultipro_truthy(value))
                .and_then(ultipro_js_string)
                .unwrap_or_default()
                .trim()
                .to_owned();
            let label = [city.as_str(), state.as_str()]
                .into_iter()
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            if label.is_empty() {
                location
                    .get("LocalizedName")
                    .filter(|value| ultipro_truthy(value))
                    .and_then(ultipro_js_string)
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            } else {
                label
            }
        } else {
            String::new()
        };
        if !label.is_empty() && !output.contains(&label) {
            output.push(label);
        }
    }
    output.join(" / ")
}

fn is_ultipro_posted_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 10
        && bytes[..10].iter().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
}

fn ultipro_string(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?;
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    (!normalized.is_empty()).then_some(normalized)
}

fn ultipro_truthy_opt(value: Option<&Value>) -> bool {
    value.is_some_and(ultipro_truthy)
}

fn ultipro_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn ultipro_js_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".to_owned()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(value) => Some(format_ultipro_number(value.as_f64()?)),
        Value::String(value) => Some(value.clone()),
        Value::Array(_) => Some(String::new()),
        Value::Object(_) => Some("[object Object]".to_owned()),
    }
}

fn format_ultipro_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let formatted = value.to_string();
    formatted
        .strip_suffix(".0")
        .unwrap_or(&formatted)
        .to_owned()
}

fn zoho_recruit_description(request: &JdRequest, value: &Value, text_cap: usize) -> Option<String> {
    let expected_id = request.job_id.as_deref()?;
    let html = value.get("html")?.as_str()?;
    let record = parse_zoho_detail_page(html)?;
    if !zoho_recruit_id_matches(record.get("id")?, expected_id) {
        return None;
    }
    let body = record
        .get("Job_Description")
        .and_then(Value::as_str)
        .map(jd_html_to_text)
        .filter(|text| !text.is_empty())?;

    let mut metadata = Vec::new();
    let location = ["City", "State", "Country"]
        .into_iter()
        .filter_map(|field| zoho_recruit_string(record.get(field)))
        .collect::<Vec<_>>()
        .join(", ");
    if !location.is_empty() {
        metadata.push(format!("Location: {location}"));
    }
    if record.get("Remote_Job") == Some(&Value::Bool(true)) {
        metadata.push("Work model: Remote".to_owned());
    }
    if let Some(job_type) = zoho_recruit_string(record.get("Job_Type")) {
        metadata.push(format!("Job type: {job_type}"));
    }
    if let Some(salary) = zoho_recruit_string(record.get("Salary")) {
        metadata.push(format!("Salary: {salary}"));
    }
    if let Some(posted) = zoho_recruit_string(record.get("Date_Opened")) {
        metadata.push(format!("Posted: {posted}"));
    }
    if record.get("Is_Locked") == Some(&Value::Bool(true))
        || record.get("Publish") == Some(&Value::Bool(false))
    {
        metadata
            .push("Applications closed (the career site shows the posting as filled)".to_owned());
    }

    let sections = [
        (!metadata.is_empty()).then(|| metadata.join("\n")),
        Some(body),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let text = compact_jd_text(&sections.join("\n\n"), text_cap);
    (!text.is_empty()).then_some(text)
}

fn parse_zoho_detail_page(html: &str) -> Option<Value> {
    let literal = ZOHO_JOBS_ASSIGNMENT_RE.captures(html)?.get(1)?.as_str();
    let json = unescape_zoho_js_string(literal)?;
    let parsed: Value = serde_json::from_str(&json).ok()?;
    let record = parsed
        .as_array()
        .map(|records| records.first())
        .unwrap_or(Some(&parsed))?;
    record.is_object().then(|| record.clone())
}

/// Parse a Zoho Recruit detail page only when the embedded record belongs to
/// the requested posting. The embedded value is parsed as JSON after decoding
/// the string literal; page JavaScript is never evaluated.
pub(crate) fn parse_zoho_detail_record(html: &str, expected_id: &str) -> Option<Value> {
    let record = parse_zoho_detail_page(html)?;
    zoho_recruit_id_matches(record.get("id")?, expected_id).then_some(record)
}

fn unescape_zoho_js_string(input: &str) -> Option<String> {
    let chars = input.chars().collect::<Vec<_>>();
    let mut units = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        if character != '\\' {
            push_utf16(&mut units, character);
            index += 1;
            continue;
        }
        index += 1;
        let escaped = *chars.get(index)?;
        match escaped {
            'x' if has_hex_digits(&chars, index + 1, 2) => {
                let value = parse_hex(&chars[index + 1..index + 3])?;
                units.push(value as u16);
                index += 3;
            }
            'u' if chars.get(index + 1) == Some(&'{') => {
                let close = chars[index + 2..]
                    .iter()
                    .position(|character| *character == '}')
                    .map(|offset| offset + index + 2);
                if let Some(close) = close {
                    let digits = &chars[index + 2..close];
                    if (1..=6).contains(&digits.len()) && digits.iter().all(char::is_ascii_hexdigit)
                    {
                        let codepoint = parse_hex(digits)?;
                        if codepoint > 0x10ffff {
                            return None;
                        }
                        if codepoint <= 0xffff {
                            units.push(codepoint as u16);
                        } else {
                            push_utf16(&mut units, char::from_u32(codepoint)?);
                        }
                        index = close + 1;
                    } else {
                        units.push('u' as u16);
                        index += 1;
                    }
                } else {
                    units.push('u' as u16);
                    index += 1;
                }
            }
            'u' if has_hex_digits(&chars, index + 1, 4) => {
                let value = parse_hex(&chars[index + 1..index + 5])?;
                units.push(value as u16);
                index += 5;
            }
            '\r' => {
                if chars.get(index + 1) == Some(&'\n') {
                    index += 1;
                }
                index += 1;
            }
            '\n' | '\u{2028}' | '\u{2029}' => index += 1,
            'n' => {
                units.push(b'\n' as u16);
                index += 1;
            }
            'r' => {
                units.push(b'\r' as u16);
                index += 1;
            }
            't' => {
                units.push(b'\t' as u16);
                index += 1;
            }
            'b' => {
                units.push(0x0008);
                index += 1;
            }
            'f' => {
                units.push(0x000c);
                index += 1;
            }
            'v' => {
                units.push(0x000b);
                index += 1;
            }
            '0' => {
                units.push(0);
                index += 1;
            }
            other => {
                push_utf16(&mut units, other);
                index += 1;
            }
        }
    }
    String::from_utf16(&units).ok()
}

fn has_hex_digits(chars: &[char], start: usize, count: usize) -> bool {
    chars
        .get(start..start.saturating_add(count))
        .is_some_and(|digits| digits.iter().all(char::is_ascii_hexdigit))
}

fn parse_hex(digits: &[char]) -> Option<u32> {
    let mut value = 0u32;
    for digit in digits {
        value = value.checked_mul(16)?;
        value += digit.to_digit(16)?;
    }
    Some(value)
}

fn push_utf16(output: &mut Vec<u16>, character: char) {
    let mut encoded = [0; 2];
    output.extend_from_slice(character.encode_utf16(&mut encoded));
}

fn zoho_recruit_id_matches(value: &Value, expected: &str) -> bool {
    match value {
        Value::String(value) => value == expected,
        Value::Number(value) => value
            .as_f64()
            .is_some_and(|number| format_ultipro_number(number) == expected),
        _ => false,
    }
}

fn zoho_recruit_string(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn hirehive_id_matches(value: &Value, expected: &str) -> bool {
    match value {
        Value::String(value) => value == expected,
        Value::Number(value) => {
            let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
                return false;
            };
            let actual = if number.fract() == 0.0 {
                format!("{number:.0}")
            } else {
                number.to_string()
            };
            actual == expected
        }
        _ => false,
    }
}

fn hirehive_posted_date(value: &Value) -> Option<String> {
    if let Some(published_date) = value
        .get("published_date")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|date| !date.is_empty())
    {
        return Some(published_date.chars().take(10).collect());
    }
    let timestamp = value
        .get("publishedDate")
        .and_then(Value::as_f64)
        .filter(|timestamp| timestamp.is_finite() && *timestamp > 0.0)?;
    let milliseconds = if timestamp >= 1.0e12 {
        timestamp
    } else {
        timestamp * 1_000.0
    };
    if milliseconds > 8.64e15 {
        return None;
    }
    let milliseconds = milliseconds.trunc() as i64;
    let seconds = milliseconds.div_euclid(1_000);
    let nanoseconds = (milliseconds.rem_euclid(1_000) as u32) * 1_000_000;
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, nanoseconds)
        .map(|date| date.format("%Y-%m-%d").to_string())
}

fn has_whole_word_case_insensitive(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let pattern = format!(
        r"(?iu)(?:^|[^\p{{L}}\p{{N}}]){}(?:$|[^\p{{L}}\p{{N}}])",
        regex::escape(needle)
    );
    Regex::new(&pattern).is_ok_and(|regex| regex.is_match(text))
}

fn hibob_field<'a>(
    fields: Option<&'a serde_json::Map<String, Value>>,
    name: &str,
) -> Option<&'a Value> {
    let suffix = format!("/jobDescription/{name}");
    fields?
        .iter()
        .find(|(key, _)| key.ends_with(&suffix))
        .and_then(|(_, value)| value.get("value"))
}

fn hibob_salary_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite() && *number > 0.0)
}

fn format_en_us_number(number: f64) -> String {
    let fixed = format!("{number:.3}");
    let fixed = fixed.trim_end_matches('0').trim_end_matches('.');
    let (integer, fraction) = fixed.split_once('.').unwrap_or((fixed, ""));
    let mut grouped = String::with_capacity(fixed.len() + fixed.len() / 3);
    for (index, character) in integer.chars().enumerate() {
        if index > 0 && (integer.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(character);
    }
    if !fraction.is_empty() {
        grouped.push('.');
        grouped.push_str(fraction);
    }
    grouped
}

pub(crate) fn jd_html_to_text(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    let decoded = crate::portal_fix::decode_html_entities(html);
    let without_comments = JD_HTML_COMMENT_RE.replace_all(&decoded, " ");
    let without_hidden = JD_HTML_SCRIPT_STYLE_RE.replace_all(&without_comments, " ");
    let with_breaks = JD_HTML_BR_RE.replace_all(&without_hidden, "\n");
    let with_bullets = JD_HTML_LI_RE.replace_all(&with_breaks, "\n- ");
    let with_blocks = JD_HTML_BLOCK_END_RE.replace_all(&with_bullets, "\n");
    let stripped = JD_HTML_TAG_RE.replace_all(&with_blocks, " ");
    let decoded = crate::portal_fix::decode_html_entities(&stripped);
    let spaced = JD_HTML_HORIZONTAL_SPACE_RE.replace_all(&decoded, " ");
    let lines = JD_HTML_NEWLINE_SPACE_RE.replace_all(&spaced, "\n");
    JD_HTML_MANY_NEWLINES_RE
        .replace_all(&lines, "\n\n")
        .trim()
        .to_owned()
}

fn compact_jd_text(input: &str, cap: usize) -> String {
    let normalized = JD_HTML_HORIZONTAL_SPACE_RE.replace_all(input, " ");
    let normalized = JD_HTML_NEWLINE_SPACE_RE.replace_all(&normalized, "\n");
    let normalized = JD_HTML_MANY_NEWLINES_RE.replace_all(&normalized, "\n\n");
    let normalized = normalized.trim();
    let mut end = normalized.len();
    let mut units = 0;
    for (index, character) in normalized.char_indices() {
        let next = units + character.len_utf16();
        if next > cap {
            end = index;
            break;
        }
        units = next;
    }
    if end == normalized.len() {
        normalized.to_owned()
    } else {
        format!("{}…", &normalized[..end])
    }
}

pub(crate) fn description_for_himalayas_response(
    request: &JdRequest,
    value: &Value,
    status: u16,
    content_type: Option<&str>,
    age: Option<&str>,
) -> Option<String> {
    description_for_himalayas_response_with_text_cap(
        request,
        value,
        status,
        content_type,
        age,
        None,
    )
}

pub(crate) fn description_for_himalayas_response_with_text_cap(
    request: &JdRequest,
    value: &Value,
    status: u16,
    content_type: Option<&str>,
    age: Option<&str>,
    text_cap: Option<usize>,
) -> Option<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let text = description_for_himalayas_at(request, value, status, content_type, age, now)?;
    Some(match text_cap {
        Some(cap) => compact_jd_text(&text, cap),
        None => text,
    })
}

fn description_for_himalayas_at(
    request: &JdRequest,
    value: &Value,
    status: u16,
    content_type: Option<&str>,
    age: Option<&str>,
    now: u64,
) -> Option<String> {
    if request.provider != JdProvider::Himalayas
        || status != 200
        || !content_type
            .is_some_and(|content_type| HIMALAYAS_JSON_CONTENT_TYPE_RE.is_match(content_type))
        || age.is_some_and(|age| {
            age.is_empty()
                || !age.bytes().all(|byte| byte.is_ascii_digit())
                || age.parse::<u64>().map_or(true, |seconds| seconds > 600)
        })
    {
        return None;
    }
    let request_url = Url::parse(&request.api_url).ok()?;
    let segments = request_url.path_segments()?.collect::<Vec<_>>();
    let ["jobs", "api", "companies", company_slug, "jobs", job_slug] = segments.as_slice() else {
        return None;
    };
    if request_url.scheme() != "https"
        || request_url.host_str() != Some("himalayas.app")
        || request.job_id.as_deref() != Some(*job_slug)
        || !safe_himalayas_slug(company_slug)
        || !safe_himalayas_slug(job_slug)
    {
        return None;
    }
    let job = value.get("job")?;
    let title = job.get("title")?.as_str()?;
    let company_name = job.get("companyName")?.as_str()?;
    let company = job.get("companySlug")?.as_str()?;
    let guid = job.get("guid")?.as_str()?;
    let application_link = job.get("applicationLink")?.as_str()?;
    let description = job.get("description")?.as_str()?;
    let pub_date = safe_epoch(job.get("pubDate")?)?;
    let expiry_date = safe_epoch(job.get("expiryDate")?)?;
    if title.trim().is_empty()
        || title.encode_utf16().count() > 240
        || company_name.trim().is_empty()
        || company_name.encode_utf16().count() > 240
        || company != *company_slug
        || guid != format!("https://himalayas.app/companies/{company_slug}/jobs/{job_slug}")
        || !job.get("locationRestrictions").is_some_and(Value::is_array)
        || !job.get("timezoneRestrictions").is_some_and(Value::is_array)
        || description.trim().is_empty()
        || description.encode_utf16().count() > 1024 * 1024
        || pub_date == 0
        || expiry_date <= now
        || expiry_date == 0
        || crate::experience_filter::normalize_description(description)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .encode_utf16()
            .count()
            < 500
        || HIMALAYAS_CHALLENGE_RE.is_match(description)
        || HIMALAYAS_TITLE_WALL_RE.is_match(title)
    {
        return None;
    }
    if himalayas_api_url(application_link).as_deref() != Some(request.api_url.as_str()) {
        return None;
    }
    let visible_description = strip_unclosed_himalayas_script_style(description);
    let visible_text = crate::experience_filter::normalize_description(visible_description);
    (!visible_text.trim().is_empty()).then_some(visible_text)
}

fn strip_unclosed_himalayas_script_style(input: &str) -> &str {
    let lower = input.to_ascii_lowercase();
    let mut cursor = 0;
    while let Some(captures) = HIMALAYAS_SCRIPT_STYLE_OPEN_RE.captures(&input[cursor..]) {
        let Some(open) = captures.get(0) else {
            break;
        };
        let start = cursor + open.start();
        let open_end = cursor + open.end();
        let Some(name) = captures
            .get(1)
            .map(|name| name.as_str().to_ascii_lowercase())
        else {
            break;
        };
        let close_token = format!("</{name}");
        let mut search = open_end;
        let mut close_end = None;
        while let Some(relative) = lower[search..].find(&close_token) {
            let close_start = search + relative;
            let after_name = close_start + close_token.len();
            let boundary = lower.as_bytes().get(after_name).copied();
            if boundary.is_some_and(|byte| {
                matches!(byte, b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')
            }) {
                if let Some(close_gt) = lower[after_name..].find('>') {
                    close_end = Some(after_name + close_gt + 1);
                    break;
                }
                return &input[..start];
            }
            search = close_start + close_token.len();
        }
        let Some(close_end) = close_end else {
            return &input[..start];
        };
        cursor = close_end;
    }
    input
}

fn safe_epoch(value: &Value) -> Option<u64> {
    const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
    value
        .as_u64()
        .filter(|value| *value > 0 && *value <= MAX_SAFE_INTEGER)
}

fn workday_description(value: &Value) -> Option<String> {
    let info = value.get("jobPostingInfo")?;
    let body = html_string(info.get("jobDescription"))?;
    let mut meta = Vec::new();
    let mut locations = Vec::new();
    if let Some(location) = plain_string(info.get("location")) {
        locations.push(location.to_owned());
    }
    if let Some(additional) = info.get("additionalLocations").and_then(Value::as_array) {
        locations.extend(additional.iter().filter_map(|location| {
            location
                .as_str()
                .map(str::trim)
                .filter(|location| !location.is_empty())
                .map(str::to_owned)
        }));
    }
    if !locations.is_empty() {
        meta.push(format!("Location: {}", locations.join(" | ")));
    }
    if let Some(time_type) = plain_string(info.get("timeType")) {
        meta.push(format!("Job type: {time_type}"));
    }
    if let Some(posted) = plain_string(info.get("postedOn")) {
        meta.push(format!("Posted: {posted}"));
    }
    if let Some(req_id) = plain_string(info.get("jobReqId")) {
        meta.push(format!("Req ID: {req_id}"));
    }
    if info.get("canApply") == Some(&Value::Bool(false)) {
        meta.push("Applications closed (canApply: false)".to_owned());
    }
    let text = [(!meta.is_empty()).then(|| meta.join("\n")), Some(body)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.trim().is_empty()).then_some(text)
}

fn smartrecruiters_description(value: &Value) -> Option<String> {
    let sections = value.pointer("/jobAd/sections")?.as_object()?;
    let mut blocks = Vec::new();
    for key in [
        "companyDescription",
        "jobDescription",
        "qualifications",
        "additionalInformation",
    ] {
        let Some(section) = sections.get(key) else {
            continue;
        };
        let Some(body) = html_string(section.get("text")) else {
            continue;
        };
        let block = match plain_string(section.get("title")) {
            Some(title) => format!("{title}\n{body}"),
            None => body,
        };
        blocks.push(block);
    }
    if blocks.is_empty() {
        return None;
    }

    let location = value.get("location");
    let where_location = plain_string(location.and_then(|location| location.get("fullLocation")))
        .map(str::to_owned)
        .or_else(|| {
            let city = plain_string(location.and_then(|location| location.get("city")));
            let country = plain_string(location.and_then(|location| location.get("country")));
            let values = [city, country]
                .into_iter()
                .flatten()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            (!values.is_empty()).then(|| values.join(", "))
        });
    let mut meta = Vec::new();
    if let Some(location) = where_location {
        meta.push(format!("Location: {location}"));
    }
    if location.and_then(|location| location.get("remote")) == Some(&Value::Bool(true)) {
        meta.push("Work model: Remote".to_owned());
    } else if location.and_then(|location| location.get("hybrid")) == Some(&Value::Bool(true)) {
        meta.push("Work model: Hybrid".to_owned());
    }
    if value.get("active") == Some(&Value::Bool(false)) {
        meta.push("Applications closed (active: false)".to_owned());
    }
    let text = [
        (!meta.is_empty()).then(|| meta.join("\n")),
        Some(blocks.join("\n\n")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n");
    (!text.trim().is_empty()).then_some(text)
}

fn workable_description(value: &Value, shortcode: &str) -> Option<String> {
    if value.get("shortcode").and_then(Value::as_str) != Some(shortcode)
        || plain_string(value.get("title")).is_none()
    {
        return None;
    }
    let mut blocks = Vec::new();
    for (field, label) in [
        ("description", "Description"),
        ("requirements", "Requirements"),
        ("benefits", "Benefits"),
    ] {
        let Some(html) = value.get(field).and_then(Value::as_str) else {
            continue;
        };
        let decoded = crate::portal_fix::decode_html_entities(html);
        let without_chrome = WORKABLE_CHROME_RE.replace_all(&decoded, " ");
        let body = crate::experience_filter::normalize_description(&without_chrome);
        if body.chars().any(char::is_alphanumeric) {
            blocks.push(format!("{label}:\n{body}"));
        }
    }
    (!blocks.is_empty()).then(|| blocks.join("\n\n"))
}

fn bamboohr_description(request: &JdRequest, value: &Value) -> Option<String> {
    let job = value.pointer("/result/jobOpening")?;
    if job.get("jobOpeningStatus")?.as_str()? != "Open" {
        return None;
    }
    let job_id = request.job_id.as_deref()?;
    let api_url = Url::parse(&request.api_url).ok()?;
    let share_url = Url::parse(job.get("jobOpeningShareUrl")?.as_str()?).ok()?;
    if share_url.scheme() != "https"
        || !share_url.username().is_empty()
        || share_url.password().is_some()
        || share_url.origin() != api_url.origin()
    {
        return None;
    }
    let expected_path = format!("/careers/{job_id}");
    let share_path = share_url
        .path()
        .strip_suffix('/')
        .unwrap_or(share_url.path());
    if share_path != expected_path {
        return None;
    }
    let description = job.get("description")?.as_str()?.trim();
    if description.is_empty() {
        return None;
    }
    let text = crate::experience_filter::normalize_description(description);
    (!text.trim().is_empty()).then_some(text)
}

fn plain_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn html_string(value: Option<&Value>) -> Option<String> {
    let raw = plain_string(value)?;
    let normalized = crate::experience_filter::normalize_description(raw);
    (!normalized.trim().is_empty()).then_some(normalized)
}

fn lever_description(value: &Value) -> Option<String> {
    let intro = plain_string(value.get("descriptionPlain"))
        .map(str::to_owned)
        .or_else(|| html_string(value.get("description")));
    let mut sections = Vec::new();
    if let Some(lists) = value.get("lists").and_then(Value::as_array) {
        for list in lists {
            let Some(content) = html_string(list.get("content")) else {
                continue;
            };
            let heading = plain_string(list.get("text"));
            sections.push(match heading {
                Some(heading) => format!("{heading}\n{content}"),
                None => content,
            });
        }
    }
    let additional = plain_string(value.get("additionalPlain"))
        .map(str::to_owned)
        .or_else(|| html_string(value.get("additional")));

    let mut meta = Vec::new();
    if let Some(location) = plain_string(value.pointer("/categories/location")) {
        meta.push(format!("Location: {location}"));
    }
    if let Some(team) = plain_string(value.pointer("/categories/team")) {
        meta.push(format!("Team: {team}"));
    }
    let body = intro
        .into_iter()
        .chain(sections)
        .chain(additional)
        .collect::<Vec<_>>()
        .join("\n\n");
    let text = [
        (!meta.is_empty()).then(|| meta.join("\n")),
        (!body.is_empty()).then_some(body),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n");
    (!text.trim().is_empty()).then_some(text)
}

fn ashby_description(value: &Value, job_id: &str) -> Option<String> {
    let jobs = value.get("jobs")?.as_array()?;
    let job = jobs.iter().find(|job| {
        job.get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case(job_id))
    })?;
    let body = plain_string(job.get("descriptionPlain"))
        .map(str::to_owned)
        .or_else(|| html_string(job.get("descriptionHtml")))?;

    let mut meta = Vec::new();
    if let Some(location) = plain_string(job.get("location")) {
        meta.push(format!("Location: {location}"));
    }
    if let Some(locations) = job.get("secondaryLocations").and_then(Value::as_array) {
        let locations = locations
            .iter()
            .filter_map(|location| plain_string(location.get("location")))
            .collect::<Vec<_>>();
        if !locations.is_empty() {
            meta.push(format!("Additional locations: {}", locations.join(" | ")));
        }
    }
    if let Some(employment_type) = plain_string(job.get("employmentType")) {
        meta.push(format!("Type: {employment_type}"));
    }
    if let Some(workplace_type) = plain_string(job.get("workplaceType")) {
        meta.push(format!("Work model: {workplace_type}"));
    } else if job.get("isRemote") == Some(&Value::Bool(true)) {
        meta.push("Work model: Remote".to_owned());
    }
    if job.get("isListed") == Some(&Value::Bool(false)) {
        meta.push("Not currently listed (isListed: false)".to_owned());
    }
    let text = [(!meta.is_empty()).then(|| meta.join("\n")), Some(body)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_232_resolves_and_normalizes_greenhouse_full_jd() {
        assert_eq!(
            greenhouse_api_url("https://boards.greenhouse.io/acme/jobs/123?gh_src=abc"),
            Some(
                "https://boards-api.greenhouse.io/v1/boards/acme/jobs/123?content=true".to_owned()
            )
        );
        assert_eq!(
            greenhouse_api_url("https://job-boards.eu.greenhouse.io/acme-eu/jobs/456/"),
            Some(
                "https://boards-api.greenhouse.io/v1/boards/acme-eu/jobs/456?content=true"
                    .to_owned()
            )
        );
        for raw in [
            "http://boards.greenhouse.io/acme/jobs/123",
            "https://boards.greenhouse.io.evil.test/acme/jobs/123",
            "https://boards.greenhouse.io:8443/acme/jobs/123",
            "https://user@boards.greenhouse.io/acme/jobs/123",
            "https://boards.greenhouse.io/acme/jobs/not-a-number",
            "https://boards.greenhouse.io/acme/jobs/123/apply",
            "https://boards.greenhouse.io/acme%2Fother/jobs/123",
        ] {
            assert_eq!(greenhouse_api_url(raw), None, "{raw}");
        }

        let value = serde_json::json!({
            "content": "<h2>Minimum qualifications</h2><ul><li>8+ years of experience</li></ul>"
        });
        let text = greenhouse_description(&value).unwrap();
        assert!(text.contains("Minimum qualifications"));
        assert!(text.contains("- 8+ years of experience"));
        assert!(!text.contains("<li>"));
        assert_eq!(
            greenhouse_description(&serde_json::json!({"content": "  "})),
            None
        );

        let long = "😀".repeat(30_001);
        let capped = greenhouse_description(&serde_json::json!({"content": long})).unwrap();
        assert_eq!(capped.encode_utf16().count(), 60_000);
    }

    #[test]
    fn ac_234_resolves_and_normalizes_workday_full_jd() {
        let jobs = resolve_jd_request(
            "https://spgi.wd5.myworkdayjobs.com/en-US/spgi_careers/job/London-UK/Lead-PM_329276-2",
        )
        .unwrap();
        assert_eq!(jobs.provider, JdProvider::Workday);
        assert_eq!(
            jobs.api_url,
            "https://spgi.wd5.myworkdayjobs.com/wday/cxs/spgi/spgi_careers/job/London-UK/Lead-PM_329276-2"
        );

        let site = resolve_jd_request(
            "https://wd5.myworkdaysite.com/en-US/recruiting/Guidewire/external/job/India---Bangalore/Staff-Product-Security-Engineer_JR_15441/",
        )
        .unwrap();
        assert_eq!(
            site.api_url,
            "https://wd5.myworkdaysite.com/wday/cxs/guidewire/external/job/India---Bangalore/Staff-Product-Security-Engineer_JR_15441"
        );

        for raw in [
            "http://acme.wd5.myworkdayjobs.com/External/job/Remote/Role_R1",
            "https://acme.wd5.myworkdayjobs.com/External",
            "https://acme.wd5.myworkdayjobs.com/External/job/../../evil",
            "https://acme.wd5.myworkdayjobs.com/External/job/Remote/Role%2FR1",
            "https://acme.wd5.myworkdayjobs.com.evil.test/External/job/Remote/Role_R1",
            "https://wd5.myworkdaysite.com/guidewire/external/job/Remote/Role_R1",
            "https://wd5.myworkdaysite.com/recruiting/guidewire/external/job/Remote/Role..R1",
        ] {
            assert_eq!(resolve_jd_request(raw), None, "{raw}");
        }

        let text = description_for(
            &jobs,
            &serde_json::json!({
                "jobPostingInfo": {
                    "title": "Lead Product Manager",
                    "jobDescription": "<h2>Minimum qualifications</h2><ul><li>8+ years of experience</li></ul>",
                    "location": "London, UK",
                    "additionalLocations": ["Gurugram, Haryana", "  "],
                    "timeType": "Full time",
                    "postedOn": "Posted 17 Days Ago",
                    "jobReqId": "329276",
                    "canApply": false
                }
            }),
        )
        .unwrap();
        assert!(text.contains("Location: London, UK | Gurugram, Haryana"));
        assert!(text.contains("Job type: Full time"));
        assert!(text.contains("Posted: Posted 17 Days Ago"));
        assert!(text.contains("Req ID: 329276"));
        assert!(text.contains("Applications closed (canApply: false)"));
        let body_lines = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body_lines.contains("Minimum qualifications\n- 8+ years of experience"));
        assert!(!text.contains("<li>"));
        assert_eq!(
            description_for(
                &jobs,
                &serde_json::json!({"jobPostingInfo": {"title": "Role"}})
            ),
            None
        );

        let capped = description_for(
            &jobs,
            &serde_json::json!({"jobPostingInfo": {"jobDescription": format!("<p>{}</p>", "😀".repeat(30_001))}}),
        )
        .unwrap();
        assert!(capped.encode_utf16().count() <= 60_000);
        assert!(capped.encode_utf16().count() > 59_000);
    }

    #[test]
    fn ac_235_resolves_and_normalizes_smartrecruiters_full_jd() {
        let numeric =
            resolve_jd_request("https://jobs.smartrecruiters.com/Acme/123456-Product-Manager/")
                .unwrap();
        assert_eq!(numeric.provider, JdProvider::SmartRecruiters);
        assert_eq!(
            numeric.api_url,
            "https://api.smartrecruiters.com/v1/companies/Acme/postings/123456"
        );
        let uuid = resolve_jd_request(
            "https://jobs.smartrecruiters.com/Acme/550E8400-E29B-41D4-A716-446655440000-Role",
        )
        .unwrap();
        assert_eq!(
            uuid.api_url,
            "https://api.smartrecruiters.com/v1/companies/Acme/postings/550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(
            resolve_jd_request("https://jobs.smartrecruiters.com/Acme/123456-Bad%2FSlug")
                .unwrap()
                .api_url,
            numeric.api_url
        );

        for raw in [
            "http://jobs.smartrecruiters.com/Acme/123456-Role",
            "https://jobs.smartrecruiters.com.evil.test/Acme/123456-Role",
            "https://jobs.smartrecruiters.com/Acme",
            "https://jobs.smartrecruiters.com/Acme/../123456",
            "https://jobs.smartrecruiters.com/Acme%2FOther/123456",
            "https://jobs.smartrecruiters.com/Acme/!bad-id",
        ] {
            assert_eq!(resolve_jd_request(raw), None, "{raw}");
        }

        let text = description_for(
            &numeric,
            &serde_json::json!({
                "name": "Product Manager",
                "active": false,
                "location": {
                    "fullLocation": " ",
                    "city": "New York",
                    "country": "United States",
                    "remote": true,
                    "hybrid": true
                },
                "jobAd": {"sections": {
                    "companyDescription": {"title": "About Acme", "text": "<p>Build useful tools.</p>"},
                    "jobDescription": {"title": "The role", "text": "<p>Own the roadmap.</p>"},
                    "qualifications": {"title": "Qualifications", "text": "<ul><li>8+ years of experience</li></ul>"},
                    "additionalInformation": {"title": "Additional information", "text": "<p>More details.</p>"}
                }}
            }),
        )
        .unwrap();
        assert!(text.contains("Location: New York, United States"));
        assert!(text.contains("Work model: Remote"));
        assert!(!text.contains("Work model: Hybrid"));
        assert!(text.contains("Applications closed (active: false)"));
        let company = text.find("About Acme").unwrap();
        let role = text.find("The role").unwrap();
        let qualifications = text.find("Qualifications").unwrap();
        let additional = text.find("Additional information").unwrap();
        assert!(company < role && role < qualifications && qualifications < additional);
        assert!(text.contains("8+ years of experience"));
        assert_eq!(
            description_for(&numeric, &serde_json::json!({"jobAd": {"sections": {}}})),
            None
        );
    }

    #[test]
    fn ac_236_resolves_and_normalizes_workable_full_jd() {
        let job =
            resolve_jd_request("https://apply.workable.com/acme-corp/j/ABC12345/apply/").unwrap();
        assert_eq!(job.provider, JdProvider::Workable);
        assert_eq!(job.job_id.as_deref(), Some("ABC12345"));
        assert_eq!(
            job.api_url,
            "https://apply.workable.com/api/v2/accounts/acme-corp/jobs/ABC12345"
        );
        let view =
            resolve_jd_request("https://apply.workable.com/acme-corp/jobs/view/XYZ_99").unwrap();
        assert_eq!(
            view.api_url,
            "https://apply.workable.com/api/v2/accounts/acme-corp/jobs/XYZ_99"
        );
        let short = resolve_jd_request("https://apply.workable.com/j/ABC12345/apply/").unwrap();
        assert_eq!(short.provider, JdProvider::WorkableShort);
        assert_eq!(short.job_id.as_deref(), Some("ABC12345"));
        assert_eq!(short.api_url, "https://apply.workable.com/j/ABC12345");
        assert_eq!(
            workable_redirect_api_url(&short.api_url, "ABC12345", "/acme-corp/j/ABC12345/"),
            Some("https://apply.workable.com/api/v2/accounts/acme-corp/jobs/ABC12345".to_owned())
        );
        for location in [
            "https://evil.example/acme-corp/j/ABC12345",
            "http://apply.workable.com/acme-corp/j/ABC12345",
            "/acme-corp/j/OTHER",
            "/acme%2Fcorp/j/ABC12345",
            "/acme-corp/j/ABC12345/extra",
        ] {
            assert_eq!(
                workable_redirect_api_url(&short.api_url, "ABC12345", location),
                None,
                "{location}"
            );
        }

        for raw in [
            "http://apply.workable.com/acme-corp/j/ABC12345",
            "https://apply.workable.com.evil.test/acme-corp/j/ABC12345",
            "https://apply.workable.com/acme-corp/j/%2e%2e",
            "https://apply.workable.com/acme-corp/j/ABC12345/extra",
            "https://apply.workable.com/api/j/ABC12345",
            "https://apply.workable.com/acme-corp/j/!bad",
            "https://apply.workable.com.evil.test/j/ABC12345",
        ] {
            assert_eq!(resolve_jd_request(raw), None, "{raw}");
        }

        let text = description_for(
            &job,
            &serde_json::json!({
                "shortcode": "ABC12345",
                "title": "Product Manager",
                "description": "&lt;p&gt;Build the product.&lt;/p&gt;<nav><p>99 years of experience</p></nav>",
                "requirements": "<h2>Minimum qualifications</h2><p>8+ years of experience required</p>",
                "benefits": "<p>Medical coverage</p>"
            }),
        )
        .unwrap();
        let description = text.find("Description:").unwrap();
        let requirements = text.find("Requirements:").unwrap();
        let benefits = text.find("Benefits:").unwrap();
        assert!(description < requirements && requirements < benefits);
        assert!(text.contains("Build the product."));
        assert!(text.contains("8+ years of experience required"));
        assert!(text.contains("Medical coverage"));
        assert!(!text.contains("99 years of experience"));
        let requirement = crate::experience_filter::parse_years_requirement(&text);
        assert_eq!(
            crate::experience_filter::format_years_segment(Some(&requirement), "unknown"),
            "8+"
        );
        assert_eq!(
            description_for(
                &job,
                &serde_json::json!({"shortcode": "OTHER", "title": "Role", "description": "<p>Role</p>"})
            ),
            None
        );
        assert_eq!(
            description_for(
                &job,
                &serde_json::json!({"shortcode": "ABC12345", "title": "Role"})
            ),
            None
        );
        assert!(description_for(
            &short,
            &serde_json::json!({"shortcode": "ABC12345", "title": "Engineer", "description": "<p>1+ years</p>"})
        )
        .is_some());
    }

    #[test]
    fn ac_237_resolves_and_normalizes_bamboohr_full_jd() {
        let job = resolve_jd_request("https://acme.bamboohr.com/careers/12345/")
            .expect("canonical BambooHR posting resolves");
        assert_eq!(
            job.api_url,
            "https://acme.bamboohr.com/careers/12345/detail"
        );
        assert_eq!(job.job_id.as_deref(), Some("12345"));
        assert_eq!(provider_response_limit(&job.api_url), Some(1024 * 1024));
        assert_eq!(
            provider_response_limit("https://api.lever.co/v0/postings/acme/1"),
            None
        );

        for raw in [
            "http://acme.bamboohr.com/careers/12345",
            "https://acme.bamboohr.com.evil.test/careers/12345",
            "https://acme.bamboohr.com:8443/careers/12345",
            "https://user@acme.bamboohr.com/careers/12345",
            "https://acme.bamboohr.com/careers/not-a-number",
            "https://acme.bamboohr.com/careers/12345/apply",
            "https://nested.acme.bamboohr.com/careers/12345",
        ] {
            assert_eq!(resolve_jd_request(raw), None, "{raw}");
        }

        let response = serde_json::json!({"result": {"jobOpening": {
            "jobOpeningStatus": "Open",
            "jobOpeningShareUrl": "https://acme.bamboohr.com/careers/12345/",
            "jobOpeningName": "Senior Engineer",
            "description": "<h2>Minimum qualifications</h2><p>8+ years of experience</p>"
        }}});
        let text = description_for(&job, &response).expect("open posting contains a JD");
        assert!(text.contains("Minimum qualifications"));
        assert!(text.contains("8+ years of experience"));
        assert!(!text.contains("<p>"));
        let requirement = crate::experience_filter::parse_years_requirement(&text);
        assert_eq!(
            crate::experience_filter::format_years_segment(Some(&requirement), "unknown"),
            "8+"
        );

        for invalid in [
            serde_json::json!({"result": {"jobOpening": {
                "jobOpeningStatus": "Closed",
                "jobOpeningShareUrl": "https://acme.bamboohr.com/careers/12345",
                "description": "8+ years of experience"
            }}}),
            serde_json::json!({"result": {"jobOpening": {
                "jobOpeningStatus": "Open",
                "jobOpeningShareUrl": "https://acme.bamboohr.com/careers/99999",
                "description": "8+ years of experience"
            }}}),
            serde_json::json!({"result": {"jobOpening": {
                "jobOpeningStatus": "Open",
                "jobOpeningShareUrl": "https://evil.example/careers/12345",
                "description": "8+ years of experience"
            }}}),
            serde_json::json!({"result": {"jobOpening": {
                "jobOpeningStatus": "Open",
                "jobOpeningShareUrl": "https://acme.bamboohr.com/careers/12345",
                "description": "  "
            }}}),
        ] {
            assert_eq!(description_for(&job, &invalid), None);
        }

        let capped = description_for(
            &job,
            &serde_json::json!({"result": {"jobOpening": {
                "jobOpeningStatus": "Open",
                "jobOpeningShareUrl": "https://acme.bamboohr.com/careers/12345",
                "description": "😀".repeat(30_001)
            }}}),
        )
        .unwrap();
        assert_eq!(capped.encode_utf16().count(), 60_000);
    }

    #[test]
    fn ac_238_resolves_and_validates_greenhouse_embedded_postings() {
        let company =
            resolve_jd_request("http://careers.example.com/detail/7823005003/?gh_jid=7823005003")
                .expect("company page gh_jid resolves to the fixed Greenhouse embed endpoint");
        assert_eq!(company.job_id.as_deref(), Some("7823005003"));
        assert_eq!(
            company.api_url,
            "https://boards.greenhouse.io/embed/job_app?token=7823005003"
        );

        let board_embed =
            resolve_jd_request("https://job-boards.eu.greenhouse.io/embed/job_app/?token=17")
                .expect("standalone Greenhouse embed URL resolves");
        assert_eq!(board_embed.job_id.as_deref(), Some("17"));

        let inline_embed = resolve_jd_request(
            "https://boards.greenhouse.io/embed/job_app?for=celonis&token=7823005003",
        )
        .expect("board embed URL with a slug resolves directly");
        assert_eq!(
            inline_embed.api_url,
            "https://boards-api.greenhouse.io/v1/boards/celonis/jobs/7823005003?content=true"
        );

        assert_eq!(
            greenhouse_embed_redirect_api_url(
                &company.api_url,
                "7823005003",
                "https://job-boards.greenhouse.io/embed/job_app?for=celonis&token=7823005003",
            ),
            Some(
                "https://boards-api.greenhouse.io/v1/boards/celonis/jobs/7823005003?content=true"
                    .to_owned()
            )
        );

        for raw in [
            "https://www.acme.com/careers?gh_jid=nope",
            "https://www.acme.com/careers?gh_jid=123/jobs/456",
            "https://careers.greenhouse.io/job?gh_jid=123",
            "http://boards.greenhouse.io/embed/job_app?token=123",
            "https://boards.greenhouse.io/embed/job_board?token=123",
            "https://boards.greenhouse.io/embed/job_app?for=acme%2Fprivate&token=123",
            "https://boards.greenhouse.io/embed/job_app?for=..&token=123",
        ] {
            assert_eq!(resolve_jd_request(raw), None, "{raw}");
        }

        for location in [
            "https://evil.example/embed/job_app?for=acme&token=7823005003",
            "http://job-boards.greenhouse.io/embed/job_app?for=acme&token=7823005003",
            "https://job-boards.greenhouse.io/embed/job_app?for=acme&token=other",
            "https://job-boards.greenhouse.io/embed/job_app?for=acme%2Fprivate&token=7823005003",
            "https://job-boards.greenhouse.io/embed/job_app?for=..&token=7823005003",
            "https://job-boards.greenhouse.io/embed/job_app?token=7823005003",
        ] {
            assert_eq!(
                greenhouse_embed_redirect_api_url(&company.api_url, "7823005003", location),
                None,
                "{location}"
            );
        }
    }

    #[test]
    fn ac_239_resolves_and_validates_himalayas_postings() {
        let raw =
            "https://himalayas.app/companies/fixture-labs/jobs/product-manager?utm_source=api";
        let request = resolve_jd_request(raw).expect("canonical Himalayas posting resolves");
        assert_eq!(
            request.api_url,
            "https://himalayas.app/jobs/api/companies/fixture-labs/jobs/product-manager"
        );
        assert_eq!(request.job_id.as_deref(), Some("product-manager"));
        assert_eq!(provider_response_limit(&request.api_url), Some(1024 * 1024));

        for invalid in [
            "http://himalayas.app/companies/acme/jobs/engineer",
            "https://himalayas.app.evil.test/companies/acme/jobs/engineer",
            "https://user:pass@himalayas.app/companies/acme/jobs/engineer",
            "https://himalayas.app:8443/companies/acme/jobs/engineer",
            "https://himalayas.app/companies/Acme/jobs/engineer",
            "https://himalayas.app/companies/acme/jobs/engineer?job=other",
            "https://himalayas.app/companies/acme/jobs/engineer/apply",
            "https://himalayas.app/companies/acme/jobs/%2e%2e/jobs/engineer",
        ] {
            assert_eq!(resolve_jd_request(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn ac_239_accepts_only_identity_matched_open_full_jd_responses() {
        let request = resolve_jd_request(
            "https://himalayas.app/companies/fixture-labs/jobs/product-manager?utm_source=api",
        )
        .expect("Himalayas request resolves");
        let long_description = format!(
            "<h2>Minimum qualifications</h2><p>1+ years of experience required.</p>{}",
            "<p>Build useful software with a thoughtful distributed team.</p>".repeat(12)
        );
        let response = serde_json::json!({"job": {
            "title": "Product Manager",
            "companyName": "Fixture Labs",
            "companySlug": "fixture-labs",
            "guid": "https://himalayas.app/companies/fixture-labs/jobs/product-manager",
            "applicationLink": "https://himalayas.app/companies/fixture-labs/jobs/product-manager?utm_source=api",
            "description": long_description,
            "locationRestrictions": [],
            "timezoneRestrictions": [0, 1],
            "pubDate": 1793664000_u64,
            "expiryDate": 4102444800_u64
        }});
        let text = description_for(&request, &response).expect("verified open posting has full JD");
        assert!(text.contains("Minimum qualifications"));
        assert!(text.contains("1+ years of experience required"));
        assert!(!text.contains("<p>"));
        assert!(
            description_for_himalayas_response(
                &request,
                &response,
                200,
                Some("application/json; charset=utf-8"),
                Some("600"),
            )
            .is_some()
        );
        for (status, content_type, age) in [
            (201, Some("application/json"), None),
            (200, Some("text/html"), None),
            (200, Some("application/json"), Some("601")),
            (200, Some("application/json"), Some("stale")),
        ] {
            assert_eq!(
                description_for_himalayas_response(&request, &response, status, content_type, age,),
                None
            );
        }

        let mut mismatched = response.clone();
        mismatched["job"]["guid"] =
            serde_json::json!("https://himalayas.app/companies/other/jobs/product-manager");
        assert_eq!(description_for(&request, &mismatched), None);

        let mut expired = response.clone();
        expired["job"]["expiryDate"] = serde_json::json!(1793664000_u64);
        assert_eq!(description_for(&request, &expired), None);

        let mut short = response.clone();
        short["job"]["description"] = serde_json::json!("Too short.");
        assert_eq!(description_for(&request, &short), None);

        let mut hidden_script = response.clone();
        hidden_script["job"]["description"] = serde_json::json!(format!(
            "<script>{}",
            "3 years of experience required. ".repeat(40)
        ));
        assert_eq!(description_for(&request, &hidden_script), None);

        let mut unclosed_script = response;
        unclosed_script["job"]["description"] = serde_json::json!(format!(
            "{}<script>{}",
            "Visible role summary. ".repeat(30),
            "3 years of experience required. ".repeat(40)
        ));
        let visible = description_for(&request, &unclosed_script).unwrap();
        assert!(visible.contains("Visible role summary."));
        assert!(!visible.contains("3 years of experience required."));
    }

    #[test]
    fn ac_240_resolves_and_normalizes_hibob_full_jd() {
        let request = resolve_jd_request(
            "https://Fixture-641e1b39232b.careers.hibob.com/jobs/0B1C2D3E-0000-4000-8000-000000000001/apply/?source=careers",
        )
        .expect("HiBob posting and apply paths resolve");
        assert_eq!(request.provider.id(), "hibob");
        assert_eq!(
            request.api_url,
            "https://fixture-641e1b39232b.careers.hibob.com/api/job-ad/0B1C2D3E-0000-4000-8000-000000000001/application-form"
        );
        assert_eq!(
            request.job_id.as_deref(),
            Some("0B1C2D3E-0000-4000-8000-000000000001")
        );
        assert_eq!(
            provider_response_limit(&request.api_url),
            Some(10 * 1024 * 1024)
        );

        for invalid in [
            "http://acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000001",
            "https://acme.careers.hibob.com.evil.test/jobs/0b1c2d3e-0000-4000-8000-000000000001",
            "https://nested.acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000001",
            "https://-acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000001",
            "https://acme.careers.hibob.com:8443/jobs/0b1c2d3e-0000-4000-8000-000000000001",
            "https://user@acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000001",
            "https://acme.careers.hibob.com/jobs/not-a-uuid",
            "https://acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000001/other",
        ] {
            assert_eq!(resolve_jd_request(invalid), None, "{invalid}");
        }

        let response = serde_json::json!({"data": {"jobAd": {
            "title": "Senior Engineer",
            "site": "Berlin, Germany",
            "workspaceType": "Hybrid",
            "employmentType": "Full-time",
            "jobDescription": {
                "/application/jobDescription/sectionLabels": {
                    "value": {"description": "Role summary", "responsibilities": "What you will do"}
                },
                "/application/jobDescription/description": {
                    "value": "<h2>Minimum qualifications</h2><p>1+ years of experience required.</p>"
                },
                "/application/jobDescription/responsibilities": {
                    "value": "<ul><li>Own dependable services.</li><li>Ship improvements.</li></ul>"
                },
                "/application/jobDescription/requirements": {"value": "<p>Clear communication.</p>"},
                "/application/jobDescription/benefits": {"value": "<p>Flexible leave.</p>"},
                "/application/jobDescription/payTransparencyMinSalary": {"value": 120000},
                "/application/jobDescription/payTransparencyMaxSalary": {"value": 150000},
                "/application/jobDescription/payTransparencySalaryCurrency": {"value": "USD"},
                "/application/jobDescription/payTransparencySalaryPayPeriod": {"value": "Annual"}
            }
        }}});
        let text =
            description_for(&request, &response).expect("section content becomes full JD text");
        for expected in [
            "Location: Berlin, Germany",
            "Work model: Hybrid",
            "Type: Full-time",
            "Salary: 120,000 – 150,000 USD Annual",
            "Role summary:\nMinimum qualifications",
            "What you will do:\n- Own dependable services.",
            "Requirements:\nClear communication.",
            "Benefits:\nFlexible leave.",
            "1+ years of experience required.",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
        assert!(!text.contains("<p>"));

        assert_eq!(
            description_for(
                &request,
                &serde_json::json!({"data":{"jobAd":{"jobDescription":{}}}})
            ),
            None,
            "metadata without usable section content is inconclusive"
        );
    }

    #[test]
    fn ac_258_keyword_match_url_cap_overrides_provider_scan_cap() {
        let request = resolve_jd_request(
            "https://acme.careers.hibob.com/jobs/0b1c2d3e-0000-4000-8000-000000000001",
        )
        .unwrap();
        let response = serde_json::json!({"data": {"jobAd": {"jobDescription": {
            "/application/jobDescription/description": {
                "value": format!("<p>{}</p>", "x".repeat(24_000))
            }
        }}}});

        let scan_text = description_for(&request, &response).unwrap();
        assert_eq!(scan_text.encode_utf16().count(), 12_001);

        let keyword_text =
            description_for_with_text_cap(&request, &response, Some(20_000)).unwrap();
        assert_eq!(keyword_text.encode_utf16().count(), 20_001);
        assert_eq!(
            keyword_text,
            format!(
                "Description:\n{}…",
                "x".repeat(20_000 - "Description:\n".len())
            )
        );
    }

    #[test]
    fn ac_241_resolves_and_normalizes_hirehive_full_jd() {
        let slug = resolve_jd_request(
            "https://acme.hirehive.com/backend-engineer-berlin-Ab12Cd?source=career-page",
        )
        .expect("HireHive slug route resolves");
        assert_eq!(slug.provider.id(), "hirehive");
        assert_eq!(slug.job_id.as_deref(), Some("job_Ab12Cd"));
        assert_eq!(
            slug.api_url,
            "https://acme.hirehive.com/api/v2/jobs/job_Ab12Cd"
        );
        assert_eq!(
            provider_response_limit(&slug.api_url),
            Some(10 * 1024 * 1024)
        );

        let number = resolve_jd_request("https://acme.hirehive.com/job/214176/backend-engineer/")
            .expect("HireHive numeric route resolves");
        assert_eq!(number.job_id.as_deref(), Some("214176"));
        assert_eq!(
            number.api_url,
            "https://acme.hirehive.com/api/v1/jobs/214176"
        );

        for invalid in [
            "http://acme.hirehive.com/backend-engineer-Ab12Cd",
            "https://acme.hirehive.com.evil.test/backend-engineer-Ab12Cd",
            "https://nested.acme.hirehive.com/backend-engineer-Ab12Cd",
            "https://www.hirehive.com/backend-engineer-Ab12Cd",
            "https://app.hirehive.com/job/214176",
            "https://apply.hirehive.com/job/214176",
            "https://accounts.hirehive.com/job/214176",
            "https://acme.hirehive.com/backend-engineer-unsafe%2Fid",
            "https://acme.hirehive.com/jobs/backend-engineer-Ab12Cd",
            "https://acme.hirehive.com/job/not-a-number",
            "https://acme.hirehive.com/job/١٢٣",
        ] {
            assert_eq!(resolve_jd_request(invalid), None, "{invalid}");
        }

        let response = serde_json::json!({
            "id": "job_Ab12Cd",
            "title": "Backend Engineer",
            "location": "Berlin",
            "country": {"name": "Germany"},
            "type": {"name": "Full Time"},
            "published_date": "2026-10-20T09:30:00Z",
            "publishedDate": 1793724762,
            "description": {"html": "<p>Build APIs &amp; tools for ExampleCo customers.</p><p>3 years of experience required.</p>", "text": "ignored fallback"}
        });
        let text = description_for(&slug, &response).expect("matching HireHive posting has body");
        for expected in [
            "Location: Berlin, Germany",
            "Job type: Full Time",
            "Posted: 2026-10-20",
            "Build APIs & tools for ExampleCo customers.",
            "3 years of experience required.",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
        assert!(!text.contains("ignored fallback"));
        assert!(!text.contains("<p>"));

        let plain = serde_json::json!({
            "id": "job_Ab12Cd",
            "description": {"html": "", "text": "Plain-text fallback body."}
        });
        assert_eq!(
            description_for(&slug, &plain).as_deref(),
            Some("Plain-text fallback body.")
        );

        let by_number = serde_json::json!({
            "id": 214176,
            "location": "Germany",
            "publishedDate": 1793724762,
            "description": {"html": "<p>Body.</p>"}
        });
        let numeric_text = description_for(&number, &by_number).unwrap();
        assert!(numeric_text.contains("Location: Germany\n"));
        assert!(!numeric_text.contains("Germany, Germany"));
        assert!(numeric_text.contains("Posted: 2026-11-03"));

        let mut mismatched = response.clone();
        mismatched["id"] = serde_json::json!("job_Other1");
        assert_eq!(description_for(&slug, &mismatched), None);
        let mut empty = response;
        empty["description"] = serde_json::json!({"html": "<p> </p>", "text": " "});
        assert_eq!(description_for(&slug, &empty), None);
    }

    #[test]
    fn ac_242_resolves_and_normalizes_ultipro_full_jd() {
        let request = resolve_jd_request(
            "https://recruiting2.ultipro.com/EXA1000EXCO/JobBoard/0c8a6f9e-2b1d-4e57-9a3c-5d7f1e2b4c60/OpportunityDetail/?opportunityId=5E0C2B9A-7F41-4D2E-8B6A-1C9D3E7F2A10&source=career-page",
        )
        .expect("UltiPro detail page resolves");
        assert_eq!(request.provider.id(), "ultipro");
        assert_eq!(
            request.api_url,
            "https://recruiting2.ultipro.com/EXA1000EXCO/JobBoard/0c8a6f9e-2b1d-4e57-9a3c-5d7f1e2b4c60/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10"
        );
        assert_eq!(
            request.job_id.as_deref(),
            Some("5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10")
        );
        assert_eq!(
            provider_response_limit(&request.api_url),
            Some(10 * 1024 * 1024)
        );
        for host in ["recruiting.ultipro.com", "recruiting3.ultipro.ca"] {
            let url = format!(
                "https://{host}/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10"
            );
            assert_eq!(
                resolve_jd_request(&url).unwrap().provider,
                JdProvider::UltiPro
            );
        }
        for invalid in [
            "http://recruiting.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "https://recruiting.ultipro.com.evil.test/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "https://recruitingx.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "https://recruiting.ultipro.com.evil/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "https://recruiting.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=not-a-uuid",
            "https://user@recruiting.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "https://recruiting.ultipro.com:8443/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "https://recruiting.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail/other?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
        ] {
            assert_eq!(resolve_jd_request(invalid), None, "{invalid}");
        }
        assert_eq!(
            resolve_jd_request("https://recruiting.ultipro.com/Tenant/JobBoard/Board/OpportunityDetail?opportunityId=5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10&opportunityId=00000000-0000-0000-0000-000000000000")
                .unwrap()
                .job_id
                .as_deref(),
            Some("5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10"),
            "URLSearchParams.get uses the first opportunityId"
        );

        let fixture_text = description_for(
            &request,
            &serde_json::json!({"html": include_str!("../../career-ops-1.41.0/tests/fixtures/ultipro-detail-open.html")}),
        )
        .expect("embedded source fixture resolves to its exact posting");
        for expected in [
            "Job category: Store",
            "Job type: Full time",
            "Req ID: STORE001234",
        ] {
            assert!(
                fixture_text.contains(expected),
                "missing {expected} in {fixture_text}"
            );
        }
        assert!(fixture_text.contains("Help guests {in store} and online"));
        assert!(fixture_text.contains("the \"back room\" tidy"));

        let detail = serde_json::json!({
            "Id": "5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "Title": "Senior Engineer",
            "Description": "<h2>Minimum qualifications</h2><p>8+ years of experience required, including {braces} and a quoted \"phrase\".</p>",
            "Locations": [
                {"Address": {"City": "Toronto", "State": {"Code": "ON"}}},
                {"LocalizedName": "Remote Office"},
                "Toronto, ON"
            ],
            "JobLocationType": 2.0,
            "FullTime": false,
            "JobCategoryName": "Technology\nPlatforms",
            "PayRangeVisible": true,
            "PayRange": {"PayRangeMinimum": "100,000", "PayRangeMaximum": "120,000"},
            "PayRangeCurrencyCode": "CAD",
            "CompensationAmount": {"Value": "$110k", "Code": "CAD"},
            "Salaried": true,
            "TravelRequired": false,
            "TravelDescription": "Occasional travel",
            "PostedDate": "2026-10-09T22:47:25.736Z",
            "RequisitionNumber": "REQ-123",
            "OpportunityIsClosed": true,
            "SkillCriteria": [
                {"Required": false, "SkillName": "Kubernetes", "SkillDescription": "Production systems"},
                {"Required": true, "SkillName": "Rust", "MinimumScaleValueCode": "A", "MinimumScaleValueDescription": "Advanced", "SkillDescription": "Systems programming"}
            ],
            "BehaviorCriteria": [{"Required": true, "BehaviorName": "Collaboration", "BehaviorDescription": "Clear communication"}],
            "MotivationCriteria": [{"Required": false, "MotivationName": "Learning", "MotivationDescription": "Curiosity"}],
            "EducationCriteria": [{"Required": true, "DegreeName": "Bachelor's", "MajorName": "Computer Science", "Related": true}],
            "WorkExperienceCriteria": [
                {"Required": true, "MinimumRequiredYears": 5, "MaximumRequiredYears": 8, "Description": "Relevant experience"},
                {"Required": false, "MaximumRequiredYears": 2}
            ],
            "LicenseAndCertificationCriteria": [{"Required": true, "LicenseAndCertificationName": "P.Eng."}]
        });
        let html =
            format!("<script>new US.Opportunity.CandidateOpportunityDetail({detail});</script>");
        let text = description_for(&request, &serde_json::json!({"html": html}))
            .expect("identity-matched open and closed records both carry their JD");
        for expected in [
            "Location: Toronto, ON / Remote Office",
            "Work model: Remote",
            "Job type: Part time",
            "Job category: Technology Platforms",
            "Pay range: 100,000 to 120,000 CAD",
            "Salary: $110k CAD per year",
            "Travel required: No (Occasional travel)",
            "Posted: 2026-10-09",
            "Req ID: REQ-123",
            "Applications closed (OpportunityIsClosed: true)",
            "- Skill (required): Rust: Advanced: Systems programming",
            "- Skill (preferred): Kubernetes: Production systems",
            "- Behavior (required): Collaboration: Clear communication",
            "- Motivation (preferred): Learning: Curiosity",
            "- Education (required): Bachelor's or better in Computer Science or related field",
            "- Experience (required): 5-8 years: Relevant experience",
            "- Experience (preferred): Up to 2 years",
            "- License or certification (required): P.Eng.",
            "8+ years of experience required, including {braces} and a quoted \"phrase\".",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
        assert!(
            text.find("- Skill (required)").unwrap() < text.find("- Skill (preferred)").unwrap(),
            "required criteria precede preferred criteria"
        );

        let mut mismatched = detail.clone();
        mismatched["Id"] = serde_json::json!("00000000-0000-4000-8000-000000000000");
        let mismatched = format!("CandidateOpportunityDetail({mismatched})");
        assert_eq!(
            description_for(&request, &serde_json::json!({"html": mismatched})),
            None
        );
        let no_description = format!(
            "CandidateOpportunityDetail({})",
            serde_json::json!({"Id": "5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10", "Title": "Engineer", "Description": "<p> </p>"})
        );
        assert_eq!(
            description_for(&request, &serde_json::json!({"html": no_description})),
            None
        );
        assert_eq!(
            description_for(&request, &serde_json::json!({"html": "no detail marker"})),
            None
        );
        assert_eq!(
            description_for(
                &request,
                &serde_json::json!({"html": "CandidateOpportunityDetail({malformed})"})
            ),
            None
        );
        let long_description = format!("<p>{}</p>", "x".repeat(13_000));
        let long_record = serde_json::json!({
            "Id": "5e0c2b9a-7f41-4d2e-8b6a-1c9d3e7f2a10",
            "Title": "Engineer",
            "Description": long_description
        });
        let long_html = format!("CandidateOpportunityDetail({long_record})");
        let capped = description_for(&request, &serde_json::json!({"html": long_html})).unwrap();
        assert_eq!(capped.encode_utf16().count(), 12_001);
        assert!(capped.ends_with('…'));
    }

    #[test]
    fn ac_243_resolves_and_normalizes_zoho_recruit_full_jd() {
        let request = resolve_jd_request(
            "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853029/Senior-DevOps-Engineer?source=careers",
        )
        .expect("Zoho Recruit posting resolves to its own page");
        assert_eq!(request.provider.id(), "zoho-recruit");
        assert_eq!(request.job_id.as_deref(), Some("100000000001853029"));
        assert_eq!(
            request.api_url,
            "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853029"
        );
        assert_eq!(
            provider_response_limit(&request.api_url),
            Some(10 * 1024 * 1024)
        );
        for region in ["com", "ca", "eu", "in", "com.au", "jp", "sa", "com.cn"] {
            let url =
                format!("https://exampleco.zohorecruit.{region}/jobs/Careers/100000000001853029/");
            assert_eq!(
                resolve_jd_request(&url).unwrap().api_url,
                format!("https://exampleco.zohorecruit.{region}/jobs/Careers/100000000001853029")
            );
        }
        for invalid in [
            "http://exampleco.zohorecruit.com/jobs/Careers/100000000001853029",
            "https://exampleco.zohorecruit.com.evil.test/jobs/Careers/100000000001853029",
            "https://exampleco.evilzohorecruit.com/jobs/Careers/100000000001853029",
            "https://exampleco.zohorecruit.xyz/jobs/Careers/100000000001853029",
            "https://exampleco.zohorecruit.com/jobs/Careers",
            "https://exampleco.zohorecruit.com/jobs/Careers/not-an-id",
            "https://exampleco.zohorecruit.com/jobs/Careers/100000000001853029/one/two",
            "https://user@exampleco.zohorecruit.com/jobs/Careers/100000000001853029",
        ] {
            assert_eq!(resolve_jd_request(invalid), None, "{invalid}");
        }

        let open = description_for(
            &request,
            &serde_json::json!({"html": include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-detail.html")}),
        )
        .expect("Zoho fixture's escaped JSON string parses without executing its script");
        for expected in [
            "Work model: Remote",
            "Job type: Full time",
            "Salary: 65.000 EUR-75.000 EUR",
            "Posted: 2026-05-14",
            "Senior DevOps Engineer / Ruby & Rails",
            "What you'll do: pair daily",
        ] {
            assert!(open.contains(expected), "missing {expected:?} in {open:?}");
        }
        assert!(!open.contains("<span"));

        let closed_request =
            resolve_jd_request("https://exampleco.zohorecruit.com/jobs/Careers/100000000009803001")
                .unwrap();
        let closed = description_for(
            &closed_request,
            &serde_json::json!({"html": include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-detail-locked.html")}),
        )
        .expect("filled records still provide their page's full description");
        assert!(closed.contains("Location: New Britain, United States"));
        assert!(
            closed.contains("Applications closed (the career site shows the posting as filled)")
        );

        assert_eq!(
            description_for(
                &request,
                &serde_json::json!({"html": include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-detail-gone.html")})
            ),
            None,
            "removed postings have no embedded record"
        );
        assert_eq!(
            description_for(
                &request,
                &serde_json::json!({"html": "var jobs = JSON.parse('{bad}');"})
            ),
            None,
            "malformed embedded JSON is inconclusive"
        );
        assert_eq!(
            unescape_zoho_js_string(r"A\x42\u0043\u{1f600}\n").as_deref(),
            Some("ABC😀\n")
        );
        assert_eq!(
            unescape_zoho_js_string(r"A\/B\-C\'D\q").as_deref(),
            Some("A/B-C'Dq")
        );
        assert_eq!(
            unescape_zoho_js_string("first\\\nsecond").as_deref(),
            Some("firstsecond")
        );
        assert_eq!(
            unescape_zoho_js_string(r"\u{not closed").as_deref(),
            Some("u{not closed")
        );
        assert_eq!(unescape_zoho_js_string(r"\u{110000}"), None);
        assert_eq!(unescape_zoho_js_string(r"\uD800"), None);

        let long_record = serde_json::json!({
            "id": "100000000001853029",
            "Posting_Title": "Engineer",
            "Job_Description": format!("<p>{}</p>", "x".repeat(13_000))
        });
        let long_html = format!("var jobs = JSON.parse('{long_record}');");
        let capped = description_for(&request, &serde_json::json!({"html": long_html})).unwrap();
        assert_eq!(capped.encode_utf16().count(), 12_001);
        assert!(capped.ends_with('…'));
    }

    #[test]
    fn ac_233_resolves_and_normalizes_lever_and_ashby_full_jd() {
        let lever = resolve_jd_request("https://jobs.lever.co/acme/abc-123?source=careers")
            .expect("canonical Lever job resolves");
        assert_eq!(lever.provider, JdProvider::Lever);
        assert_eq!(
            lever.api_url,
            "https://api.lever.co/v0/postings/acme/abc-123"
        );
        let eu_lever = resolve_jd_request("https://jobs.eu.lever.co/acme/abc-123/apply/")
            .expect("EU Lever apply path resolves");
        assert_eq!(
            eu_lever.api_url,
            "https://api.eu.lever.co/v0/postings/acme/abc-123"
        );

        let lever_text = description_for(
            &lever,
            &serde_json::json!({
                "descriptionPlain": "Minimum qualifications\n8+ years of experience",
                "lists": [{
                    "text": "Preferred qualifications",
                    "content": "<ul><li>12 years in strategy</li></ul>"
                }],
                "additional": "<p>Additional role information.</p>",
                "categories": {"location": "New York", "team": "Product"}
            }),
        )
        .expect("Lever response contains full text");
        assert!(lever_text.contains("Minimum qualifications\n8+ years of experience"));
        assert!(lever_text.contains("Preferred qualifications"));
        assert!(lever_text.contains("12 years in strategy"));
        assert!(lever_text.contains("Additional role information."));
        assert!(lever_text.contains("Location: New York"));
        assert!(!lever_text.contains("<li>"));
        let requirement = crate::experience_filter::parse_years_requirement(&lever_text);
        assert_eq!(
            crate::experience_filter::format_years_segment(Some(&requirement), "unknown"),
            "8+"
        );
        let html_intro = description_for(
            &lever,
            &serde_json::json!({
                "descriptionPlain": "  ",
                "description": "<h2>Minimum qualifications</h2><p>6 years of experience</p>"
            }),
        )
        .expect("Lever HTML intro is a JD fallback");
        assert!(html_intro.contains("6 years of experience"));
        let capped = description_for(
            &lever,
            &serde_json::json!({"descriptionPlain": "😀".repeat(30_001)}),
        )
        .expect("long Lever JD remains available at the cap");
        assert_eq!(capped.encode_utf16().count(), 60_000);

        let ashby = resolve_jd_request(
            "https://jobs.ashbyhq.com/acme/aaaaaaaa-0000-0000-0000-000000000001/application",
        )
        .expect("Ashby application path resolves");
        assert_eq!(ashby.provider, JdProvider::Ashby);
        assert_eq!(
            ashby.api_url,
            "https://api.ashbyhq.com/posting-api/job-board/acme"
        );
        let ashby_text = description_for(
            &ashby,
            &serde_json::json!({
                "jobs": [{
                    "id": "AAAAAAAA-0000-0000-0000-000000000001",
                    "descriptionPlain": "Required qualifications\n5+ years of experience",
                    "location": "Remote, US",
                    "secondaryLocations": [{"location": "Canada"}],
                    "employmentType": "FullTime",
                    "workplaceType": "Hybrid",
                    "isRemote": true,
                    "isListed": false
                }]
            }),
        )
        .expect("Ashby board contains the requested posting");
        assert!(ashby_text.contains("5+ years of experience"));
        assert!(ashby_text.contains("Additional locations: Canada"));
        assert!(ashby_text.contains("Work model: Hybrid"));
        assert!(ashby_text.contains("Not currently listed (isListed: false)"));
        assert!(!ashby_text.contains("Work model: Remote"));

        for raw in [
            "http://jobs.lever.co/acme/abc-123",
            "https://jobs.lever.co.evil.test/acme/abc-123",
            "https://jobs.lever.co:8443/acme/abc-123",
            "https://user@jobs.lever.co/acme/abc-123",
            "https://jobs.lever.co/acme/../abc-123",
            "https://jobs.lever.co/acme/abc%2F123",
            "https://jobs.lever.co/acme/bad%21id",
            "https://jobs.ashbyhq.com.evil.test/acme/abc-123",
            "https://jobs.ashbyhq.com/acme/abc-123/extra",
            "https://jobs.ashbyhq.com/acme/job%21id",
        ] {
            assert_eq!(resolve_jd_request(raw), None, "{raw}");
        }
    }
}
