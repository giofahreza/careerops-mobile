//! Native upskill analysis and dated report generation.

use std::{
    collections::{HashMap, HashSet},
    fs,
    future::Future,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::LazyLock,
    time::Duration,
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use url::Url;

use crate::{
    AppState, keyword_match, patterns,
    posting_urls::first_markdown_link_target,
    profile,
    storage::{atomic_write_durable, decode_utf8_lossy},
    tracker,
};

const MIN_REPORTS: usize = 5;
const SCHEMA_VERSION: u64 = 2;
const LOW_FIT_SCORE: f64 = 4.0;
const SKIP_WINDOW: usize = 20;
const MAX_TARGETED_BODY_BYTES: usize = 1024 * 1024;
const MAX_TARGETED_URL_BYTES: usize = 2_048;
const MAX_TARGETED_URL_TEXT: usize = 12_000;
const MAX_TARGETED_PAGE_BYTES: usize = 2 * 1024 * 1024;
const TARGETED_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

static HTML_COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("valid HTML comment pattern"));
static GAP_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\|\s*Gap\s*\|\s*Severity\s*\|.*?\n\|[-|\s]+\n([\s\S]*?)(?:\n\n|\n##|\n\*\*|$)")
        .expect("valid gap table pattern")
});
static PEOPLE_THEME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:people|team) manage|\bmanag(?:e|es|ed|ing)\s+(?:\S+\s+){0,2}(?:teams?|engineers|managers|people|direct reports)\b|\bdirect reports\b")
        .expect("valid people-management requirement pattern")
});
static PRE_SALES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bpre-?sales\b").expect("valid pre-sales pattern"));
static SECURITY_CLEARANCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bclearance\b|\bTS/SCI\b").expect("valid security-clearance pattern")
});
static PHD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bph\.?d\b|\bdoctorate\b").expect("valid PhD requirement pattern")
});
static HORIZONTAL_SPACE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ \t\x{00a0}]+").expect("valid targeted horizontal space pattern")
});
static NEWLINE_SPACE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ \t\x{00a0}]*\n[ \t\x{00a0}]*").expect("valid targeted newline spacing pattern")
});
static MANY_NEWLINES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid targeted repeated newline pattern"));

type TargetedJdFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;

trait TargetedJdFetcher: Send + Sync {
    fn fetch<'a>(&'a self, url: &'a str) -> TargetedJdFuture<'a>;
}

struct NativeTargetedJdFetcher;

impl TargetedJdFetcher for NativeTargetedJdFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> TargetedJdFuture<'a> {
        Box::pin(async move {
            if crate::jd_fetch::resolve_jd_request(url).is_some()
                && let Ok(Some(text)) = crate::scan_feeds::fetch_known_job_description(url).await
            {
                return Ok(compact_targeted_text(&text, MAX_TARGETED_URL_TEXT));
            }

            let html = crate::portals_verify::fetch_public_page(
                url,
                TARGETED_FETCH_TIMEOUT,
                MAX_TARGETED_PAGE_BYTES,
            )
            .await?;
            let text = crate::jd_fetch::jd_html_to_text(&html);
            Ok(compact_targeted_text(&text, MAX_TARGETED_URL_TEXT))
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetedInput {
    url: Option<String>,
    jd_text: Option<String>,
}

#[derive(Clone, Debug)]
struct Requirement {
    requirement: String,
    importance: String,
    verdict: String,
}

#[derive(Clone, Debug)]
struct ParsedReport {
    score: Option<f64>,
    gap_text: String,
    has_machine_summary: bool,
    requirements: Vec<Requirement>,
}

#[derive(Clone, Debug)]
struct AnalysisReport {
    number: u64,
    date: String,
    state: String,
    score: Option<f64>,
    gap_text: String,
    requirements: Vec<Requirement>,
}

pub async fn get(State(state): State<AppState>, uri: Uri) -> Response {
    let min_reports = match parse_min_reports(uri.query()) {
        Ok(min_reports) => min_reports,
        Err(()) => return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST),
    };
    let Some(data_root) = state.data_root.as_deref() else {
        return unavailable("unparseable");
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    match analyze(&state, data_root, code_root, min_reports) {
        Ok(data) => Json(json!({"available": true, "reason": null, "data": data})).into_response(),
        Err(()) => unavailable("unparseable"),
    }
}

/// Generate the user-facing Markdown artifact for the current aggregate.
/// Optional model synthesis and web search are explicitly skipped because
/// this server has no native provider configured for either operation.
pub async fn post_report(State(state): State<AppState>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return report_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let data = match analyze(&state, data_root, code_root, MIN_REPORTS) {
        Ok(data) => data,
        Err(()) => {
            return report_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unparseable",
                "Could not read the upskill analysis inputs.",
            );
        }
    };
    if let Some(message) = data.get("error").and_then(Value::as_str) {
        let mut response = Json(json!({
            "ok": false,
            "reason": "insufficient-data",
            "error": message,
            "data": data,
        }))
        .into_response();
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
        return response;
    }

    let today = crate::followups_log::local_date();
    let directory = match upskill_report_directory(data_root) {
        Ok(directory) => directory,
        Err(_) => {
            return report_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unsafe-output-path",
                "Could not prepare the upskill report directory inside the data root.",
            );
        }
    };
    let previous = match latest_prior_report(&directory, &today) {
        Ok(previous) => previous,
        Err(_) => {
            return report_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "previous-report-read-failed",
                "Could not read the previous upskill report.",
            );
        }
    };
    let (markdown, summary) = render_upskill_report(&data, &today, previous.as_ref());
    let filename = format!("report-{today}.md");
    let report_path = directory.join(&filename);
    match fs::symlink_metadata(&report_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return report_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unsafe-output-target",
                "The dated upskill report path is not a regular file.",
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(_) => {
            return report_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "write-failed",
                "Could not inspect the dated upskill report path.",
            );
        }
    }
    if atomic_write_durable(&report_path, markdown.as_bytes()).is_err() {
        return report_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "write-failed",
            "Could not write the upskill report.",
        );
    }

    Json(json!({
        "ok": true,
        "date": today,
        "path": format!("data/upskill/{filename}"),
        "summary": summary,
        "report": markdown,
    }))
    .into_response()
}

fn report_error(status: StatusCode, reason: &str, message: &str) -> Response {
    let mut response = Json(json!({
        "ok": false,
        "reason": reason,
        "error": message,
    }))
    .into_response();
    *response.status_mut() = status;
    response
}

