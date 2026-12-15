use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::Path,
    sync::OnceLock,
};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::Request,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Datelike, Local, NaiveDate};
use regex::Regex;
use serde_json::{Map, Value, json};
use serde_yaml_ng::Value as YamlValue;

use crate::{
    AppState, followups,
    profile::{self, parse_yaml},
    storage::decode_utf8_lossy,
    tracker::{self, Application},
};

const CANONICAL_STATUSES: [&str; 11] = [
    "Evaluated",
    "Speculative",
    "Applied",
    "Responded",
    "Assessment",
    "Interview",
    "Offer",
    "Hired",
    "Rejected",
    "Discarded",
    "SKIP",
];
const ACTIVE_STATUSES: [&str; 5] = ["Applied", "Responded", "Assessment", "Interview", "Offer"];
const PURSUED_STATUSES: [&str; 7] = [
    "Applied",
    "Responded",
    "Assessment",
    "Interview",
    "Offer",
    "Hired",
    "Rejected",
];
const OBSERVATIONAL_STATUSES: [&str; 8] = [
    "skipped_title",
    "skipped_location",
    "skipped_age",
    "skipped_no_apply_control",
    "skipped_content",
    "skipped_visa",
    "skipped_country_eligibility",
    "skipped_experience",
];
const HEALTH_STATUSES: [&str; 11] = [
    "reachable",
    "empty",
    "slug_gone",
    "network",
    "auth",
    "server",
    "unknown",
    "rate_limit",
    "rate_limited",
    "unverified_zero",
    "partial",
];

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return unavailable();
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let status_log_file = tracker_file
        .parent()
        .unwrap_or(data_root)
        .join("status-log.tsv");
    let scan_history_file = data_root.join("data/scan-history.tsv");
    let followups_file = data_root.join("data/follow-ups.md");
    let portals_file = data_root.join("portals.yml");
    let scan_runs_file = data_root.join("data/scan-runs.tsv");
    let portal_health_file = data_root.join("data/portal-health.tsv");
    let files = [
        (&tracker_file, 0),
        (&scan_history_file, 1),
        (&followups_file, 2),
        (&portals_file, 3),
        (&scan_runs_file, 4),
        (&portal_health_file, 5),
        (&status_log_file, 6),
    ];
    let mut contents: [Option<String>; 7] = Default::default();
    for (path, index) in files {
        match read_optional(path) {
            Ok(content) => contents[index] = content,
            Err(_) => return unavailable(),
        }
    }

    let generated_at = local_today();
    let source_flags = json!({
        "tracker": contents[0].as_ref().is_some_and(|text| !text.is_empty()),
        "scanHistory": contents[1].as_ref().is_some_and(|text| !text.is_empty()),
        "followups": contents[2].as_ref().is_some_and(|text| !text.is_empty()),
        "portals": contents[3].as_ref().is_some_and(|text| !text.is_empty()),
        "scanRuns": contents[4].as_ref().is_some_and(|text| !text.is_empty()),
        "portalHealth": contents[5].as_ref().is_some_and(|text| !text.is_empty()),
        "statusLog": contents[6].as_ref().is_some_and(|text| !text.is_empty()),
    });
    let aliases = followups::load_state_aliases(code_root);
    let tracker_rollup = contents[0]
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(|text| tracker_stats(text, data_root, code_root, &aliases));
    let scan = contents[1]
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(scan_stats);
    let portal_yaml = contents[3].as_deref().filter(|text| !text.is_empty());
    let portal_health = contents[5].as_deref().filter(|text| !text.is_empty());
    let portals = portal_yaml
        .map(|yaml| portal_stats(yaml, scan.as_ref(), contents[1].as_deref(), portal_health));
    let runs = contents[4]
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(run_stats);
    let today = Local::now().date_naive();
    let mut tracker_value = tracker_rollup.as_ref().map(|rollup| rollup.value.clone());
    if let (Some(rollup), Some(value)) = (tracker_rollup.as_ref(), tracker_value.as_mut()) {
        let cold = cold_apps(
            &state,
            data_root,
            code_root,
            &rollup.applications,
            &aliases,
            today,
        );
        let mut active_cold = 0_u64;
        for (number, status) in &rollup.status_by_num {
            if ACTIVE_STATUSES.contains(&status.as_str()) && cold.contains(&(*number as i64)) {
                active_cold += 1;
            }
        }
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "activeAppsLive".to_owned(),
                json!(rollup.active_apps - active_cold),
            );
            object.insert("activeAppsCold".to_owned(), json!(active_cold));
        }
    }

    let funnel = tracker_rollup.as_ref().map(|rollup| {
        match contents[6].as_deref().filter(|text| !text.is_empty()) {
            Some(status_log) => funnel_with_history(&rollup.status_by_num, status_log),
            None => funnel_snapshot(&rollup.status_counts),
        }
    });
    let followup_value = match (contents[2].as_deref(), tracker_rollup.as_ref()) {
        (Some(text), Some(rollup)) if !text.is_empty() => {
            Some(followup_stats(text, &rollup.status_by_num))
        }
        _ => None,
    };

    let mut stats = json!({
        "metadata": {
            "generatedAt": generated_at,
            "sources": source_flags,
        },
        "tracker": tracker_value,
        "funnel": funnel,
        "scan": scan,
        "portals": portals,
        "followups": followup_value,
        "runs": runs,
    });
    if wants_prune(request.uri().query()) {
        let recommendations = portal_yaml.map_or(Value::Null, |portals_yaml| {
            portal_recommendations(
                portals_yaml,
                contents[1].as_deref(),
                contents[5].as_deref(),
                Local::now().timestamp_millis(),
            )
        });
        stats["portalRecommendations"] = recommendations;
    }

    Json(json!({"available": true, "stats": stats})).into_response()
}

