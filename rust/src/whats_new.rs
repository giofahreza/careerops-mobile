use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::json;
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::{
    AppState,
    inbox_rank::{self, FitTargets},
    posting_urls,
    tracker::{self, Application},
    workplace_policy::{self, WorkplacePolicy},
};

const DEFAULT_OFFER_LIMIT: usize = 24;
const MAX_OFFER_LIMIT: usize = 200;
const DAY_MS: f64 = 86_400_000.0;
const AGGREGATOR_SUPPLEMENT: &str = include_str!("aggregator_supplement.txt");

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Offer {
    url: String,
    company: String,
    title: String,
    location: String,
    posted_at: String,
    ats: String,
    source: &'static str,
}

#[derive(Clone, Debug)]
struct PostingId {
    url: String,
    host: String,
}

#[derive(Clone, Debug)]
struct EvaluatedApplication {
    company_role_key: String,
    application: Application,
}

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let query = request.uri().query().unwrap_or_default();
    let days = resolve_days(query_value(query, "days").as_deref());
    let offer_limit = resolve_offer_limit(query_value(query, "limit").as_deref());
    let cutoff = Utc::now().timestamp_millis() as f64 - days * DAY_MS;

    let scan_history_path = data_root.join("data").join("scan-history.tsv");
    let scan_history = match fs::read(&scan_history_path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Json(json!({"offers": [], "count": 0})).into_response();
        }
        Err(error) => {
            return error_with_empty(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("scan history could not be read: {error}"),
            );
        }
    };

    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let tracker_text = match fs::read(&tracker_file) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => {
            return error_with_empty(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
        }
    };
    let applications = tracker::parse_applications(&tracker_text, data_root, code_root);
    let evaluated = applications
        .into_iter()
        .filter_map(|application| {
            let company = normalize_text_key(&application.company, " ");
            if company.is_empty() {
                return None;
            }
            let key = format!("{}|{}", company, normalize_text_key(&application.role, " "));
            Some(EvaluatedApplication {
                company_role_key: key,
                application,
            })
        })
        .collect::<Vec<_>>();

    let workplace = match workplace_policy::load(data_root, state.portals_override.as_deref()) {
        Ok(policy) => policy,
        Err(message) => {
            return error_with_empty(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("workplace geography policy could not be read: {message}"),
            );
        }
    };
    let aggregator_domains = aggregator_domains(code_root);
    let raw_tracker = raw_tracker_path(data_root, code_root);
    let resolved_tracker = fs::canonicalize(&tracker_file).unwrap_or_else(|_| tracker_file.clone());
    let tracker_link_dirs = unique_paths([
        resolved_tracker.parent().map(Path::to_path_buf),
        raw_tracker.parent().map(Path::to_path_buf),
    ]);
    let root_real = fs::canonicalize(data_root).unwrap_or_else(|_| data_root.to_path_buf());

    let mut report_cache: HashMap<usize, Option<Option<String>>> = HashMap::new();
    let pool = match collect_offers(
        &scan_history,
        cutoff,
        &evaluated,
        workplace.as_ref(),
        &aggregator_domains,
        &tracker_link_dirs,
        data_root,
        &root_real,
        &mut report_cache,
    ) {
        Ok(pool) => pool,
        Err(message) => return error_with_empty(StatusCode::INTERNAL_SERVER_ERROR, &message),
    };

    let profile_file = crate::profile::profile_path(data_root, state.profile_override.as_deref());
    let profile_text = match fs::read(&profile_file) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => {
            return error_with_empty(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
        }
    };
    let profile = if profile_text.is_empty() {
        YamlValue::Null
    } else {
        match serde_yaml_ng::from_str::<YamlValue>(&profile_text) {
            Ok(profile) => profile,
            Err(error) => {
                return error_with_empty(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        }
    };
    let targets = inbox_rank::targets_from_profile(&profile);
    let count = pool.len();
    let offers = rank_and_limit(pool, &targets, offer_limit);
    Json(json!({"offers": offers, "count": count})).into_response()
}

#[allow(clippy::too_many_arguments)]
fn collect_offers(
    content: &str,
    cutoff: f64,
    evaluated: &[EvaluatedApplication],
    workplace: Option<&WorkplacePolicy>,
    aggregator_domains: &HashSet<String>,
    tracker_link_dirs: &[PathBuf],
    data_root: &Path,
    root_real: &Path,
    report_cache: &mut HashMap<usize, Option<Option<String>>>,
) -> Result<Vec<Offer>, String> {
    let rows = content.split('\n').collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut pool = Vec::new();
    let mut count = 0usize;
    let mut any_dated = false;

    for row in rows.iter().skip(1).rev() {
        let columns = row.split('\t').collect::<Vec<_>>();
        let timestamp = columns.get(1).and_then(|value| parse_timestamp(value));
        if let Some(timestamp) = timestamp {
            any_dated = true;
            if timestamp < cutoff {
                continue;
            }
        } else {
            continue;
        }
        add_row(
            &columns,
            evaluated,
            workplace,
            aggregator_domains,
            tracker_link_dirs,
            data_root,
            root_real,
            report_cache,
            &mut seen,
            &mut pool,
            &mut count,
        )?;
    }

    if count == 0 && !any_dated {
        for row in rows.iter().skip(1).rev() {
            let columns = row.split('\t').collect::<Vec<_>>();
            add_row(
                &columns,
                evaluated,
                workplace,
                aggregator_domains,
                tracker_link_dirs,
                data_root,
                root_real,
                report_cache,
                &mut seen,
                &mut pool,
                &mut count,
            )?;
        }
    }
    Ok(pool)
}

#[allow(clippy::too_many_arguments)]
fn add_row(
    columns: &[&str],
    evaluated: &[EvaluatedApplication],
    workplace: Option<&WorkplacePolicy>,
    aggregator_domains: &HashSet<String>,
    tracker_link_dirs: &[PathBuf],
    data_root: &Path,
    root_real: &Path,
    report_cache: &mut HashMap<usize, Option<Option<String>>>,
    seen: &mut HashSet<String>,
    pool: &mut Vec<Offer>,
    count: &mut usize,
) -> Result<(), String> {
    let value = |index: usize| columns.get(index).copied().unwrap_or_default();
    let url = value(0);
    let status = value(5);
    if Regex::new("(?i)expired")
        .expect("valid regex")
        .is_match(status)
    {
        if !url.is_empty() {
            seen.insert(url.to_owned());
        }
        return Ok(());
    }
    if url.is_empty()
        || !starts_http(url)
        || Regex::new("(?i)skipped|expired")
            .expect("valid regex")
            .is_match(status)
        || seen.contains(url)
    {
        return Ok(());
    }

    let company = value(4).trim();
    let title = value(3).trim();
    if is_evaluated(
        evaluated,
        company,
        title,
        url,
        aggregator_domains,
        tracker_link_dirs,
        data_root,
        root_real,
        report_cache,
    )? {
        return Ok(());
    }
    let location = value(6).trim();
    if workplace.is_some_and(|policy| !policy.eligible(location, title)) {
        return Ok(());
    }

    seen.insert(url.to_owned());
    *count += 1;
    let first_seen = value(1);
    let posted_at = if Regex::new(r"^\d{4}-\d{2}-\d{2}$")
        .expect("valid regex")
        .is_match(first_seen)
    {
        first_seen.to_owned()
    } else {
        String::new()
    };
    let portal = value(2).trim();
    let ats = portal.strip_suffix("-full").unwrap_or(portal).trim();
    pool.push(Offer {
        url: url.to_owned(),
        company: company.to_owned(),
        title: title.to_owned(),
        location: location.to_owned(),
        posted_at,
        ats: if ats.is_empty() {
            "other".into()
        } else {
            ats.to_owned()
        },
        source: "whats-new",
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn is_evaluated(
    evaluated: &[EvaluatedApplication],
    company: &str,
    title: &str,
    scanned_url: &str,
    aggregator_domains: &HashSet<String>,
    tracker_link_dirs: &[PathBuf],
    data_root: &Path,
    root_real: &Path,
    report_cache: &mut HashMap<usize, Option<Option<String>>>,
) -> Result<bool, String> {
    if company.is_empty() || normalize_text_key(company, " ").is_empty() {
        return Ok(false);
    }
    let key = format!(
        "{}|{}",
        normalize_text_key(company, " "),
        normalize_text_key(title, " ")
    );
    let matches = evaluated
        .iter()
        .enumerate()
        .filter(|(_, row)| row.company_role_key == key)
        .collect::<Vec<_>>();
    if matches.is_empty() {
        return Ok(false);
    }
    let scanned = posting_id(scanned_url);
    let Some(scanned) = scanned else {
        return Ok(true);
    };
    for (index, row) in matches {
        let tracker_url = posting_id(&row.application.url);
        let evaluated_url = if tracker_url.is_some() {
            tracker_url
        } else {
            if let std::collections::hash_map::Entry::Vacant(entry) = report_cache.entry(index) {
                let report = read_linked_report(
                    &row.application,
                    index,
                    tracker_link_dirs,
                    data_root,
                    root_real,
                )?;
                entry.insert(Some(report));
            }
            report_cache
                .get(&index)
                .and_then(|value| value.as_ref())
                .and_then(|value| value.as_ref())
                .and_then(|report| report_url(report))
                .as_deref()
                .and_then(posting_id)
        };
        let Some(evaluated_url) = evaluated_url else {
            return Ok(true);
        };
        if !distinct_postings(&evaluated_url, &scanned, aggregator_domains) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_linked_report(
    application: &Application,
    _index: usize,
    tracker_link_dirs: &[PathBuf],
    data_root: &Path,
    root_real: &Path,
) -> Result<Option<String>, String> {
    let Some(link) = posting_urls::sole_markdown_link_target(&application.report) else {
        return Ok(None);
    };
    let mut candidates = Vec::new();
    for directory in tracker_link_dirs
        .iter()
        .chain(std::iter::once(&data_root.to_path_buf()))
    {
        let path = PathBuf::from(&link);
        let candidate = if path.is_absolute() {
            path
        } else {
            directory.join(path)
        };
        if candidate.extension().and_then(|value| value.to_str()) != Some("md")
            || is_reserved_report(
                candidate
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default(),
            )
            || candidates.contains(&candidate)
        {
            continue;
        }
        candidates.push(candidate);
    }
    for candidate in candidates {
        let canonical = match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                continue;
            }
            Err(error) => {
                return Err(report_read_error(&candidate, data_root, &error));
            }
        };
        if !canonical.starts_with(root_real) {
            continue;
        }
        return match fs::read(&canonical) {
            Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                continue;
            }
            Err(error) => Err(report_read_error(&candidate, data_root, &error)),
        };
    }
    Ok(None)
}

fn report_read_error(candidate: &Path, root: &Path, error: &std::io::Error) -> String {
    let relative = candidate.strip_prefix(root).unwrap_or(candidate);
    let code = match error.raw_os_error() {
        Some(13) => "EACCES",
        Some(20) => "ENOTDIR",
        Some(21) => "EISDIR",
        Some(40) => "ELOOP",
        _ => "",
    };
    let detail = if code.is_empty() {
        error.to_string()
    } else {
        format!("{code}: {error}")
    };
    format!("report {} could not be read: {detail}", relative.display())
}

fn report_url(report: &str) -> Option<String> {
    let pattern = Regex::new(r"\*\*URL:\*\*[ \t]*(\S+)").expect("valid URL header regex");
    let token = pattern.captures(report)?.get(1)?.as_str();
    Some(unwrap_report_url_token(token))
}

fn unwrap_report_url_token(token: &str) -> String {
    let mut value = token.to_owned();
    let mut depth = 0isize;
    for character in value.chars() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
    }
    loop {
        match value.chars().last() {
            Some(',' | '.' | ';') => {
                value.pop();
            }
            Some(')') if depth < 0 => {
                value.pop();
                depth += 1;
            }
            _ => break,
        }
    }
    value
        .strip_prefix('<')
        .unwrap_or(&value)
        .strip_suffix('>')
        .unwrap_or_else(|| value.strip_prefix('<').unwrap_or(&value))
        .to_owned()
}

fn distinct_postings(a: &PostingId, b: &PostingId, aggregators: &HashSet<String>) -> bool {
    let domain_a = aggregator_domain(&a.url, aggregators);
    let domain_b = aggregator_domain(&b.url, aggregators);
    if domain_a.is_some() || domain_b.is_some() {
        let id_a = aggregator_posting_id(&a.url, domain_a.as_deref());
        let id_b = aggregator_posting_id(&b.url, domain_b.as_deref());
        return matches!((domain_a, id_a, domain_b, id_b),
            (Some(domain_a), Some(id_a), Some(domain_b), Some(id_b))
                if domain_a == domain_b && id_a != id_b);
    }
    a.host == b.host && posting_url_relation(&a.url, &b.url)
}

fn posting_url_relation(a: &str, b: &str) -> bool {
    let (key_a, language_a, script_a) = posting_language_key(a);
    let (key_b, language_b, script_b) = posting_language_key(b);
    if key_a.is_empty() || key_b.is_empty() {
        return false;
    }
    if key_a != key_b && !same_job_spelling(&key_a, &key_b, a, b) {
        return true;
    }
    if language_a == language_b {
        return !language_a.is_empty()
            && !script_a.is_empty()
            && !script_b.is_empty()
            && script_a != script_b;
    }
    !language_a.is_empty() && !language_b.is_empty()
}

fn posting_language_key(raw: &str) -> (String, String, String) {
    let Ok(mut url) = Url::parse(raw.trim()) else {
        return (
            posting_urls::normalize_url(raw).unwrap_or_default(),
            String::new(),
            String::new(),
        );
    };
    if !matches!(url.scheme(), "http" | "https") {
        return (String::new(), String::new(), String::new());
    }
    let mut language = String::new();
    let mut script = String::new();
    let pairs = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    let mut keep = Vec::new();
    for (name, value) in pairs {
        if is_language_param(&name) {
            if language.is_empty() {
                language = language_subtag(&value);
                script = posting_script(&value);
            }
        } else {
            keep.push((name, value));
        }
    }
    url.set_query(None);
    if !keep.is_empty() {
        url.query_pairs_mut()
            .extend_pairs(keep.iter().map(|(key, value)| (key, value)));
    }
    let fragment = url.fragment().unwrap_or_default().to_owned();
    if language.is_empty()
        && let Some(query) = fragment_language_query(&fragment)
    {
        for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if is_language_param(&name) && !value.is_empty() {
                language = language_subtag(&value);
                script = posting_script(&value);
                break;
            }
        }
    }
    (
        posting_urls::normalize_url(url.as_str()).unwrap_or_default(),
        language,
        script,
    )
}

fn fragment_language_query(fragment: &str) -> Option<&str> {
    let fragment = fragment.strip_prefix('!').unwrap_or(fragment);
    let (path, query) = fragment.split_once('?')?;
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let kind = parts.next()?;
    let _id = parts.next()?;
    if parts.next().is_some()
        || !kind.eq_ignore_ascii_case("job") && !kind.eq_ignore_ascii_case("jobs")
    {
        return None;
    }
    Some(query)
}

fn is_language_param(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "language" | "lang" | "locale"
    )
}