fn upskill_report_directory(data_root: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(data_root)?;
    let root = fs::canonicalize(data_root)?;
    let mut directory = root.clone();
    for component in ["data", "upskill"] {
        let candidate = directory.join(component);
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let resolved = fs::canonicalize(&candidate)?;
                if !resolved.starts_with(&root) || !resolved.is_dir() {
                    return Err(std::io::Error::other(
                        "upskill report directory escapes the data root",
                    ));
                }
                directory = resolved;
            }
            Ok(metadata) if metadata.is_dir() => {
                directory = fs::canonicalize(&candidate)?;
                if !directory.starts_with(&root) {
                    return Err(std::io::Error::other(
                        "upskill report directory escapes the data root",
                    ));
                }
            }
            Ok(_) => {
                return Err(std::io::Error::other(
                    "upskill report path component is not a directory",
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                fs::create_dir(&candidate)?;
                directory = fs::canonicalize(&candidate)?;
                if !directory.starts_with(&root) {
                    return Err(std::io::Error::other(
                        "upskill report directory escapes the data root",
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(directory)
}

struct PriorReport {
    date: String,
    markdown: String,
}

fn latest_prior_report(directory: &Path, today: &str) -> std::io::Result<Option<PriorReport>> {
    let mut candidates = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(date) = upskill_report_date(&name) else {
            continue;
        };
        if date.as_str() < today {
            candidates.push((date, entry.path()));
        }
    }
    let Some((date, path)) = candidates
        .into_iter()
        .max_by(|left, right| left.0.cmp(&right.0))
    else {
        return Ok(None);
    };
    let bytes = fs::read(path)?;
    Ok(Some(PriorReport {
        date,
        markdown: decode_utf8_lossy(&bytes),
    }))
}

fn upskill_report_date(filename: &str) -> Option<String> {
    let date = filename.strip_prefix("report-")?.strip_suffix(".md")?;
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some(date.to_owned())
}

fn render_upskill_report(
    data: &Value,
    date: &str,
    previous: Option<&PriorReport>,
) -> (String, Value) {
    let schema = data["schema_version"]
        .as_u64()
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let metadata = &data["metadata"];
    let reports_read = metadata["reportsRead"].as_u64().unwrap_or_default();
    let reports_scored = metadata["reportsScored"].as_u64().unwrap_or_default();
    let reports_with_summary = metadata["reportsWithMachineSummary"]
        .as_u64()
        .unwrap_or_default();
    let low_fit_reports = metadata["lowFitReports"].as_u64().unwrap_or_default();
    let gaps = ordered_gaps(
        data["gaps"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    );
    let diff = previous.map(|previous| compare_reports(data, &schema, previous));

    let mut markdown = format!(
        "# Skill-Gap Analysis -- {date}\n\n**Schema:** v{schema}\n**Reports analyzed:** {reports_read} ({reports_scored} scored, {low_fit_reports} low-fit)\n**Coverage note:** {reports_with_summary}/{reports_read} reports carry a Machine Summary block.\n\n**Synthesis:** skipped — no native model synthesis provider is configured for this service.\n\n## Gap Heatmap\n\n| Tier | Skill | Evidence | Source |\n|------|-------|----------|--------|\n"
    );
    for gap in &gaps {
        let skill = markdown_cell(gap["skill"].as_str().unwrap_or_default());
        let tier = markdown_cell(gap["tier"].as_str().unwrap_or("Low"));
        let low_fit = gap["lowFitReports"].as_u64().unwrap_or_default();
        markdown.push_str(&format!(
            "| {tier} | {skill} | named in {low_fit}/{low_fit_reports} low-fit reports | tracker |\n"
        ));
    }
    if gaps.is_empty() {
        markdown.push_str("| — | No open skill gaps | — | tracker |\n");
    }

    let covered = data["excludedAsKnown"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["skill"].as_str())
        .map(markdown_cell)
        .collect::<Vec<_>>();
    markdown.push_str("\n## Already Covered\n\n");
    if covered.is_empty() {
        markdown.push_str("No skills from report gaps are currently listed in the CV/profile.\n");
    } else {
        markdown.push_str(&format!(
            "Skills named in report gaps but present in your CV/profile: {}.\n",
            covered.join(", ")
        ));
        markdown.push_str("(If one of these genuinely IS a gap — e.g. the CV overstates it — update the source files and re-run.)\n");
    }

    if previous.is_some() {
        render_diff_section(
            &mut markdown,
            diff.as_ref().expect("diff for previous report"),
        );
    }

    markdown.push_str("\n## Suggested Order\n\n");
    if gaps.is_empty() {
        markdown.push_str("No open gaps to sequence.\n");
    } else {
        for (index, gap) in gaps.iter().take(5).enumerate() {
            let skill = markdown_cell(gap["skill"].as_str().unwrap_or_default());
            let low_fit = gap["lowFitReports"].as_u64().unwrap_or_default();
            let weighted = gap["weightedScore"].as_f64().unwrap_or_default();
            markdown.push_str(&format!(
                "{}. **{skill}** — named in {low_fit}/{low_fit_reports} low-fit reports; weighted score {weighted:.2}.\n",
                index + 1
            ));
        }
    }
    markdown.push_str("\n## Learning Plan\n\nLearning Plan skipped — no live web-search results available this run; the gap heatmap and Suggested Order above stand on their own.\n");

    let top_gaps = gaps
        .iter()
        .take(3)
        .map(|gap| {
            let skill = gap["skill"].as_str().unwrap_or_default();
            let evidence = format!(
                "named in {}/{} low-fit reports",
                gap["lowFitReports"].as_u64().unwrap_or_default(),
                low_fit_reports
            );
            json!({"skill": skill, "evidence": evidence})
        })
        .collect::<Vec<_>>();
    let top_skill = gaps.first().and_then(|gap| gap["skill"].as_str());
    let one_line = match top_skill {
        Some(skill) => format!(
            "{reports_scored} reports, {} distinct gaps, top tier: {skill}",
            gaps.len()
        ),
        None => format!("{reports_scored} reports, 0 distinct gaps"),
    };
    let (diff_value, diff_highlights) = match diff {
        Some(value) => (Some(value.summary), value.highlights),
        None => (None, Vec::new()),
    };
    let summary = json!({
        "oneLine": one_line,
        "topGaps": top_gaps,
        "diffHighlights": diff_highlights,
        "diff": diff_value,
    });
    (markdown, summary)
}

fn markdown_cell(value: &str) -> String {
    value
        .replace('|', "\\|")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_owned()
}

fn ordered_gaps(gaps: &[Value]) -> Vec<Value> {
    let mut gaps = gaps.to_vec();
    gaps.sort_by(|left, right| {
        tier_rank(left["tier"].as_str())
            .cmp(&tier_rank(right["tier"].as_str()))
            .then_with(|| {
                right["weightedScore"]
                    .as_f64()
                    .unwrap_or_default()
                    .partial_cmp(&left["weightedScore"].as_f64().unwrap_or_default())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| right["reports"].as_u64().cmp(&left["reports"].as_u64()))
            .then_with(|| left["skill"].as_str().cmp(&right["skill"].as_str()))
    });
    gaps
}

fn tier_rank(tier: Option<&str>) -> u8 {
    match tier {
        Some("Critical") => 0,
        Some("High") => 1,
        Some("Medium") => 2,
        _ => 3,
    }
}

struct ReportDiff {
    summary: Value,
    highlights: Vec<String>,
}

fn compare_reports(data: &Value, schema: &str, previous: &PriorReport) -> ReportDiff {
    let previous_schema = previous
        .markdown
        .lines()
        .find_map(|line| line.trim().strip_prefix("**Schema:** v"))
        .map(str::trim)
        .map(str::to_owned);
    if previous_schema.as_deref() != Some(schema) {
        let previous_schema = previous_schema.unwrap_or_else(|| "unknown".to_owned());
        let message = format!("previous report used schema v{previous_schema} — not comparable");
        return ReportDiff {
            summary: json!({
                "previousDate": previous.date,
                "previousSchema": previous_schema,
                "comparable": false,
                "closed": [],
                "new": [],
                "stillOpen": [],
                "highlights": [message],
            }),
            highlights: vec![message],
        };
    }

    let previous_skills = parse_heatmap_skills(&previous.markdown);
    let current_skills = data["gaps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|gap| gap["skill"].as_str())
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>();
    let excluded = data["excludedAsKnown"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|gap| gap["skill"].as_str())
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>();
    let closed = previous_skills
        .iter()
        .filter(|skill| !current_skills.contains(*skill) || excluded.contains(*skill))
        .cloned()
        .collect::<Vec<_>>();
    let new = current_skills
        .difference(&previous_skills)
        .cloned()
        .collect::<Vec<_>>();
    let still_open = current_skills
        .intersection(&previous_skills)
        .cloned()
        .collect::<Vec<_>>();
    let mut highlights = Vec::new();
    if !closed.is_empty() {
        highlights.push(format!(
            "{} gap{} closed",
            closed.join(", "),
            if closed.len() == 1 { "" } else { "s" }
        ));
    }
    if !new.is_empty() {
        highlights.push(format!("{} new", new.join(", ")));
    }
    if !still_open.is_empty() {
        highlights.push(format!("{} still open", still_open.join(", ")));
    }
    if highlights.is_empty() {
        highlights.push("No gap changes".to_owned());
    }
    let summary = json!({
        "previousDate": previous.date,
        "previousSchema": previous_schema,
        "comparable": true,
        "closed": closed,
        "new": new,
        "stillOpen": still_open,
        "highlights": highlights,
    });
    ReportDiff {
        summary,
        highlights,
    }
}

fn parse_heatmap_skills(markdown: &str) -> std::collections::BTreeSet<String> {
    let mut in_heatmap = false;
    let mut skills = std::collections::BTreeSet::new();
    for line in markdown.lines() {
        if line.starts_with("## ") {
            if line.trim() == "## Gap Heatmap" {
                in_heatmap = true;
                continue;
            }
            if in_heatmap {
                break;
            }
        }
        if !in_heatmap || !line.trim_start().starts_with('|') {
            continue;
        }
        let columns = line.split('|').map(str::trim).collect::<Vec<_>>();
        if columns.len() < 4
            || columns[1].eq_ignore_ascii_case("—")
            || columns[2].is_empty()
            || columns[2].eq_ignore_ascii_case("skill")
        {
            continue;
        }
        if columns[2]
            .chars()
            .all(|character| character == '-' || character.is_whitespace())
        {
            continue;
        }
        skills.insert(columns[2].replace("\\|", "|").to_owned());
    }
    skills
}

fn render_diff_section(markdown: &mut String, diff: &ReportDiff) {
    markdown.push_str("\n## Diff vs Previous Report\n\n");
    if !diff.summary["comparable"].as_bool().unwrap_or(false) {
        markdown.push_str(
            diff.highlights
                .first()
                .map(String::as_str)
                .unwrap_or("Previous report is not comparable."),
        );
        markdown.push('\n');
        return;
    }
    let date = diff.summary["previousDate"].as_str().unwrap_or_default();
    let closed = diff.summary["closed"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let new = diff.summary["new"].as_array().cloned().unwrap_or_default();
    let still_open = diff.summary["stillOpen"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let list = |items: &[Value], suffix: &str| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(|skill| format!("{skill}{suffix}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut parts = Vec::new();
    if !closed.is_empty() {
        parts.push(list(&closed, " gap closed"));
    }
    if !new.is_empty() {
        parts.push(format!("{} new", list(&new, "")));
    }
    if !still_open.is_empty() {
        parts.push(format!("{} still open", list(&still_open, "")));
    }
    if parts.is_empty() {
        parts.push("no gap changes".to_owned());
    }
    markdown.push_str(&format!("Since {date}: {}.\n", parts.join(", ")));
}

/// Analyze a single job description against the candidate's existing skills.
/// Local files are supplied as text by the HTTP client; server file paths are
/// never accepted as request input.
pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    handle_post(state, request, &NativeTargetedJdFetcher).await
}

async fn handle_post(
    state: AppState,
    request: Request<Body>,
    fetcher: &dyn TargetedJdFetcher,
) -> Response {
    let body = match to_bytes(request.into_body(), MAX_TARGETED_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return unavailable_with_status("invalid-input", StatusCode::PAYLOAD_TOO_LARGE);
        }
    };
    let input: TargetedInput = match serde_json::from_slice(&body) {
        Ok(input) => input,
        Err(_) => return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST),
    };
    if input.url.is_some() == input.jd_text.is_some() {
        return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST);
    }

    let (source, jd_text) = if let Some(raw_url) = input.url {
        let url = raw_url.trim();
        if !valid_targeted_url(url) {
            return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST);
        }
        match fetcher.fetch(url).await {
            Ok(text) => (url.to_owned(), text),
            Err(_) => return unavailable_with_status("fetch-failed", StatusCode::BAD_GATEWAY),
        }
    } else if let Some(jd_text) = input.jd_text {
        if jd_text.trim().is_empty() {
            return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST);
        }
        ("pasted-text".to_owned(), jd_text)
    } else {
        return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST);
    };

    let Some(data_root) = state.data_root.as_deref() else {
        return unavailable_with_status("unavailable", StatusCode::SERVICE_UNAVAILABLE);
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let data = targeted_result(
        data_root,
        code_root,
        state.profile_override.as_deref(),
        &source,
        &jd_text,
    );
    Json(json!({"available":true,"reason":null,"data":data})).into_response()
}

fn unavailable_with_status(reason: &str, status: StatusCode) -> Response {
    let mut response = Json(json!({
        "available": false,
        "reason": reason,
        "data": Value::Null,
    }))
    .into_response();
    *response.status_mut() = status;
    response
}

fn valid_targeted_url(raw_url: &str) -> bool {
    if raw_url.is_empty() || raw_url.len() > MAX_TARGETED_URL_BYTES {
        return false;
    }
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn targeted_result(
    data_root: &Path,
    code_root: &Path,
    profile_override: Option<&Path>,
    source: &str,
    jd_text: &str,
) -> Value {
    let cv_text = read_optional_text(&data_root.join("cv.md"));
    let cv_text = if cv_text.is_empty() {
        read_optional_text(&code_root.join("cv-example.md"))
    } else {
        cv_text
    };
    let profile_file = profile::profile_path(data_root, profile_override);
    let profile_text = read_optional_text(&profile_file);
    let known_skills = extract_known_skills(&cv_text, &profile_text);
    let gaps = keyword_match::extract_upskill_skills_in_match_order(jd_text);
    let (gaps, excluded_as_known): (Vec<_>, Vec<_>) = gaps
        .into_iter()
        .partition(|skill| !known_skills.contains(skill));
    let mut known_list = known_skills.into_iter().collect::<Vec<_>>();
    known_list.sort();
    json!({
        "mode": "targeted",
        "source": source,
        "gaps": gaps.into_iter().map(|skill| json!({"skill":skill})).collect::<Vec<_>>(),
        "excludedAsKnown": excluded_as_known.into_iter().map(|skill| json!({"skill":skill})).collect::<Vec<_>>(),
        "knownSkills": known_list,
    })
}

fn compact_targeted_text(input: &str, cap: usize) -> String {
    let compact = HORIZONTAL_SPACE_RE.replace_all(input, " ");
    let compact = NEWLINE_SPACE_RE.replace_all(&compact, "\n");
    let compact = MANY_NEWLINES_RE.replace_all(&compact, "\n\n");
    let compact = compact.trim();
    if compact.encode_utf16().count() <= cap {
        return compact.to_owned();
    }
    if cap == 0 {
        return String::new();
    }
    let mut end = compact.len();
    let mut units = 0;
    for (index, character) in compact.char_indices() {
        let next = units + character.len_utf16();
        if next > cap {
            end = index;
            break;
        }
        units = next;
    }
    format!("{}…", &compact[..end])
}

fn unavailable(reason: &str) -> Response {
    Json(json!({"available": false, "reason": reason, "data": null})).into_response()
}

fn parse_min_reports(query: Option<&str>) -> Result<usize, ()> {
    let Some(query) = query else {
        return Ok(MIN_REPORTS);
    };
    let mut min_reports = None;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if name != "minReports" || min_reports.is_some() {
            return Err(());
        }
        let value = value.as_ref();
        if value.is_empty()
            || value.starts_with('0')
            || !value.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(());
        }
        min_reports = Some(value.parse::<usize>().map_err(|_| ())?);
    }
    Ok(min_reports.unwrap_or(MIN_REPORTS))
}

fn analyze(
    state: &AppState,
    data_root: &Path,
    code_root: &Path,
    min_reports: usize,
) -> Result<Value, ()> {
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    match fs::metadata(&tracker_file) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(
                json!({"error":"No applications tracker found. Run some evaluations first."}),
            );
        }
        Err(_) => return Err(()),
    }
    let tracker_bytes = fs::read(&tracker_file).map_err(|_| ())?;
    let tracker_text = decode_utf8_lossy(&tracker_bytes);
    let applications = tracker::parse_applications(&tracker_text, data_root, code_root);

    let tracked_companies = applications
        .iter()
        .map(|application| company_key(&application.company))
        .filter(|name| !name.is_empty() && name != "?")
        .collect::<HashSet<_>>();

    let tracker_dirs = tracker_directories(data_root, code_root, &tracker_file);
    let mut reports_linked = 0usize;
    let mut reports_read = 0usize;
    let mut reports_with_machine_summary = 0usize;
    let mut reports = Vec::new();
    let states = patterns::canonical_states();

    for application in &applications {
        let Some(link_target) = first_markdown_link_target(&application.report) else {
            continue;
        };
        reports_linked += 1;
        let Some(content) = read_linked_report(data_root, &tracker_dirs, &link_target)? else {
            continue;
        };
        reports_read += 1;
        let parsed = parse_report_gaps(&content);
        if parsed.has_machine_summary {
            reports_with_machine_summary += 1;
        }
        let tracker_score = patterns::parse_js_float(&application.score);
        let number = application.n.parse::<u64>().map_err(|_| ())?;
        reports.push(AnalysisReport {
            number,
            date: application.date.clone(),
            state: patterns::normalize_status(&application.status, &states),
            score: tracker_score.or(parsed.score),
            gap_text: parsed.gap_text,
            requirements: parsed.requirements,
        });
    }

    let scored_count = reports
        .iter()
        .filter(|report| report.score.is_some())
        .count();
    if scored_count < min_reports {
        return Ok(json!({
            "error": format!("Not enough data: {scored_count}/{min_reports} scored reports. Evaluate more offers and come back."),
            "current": scored_count,
            "threshold": min_reports,
        }));
    }

    let cv_text = read_optional_text(&data_root.join("cv.md"));
    let profile_file = profile::profile_path(data_root, state.profile_override.as_deref());
    let profile_text = read_optional_text(&profile_file);
    let known_skills = extract_known_skills(&cv_text, &profile_text);
    let (gaps, excluded_as_known, excluded_as_company, low_fit_reports) =
        aggregate_gaps(&reports, &known_skills, &tracked_companies);
    let blockers = rank_skip_blockers(&reports);

    let known_list = {
        let mut skills = known_skills.into_iter().collect::<Vec<_>>();
        skills.sort();
        skills
    };

    Ok(json!({
        "schema_version": SCHEMA_VERSION,
        "metadata": {
            "reportsLinked": reports_linked,
            "reportsRead": reports_read,
            "reportsWithMachineSummary": reports_with_machine_summary,
            "reportsScored": scored_count,
            "lowFitReports": low_fit_reports,
            "lowFitScoreThreshold": 4,
            "knownSkillCount": known_list.len(),
            "trackedCompanyCount": tracked_companies.len(),
        },
        "gaps": gaps,
        "excludedAsKnown": excluded_as_known,
        "excludedAsCompanyName": excluded_as_company,
        "knownSkills": known_list,
        "skipBlockers": blockers,
    }))
}

fn tracker_directories(data_root: &Path, code_root: &Path, tracker_file: &Path) -> Vec<PathBuf> {
    let raw_tracker = std::env::var("CAREER_OPS_TRACKER")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(|value| {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                code_root.join(path)
            }
        })
        .unwrap_or_else(|| {
            let data_layout = data_root.join("data/applications.md");
            if data_layout.exists() {
                data_layout
            } else {
                data_root.join("applications.md")
            }
        });

    let mut directories = Vec::new();
    for path in [raw_tracker, tracker_file.to_path_buf()] {
        if let Some(parent) = path.parent() {
            let parent = lexical_normalize(parent);
            if !directories.contains(&parent) {
                directories.push(parent);
            }
        }
    }
    if !directories.contains(&data_root.to_path_buf()) {
        directories.push(data_root.to_path_buf());
    }
    directories
}

fn read_linked_report(
    data_root: &Path,
    tracker_dirs: &[PathBuf],
    target: &str,
) -> Result<Option<String>, ()> {
    let mut candidates = Vec::new();
    let root_dir = data_root.to_path_buf();
    for directory in tracker_dirs.iter().chain(std::iter::once(&root_dir)) {
        let candidate = node_path_join(directory, target);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }

    for candidate in candidates {
        if !within_reports(data_root, &candidate)? {
            continue;
        }
        match fs::read(&candidate) {
            Ok(bytes) => return Ok(Some(decode_utf8_lossy(&bytes))),
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(_) => return Err(()),
        }
    }
    Ok(None)
}

fn node_path_join(directory: &Path, target: &str) -> PathBuf {
    // Node's path.join keeps a leading separator in a later segment inside
    // the joined path; PathBuf::join would reset to the filesystem root.
    let mut joined = directory.as_os_str().to_os_string();
    if !joined.is_empty() {
        joined.push(std::path::MAIN_SEPARATOR_STR);
    }
    joined.push(target);
    lexical_normalize(Path::new(&joined))
}

fn within_reports(data_root: &Path, candidate: &Path) -> Result<bool, ()> {
    let data_root = lexical_normalize(data_root);
    let candidate = lexical_normalize(candidate);
    let Ok(relative) = candidate.strip_prefix(&data_root) else {
        return Ok(false);
    };
    let relative_text = relative.to_string_lossy().replace('\\', "/");
    if !relative_text.starts_with("reports/") || relative_text.contains("..") {
        return Ok(false);
    }

    let reports_root = data_root.join("reports");
    let canonical_root = match fs::canonicalize(reports_root) {
        Ok(path) => path,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(false);
        }
        Err(_) => return Err(()),
    };
    match fs::canonicalize(candidate) {
        Ok(path) => Ok(path.starts_with(canonical_root)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(true)
        }
        Err(_) => Err(()),
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut output = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => output.push(prefix.as_os_str()),
            Component::RootDir => output.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if output.file_name().is_some() {
                    output.pop();
                }
            }
            Component::Normal(value) => output.push(value),
        }
    }
    output
}