fn unavailable() -> Response {
    Json(json!({"available": false, "stats": null})).into_response()
}

fn read_optional(path: &Path) -> Result<Option<String>, std::io::Error> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(decode_utf8_lossy(&bytes))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn local_today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

struct TrackerRollup {
    value: Value,
    status_counts: HashMap<String, u64>,
    status_by_num: HashMap<u64, String>,
    applications: Vec<Application>,
    active_apps: u64,
}

fn tracker_stats(
    content: &str,
    data_root: &Path,
    code_root: &Path,
    aliases: &HashMap<String, String>,
) -> TrackerRollup {
    let applications = tracker::parse_applications(content, data_root, code_root);
    let mut status_counts = CANONICAL_STATUSES
        .iter()
        .map(|status| ((*status).to_owned(), 0_u64))
        .collect::<HashMap<_, _>>();
    let mut status_by_num = HashMap::new();
    let mut total = 0_u64;
    let mut score_sum = 0.0;
    let mut score_count = 0_u64;
    let mut top_score: f64 = 0.0;
    let mut with_pdf = 0_u64;
    let mut with_report = 0_u64;
    let mut active_apps = 0_u64;
    let mut pursued_sum = 0.0;
    let mut pursued_count = 0_u64;

    for application in &applications {
        total += 1;
        let status = canonical_status(&application.status, aliases);
        *status_counts.entry(status.clone()).or_default() += 1;
        if ACTIVE_STATUSES.contains(&status.as_str()) {
            active_apps += 1;
        }
        if let Ok(number) = application.n.parse::<u64>() {
            status_by_num.insert(number, status.clone());
        }
        if let Some(score) = parse_score(&application.score)
            && score > 0.0
        {
            score_sum += score;
            score_count += 1;
            top_score = top_score.max(score);
            if PURSUED_STATUSES.contains(&status.as_str()) {
                pursued_sum += score;
                pursued_count += 1;
            }
        }
        if application.pdf.contains('✅') {
            with_pdf += 1;
        }
        if markdown_link_regex().is_match(&application.report) {
            with_report += 1;
        }
    }

    let mut by_status = Map::new();
    for status in CANONICAL_STATUSES {
        by_status.insert(status.to_owned(), json!(status_counts[status]));
    }
    if let Some(unknown) = status_counts.get("Unknown")
        && *unknown > 0
    {
        by_status.insert("Unknown".to_owned(), json!(unknown));
    }
    let value = json!({
        "total": total,
        "byStatus": by_status,
        "avgScore": (score_count > 0).then(|| round1(score_sum / score_count as f64)),
        "avgScoreApplied": (pursued_count > 0).then(|| round1(pursued_sum / pursued_count as f64)),
        "topScore": (top_score > 0.0).then_some(top_score),
        "pdfPct": percentage(with_pdf, total),
        "reportPct": percentage(with_report, total),
        "activeApps": active_apps,
    });
    TrackerRollup {
        value,
        status_counts,
        status_by_num,
        applications,
        active_apps,
    }
}

