use std::{
    collections::HashSet,
    error::Error as StdError,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{SecondsFormat, Utc};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    AppState, answers,
    followups_log::{NonwaitingLockError, with_directory_lock_timeout},
    jd_fetch, portals_verify,
    posting_urls::first_markdown_link_target,
    storage, tracker,
};

const MAX_TEXT: usize = 60_000;
const MAX_REQUEST_BYTES: usize = 250_000;
const MAX_ARCHIVE_BYTES: u64 = 480_000;
const MAX_PUBLIC_PAGE_BYTES: usize = 2 * 1024 * 1024;
const PUBLIC_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_ERROR: &str = "Unable to check: public extraction failed or timed out. This does not establish that the job closed. Paste the description instead.";

static REPORT_JD_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^##\s+Job Description\b[^\r\n]*\r?\n")
        .expect("valid report JD heading expression")
});
static NEXT_REPORT_SECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^##\s+(?:Machine Summary|Keywords extracted|[A-Z]\)|Block\s[A-Z]\b|Risk Summary|Cover Letter Draft|Post-evaluation|Liveness gate|Blacklist gate|Bounded Research Budget|Step 0\b)")
        .expect("valid report section expression")
});
static HTML_COMMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("valid HTML comment expression"));
static POSTED_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^Posted:.*$").expect("valid posted line expression"));
static PATH_ONLY_POINTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^See\s+jds/[^\s()]+\.(?:md|pdf)\s+for the full archive(?:\s*\(archive-posting\.mjs\s+--report=\d+\))?\.?$")
        .expect("valid JD archive pointer expression")
});
static BATCH_ARCHIVE_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\{the JD text from .+ pasted here verbatim\}$")
        .expect("valid batch archive placeholder expression")
});
static NOT_VERBATIM_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bnot (?:a |the )?(?:literal|verbatim)\b")
        .expect("valid archive heading disclosure expression")
});
static TITLE_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^\s*(?:\*\*)?(?:job title|title)\s*:\s*(.+?)\s*(?:\*\*)?\s*$")
        .expect("valid title label expression")
});
static COMPANY_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^\s*(?:\*\*)?company\s*:\s*(.+?)\s*(?:\*\*)?\s*$")
        .expect("valid company label expression")
});
static URL_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^\s*\*{0,2}URL\*{0,2}:?\*{0,2}:?\s+(https?://[^\s]+)")
        .expect("valid report URL expression")
});
static JOB_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:job id|req(?:uisition)?(?: id)?)\s*[:#]?\s*([\w-]*\d[\w-]*)")
        .expect("valid posting identifier expression")
});
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]+").expect("valid identity token expression"));
static JSON_LD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)<script\b[^>]*type\s*=\s*['\"]application/ld\+json['\"][^>]*>(.*?)</script\s*>"#,
    )
    .expect("valid JSON-LD script expression")
});
static PAGE_MAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<main\b[^>]*>(.*?)</main\s*>").expect("valid main element expression")
});
static PAGE_ARTICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<article\b[^>]*>(.*?)</article\s*>")
        .expect("valid article element expression")
});
static PAGE_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<title\b[^>]*>(.*?)</title\s*>").expect("valid page title expression")
});
static PAGE_H1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<h1\b[^>]*>(.*?)</h1\s*>").expect("valid page h1 expression")
});
static PAGE_CHROME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<nav\b[^>]*>.*?</nav\s*>|<header\b[^>]*>.*?</header\s*>|<footer\b[^>]*>.*?</footer\s*>")
        .expect("valid page chrome expression")
});
static INVALID_POSTING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:verify you are human|access denied|sign in to continue|\[truncated\])")
        .expect("valid invalid posting expression")
});
static NON_CONTENT_MARKERS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)(?:Workday is currently unavailable|We are experiencing a service interruption|your service will be restored as quickly as possible)",
        r"(?i)(?:sign in to view this job|join linkedin to see who you know at|please log in to continue|sign in to continue)",
        r"(?i)(?:404\s*(?:error|not found)|page not found|this job posting is no longer available)",
        r"(?i)(?:subscribe to continue reading|this content is for subscribers)",
        r"(?i)(?:please enable javascript|this site requires javascript|<noscript)",
        r"(?im)(?:\(paraphras(?:e|ed)\b[^)\n]*\)\s*(?::|$)|\b(?:what follows|the following|(?:the )?(?:text|passages?|content) below|this(?: (?:description|section|posting|text|summary|document))?) (?:is|are) (?:a |an )?(?:(?:close|detailed|faithful|complete|non-fabricated|full|accurate)[ ,]+)*(?:paraphrase|paraphrased|restatement|restated)\b|\bthis section restates\b|\bthis (?:description|section|posting|text|summary|document) (?:was|has been|is) (?:paraphrased|restated)\b|^[\s*_>#-]*(?:paraphrased|restated) (?:from|version)\b|[—–-]\s*paraphras(?:e|ed)\s*$|\b(?:what follows|the following|(?:the )?(?:text|passages?|content) below|this (?:is|description|section|posting|text|summary|document))[^.\n]{0,60}?\bnot (?:a |the )?(?:literal|verbatim) (?:copy|quote|text|reproduction|archive|posting)\b|\bparaphrase,? not (?:a |the )?(?:literal|verbatim)\b|\b(?:tool|fetcher|evaluator|scraper)\b[^.\n]{0,30}?\b(?:could|would|did|can) ?not (?:be )?(?:reproduc|quot|return|captur|copi)\w*[^.\n]{0,40}\b(?:literal|verbatim)\b)",
        r"(?i)(?:checking your browser before accessing|verify(?:ing)? (?:that )?you are (?:a )?human|please stand by,? while we (?:are )?check(?:ing)? your browser|cloudflare ray id|captcha verification required to continue)",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("valid non-content marker expression"))
    .collect()
});
static ARRANGEMENT_REMOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bremote\b").expect("valid remote expression"));
static ARRANGEMENT_OTHER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:hybrid|on[ -]site)\b").expect("valid hybrid expression")
});
static ARRANGEMENT_HOME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bwork from home\b").expect("valid home expression"));
static SIMILARITY_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}+#./-]+").expect("valid similarity token expression"));
static NORMALIZE_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*(?:#{1,6} |[-*•] )").expect("valid markdown marker expression")
});
static SECTION_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:responsibilities|what you.ll do|skills?|qualifications?|requirements|location|compensation)\s*:?(?:\s*)$")
        .expect("valid section heading expression")
});
static WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("valid whitespace expression"));
static COMPACT_HORIZONTAL_SPACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ \t\u{00a0}]+").expect("valid compact horizontal space expression")
});
static COMPACT_NEWLINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid compact newline expression"));

#[derive(Clone)]
struct AppRecord {
    id: String,
    company: String,
    title: String,
    report_num: Option<u64>,
    report_file: Option<String>,
    url: String,
}