fn parse_report_gaps(raw_content: &str) -> ParsedReport {
    let content = raw_content.replace("\r\n", "\n").replace('\r', "\n");
    let mut gap_descriptions = Vec::new();
    let mut score = None;
    let mut has_machine_summary = false;
    let mut requirements = Vec::new();

    if let Some(summary) = patterns::parse_machine_summary(&content) {
        has_machine_summary = true;
        score = summary
            .get("score")
            .and_then(yaml_number)
            .filter(|value| value.is_finite());
        gap_descriptions.extend(normalize_yaml_list(summary.get("hard_stops")));
        gap_descriptions.extend(normalize_yaml_list(summary.get("soft_gaps")));
        requirements = parse_requirement_importance(summary.get("requirement_importance"));
    }

    let plain = content.replace("**", "");
    if score.is_none() {
        static GLOBAL_SCORE_RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\|\s*(?:Global)\s*\|\s*([\d.]+)/5\s*\|")
                .expect("valid global score pattern")
        });
        score = GLOBAL_SCORE_RE
            .captures(&plain)
            .and_then(|capture| capture.get(1))
            .and_then(|value| patterns::parse_js_float(value.as_str()));
    }

    if let Some(rows) = GAP_TABLE_RE
        .captures(&content)
        .and_then(|capture| capture.get(1))
    {
        for row in rows.as_str().lines().filter(|row| row.starts_with('|')) {
            let columns = row
                .split('|')
                .map(str::trim)
                .filter(|column| !column.is_empty())
                .collect::<Vec<_>>();
            if columns.len() >= 2 {
                gap_descriptions.push(columns[0].to_owned());
            }
        }
    }

    ParsedReport {
        score,
        gap_text: gap_descriptions.join("\n"),
        has_machine_summary,
        requirements,
    }
}