fn language_subtag(raw: &str) -> String {
    let value = raw.trim().replace('_', "-");
    let first = value.split('-').next().unwrap_or_default();
    if !first.is_empty() && first.chars().all(|ch| ch.is_ascii_alphabetic()) {
        first.to_lowercase()
    } else {
        value.to_lowercase()
    }
}

fn posting_script(raw: &str) -> String {
    let subtags = raw
        .trim()
        .replace('_', "-")
        .split('-')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if let Some(script) = subtags.iter().find(|part| {
        part.len() == 4
            && part
                .chars()
                .all(|character| character.is_ascii_alphabetic())
    }) {
        let mut chars = script.chars();
        return chars
            .next()
            .map(|first| first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase())
            .unwrap_or_default();
    }
    let language = subtags
        .first()
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_default();
    let region = subtags.iter().skip(1).find(|part| {
        part.len() == 2
            && part
                .chars()
                .all(|character| character.is_ascii_alphabetic())
            || part.len() == 3 && part.chars().all(|character| character.is_ascii_digit())
    });
    match (
        language.as_str(),
        region.map(|value| value.to_ascii_uppercase()).as_deref(),
    ) {
        ("zh", Some("TW" | "HK" | "MO")) => "Hant".into(),
        ("zh", Some("CN" | "SG")) => "Hans".into(),
        ("sr", Some("RS" | "ME")) => "Cyrl".into(),
        ("az" | "uz", Some("AZ" | "UZ")) => "Latn".into(),
        _ => String::new(),
    }
}