struct RawCapture {
    text: String,
    title: Option<String>,
    company: Option<String>,
    url: Option<String>,
    partial: bool,
    truncated: bool,
    blocked: bool,
    error: bool,
}

#[derive(Clone)]
struct DiffLine {
    text: String,
    key: String,
    section: String,
    start_byte: usize,
    end_byte: usize,
    start_units: usize,
    end_units: usize,
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), MAX_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(body_error) if body_too_large(&body_error) => {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "Description too large");
        }
        Err(_) => return error(StatusCode::BAD_REQUEST, "Missing request"),
    };
    if bytes.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Missing request");
    }
    let body = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(body)) => Value::Object(body),
        _ => return error(StatusCode::BAD_REQUEST, "bad json"),
    };
    let Some(id) = body.get("id").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "Invalid application");
    };
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return error(StatusCode::BAD_REQUEST, "Invalid application");
    }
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
    let app = match load_application(data_root, code_root, id) {
        Ok(Some(app)) => app,
        Ok(None) => return error(StatusCode::NOT_FOUND, "Application not found"),
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(action, "load" | "check" | "baseline" | "review") {
        return error(StatusCode::BAD_REQUEST, "Unknown Radar action");
    }
    let input = json!({
        "action": action,
        "source": body.get("source"),
        "text": body.get("text"),
        "comparisonId": body.get("comparisonId"),
    });
    let identity = format!("tracker:{}:{}:{}", app.id, app.company, app.title);
    let directory = data_root.join("data").join("role-change-radar");
    if let Err(problem) = fs::create_dir_all(&directory) {
        return error(StatusCode::BAD_REQUEST, problem.to_string());
    }
    if !contained_directory(&directory, data_root) {
        return error(
            StatusCode::BAD_REQUEST,
            "Unsafe Radar path outside the data root",
        );
    }
    let file = directory.join(format!("{}.json", hash_text(&identity)));
    let lock_dir = suffix_path(&file, ".lock");
    let input_for_task = input.clone();
    let identity_for_task = identity.clone();
    let app_for_task = app.clone();
    let data_root_for_task = data_root.to_owned();
    let file_for_task = file.clone();
    let result = with_directory_lock_timeout(
        lock_dir,
        &file,
        Duration::from_millis(1_500),
        Duration::from_millis(50),
        Duration::from_secs(60),
        move || async move {
            radar_locked(
                &data_root_for_task,
                &file_for_task,
                &identity_for_task,
                &app_for_task,
                &input_for_task,
            )
            .await
        },
    )
    .await;
    match result {
        Ok(Ok(state)) => Json(state).into_response(),
        Ok(Err(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(NonwaitingLockError::Busy) => {
            error(StatusCode::CONFLICT, "Radar store is busy; try again")
        }
        Err(NonwaitingLockError::Io(problem)) => {
            error(StatusCode::BAD_REQUEST, problem.to_string())
        }
    }
}

fn load_application(
    data_root: &Path,
    code_root: &Path,
    id: &str,
) -> Result<Option<AppRecord>, String> {
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let bytes = match fs::read(&tracker_file) {
        Ok(bytes) => bytes,
        Err(problem) if problem.kind() == ErrorKind::NotFound => return Ok(None),
        Err(problem) => return Err(problem.to_string()),
    };
    let tracker_text = String::from_utf8_lossy(&bytes);
    let Some(row) = tracker::parse_applications(&tracker_text, data_root, code_root)
        .into_iter()
        .find(|row| row.n == id)
    else {
        return Ok(None);
    };
    reject_external_report_link(&row.report, &tracker_file, data_root)?;
    let report_path = answers::find_report_file(id, data_root, code_root);
    let (report_text, report_file) = if let Some(path) = report_path.as_deref() {
        if !contained_file(path, data_root) {
            return Err("Unsafe report path outside the data root".to_owned());
        }
        let report_text = match fs::read(path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(problem) if problem.kind() == ErrorKind::NotFound => String::new(),
            Err(problem) => return Err(problem.to_string()),
        };
        let canonical_root = fs::canonicalize(data_root).map_err(|error| error.to_string())?;
        let relative = path
            .strip_prefix(&canonical_root)
            .map_err(|_| "Unsafe report path outside the data root".to_owned())?;
        (report_text, Some(path_to_web_string(relative)))
    } else {
        (String::new(), None)
    };
    let report_num = report_path
        .as_deref()
        .and_then(report_number_from_path)
        .or_else(|| id.parse::<u64>().ok());
    if row.company.trim().is_empty() || row.role.trim().is_empty() {
        return Err("A tracked application with company and title is required".to_owned());
    }
    let report_url = URL_LABEL
        .captures(&report_text)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str());
    let url = first_posting_url(&row.url)
        .or_else(|| report_url.and_then(first_posting_url))
        .or_else(|| first_posting_url(&row.apply_link))
        .unwrap_or_default();
    Ok(Some(AppRecord {
        id: row.n,
        company: row.company,
        title: row.role,
        report_num,
        report_file,
        url,
    }))
}

async fn radar_locked(
    data_root: &Path,
    file: &Path,
    identity: &str,
    app: &AppRecord,
    input: &Value,
) -> Result<Value, String> {
    if let Ok(metadata) = fs::symlink_metadata(file)
        && metadata.file_type().is_symlink()
    {
        return Err("Unsafe Radar path outside the data root".to_owned());
    }
    let mut state = read_store(file)?.unwrap_or_else(|| {
        json!({
            "version": 1,
            "identity": identity,
            "baseline": null,
            "captures": [],
            "comparisons": [],
            "lastCheck": null,
        })
    });
    if state.get("identity").and_then(Value::as_str) != Some(identity) {
        return Err("Radar application identity does not match saved state".to_owned());
    }
    if state["baseline"].is_null() {
        state["baseline"] = discover_baseline(data_root, app)?;
    }

    let action = input
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match action {
        "review" => {
            let Some(comparison_id) = input.get("comparisonId").and_then(Value::as_str) else {
                return Err("Comparison not found".to_owned());
            };
            let Some(comparison) = state["comparisons"].as_array_mut().and_then(|comparisons| {
                comparisons
                    .iter_mut()
                    .find(|comparison| comparison["id"].as_str() == Some(comparison_id))
            }) else {
                return Err("Comparison not found".to_owned());
            };
            comparison["reviewedAt"] = json!(now());
        }
        "check" | "baseline" => {
            let result = check_or_save_baseline(data_root, app, input, &mut state).await;
            state["lastCheck"] = match result {
                Ok((status, comparison_id)) => {
                    let mut last = json!({"at":now(),"status":status});
                    if let Some(id) = comparison_id {
                        last["comparisonId"] = json!(id);
                    }
                    last
                }
                Err(message) => json!({"at":now(),"status":"failed","error":message}),
            };
        }
        "load" => {}
        _ => return Err("Unknown Radar action".to_owned()),
    }
    let mut serialized = serde_json::to_vec_pretty(&state).map_err(|error| error.to_string())?;
    serialized.push(b'\n');
    storage::atomic_write_no_follow(file, &serialized).map_err(|error| error.to_string())?;
    Ok(state)
}

fn read_store(file: &Path) -> Result<Option<Value>, String> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let state: Value =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid Radar store".to_owned())?;
    if state.get("version").and_then(Value::as_u64) != Some(1)
        || !state.get("captures").is_some_and(Value::is_array)
        || !state.get("comparisons").is_some_and(Value::is_array)
    {
        return Err("Invalid Radar store".to_owned());
    }
    let mut captures = state["captures"].as_array().cloned().unwrap_or_default();
    if let Some(baseline) = state.get("baseline").filter(|value| !value.is_null()) {
        captures.push(baseline.clone());
    }
    for capture in captures {
        let text = capture
            .get("text")
            .and_then(Value::as_str)
            .ok_or("Invalid Radar capture or content hash")?;
        let hash = capture
            .get("hash")
            .and_then(Value::as_str)
            .ok_or("Invalid Radar capture or content hash")?;
        if hash_text(text) != hash {
            return Err("Invalid Radar capture or content hash".to_owned());
        }
    }
    for comparison in state["comparisons"].as_array().into_iter().flatten() {
        let capture_hash = comparison.get("captureHash").and_then(Value::as_str);
        let source = comparison.get("source").and_then(Value::as_str);
        let valid_capture = state["captures"].as_array().is_some_and(|captures| {
            captures.iter().any(|capture| {
                capture.get("hash").and_then(Value::as_str) == capture_hash
                    && capture.get("source").and_then(Value::as_str) == source
            })
        });
        if !comparison.get("changes").is_some_and(Value::is_array)
            || !comparison.get("warnings").is_some_and(Value::is_array)
            || !valid_capture
        {
            return Err("Invalid Radar comparison".to_owned());
        }
    }
    Ok(Some(state))
}

