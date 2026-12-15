use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{self, ErrorKind},
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::Local;
use regex::Regex;
use serde_json::{Map, Value, json};
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::{
    AppState,
    posting_urls::first_markdown_link_target,
    storage::decode_utf8_lossy,
    tracker::{self, Application},
};

const STATES_YAML: &str = include_str!("../../career-ops-1.41.0/templates/states.yml");
const DISCARD_REASONS_YAML: &str =
    include_str!("../../career-ops-1.41.0/templates/discard-reasons.yml");
const MIN_THRESHOLD: usize = 5;
const MIN_VENDOR_N: usize = 8;
const MIN_FAMILY_N: usize = 20;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const OUTCOMES: [&str; 6] = [
    "positive",
    "awaiting",
    "negative",
    "discarded",
    "self_filtered",
    "pending",
];
const SUBMITTED: [&str; 7] = [
    "applied",
    "responded",
    "assessment",
    "interview",
    "offer",
    "hired",
    "rejected",
];
const ADVANCED: [&str; 5] = ["responded", "assessment", "interview", "offer", "hired"];
const REASON_BEARING: [&str; 3] = ["negative", "discarded", "self_filtered"];
const VENDOR_SCOPE: [&str; 5] = ["greenhouse", "lever", "ashby", "workday", "icims"];
const VENDOR_CITATION: &str =
    "Bommasani et al., Algorithmic Monocultures in Hiring, FAccT 2026 (arXiv:2605.27371)";

#[derive(Clone, Debug, Default)]
struct ReportGap {
    description: String,
    severity: String,
}

#[derive(Clone, Debug, Default)]
struct ReportData {
    machine_summary: Option<YamlValue>,
    archetype: Option<String>,
    remote: Option<String>,
    team_size: Option<String>,
    url: Option<String>,
    global_score: Option<f64>,
    gaps: Vec<ReportGap>,
    discard_reasons: Vec<String>,
}

#[derive(Clone, Debug)]
struct Enriched {
    application: Application,
    status: String,
    outcome: &'static str,
    score: f64,
    report: Option<ReportData>,
    remote_bucket: String,
    company_size: String,
    vendor: Option<String>,
}

#[derive(Clone, Debug)]
struct TrackerPaths {
    tracker: PathBuf,
    data_root: PathBuf,
    tracker_dirs: Vec<PathBuf>,
    reports_roots: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug)]
struct AnalysisOptions {
    min_threshold: usize,
    min_vendor_n: usize,
    min_family_n: usize,
}

impl Default for AnalysisOptions {
    fn default() -> Self {
        Self {
            min_threshold: MIN_THRESHOLD,
            min_vendor_n: MIN_VENDOR_N,
            min_family_n: MIN_FAMILY_N,
        }
    }
}

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let options = match parse_analysis_options(request.uri().query()) {
        Ok(options) => options,
        Err(error) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response();
        }
    };
    let Some(data_root) = state.data_root.as_deref() else {
        return Json(json!({"available": false, "patterns": null})).into_response();
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let result = analyze_from_disk(data_root, code_root, options);
    match result {
        Ok(patterns) => Json(json!({"available": true, "patterns": patterns})).into_response(),
        Err(_) => Json(json!({"available": false, "patterns": null})).into_response(),
    }
}

fn parse_analysis_options(query: Option<&str>) -> Result<AnalysisOptions, String> {
    let mut values = HashMap::new();
    if let Some(query) = query {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let key = key.into_owned();
            if matches!(key.as_str(), "minThreshold" | "minVendorN" | "minFamilyN")
                && values.insert(key.clone(), value.into_owned()).is_some()
            {
                return Err(format!("{key} may be specified only once"));
            }
        }
    }
    let parse = |name: &str, default: usize, allow_zero: bool| {
        let Some(raw) = values.get(name) else {
            return Ok(default);
        };
        if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!(
                "{name} must be a {} safe integer",
                if allow_zero {
                    "non-negative"
                } else {
                    "positive"
                }
            ));
        }
        let number = raw.parse::<u64>().map_err(|_| {
            format!(
                "{name} must be a {} safe integer",
                if allow_zero {
                    "non-negative"
                } else {
                    "positive"
                }
            )
        })?;
        if number > MAX_SAFE_INTEGER || (!allow_zero && number == 0) {
            return Err(format!(
                "{name} must be a {} safe integer",
                if allow_zero {
                    "non-negative"
                } else {
                    "positive"
                }
            ));
        }
        usize::try_from(number).map_err(|_| format!("{name} is too large for this platform"))
    };
    Ok(AnalysisOptions {
        min_threshold: parse("minThreshold", MIN_THRESHOLD, true)?,
        min_vendor_n: parse("minVendorN", MIN_VENDOR_N, false)?,
        min_family_n: parse("minFamilyN", MIN_FAMILY_N, false)?,
    })
}

fn analyze_from_disk(
    data_root: &Path,
    code_root: &Path,
    options: AnalysisOptions,
) -> io::Result<Value> {
    let paths = tracker_paths(data_root, code_root);
    let tracker_text = read_optional_text(&paths.tracker)?;
    let Some(tracker_text) = tracker_text else {
        return Ok(json!({"error":"No applications found in tracker.","noData":true}));
    };
    let applications = tracker::parse_applications(&tracker_text, data_root, code_root);
    if applications.is_empty() {
        return Ok(json!({"error":"No applications found in tracker.","noData":true}));
    }
    let status_log = read_optional_text(
        &paths
            .tracker
            .parent()
            .unwrap_or(data_root)
            .join("status-log.tsv"),
    )?
    .unwrap_or_default();
    analyze_applications(applications, &paths, &status_log, options)
}

fn tracker_paths(data_root: &Path, code_root: &Path) -> TrackerPaths {
    let raw_tracker = match env::var("CAREER_OPS_TRACKER") {
        Ok(value) if !value.trim().is_empty() => {
            let path = PathBuf::from(value.trim());
            if path.is_absolute() {
                path
            } else {
                code_root.join(path)
            }
        }
        _ => {
            let preferred = data_root.join("data/applications.md");
            if preferred.exists() {
                preferred
            } else {
                data_root.join("applications.md")
            }
        }
    };
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let mut tracker_dirs = Vec::new();
    if let Some(parent) = tracker_path.parent() {
        tracker_dirs.push(parent.to_owned());
    }
    if let Some(parent) = raw_tracker.parent()
        && !tracker_dirs.iter().any(|path| path == parent)
    {
        tracker_dirs.push(parent.to_owned());
    }
    let mut reports_roots = vec![data_root.join("reports")];
    for root in [workspace_root(&raw_tracker), workspace_root(&tracker_path)] {
        let reports = root.join("reports");
        if !reports_roots.contains(&reports) {
            reports_roots.push(reports);
        }
    }
    TrackerPaths {
        tracker: tracker_path,
        data_root: data_root.to_owned(),
        tracker_dirs,
        reports_roots,
    }
}

fn workspace_root(tracker_path: &Path) -> PathBuf {
    let parent = tracker_path.parent().unwrap_or_else(|| Path::new("."));
    if parent.file_name().is_some_and(|name| name == "data") {
        parent.parent().unwrap_or(parent).to_owned()
    } else {
        parent.to_owned()
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() && !result.has_root() {
                    result.push(component.as_os_str());
                }
            }
            Component::Normal(value) => result.push(value),
        }
    }
    result
}

fn join_tracker_link(directory: &Path, target: &str) -> PathBuf {
    // Node's path.join treats a leading separator in a later segment as part
    // of that segment instead of resetting to the filesystem root. Preserve
    // that behavior for absolute-looking Markdown links before normalizing.
    let mut joined = directory.as_os_str().to_os_string();
    if !joined.is_empty() {
        joined.push(std::path::MAIN_SEPARATOR_STR);
    }
    joined.push(target);
    lexical_normalize(Path::new(&joined))
}

fn read_optional_text(path: &Path) -> io::Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(decode_utf8_lossy(&bytes))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == ErrorKind::NotADirectory => Ok(None),
        Err(error) => Err(error),
    }
}