fn same_job_spelling(key_a: &str, key_b: &str, raw_a: &str, raw_b: &str) -> bool {
    let Some(canonical_a) = posting_urls::canonical_job_key(key_a) else {
        return false;
    };
    if canonical_a != posting_urls::canonical_job_key(key_b).unwrap_or_default() {
        return false;
    }
    if !canonical_a.contains("://") {
        return true;
    }
    let (Ok(key_a), Ok(raw_a), Ok(raw_b)) = (
        Url::parse(&canonical_a),
        Url::parse(raw_a),
        Url::parse(raw_b),
    ) else {
        return false;
    };
    let host = key_a.host_str().unwrap_or_default();
    let path_fold_host = Regex::new(r"^(?:jobs\.(?:eu\.)?lever\.co|jobs\.ashbyhq\.com|apply\.workable\.com|[\w-]+\.wd[\w-]*\.myworkdayjobs\.com|wd[\w-]*\.myworkdaysite\.com|jobs\.jobvite\.com|[\w-]+\.teamtailor\.com|[\w-]+\.recruitee\.com)$")
        .expect("valid path-fold host regex");
    path_fold_host.is_match(host) && raw_a.query() == raw_b.query()
}

fn posting_id(raw: &str) -> Option<PostingId> {
    let key = posting_urls::normalize_url(raw)?;
    let parsed = Url::parse(&key).ok()?;
    let mut host = parsed.host_str()?.to_owned();
    if let Some(port) = parsed.port() {
        host.push(':');
        host.push_str(&port.to_string());
    }
    Some(PostingId {
        url: raw.to_owned(),
        host,
    })
}