fn discover_baseline(data_root: &Path, app: &AppRecord) -> Result<Value, String> {
    let mut candidates = Vec::<Value>::new();
    if let Some(report_file) = app.report_file.as_deref() {
        let file = safe_resolve(data_root, report_file)
            .ok_or_else(|| "Unsafe report path outside the data root".to_owned())?;
        let metadata = fs::metadata(&file).map_err(|error| error.to_string())?;
        if metadata.len() > MAX_ARCHIVE_BYTES {
            return Err("Archive is too large to inspect".to_owned());
        }
        let bytes = fs::read(&file).map_err(|error| error.to_string())?;
        let report = String::from_utf8_lossy(&bytes);
        if let Some(capture) = extract_report_archive(&report, report_file) {
            candidates.push(capture);
        }
    }
    let Some(report_num) = app.report_num else {
        return Ok(candidates.into_iter().next().unwrap_or(Value::Null));
    };
    let jds = data_root.join("jds");
    let entries = match fs::read_dir(&jds) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(candidates.into_iter().next().unwrap_or(Value::Null));
        }
        Err(error) => return Err(error.to_string()),
    };
    let company_slug = capture_slug(&app.company);
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !capture_matches(&name, report_num, &company_slug)
            || !matches!(
                name.rsplit('.')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str(),
                "md" | "txt"
            )
        {
            continue;
        }
        let metadata = entry.metadata().map_err(|error| error.to_string())?;
        if metadata.len() > MAX_ARCHIVE_BYTES {
            return Err("Archive is too large to inspect".to_owned());
        }
        let bytes = fs::read(entry.path()).map_err(|error| error.to_string())?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let capture = json!({
            "text": text,
            "capturedAt": capture_date(&name),
            "source": format!("jds/{name}"),
            "basis": "Earliest saved description",
        });
        if validate_capture(&RawCapture {
            text: capture["text"].as_str().unwrap_or_default().to_owned(),
            title: None,
            company: None,
            url: None,
            partial: false,
            truncated: false,
            blocked: false,
            error: false,
        })
        .is_ok()
        {
            candidates.push(with_hash(capture));
        }
    }
    candidates.sort_by(|left, right| {
        left["capturedAt"]
            .as_str()
            .unwrap_or("9999")
            .cmp(right["capturedAt"].as_str().unwrap_or("9999"))
    });
    let chronology_uncertain = candidates
        .iter()
        .any(|candidate| candidate["capturedAt"].is_null());
    Ok(candidates
        .into_iter()
        .next()
        .map(|mut candidate| {
            candidate["chronologyUncertain"] = json!(chronology_uncertain);
            candidate
        })
        .unwrap_or(Value::Null))
}

fn extract_report_archive(report: &str, source: &str) -> Option<Value> {
    let heading = REPORT_JD_HEADING.find(report)?;
    let rest = &report[heading.end()..];
    let end = NEXT_REPORT_SECTION
        .find(rest)
        .map_or(rest.len(), |section| section.start());
    let text = rest[..end].trim();
    if !usable_report_archive(heading.as_str(), text) {
        return None;
    }
    let raw = RawCapture {
        text: text.to_owned(),
        title: None,
        company: None,
        url: None,
        partial: false,
        truncated: false,
        blocked: false,
        error: false,
    };
    validate_capture(&raw).ok()?;
    Some(with_hash(json!({
        "text": text,
        "capturedAt": null,
        "source": source,
        "basis": "Earliest saved description",
        "chronologyUncertain": true,
    })))
}

fn usable_report_archive(heading: &str, section: &str) -> bool {
    if NOT_VERBATIM_HEADING.is_match(heading) {
        return false;
    }
    let mut stripped = section.to_owned();
    loop {
        let next = HTML_COMMENT.replace_all(&stripped, "").into_owned();
        if next == stripped {
            break;
        }
        stripped = next;
    }
    let stripped = stripped.trim();
    if utf16_len(stripped) < 40
        || has_non_content_marker(heading)
        || has_non_content_marker(stripped)
    {
        return false;
    }
    let pointer = POSTED_LINE.replace_all(stripped, "");
    let pointer = pointer.trim();
    if PATH_ONLY_POINTER.is_match(pointer) {
        return false;
    }
    let normalized = pointer.split_whitespace().collect::<String>();
    normalized != "(theposting'sfulltext,pastedverbatim—seerequirementbelow)"
        && !BATCH_ARCHIVE_PLACEHOLDER.is_match(pointer)
}

