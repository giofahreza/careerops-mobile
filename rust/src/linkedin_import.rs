//! Native parser and persistence adapter for copied LinkedIn job alerts.

use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde_json::{Value, json};
use url::Url;

use crate::{AppState, explore_add, prep_progress, storage, tracker};

const MAX_IMPORT_UTF16_UNITS: usize = 2_000_000;
const MAX_REQUEST_BODY_BYTES: usize = 12 * 1024 * 1024 + 128 * 1024;
const EMPTY_MESSAGE: &str =
    "No LinkedIn jobs found. Open a job alert email, select all, copy, and paste it here.";
const TOO_LARGE_MESSAGE: &str = "That paste is too large. Paste one alert email.";
const FAILED_MESSAGE: &str = "Could not add those jobs. Nothing was saved.";
const UNCERTAIN_MESSAGE: &str = "The import did not finish. Check Pipeline before pasting again.";

static HTTP_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)https?://[^\s"'<>]+"#).expect("valid HTTP URL expression"));
static BARE_LINKEDIN_JOB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:[a-z0-9-]+\.)?linkedin\.com/(?:comm/)?jobs/[^\s"'<>]+"#)
        .expect("valid bare LinkedIn job-link expression")
});
static SOFT_BREAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"=\r?\n").expect("valid quoted-printable soft break"));
static TRAILING_PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[),.;!?\]]+$").expect("valid trailing URL punctuation expression")
});
static MAIL_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(from|to|subject|date|reply-to|cc|bcc|mime-version|content-type)\s*:")
        .expect("valid email header expression")
});
static BOILERPLATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(view job|see job|see all jobs|easy apply|apply now)\b")
        .expect("valid LinkedIn email boilerplate expression")
});
static LOCATION_MODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:remote|hybrid|on-?site)(?:\s*$|\s*[-,(/|·•]|\s+\S+$)")
        .expect("valid LinkedIn location mode expression")
});
static REGION_LOCATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r",\s*[A-Z]{2}\b").expect("valid LinkedIn region location expression")
});

#[derive(Clone, Debug, Eq, PartialEq)]
struct Job {
    id: String,
    url: String,
}

struct Plan {
    added: Vec<Job>,
    already: Vec<Job>,
    found: usize,
    message: String,
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), MAX_REQUEST_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return too_large(),
    };
    let decoded = storage::decode_utf8_lossy(&bytes);
    let (body, markers) = match prep_progress::parse_json_preserving_surrogates(&decoded) {
        Ok((Value::Object(body), markers)) => (Value::Object(body), markers),
        _ => return invalid_body(),
    };
    let raw_text = body.get("text").and_then(Value::as_str).unwrap_or_default();
    let text = markers.replace_lone_surrogates_with_replacement(raw_text);
    let dry_run = body.get("dryRun").and_then(Value::as_bool) == Some(true);

    let Some(data_root) = state.data_root.as_deref() else {
        return failed(
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
            false,
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let pipeline_path = configured_path(
        "CAREER_OPS_PIPELINE",
        data_root,
        code_root,
        "data/pipeline.md",
    );
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let pipeline = match read_if(&pipeline_path) {
        Ok(text) => text,
        Err(message) => return failed(&message, false),
    };
    let tracker = match read_if(&tracker_path) {
        Ok(text) => text,
        Err(message) => return failed(&message, false),
    };
    if utf16_len(&text) > MAX_IMPORT_UTF16_UNITS {
        return too_large();
    }
    let plan = plan_import(&text, &format!("{pipeline}\n{tracker}"), dry_run);
    if plan.found == 0 {
        return result(
            json!({
                "added": 0,
                "already": 0,
                "found": 0,
                "message": plan.message,
            }),
            StatusCode::OK,
        );
    }

    let history_error = if dry_run || plan.added.is_empty() {
        None
    } else {
        let offers = linked_in_offers(&plan.added, &text);
        match explore_add::append_import_offers(&state, &offers).await {
            Ok(history_error) => history_error,
            Err(message) => return failed(&message, true),
        }
    };
    let message = if history_error.is_some() {
        format!("{} The scan history could not be updated.", plan.message)
    } else {
        plan.message
    };
    let mut payload = json!({
        "added": plan.added.len(),
        "already": plan.already.len(),
        "found": plan.found,
        "message": message,
    });
    if let Some(history_error) = history_error {
        payload["historyError"] = Value::String(history_error);
    }
    result(payload, StatusCode::OK)
}

fn configured_path(
    name: &str,
    data_root: &std::path::Path,
    code_root: &std::path::Path,
    default: &str,
) -> std::path::PathBuf {
    let Some(value) = std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return data_root.join(default);
    };
    let path = std::path::PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        code_root.join(path)
    }
}