fn aggregator_domains(code_root: &Path) -> HashSet<String> {
    let source = env::var_os("CAREER_OPS_AGGREGATOR_DOMAINS")
        .map(PathBuf::from)
        .unwrap_or_else(|| code_root.join("data-static/aggregator-domains.txt"));
    let mut domains = AGGREGATOR_SUPPLEMENT
        .lines()
        .map(str::trim)
        .filter(|domain| !domain.is_empty())
        .map(str::to_lowercase)
        .collect::<HashSet<_>>();
    if let Ok(contents) = fs::read_to_string(source) {
        for line in contents.lines() {
            let domain = line
                .split('#')
                .next()
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            if !domain.is_empty() {
                domains.insert(domain);
            }
        }
    }
    domains
}

fn aggregator_domain(raw: &str, domains: &HashSet<String>) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let mut host = url.host_str()?.to_ascii_lowercase();
    if host.len() > 1 && host.ends_with('.') && !host.ends_with("..") {
        host.pop();
    }
    if let Some(domain) = domains
        .iter()
        .filter(|domain| host == domain.as_str() || host.ends_with(&format!(".{domain}")))
        .max_by_key(|domain| domain.len())
    {
        return Some(domain.clone());
    }
    let segments = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    (Regex::new(r"^jobs(?:\.eu)?\.lever\.co$")
        .expect("valid Lever regex")
        .is_match(&host)
        && segments
            .first()
            .is_some_and(|segment| segment.eq_ignore_ascii_case("jobgether")))
    .then(|| "jobgether.com".into())
}