async fn check_or_save_baseline(
    _data_root: &Path,
    app: &AppRecord,
    input: &Value,
    state: &mut Value,
) -> Result<(&'static str, Option<String>), String> {
    if state["baseline"].is_null() && input["action"] != "baseline" {
        return Err(
            "No baseline: save the current description for future checks first.".to_owned(),
        );
    }
    if !state["baseline"].is_null() && input["action"] == "baseline" {
        return Err("The preserved baseline already exists.".to_owned());
    }
    let manual = input.get("source").and_then(Value::as_str) == Some("paste");
    let raw = if manual {
        let text = input.get("text").and_then(Value::as_str).ok_or_else(|| {
            "Unable to check: empty extraction. Paste the complete description instead.".to_owned()
        })?;
        RawCapture {
            text: text.to_owned(),
            title: labeled_value(&TITLE_LABEL, text),
            company: labeled_value(&COMPANY_LABEL, text),
            url: None,
            partial: false,
            truncated: false,
            blocked: false,
            error: false,
        }
    } else if input.get("source").and_then(Value::as_str) == Some("public") {
        extract_public(app).await?
    } else {
        return Err("Choose public extraction or pasted text".to_owned());
    };
    validate_capture(&raw)?;
    if !manual
        && !state["baseline"].is_null()
        && (utf16_len(&raw.text) as f64)
            < (utf16_len(state["baseline"]["text"].as_str().unwrap_or_default()) as f64) * 0.35
    {
        return Err("Incomplete extraction: substantially less text than the baseline. Verify the full posting and paste it to compare.".to_owned());
    }
    let source = if manual {
        "User-provided paste (not independently verified)".to_owned()
    } else {
        raw.url
            .clone()
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| app.url.clone())
    };
    let text = raw.text;
    let hash = hash_text(&text);
    let captured_at = now();
    let mut capture = json!({
        "text": text,
        "title": raw.title,
        "company": raw.company,
        "capturedAt": captured_at,
        "source": source,
        "hash": hash,
    });
    let baseline_text = state["baseline"]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut warnings = identity_warnings(
        &app.title,
        &app.company,
        if state["baseline"].is_null() {
            ""
        } else {
            &baseline_text
        },
        capture["title"].as_str(),
        capture["company"].as_str(),
        &text,
    );
    if !manual {
        warnings.extend(identity_warnings(
            &app.title,
            &app.company,
            "",
            capture["title"].as_str(),
            capture["company"].as_str(),
            "",
        ));
    }
    if !state["baseline"].is_null() && jaccard_similarity(&baseline_text, &text) < 0.12 {
        warnings.push("The description has very little text in common with the baseline; verify that this is the same opening.".to_owned());
    }
    if !manual
        && let Some(expected_id) = job_id_token(&app.url)
        && let Some(actual_id) = job_id_token(capture["source"].as_str().unwrap_or_default())
        && expected_id != actual_id
    {
        warnings.push("The destination URL identifies a different posting.".to_owned());
    }
    if !warnings.is_empty() {
        return Err(format!(
            "Possible posting-identity mismatch: {} No comparison saved. Check the posting and paste the correct description.",
            warnings.join(" ")
        ));
    }

    if state["baseline"].is_null() {
        capture["basis"] = json!("Saved for future checks");
        capture["chronologyUncertain"] = json!(false);
        state["baseline"] = capture;
        return Ok(("baseline-saved", None));
    }

    let already_stored = state["captures"].as_array().is_some_and(|captures| {
        captures
            .iter()
            .any(|item| item["hash"] == hash && item["source"] == source)
    });
    if !already_stored {
        state["captures"]
            .as_array_mut()
            .ok_or("Invalid Radar store")?
            .push(capture);
    }
    let previous = state["comparisons"]
        .as_array()
        .and_then(|items| items.last())
        .cloned();
    let previous_same = previous
        .as_ref()
        .is_some_and(|previous| previous["captureHash"] == hash && previous["source"] == source);
    let comparison = if previous_same {
        previous.unwrap_or(Value::Null)
    } else {
        let changes = compare_descriptions(&baseline_text, &text);
        let comparison_id = format!(
            "{}-{}",
            captured_at,
            state["comparisons"].as_array().map_or(0, Vec::len)
        );
        let comparison = json!({
            "id": comparison_id,
            "captureHash": hash,
            "source": source,
            "checkedAt": captured_at,
            "reviewedAt": null,
            "changes": changes["changes"],
            "warnings": changes["warnings"],
        });
        state["comparisons"]
            .as_array_mut()
            .ok_or("Invalid Radar store")?
            .push(comparison.clone());
        comparison
    };
    Ok(("success", comparison["id"].as_str().map(str::to_owned)))
}

async fn extract_public(app: &AppRecord) -> Result<RawCapture, String> {
    let url = valid_public_url(&app.url).map_err(|error| format!("Unable to check: {error}"))?;
    let page =
        portals_verify::fetch_public_page(url.as_str(), PUBLIC_TIMEOUT, MAX_PUBLIC_PAGE_BYTES)
            .await
            .map_err(|_| REQUEST_ERROR.to_owned())?;
    let (title, company, html_text) = static_public_text(&page);
    let text_len = utf16_len(&html_text);
    let truncated = text_len >= MAX_TEXT;
    let text = take_utf16_units(&html_text, MAX_TEXT);
    Ok(RawCapture {
        text,
        title,
        company,
        url: Some(app.url.clone()),
        partial: false,
        truncated,
        blocked: false,
        error: false,
    })
}

fn static_public_text(html: &str) -> (Option<String>, Option<String>, String) {
    let (json_title, json_company, json_description) = json_ld_job_posting(html);
    let mut dom_html = String::new();
    let mut dom_length = 0usize;
    for candidate in PAGE_MAIN
        .captures_iter(html)
        .chain(PAGE_ARTICLE.captures_iter(html))
        .filter_map(|capture| capture.get(1))
    {
        let candidate = PAGE_CHROME.replace_all(candidate.as_str(), " ");
        let candidate_text = jd_fetch::jd_html_to_text(&candidate);
        let length = compact_text_len(&candidate_text);
        if length > dom_length {
            dom_html = candidate.into_owned();
            dom_length = length;
        }
    }
    if dom_length == 0 {
        dom_html = PAGE_CHROME.replace_all(html, " ").into_owned();
    }
    let dom_text = jd_fetch::jd_html_to_text(&dom_html);
    let json_text = json_description
        .as_deref()
        .map(jd_fetch::jd_html_to_text)
        .unwrap_or_default();
    // Keep the legacy longer-wins rule: a stub JSON-LD object does not hide a
    // fuller description rendered in the page.
    let text = if compact_text_len(&json_text) > compact_text_len(&dom_text) {
        json_text
    } else {
        dom_text
    };
    let page_title = PAGE_H1
        .captures(html)
        .and_then(|capture| capture.get(1))
        .or_else(|| PAGE_TITLE.captures(html).and_then(|capture| capture.get(1)))
        .map(|value| jd_fetch::jd_html_to_text(value.as_str()))
        .filter(|value| !value.trim().is_empty());
    (page_title.or(json_title), json_company, text)
}