fn yaml_number(value: &YamlValue) -> Option<f64> {
    match value {
        YamlValue::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn normalize_yaml_list(value: Option<&YamlValue>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        YamlValue::Sequence(values) => values
            .iter()
            .map(js_yaml_string)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .collect(),
        YamlValue::Null => Vec::new(),
        YamlValue::String(value) if value.is_empty() => Vec::new(),
        YamlValue::Mapping(_) | YamlValue::Tagged(_) => Vec::new(),
        value => {
            let value = js_yaml_string(value).trim().to_owned();
            (!value.is_empty()).then_some(value).into_iter().collect()
        }
    }
}

fn js_yaml_string(value: &YamlValue) -> String {
    match value {
        YamlValue::Null => "null".to_owned(),
        YamlValue::Bool(value) => value.to_string(),
        YamlValue::Number(value) => value.to_string(),
        YamlValue::String(value) => value.clone(),
        YamlValue::Sequence(values) => values
            .iter()
            .map(|value| match value {
                YamlValue::Null => String::new(),
                value => js_yaml_string(value),
            })
            .collect::<Vec<_>>()
            .join(","),
        YamlValue::Mapping(_) => "[object Object]".to_owned(),
        YamlValue::Tagged(value) => js_yaml_string(&value.value),
    }
}

fn parse_requirement_importance(value: Option<&YamlValue>) -> Vec<Requirement> {
    let Some(YamlValue::Sequence(rows)) = value else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let requirement = row.get("requirement")?.as_str()?.trim();
            let importance = row.get("importance")?.as_str()?;
            let verdict = row.get("match")?.as_str()?;
            (!requirement.is_empty()).then(|| Requirement {
                requirement: requirement.to_owned(),
                importance: importance.trim().to_lowercase(),
                verdict: verdict.trim().to_lowercase(),
            })
        })
        .collect()
}

