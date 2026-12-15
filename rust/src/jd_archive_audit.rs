use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{SecondsFormat, Utc};
use regex::Regex;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::UnicodeNormalization;

use crate::{AppState, tracker};

const MIN_ARCHIVE_CHARS: usize = 40;
const ENGLISH_PLACEHOLDER: &str =
    "(the posting's full text, pasted verbatim — see requirement below)";
const TERMINAL_LABELS: [&str; 4] = ["Rejected", "Discarded", "SKIP", "Hired"];
const SUBMITTED_LABELS: [&str; 7] = [
    "Applied",
    "Responded",
    "Assessment",
    "Interview",
    "Offer",
    "Hired",
    "Rejected",
];

#[derive(Clone)]
struct StateLabel {
    id: String,
    label: String,
    aliases: Vec<String>,
}

#[derive(Clone, Copy)]
struct ReportMeta {
    number: u64,
    company_slug_start: usize,
    company_slug_end: usize,
}

pub async fn get(State(state): State<AppState>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": state.data_root_refusal.as_deref().unwrap_or("data root refused")
            })),
        )
            .into_response();
    };
    let Some(code_root) = state.code_root.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "code root refused" })),
        )
            .into_response();
    };

    match audit(data_root, code_root) {
        Ok(report) => Json(report).into_response(),
        Err(message) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": message })),
        )
            .into_response(),
    }
}

fn audit(data_root: &Path, code_root: &Path) -> Result<Value, String> {
    let reports_dir = data_root.join("reports");
    let jds_dir = data_root.join("jds");
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let states_path = code_root.join("templates/states.yml");
    let states = load_states(&states_path);
    let tracker_content = tracker_path
        .exists()
        .then(|| fs::read(&tracker_path).ok())
        .flatten();
    let applications = tracker_content
        .as_ref()
        .map(|bytes| {
            tracker::parse_applications(&String::from_utf8_lossy(bytes), data_root, code_root)
        })
        .unwrap_or_default();

    let classifications = match (&states, tracker_content.is_some()) {
        (Some(states), true) => Some(classify_reports(&applications, states)),
        _ => None,
    };
    let tracker_captures = map_tracker_capture_links(&applications, data_root, &jds_dir);
    let placeholders = collect_template_placeholders(&code_root.join("modes"));

    let report_entries = match fs::read_dir(&reports_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let unarchived = find_unarchived(
                &applications,
                states.as_deref(),
                &reports_dir,
                &tracker_captures,
            );
            return Ok(report_json(0, Vec::new(), Vec::new(), unarchived));
        }
        Err(error) => return Err(format!("could not read reports directory: {error}")),
    };

    let mut files = report_entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name.ends_with(".md") && !is_reserved_report(&name)).then_some(name)
        })
        .collect::<Vec<_>>();
    files.sort();

    let mut findings = Vec::new();
    let mut warnings = Vec::new();
    for file in &files {
        let content = match fs::read(reports_dir.join(file)) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => {
                warnings.push(json!({
                    "type": "warning",
                    "file": file,
                    "detail": format!("could not read file: {}", error.to_string().lines().next().unwrap_or("read error")),
                }));
                continue;
            }
        };
        if has_embedded_jd_archive(&content, &placeholders) {
            continue;
        }

        let meta = parse_report_filename(file);
        let capture_found = meta.is_some_and(|meta| {
            find_capture_for_report(&jds_dir, meta.number, content_company_slug(file, meta))
        });
        if capture_found {
            continue;
        }

        let report_number = meta.map(|meta| meta.number);
        if report_number.is_some_and(|number| tracker_captures.contains_key(&number)) {
            continue;
        }

        let state = classifications.as_ref().map(|classification| {
            if report_number.is_some_and(|number| classification.get(&number) == Some(&true)) {
                "terminal"
            } else {
                "live"
            }
        });
        if state == Some("terminal") {
            continue;
        }

        let marker = detect_jd_section_marker(&content, &placeholders);
        let company_slug = meta.map(|meta| content_company_slug(file, meta));
        let detail = if let Some(reason) = marker {
            format!(
                "\"## Job Description\" section {reason} — not credited as an archive, and no jds/ capture found{}",
                meta.map(|meta| format!(
                    " for report {} (company slug \"{}\")",
                    meta.number,
                    content_company_slug(file, meta)
                ))
                .unwrap_or_default()
            )
        } else if let Some(meta) = meta {
            format!(
                "no \"## Job Description\" section with archived JD text, and no jds/ capture found for report {} (company slug \"{}\")",
                meta.number,
                content_company_slug(file, meta)
            )
        } else {
            "no \"## Job Description\" section with archived JD text, and the filename does not match the {###}-{company-slug}-{YYYY-MM-DD}.md convention so no jds/ capture could be resolved".to_owned()
        };
        let (kind, detail) = if state == Some("live") {
            (
                "jd-archive-review-due",
                format!(
                    "{detail} — tracker row is still live (or unresolved), so this is a soft warning, not a blocker"
                ),
            )
        } else {
            ("missing-jd-archive", detail)
        };
        findings.push(json!({
            "type": kind,
            "file": file,
            "report": report_number,
            "companySlug": company_slug,
            "detail": detail,
        }));
    }

    let unarchived = find_unarchived(
        &applications,
        states.as_deref(),
        &reports_dir,
        &tracker_captures,
    );
    Ok(report_json(files.len(), findings, warnings, unarchived))
}