fn aggregator_posting_id(raw: &str, domain: Option<&str>) -> Option<String> {
    let domain = domain?;
    let url = Url::parse(raw.trim()).ok()?;
    let query = url.query_pairs().collect::<Vec<_>>();
    match domain {
        "indeed.com" => query
            .iter()
            .find(|(name, _)| name == "jk")
            .or_else(|| query.iter().find(|(name, _)| name == "vjk"))
            .map(|(_, value)| value.to_string())
            .filter(|id| Regex::new(r"^[\w-]+$").unwrap().is_match(id)),
        "linkedin.com" => posting_urls::canonical_job_key(raw)
            .and_then(|key| key.strip_prefix("linkedin.com:").map(str::to_owned)),
        "himalayas.app" => {
            let parts = url
                .path()
                .split('/')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>();
            (parts.len() == 4
                && parts[0] == "companies"
                && parts[2] == "jobs"
                && url.query_pairs().all(|(name, _)| name.starts_with("utm_")))
            .then(|| format!("{}/{}", parts[1], parts[3]))
        }
        "jobgether.com" => {
            let parts = url
                .path()
                .split('/')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>();
            (parts.len() >= 2 && parts[0].eq_ignore_ascii_case("jobgether"))
                .then(|| parts[1].to_lowercase())
        }
        "builtinchicago.org"
        | "builtinnyc.com"
        | "builtinseattle.com"
        | "builtincharlotte.com"
        | "builtinlondon.uk"
        | "builtinbristol.uk" => {
            let pattern = Regex::new(r"(?i)^/job/[^/]+/(\d+)/?$").unwrap();
            pattern
                .captures(url.path())
                .and_then(|capture| capture.get(1).map(|id| id.as_str().to_owned()))
        }
        "jobicy.com" => Regex::new(r"(?i)^/jobs/(\d+)-[^/]+/?$")
            .unwrap()
            .captures(url.path())
            .and_then(|capture| capture.get(1).map(|id| id.as_str().to_owned())),
        "wellfound.com" => Regex::new(r"(?i)^/jobs/(\d+)-[^/]+/?$")
            .unwrap()
            .captures(url.path())
            .and_then(|capture| capture.get(1).map(|id| id.as_str().to_owned())),
        _ => None,
    }
}