fn read_optional_text(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => fs::read(path)
            .map(|bytes| decode_utf8_lossy(&bytes))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn extract_known_skills(cv_raw: &str, profile_raw: &str) -> HashSet<String> {
    let cv = HTML_COMMENT_RE.replace_all(cv_raw, "\n");
    let profile_text = match profile::parse_yaml(profile_raw) {
        Ok(value) => yaml_value_text(&value),
        Err(_) => profile_raw.to_owned(),
    };
    keyword_match::extract_upskill_skills_in_match_order(&format!("{cv}\n{profile_text}"))
        .into_iter()
        .collect()
}

fn yaml_value_text(value: &YamlValue) -> String {
    fn walk(value: &YamlValue, output: &mut Vec<String>, depth: usize) {
        if depth > 128 {
            return;
        }
        match value {
            YamlValue::Null => {}
            YamlValue::Bool(value) => output.push(value.to_string()),
            YamlValue::Number(value) => output.push(value.to_string()),
            YamlValue::String(value) => output.push(value.clone()),
            YamlValue::Sequence(values) => {
                for value in values {
                    walk(value, output, depth + 1);
                }
            }
            YamlValue::Mapping(values) => {
                for (key, value) in values {
                    output.push(js_yaml_string(key));
                    walk(value, output, depth + 1);
                }
            }
            YamlValue::Tagged(value) => walk(&value.value, output, depth + 1),
        }
    }
    let mut output = Vec::new();
    walk(value, &mut output, 0);
    output.join("\n")
}

fn company_key(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Clone, Debug)]
struct Gap {
    skill: String,
    reports: usize,
    low_fit_reports: usize,
    weighted_score: f64,
    sources: Vec<u64>,
}