fn report_json(
    reports_scanned: usize,
    findings: Vec<Value>,
    warnings: Vec<Value>,
    unarchived_applications: Vec<Value>,
) -> Value {
    let exit_code = if findings
        .iter()
        .any(|finding| finding["type"] == "missing-jd-archive")
    {
        1
    } else {
        0
    };
    json!({
        "generatedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "reportsScanned": reports_scanned,
        "findings": findings,
        "warnings": warnings,
        "unarchivedApplications": unarchived_applications,
        "exitCode": exit_code,
    })
}

fn load_states(path: &Path) -> Option<Vec<StateLabel>> {
    let source = fs::read_to_string(path).ok()?;
    let YamlValue::Mapping(root) = serde_yaml_ng::from_str(&source).ok()? else {
        return None;
    };
    let YamlValue::Sequence(states) = root.get(YamlValue::String("states".to_owned()))? else {
        return None;
    };
    Some(
        states
            .iter()
            .filter_map(|state| {
                let mapping = state.as_mapping()?;
                let label = mapping
                    .get(YamlValue::String("label".to_owned()))?
                    .as_str()?
                    .to_owned();
                let id = mapping
                    .get(YamlValue::String("id".to_owned()))
                    .and_then(YamlValue::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| label.to_lowercase());
                let aliases = mapping
                    .get(YamlValue::String("aliases".to_owned()))
                    .and_then(YamlValue::as_sequence)
                    .into_iter()
                    .flatten()
                    .filter_map(YamlValue::as_str)
                    .map(str::to_owned)
                    .collect();
                Some(StateLabel { id, label, aliases })
            })
            .collect(),
    )
}

fn classify_reports(
    applications: &[tracker::Application],
    states: &[StateLabel],
) -> HashMap<u64, bool> {
    let mut rows_by_report = HashMap::<u64, Vec<&tracker::Application>>::new();
    for application in applications {
        for number in tracker_report_numbers(&application.report, &application.notes) {
            rows_by_report.entry(number).or_default().push(application);
        }
    }
    rows_by_report
        .into_iter()
        .filter_map(|(number, rows)| {
            if rows.len() != 1 {
                return None;
            }
            Some((
                number,
                resolve_state(&rows[0].status, states)
                    .is_some_and(|label| TERMINAL_LABELS.contains(&label.as_str())),
            ))
        })
        .collect()
}

fn resolve_state(raw: &str, states: &[StateLabel]) -> Option<String> {
    let key = fold_status(raw);
    states
        .iter()
        .find(|state| {
            state.label.to_lowercase() == key
                || state.id.to_lowercase() == key
                || state
                    .aliases
                    .iter()
                    .any(|alias| alias.to_lowercase() == key)
        })
        .map(|state| state.label.clone())
}

fn fold_status(raw: &str) -> String {
    raw.replace("**", "")
        .nfkc()
        .collect::<String>()
        .trim()
        .to_lowercase()
        .replace('\u{0307}', "")
}