fn json_ld_job_posting(html: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut best = None;
    for script in JSON_LD
        .captures_iter(html)
        .filter_map(|capture| capture.get(1))
    {
        let Ok(value) = serde_json::from_str::<Value>(script.as_str().trim()) else {
            continue;
        };
        if let Some(candidate) = find_job_posting(&value)
            && best.as_ref().is_none_or(
                |current: &(Option<String>, Option<String>, Option<String>)| {
                    utf16_len(candidate.2.as_deref().unwrap_or_default())
                        > utf16_len(current.2.as_deref().unwrap_or_default())
                },
            )
        {
            best = Some(candidate);
        }
    }
    best.unwrap_or((None, None, None))
}

fn find_job_posting(value: &Value) -> Option<(Option<String>, Option<String>, Option<String>)> {
    let mut best = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(find_job_posting)
        .max_by_key(|candidate| utf16_len(candidate.2.as_deref().unwrap_or_default()));
    if let Some(graph) = value.get("@graph")
        && let Some(candidate) = find_job_posting(graph)
        && best.as_ref().is_none_or(|current| {
            utf16_len(candidate.2.as_deref().unwrap_or_default())
                > utf16_len(current.2.as_deref().unwrap_or_default())
        })
    {
        best = Some(candidate);
    }
    if let Some(kind) = value.get("@type") {
        let is_job_type = |value: &Value| {
            matches!(
                value.as_str(),
                Some("JobPosting")
                    | Some("http://schema.org/JobPosting")
                    | Some("https://schema.org/JobPosting")
            )
        };
        let is_job = is_job_type(kind)
            || kind
                .as_array()
                .is_some_and(|items| items.iter().any(is_job_type));
        if is_job {
            let title = value
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let company = value
                .get("hiringOrganization")
                .and_then(|organization| organization.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let description = value
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if description
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty())
            {
                let candidate = (title, company, description);
                if best.as_ref().is_none_or(|current| {
                    utf16_len(candidate.2.as_deref().unwrap_or_default())
                        > utf16_len(current.2.as_deref().unwrap_or_default())
                }) {
                    best = Some(candidate);
                }
            }
        }
    }
    best
}

fn validate_capture(capture: &RawCapture) -> Result<(), String> {
    if capture.text.trim().is_empty() {
        return Err(
            "Unable to check: empty extraction. Paste the complete description instead.".to_owned(),
        );
    }
    if capture.error
        || capture.blocked
        || INVALID_POSTING.is_match(&capture.text)
        || has_non_content_marker(&capture.text)
    {
        return Err(
            "Unable to check: blocked or invalid posting. Paste publicly available text instead."
                .to_owned(),
        );
    }
    if capture.partial
        || capture.truncated
        || utf16_len(&capture.text) >= MAX_TEXT
        || utf16_len(capture.text.trim()) < 100
        || capture.text.contains("[truncated]")
        || Regex::new(r"(?i)(?:\.\.\.\s*read more|…\s*$)")
            .is_ok_and(|regex| regex.is_match(&capture.text))
    {
        return Err(
            "Incomplete extraction: provide the complete description (100–59,999 characters)."
                .to_owned(),
        );
    }
    Ok(())
}

fn has_non_content_marker(text: &str) -> bool {
    NON_CONTENT_MARKERS
        .iter()
        .any(|marker| marker.is_match(text))
}

fn compact_text_len(text: &str) -> usize {
    let horizontal = COMPACT_HORIZONTAL_SPACE.replace_all(text, " ");
    let compact = COMPACT_NEWLINES.replace_all(&horizontal, "\n\n");
    utf16_len(compact.trim())
}