fn read_if(path: &std::path::Path) -> Result<String, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(storage::decode_utf8_lossy(&bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!(
            "I can't read {} ({}). Nothing was saved.",
            path.display(),
            error
        )),
    }
}

fn plan_import(text: &str, seen_text: &str, dry_run: bool) -> Plan {
    if text.trim().is_empty() {
        return Plan {
            added: Vec::new(),
            already: Vec::new(),
            found: 0,
            message: EMPTY_MESSAGE.to_owned(),
        };
    }
    if utf16_len(text) > MAX_IMPORT_UTF16_UNITS {
        return Plan {
            added: Vec::new(),
            already: Vec::new(),
            found: 0,
            message: TOO_LARGE_MESSAGE.to_owned(),
        };
    }

    let jobs = jobs_from_text(text);
    let seen = jobs_from_text(seen_text)
        .into_iter()
        .map(|job| job.id)
        .collect::<HashSet<_>>();
    let mut added = Vec::new();
    let mut already = Vec::new();
    for job in &jobs {
        if seen.contains(&job.id) {
            already.push(job.clone());
        } else {
            added.push(job.clone());
        }
    }
    let message = import_message(added.len(), already.len(), jobs.len(), dry_run);
    Plan {
        added,
        already,
        found: jobs.len(),
        message,
    }
}

fn jobs_from_text(text: &str) -> Vec<Job> {
    if text.is_empty() {
        return Vec::new();
    }
    let body = prepare(text);
    let mut seen = HashSet::new();
    let mut jobs = Vec::new();
    for candidate in links(&body) {
        consider_url(&candidate, 0, &mut seen, &mut jobs);
    }
    jobs
}

fn prepare(text: &str) -> String {
    SOFT_BREAK
        .replace_all(text, "")
        .replace("=3D", "=")
        .replace("=3d", "=")
        .replace("&amp;", "&")
}

fn links(text: &str) -> Vec<String> {
    let mut matches = HTTP_URL
        .find_iter(text)
        .map(|matched| (matched.start(), matched.end(), matched.as_str()))
        .collect::<Vec<_>>();
    for matched in BARE_LINKEDIN_JOB.find_iter(text) {
        if matched
            .start()
            .checked_sub(1)
            .zip(text[..matched.start()].chars().next_back())
            .is_some_and(|(_, ch)| {
                ch.is_ascii_alphanumeric()
                    || matches!(
                        ch,
                        '_' | '.' | '-' | '/' | '%' | '@' | ':' | '=' | '&' | '?' | '#' | '~' | '+'
                    )
            })
        {
            continue;
        }
        matches.push((matched.start(), matched.end(), matched.as_str()));
    }
    matches.sort_by_key(|(start, end, _)| (*start, *end));
    let mut output = Vec::new();
    let mut last_end = 0;
    for (start, end, value) in matches {
        if start < last_end {
            continue;
        }
        let clean = TRAILING_PUNCTUATION.replace(value, "");
        if !clean.is_empty() {
            output.push(clean.into_owned());
        }
        last_end = end;
    }
    output
}

fn consider_url(raw: &str, depth: usize, seen: &mut HashSet<String>, jobs: &mut Vec<Job>) {
    if raw.is_empty() || depth > 3 {
        return;
    }
    let raw = if depth == 0 && !is_http(raw) {
        format!("https://{raw}")
    } else {
        raw.to_owned()
    };
    let Ok(url) = Url::parse(&raw) else {
        return;
    };
    if let Some(id) = linkedin_id(&url)
        && seen.insert(id.to_owned())
    {
        jobs.push(Job {
            id: id.clone(),
            url: format!("https://www.linkedin.com/jobs/view/{id}"),
        });
    }
    for (_, value) in url.query_pairs() {
        consider_url(&value, depth + 1, seen, jobs);
    }
}