fn find_unarchived(
    applications: &[tracker::Application],
    states: Option<&[StateLabel]>,
    reports_dir: &Path,
    tracker_captures: &HashMap<u64, PathBuf>,
) -> Vec<Value> {
    let Some(states) = states else {
        return Vec::new();
    };
    let report_numbers = fs::read_dir(reports_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".md"))
        .filter_map(|name| parse_report_filename(&name).map(|meta| meta.number))
        .collect::<HashSet<_>>();
    let mut output = Vec::new();
    for application in applications {
        let Some(label) = resolve_state(&application.status, states) else {
            continue;
        };
        if !SUBMITTED_LABELS.contains(&label.as_str()) {
            continue;
        }
        let mut numbers = tracker_report_numbers(&application.report, &application.notes);
        if numbers.is_empty()
            && let Ok(number) = application.n.parse::<u64>()
        {
            numbers.push(number);
        }
        if numbers
            .iter()
            .any(|number| tracker_captures.contains_key(number) || report_numbers.contains(number))
        {
            continue;
        }
        output.push(json!({
            "type": "application-no-archive",
            "row": application.n.parse::<u64>().map_or(Value::String("?".to_owned()), |n| json!(n)),
            "company": if application.company.is_empty() { "?" } else { application.company.as_str() },
            "role": if application.role.is_empty() { "?" } else { application.role.as_str() },
            "status": label,
            "detail": "application was sent but has no report file and no jds/ capture — nothing records what the role asked for",
        }));
    }
    output
}

fn tracker_report_numbers(report: &str, notes: &str) -> Vec<u64> {
    let report = report.trim();
    if report.is_empty() || report == "-" || report == "—" {
        return scan_notes_for_reports(notes);
    }
    let links = markdown_links(report);
    let mut numbers = Vec::new();
    for (label, target) in &links {
        if let Some(target_number) = report_number_from_target(target) {
            if let Some(label_number) = label
                .filter(|value| {
                    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
                })
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|number| *number > 0)
            {
                push_unique(&mut numbers, label_number);
            }
            push_unique(&mut numbers, target_number);
        }
    }
    if links.is_empty()
        && let Some(number) = report_number_from_target(report)
    {
        push_unique(&mut numbers, number);
    }
    if numbers.is_empty() {
        scan_notes_for_reports(notes)
    } else {
        numbers
    }
}

fn scan_notes_for_reports(notes: &str) -> Vec<u64> {
    markdown_links(notes)
        .into_iter()
        .filter_map(|(_, target)| {
            let target = clean_link_target(&target);
            if is_external_target(&target) {
                return None;
            }
            let path = target.split(['?', '#']).next().unwrap_or_default();
            if !path
                .split(['/', '\\'])
                .any(|component| component.eq_ignore_ascii_case("reports"))
            {
                return None;
            }
            report_number_from_target(&target)
        })
        .fold(Vec::new(), |mut values, number| {
            push_unique(&mut values, number);
            values
        })
}

fn markdown_links(value: &str) -> Vec<(Option<&str>, String)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[([^\]]*)\]\(([^)]*)\)").expect("markdown links"))
        .captures_iter(value)
        .filter_map(|capture| {
            Some((
                capture.get(1)?.as_str().into(),
                capture.get(2)?.as_str().to_owned(),
            ))
        })
        .collect()
}

fn report_number_from_target(raw: &str) -> Option<u64> {
    let target = clean_link_target(raw);
    if target.is_empty() || is_external_target(&target) {
        return None;
    }
    let path = target.split(['?', '#']).next().unwrap_or_default();
    static REPORTS: OnceLock<Regex> = OnceLock::new();
    static BARE: OnceLock<Regex> = OnceLock::new();
    let reports = REPORTS
        .get_or_init(|| Regex::new(r"(?i)(?:^|[/\\])reports[/\\]0*(\d+)-").expect("reports path"));
    let bare = BARE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[/\\])0*(\d+)-[^/\\]*\.md$").expect("report filename")
    });
    reports
        .captures(path)
        .or_else(|| bare.captures(path))
        .and_then(|capture| capture.get(1)?.as_str().parse::<u64>().ok())
        .filter(|number| *number > 0)
}

fn clean_link_target(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_owned()
}

fn is_external_target(target: &str) -> bool {
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    target.starts_with("//")
        || SCHEME
            .get_or_init(|| Regex::new(r"(?i)^[a-z][a-z\d+.-]*:").expect("URI scheme"))
            .is_match(target)
}