fn canonical_status(raw: &str, aliases: &HashMap<String, String>) -> String {
    let normalized = followups::normalize_status(raw, aliases);
    if normalized == "skip" {
        return "SKIP".to_owned();
    }
    CANONICAL_STATUSES
        .iter()
        .find(|status| status.eq_ignore_ascii_case(&normalized))
        .map_or_else(|| "Unknown".to_owned(), |status| (*status).to_owned())
}

fn parse_score(raw: &str) -> Option<f64> {
    let value = raw.replace('*', "");
    let captures = score_regex().captures(&value)?;
    captures.get(1)?.as_str().parse::<f64>().ok()
}

fn score_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"^\s*([+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?)")
            .expect("valid score prefix regex")
    })
}

fn markdown_link_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"\[.*\]\(.*\)").expect("valid markdown link regex"))
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn percentage(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        round1(part as f64 / total as f64 * 100.0)
    }
}

fn cold_apps(
    state: &AppState,
    data_root: &Path,
    code_root: &Path,
    applications: &[Application],
    aliases: &HashMap<String, String>,
    today: NaiveDate,
) -> HashSet<i64> {
    let profile_file = profile::profile_path(data_root, state.profile_override.as_deref());
    let profile_doc = followups::read_profile_best_effort(&profile_file);
    let (cadence, _) = followups::cadence_from_profile(profile_doc.as_ref());
    let followups_text = read_optional(&data_root.join("data/follow-ups.md"))
        .ok()
        .flatten()
        .unwrap_or_default();
    let _ = code_root;
    followups::cold_application_numbers(applications, &followups_text, &cadence, aliases, today)
}

fn funnel_snapshot(counts: &HashMap<String, u64>) -> Value {
    let count = |status: &str| counts.get(status).copied().unwrap_or(0);
    let applied = count("Applied")
        + count("Responded")
        + count("Assessment")
        + count("Interview")
        + count("Offer")
        + count("Hired")
        + count("Rejected");
    let responded = count("Responded")
        + count("Assessment")
        + count("Interview")
        + count("Offer")
        + count("Hired")
        + count("Rejected");
    let interview = count("Interview") + count("Offer") + count("Hired");
    let offer = count("Offer") + count("Hired");
    funnel_value(applied, responded, interview, offer, None)
}

#[derive(Clone)]
struct StatusEvent {
    from: String,
    to: String,
}

fn parse_status_events(content: &str) -> HashMap<u64, Vec<StatusEvent>> {
    let mut events: HashMap<u64, Vec<StatusEvent>> = HashMap::new();
    let mut retracted: HashMap<u64, HashSet<String>> = HashMap::new();
    for line in content.replace('\r', "").split('\n') {
        let cells = line.split('\t').map(str::trim).collect::<Vec<_>>();
        if cells.len() < 4
            || !cells[0].bytes().all(|byte| byte.is_ascii_digit())
            || cells[0].is_empty()
            || cells[1].is_empty()
            || cells[2].is_empty()
            || cells[3].is_empty()
        {
            continue;
        }
        let Ok(number) = cells[0].parse::<u64>() else {
            continue;
        };
        if cells[3] == "-" {
            if let Some(dropped) = events.entry(number).or_default().pop() {
                retracted
                    .entry(number)
                    .or_default()
                    .insert(dropped.to.to_uppercase());
            }
            continue;
        }
        let stale = retracted.remove(&number).unwrap_or_default();
        let from = if stale.contains(&cells[2].to_uppercase()) {
            "-".to_owned()
        } else {
            cells[2].to_owned()
        };
        let event = StatusEvent {
            from,
            to: cells[3].to_owned(),
        };
        let list = events.entry(number).or_default();
        if cells.get(4) == Some(&"correction")
            && let Some(index) = list.iter().rposition(|previous| previous.to == event.to)
        {
            list[index] = event;
        } else {
            list.push(event);
        }
    }
    events
}