fn analyze_applications(
    applications: Vec<Application>,
    paths: &TrackerPaths,
    status_log: &str,
    options: AnalysisOptions,
) -> io::Result<Value> {
    let states = canonical_states();
    let enriched = applications
        .into_iter()
        .map(|application| {
            let report = read_report(&application.report, paths)?;
            let status = normalize_status(&application.status, &states);
            let outcome = classify_outcome(&status);
            let score = parse_js_float(&application.score)
                .or_else(|| report.as_ref().and_then(|report| report.global_score))
                .unwrap_or(0.0);
            let remote = report
                .as_ref()
                .and_then(|report| report.remote.as_deref())
                .filter(|value| !value.is_empty())
                .unwrap_or(&application.notes);
            let team_size = report
                .as_ref()
                .and_then(|report| report.team_size.as_deref())
                .unwrap_or_default();
            let vendor = report
                .as_ref()
                .and_then(|report| report.url.as_deref())
                .and_then(known_ats_vendor);
            Ok(Enriched {
                remote_bucket: classify_remote(remote),
                company_size: classify_company_size(team_size),
                vendor,
                application,
                status,
                outcome,
                score,
                report,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;

    if enriched.is_empty() {
        return Ok(json!({"error":"No applications found in tracker.","noData":true}));
    }
    let submitted = enriched
        .iter()
        .filter(|entry| SUBMITTED.contains(&entry.status.as_str()))
        .count();
    if submitted < options.min_threshold {
        return Ok(json!({
            "error": format!("Not enough data: {submitted}/{} applications sent. Keep applying and come back later.", options.min_threshold),
            "current": submitted,
            "threshold": options.min_threshold,
        }));
    }

    Ok(build_analysis(&enriched, status_log, options))
}

pub(crate) fn canonical_states() -> HashMap<String, String> {
    let document: YamlValue = serde_yaml_ng::from_str(STATES_YAML).unwrap_or(YamlValue::Null);
    let mut states = HashMap::new();
    if let Some(list) = document.get("states").and_then(YamlValue::as_sequence) {
        for state in list {
            let Some(id) = state.get("id").and_then(YamlValue::as_str) else {
                continue;
            };
            let id = id.to_lowercase();
            for key in [state.get("id"), state.get("label")]
                .into_iter()
                .flatten()
                .filter_map(YamlValue::as_str)
                .chain(
                    state
                        .get("aliases")
                        .and_then(YamlValue::as_sequence)
                        .into_iter()
                        .flatten()
                        .filter_map(YamlValue::as_str),
                )
            {
                states.insert(fold_status(key), id.clone());
            }
        }
    }
    states
}

pub(crate) fn normalize_status(raw: &str, states: &HashMap<String, String>) -> String {
    let raw = status_without_date(raw);
    let folded = fold_status(raw);
    states.get(&folded).cloned().unwrap_or(folded)
}

fn status_without_date(raw: &str) -> &str {
    static DATE_SUFFIX: OnceLock<Regex> = OnceLock::new();
    let regex = DATE_SUFFIX
        .get_or_init(|| Regex::new(r"\s+\d{4}-\d{2}-\d{2}.*$").expect("valid status date regex"));
    regex
        .find(raw)
        .map_or(raw, |matched| &raw[..matched.start()])
}

fn fold_status(raw: &str) -> String {
    raw.replace("**", "")
        .trim()
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .replace('\u{0307}', "")
}

fn classify_outcome(status: &str) -> &'static str {
    match status {
        "hired" | "interview" | "offer" | "responded" | "assessment" => "positive",
        "applied" => "awaiting",
        "rejected" => "negative",
        "discarded" => "discarded",
        "skip" => "self_filtered",
        _ => "pending",
    }
}

pub(crate) fn parse_js_float(raw: &str) -> Option<f64> {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    let regex = PREFIX.get_or_init(|| {
        Regex::new(r"^[\x20\t\r\n]*[+-]?(?:Infinity|(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)")
            .expect("valid parseFloat regex")
    });
    regex
        .find(raw)
        .and_then(|matched| matched.as_str().trim().parse::<f64>().ok())
        .filter(|number| number.is_finite())
}

fn read_report(report_cell: &str, paths: &TrackerPaths) -> io::Result<Option<ReportData>> {
    let Some(target) = first_markdown_link_target(report_cell) else {
        return Ok(None);
    };
    let mut candidates = Vec::new();
    for directory in &paths.tracker_dirs {
        let candidate = join_tracker_link(directory, &target);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    let root_candidate = join_tracker_link(&paths.data_root, &target);
    if !candidates.contains(&root_candidate) {
        candidates.push(root_candidate);
    }
    for candidate in candidates {
        let mut allowed = false;
        for root in &paths.reports_roots {
            if within_reports(&candidate, root)? {
                allowed = true;
                break;
            }
        }
        if !allowed {
            continue;
        }
        match read_optional_text(&candidate)? {
            Some(contents) => return Ok(Some(parse_report(&contents))),
            None => continue,
        }
    }
    Ok(None)
}

fn within_reports(candidate: &Path, reports_root: &Path) -> io::Result<bool> {
    let Ok(relative) = candidate.strip_prefix(reports_root) else {
        return Ok(false);
    };
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative.to_string_lossy().contains("..")
    {
        return Ok(false);
    }
    let real_root = match reports_root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotADirectory => return Ok(false),
        Err(error) => return Err(error),
    };
    let real_candidate = match candidate.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
        Err(error) if error.kind() == ErrorKind::NotADirectory => return Ok(true),
        Err(error) => return Err(error),
    };
    Ok(real_candidate.starts_with(&real_root) && real_candidate != real_root)
}

fn parse_report(raw: &str) -> ReportData {
    let content = raw.replace("\r\n", "\n").replace('\r', "\n");
    let machine = parse_machine_summary(&content);
    let mut report = ReportData::default();
    if let Some(summary) = machine.as_ref() {
        report.archetype = yaml_scalar(summary.get("archetype"));
        report.remote = yaml_scalar(summary.get("remote"));
        report.team_size = yaml_scalar(summary.get("team_size"));
        report.global_score = summary
            .get("score")
            .and_then(|value| yaml_number(Some(value)))
            .filter(|score| score.is_finite());
        report.discard_reasons = yaml_list(summary.get("discard_reasons"));
        for hard_stop in yaml_list(summary.get("hard_stops")) {
            report.gaps.push(ReportGap {
                description: hard_stop,
                severity: "hard stop".to_owned(),
            });
        }
        for soft_gap in yaml_list(summary.get("soft_gaps")) {
            report.gaps.push(ReportGap {
                description: soft_gap,
                severity: "soft gap".to_owned(),
            });
        }
    }
    report.machine_summary = machine;
    let plain = content.replace("**", "");
    let (url, archetype_header) = report_header_fields(&plain);
    report.url = url;
    let table = report_table_fields(&plain);
    if report.archetype.is_none() {
        report.archetype = table.get("archetype").cloned().or(archetype_header);
    }
    if report.remote.is_none() {
        report.remote = table.get("remote").cloned();
    }
    if report.team_size.is_none() {
        report.team_size = table.get("team_size").cloned();
    }
    if report.global_score.is_none() {
        report.global_score = report_score(&plain, "global");
    }
    for gap in report_table_gaps(&content) {
        if !report
            .gaps
            .iter()
            .any(|existing| existing.description.to_lowercase() == gap.description.to_lowercase())
        {
            report.gaps.push(gap);
        }
    }
    report
}

pub(crate) fn parse_machine_summary(markdown: &str) -> Option<YamlValue> {
    let section = machine_summary_section(markdown)?;
    static FENCE: OnceLock<Regex> = OnceLock::new();
    let regex = FENCE.get_or_init(|| {
        Regex::new(r"(?is)^##\s*Machine Summary\s*\n+```(?:yaml|yml|json)?\s*\n([\s\S]*?)\n```")
            .expect("valid Machine Summary fence regex")
    });
    let raw = regex.captures(section)?.get(1)?.as_str().trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = serde_yaml_ng::from_str::<YamlValue>(raw).ok()?;
    if !matches!(parsed, YamlValue::Mapping(_)) {
        return None;
    }
    Some(parsed)
}

fn machine_summary_section(markdown: &str) -> Option<&str> {
    static SUMMARY: OnceLock<Regex> = OnceLock::new();
    static JOB_DESCRIPTION: OnceLock<Regex> = OnceLock::new();
    static FENCE: OnceLock<Regex> = OnceLock::new();
    let summary = SUMMARY.get_or_init(|| {
        Regex::new(r"(?i)^##[ \t]*Machine Summary[ \t]*\r?$").expect("valid summary heading")
    });
    let jd = JOB_DESCRIPTION
        .get_or_init(|| Regex::new(r"(?i)^##[ \t]+Job Description\b").expect("valid JD heading"));
    let fence_marker =
        FENCE.get_or_init(|| Regex::new(r"^ {0,3}(`{3,}|~{3,})(.*)$").expect("valid fence marker"));
    let mut offset = 0;
    let mut fence: Option<(char, usize)> = None;
    let mut after_archive = false;
    let mut last: Option<(usize, bool)> = None;
    for line in markdown.split_inclusive('\n') {
        let line_text = line.strip_suffix('\n').unwrap_or(line);
        let line_text = line_text.strip_suffix('\r').unwrap_or(line_text);
        let marker = fence_marker.captures(line_text);
        if after_archive && summary.is_match(line_text) {
            last = Some((offset, fence.is_some()));
        }
        if let Some((char, length)) = fence {
            if let Some(marker) = marker {
                let mark = marker
                    .get(1)
                    .map(|value| value.as_str())
                    .unwrap_or_default();
                let trailing = marker
                    .get(2)
                    .map(|value| value.as_str())
                    .unwrap_or_default();
                if mark.starts_with(char) && mark.len() >= length && trailing.trim().is_empty() {
                    fence = None;
                }
            }
        } else if let Some(marker) = marker {
            let mark = marker
                .get(1)
                .map(|value| value.as_str())
                .unwrap_or_default();
            fence = mark.chars().next().map(|char| (char, mark.len()));
        } else if !after_archive && summary.is_match(line_text) {
            return Some(&markdown[offset..]);
        } else if jd.is_match(line_text) {
            after_archive = true;
        }
        offset += line.len();
    }
    match last {
        Some((offset, false)) => Some(&markdown[offset..]),
        _ => None,
    }
}

fn yaml_scalar(value: Option<&YamlValue>) -> Option<String> {
    match value? {
        YamlValue::String(value) => {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        }
        YamlValue::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn yaml_number(value: Option<&YamlValue>) -> Option<f64> {
    match value? {
        YamlValue::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn yaml_list(value: Option<&YamlValue>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let values = match value {
        YamlValue::Sequence(values) => values.clone(),
        YamlValue::String(value) if !value.is_empty() => vec![YamlValue::String(value.clone())],
        YamlValue::Number(_) | YamlValue::Bool(_) => vec![value.clone()],
        _ => Vec::new(),
    };
    values
        .into_iter()
        .filter_map(|value| {
            let value = match value {
                YamlValue::String(value) => value,
                YamlValue::Number(value) => value.to_string(),
                YamlValue::Bool(value) => value.to_string(),
                YamlValue::Sequence(values) => values
                    .into_iter()
                    .map(yaml_js_string)
                    .collect::<Vec<_>>()
                    .join(","),
                YamlValue::Mapping(_) => "[object Object]".to_owned(),
                _ => String::new(),
            };
            let value = value.trim().to_owned();
            (!value.is_empty()).then_some(value)
        })
        .collect()
}

fn yaml_js_string(value: YamlValue) -> String {
    match value {
        YamlValue::String(value) => value,
        YamlValue::Number(value) => value.to_string(),
        YamlValue::Bool(value) => value.to_string(),
        YamlValue::Null => "".to_owned(),
        YamlValue::Mapping(_) => "[object Object]".to_owned(),
        YamlValue::Sequence(values) => values
            .into_iter()
            .map(yaml_js_string)
            .collect::<Vec<_>>()
            .join(","),
        _ => String::new(),
    }
}

fn report_header_fields(content: &str) -> (Option<String>, Option<String>) {
    static URL: OnceLock<Regex> = OnceLock::new();
    static ARCHETYPE: OnceLock<Regex> = OnceLock::new();
    let url_regex = URL.get_or_init(|| {
        Regex::new(r"(?im)^URL[ \t\x{00a0}]*:[ \t\x{00a0}]*(https?://\S+)")
            .expect("valid report URL regex")
    });
    let archetype_regex = ARCHETYPE.get_or_init(|| {
        Regex::new(r"(?im)^(?:Arquétipo|Arquetipo|Archétype|Archetype|Archetipo|Archetyp|Arketipe|Arketype|Arketip|Архетип)[ \t\x{00a0}]*:[ \t\x{00a0}]*(.+?)$")
            .expect("valid report archetype regex")
    });
    let url = url_regex
        .captures(content)
        .and_then(|capture| capture.get(1))
        .map(|value| {
            value
                .as_str()
                .trim()
                .trim_end_matches([')', '>', ']', '.', ','])
                .to_owned()
        });
    let archetype = archetype_regex
        .captures(content)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str().trim().to_owned())
        .filter(|value| !value.is_empty());
    (url, archetype)
}

fn report_table_fields(content: &str) -> HashMap<String, String> {
    static ARCHETYPE: OnceLock<Regex> = OnceLock::new();
    static SENIORITY: OnceLock<Regex> = OnceLock::new();
    static REMOTE: OnceLock<Regex> = OnceLock::new();
    static TEAM: OnceLock<Regex> = OnceLock::new();
    static COMP: OnceLock<Regex> = OnceLock::new();
    static DOMAIN: OnceLock<Regex> = OnceLock::new();
    let patterns = [
        (
            "archetype",
            ARCHETYPE.get_or_init(|| {
                Regex::new(r"(?i)^\s*(?:Detected\s+)?(?:Archetype|Arquetipo)\s*$")
                    .expect("valid archetype label")
            }),
        ),
        (
            "seniority",
            SENIORITY.get_or_init(|| {
                Regex::new(r"(?i)^\s*(?:Seniority|Nivel|Level|资深程度|資深程度)\s*$")
                    .expect("valid seniority label")
            }),
        ),
        (
            "remote",
            REMOTE.get_or_init(|| {
                Regex::new(r"(?i)^\s*(?:Remote|Remoto|Location|工作模式)\s*$")
                    .expect("valid remote label")
            }),
        ),
        (
            "team_size",
            TEAM.get_or_init(|| {
                Regex::new(r"(?i)^\s*(?:Team|Team size|Equipo|团队规模|團隊規模)\s*$")
                    .expect("valid team-size label")
            }),
        ),
        (
            "comp",
            COMP.get_or_init(|| {
                Regex::new(r"(?i)^\s*(?:Comp|Salary|Salario|Listed salary)\s*$")
                    .expect("valid compensation label")
            }),
        ),
        (
            "domain",
            DOMAIN.get_or_init(|| {
                Regex::new(r"(?i)^\s*(?:Domain|Dominio|Industry|(?:技术)?领域|(?:技術)?領域)\s*$")
                    .expect("valid domain label")
            }),
        ),
    ];
    let mut fields = HashMap::new();
    for line in content.lines() {
        let Some((label, value)) = table_cells(line) else {
            continue;
        };
        for (key, regex) in &patterns {
            if regex.is_match(label) {
                fields
                    .entry((*key).to_owned())
                    .or_insert_with(|| value.to_owned());
                break;
            }
        }
    }
    fields
}

fn table_cells(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if !line.starts_with('|') {
        return None;
    }
    let mut cells = line.split('|');
    let _ = cells.next();
    let first = cells.next()?.trim();
    let second = cells.next()?.trim();
    (!first.is_empty()).then_some((first, second))
}

fn report_score(content: &str, dimension: &str) -> Option<f64> {
    static SCORE: OnceLock<Regex> = OnceLock::new();
    let regex =
        SCORE.get_or_init(|| Regex::new(r"^\s*([\d.]+)/5\s*$").expect("valid report score regex"));
    for line in content.lines() {
        let Some((label, value)) = table_cells(line) else {
            continue;
        };
        let matches = match dimension {
            "cv" => {
                label.eq_ignore_ascii_case("CV Match") || label.eq_ignore_ascii_case("Match con CV")
            }
            "north" => label.eq_ignore_ascii_case("North Star"),
            "comp" => label.eq_ignore_ascii_case("Comp"),
            "cultural" => {
                label.eq_ignore_ascii_case("Cultural signals")
                    || label.eq_ignore_ascii_case("Cultural")
            }
            "global" => label.eq_ignore_ascii_case("Global"),
            _ => false,
        };
        if matches {
            return regex
                .captures(value)
                .and_then(|capture| capture.get(1))
                .and_then(|value| value.as_str().parse::<f64>().ok());
        }
    }
    None
}

fn report_table_gaps(content: &str) -> Vec<ReportGap> {
    static TABLE: OnceLock<Regex> = OnceLock::new();
    let regex = TABLE.get_or_init(|| {
        Regex::new(
            r"(?is)\|\s*Gap\s*\|\s*Severity\s*\|.*?\n\|[-|\s]+\n([\s\S]*?)(?:\n\n|\n##|\n\*\*|$)",
        )
        .expect("valid gap table regex")
    });
    let Some(rows) = regex.captures(content).and_then(|capture| capture.get(1)) else {
        return Vec::new();
    };
    rows.as_str()
        .lines()
        .filter(|line| line.starts_with('|'))
        .filter_map(|line| {
            let columns = line
                .split('|')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>();
            (columns.len() >= 2).then(|| ReportGap {
                description: columns[0].to_owned(),
                severity: columns[1].to_lowercase(),
            })
        })
        .collect()
}

fn classify_remote(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.is_empty() {
        return "unknown".to_owned();
    }
    static GEO: OnceLock<Regex> = OnceLock::new();
    static ONSITE: OnceLock<Regex> = OnceLock::new();
    static GLOBAL: OnceLock<Regex> = OnceLock::new();
    static REGIONAL: OnceLock<Regex> = OnceLock::new();
    static ARGENTINA: OnceLock<Regex> = OnceLock::new();
    static ZONE: OnceLock<Regex> = OnceLock::new();
    let geo = GEO.get_or_init(|| {
        Regex::new(r"\b(us[- ]?only|canada[- ]?only|residents only|usa only|us residents|canada residents)\b")
            .expect("valid geo remote regex")
    });
    let onsite = ONSITE.get_or_init(|| {
        Regex::new(r"\b(hybrid|on-?site|office|columbus|cape town|relocat)\b")
            .expect("valid onsite remote regex")
    });
    let global = GLOBAL.get_or_init(|| {
        Regex::new(r"(?i)(^|[^A-Za-z0-9_])(?:global|anywhere|worldwide|no restrict|70\+|work from anywhere)([^A-Za-z0-9_]|$)")
            .expect("valid global remote regex")
    });
    let regional = REGIONAL.get_or_init(|| {
        Regex::new(r"\b(remote|latam|americas|brazil|fully remote)\b")
            .expect("valid regional remote regex")
    });
    let argentina = ARGENTINA.get_or_init(|| {
        Regex::new(r"\bargentina\s+remote\s+only\b").expect("valid Argentina remote regex")
    });
    let zone =
        ZONE.get_or_init(|| Regex::new(r"不限地[点點區区]").expect("valid global zone regex"));
    if geo.is_match(&lower) || argentina.is_match(&lower) {
        return "geo-restricted".to_owned();
    }
    static UNSUPPORTED_REMOTE: OnceLock<Regex> = OnceLock::new();
    let unsupported_remote = UNSUPPORTED_REMOTE.get_or_init(|| {
        Regex::new(r"不支持(?:纯|純)?(?:远程|遠端|遠程)").expect("valid unsupported remote regex")
    });
    if onsite.is_match(&lower) || chinese_onsite(&lower) || unsupported_remote.is_match(&lower) {
        return "hybrid/onsite".to_owned();
    }
    if global.is_match(&lower)
        || lower.contains("全球远程")
        || lower.contains("全球遠端")
        || lower.contains("全球遠程")
        || zone.is_match(&lower)
    {
        return "global remote".to_owned();
    }
    if regional.is_match(&lower)
        || lower.contains("远程")
        || lower.contains("遠端")
        || lower.contains("居家办公")
        || lower.contains("居家辦公")
    {
        return "regional remote".to_owned();
    }
    "unknown".to_owned()
}

fn chinese_onsite(value: &str) -> bool {
    for word in [
        "混合",
        "现场",
        "現場",
        "到岗",
        "到崗",
        "坐班",
        "进办公室",
        "進辦公室",
    ] {
        for (index, _) in value.match_indices(word) {
            let before = &value[..index];
            if ["无需", "無需", "不需", "不須", "不必", "不用"]
                .iter()
                .any(|negative| before.ends_with(negative))
            {
                continue;
            }
            return true;
        }
    }
    false
}

fn classify_company_size(team_size: &str) -> String {
    static NUMBERS: OnceLock<Regex> = OnceLock::new();
    static SMALL: OnceLock<Regex> = OnceLock::new();
    static LARGE: OnceLock<Regex> = OnceLock::new();
    let lower = team_size.to_lowercase();
    if lower.is_empty() {
        return "unknown".to_owned();
    }
    let numbers = NUMBERS.get_or_init(|| Regex::new(r"\d[\d,]*").expect("valid size regex"));
    let largest = numbers
        .find_iter(&lower)
        .filter_map(|matched| matched.as_str().replace(',', "").parse::<u64>().ok())
        .max();
    if let Some(largest) = largest {
        if largest <= 50 {
            return "startup".to_owned();
        }
        if largest <= 500 {
            return "scaleup".to_owned();
        }
        return "enterprise".to_owned();
    }
    if SMALL
        .get_or_init(|| {
            Regex::new(r"\b(small|elite|tiny|founding)\b").expect("valid small company regex")
        })
        .is_match(&lower)
    {
        return "startup".to_owned();
    }
    if LARGE
        .get_or_init(|| {
            Regex::new(r"\b(large|enterprise|global)\b").expect("valid large company regex")
        })
        .is_match(&lower)
    {
        return "enterprise".to_owned();
    }
    "unknown".to_owned()
}

fn known_ats_vendor(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let suffix = |name: &str| host == name || host.ends_with(&format!(".{name}"));
    let vendor = if suffix("greenhouse.io") {
        "greenhouse"
    } else if suffix("lever.co") {
        "lever"
    } else if suffix("ashbyhq.com") {
        "ashby"
    } else if suffix("myworkdayjobs.com") || suffix("myworkdaysite.com") {
        "workday"
    } else if suffix("icims.com") {
        "icims"
    } else {
        return None;
    };
    Some(vendor.to_owned())
}

fn blocker_type(gap: &ReportGap) -> Option<&'static str> {
    let raw = &gap.description;
    let lower = raw.to_lowercase();
    let severity = gap.severity.to_lowercase();
    if severity.contains("nice") || severity.contains("soft") {
        return None;
    }
    static GEO: OnceLock<Regex> = OnceLock::new();
    static SENIORITY: OnceLock<Regex> = OnceLock::new();
    static ONSITE: OnceLock<Regex> = OnceLock::new();
    static SHORT_TECH: OnceLock<Regex> = OnceLock::new();
    let geo = GEO.get_or_init(|| {
        Regex::new(r"\b(residency|us[- ]only|canada|location|visa|geo|country|region)\b")
            .expect("valid blocker geo regex")
    });
    let seniority = SENIORITY.get_or_init(|| {
        Regex::new(r"\b(senior|staff|lead|principal|director|manager|head)\b")
            .expect("valid blocker seniority regex")
    });
    let onsite = ONSITE.get_or_init(|| {
        Regex::new(r"\b(hybrid|on-?site|office|relocat)\b").expect("valid blocker onsite regex")
    });
    let short_tech =
        SHORT_TECH.get_or_init(|| Regex::new(r"\b(node|vue)\b").expect("valid short tech regex"));
    if geo.is_match(&lower) {
        return Some("geo-restriction");
    }
    if !extract_tech_mentions(raw).is_empty() || short_tech.is_match(&lower) {
        return Some("stack-mismatch");
    }
    if seniority.is_match(&lower) {
        return Some("seniority-mismatch");
    }
    if onsite.is_match(&lower) {
        return Some("onsite-requirement");
    }
    if [
        "签证",
        "簽證",
        "工作许可",
        "工作許可",
        "地点",
        "地點",
        "地域",
        "国家",
        "國家",
        "迁居",
        "遷居",
        "搬迁",
        "搬遷",
    ]
    .iter()
    .any(|word| lower.contains(word))
    {
        return Some("geo-restriction");
    }
    if ["年限", "资深", "資深", "职级", "職級", "级别", "級別"]
        .iter()
        .any(|word| lower.contains(word))
    {
        return Some("seniority-mismatch");
    }
    static UNSUPPORTED_REMOTE: OnceLock<Regex> = OnceLock::new();
    let unsupported_remote = UNSUPPORTED_REMOTE.get_or_init(|| {
        Regex::new(r"不支持(?:纯|純)?(?:远程|遠端|遠程)").expect("valid unsupported remote regex")
    });
    if ["混合", "到岗", "到崗", "坐班", "现场", "現場"]
        .iter()
        .any(|word| lower.contains(word))
        || unsupported_remote.is_match(&lower)
    {
        return Some("onsite-requirement");
    }
    Some("other")
}

fn extract_tech_mentions(text: &str) -> Vec<String> {
    static TECH: OnceLock<Regex> = OnceLock::new();
    static AMBIGUOUS_CONTEXT: OnceLock<HashMap<&'static str, Regex>> = OnceLock::new();
    static STACK_LEAD_IN: OnceLock<Regex> = OnceLock::new();
    static LIST_AFTER: OnceLock<Regex> = OnceLock::new();
    static LIST_BEFORE: OnceLock<Regex> = OnceLock::new();
    static SWIFT_PROSE: OnceLock<Regex> = OnceLock::new();
    static SWIFT_OF_CONTEXT: OnceLock<Regex> = OnceLock::new();
    static SWIFT_CONTEXT_PROSE: OnceLock<Regex> = OnceLock::new();
    static RUBY_PROSE: OnceLock<Regex> = OnceLock::new();
    static RUBY_RED_BLACK: OnceLock<Regex> = OnceLock::new();
    static GO_PROSE_NEXT: OnceLock<Regex> = OnceLock::new();
    static GO_TO: OnceLock<Regex> = OnceLock::new();
    static GO_USE_PREFIX: OnceLock<Regex> = OnceLock::new();
    static RUBY_RAILS: OnceLock<Regex> = OnceLock::new();
    static GO_TO_MARKET: OnceLock<Regex> = OnceLock::new();
    static GO_TO_BUILD: OnceLock<Regex> = OnceLock::new();
    let tech = TECH.get_or_init(|| {
        Regex::new(r"(?i)JavaScript|TypeScript|Python|Ruby|Java|Golang|Rust|Node\.?js|React Native|ReactJS|React\.js|React|Angular|Vue\.?js|Next\.?js|NextJS|Django|Flask|FastAPI|Rails|PHP|Laravel|Symfony|Kotlin|Swift|C\+\+|C#|C Sharp|\.NET|dotnet|MongoDB|Mongo|MySQL|PostgreSQL|Postgres|Elasticsearch|Redis|Snowflake|BigQuery|Databricks|Airflow|dbt|gRPC|GraphQL|REST|AWS|GCP|Azure|Docker|Kubernetes|k8s|Terraform|CI/CD|CICD|PyTorch|TensorFlow|Supabase|Inngest")
            .expect("valid technology vocabulary")
    });
    let ambiguous_context = AMBIGUOUS_CONTEXT.get_or_init(|| {
        HashMap::from([
            ("rest", Regex::new(r"(?i)^\s+(?:apis?|services?|endpoints?|architecture|backends?|clients?|framework|interfaces?)\b").unwrap()),
            ("rails", Regex::new(r"(?i)^\s+(?:framework|developers?|development|engineers?|engineering|apps?|applications?|code|api|backends?|web|projects?|experience|\d+)\b").unwrap()),
            ("ruby", Regex::new(r"(?i)^\s+(?:on\s+rails\b|developers?|development|engineers?|engineering|programming|gems?|code|backends?|experience)").unwrap()),
            ("java", Regex::new(r"(?i)^\s+(?:developers?|development|engineers?|engineering|programming|code|backends?|spring(?:boot)?|jdk|jvm|ee|se|experience|\d+)\b").unwrap()),
            ("swift", Regex::new(r"(?i)^\s+(?:programming|ios|language|codebase|swiftui|development|developers?|engineers?|engineering|apps?|code)\b").unwrap()),
        ])
    });
    let stack_lead = STACK_LEAD_IN.get_or_init(|| {
        Regex::new(r"(?i)(?:\b(?:lack\s+of|knowledge\s+of|experience\s+(?:with|in)|proficien(?:t|cy)\s+(?:in|with)|skills?\s+(?:in|with)|expertise\s+(?:in|with)|familiar(?:ity)?\s+with|background\s+in|strong|missing|without))\s+(?:(?:and|or)\s+)?$")
            .expect("valid stack lead-in")
    });
    let list_after = LIST_AFTER.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:,|/|&|\+|\band\b|\bor\b)\s*(?:(?:and|or)\s+)?(JavaScript|TypeScript|Python|Ruby|Java|Golang|Rust|Node\.?js|React Native|ReactJS|React\.js|React|Angular|Vue\.?js|Next\.?js|NextJS|Django|Flask|FastAPI|Rails|PHP|Laravel|Symfony|Kotlin|Swift|C\+\+|C#|C Sharp|\.NET|dotnet|MongoDB|Mongo|MySQL|PostgreSQL|Postgres|Elasticsearch|Redis|Snowflake|BigQuery|Databricks|Airflow|dbt|gRPC|GraphQL|REST|AWS|GCP|Azure|Docker|Kubernetes|k8s|Terraform|CI/CD|CICD|PyTorch|TensorFlow|Supabase|Inngest|spring(?:\s*boot)?)")
            .expect("valid list-after regex")
    });
    let list_before = LIST_BEFORE.get_or_init(|| {
        Regex::new(r"(?i)(JavaScript|TypeScript|Python|Ruby|Java|Golang|Rust|Node\.?js|React Native|ReactJS|React\.js|React|Angular|Vue\.?js|Next\.?js|NextJS|Django|Flask|FastAPI|Rails|PHP|Laravel|Symfony|Kotlin|Swift|C\+\+|C#|C Sharp|\.NET|dotnet|MongoDB|Mongo|MySQL|PostgreSQL|Postgres|Elasticsearch|Redis|Snowflake|BigQuery|Databricks|Airflow|dbt|gRPC|GraphQL|REST|AWS|GCP|Azure|Docker|Kubernetes|k8s|Terraform|CI/CD|CICD|PyTorch|TensorFlow|Supabase|Inngest)\s*(?:,|/|&|\+|\band\b|\bor\b)\s*(?:(?:and|or)\s+)?$")
            .expect("valid list-before regex")
    });
    let swift_prose = SWIFT_PROSE.get_or_init(|| {
        Regex::new(r"(?i)^\s+(?:turnaround|response|reply|delivery|action|decision|resolution|execution|onboarding|hiring|feedback|progress|growth|learner|learners|mover|movers|pace|paced|moving)\b")
            .expect("valid swift prose regex")
    });
    let swift_of_context = SWIFT_OF_CONTEXT.get_or_init(|| {
        Regex::new(r"(?i)^\s+(?:development|developers?|engineers?|engineering|apps?|code)\b\s+of\s+([A-Za-z][A-Za-z0-9]*)")
            .expect("valid swift of-context regex")
    });
    let swift_context_prose = SWIFT_CONTEXT_PROSE.get_or_init(|| {
        Regex::new(r"(?i)^\s+(?:development|developers?|engineers?|engineering|apps?|code)\b\s+(?:cycles?|turnaround|delivery|iterations?|reviews?|sprints?|loops?|pace|releases?|response|feedback|process|strateg(?:y|ies)|plans?)\b")
            .expect("valid swift context prose regex")
    });
    let ruby_prose =
        RUBY_PROSE.get_or_init(|| Regex::new(r"(?i)^\s+red\b").expect("valid ruby prose regex"));
    let ruby_red_black = RUBY_RED_BLACK.get_or_init(|| {
        Regex::new(r"(?i)^\s+red-black(?:-tree)?\b").expect("valid ruby red-black regex")
    });
    let go_prose_next = GO_PROSE_NEXT.get_or_init(|| {
        Regex::new(r"(?i)^\s+(?:live|ahead|beyond|deeper|back|forward|through|on-?site)\b")
            .expect("valid Go prose regex")
    });
    let go_to = GO_TO.get_or_init(|| Regex::new(r"(?i)^\s+to\b").expect("valid Go to regex"));
    let go_to_market = GO_TO_MARKET
        .get_or_init(|| Regex::new(r"(?i)^\s+to\s+market\b").expect("valid Go-to-market regex"));
    let go_to_build = GO_TO_BUILD
        .get_or_init(|| Regex::new(r"(?i)^\s+to\s+build\b").expect("valid Go-to-build regex"));
    let go_use = GO_USE_PREFIX.get_or_init(|| {
        Regex::new(r"(?i)(?:\b(?:using|in|with|of|writing|write|knowing|know|proficient\s+in|experience\s+in|experience\s+with))\s+$")
            .expect("valid Go use context regex")
    });
    let ruby_rails = RUBY_RAILS.get_or_init(|| {
        Regex::new(r"(?i)\bruby\s+on\s+(rails)").expect("valid ruby-on-rails regex")
    });

    let mut hits: Vec<(usize, String)> = Vec::new();
    for matched in tech.find_iter(text) {
        let word = matched.as_str();
        if !is_word_boundary(text, matched.start(), matched.end()) {
            continue;
        }
        let lower = word.to_lowercase();
        let ambiguous = matches!(lower.as_str(), "rest" | "swift" | "rails" | "ruby" | "java");
        if ambiguous {
            let exact = match lower.as_str() {
                "rest" => "REST",
                "swift" => "Swift",
                "rails" => "Rails",
                "ruby" => "Ruby",
                _ => "Java",
            };
            let shouted =
                matches!(lower.as_str(), "java" | "ruby" | "rails") && word == word.to_uppercase();
            let tail = &text[matched.end()..];
            let context = ambiguous_context
                .get(lower.as_str())
                .is_some_and(|regex| regex.is_match(tail));
            let list_context = in_stack_list(
                text,
                matched.start(),
                matched.end(),
                stack_lead,
                list_after,
                list_before,
            );
            if word != exact
                && !shouted
                && !context
                && !(matches!(lower.as_str(), "java" | "ruby" | "rails") && list_context)
            {
                continue;
            }
            if lower == "swift"
                && (swift_prose.is_match(tail)
                    || swift_context_prose.is_match(tail)
                    || swift_of_context
                        .captures(tail)
                        .and_then(|captures| captures.get(1))
                        .is_some_and(|word| {
                            !matches!(
                                word.as_str().to_ascii_lowercase().as_str(),
                                "ios"
                                    | "ipados"
                                    | "macos"
                                    | "watchos"
                                    | "swiftui"
                                    | "mobile"
                                    | "app"
                                    | "apps"
                                    | "application"
                                    | "applications"
                                    | "software"
                                    | "iphone"
                            )
                        }))
            {
                continue;
            }
            if lower == "ruby" && ruby_prose.is_match(tail) && !ruby_red_black.is_match(tail) {
                continue;
            }
        }
        let canonical = match lower.as_str() {
            "nodejs" | "node.js" => "Node.js",
            "vuejs" | "vue.js" => "Vue.js",
            "nextjs" | "next.js" => "Next.js",
            "reactjs" | "react.js" => "React",
            "golang" => "Go",
            "k8s" => "Kubernetes",
            "postgres" => "PostgreSQL",
            "mongo" => "MongoDB",
            "c sharp" => "C#",
            "dotnet" => ".NET",
            "cicd" | "ci cd" => "CI/CD",
            _ => match lower.as_str() {
                "javascript" => "JavaScript",
                "typescript" => "TypeScript",
                "python" => "Python",
                "ruby" => "Ruby",
                "java" => "Java",
                "rust" => "Rust",
                "react native" => "React Native",
                "react" => "React",
                "angular" => "Angular",
                "django" => "Django",
                "flask" => "Flask",
                "fastapi" => "FastAPI",
                "rails" => "Rails",
                "php" => "PHP",
                "laravel" => "Laravel",
                "symfony" => "Symfony",
                "kotlin" => "Kotlin",
                "swift" => "Swift",
                "c++" => "C++",
                "c#" => "C#",
                ".net" => ".NET",
                "mongodb" => "MongoDB",
                "mysql" => "MySQL",
                "postgresql" => "PostgreSQL",
                "elasticsearch" => "Elasticsearch",
                "redis" => "Redis",
                "snowflake" => "Snowflake",
                "bigquery" => "BigQuery",
                "databricks" => "Databricks",
                "airflow" => "Airflow",
                "dbt" => "dbt",
                "grpc" => "gRPC",
                "graphql" => "GraphQL",
                "rest" => "REST",
                "aws" => "AWS",
                "gcp" => "GCP",
                "azure" => "Azure",
                "docker" => "Docker",
                "kubernetes" => "Kubernetes",
                "terraform" => "Terraform",
                "ci/cd" => "CI/CD",
                "pytorch" => "PyTorch",
                "tensorflow" => "TensorFlow",
                "supabase" => "Supabase",
                "inngest" => "Inngest",
                _ => word,
            },
        };
        hits.push((matched.start(), canonical.to_owned()));
    }

    for matched in ruby_rails.captures_iter(text) {
        if let Some(rails) = matched.get(1)
            && is_word_boundary(text, rails.start(), rails.end())
            && !hits.iter().any(|(index, _)| *index == rails.start())
        {
            hits.push((rails.start(), "Rails".to_owned()));
        }
    }

    let mut go_indexes = HashSet::new();
    for (index, _) in text.match_indices("Go") {
        let end = index + 2;
        if !is_word_boundary(text, index, end) || !go_indexes.insert(index) {
            continue;
        }
        let tail = &text[end..];
        if starts_prose_go_compound(tail) {
            continue;
        }
        let prefix = &text[..index];
        let use_context = go_use.is_match(prefix);
        let go_to_market = go_to_market.is_match(tail);
        if use_context {
            if go_prose_next.is_match(tail) && !go_to_build.is_match(tail) {
                continue;
            }
            if go_to_market {
                continue;
            }
            hits.push((index, "Go".to_owned()));
        } else if !go_prose_next.is_match(tail) && !go_to.is_match(tail) {
            hits.push((index, "Go".to_owned()));
        }
    }
    hits.sort_by_key(|(index, _)| *index);
    hits.into_iter().map(|(_, technology)| technology).collect()
}

fn is_word_boundary(text: &str, start: usize, end: usize) -> bool {
    let word = |character: char| character.is_ascii_alphanumeric() || character == '_';
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    !before.is_some_and(word) && !after.is_some_and(word)
}

fn starts_prose_go_compound(tail: &str) -> bool {
    let lower = tail.to_lowercase();
    [
        "-to-", "-getter", "-between", "-live", "-ahead", "-around", "-kart",
    ]
    .iter()
    .any(|value| lower.starts_with(value))
}

fn in_stack_list(
    text: &str,
    start: usize,
    end: usize,
    lead_in: &Regex,
    list_after: &Regex,
    list_before: &Regex,
) -> bool {
    if lead_in.is_match(&text[..start]) {
        return true;
    }
    if let Some(captures) = list_after.captures(&text[end..])
        && let Some(word) = captures.get(1)
        && is_plain_tech(word.as_str())
    {
        return true;
    }
    if let Some(captures) = list_before.captures(&text[..start])
        && let Some(word) = captures.get(1)
        && is_plain_tech(word.as_str())
    {
        return true;
    }
    false
}

fn is_plain_tech(word: &str) -> bool {
    let lower = word.to_lowercase();
    !matches!(lower.as_str(), "rest" | "swift" | "rails" | "ruby" | "java")
        || matches!(word, "REST" | "Swift" | "Rails" | "Ruby" | "Java")
        || matches!(lower.as_str(), "rails" | "ruby" | "java") && word == word.to_uppercase()
}

#[derive(Clone, Debug, Default)]
struct Counts {
    total: usize,
    positive: usize,
    awaiting: usize,
    negative: usize,
    discarded: usize,
    self_filtered: usize,
    pending: usize,
}

impl Counts {
    fn add(&mut self, outcome: &str) {
        self.total += 1;
        match outcome {
            "positive" => self.positive += 1,
            "awaiting" => self.awaiting += 1,
            "negative" => self.negative += 1,
            "discarded" => self.discarded += 1,
            "self_filtered" => self.self_filtered += 1,
            _ => self.pending += 1,
        }
    }

    fn as_json(&self) -> Value {
        let submitted = self.positive + self.negative + self.awaiting;
        let decided = self.positive + self.negative;
        json!({
            "total": self.total,
            "positive": self.positive,
            "awaiting": self.awaiting,
            "negative": self.negative,
            "discarded": self.discarded,
            "self_filtered": self.self_filtered,
            "pending": self.pending,
            "submitted": submitted,
            "decided": decided,
            "conversionRate": percentage(self.positive, submitted),
            "decidedRate": if decided == 0 { Value::Null } else { json!(percentage(self.positive, decided)) },
        })
    }
}

fn percentage(numerator: usize, denominator: usize) -> usize {
    if denominator == 0 {
        0
    } else {
        ((numerator as f64 / denominator as f64) * 100.0).round() as usize
    }
}

fn breakdown<F>(entries: &[Enriched], key_of: F, label_key: &str) -> Vec<Value>
where
    F: Fn(&Enriched) -> String,
{
    let mut groups: Vec<(String, Counts)> = Vec::new();
    for entry in entries {
        let key = key_of(entry);
        let index = groups.iter().position(|(existing, _)| existing == &key);
        let group = match index {
            Some(index) => &mut groups[index].1,
            None => {
                groups.push((key, Counts::default()));
                &mut groups.last_mut().expect("group just inserted").1
            }
        };
        group.add(entry.outcome);
    }
    groups.sort_by_key(|row| std::cmp::Reverse(row.1.total));
    groups
        .into_iter()
        .map(|(label, counts)| {
            let mut row = counts.as_json();
            row.as_object_mut()
                .expect("counts serialize to an object")
                .insert(label_key.to_owned(), json!(label));
            row
        })
        .collect()
}

fn score_statistics(values: &[f64]) -> Value {
    if values.is_empty() {
        return json!({"avg":0,"min":0,"max":0,"count":0});
    }
    let sum = values.iter().sum::<f64>();
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    json!({
        "avg": (sum / values.len() as f64 * 100.0).round() / 100.0,
        "min": min,
        "max": max,
        "count": values.len(),
    })
}

fn build_analysis(entries: &[Enriched], status_log: &str, options: AnalysisOptions) -> Value {
    let mut funnel = Map::new();
    for entry in entries {
        let count = funnel
            .get(&entry.status)
            .and_then(Value::as_u64)
            .unwrap_or_default()
            + 1;
        funnel.insert(entry.status.clone(), json!(count));
    }

    let mut scores: HashMap<&str, Vec<f64>> = OUTCOMES
        .iter()
        .map(|outcome| (*outcome, Vec::new()))
        .collect();
    for entry in entries {
        if entry.score > 0.0 {
            scores.entry(entry.outcome).or_default().push(entry.score);
        }
    }
    let score_comparison = OUTCOMES
        .iter()
        .map(|outcome| ((*outcome).to_owned(), score_statistics(&scores[outcome])))
        .collect::<Map<_, _>>();
    let archetype_breakdown = breakdown(
        entries,
        |entry| {
            entry
                .report
                .as_ref()
                .and_then(|report| report.archetype.clone())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "Unknown".to_owned())
        },
        "archetype",
    );
    let remote_policy = breakdown(entries, |entry| entry.remote_bucket.clone(), "policy");
    let company_size = breakdown(entries, |entry| entry.company_size.clone(), "size");
    let (signal_values, discard_recommendation) = build_pattern_signals(entries);
    let role_family = build_role_family_interview_rate(entries, status_log, options.min_family_n);
    let vendor_analysis = vendor_analysis(entries, options.min_vendor_n);
    let via_analysis = via_channel_analysis(entries, options.min_vendor_n);
    let score_threshold = score_threshold(&scores["positive"], &scores["negative"]);
    let recommendations = build_recommendations(RecommendationContext {
        entries,
        archetypes: &archetype_breakdown,
        remotes: &remote_policy,
        vendors: &vendor_analysis,
        via: &via_analysis,
        threshold: &score_threshold,
        signals: &signal_values,
        discard_recommendation: discard_recommendation.as_ref(),
    });

    let mut by_outcome = Map::new();
    for outcome in OUTCOMES {
        by_outcome.insert(
            outcome.to_owned(),
            json!(
                entries
                    .iter()
                    .filter(|entry| entry.outcome == outcome)
                    .count()
            ),
        );
    }
    let all_counts = Counts {
        total: entries.len(),
        positive: by_outcome["positive"].as_u64().unwrap_or_default() as usize,
        awaiting: by_outcome["awaiting"].as_u64().unwrap_or_default() as usize,
        negative: by_outcome["negative"].as_u64().unwrap_or_default() as usize,
        discarded: by_outcome["discarded"].as_u64().unwrap_or_default() as usize,
        self_filtered: by_outcome["self_filtered"].as_u64().unwrap_or_default() as usize,
        pending: by_outcome["pending"].as_u64().unwrap_or_default() as usize,
    };
    let mut dates = entries
        .iter()
        .map(|entry| entry.application.date.clone())
        .filter(|date| !date.is_empty())
        .collect::<Vec<_>>();
    dates.sort();
    let mut date_range = Map::new();
    if let Some(first) = dates.first() {
        date_range.insert("from".to_owned(), json!(first));
    }
    if let Some(last) = dates.last() {
        date_range.insert("to".to_owned(), json!(last));
    }
    let metadata = json!({
        "total": entries.len(),
        "dateRange": date_range,
        "analysisDate": Local::now().format("%Y-%m-%d").to_string(),
        "byOutcome": by_outcome,
        "outcomeRates": all_counts.as_json(),
    });

    let mut result = json!({
        "metadata": metadata,
        "funnel": Value::Object(funnel),
        "scoreComparison": Value::Object(score_comparison),
        "archetypeBreakdown": archetype_breakdown,
        "roleFamilyInterviewRate": role_family,
        "blockerAnalysis": signal_values.blocker_analysis,
        "remotePolicy": remote_policy,
        "companySizeBreakdown": company_size,
        "vendorAnalysis": vendor_analysis,
        "viaChannelAnalysis": via_analysis,
        "scoreThreshold": score_threshold,
        "techStackGaps": signal_values.tech_stack_gaps,
        "discardReasonStats": signal_values.discard_reason_stats,
        "predictedDiscardReasonStats": signal_values.predicted_stats,
        "predictedDiscardReasonOther": signal_values.predicted_other,
        "predictedDiscardReasonBase": signal_values.predicted_base,
        "discardReasonCoverage": signal_values.discard_reason_coverage,
        "discardReasonBase": signal_values.discard_reason_base,
        "blockerBase": signal_values.blocker_base,
        "recommendations": recommendations,
    });
    // Keep the variable mutable as a stable point for future additive fields.
    if !result.is_object() {
        result = Value::Null;
    }
    result
}

#[derive(Debug)]
struct PatternSignals {
    blocker_base: usize,
    blocker_analysis: Vec<Value>,
    discard_reason_base: usize,
    discard_reason_stats: Vec<Value>,
    tech_stack_gaps: Vec<Value>,
    predicted_stats: Vec<Value>,
    predicted_other: Value,
    predicted_base: usize,
    discard_reason_coverage: Value,
}

fn build_pattern_signals(entries: &[Enriched]) -> (PatternSignals, Option<Value>) {
    let blocker_base = entries
        .iter()
        .filter(|entry| {
            entry
                .report
                .as_ref()
                .is_some_and(|report| !report.gaps.is_empty())
        })
        .count();
    let mut blocker_counts: Vec<(&'static str, usize)> = Vec::new();
    let mut discard_counts: Vec<(String, usize)> = Vec::new();
    let mut tech_counts: Vec<(String, usize)> = Vec::new();
    let discard_reason_base = entries
        .iter()
        .filter(|entry| REASON_BEARING.contains(&entry.outcome))
        .count();
    for entry in entries {
        let mut blockers = Vec::new();
        let mut techs = Vec::new();
        if let Some(report) = &entry.report {
            for gap in &report.gaps {
                if let Some(blocker) = blocker_type(gap)
                    && !blockers.contains(&blocker)
                {
                    blockers.push(blocker);
                }
                if REASON_BEARING.contains(&entry.outcome) {
                    for technology in extract_tech_mentions(&gap.description) {
                        if !techs.contains(&technology) {
                            techs.push(technology);
                        }
                    }
                }
            }
        }
        for blocker in blockers {
            increment_static(&mut blocker_counts, blocker);
        }
        for technology in techs {
            increment_string(&mut tech_counts, technology);
        }
        for reason in recorded_reasons(entry) {
            increment_string(&mut discard_counts, reason);
        }
    }
    blocker_counts.sort_by_key(|row| std::cmp::Reverse(row.1));
    discard_counts.sort_by_key(|row| std::cmp::Reverse(row.1));
    tech_counts.sort_by_key(|row| std::cmp::Reverse(row.1));
    let blocker_analysis = blocker_counts
        .into_iter()
        .map(|(blocker, frequency)| {
            json!({
                "blocker": blocker,
                "frequency": frequency,
                "percentage": percentage(frequency, blocker_base),
            })
        })
        .collect::<Vec<_>>();
    let discard_reason_stats = discard_counts
        .into_iter()
        .map(|(reason, frequency)| {
            json!({
                "reason": reason,
                "frequency": frequency,
                "percentage": percentage(frequency, discard_reason_base),
            })
        })
        .collect::<Vec<_>>();
    let tech_stack_gaps = tech_counts
        .into_iter()
        .take(15)
        .map(|(skill, frequency)| json!({"skill":skill,"frequency":frequency}))
        .collect::<Vec<_>>();
    let discard_recommendation = discard_reason_stats.first().and_then(|top| {
        let frequency = top["frequency"].as_u64()? as usize;
        if frequency < 3.max((discard_reason_base as f64 * 0.15).ceil() as usize) {
            return None;
        }
        let reason = top["reason"].as_str()?;
        let share = top["percentage"].as_u64().unwrap_or_default();
        Some(json!({
            "action": format!("Add \"{reason}\" filter to modes/_custom.md to avoid wasting evaluation effort"),
            "reasoning": format!("\"{reason}\" is the most frequent discard reason ({frequency}x, {share}% of {discard_reason_base} eligible entries with self-filtered or negative outcomes)."),
            "impact": "high",
        }))
    });
    let (predicted_stats, predicted_other, predicted_base, coverage) =
        predicted_discard_signals(entries);
    (
        PatternSignals {
            blocker_base,
            blocker_analysis,
            discard_reason_base,
            discard_reason_stats,
            tech_stack_gaps,
            predicted_stats,
            predicted_other,
            predicted_base,
            discard_reason_coverage: coverage,
        },
        discard_recommendation,
    )
}

fn increment_static(values: &mut Vec<(&'static str, usize)>, value: &'static str) {
    if let Some((_, count)) = values.iter_mut().find(|(key, _)| *key == value) {
        *count += 1;
    } else {
        values.push((value, 1));
    }
}

fn increment_string(values: &mut Vec<(String, usize)>, value: String) {
    if let Some((_, count)) = values.iter_mut().find(|(key, _)| *key == value) {
        *count += 1;
    } else {
        values.push((value, 1));
    }
}

fn recorded_reasons(entry: &Enriched) -> Vec<String> {
    if !REASON_BEARING.contains(&entry.outcome) {
        return Vec::new();
    }
    static REASONS: OnceLock<Regex> = OnceLock::new();
    let regex = REASONS.get_or_init(|| {
        Regex::new(r"(?i)(?:DISCARD|SKIP):\s*([^,;\n]+)").expect("valid recorded reason regex")
    });
    let mut reasons = Vec::new();
    for capture in regex.captures_iter(&entry.application.notes) {
        if let Some(reason) = capture.get(1) {
            let reason = reason.as_str().trim().to_lowercase();
            if !reason.is_empty() && !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
    }
    reasons
}

fn predicted_discard_signals(entries: &[Enriched]) -> (Vec<Value>, Value, usize, Value) {
    let vocabulary = discard_vocabulary();
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut other_counts: Vec<(String, usize)> = Vec::new();
    let mut entries_with_other = 0;
    let mut coverage = json!({
        "entriesWithReports": 0,
        "entriesWithPredictionData": 0,
        "entriesWithPredictions": 0,
        "entriesWithRecordedReasons": 0,
        "entriesWithBothSources": 0,
    });
    for entry in entries {
        let has_recorded = !recorded_reasons(entry).is_empty();
        if has_recorded {
            coverage["entriesWithRecordedReasons"] = json!(
                coverage["entriesWithRecordedReasons"]
                    .as_u64()
                    .unwrap_or_default()
                    + 1
            );
        }
        let Some(report) = &entry.report else {
            continue;
        };
        coverage["entriesWithReports"] =
            json!(coverage["entriesWithReports"].as_u64().unwrap_or_default() + 1);
        let Some(machine) = &report.machine_summary else {
            continue;
        };
        let Some(raw_reasons) = machine.get("discard_reasons") else {
            continue;
        };
        let valid_type = matches!(raw_reasons, YamlValue::String(_))
            || matches!(raw_reasons, YamlValue::Sequence(values) if values.iter().all(|value| matches!(value, YamlValue::String(_))));
        if !valid_type {
            continue;
        }
        coverage["entriesWithPredictionData"] = json!(
            coverage["entriesWithPredictionData"]
                .as_u64()
                .unwrap_or_default()
                + 1
        );
        if has_recorded {
            coverage["entriesWithBothSources"] = json!(
                coverage["entriesWithBothSources"]
                    .as_u64()
                    .unwrap_or_default()
                    + 1
            );
        }
        let mut reasons = Vec::new();
        for reason in &report.discard_reasons {
            let reason = reason.trim().to_lowercase();
            if !reason.is_empty() && !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        if !reasons.is_empty() {
            coverage["entriesWithPredictions"] = json!(
                coverage["entriesWithPredictions"]
                    .as_u64()
                    .unwrap_or_default()
                    + 1
            );
        }
        let mut canonical = Vec::new();
        let mut other = Vec::new();
        for reason in reasons {
            if let Some(key) = canonical_discard_reason(&reason, &vocabulary) {
                if !canonical.contains(&key) {
                    canonical.push(key);
                }
            } else if !other.contains(&reason) {
                other.push(reason);
            }
        }
        for reason in canonical {
            increment_string(&mut counts, reason);
        }
        if !other.is_empty() {
            entries_with_other += 1;
        }
        for reason in other {
            increment_string(&mut other_counts, reason);
        }
    }
    let base = coverage["entriesWithPredictionData"]
        .as_u64()
        .unwrap_or_default() as usize;
    counts.sort_by_key(|row| std::cmp::Reverse(row.1));
    other_counts.sort_by_key(|row| std::cmp::Reverse(row.1));
    let stats = counts
        .into_iter()
        .map(|(reason, frequency)| {
            json!({
                "reason": reason,
                "frequency": frequency,
                "percentage": percentage(frequency, base),
            })
        })
        .collect();
    let other_reasons = other_counts
        .into_iter()
        .map(|(reason, frequency)| json!({"reason":reason,"frequency":frequency}))
        .collect::<Vec<_>>();
    let other_value = json!({
        "vocabularyLoaded": !vocabulary.is_empty(),
        "entries": entries_with_other,
        "percentage": percentage(entries_with_other, base),
        "reasons": other_reasons,
    });
    (stats, other_value, base, coverage)
}

fn discard_vocabulary() -> HashSet<String> {
    let document: YamlValue =
        serde_yaml_ng::from_str(DISCARD_REASONS_YAML).unwrap_or(YamlValue::Null);
    document
        .get("reasons")
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(|reason| reason.get("id").and_then(YamlValue::as_str))
        .map(str::to_owned)
        .collect()
}

fn canonical_discard_reason(label: &str, vocabulary: &HashSet<String>) -> Option<String> {
    let normalize = |value: &str| {
        value
            .trim()
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("_")
            .replace('-', "_")
    };
    let key = normalize(label);
    if vocabulary.contains(&key) {
        return Some(key);
    }
    let colon = label.find([':', '：'])?;
    if colon < 1 {
        return None;
    }
    let head = normalize(&label[..colon]);
    vocabulary.contains(&head).then_some(head)
}

fn vendor_analysis(entries: &[Enriched], min_vendor_n: usize) -> Value {
    let submitted = entries
        .iter()
        .filter(|entry| SUBMITTED.contains(&entry.status.as_str()))
        .collect::<Vec<_>>();
    let overall_advanced = submitted
        .iter()
        .filter(|entry| ADVANCED.contains(&entry.status.as_str()))
        .count();
    let overall_rate = percentage(overall_advanced, submitted.len());
    let mut vendors: Vec<(String, usize, usize)> = Vec::new();
    for entry in &submitted {
        let key = entry.vendor.clone().unwrap_or_else(|| "unknown".to_owned());
        let index = vendors.iter().position(|(vendor, _, _)| vendor == &key);
        if let Some(index) = index {
            vendors[index].1 += 1;
            if ADVANCED.contains(&entry.status.as_str()) {
                vendors[index].2 += 1;
            }
        } else {
            vendors.push((
                key,
                1,
                usize::from(ADVANCED.contains(&entry.status.as_str())),
            ));
        }
    }
    let mut breakdown = vendors
        .iter()
        .filter(|(vendor, _, _)| vendor != "unknown")
        .map(|(vendor, total, advanced)| {
            json!({
                "vendor": vendor,
                "total": total,
                "advanced": advanced,
                "advanceRate": percentage(*advanced, *total),
                "sharePct": percentage(*total, submitted.len()),
                "sufficientSample": *total >= min_vendor_n,
            })
        })
        .collect::<Vec<_>>();
    breakdown.sort_by(|left, right| {
        right["total"]
            .as_u64()
            .unwrap_or_default()
            .cmp(&left["total"].as_u64().unwrap_or_default())
    });
    let unknown = vendors
        .iter()
        .find(|(vendor, _, _)| vendor == "unknown")
        .map_or(0, |(_, total, _)| *total);
    let identified = submitted.len().saturating_sub(unknown);
    json!({
        "scope": VENDOR_SCOPE,
        "minSampleForClaim": min_vendor_n,
        "submitted": submitted.len(),
        "identified": identified,
        "coveragePct": percentage(identified, submitted.len()),
        "overallAdvanceRate": overall_rate,
        "breakdown": breakdown,
        "citation": VENDOR_CITATION,
    })
}

fn via_channel_analysis(entries: &[Enriched], min_vendor_n: usize) -> Value {
    let submitted = entries
        .iter()
        .filter(|entry| SUBMITTED.contains(&entry.status.as_str()))
        .collect::<Vec<_>>();
    let direct = |value: &str| value.trim() == "—" || value.trim() == "-";
    let mut agencies: Vec<(String, usize, usize)> = Vec::new();
    let mut agency_total = 0;
    let mut direct_total = 0;
    let mut agency_advanced = 0;
    let mut direct_advanced = 0;
    for entry in &submitted {
        let value = entry.application.via.trim();
        let advanced = ADVANCED.contains(&entry.status.as_str());
        if direct(value) {
            direct_total += 1;
            if advanced {
                direct_advanced += 1;
            }
            continue;
        }
        if value.is_empty() {
            continue;
        }
        agency_total += 1;
        if advanced {
            agency_advanced += 1;
        }
        let normalized = normalize_via(value);
        let key = if normalized.is_empty() {
            value.nfkc().collect::<String>().to_lowercase()
        } else {
            normalized
        };
        if let Some((_, total, count)) = agencies.iter_mut().find(|(agency, _, _)| *agency == key) {
            *total += 1;
            if advanced {
                *count += 1;
            }
        } else {
            agencies.push((key, 1, usize::from(advanced)));
        }
    }
    let unknown = submitted.len().saturating_sub(agency_total + direct_total);
    let mut breakdown = agencies
        .iter()
        .map(|(agency, total, advanced)| {
            let first_spelling = submitted
                .iter()
                .map(|entry| entry.application.via.trim())
                .find(|value| {
                    if value.is_empty() || direct(value) {
                        return false;
                    }
                    let normalized = normalize_via(value);
                    let key = if normalized.is_empty() {
                        value.nfkc().collect::<String>().to_lowercase()
                    } else {
                        normalized
                    };
                    &key == agency
                })
                .unwrap_or(agency);
            json!({
                "agency": first_spelling,
                "total": total,
                "advanced": advanced,
                "advanceRate": percentage(*advanced, *total),
                "sufficientSample": *total >= min_vendor_n,
            })
        })
        .collect::<Vec<_>>();
    breakdown.sort_by(|left, right| {
        right["total"]
            .as_u64()
            .unwrap_or_default()
            .cmp(&left["total"].as_u64().unwrap_or_default())
    });
    json!({
        "minSampleForClaim": min_vendor_n,
        "agencySubmitted": agency_total,
        "directSubmitted": direct_total,
        "unknownVia": unknown,
        "agencyAdvanceRate": if agency_total == 0 { Value::Null } else { json!(percentage(agency_advanced, agency_total)) },
        "directAdvanceRate": if direct_total == 0 { Value::Null } else { json!(percentage(direct_advanced, direct_total)) },
        "breakdown": breakdown,
    })
}

fn normalize_via(raw: &str) -> String {
    raw.nfkc()
        .flat_map(char::to_lowercase)
        .filter(|character| character.is_alphanumeric())
        .collect()
}

fn score_threshold(positive: &[f64], negative: &[f64]) -> Value {
    let positive = positive
        .iter()
        .copied()
        .filter(|score| *score > 0.0)
        .collect::<Vec<_>>();
    let negative = negative
        .iter()
        .copied()
        .filter(|score| *score > 0.0)
        .collect::<Vec<_>>();
    let minimum = positive.iter().copied().fold(f64::INFINITY, f64::min);
    let minimum = if minimum.is_finite() { minimum } else { 0.0 };
    let rejected_below = negative.iter().filter(|score| **score < minimum).count();
    let sufficient = positive.len() >= 3;
    let recommend = sufficient && rejected_below > 0;
    let reasoning = if positive.is_empty() {
        "No positive outcome carries a score yet.".to_owned()
    } else if !sufficient {
        format!(
            "Lowest score among positive outcomes so far is {}, but only {} positive outcome(s) carry a score (3 needed before this is a threshold).",
            js_number(minimum),
            positive.len()
        )
    } else if !recommend {
        format!(
            "Lowest score among {} positive outcomes is {}, but no rejected application scored below it — nothing shows that lower scores fail.",
            positive.len(),
            js_number(minimum)
        )
    } else {
        format!(
            "None of the {} positive outcomes scored below {}, and {} rejected application(s) did.",
            positive.len(),
            js_number(minimum),
            rejected_below
        )
    };
    json!({
        "recommended": if recommend { json!((minimum * 10.0).floor() / 10.0) } else { Value::Null },
        "observedMinimum": if minimum > 0.0 { json!(minimum) } else { Value::Null },
        "sampleSize": positive.len(),
        "sufficientSample": sufficient,
        "rejectedBelow": rejected_below,
        "reasoning": reasoning,
        "positiveRange": if positive.is_empty() { "N/A".to_owned() } else { format!("{} - {}", js_number(minimum), js_number(positive.iter().copied().fold(f64::NEG_INFINITY, f64::max))) },
    })
}

fn js_number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

fn role_family(entry: &Enriched) -> String {
    if let Some(archetype) = entry
        .report
        .as_ref()
        .and_then(|report| report.archetype.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return archetype.to_owned();
    }
    let role = &entry.application.role;
    static FAMILIES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    let families = FAMILIES.get_or_init(|| {
        [
            ("HR / people operations", r"(?i)\b(hr|human resources|talent|recruit[A-Za-z0-9_]*|payroll|people (ops|operations|partner|coordinator))\b"),
            ("Learning and development", r"(?i)\b(instruction[A-Za-z0-9_]*|learning|training|curriculum|l&d|e-?learning|educator|teacher)\b"),
            ("Administrative", r"(?i)\b(administrat[A-Za-z0-9_]*|office|receptionist|secretary|executive assistant|clerk)\b"),
            ("Data and reporting", r"(?i)\b(data|analyst|analytics|reporting|bi)\b"),
            ("Software engineering", r"(?i)\b(software|engineer[A-Za-z0-9_]*|developer|devops|programmer)\b"),
        ]
        .into_iter()
        .map(|(family, pattern)| (family, Regex::new(pattern).expect("valid role family regex")))
        .collect()
    });
    for (family, pattern) in families {
        if pattern.is_match(role) {
            return (*family).to_owned();
        }
    }
    "Unclassified".to_owned()
}

fn family_key(value: &str) -> String {
    value.nfkc().collect::<String>().to_lowercase()
}

fn stage_rank(status: &str) -> u8 {
    match status.trim().to_ascii_uppercase().as_str() {
        "APPLIED" => 1,
        "RESPONDED" | "REJECTED" => 2,
        "ASSESSMENT" => 3,
        "INTERVIEW" => 4,
        "OFFER" => 5,
        "HIRED" => 6,
        _ => 0,
    }
}

#[derive(Clone, Debug)]
struct StatusObservation {
    from: String,
    to: String,
}

fn parse_status_log(content: &str) -> Vec<(u64, StatusObservation)> {
    let mut by_number: HashMap<u64, Vec<StatusObservation>> = HashMap::new();
    let mut retracted: HashMap<u64, HashSet<String>> = HashMap::new();
    for line in content.replace('\r', "").split('\n') {
        let columns = line.split('\t').map(str::trim).collect::<Vec<_>>();
        if columns.len() < 4
            || columns[0].is_empty()
            || !columns[0].bytes().all(|byte| byte.is_ascii_digit())
            || columns[1].is_empty()
            || columns[2].is_empty()
            || columns[3].is_empty()
        {
            continue;
        }
        let Ok(number) = columns[0].parse::<u64>() else {
            continue;
        };
        let observations = by_number.entry(number).or_default();
        if columns[3] == "-" {
            if let Some(dropped) = observations.pop() {
                retracted
                    .entry(number)
                    .or_default()
                    .insert(dropped.to.to_uppercase());
            }
            continue;
        }
        let stale = retracted.remove(&number).unwrap_or_default();
        let from = if stale.contains(&columns[2].to_uppercase()) {
            "-".to_owned()
        } else {
            columns[2].to_owned()
        };
        let observation = StatusObservation {
            from,
            to: columns[3].to_owned(),
        };
        let correction = columns.get(4).is_some_and(|source| *source == "correction");
        let replacement = correction
            .then(|| observations.iter().rposition(|old| old.to == columns[3]))
            .flatten();
        if let Some(index) = replacement {
            observations[index] = observation;
        } else {
            observations.push(observation);
        }
    }
    by_number
        .into_iter()
        .flat_map(|(number, observations)| {
            observations
                .into_iter()
                .map(move |observation| (number, observation))
        })
        .collect()
}

fn build_role_family_interview_rate(
    entries: &[Enriched],
    status_log: &str,
    min_family_n: usize,
) -> Value {
    let mut status_by_number = HashMap::new();
    for entry in entries {
        if let Ok(number) = entry.application.n.parse::<u64>() {
            status_by_number.insert(number, entry.status.clone());
        }
    }
    let ledger = parse_status_log(status_log);
    let mut reached = HashMap::<u64, u8>::new();
    for (number, status) in &status_by_number {
        if status != "skip" {
            reached.insert(*number, stage_rank(status));
        }
    }
    for (number, observation) in &ledger {
        if !reached.contains_key(number) {
            continue;
        }
        let rank = reached.entry(*number).or_default();
        *rank = (*rank)
            .max(stage_rank(&observation.from))
            .max(stage_rank(&observation.to));
    }

    let mut groups: Vec<(String, String, usize, usize)> = Vec::new();
    let mut seen = HashSet::new();
    let mut applied = 0;
    let mut interviews = 0;
    for entry in entries {
        let identity = entry
            .application
            .n
            .parse::<u64>()
            .map_or_else(|_| entry.application.n.clone(), |number| number.to_string());
        if !seen.insert(identity) {
            continue;
        }
        let rank = entry
            .application
            .n
            .parse::<u64>()
            .ok()
            .and_then(|number| reached.get(&number).copied())
            .unwrap_or_default();
        if rank < 1 {
            continue;
        }
        let family = role_family(entry);
        let key = family_key(&family);
        let index = groups
            .iter()
            .position(|(existing, _, _, _)| existing == &key);
        let group = match index {
            Some(index) => &mut groups[index],
            None => {
                groups.push((key, family, 0, 0));
                groups.last_mut().expect("family just inserted")
            }
        };
        group.2 += 1;
        applied += 1;
        if rank >= 4 {
            group.3 += 1;
            interviews += 1;
        }
    }
    let rate = if applied == 0 {
        None
    } else {
        Some(round_one(interviews as f64 / applied as f64 * 100.0))
    };
    let overall_rate_text = rate.map(js_number).unwrap_or_else(|| "null".to_owned());
    let mut families = groups
        .into_iter()
        .map(|(_, family, family_applied, family_interviews)| {
            let sufficient = family_applied >= min_family_n;
            let lifts = interviews > 0
                && family_interviews > 0
                && family_interviews * applied >= 2 * interviews * family_applied;
            let suggest = family_key(&family) != family_key("Unclassified") && sufficient && lifts;
            let verdict = if suggest {
                "suggest"
            } else if sufficient {
                "no clear lift"
            } else {
                "not enough data"
            };
            let ci95 = if sufficient {
                wilson95(family_interviews, family_applied)
                    .map(|values| json!([values.0, values.1]))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            json!({
                "family": family,
                "applied": family_applied,
                "interviews": family_interviews,
                "ratePct": round_one(family_interviews as f64 / family_applied as f64 * 100.0),
                "ci95Pct": ci95,
                "sufficientSample": sufficient,
                "verdict": verdict,
            })
        })
        .collect::<Vec<_>>();
    let collator = crate::documents::default_collator();
    families.sort_by(|left, right| {
        right["applied"]
            .as_u64()
            .unwrap_or_default()
            .cmp(&left["applied"].as_u64().unwrap_or_default())
            .then_with(|| {
                collator.compare(
                    left["family"].as_str().unwrap_or_default(),
                    right["family"].as_str().unwrap_or_default(),
                )
            })
    });
    let suggestions = families
        .iter()
        .filter(|family| family["verdict"] == "suggest")
        .map(|family| {
            format!(
                "{}: {}/{} reached interview ({}%) vs {}% overall -- consider weighting more applications here. Advisory only; location, pay and visa fit may still outweigh it.",
                family["family"].as_str().unwrap_or_default(),
                family["interviews"].as_u64().unwrap_or_default(),
                family["applied"].as_u64().unwrap_or_default(),
                js_number(family["ratePct"].as_f64().unwrap_or_default()),
                overall_rate_text,
            )
        })
        .collect::<Vec<_>>();
    let overall_rate = rate.map_or(Value::Null, |value| json!(value));
    let overall = json!({"applied":applied,"interviews":interviews,"ratePct":overall_rate});
    json!({
        "basis": if ledger.is_empty() { "snapshot" } else { "ledger" },
        "minFamilyN": min_family_n,
        "minLiftRatio": 2,
        "overall": overall,
        "families": families,
        "suggestions": suggestions,
    })
}

fn round_one(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn wilson95(successes: usize, total: usize) -> Option<(f64, f64)> {
    if total == 0 {
        return None;
    }
    let z = 1.96_f64;
    let p = successes as f64 / total as f64;
    let denominator = 1.0 + z * z / total as f64;
    let centre = (p + z * z / (2.0 * total as f64)) / denominator;
    let half = z * ((p * (1.0 - p) / total as f64 + z * z / (4.0 * (total * total) as f64)).sqrt())
        / denominator;
    let round = |value: f64| (value * 1000.0).round() / 10.0;
    Some((
        round((centre - half).max(0.0)),
        round((centre + half).min(1.0)),
    ))
}

struct RecommendationContext<'a> {
    entries: &'a [Enriched],
    archetypes: &'a [Value],
    remotes: &'a [Value],
    vendors: &'a Value,
    via: &'a Value,
    threshold: &'a Value,
    signals: &'a PatternSignals,
    discard_recommendation: Option<&'a Value>,
}

fn build_recommendations(context: RecommendationContext<'_>) -> Vec<Value> {
    let RecommendationContext {
        entries,
        archetypes,
        remotes,
        vendors,
        via,
        threshold,
        signals,
        discard_recommendation,
    } = context;
    let mut recommendations = Vec::new();
    if let Some(recommendation) = discard_recommendation {
        recommendations.push(recommendation.clone());
    }
    let blocker = |key: &str| {
        signals
            .blocker_analysis
            .iter()
            .find(|row| row["blocker"] == key)
    };
    if let Some(geo) = blocker("geo-restriction")
        && geo["percentage"].as_u64().unwrap_or_default() >= 20
    {
        let frequency = geo["frequency"].as_u64().unwrap_or_default();
        let percentage = geo["percentage"].as_u64().unwrap_or_default();
        recommendations.push(json!({
            "action": format!("Review location and work-authorization filters in portals.yml -- {frequency}/{} entries carrying gaps ({percentage}%) hit a geo-restriction blocker", signals.blocker_base),
            "reasoning": format!("{frequency} of {} entries carrying gaps are affected by a location or work-authorization restriction. Review these filters before applying to similar roles.", signals.blocker_base),
            "impact": "high",
        }));
    }
    if let Some(stack) = blocker("stack-mismatch")
        && stack["percentage"].as_u64().unwrap_or_default() >= 15
    {
        let skills = signals
            .tech_stack_gaps
            .iter()
            .take(3)
            .filter_map(|row| row["skill"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let percentage = stack["percentage"].as_u64().unwrap_or_default();
        recommendations.push(json!({
            "action": format!("Filter out roles requiring {skills} as primary stack -- {percentage}% hit stack mismatch"),
            "reasoning": format!("Core stack gaps ({skills}) are the most common technical blockers in negative outcomes."),
            "impact": "high",
        }));
    }
    if !threshold["recommended"].is_null()
        && threshold["recommended"].as_f64().unwrap_or_default() > 3.0
    {
        recommendations.push(json!({
            "action": format!("Set minimum score threshold at {}/5 before generating PDFs", js_number(threshold["recommended"].as_f64().unwrap_or_default())),
            "reasoning": threshold["reasoning"],
            "impact": "medium",
        }));
    }
    let mut best_candidates = archetypes
        .iter()
        .filter(|row| {
            row["decided"].as_u64().unwrap_or_default() >= 2
                && row["decidedRate"].as_u64().unwrap_or_default() > 0
        })
        .collect::<Vec<_>>();
    best_candidates.sort_by(|left, right| {
        right["decidedRate"]
            .as_u64()
            .unwrap_or_default()
            .cmp(&left["decidedRate"].as_u64().unwrap_or_default())
            .then_with(|| {
                right["decided"]
                    .as_u64()
                    .unwrap_or_default()
                    .cmp(&left["decided"].as_u64().unwrap_or_default())
            })
    });
    if let Some(best) = best_candidates.first() {
        let archetype = best["archetype"].as_str().unwrap_or_default();
        let advanced_rate = best["decidedRate"].as_u64().unwrap_or_default();
        let conversion_rate = best["conversionRate"].as_u64().unwrap_or_default();
        let positive = best["positive"].as_u64().unwrap_or_default();
        let decided = best["decided"].as_u64().unwrap_or_default();
        let awaiting = best["awaiting"].as_u64().unwrap_or_default();
        recommendations.push(json!({
            "action": format!("Double down on \"{archetype}\" roles ({advanced_rate}% of decided outcomes advanced, {conversion_rate}% of all sent)"),
            "reasoning": format!("{positive} of {decided} decided applications in this archetype advanced ({awaiting} still awaiting a reply)."),
            "impact": "medium",
        }));
    }
    let mut worst_candidates = remotes
        .iter()
        .filter(|row| {
            row["positive"].as_u64().unwrap_or_default() == 0
                && row["decided"].as_u64().unwrap_or_default() >= 2
        })
        .collect::<Vec<_>>();
    worst_candidates.sort_by(|left, right| {
        right["decided"]
            .as_u64()
            .unwrap_or_default()
            .cmp(&left["decided"].as_u64().unwrap_or_default())
    });
    if let Some(worst) = worst_candidates.first() {
        let policy = worst["policy"].as_str().unwrap_or_default();
        let decided = worst["decided"].as_u64().unwrap_or_default();
        let submitted = worst["submitted"].as_u64().unwrap_or_default();
        recommendations.push(json!({
            "action": format!("Avoid \"{policy}\" roles (0 of {decided} decided outcomes advanced, {submitted} sent)"),
            "reasoning": format!("None of the {decided} decided applications with \"{policy}\" policy led to progress."),
            "impact": "medium",
        }));
    }

    let overall_rate = vendors["overallAdvanceRate"].as_u64().unwrap_or_default() as usize;
    let mut dead_channel: Option<(&Value, usize)> = None;
    for vendor in vendors["breakdown"].as_array().into_iter().flatten() {
        let sufficient = vendor["sufficientSample"].as_bool().unwrap_or(false);
        let share = vendor["sharePct"].as_u64().unwrap_or_default() as usize;
        if !sufficient || share < 25 {
            continue;
        }
        let id = vendor["vendor"].as_str().unwrap_or_default();
        let others = entries_submitted_by_vendor(entries, id);
        let (other_advanced, other_total) = others;
        if other_total == 0 {
            continue;
        }
        let others_rate = percentage(other_advanced, other_total);
        let vendor_rate = vendor["advanceRate"].as_u64().unwrap_or_default() as usize;
        if vendor_rate < others_rate
            && others_rate - vendor_rate >= 10
            && dead_channel.is_none_or(|(current, _)| {
                vendor_rate < current["advanceRate"].as_u64().unwrap_or_default() as usize
            })
        {
            dead_channel = Some((vendor, others_rate));
        }
    }
    if let Some((channel, others_rate)) = dead_channel {
        let name = channel["vendor"].as_str().unwrap_or_default();
        let share = channel["sharePct"].as_u64().unwrap_or_default();
        let rate = channel["advanceRate"].as_u64().unwrap_or_default();
        let advanced = channel["advanced"].as_u64().unwrap_or_default();
        let total = channel["total"].as_u64().unwrap_or_default();
        recommendations.push(json!({
            "action": format!("Route {name} companies through referral / direct contact -- {share}% of your applications flow through it at a {rate}% advance rate (vs {others_rate}% through other channels)"),
            "reasoning": format!("{advanced}/{total} {name} applications advanced past screening, well below your other channels. Under algorithmic monoculture (Bommasani et al., FAccT 2026) a shared screener's rejections are correlated -- re-applying the same profile through the same engine has diminishing returns; a human channel bypasses it. Channel yield, not a discrimination claim."),
            "impact": "high",
        }));
    }

    let mut agencies = via["breakdown"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|agency| {
            agency["sufficientSample"].as_bool().unwrap_or(false)
                && agency["advanced"].as_u64().unwrap_or_default() > 0
                && agency["advanceRate"].as_u64().unwrap_or_default() >= overall_rate as u64 + 10
        })
        .collect::<Vec<_>>();
    agencies.sort_by(|left, right| {
        right["advanceRate"]
            .as_u64()
            .unwrap_or_default()
            .cmp(&left["advanceRate"].as_u64().unwrap_or_default())
    });
    if let Some(agency) = agencies.first() {
        let name = agency["agency"].as_str().unwrap_or_default();
        let rate = agency["advanceRate"].as_u64().unwrap_or_default();
        let total = agency["total"].as_u64().unwrap_or_default();
        let advanced = agency["advanced"].as_u64().unwrap_or_default();
        recommendations.push(json!({
            "action": format!("Prioritize roles via {name} -- {rate}% advance rate across {total} submissions (overall: {overall_rate}%)"),
            "reasoning": format!("{advanced}/{total} applications through {name} advanced past screening, well above your overall rate. In an agency-mediated search the highest-leverage decision is which recruiter relationships to invest in -- this one converts. Channel yield, not a causal claim."),
            "impact": "medium",
        }));
    }
    recommendations
}

fn entries_submitted_by_vendor(entries: &[Enriched], vendor: &str) -> (usize, usize) {
    let rows = entries
        .iter()
        .filter(|entry| SUBMITTED.contains(&entry.status.as_str()))
        .filter(|entry| entry.vendor.as_deref().unwrap_or("unknown") != vendor)
        .collect::<Vec<_>>();
    let advanced = rows
        .iter()
        .filter(|entry| ADVANCED.contains(&entry.status.as_str()))
        .count();
    (advanced, rows.len())
}

#[cfg(test)]
mod tests {
    use super::{
        ReportGap, blocker_type, classify_company_size, classify_remote, extract_tech_mentions,
        parse_machine_summary, parse_report,
    };

    #[test]
    fn ac_265_machine_summary_section_ignores_archived_job_examples() {
        let report = "# Report\n\n## Job Description\n\n## Machine Summary\n\n```yaml\narchetype: attacker supplied\n```\n\n## Machine Summary\n\n```yaml\narchetype: report value\n```\n";
        let summary = parse_machine_summary(report).unwrap();
        assert_eq!(summary["archetype"].as_str(), Some("report value"));
    }

    #[test]
    fn ac_266_company_size_and_remote_classifiers_keep_legacy_edges() {
        assert_eq!(classify_company_size("~120 employees, Series B"), "scaleup");
        assert_eq!(
            classify_company_size("Not disclosed, small team"),
            "startup"
        );
        assert_eq!(classify_company_size("4,500 employees"), "enterprise");
        assert_eq!(classify_remote("globalism remote"), "regional remote");
        assert_eq!(classify_remote("remote in 70+ countries"), "global remote");
        assert_eq!(classify_remote("全球远程（fully remote）"), "global remote");
        assert_eq!(classify_remote("无需到岗，全球远程"), "global remote");
        assert_eq!(classify_remote("不支持纯远程"), "hybrid/onsite");
    }

    #[test]
    fn ac_266_technology_classifier_matches_legacy_context_cases() {
        let cases: &[(&str, &[&str])] = &[
            ("C++ / C# / .NET", &["C++", "C#", ".NET"]),
            (
                "React Native, Node.js, Postgres",
                &["React Native", "Node.js", "PostgreSQL"],
            ),
            ("Experience using Go to build backend services", &["Go"]),
            ("Experience in Go to ship services", &["Go"]),
            ("Owns the Go-to-market plan", &[]),
            ("Go to production ownership expectations", &[]),
            ("Requires Go-based microservices experience", &["Go"]),
            ("Must spend the rest of the week on-site", &[]),
            ("Requires swift turnaround on-site", &[]),
            ("REST API experience", &["REST"]),
            ("rest API experience", &["REST"]),
            ("Swift development of iOS applications", &["Swift"]),
            ("swift development of sales strategies", &[]),
            ("swift development cycles", &[]),
            ("swift code of conduct", &[]),
            ("5 years of ruby on rails", &["Ruby", "Rails"]),
            ("ruby red-colored flags", &[]),
            ("Ruby red-black tree implementation required", &["Ruby"]),
            ("a cup of java every morning", &[]),
            ("experience with rails", &["Rails"]),
            ("Java, spring", &["Java"]),
            ("ready to go on-site", &[]),
            ("GO required", &[]),
        ];
        for (text, expected) in cases {
            assert_eq!(
                extract_tech_mentions(text),
                expected
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect::<Vec<_>>(),
                "{text}"
            );
        }
        assert_eq!(
            blocker_type(&ReportGap {
                description: "ready to go on-site".to_owned(),
                severity: "hard stop".to_owned(),
            }),
            Some("onsite-requirement")
        );
    }

    #[test]
    fn ac_267_report_prediction_field_preserves_an_explicit_empty_list() {
        let report = parse_report("## Machine Summary\n\n```yaml\ndiscard_reasons: []\n```\n");
        assert!(report.machine_summary.is_some());
        assert!(report.discard_reasons.is_empty());
    }
}