fn push_unique(values: &mut Vec<u64>, number: u64) {
    if !values.contains(&number) {
        values.push(number);
    }
}

fn map_tracker_capture_links(
    applications: &[tracker::Application],
    data_root: &Path,
    jds_dir: &Path,
) -> HashMap<u64, PathBuf> {
    let mut output = HashMap::new();
    let root_real = fs::canonicalize(data_root).ok();
    for application in applications {
        let cell = format!("{} {}", application.report, application.notes);
        let Some(link) = first_capture_link(&cell) else {
            continue;
        };
        if link.split(['/', '\\']).any(|component| component == "..") {
            continue;
        }
        let candidate_from_root = data_root.join(&link);
        if !lexically_within(data_root, &candidate_from_root) {
            continue;
        }
        let candidate_from_override =
            jds_dir.join(Path::new(&link).file_name().unwrap_or_default());
        let resolved = [candidate_from_root, candidate_from_override]
            .into_iter()
            .find_map(|candidate| {
                let real = fs::canonicalize(candidate).ok()?;
                let root = root_real.as_ref()?;
                (real != *root && real.starts_with(root)).then_some(real)
            });
        let Some(path) = resolved else {
            continue;
        };
        let mut numbers = tracker_report_numbers(&application.report, &application.notes);
        if numbers.is_empty()
            && let Ok(number) = application.n.parse::<u64>()
        {
            numbers.push(number);
        }
        for number in numbers {
            output.entry(number).or_insert_with(|| path.clone());
        }
    }
    output
}

fn first_capture_link(value: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)jds/[^\s()<>]+?\.(?:pdf|txt|md)").expect("JD capture path")
    });
    re.find_iter(value).find_map(|matched| {
        let end = matched.end();
        let next = value[end..].chars().next();
        let valid_end = next.is_none_or(|character| {
            character.is_whitespace()
                || matches!(character, ')' | ']' | '`' | '>')
                || matches!(character, '.' | ',' | ';' | ':' | '!' | '?')
                    && value[end + character.len_utf8()..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace)
        });
        valid_end.then(|| matched.as_str().to_owned())
    })
}

fn lexically_within(root: &Path, candidate: &Path) -> bool {
    candidate
        .strip_prefix(root)
        .is_ok_and(|relative| !relative.as_os_str().is_empty())
}

fn parse_report_filename(filename: &str) -> Option<ReportMeta> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let captures = RE
        .get_or_init(|| {
            Regex::new(r"^(\d+)-(.+)-(\d{4}-\d{2}-\d{2})\.md$").expect("report filename")
        })
        .captures(filename)?;
    let number = captures.get(1)?.as_str().parse().ok()?;
    let slug = captures.get(2)?;
    Some(ReportMeta {
        number,
        company_slug_start: slug.start(),
        company_slug_end: slug.end(),
    })
}

fn content_company_slug(filename: &str, meta: ReportMeta) -> &str {
    &filename[meta.company_slug_start..meta.company_slug_end]
}

fn is_reserved_report(filename: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+-RESERVED\.md$").expect("reserved report"))
        .is_match(filename)
}

fn find_capture_for_report(jds_dir: &Path, number: u64, company_slug: &str) -> bool {
    static DATE_NAME: OnceLock<Regex> = OnceLock::new();
    let date_name =
        DATE_NAME.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}_").expect("capture date"));
    let Ok(entries) = fs::read_dir(jds_dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        if date_name.is_match(&name) {
            return false;
        }
        let Some((prefix, _)) = name.split_once('-') else {
            return false;
        };
        let Ok(found_number) = prefix.parse::<u64>() else {
            return false;
        };
        if found_number != number {
            return false;
        }
        let mut rest = name
            .split_once('-')
            .map(|(_, rest)| rest)
            .unwrap_or_default();
        static DATE: OnceLock<Regex> = OnceLock::new();
        if let Some(date) = DATE
            .get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}[_-]").expect("capture date prefix"))
            .find(rest)
        {
            rest = &rest[date.end()..];
        }
        let lower_rest = rest.to_lowercase();
        let lower_slug = company_slug.to_lowercase();
        if !lower_rest.starts_with(&lower_slug) {
            return false;
        }
        lower_rest[lower_slug.len()..]
            .chars()
            .next()
            .is_none_or(|character| matches!(character, '-' | '_' | '.'))
    })
}