fn compare_descriptions(before: &str, after: &str) -> Value {
    let mut warnings = Vec::<String>::new();
    for (label, text) in [("Baseline", before), ("Latest", after)] {
        if ARRANGEMENT_REMOTE.is_match(text) && ARRANGEMENT_OTHER.is_match(text) {
            warnings.push(format!("{label} mentions multiple work arrangements. Review the original statements; they may conflict or describe alternatives."));
        }
    }
    if normalize_text(before) == normalize_text(after) {
        return json!({"changes": [], "warnings": warnings});
    }
    let left = diff_lines(before);
    let right = diff_lines(after);
    if left.len().saturating_mul(right.len()) > 1_000_000 {
        return json!({
            "warnings": warnings,
            "changes": [{
                "categories": ["Other text changes"],
                "summary": "Text changed — inspect the full comparison.",
                "before": {"text":before,"start":0,"end":utf16_len(before)},
                "after": {"text":after,"start":0,"end":utf16_len(after)},
            }]
        });
    }
    let mut dp = vec![vec![0u16; right.len() + 1]; left.len() + 1];
    for i in (0..left.len()).rev() {
        for j in (0..right.len()).rev() {
            dp[i][j] = if left[i].key == right[j].key {
                dp[i + 1][j + 1].saturating_add(1)
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut changes = Vec::<Value>::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < left.len() || j < right.len() {
        if i < left.len() && j < right.len() && left[i].key == right[j].key {
            i += 1;
            j += 1;
            continue;
        }
        let mut removed = Vec::<DiffLine>::new();
        let mut added = Vec::<DiffLine>::new();
        while i < left.len() || j < right.len() {
            if i < left.len() && j < right.len() && left[i].key == right[j].key {
                break;
            }
            if i < left.len() && (j == right.len() || dp[i + 1][j] >= dp[i][j + 1]) {
                removed.push(left[i].clone());
                i += 1;
            } else if j < right.len() {
                added.push(right[j].clone());
                j += 1;
            }
        }
        let old = excerpt(before, &removed);
        let new = excerpt(after, &added);
        let mut changed_text = String::new();
        for line in removed.iter().chain(added.iter()) {
            changed_text.push_str(&line.section);
            changed_text.push('\n');
            changed_text.push_str(&line.text);
            changed_text.push('\n');
        }
        let categories = categories(&changed_text);
        let categories = if categories.is_empty() {
            vec!["Other text changes".to_owned()]
        } else {
            categories
        };
        let mut summary = if old.is_some() && new.is_some() {
            "Passage changed"
        } else if old.is_some() {
            "Passage removed"
        } else {
            "Passage added"
        }
        .to_owned();
        let mut removals = Vec::new();
        if categories
            .iter()
            .any(|category| category == "Salary and compensation")
            && old.is_some()
            && !category_match("Salary and compensation", after)
        {
            removals.push("Salary no longer stated");
        }
        if categories
            .iter()
            .any(|category| category == "Work arrangement")
            && old.is_some()
            && !category_match("Work arrangement", after)
        {
            removals.push("Work arrangement no longer stated; no new requirement inferred");
        }
        if !removals.is_empty() {
            summary = removals.join(". ");
        }
        changes.push(json!({"categories":categories,"summary":summary,"before":old,"after":new}));
    }
    json!({"changes":changes,"warnings":warnings})
}

fn diff_lines(text: &str) -> Vec<DiffLine> {
    let mut output = Vec::new();
    let mut byte_offset = 0;
    let mut unit_offset = 0;
    let mut section = String::new();
    for raw in text.split_inclusive('\n') {
        let start_byte = byte_offset;
        let end_byte = start_byte + raw.len();
        let start_units = unit_offset;
        let end_units = start_units + utf16_len(raw);
        byte_offset = end_byte;
        unit_offset = end_units;
        let key = normalize_text(raw);
        if key.is_empty() {
            continue;
        }
        if SECTION_HEADING.is_match(&key) {
            section = key.clone();
        } else if raw.trim_start().starts_with('#') {
            section.clear();
        }
        output.push(DiffLine {
            text: raw.to_owned(),
            key,
            section: section.clone(),
            start_byte,
            end_byte,
            start_units,
            end_units,
        });
    }
    output
}

fn excerpt(original: &str, lines: &[DiffLine]) -> Option<Value> {
    let first = lines.first()?;
    let last = lines.last()?;
    Some(json!({
        "text": original.get(first.start_byte..last.end_byte).unwrap_or_default(),
        "start": first.start_units,
        "end": last.end_units,
    }))
}

fn normalize_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let without_markers = NORMALIZE_MARKER.replace_all(&normalized, "");
    WHITESPACE
        .replace_all(&without_markers, " ")
        .trim()
        .to_owned()
}

fn categories(text: &str) -> Vec<String> {
    let rules: [(&str, &str); 7] = [
        (
            "Work arrangement",
            r"(?i)\b(remote|hybrid|on[ -]site|work from home)\b",
        ),
        (
            "Salary and compensation",
            r"(?i)[$€£₹]|\b(salary|compensation|pay|equity|bonus|USD|EUR|GBP|INR)\b",
        ),
        (
            "Required experience",
            r"(?i)\b(experience|\d+\+?\s*(?:years?|yrs?))\b",
        ),
        (
            "Location",
            r"(?i)\b(location|based in|located in|relocat|office in)",
        ),
        (
            "Employment type",
            r"(?i)\b(full[ -]time|part[ -]time|contract|permanent|temporary|internship)\b",
        ),
        (
            "Responsibilities",
            r"(?i)\b(responsibilit|you will|you’ll|duties|what you.ll do|build|develop|manage|lead|design|maintain|deliver)",
        ),
        (
            "Skills and qualifications",
            r"(?i)\b(skills?|qualifications?|requirements|proficien|degree|certification|knowledge|Python|JavaScript|SQL)\b",
        ),
    ];
    rules
        .iter()
        .filter_map(|(name, pattern)| {
            Regex::new(pattern)
                .ok()
                .filter(|regex| regex.is_match(text))
                .map(|_| (*name).to_owned())
        })
        .collect()
}

fn category_match(category: &str, text: &str) -> bool {
    match category {
        "Work arrangement" => {
            ARRANGEMENT_REMOTE.is_match(text)
                || ARRANGEMENT_OTHER.is_match(text)
                || ARRANGEMENT_HOME.is_match(text)
        }
        "Salary and compensation" => {
            Regex::new(r"(?i)[$€£₹]|\b(salary|compensation|pay|equity|bonus|USD|EUR|GBP|INR)\b")
                .is_ok_and(|regex| regex.is_match(text))
        }
        _ => false,
    }
}

fn identity_warnings(
    expected_title: &str,
    expected_company: &str,
    expected_text: &str,
    capture_title: Option<&str>,
    capture_company: Option<&str>,
    capture_text: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for (field, expected, actual) in [
        ("title", expected_title, capture_title),
        ("company", expected_company, capture_company),
    ] {
        let Some(actual) = actual.filter(|actual| !actual.trim().is_empty()) else {
            continue;
        };
        if expected.trim().is_empty() {
            continue;
        }
        let expected_tokens = identity_tokens(expected);
        let actual_tokens = identity_tokens(actual);
        let shared = expected_tokens.intersection(&actual_tokens).count();
        let threshold = (expected_tokens.len().min(actual_tokens.len()) * 3).div_ceil(5);
        if shared < threshold {
            warnings.push(format!(
                "{field} differs: expected “{expected}”, captured “{actual}”."
            ));
        }
    }
    let expected_ids = posting_ids(expected_text);
    let capture_ids = posting_ids(capture_text);
    if !expected_ids.is_empty()
        && !capture_ids.is_empty()
        && !expected_ids.iter().any(|id| capture_ids.contains(id))
    {
        warnings.push("Posting requisition identifiers differ.".to_owned());
    }
    warnings
}

fn identity_tokens(value: &str) -> HashSet<String> {
    TOKEN
        .find_iter(&value.to_lowercase())
        .map(|token| token.as_str().to_owned())
        .collect()
}

fn posting_ids(value: &str) -> Vec<String> {
    JOB_ID
        .captures_iter(value)
        .filter_map(|capture| capture.get(1).map(|id| id.as_str().to_lowercase()))
        .collect()
}

fn jaccard_similarity(left: &str, right: &str) -> f64 {
    let a = similarity_tokens(left);
    let b = similarity_tokens(right);
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(&b).count();
    intersection as f64 / (a.len() + b.len() - intersection) as f64
}

fn similarity_tokens(text: &str) -> HashSet<String> {
    const STOP_WORDS: &[&str] = &[
        "and", "the", "for", "with", "from", "that", "this", "have", "will", "you", "your", "our",
        "are", "not", "to", "of", "in", "on", "or", "a", "an", "负责", "岗位", "工作", "相关",
        "具备", "以及", "能够", "进行", "通过", "需要",
    ];
    SIMILARITY_TOKEN
        .find_iter(&text.to_lowercase())
        .map(|token| token.as_str().trim_matches(['.', '/', '-']).to_owned())
        .filter(|token| {
            !token.is_empty()
                && (utf16_len(token) > 1 || token.chars().any(|ch| ch.is_ascii_digit()))
                && !STOP_WORDS.contains(&token.as_str())
        })
        .collect()
}

fn job_id_token(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let last = url
        .path_segments()?
        .rfind(|segment| !segment.is_empty())
        .unwrap_or_default();
    let token = Regex::new(r"(?i)(?:^|[^a-z0-9])([a-z0-9-]*\d[a-z0-9-]*)(?:$|[^a-z0-9])").ok()?;
    token
        .captures(last)
        .and_then(|capture| capture.get(1))
        .map(|capture| capture.as_str().to_lowercase())
}

fn with_hash(mut value: Value) -> Value {
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        value["hash"] = json!(hash_text(text));
    }
    value
}

fn hash_text(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn labeled_value(regex: &Regex, text: &str) -> Option<String> {
    regex
        .captures(text)
        .and_then(|capture| capture.get(1))
        .map(|value| {
            value
                .as_str()
                .trim()
                .trim_end_matches("**")
                .trim()
                .to_owned()
        })
        .filter(|value| !value.is_empty())
}

fn capture_matches(name: &str, report_number: u64, company_slug: &str) -> bool {
    if Regex::new(r"^\d{4}-\d{2}-\d{2}_").is_ok_and(|date_only| date_only.is_match(name)) {
        return false;
    }
    let Some((prefix, rest)) = name.split_once('-') else {
        return false;
    };
    if prefix.parse::<u64>().ok() != Some(report_number) {
        return false;
    }
    let rest = if rest.len() >= 11
        && rest.as_bytes()[..4].iter().all(u8::is_ascii_digit)
        && &rest[4..5] == "-"
        && rest.as_bytes()[5..7].iter().all(u8::is_ascii_digit)
        && &rest[7..8] == "-"
        && rest.as_bytes()[8..10].iter().all(u8::is_ascii_digit)
        && matches!(rest.as_bytes()[10], b'_' | b'-')
    {
        &rest[11..]
    } else {
        rest
    };
    let slug = if company_slug.is_empty() {
        "unknown"
    } else {
        company_slug
    };
    let rest_lower = rest.to_ascii_lowercase();
    rest_lower.starts_with(slug)
        && rest_lower
            .get(slug.len()..)
            .and_then(|tail| tail.chars().next())
            .is_none_or(|next| matches!(next, '-' | '_' | '.'))
}

fn capture_slug(text: &str) -> String {
    let mut output = String::new();
    let mut separator = false;
    for character in text.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            if separator && !output.is_empty() {
                output.push('-');
            }
            separator = false;
            output.push(character);
        } else if character.is_whitespace() || matches!(character, '_' | '-') {
            separator = true;
        }
        if output.len() >= 60 {
            break;
        }
    }
    while output.ends_with('-') {
        output.pop();
    }
    output
}