fn raw_tracker_path(data_root: &Path, code_root: &Path) -> PathBuf {
    if let Ok(value) = env::var("CAREER_OPS_TRACKER") {
        let value = value.trim();
        if !value.is_empty() {
            let path = PathBuf::from(value);
            return if path.is_absolute() {
                path
            } else {
                code_root.join(path)
            };
        }
    }
    let data_layout = data_root.join("data/applications.md");
    if data_layout.exists() {
        data_layout
    } else {
        data_root.join("applications.md")
    }
}

fn unique_paths(paths: [Option<PathBuf>; 2]) -> Vec<PathBuf> {
    let mut result = Vec::new();
    for path in paths.into_iter().flatten() {
        if !result.contains(&path) {
            result.push(path);
        }
    }
    result
}

fn is_reserved_report(file: &str) -> bool {
    Regex::new(r"^\d+-RESERVED\.md$")
        .expect("valid reserved report regex")
        .is_match(file)
}

fn normalize_text_key(value: &str, separator: &str) -> String {
    let normalized = value
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|character| *character != '\u{0307}')
        .collect::<String>();
    let pattern = Regex::new(r"[^\p{L}\p{M}\p{N}]+").expect("valid Unicode normalization regex");
    pattern
        .replace_all(&normalized, separator)
        .trim()
        .to_owned()
}