fn collect_template_placeholders(modes_dir: &Path) -> HashSet<String> {
    let mut placeholders = HashSet::from([normalize_placeholder(ENGLISH_PLACEHOLDER)]);
    static PLACEHOLDER_LINE: OnceLock<Regex> = OnceLock::new();
    let placeholder_line =
        PLACEHOLDER_LINE.get_or_init(|| Regex::new(r"^[\(（].*[\)）]$").expect("placeholder line"));
    let Ok(entries) = fs::read_dir(modes_dir) else {
        return placeholders;
    };
    let mut files = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|extension| extension == "md") {
            files.push(path);
        } else if path.is_dir()
            && let Ok(children) = fs::read_dir(path)
        {
            files.extend(
                children
                    .filter_map(Result::ok)
                    .map(|child| child.path())
                    .filter(|child| {
                        child.is_file()
                            && child.extension().is_some_and(|extension| extension == "md")
                    }),
            );
        }
    }
    for file in files {
        let Ok(source) = fs::read_to_string(file) else {
            continue;
        };
        let lines = source.lines().collect::<Vec<_>>();
        for (index, line) in lines.iter().enumerate() {
            let next = lines.get(index + 1).copied().unwrap_or_default().trim();
            if line.trim() == "## Job Description (archived verbatim)"
                && placeholder_line.is_match(next)
            {
                placeholders.insert(normalize_placeholder(next));
            }
        }
    }
    placeholders
}

fn normalize_placeholder(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect()
}

fn has_embedded_jd_archive(content: &str, placeholders: &HashSet<String>) -> bool {
    let Some(section) = extract_stripped_jd_section(content) else {
        return false;
    };
    if is_unfilled_template_placeholder(&section, placeholders)
        || is_path_only_pointer(&section)
        || detect_jd_section_marker(content, placeholders).is_some()
    {
        return false;
    }
    section.encode_utf16().count() >= MIN_ARCHIVE_CHARS
}

fn extract_stripped_jd_section(content: &str) -> Option<String> {
    static HEADING: OnceLock<Regex> = OnceLock::new();
    static NEXT: OnceLock<Regex> = OnceLock::new();
    static COMMENTS: OnceLock<Regex> = OnceLock::new();
    let heading = HEADING
        .get_or_init(|| Regex::new(r"(?im)^##\s+Job Description\b[^\r\n]*").expect("JD heading"))
        .find(content)?;
    let rest = &content[heading.end()..];
    let end = NEXT
        .get_or_init(|| {
            Regex::new(r"(?im)^##\s+(?:Machine Summary|Keywords extracted|[A-Z]\)|Block\s[A-Z]\b|Risk Summary|Cover Letter Draft|Post-evaluation|Liveness gate|Blacklist gate|Bounded Research Budget|Step 0\b)")
                .expect("report section boundary")
        })
        .find(rest)
        .map_or(rest.len(), |matched| matched.start());
    let mut stripped = rest[..end].to_owned();
    let comments = COMMENTS.get_or_init(|| Regex::new(r"(?s)<!--.*?-->").expect("HTML comments"));
    loop {
        let next = comments.replace_all(&stripped, "").into_owned();
        if next == stripped {
            break;
        }
        stripped = next;
    }
    Some(stripped.trim().to_owned())
}