fn funnel_with_history(statuses: &HashMap<u64, String>, content: &str) -> Value {
    let mut reached = HashMap::new();
    for (number, status) in statuses {
        if status != "SKIP" {
            reached.insert(*number, status_rank(status));
        }
    }
    let events = parse_status_events(content);
    for (number, rows) in events {
        let Some(rank) = reached.get_mut(&number) else {
            continue;
        };
        for row in rows {
            *rank = (*rank)
                .max(status_rank(&row.from))
                .max(status_rank(&row.to));
        }
    }
    let applied = reached.values().filter(|rank| **rank >= 1).count() as u64;
    let responded = reached.values().filter(|rank| **rank >= 2).count() as u64;
    let interview = reached.values().filter(|rank| **rank >= 4).count() as u64;
    let offer = reached.values().filter(|rank| **rank >= 5).count() as u64;
    funnel_value(applied, responded, interview, offer, Some("ledger"))
}

fn status_rank(status: &str) -> u8 {
    match status.trim().to_uppercase().as_str() {
        "APPLIED" => 1,
        "RESPONDED" | "REJECTED" => 2,
        "ASSESSMENT" => 3,
        "INTERVIEW" => 4,
        "OFFER" => 5,
        "HIRED" => 6,
        _ => 0,
    }
}

fn funnel_value(
    applied: u64,
    responded: u64,
    interview: u64,
    offer: u64,
    basis: Option<&str>,
) -> Value {
    let mut value = json!({
        "everApplied": applied,
        "everResponded": responded,
        "everInterview": interview,
        "everOffer": offer,
        "responseRate": percentage(responded, applied),
        "interviewRate": percentage(interview, applied),
        "offerRate": percentage(offer, applied),
        "smallSample": applied < 10,
    });
    if let Some(basis) = basis {
        value["basis"] = json!(basis);
    }
    value
}

fn scan_stats(content: &str) -> Value {
    let mut by_portal: HashMap<String, u64> = HashMap::new();
    let mut by_status: HashMap<String, u64> = HashMap::new();
    let mut companies = HashSet::new();
    let mut week_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut total_recorded = 0_u64;
    let mut added = 0_u64;
    let mut first_seen: Option<String> = None;
    let mut last_seen: Option<String> = None;

    for line in content.replace('\r', "").split('\n') {
        if line.is_empty() {
            continue;
        }
        let cells = scan_cells(line);
        let url = cell(&cells, 0);
        if url == "url" || !url.starts_with("http://") && !url.starts_with("https://") {
            continue;
        }
        total_recorded += 1;
        let date = cell(&cells, 1);
        let portal = cell(&cells, 2);
        let company = cell(&cells, 4);
        let status_raw = cell(&cells, 5);
        let status = if status_raw.trim().is_empty() {
            "added"
        } else {
            status_raw.trim()
        };
        *by_status.entry(status.to_owned()).or_default() += 1;
        if !portal.is_empty() {
            *by_portal.entry(portal.to_owned()).or_default() += 1;
        }
        if !company.is_empty() {
            companies.insert(company.to_lowercase());
        }
        if status == "added" {
            added += 1;
            if let Some(week) = iso_week(date) {
                *week_counts.entry(week).or_default() += 1;
            }
        }
        if is_day_syntax(date) {
            let date = date.to_owned();
            if first_seen.as_ref().is_none_or(|current| &date < current) {
                first_seen = Some(date.clone());
            }
            if last_seen.as_ref().is_none_or(|current| &date > current) {
                last_seen = Some(date);
            }
        }
    }
    let added_per_week = week_counts
        .into_iter()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|(week, count)| json!({"week":week,"count":count}))
        .collect::<Vec<_>>();
    json!({
        "totalRecorded": total_recorded,
        "added": added,
        "byStatus": string_counts(&by_status),
        "byPortal": string_counts(&by_portal),
        "distinctCompanies": companies.len(),
        "firstSeen": first_seen,
        "lastSeen": last_seen,
        "addedPerWeek": added_per_week,
    })
}

fn scan_cells(line: &str) -> Vec<String> {
    line.split('\t').map(unescape_formula_cell).collect()
}

fn cell(cells: &[String], index: usize) -> &str {
    cells.get(index).map_or("", String::as_str)
}

fn unescape_formula_cell(raw: &str) -> String {
    let apostrophes = raw.bytes().take_while(|byte| *byte == b'\'').count();
    if raw
        .as_bytes()
        .get(apostrophes)
        .is_some_and(|byte| matches!(byte, b'=' | b'+' | b'-' | b'@'))
    {
        raw[1..].to_owned()
    } else {
        raw.to_owned()
    }
}