fn aggregate_gaps(
    reports: &[AnalysisReport],
    known_skills: &HashSet<String>,
    company_names: &HashSet<String>,
) -> (Vec<Value>, Vec<Value>, Vec<Value>, usize) {
    let total_low_fit = reports
        .iter()
        .filter(|report| report.score.is_some_and(|score| score < LOW_FIT_SCORE))
        .count();
    let mut gaps = Vec::<Gap>::new();
    let mut indices = HashMap::<String, usize>::new();
    let mut excluded_known = Vec::<(String, usize)>::new();
    let mut excluded_company = Vec::<(String, usize)>::new();

    for report in reports {
        let skills = keyword_match::extract_upskill_skills_in_match_order(&report.gap_text);
        for skill in skills {
            if known_skills.contains(&skill) {
                increment_count(&mut excluded_known, &skill);
                continue;
            }
            if company_names.contains(&company_key(&skill)) {
                increment_count(&mut excluded_company, &skill);
                continue;
            }
            let index = *indices.entry(skill.clone()).or_insert_with(|| {
                let index = gaps.len();
                gaps.push(Gap {
                    skill: skill.clone(),
                    reports: 0,
                    low_fit_reports: 0,
                    weighted_score: 0.0,
                    sources: Vec::new(),
                });
                index
            });
            let gap = &mut gaps[index];
            gap.reports += 1;
            gap.sources.push(report.number);
            gap.weighted_score += report.score.map_or(1.0, |score| (5.0 - score).max(0.0));
            if report.score.is_some_and(|score| score < LOW_FIT_SCORE) {
                gap.low_fit_reports += 1;
            }
        }
    }

    let mut gaps = gaps
        .into_iter()
        .map(|gap| {
            let share = if total_low_fit > 0 {
                gap.low_fit_reports as f64 / total_low_fit as f64
            } else {
                0.0
            };
            let low_fit_share = rounded_number(share);
            let weighted_score = rounded_number(gap.weighted_score);
            let tier = if share >= 0.5 && gap.low_fit_reports >= 3 {
                "Critical"
            } else if share >= 0.3 && gap.low_fit_reports >= 2 {
                "High"
            } else if gap.low_fit_reports >= 2 {
                "Medium"
            } else {
                "Low"
            };
            json!({
                "skill": gap.skill,
                "reports": gap.reports,
                "lowFitReports": gap.low_fit_reports,
                "weightedScore": weighted_score,
                "sources": gap.sources,
                "lowFitShare": low_fit_share,
                "tier": tier,
            })
        })
        .collect::<Vec<_>>();
    gaps.sort_by(|left, right| {
        let weighted = right["weightedScore"]
            .as_f64()
            .unwrap_or_default()
            .partial_cmp(&left["weightedScore"].as_f64().unwrap_or_default())
            .unwrap_or(std::cmp::Ordering::Equal);
        weighted.then_with(|| right["reports"].as_u64().cmp(&left["reports"].as_u64()))
    });

    (
        gaps,
        count_values(excluded_known),
        count_values(excluded_company),
        total_low_fit,
    )
}

fn increment_count(counts: &mut Vec<(String, usize)>, skill: &str) {
    if let Some((_, count)) = counts.iter_mut().find(|(existing, _)| existing == skill) {
        *count += 1;
    } else {
        counts.push((skill.to_owned(), 1));
    }
}

fn count_values(mut counts: Vec<(String, usize)>) -> Vec<Value> {
    counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    counts
        .into_iter()
        .map(|(skill, reports)| json!({"skill":skill,"reports":reports}))
        .collect()
}