fn is_unfilled_template_placeholder(section: &str, placeholders: &HashSet<String>) -> bool {
    let posted = Regex::new(r"(?im)^Posted:.*$").expect("posted line");
    let without_posted = posted.replace(section, "").into_owned();
    if placeholders.contains(&normalize_placeholder(&without_posted)) {
        return true;
    }
    static BATCH: OnceLock<Regex> = OnceLock::new();
    let rules = Regex::new(r"(?m)^-{3,}\s*$").expect("template rules");
    let flattened = rules
        .replace_all(&without_posted, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    BATCH
        .get_or_init(|| {
            Regex::new(r"(?i)^\{the JD text from .+ pasted here verbatim\}$")
                .expect("batch placeholder")
        })
        .is_match(flattened.trim())
}

fn is_path_only_pointer(section: &str) -> bool {
    static POSTED: OnceLock<Regex> = OnceLock::new();
    static POINTER: OnceLock<Regex> = OnceLock::new();
    let without_posted = POSTED
        .get_or_init(|| Regex::new(r"(?im)^Posted:.*$").expect("posted line"))
        .replace(section, "");
    POINTER
        .get_or_init(|| {
            Regex::new(r"(?i)^See\s+jds/[^\s()]+\.(?:md|pdf)\s+for the full archive(?:\s*\(archive-posting\.mjs\s+--report=\d+\))?\.?$")
                .expect("JD archive pointer")
        })
        .is_match(without_posted.trim())
}

fn detect_jd_section_marker(
    content: &str,
    _placeholders: &HashSet<String>,
) -> Option<&'static str> {
    let stripped = extract_stripped_jd_section(content)?;
    let heading = Regex::new(r"(?im)^##\s+Job Description\b[^\r\n]*")
        .expect("JD heading")
        .find(content)?
        .as_str();
    let markers = non_content_markers();
    markers
        .iter()
        .find(|(pattern, _)| {
            Regex::new(pattern)
                .expect("non-content marker")
                .is_match(&stripped)
        })
        .or_else(|| {
            markers.iter().find(|(pattern, _)| {
                Regex::new(pattern)
                    .expect("non-content marker")
                    .is_match(heading)
            })
        })
        .map(|(_, reason)| *reason)
        .or_else(|| {
            Regex::new(r"(?i)\bnot (?:a |the )?(?:literal|verbatim)\b")
                .expect("heading disclosure")
                .is_match(heading)
                .then_some("says it is a paraphrase or restatement, not the verbatim posting")
        })
}