fn string_counts(counts: &HashMap<String, u64>) -> Map<String, Value> {
    counts
        .iter()
        .map(|(key, value)| (key.clone(), json!(value)))
        .collect()
}

fn is_day_syntax(value: &str) -> bool {
    value.len() == 10
        && value.as_bytes().get(4) == Some(&b'-')
        && value.as_bytes().get(7) == Some(&b'-')
        && value
            .bytes()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
}

fn iso_week(value: &str) -> Option<String> {
    if !is_day_syntax(value) {
        return None;
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    let week = date.iso_week();
    Some(format!("{:04}-W{:02}", week.year(), week.week()))
}

fn run_stats(content: &str) -> Option<Value> {
    let content = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace('\r', "");
    let lines = content
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    if lines.len() < 2 {
        return None;
    }
    let header = lines[0].split('\t').collect::<Vec<_>>();
    let mut indexes = HashMap::new();
    for (index, name) in header.iter().enumerate() {
        indexes.insert(*name, index);
    }
    let &timestamp_index = indexes.get("timestamp")?;
    let &found_index = indexes.get("found")?;
    let filter_indexes = header
        .iter()
        .enumerate()
        .filter_map(|(index, name)| name.starts_with("filtered_").then_some(index))
        .collect::<Vec<_>>();
    let mut drifted_rows = 0_u64;
    let mut rows = Vec::new();
    for line in lines.iter().skip(1) {
        let columns = line.split('\t').collect::<Vec<_>>();
        if columns.len() > header.len() {
            drifted_rows += 1;
            continue;
        }
        if columns.len() < header.len() {
            continue;
        }
        let timestamp = columns[timestamp_index];
        if !timestamp_prefix(timestamp) {
            continue;
        }
        let Some(date) = timestamp.get(..10) else {
            continue;
        };
        let status = indexes
            .get("status")
            .map(|index| columns[*index])
            .unwrap_or("completed");
        let filtered = filter_indexes
            .iter()
            .map(|index| js_number(columns[*index]))
            .sum::<f64>();
        rows.push(RunRow {
            date: date.to_owned(),
            status: status.to_owned(),
            found: js_number(columns[found_index]),
            filtered,
            new_added: indexes
                .get("new_added")
                .map(|index| js_number(columns[*index]))
                .unwrap_or(0.0),
        });
    }
    if rows.is_empty() {
        return (drifted_rows > 0).then(|| {
            json!({
                "totalRuns": 0,
                "driftedRows": drifted_rows,
                "failedRuns": 0,
                "lastRunDate": null,
                "avgFoundPerRun": 0,
                "avgNewPerRun": 0,
                "filterRemovalPct": 0,
            })
        });
    }
    let completed = rows
        .iter()
        .filter(|row| row.status == "completed")
        .collect::<Vec<_>>();
    let found_sum = completed.iter().map(|row| row.found).sum::<f64>();
    let filtered_sum = completed.iter().map(|row| row.filtered).sum::<f64>();
    let added_sum = completed.iter().map(|row| row.new_added).sum::<f64>();
    let last_run_date = rows.iter().map(|row| row.date.as_str()).max().unwrap_or("");
    Some(json!({
        "totalRuns": rows.len(),
        "driftedRows": drifted_rows,
        "failedRuns": rows.len() - completed.len(),
        "lastRunDate": last_run_date,
        "avgFoundPerRun": if completed.is_empty() {0.0} else {round1(found_sum / completed.len() as f64)},
        "avgNewPerRun": if completed.is_empty() {0.0} else {round1(added_sum / completed.len() as f64)},
        "filterRemovalPct": if found_sum > 0.0 {round1(filtered_sum / found_sum * 100.0)} else {0.0},
    }))
}

struct RunRow {
    date: String,
    status: String,
    found: f64,
    filtered: f64,
    new_added: f64,
}

fn timestamp_prefix(value: &str) -> bool {
    value.get(..10).is_some_and(is_day_syntax)
}

fn js_number(value: &str) -> f64 {
    if value.trim().is_empty() {
        return 0.0;
    }
    value.trim().parse::<f64>().unwrap_or(0.0)
}

fn portal_stats(
    content: &str,
    scan: Option<&Value>,
    scan_content: Option<&str>,
    health_content: Option<&str>,
) -> Option<Value> {
    let yaml = parse_yaml(content).ok()?;
    let companies = yaml_sequence(yaml_get(Some(&yaml), "tracked_companies"));
    let boards = yaml_sequence(yaml_get(Some(&yaml), "job_boards"));
    let enabled_names = companies
        .iter()
        .filter(|company| {
            !matches!(
                yaml_get(Some(company), "enabled"),
                Some(YamlValue::Bool(false))
            )
        })
        .filter_map(|company| {
            let name = yaml_get(Some(company), "name")?;
            yaml_truthy(name).then(|| yaml_to_string(name).to_lowercase())
        })
        .filter(|name| !name.is_empty())
        .collect::<HashSet<_>>();
    let producing = scan_content
        .filter(|text| !text.is_empty())
        .map(scan_company_names)
        .unwrap_or_default();
    let producing_companies = enabled_names.intersection(&producing).count() as u64;
    let active_portals = scan
        .and_then(|value| value.get("byPortal"))
        .and_then(Value::as_object)
        .map_or(0, |portals| portals.len());
    let persistently_dead = health_content.map_or(0, |text| portal_dead_streaks(&yaml, text));
    Some(json!({
        "configuredCompanies": companies.len(),
        "enabledCompanies": enabled_names.len(),
        "configuredBoards": boards.len(),
        "activePortals": active_portals,
        "producingCompanies": producing_companies,
        "producingPct": percentage(producing_companies, enabled_names.len() as u64),
        "persistentlyDead": persistently_dead,
    }))
}

fn portal_dead_streaks(config: &YamlValue, content: &str) -> u64 {
    let mut streaks: HashMap<String, u64> = HashMap::new();
    let mut last_probed: HashMap<String, i64> = HashMap::new();
    let mut newest_probe = 0_i64;
    for line in content.split('\n').skip(1) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts = line.split('\t').collect::<Vec<_>>();
        if parts.len() < 3 {
            continue;
        }
        let company = parts[1].to_owned();
        let status = parts[2];
        let streak = streaks.entry(company.clone()).or_default();
        if matches!(status, "reachable" | "empty" | "partial") {
            *streak = 0;
        } else {
            *streak += 1;
        }
        if let Some(timestamp) = parse_timestamp(parts[0]) {
            last_probed
                .entry(company)
                .and_modify(|previous| *previous = (*previous).max(timestamp))
                .or_insert(timestamp);
            newest_probe = newest_probe.max(timestamp);
        }
    }
    let companies = yaml_sequence(yaml_get(Some(config), "tracked_companies"));
    let configured = companies
        .iter()
        .filter(|company| {
            !matches!(
                yaml_get(Some(company), "enabled"),
                Some(YamlValue::Bool(false))
            )
        })
        .filter_map(|company| yaml_get(Some(company), "name"))
        .filter(|name| yaml_truthy(name))
        .map(|name| yaml_to_string(name).to_lowercase())
        .filter(|name| !name.is_empty())
        .collect::<HashSet<_>>();
    let stale_days = yaml_number(yaml_get(Some(config), "portal_health_stale_days"))
        .filter(|value| *value != 0.0 && !value.is_nan())
        .unwrap_or(14.0);
    let threshold = yaml_number(yaml_get(Some(config), "portal_health_threshold"))
        .filter(|value| *value != 0.0 && !value.is_nan())
        .unwrap_or(3.0);
    streaks
        .into_iter()
        .filter(|(company, streak)| {
            if (*streak as f64) < threshold || !configured.contains(&company.to_lowercase()) {
                return false;
            }
            let seen = last_probed.get(company).copied().unwrap_or(0);
            !(newest_probe > 0
                && seen > 0
                && (newest_probe - seen) as f64 > stale_days * 86_400_000.0)
        })
        .count() as u64
}