fn round_two(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn rounded_number(value: f64) -> Value {
    let value = round_two(value);
    if value.fract() == 0.0 && value >= i64::MIN as f64 && value <= i64::MAX as f64 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

#[derive(Clone, Debug)]
struct Blocker {
    label: String,
    kind: &'static str,
    skips: usize,
    missing: usize,
    partial: usize,
    close_calls: usize,
    reports: Vec<u64>,
    wordings: Vec<String>,
}

fn rank_skip_blockers(reports: &[AnalysisReport]) -> Value {
    let mut recent = reports
        .iter()
        .filter(|report| report.state == "skip" || report.state == "discarded")
        .collect::<Vec<_>>();
    recent.sort_by(|left, right| {
        right
            .date
            .cmp(&left.date)
            .then_with(|| right.number.cmp(&left.number))
    });
    recent.truncate(SKIP_WINDOW);

    let mut blockers = Vec::<Blocker>::new();
    let mut indexes = HashMap::<String, usize>::new();
    for report in &recent {
        let mut per_report = Vec::<(String, String, &'static str, usize, Vec<String>)>::new();
        for row in &report.requirements {
            if !matches!(row.importance.as_str(), "critical" | "high")
                || !matches!(row.verdict.as_str(), "missing" | "partial")
            {
                continue;
            }
            for (key, label, kind) in blocker_groups(&row.requirement) {
                let found = per_report.iter_mut().find(|item| item.0 == key);
                if let Some(item) = found {
                    if item.3 == 0 || item.1.is_empty() {
                        item.1 = label;
                    }
                    if row.verdict == "missing" {
                        item.3 = 2;
                    } else if item.3 == 0 {
                        item.3 = 1;
                    }
                    item.4.push(row.requirement.clone());
                } else {
                    per_report.push((
                        key,
                        label,
                        kind,
                        if row.verdict == "missing" { 2 } else { 1 },
                        vec![row.requirement.clone()],
                    ));
                }
            }
        }

        for (key, label, kind, verdict, wordings) in per_report {
            let index = *indexes.entry(key).or_insert_with(|| {
                let index = blockers.len();
                blockers.push(Blocker {
                    label,
                    kind,
                    skips: 0,
                    missing: 0,
                    partial: 0,
                    close_calls: 0,
                    reports: Vec::new(),
                    wordings: Vec::new(),
                });
                index
            });
            let blocker = &mut blockers[index];
            blocker.skips += 1;
            if verdict == 2 {
                blocker.missing += 1;
            } else {
                blocker.partial += 1;
            }
            if report.score.is_some_and(|score| score >= 3.5) {
                blocker.close_calls += 1;
            }
            blocker.reports.push(report.number);
            for wording in wordings {
                if !blocker.wordings.contains(&wording) {
                    blocker.wordings.push(wording);
                }
            }
        }
    }

    let mut blockers = blockers
        .into_iter()
        .filter(|blocker| blocker.skips >= 2)
        .collect::<Vec<_>>();
    blockers.sort_by(|left, right| {
        right
            .skips
            .cmp(&left.skips)
            .then_with(|| right.close_calls.cmp(&left.close_calls))
            .then_with(|| left.label.to_lowercase().cmp(&right.label.to_lowercase()))
    });
    blockers.truncate(5);
    json!({
        "window": SKIP_WINDOW,
        "skips": recent.len(),
        "blockers": blockers.into_iter().map(|blocker| json!({
            "label": blocker.label,
            "kind": blocker.kind,
            "skips": blocker.skips,
            "missing": blocker.missing,
            "partial": blocker.partial,
            "closeCalls": blocker.close_calls,
            "nudge": if blocker.partial >= blocker.missing { "evidence" } else { "learn" },
            "reports": blocker.reports,
            "wordings": blocker.wordings.into_iter().take(3).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

fn blocker_groups(requirement: &str) -> Vec<(String, String, &'static str)> {
    let skills = keyword_match::extract_upskill_skills_in_match_order(requirement);
    if !skills.is_empty() {
        return skills
            .into_iter()
            .map(|skill| (format!("skill:{skill}"), skill, "skill"))
            .collect();
    }
    let theme = if PEOPLE_THEME_RE.is_match(requirement) {
        Some("People management")
    } else if PRE_SALES_RE.is_match(requirement) {
        Some("Pre-sales")
    } else if SECURITY_CLEARANCE_RE.is_match(requirement) {
        Some("Security clearance")
    } else if PHD_RE.is_match(requirement) {
        Some("PhD")
    } else {
        None
    };
    if let Some(label) = theme {
        return vec![(format!("theme:{label}"), label.to_owned(), "theme")];
    }
    let label = requirement.split_whitespace().collect::<Vec<_>>().join(" ");
    vec![(
        format!("requirement:{}", label.to_lowercase()),
        label,
        "requirement",
    )]
}

#[cfg(test)]
mod tests {
    use super::{
        AnalysisReport, Requirement, TargetedJdFetcher, TargetedJdFuture, aggregate_gaps,
        compact_targeted_text, extract_known_skills, handle_post, parse_report_gaps,
        rank_skip_blockers, valid_targeted_url,
    };
    use axum::{body::Body, http::Request};
    use serde_json::json;
    use std::{
        collections::HashSet,
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct FixtureTargetedJdFetcher(&'static str);

    impl TargetedJdFetcher for FixtureTargetedJdFetcher {
        fn fetch<'a>(&'a self, _url: &'a str) -> TargetedJdFuture<'a> {
            let text = self.0;
            Box::pin(async move { Ok(text.to_owned()) })
        }
    }

    #[test]
    fn ac_278_parses_legacy_report_gap_sources() {
        let report = "# Evaluation\r\n\r\n| Gap | Severity | Mitigation |\r\n|---|---|---|\r\n| SQL experience missing | soft gap | Practice |\r\n\r\n## Machine Summary\r\n\r\n```yaml\r\nscore: 3.2\r\nhard_stops:\r\n  - No Kubernetes experience\r\nsoft_gaps: Airflow exposure is limited\r\nrequirement_importance:\r\n  - requirement: people management\r\n    importance: critical\r\n    match: missing\r\n```\r\n";
        let parsed = parse_report_gaps(report);
        assert_eq!(parsed.score, Some(3.2));
        assert!(parsed.has_machine_summary);
        assert!(parsed.gap_text.contains("Kubernetes"));
        assert!(parsed.gap_text.contains("Airflow"));
        assert!(parsed.gap_text.contains("SQL"));
        assert_eq!(parsed.requirements.len(), 1);
    }

    #[test]
    fn ac_279_yaml_comments_and_known_skill_aliases_match_legacy() {
        let known = extract_known_skills(
            "## Skills\nKubernetes\n<!-- learning Python soon -->\n",
            "skills:\n  k8s: expert\n# no Java experience\n",
        );
        assert!(known.contains("Kubernetes"));
        assert!(!known.contains("Python"));
        assert!(!known.contains("Java"));
        let malformed = extract_known_skills("", "skills: [\n# Python\n");
        assert!(malformed.contains("Python"));
    }

    #[test]
    fn ac_280_deduplicates_blocker_verdicts_per_report() {
        let requirement = |requirement: &str, verdict: &str| Requirement {
            requirement: requirement.to_owned(),
            importance: "critical".to_owned(),
            verdict: verdict.to_owned(),
        };
        let reports = [
            AnalysisReport {
                number: 2,
                date: "2026-01-02".into(),
                state: "skip".into(),
                score: Some(3.5),
                gap_text: String::new(),
                requirements: vec![
                    requirement("Kubernetes", "partial"),
                    requirement("Kubernetes", "missing"),
                ],
            },
            AnalysisReport {
                number: 1,
                date: "2026-01-01".into(),
                state: "discarded".into(),
                score: Some(3.0),
                gap_text: String::new(),
                requirements: vec![requirement("K8s required", "partial")],
            },
        ];
        let blockers = rank_skip_blockers(&reports);
        assert_eq!(blockers["skips"], 2);
        assert_eq!(blockers["blockers"][0]["label"], "Kubernetes");
        assert_eq!(blockers["blockers"][0]["missing"], 1);
        assert_eq!(blockers["blockers"][0]["partial"], 1);
        assert_eq!(blockers["blockers"][0]["nudge"], "evidence");
        assert_eq!(blockers["blockers"][0]["reports"], json!([2, 1]));
    }

    #[test]
    fn ac_280_uses_latest_twenty_and_preserves_skill_theme_and_wording_groups() {
        let critical = |requirement: &str| Requirement {
            requirement: requirement.to_owned(),
            importance: "critical".to_owned(),
            verdict: "missing".to_owned(),
        };
        let medium = Requirement {
            requirement: "Terraform knowledge".to_owned(),
            importance: "medium".to_owned(),
            verdict: "missing".to_owned(),
        };
        let mut reports = (1..=22)
            .map(|number| AnalysisReport {
                number,
                date: format!("2026-01-{number:02}"),
                state: "skip".to_owned(),
                score: Some(3.5),
                gap_text: String::new(),
                requirements: vec![
                    critical("Kubernetes experience"),
                    critical("Pre-sales support"),
                    critical("Customer data compliance"),
                    medium.clone(),
                ],
            })
            .collect::<Vec<_>>();
        reports.push(AnalysisReport {
            number: 100,
            date: "2026-12-01".to_owned(),
            state: "applied".to_owned(),
            score: Some(2.0),
            gap_text: String::new(),
            requirements: vec![critical("Kubernetes experience")],
        });

        let blockers = rank_skip_blockers(&reports);
        assert_eq!(blockers["skips"], 20);
        let rows = blockers["blockers"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        let wording = rows
            .iter()
            .find(|row| row["label"] == "Customer data compliance")
            .unwrap();
        assert_eq!(wording["kind"], "requirement");
        let skill = rows
            .iter()
            .find(|row| row["label"] == "Kubernetes")
            .unwrap();
        assert_eq!(skill["kind"], "skill");
        assert_eq!(skill["skips"], 20);
        assert_eq!(skill["closeCalls"], 20);
        assert_eq!(skill["reports"][0], 22);
        assert_eq!(skill["reports"][19], 3);
        assert_eq!(skill["nudge"], "learn");
        let theme = rows.iter().find(|row| row["label"] == "Pre-sales").unwrap();
        assert_eq!(theme["kind"], "theme");
    }

    #[test]
    fn ac_278_aggregates_once_per_report_and_applies_low_fit_tiers() {
        let reports = (1..=5)
            .map(|number| AnalysisReport {
                number,
                date: format!("2026-01-{number:02}"),
                state: "evaluated".into(),
                score: Some(if number <= 3 { 2.5 } else { 4.2 }),
                gap_text: if number <= 3 {
                    "Terraform and Spark; Terraform".into()
                } else {
                    "Spark".into()
                },
                requirements: Vec::new(),
            })
            .collect::<Vec<_>>();
        let (gaps, _, _, low_fit) = aggregate_gaps(&reports, &HashSet::new(), &HashSet::new());
        assert_eq!(low_fit, 3);
        let terraform = gaps.iter().find(|gap| gap["skill"] == "Terraform").unwrap();
        assert_eq!(terraform["reports"], 3);
        assert_eq!(terraform["tier"], "Critical");
        assert_eq!(terraform["weightedScore"], 7.5);
    }

    #[test]
    fn ac_281_url_compaction_matches_the_legacy_length_cap() {
        let text = format!("{}🧑", "a".repeat(11_999));
        let compact = compact_targeted_text(&text, 12_000);
        assert_eq!(compact.encode_utf16().count(), 12_000);
        assert!(compact.ends_with('…'));
        assert_eq!(
            compact_targeted_text("  Kubernetes\t Python  ", 12_000),
            "Kubernetes Python"
        );
    }

    #[test]
    fn ac_282_url_validation_requires_bounded_http_input_without_credentials() {
        assert!(valid_targeted_url("https://jobs.example.test/1"));
        assert!(valid_targeted_url("http://jobs.example.test/1"));
        assert!(!valid_targeted_url(""));
        assert!(!valid_targeted_url("file:///etc/passwd"));
        assert!(!valid_targeted_url(
            "https://user:secret@jobs.example.test/1"
        ));
        assert!(!valid_targeted_url("https://?q=1"));
        assert!(!valid_targeted_url(&format!(
            "https://example.test/{}",
            "x".repeat(2_050)
        )));
    }

    #[tokio::test]
    async fn ac_281_url_input_returns_targeted_skills_and_source_url() {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-upskill-targeted-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data");
        let code_root = root.join("code");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        fs::write(data_root.join("cv.md"), "## Skills\n- Python\n").unwrap();
        let state = crate::AppState {
            data_root: Some(data_root),
            code_root: Some(code_root),
            data_root_refusal: None,
            profile_override: None,
            portals_override: None,
            followups_override: None,
            scheduled_jobs_override: None,
            jd_pdf_worker_executable: None,
            usage: crate::usage::UsageService::default(),
            apply_sessions: Default::default(),
        };
        let request = Request::builder()
            .method("POST")
            .uri("/api/upskill")
            .body(Body::from(
                json!({"url":"https://jobs.example.test/1"}).to_string(),
            ))
            .unwrap();
        let fetcher = FixtureTargetedJdFetcher("Python, Kubernetes, and TypeScript.");
        let response = handle_post(state, request, &fetcher).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["data"]["source"], "https://jobs.example.test/1");
        assert_eq!(
            result["data"]["excludedAsKnown"],
            json!([{"skill":"Python"}])
        );
        assert_eq!(
            result["data"]["gaps"],
            json!([{"skill":"Kubernetes"},{"skill":"TypeScript"}])
        );
        fs::remove_dir_all(root).unwrap();
    }
}