fn starts_http(value: &str) -> bool {
    value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || value
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn parse_timestamp(value: &str) -> Option<f64> {
    let value = value.trim();
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis() as f64);
    }
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return Some(date.timestamp_millis() as f64);
    }
    for format in ["%Y/%m/%d", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(date) = NaiveDateTime::parse_from_str(value, format) {
            return Some(date.and_utc().timestamp_millis() as f64);
        }
    }
    None
}

fn query_value(query: &str, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn resolve_days(raw: Option<&str>) -> f64 {
    let Some(raw) = raw else { return 7.0 };
    let Some(value) = js_number(raw) else {
        return 7.0;
    };
    if value == 0.0 || value.is_nan() {
        return 7.0;
    }
    value.clamp(1.0, 30.0)
}

fn resolve_offer_limit(raw: Option<&str>) -> usize {
    let Some(raw) = raw else {
        return DEFAULT_OFFER_LIMIT;
    };
    let text = raw.trim();
    if text.is_empty() {
        return DEFAULT_OFFER_LIMIT;
    }
    let Some(value) = js_number(text) else {
        return DEFAULT_OFFER_LIMIT;
    };
    if !value.is_finite() || value.fract() != 0.0 {
        return DEFAULT_OFFER_LIMIT;
    }
    value.clamp(1.0, MAX_OFFER_LIMIT as f64) as usize
}

fn js_number(raw: &str) -> Option<f64> {
    let value = raw.trim();
    if value.is_empty() {
        return Some(0.0);
    }
    match value {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    let radix = if let Some(value) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some((16, value))
    } else if let Some(value) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        Some((2, value))
    } else {
        value
            .strip_prefix("0o")
            .or_else(|| value.strip_prefix("0O"))
            .map(|value| (8, value))
    };
    if let Some((radix, digits)) = radix {
        return u64::from_str_radix(digits, radix)
            .ok()
            .map(|number| number as f64);
    }
    value.parse().ok()
}

fn rank_and_limit(pool: Vec<Offer>, targets: &FitTargets, limit: usize) -> Vec<Offer> {
    let mut scored = pool
        .into_iter()
        .enumerate()
        .map(|(index, offer)| {
            let score = inbox_rank::score_posting(&offer.title, &offer.location, targets)
                .map(|fit| fit.score);
            (index, offer, score)
        })
        .collect::<Vec<_>>();
    scored.sort_by(|left, right| {
        match (left.2, right.2) {
            (Some(a), Some(b)) if a != b => b.total_cmp(&a),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        }
        .then_with(|| right.1.posted_at.cmp(&left.1.posted_at))
        .then_with(|| left.0.cmp(&right.0))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, offer, _)| offer)
        .collect()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({"error": message}))).into_response()
}

fn error_with_empty(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(json!({"error": message, "offers": [], "count": 0})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_186_query_limits_follow_javascript_number_rules() {
        assert_eq!(resolve_days(None), 7.0);
        assert_eq!(resolve_days(Some("60")), 30.0);
        assert_eq!(resolve_days(Some("0")), 7.0);
        assert_eq!(resolve_offer_limit(Some("24junk")), 24);
        assert_eq!(resolve_offer_limit(Some("0x10")), 16);
        assert_eq!(resolve_offer_limit(Some("999")), 200);
    }

    #[test]
    fn ac_188_unicode_company_role_keys_and_posting_identity_are_exact() {
        assert_eq!(
            normalize_text_key("  ŠKODA  ", " "),
            normalize_text_key("Škoda", " ")
        );
        assert_ne!(
            normalize_text_key("Škoda", " "),
            normalize_text_key("Koda", " ")
        );
        assert!(posting_url_relation(
            "https://boards.greenhouse.io/acme/jobs/1001",
            "https://boards.greenhouse.io/acme/jobs/2002"
        ));
        assert!(!posting_url_relation(
            "https://boards.greenhouse.io/acme/jobs/1001",
            "https://boards.greenhouse.io/acme/jobs/1001?lang=de"
        ));
    }
}