fn scan_company_names(content: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    for line in content.replace('\r', "").split('\n') {
        let cells = scan_cells(line);
        let url = cell(&cells, 0);
        let status = cell(&cells, 5).trim();
        let company = cell(&cells, 4).trim();
        if (url.starts_with("http://") || url.starts_with("https://"))
            && !OBSERVATIONAL_STATUSES.contains(&status)
            && !company.is_empty()
        {
            names.insert(company.to_lowercase());
        }
    }
    names
}

fn portal_recommendations(
    portals_content: &str,
    scan_content: Option<&str>,
    health_content: Option<&str>,
    now: i64,
) -> Value {
    let Ok(config) = parse_yaml(portals_content) else {
        return Value::Null;
    };
    let quiet_days = positive_yaml_number(yaml_get(Some(&config), "portal_prune_quiet_days"), 30);
    let threshold = positive_yaml_number(yaml_get(Some(&config), "portal_health_threshold"), 3);
    let cutoff = now - quiet_days as i64 * 86_400_000;
    let produced = scan_content.map(scan_company_names).unwrap_or_default();
    let mut last_match = HashMap::new();
    if let Some(scan) = scan_content {
        for line in scan.split('\n') {
            let cells = scan_cells(line.trim_end());
            let url = cell(&cells, 0);
            let date = cell(&cells, 1);
            let company = cell(&cells, 4).trim();
            let status = cell(&cells, 5).trim();
            if !(url.starts_with("http://") || url.starts_with("https://"))
                || !valid_timestamp(date, now)
                || company.is_empty()
                || OBSERVATIONAL_STATUSES.contains(&status)
            {
                continue;
            }
            let key = company.to_lowercase();
            last_match
                .entry(key)
                .and_modify(|previous: &mut String| {
                    if date > previous.as_str() {
                        *previous = date.to_owned();
                    }
                })
                .or_insert_with(|| date.to_owned());
        }
    }

    let mut health: HashMap<String, HealthSummary> = HashMap::new();
    if let Some(health_text) = health_content {
        let mut rows = Vec::new();
        for line in health_text.split('\n') {
            let parts = line.trim_end().split('\t').collect::<Vec<_>>();
            if parts.len() < 3
                || !valid_timestamp(parts[0], now)
                || parts[1].is_empty()
                || !HEALTH_STATUSES.contains(&parts[2])
            {
                continue;
            }
            rows.push((
                parts[0].to_owned(),
                parts[1].to_owned(),
                parts[2].to_owned(),
            ));
        }
        rows.sort_by(|left, right| {
            parse_timestamp(&left.0)
                .unwrap_or(0)
                .cmp(&parse_timestamp(&right.0).unwrap_or(0))
        });
        for (date, company, status) in rows {
            let key = company.to_lowercase();
            let entry = health.entry(key).or_insert_with(|| HealthSummary {
                first_observed: date.clone(),
                last_observed: date.clone(),
                streak: 0,
                status: status.clone(),
            });
            if date < entry.first_observed {
                entry.first_observed = date.clone();
            }
            entry.last_observed = date;
            entry.status = status.clone();
            entry.streak = if matches!(status.as_str(), "reachable" | "empty" | "partial") {
                0
            } else {
                entry.streak + 1
            };
        }
    }

    let mut never_produced = Vec::new();
    let mut rotted = Vec::new();
    let mut healthy_but_quiet = Vec::new();
    if scan_content.is_none() {
        return json!({
            "quietDays": quiet_days,
            "failureThreshold": threshold,
            "neverProduced": never_produced,
            "rotted": rotted,
            "healthyButQuiet": healthy_but_quiet,
        });
    }
    let mut seen = HashSet::new();
    for company in yaml_sequence(yaml_get(Some(&config), "tracked_companies")) {
        let Some(name) = yaml_get(Some(company), "name") else {
            continue;
        };
        if !yaml_truthy(name)
            || matches!(
                yaml_get(Some(company), "enabled"),
                Some(YamlValue::Bool(false))
            )
            || yaml_get(Some(company), "scan_method")
                .is_some_and(|value| yaml_to_string(value) == "websearch")
        {
            continue;
        }
        let company_name = yaml_to_string(name);
        let key = company_name.to_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        let Some(summary) = health.get(&key) else {
            continue;
        };
        let Some(last_observed) = parse_timestamp(&summary.last_observed) else {
            continue;
        };
        if last_observed < cutoff {
            continue;
        }
        let last_produced = last_match.get(&key).cloned();
        let mut row = json!({
            "company": company_name,
            "firstObserved": summary.first_observed,
            "lastObserved": summary.last_observed,
            "streak": summary.streak,
            "status": summary.status,
            "lastProduced": last_produced,
        });
        if produced.contains(&key) && summary.streak >= threshold {
            let recommendation = if matches!(summary.status.as_str(), "rate_limit" | "rate_limited")
            {
                "Retry later or reduce request frequency before considering removal; a rate limit does not prove the slug is wrong."
            } else {
                "Verify reachability and find the current ATS slug before considering removal; failures do not prove closure."
            };
            row["recommendation"] = json!(recommendation);
            rotted.push(row);
        } else if !produced.contains(&key) {
            if parse_timestamp(&summary.first_observed).is_some_and(|date| date <= cutoff) {
                row["recommendation"] = json!(
                    "Review title_filter and company-name matching before considering removal; no recorded matches does not prove a dead board."
                );
                never_produced.push(row);
            }
        } else if let Some(last_produced) = last_produced
            && parse_timestamp(&last_produced).is_some_and(|date| date <= cutoff)
            && summary.streak == 0
        {
            row["recommendation"] =
                json!("Keep monitoring: recently reachable, with no recent recorded matches.");
            healthy_but_quiet.push(row);
        }
    }
    json!({
        "quietDays": quiet_days,
        "failureThreshold": threshold,
        "neverProduced": never_produced,
        "rotted": rotted,
        "healthyButQuiet": healthy_but_quiet,
    })
}