fn capture_date(name: &str) -> Option<String> {
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\d+-(\d{4}-\d{2}-\d{2})[_-]").expect("valid archive date expression")
    });
    DATE.captures(name)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str().to_owned())
}

fn report_number_from_path(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let prefix = name.split('-').next()?;
    prefix.parse().ok()
}

fn safe_resolve(root: &Path, relative: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(root).ok()?;
    let path = Path::new(relative);
    if path.is_absolute() {
        return None;
    }
    let target = fs::canonicalize(root.join(path)).ok()?;
    target.starts_with(root).then_some(target)
}

fn contained_file(path: &Path, root: &Path) -> bool {
    fs::canonicalize(path)
        .ok()
        .zip(fs::canonicalize(root).ok())
        .is_some_and(|(path, root)| path != root && path.starts_with(root))
}

fn reject_external_report_link(
    report_cell: &str,
    tracker_file: &Path,
    data_root: &Path,
) -> Result<(), String> {
    let Some(target) = first_markdown_link_target(report_cell) else {
        return Ok(());
    };
    if !target.ends_with(".md") || target.ends_with("-RESERVED.md") {
        return Ok(());
    }
    let root = fs::canonicalize(data_root).map_err(|error| error.to_string())?;
    let target = Path::new(&target);
    let mut bases = Vec::new();
    if let Some(parent) = tracker_file.parent() {
        bases.push(parent.to_owned());
    }
    bases.push(data_root.to_owned());
    for base in bases {
        let candidate = base.join(target);
        if let Ok(real) = fs::canonicalize(&candidate)
            && !real.starts_with(&root)
        {
            return Err("Unsafe report path outside the data root".to_owned());
        }
    }
    Ok(())
}

fn contained_directory(directory: &Path, root: &Path) -> bool {
    fs::canonicalize(directory)
        .ok()
        .zip(fs::canonicalize(root).ok())
        .is_some_and(|(directory, root)| directory.starts_with(root))
}

fn first_posting_url(value: &str) -> Option<String> {
    let value = value.trim();
    let candidate = if value.starts_with("http://") || value.starts_with("https://") {
        value
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned()
    } else {
        let link = crate::posting_urls::first_markdown_link_target(value)?;
        link.trim_matches(['<', '>']).to_owned()
    };
    let parsed = Url::parse(&candidate).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || candidate.len() > 2_048
        || candidate.contains(['\0', '\r', '\n'])
    {
        return None;
    }
    Some(candidate)
}

fn path_to_web_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn suffix_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn take_utf16_units(value: &str, maximum: usize) -> String {
    let mut output = String::new();
    let mut units = 0;
    for character in value.chars() {
        let count = character.len_utf16();
        if units + count > maximum {
            break;
        }
        output.push(character);
        units += count;
    }
    output
}

fn body_too_large(error: &axum::Error) -> bool {
    StdError::source(error).is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
}