fn is_http(value: &str) -> bool {
    value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || value
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn import_message(added: usize, already: usize, found: usize, dry_run: bool) -> String {
    if found == 0 {
        return EMPTY_MESSAGE.to_owned();
    }
    if dry_run && added > 0 {
        return if added == 1 {
            "1 LinkedIn job found. Nothing was saved.".to_owned()
        } else {
            format!("{added} LinkedIn jobs found. Nothing was saved.")
        };
    }
    if added == 0 {
        return if already == 1 {
            "That LinkedIn job is already in your list.".to_owned()
        } else {
            format!("Those {already} LinkedIn jobs are already in your list.")
        };
    }
    let added_message = if added == 1 {
        "1 LinkedIn job added. Open Pipeline to review it.".to_owned()
    } else {
        format!("{added} LinkedIn jobs added. Open Pipeline to review them.")
    };
    if already == 0 {
        return added_message;
    }
    let already_message = if already == 1 {
        "1 was already in your list".to_owned()
    } else {
        format!("{already} were already in your list")
    };
    format!("{added_message} {already_message}.")
}

fn linked_in_offers(jobs: &[Job], text: &str) -> Vec<Value> {
    let body = prepare(text);
    let lines = body.split('\n').collect::<Vec<_>>();
    let line_of = job_line_index(&lines);
    jobs.iter()
        .map(|job| {
            let (title, company, location) = fields_from_above(&body, &lines, &line_of, &job.id);
            json!({
                "url": job.url,
                "company": company,
                "title": title,
                "location": location,
                "source": "linkedin-import"
            })
        })
        .collect()
}

fn job_line_index(lines: &[&str]) -> HashMap<String, usize> {
    let mut line_of = HashMap::new();
    for (index, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("jobs/view") && !lower.contains("currentjobid") {
            continue;
        }
        for candidate in links(line) {
            let raw = if is_http(&candidate) {
                candidate
            } else {
                format!("https://{candidate}")
            };
            let Ok(url) = Url::parse(&raw) else {
                continue;
            };
            let Some(id) = linkedin_id(&url) else {
                continue;
            };
            line_of.entry(id).or_insert(index);
        }
    }
    line_of
}

fn linkedin_id(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    if host != "linkedin.com" && !host.ends_with(".linkedin.com") {
        return None;
    }

    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let tail = path
        .strip_prefix("/jobs/view/")
        .or_else(|| path.strip_prefix("/comm/jobs/view/"));
    if let Some(tail) = tail {
        if tail.bytes().all(|byte| byte.is_ascii_digit()) {
            return Some(tail.to_owned());
        }
        if let Some((slug, id)) = tail.rsplit_once('-')
            && !slug.is_empty()
            && id.len() >= 7
            && id.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Some(id.to_owned());
        }
    }
    url.query_pairs()
        .find(|(name, _)| name == "currentJobId")
        .map(|(_, value)| value.into_owned())
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

fn fields_from_above(
    body: &str,
    lines: &[&str],
    line_of: &HashMap<String, usize>,
    id: &str,
) -> (String, String, String) {
    let index = line_of.get(id).copied().unwrap_or(0);
    let above = if line_of.contains_key(id) {
        lines_above_index(lines, index)
    } else {
        Vec::new()
    };
    let mut useful = Vec::new();
    let mut location = String::new();
    for line in above {
        if looks_like_location(&line) {
            location = bounded(line.trim());
            continue;
        }
        useful.push(bounded(&line));
    }
    let (title, company) = if useful.len() >= 2 {
        (useful[0].clone(), useful[1].clone())
    } else if useful.len() == 1 {
        (useful[0].clone(), "LinkedIn".to_owned())
    } else {
        (
            title_from_slug(body, id).unwrap_or_else(|| "Job alert".to_owned()),
            "LinkedIn".to_owned(),
        )
    };
    (title, company, location)
}

fn lines_above_index(lines: &[&str], index: usize) -> Vec<String> {
    let mut collected = Vec::new();
    let mut cursor = index;
    while cursor > 0 && collected.len() < 4 {
        cursor -= 1;
        let line = lines[cursor];
        let line = line.trim();
        if line.is_empty() {
            if !collected.is_empty() {
                break;
            }
            continue;
        }
        if line.starts_with("http://")
            || line.starts_with("https://")
            || !links(line).is_empty()
            || MAIL_HEADER.is_match(line)
        {
            break;
        }
        if BOILERPLATE.is_match(line) {
            continue;
        }
        collected.push(line.to_owned());
    }
    collected.reverse();
    collected
}

fn looks_like_location(line: &str) -> bool {
    LOCATION_MODE.is_match(line) || (line.len() < 80 && REGION_LOCATION.is_match(line))
}

fn title_from_slug(body: &str, id: &str) -> Option<String> {
    for candidate in links(body) {
        let raw = if is_http(&candidate) {
            candidate
        } else {
            format!("https://{candidate}")
        };
        let Ok(url) = Url::parse(&raw) else {
            continue;
        };
        let Some(tail) = url.path().strip_prefix("/jobs/view/") else {
            continue;
        };
        let Some(slug) = tail.strip_suffix(&format!("-{id}")) else {
            continue;
        };
        if slug.is_empty()
            || !slug
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            continue;
        }
        let title = slug
            .split('-')
            .filter(|word| !word.is_empty())
            .map(|word| {
                let mut characters = word.chars();
                characters
                    .next()
                    .map(|first| first.to_ascii_uppercase().to_string() + characters.as_str())
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(" ");
        if !title.is_empty() {
            return Some(title);
        }
    }
    None
}

fn bounded(text: &str) -> String {
    let units = text.encode_utf16().collect::<Vec<_>>();
    if units.len() <= 120 {
        return text.to_owned();
    }
    let mut shortened = String::from_utf16_lossy(&units[..119]);
    shortened = shortened.trim_end().to_owned();
    shortened.push('…');
    shortened
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn result(payload: Value, status: StatusCode) -> Response {
    let mut response = Json(payload).into_response();
    *response.status_mut() = status;
    response
}

fn invalid_body() -> Response {
    result(
        json!({
            "added": 0,
            "already": 0,
            "found": 0,
            "message": EMPTY_MESSAGE,
        }),
        StatusCode::BAD_REQUEST,
    )
}

fn too_large() -> Response {
    result(
        json!({
            "added": 0,
            "already": 0,
            "found": 0,
            "message": TOO_LARGE_MESSAGE,
            "error": "too-large",
        }),
        StatusCode::PAYLOAD_TOO_LARGE,
    )
}

fn failed(message: &str, uncertain: bool) -> Response {
    let mut payload = json!({
        "added": 0,
        "already": 0,
        "found": 0,
        "message": if uncertain { UNCERTAIN_MESSAGE } else { FAILED_MESSAGE },
        "error": message,
    });
    if uncertain {
        payload["uncertain"] = Value::Bool(true);
    }
    result(payload, StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::{jobs_from_text, plan_import};

    #[test]
    fn ac_259_extracts_wrapped_links_once_in_first_seen_order() {
        let text = [
            "https://www.linkedin.com/comm/jobs/view/1000000001?trk=eml",
            "https://www.linkedin.com/jobs/view/staff-analyst-northwind-1000000002/",
            "https://www.google.com/url?q=https%3A%2F%2Fwww.linkedin.com%2Fjobs%2Fview%2F1000000003",
            "https://www.linkedin.com/jobs/search/?currentJobId=1000000004",
            "https://www.linkedin.com/jobs/view/1000000001",
            "https://linkedin.com.evil.example/jobs/view/1000000005",
            "https://example.com/linkedin.com/jobs/view/1000000006",
        ]
        .join("\n");
        let jobs = jobs_from_text(&text);
        assert_eq!(
            jobs.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(),
            ["1000000001", "1000000002", "1000000003", "1000000004"]
        );
    }

    #[test]
    fn ac_259_quoted_printable_soft_breaks_and_current_job_equals_are_decoded() {
        let jobs = jobs_from_text(
            "https://www.linkedin.com/jobs/search/?currentJobId=3D1000000007=\r\n&trk=eml",
        );
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "1000000007");
    }

    #[test]
    fn ac_259_nested_protocols_and_trailing_dot_hosts_match_legacy_rules() {
        let jobs = jobs_from_text(
            "https://redirect.example/?u=ftp%3A%2F%2Flinkedin.com%2Fjobs%2Fview%2F1000000012\nhttps://redirect.example/?u=https%3A%2F%2Flinkedin.com.%2Fjobs%2Fview%2F1000000013",
        );
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "1000000012");
    }

    #[test]
    fn ac_259_plan_counts_existing_jobs_and_honors_dry_run_message() {
        let plan = plan_import(
            "https://www.linkedin.com/jobs/view/1000000001\nhttps://www.linkedin.com/jobs/view/1000000002",
            "https://www.linkedin.com/jobs/view/1000000002",
            true,
        );
        assert_eq!(plan.found, 2);
        assert_eq!(plan.added.len(), 1);
        assert_eq!(plan.already.len(), 1);
        assert_eq!(plan.message, "1 LinkedIn job found. Nothing was saved.");
    }
}