struct HealthSummary {
    first_observed: String,
    last_observed: String,
    streak: u64,
    status: String,
}

fn followup_stats(content: &str, tracker_statuses: &HashMap<u64, String>) -> Value {
    let counts = followups::followup_counts_by_app_num(content);
    let total_followups = counts.values().sum::<usize>();
    let applied_without_followup = tracker_statuses
        .iter()
        .filter(|(number, status)| {
            status.as_str() == "Applied" && !counts.contains_key(&(**number as i64))
        })
        .count();
    let apps_with_followups = counts.len();
    json!({
        "totalFollowups": total_followups,
        "appsWithFollowups": apps_with_followups,
        "appliedWithoutFollowup": applied_without_followup,
        "avgPerApp": if apps_with_followups == 0 {0.0} else {round1(total_followups as f64 / apps_with_followups as f64)},
    })
}

fn yaml_get<'a>(value: Option<&'a YamlValue>, key: &str) -> Option<&'a YamlValue> {
    let YamlValue::Mapping(mapping) = value? else {
        return None;
    };
    mapping.get(YamlValue::String(key.to_owned()))
}

fn yaml_sequence(value: Option<&YamlValue>) -> &[YamlValue] {
    value
        .and_then(YamlValue::as_sequence)
        .map_or(&[], Vec::as_slice)
}