fn valid_public_url(raw_url: &str) -> Result<Url, String> {
    let url = Url::parse(raw_url).map_err(|_| "invalid URL".to_owned())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("unsupported public URL".to_owned());
    }
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
        || host == "127.0.0.1"
        || host == "::1"
    {
        return Err("private or local posting host".to_owned());
    }
    Ok(url)
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error":message.into()}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_TEXT, RawCapture, capture_matches, compare_descriptions, extract_report_archive,
        static_public_text, take_utf16_units, validate_capture,
    };

    fn extract_public_text_for_test(html: &str) -> String {
        super::static_public_text(html).2
    }

    #[test]
    fn ac_251_capture_validation_counts_utf16_units() {
        let mut text = "🧑".repeat(49);
        text.push_str(&"a".repeat(2));
        let capture = RawCapture {
            text,
            title: None,
            company: None,
            url: None,
            partial: false,
            truncated: false,
            blocked: false,
            error: false,
        };
        assert!(validate_capture(&capture).is_ok());
        let over = format!("{}x", "a".repeat(MAX_TEXT));
        assert_eq!(take_utf16_units(&over, MAX_TEXT).len(), MAX_TEXT);
        assert!(
            validate_capture(&RawCapture {
                text: over,
                ..capture
            })
            .is_err()
        );
    }

    #[test]
    fn ac_251_capture_validation_rejects_challenges_without_rejecting_captcha_jds() {
        let legitimate = format!(
            "This security engineering role designs CAPTCHA protections, reviews abuse signals, and documents service behavior for customer teams. {}",
            "The successful candidate will partner with product, infrastructure, and support teams. ".repeat(2)
        );
        let challenge = format!(
            "Checking your browser before accessing. {}",
            "Please wait while this request is verified. ".repeat(3)
        );
        let capture = |text| RawCapture {
            text,
            title: None,
            company: None,
            url: None,
            partial: false,
            truncated: false,
            blocked: false,
            error: false,
        };
        assert!(validate_capture(&capture(legitimate)).is_ok());
        assert!(validate_capture(&capture(challenge)).is_err());
    }

    #[test]
    fn ac_249_report_archive_keeps_jd_headings_and_rejects_placeholders() {
        let content = "Build reliable systems for customers and maintain the services that support our platform.\n\n## Responsibilities\n\nPartner with design, product, and infrastructure teams to deliver accessible features.";
        let report = format!(
            "## Job Description (archived verbatim)\n\n{content}\n\n## Machine Summary\nscore: 4"
        );
        let archive = extract_report_archive(&report, "reports/7-example.md").unwrap();
        assert_eq!(archive["text"], content);

        let pointer =
            "See jds/007-fictional-labs.md for the full archive (archive-posting.mjs --report=7).";
        assert!(
            extract_report_archive(
                &format!("## Job Description (archived verbatim)\n\n{pointer}"),
                "reports/7-example.md"
            )
            .is_none()
        );

        let placeholder = "(the posting's full text, pasted verbatim — see requirement below)";
        assert!(
            extract_report_archive(
                &format!("## Job Description (archived verbatim)\n\n{placeholder}"),
                "reports/7-example.md"
            )
            .is_none()
        );
    }

    #[test]
    fn ac_249_dated_capture_names_do_not_become_report_numbers() {
        assert!(!capture_matches(
            "2026-01-15_fictional-labs.md",
            2026,
            "fictional-labs"
        ));
        assert!(capture_matches(
            "007-2026-01-15_fictional-labs.txt",
            7,
            "fictional-labs"
        ));
    }

    #[test]
    fn ac_252_static_posting_extracts_public_text_and_rejects_unsafe_urls() {
        assert!(extract_public_text_for_test("<html><body><main><p>Build reliable APIs for customers and work closely with product, design, and platform teams to deliver accessible, dependable services.</p></main></body></html>").len() > 100);
        assert!(
            extract_public_text_for_test("<html><body><h1>Access denied</h1></body></html>")
                .contains("Access denied")
        );
        assert!(super::valid_public_url("http://127.0.0.1/job/1").is_err());
        assert!(super::valid_public_url("file:///etc/passwd").is_err());
        assert!(super::valid_public_url("https://boards.example.test/jobs/123").is_ok());
    }

    #[tokio::test]
    async fn ac_252_public_fetch_refuses_private_and_reserved_addresses() {
        for url in [
            "http://127.0.0.1/job/1",
            "http://10.0.0.1/job/1",
            "http://192.168.1.1/job/1",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/job/1",
            "http://[fe80::1]/job/1",
            "http://service.local/job/1",
        ] {
            assert!(
                super::portals_verify::fetch_public_page(
                    url,
                    std::time::Duration::from_secs(1),
                    1024,
                )
                .await
                .is_err(),
                "{url} must be refused"
            );
        }
    }

    #[test]
    fn ac_252_json_ld_job_description_is_preferred_to_page_chrome() {
        let html = r#"<html><head><script type="application/ld+json">{"@type":"JobPosting","title":"Engineer","hiringOrganization":{"name":"Fictional Labs"},"description":"<p>Build reliable systems and maintain service documentation for teams.</p>"}</script></head><body><main><p>Navigation and apply buttons</p></main></body></html>"#;
        let text = extract_public_text_for_test(html);
        assert!(text.contains("Build reliable systems"));
        assert!(!text.contains("Navigation and apply buttons"));
    }

    #[test]
    fn ac_252_longer_json_ld_or_rendered_description_wins() {
        let long_description = "Build reliable systems and maintain service documentation for teams across the company. ".repeat(2);
        let ld_html = format!(
            "<html><head><script type=\"application/ld+json\">[{{\"@type\":\"JobPosting\",\"title\":\"Stub title\",\"description\":\"Stub.\"}},{{\"@type\":\"JobPosting\",\"title\":\"Platform Engineer\",\"hiringOrganization\":{{\"name\":\"Fictional Labs\"}},\"description\":\"{long_description}\"}}]</script></head><body><main>Navigation</main></body></html>"
        );
        let (title, company, text) = static_public_text(&ld_html);
        assert_eq!(title.as_deref(), Some("Platform Engineer"));
        assert_eq!(company.as_deref(), Some("Fictional Labs"));
        assert!(text.contains("Build reliable systems"));
        assert!(!text.contains("Stub."));

        let rendered = "The complete rendered posting describes responsibilities, qualifications, compensation, and a collaborative team environment. ".repeat(2);
        let dom_html = format!(
            "<html><head><title>Page title</title><script type=\"application/ld+json\">{{\"@type\":\"JobPosting\",\"title\":\"JSON title\",\"description\":\"Stub.\"}}</script></head><body><main><h1>Rendered title</h1><p>{rendered}</p></main></body></html>"
        );
        let (title, _, text) = static_public_text(&dom_html);
        assert_eq!(title.as_deref(), Some("Rendered title"));
        assert!(text.contains("complete rendered posting"));
        assert!(!text.contains("Stub."));
    }

    #[test]
    fn ac_250_comparison_reports_work_arrangement_and_conflict_warnings() {
        let result = compare_descriptions(
            "Work arrangement: Remote\nBuild APIs.",
            "Work arrangement: Hybrid\nBuild APIs.",
        );
        assert!(
            result["changes"][0]["categories"]
                .as_array()
                .unwrap()
                .iter()
                .any(|category| category == "Work arrangement")
        );
        let conflict =
            compare_descriptions("Remote role with API work.", "Hybrid role with API work.");
        assert!(conflict["warnings"].as_array().unwrap().is_empty());
        let conflict = compare_descriptions(
            "Remote or hybrid role with API work.",
            "Remote or hybrid role with API work.",
        );
        assert_eq!(conflict["warnings"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn ac_250_comparison_offsets_match_javascript_utf16_indices() {
        let before = "😀\nRemote role.\nSalary: USD 100.\n";
        let after = "😀\nHybrid role.\nSalary: USD 120.\n";
        let result = compare_descriptions(before, after);
        let change = &result["changes"][0];
        assert_eq!(change["before"]["text"], "Remote role.\nSalary: USD 100.\n");
        assert_eq!(change["before"]["start"], 3);
        assert_eq!(change["before"]["end"], 33);
        assert_eq!(change["after"]["text"], "Hybrid role.\nSalary: USD 120.\n");
        assert_eq!(change["after"]["start"], 3);
        assert_eq!(change["after"]["end"], 33);

        let old = "Work arrangement: Remote\nBuild APIs.";
        let new = "Work arrangement: Work from home\nBuild APIs.";
        assert!(
            compare_descriptions(old, new)["changes"][0]["summary"]
                .as_str()
                .unwrap()
                .contains("Passage changed")
        );
    }
}