fn non_content_markers() -> &'static [(&'static str, &'static str)] {
    &[
        (
            r"(?i)(?:Workday is currently unavailable|We are experiencing a service interruption|your service will be restored as quickly as possible)",
            "looks like a service interruption, not a posting",
        ),
        (
            r"(?i)(sign in to view this job|join linkedin to see who you know at|please log in to continue|sign in to continue)",
            "looks like a sign-in/login wall, not a posting",
        ),
        (
            r"(?i)(404\s*(?:error|not found)|page not found|this job posting is no longer available)",
            "looks like a 404 / page-not-found shell, not a posting",
        ),
        (
            r"(?i)(subscribe to continue reading|this content is for subscribers)",
            "looks like a paywall/subscription interstitial, not a posting",
        ),
        (
            r"(?i)(please enable javascript|this site requires javascript|<noscript)",
            "looks like a \"please enable JavaScript\" shell, not a posting",
        ),
        (
            r"(?im)(\(paraphras(?:e|ed)\b[^)\n]*\)\s*(?::|$)|\b(?:what follows|the following|(?:the )?(?:text|passages?|content) below|this(?: (?:description|section|posting|text|summary|document))?) (?:is|are) (?:a |an )?(?:(?:close|detailed|faithful|complete|non-fabricated|full|accurate)[ ,]+)*(?:paraphrase|paraphrased|restatement|restated)\b|\bthis section restates\b|\bthis (?:description|section|posting|text|summary|document) (?:was|has been|is) (?:paraphrased|restated)\b|^[\s*_>#-]*(?:paraphrased|restated) (?:from|version)\b|[—–-]\s*paraphras(?:e|ed)\s*$|\b(?:what follows|the following|(?:the )?(?:text|passages?|content) below|this (?:is|description|section|posting|text|summary|document))[^.\n]{0,60}?\bnot (?:a |the )?(?:literal|verbatim) (?:copy|quote|text|reproduction|archive|posting)\b|\bparaphrase,? not (?:a |the )?(?:literal|verbatim)\b|\b(?:tool|fetcher|evaluator|scraper)\b[^.\n]{0,30}?\b(?:could|would|did|can) ?not (?:be )?(?:reproduc|quot|return|captur|copi)\w*[^.\n]{0,40}\b(?:literal|verbatim)\b)",
            "says it is a paraphrase or restatement, not the verbatim posting",
        ),
        (
            r"(?i)(checking your browser before accessing|verify(?:ing)? (?:that )?you are (?:a )?human|please stand by,? while we (?:are )?check(?:ing)? your browser|cloudflare ray id|captcha verification required to continue)",
            "looks like a bot-verification/challenge page, not a posting",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "career-ops-jd-archive-unit-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ac_323_parses_report_filenames_and_excludes_reserved_files() {
        let meta = parse_report_filename("042-confidential-hays-2026-01-15.md").unwrap();
        assert_eq!(meta.number, 42);
        assert_eq!(
            content_company_slug("042-confidential-hays-2026-01-15.md", meta),
            "confidential-hays"
        );
        assert!(parse_report_filename("042-acme-2026-1-15.md").is_none());
        assert!(is_reserved_report("042-RESERVED.md"));
        assert!(!is_reserved_report("042-reserved-2026-01-15.md"));
    }

    #[test]
    fn ac_323_checks_known_section_boundaries_comments_and_non_content_markers() {
        let placeholders = HashSet::from([normalize_placeholder(ENGLISH_PLACEHOLDER)]);
        let valid = format!(
            "## Job Description (archived verbatim)\n\n{}\n\n## Responsibilities\nNested JD heading stays.\n\n## Machine Summary\nSummary.",
            "We are looking for a Senior Widget Engineer to join our growing platform team."
        );
        assert!(has_embedded_jd_archive(&valid, &placeholders));
        assert!(!has_embedded_jd_archive(
            "## Job Description\n<!--<!---->-->\nTBD\n## Machine Summary\n",
            &placeholders
        ));
        let login = "## Job Description\nSign in to view this job and join LinkedIn to see who you know at Acme.\n";
        assert!(!has_embedded_jd_archive(login, &placeholders));
        assert_eq!(
            detect_jd_section_marker(login, &placeholders),
            Some("looks like a sign-in/login wall, not a posting")
        );
        assert_eq!(
            detect_jd_section_marker(
                "## Job Description (paraphrase, not verbatim)\n\nThis was an accurate paraphrase of the posting and is not the literal text.",
                &placeholders,
            ),
            Some("says it is a paraphrase or restatement, not the verbatim posting")
        );
        assert!(is_path_only_pointer(
            "Posted: 2026-01-01\nSee jds/042-acme-2026-01-01.pdf for the full archive (archive-posting.mjs --report=42)."
        ));
        assert!(!has_embedded_jd_archive(
            "## Job Description\n---\n{the JD text from jds/acme.md pasted here verbatim}\n---",
            &placeholders,
        ));
    }

    #[test]
    fn ac_323_resolves_report_captures_by_number_and_company_slug() {
        let root = TempRoot::new();
        let jds = root.0.join("jds");
        fs::create_dir_all(&jds).unwrap();
        fs::write(jds.join("042-2026-01-20_acme-engineer.pdf"), b"capture").unwrap();
        assert!(find_capture_for_report(&jds, 42, "acme"));
        assert!(!find_capture_for_report(&jds, 42, "globex"));
        assert!(!find_capture_for_report(&jds, 4, "acme"));
    }

    #[test]
    fn ac_323_extracts_report_numbers_and_capture_links_without_path_escape() {
        assert_eq!(
            tracker_report_numbers("[042](../reports/042-acme-2026-01-15.md)", ""),
            [42]
        );
        assert_eq!(
            tracker_report_numbers("-", "Report: [42](reports/042-acme-2026-01-15.md)"),
            [42]
        );
        assert_eq!(
            first_capture_link("See jds/free-name.pdf for the full archive"),
            Some("jds/free-name.pdf".to_owned())
        );
        assert!(first_capture_link("jds/../../outside.pdf").is_some());
    }

    #[test]
    fn ac_323_collects_localized_placeholders_from_code_root_modes() {
        let root = TempRoot::new();
        let locale = root.0.join("modes/zh");
        fs::create_dir_all(&locale).unwrap();
        fs::write(
            locale.join("oferta.md"),
            "## Job Description (archived verbatim)\n（职位描述全文，逐字粘贴——见下方要求）\n",
        )
        .unwrap();
        let placeholders = collect_template_placeholders(&root.0.join("modes"));
        assert!(!has_embedded_jd_archive(
            "## Job Description (archived verbatim)\nPosted: 2026-12-01\n（职位描述全文，\n逐字粘贴——见下方要求）\n",
            &placeholders,
        ));
    }
}