fn yaml_truthy(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null => false,
        YamlValue::Bool(value) => *value,
        YamlValue::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        YamlValue::String(value) => !value.is_empty(),
        YamlValue::Sequence(_) | YamlValue::Mapping(_) | YamlValue::Tagged(_) => true,
    }
}

fn yaml_to_string(value: &YamlValue) -> String {
    match value {
        YamlValue::Null => "null".to_owned(),
        YamlValue::Bool(value) => value.to_string(),
        YamlValue::Number(value) => value.to_string(),
        YamlValue::String(value) => value.clone(),
        YamlValue::Sequence(values) => values
            .iter()
            .map(|value| {
                if matches!(value, YamlValue::Null) {
                    String::new()
                } else {
                    yaml_to_string(value)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        YamlValue::Mapping(_) | YamlValue::Tagged(_) => "[object Object]".to_owned(),
    }
}

fn yaml_number(value: Option<&YamlValue>) -> Option<f64> {
    match value? {
        YamlValue::Number(value) => value.as_f64(),
        YamlValue::String(value) => Some(js_number(value)),
        YamlValue::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        YamlValue::Null => Some(0.0),
        _ => None,
    }
}

fn positive_yaml_number(value: Option<&YamlValue>, fallback: u64) -> u64 {
    yaml_number(value)
        .filter(|value| value.is_finite() && *value > 0.0 && value.fract() == 0.0)
        .and_then(|value| u64::try_from(value as i128).ok())
        .unwrap_or(fallback)
}

fn parse_timestamp(value: &str) -> Option<i64> {
    if is_day_syntax(value) {
        return NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .ok()?
            .and_hms_opt(0, 0, 0)
            .map(|date| date.and_utc().timestamp_millis());
    }
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
}

fn valid_timestamp(value: &str, now: i64) -> bool {
    let exact = is_day_syntax(value) || timestamp_regex().is_match(value);
    exact && parse_timestamp(value).is_some_and(|date| date <= now)
}

fn timestamp_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$")
            .expect("valid UTC timestamp regex")
    })
}

fn wants_prune(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(key, value)| key == "prune" && matches!(value.as_ref(), "1" | "true"))
    })
}
