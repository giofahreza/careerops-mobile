use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

use axum::{
    Json,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{Days, Local, NaiveDate};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::{
    AppState,
    followups_log::followups_file,
    posting_urls::first_markdown_link_target,
    profile::{parse_yaml, profile_path},
    storage::decode_utf8_lossy,
    tracker::{self, Application},
};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) struct Cadence {
    pub(crate) applied_first: u64,
    applied_subsequent: u64,
    applied_max_followups: u64,
    responded_initial: u64,
    responded_subsequent: u64,
    interview_thankyou: u64,
    interview_followups: bool,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            applied_first: 7,
            applied_subsequent: 7,
            applied_max_followups: 2,
            responded_initial: 1,
            responded_subsequent: 3,
            interview_thankyou: 1,
            interview_followups: true,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Followup {
    num: Option<i64>,
    app_num: i64,
    date: String,
    company: String,
    role: String,
    channel: String,
    contact: String,
    notes: String,
}

#[derive(Clone, Debug, Serialize)]
struct Contact {
    name: Option<String>,
    email: Option<String>,
    channel: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    num: i64,
    date: String,
    applied_date: String,
    app_date_source: String,
    company: String,
    via: Option<String>,
    role: String,
    status: String,
    score: String,
    notes: String,
    report_path: Option<String>,
    contacts: Vec<Contact>,
    days_since_application: i64,
    days_since_last_followup: Option<i64>,
    followup_count: usize,
    followups: Vec<Followup>,
    urgency: String,
    next_followup_date: Option<String>,
    next_override: Option<String>,
    days_until_next: Option<i64>,
}

#[derive(Clone)]
struct Pin {
    date: String,
    set_date: String,
}

#[derive(Clone)]
struct Retirement {
    set_date: String,
}

#[derive(Clone)]
struct AppliedDateMatch {
    date: String,
    index: usize,
    end: usize,
    approximate: bool,
}

#[derive(Clone)]
struct Pointer {
    index: usize,
    text: String,
    bracketed: bool,
    group_end: usize,
}

#[derive(Clone)]
struct Clause {
    start: usize,
    end: usize,
    soft_before: bool,
}

#[derive(Clone)]
struct Observation {
    date: String,
    to: String,
    source: String,
    day_math: bool,
}

#[derive(Clone)]
struct ParsedContact {
    value: Contact,
}

pub async fn get(State(state): State<AppState>, request: Request<axum::body::Body>) -> Response {
    let full = request
        .uri()
        .query()
        .map(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .any(|(key, value)| key == "full" && value == "1")
        })
        .unwrap_or(false);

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
    let profile_file = profile_path(data_root, state.profile_override.as_deref());
    let profile = read_profile_best_effort(&profile_file);
    let (cadence, enabled) = cadence_from_profile(profile.as_ref());

    // The disabled result is intentionally independent of tracker availability,
    // matching followup-cadence.mjs's early return before it reads any files.
    if !enabled {
        return project_report(empty_report(cadence, false, local_today()), full);
    }

    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let tracker_text = match read_required_or_missing(&tracker_file) {
        Ok(text) => text,
        Err(read_error) => return error(StatusCode::INTERNAL_SERVER_ERROR, &read_error),
    };
    let applications = tracker::parse_applications(&tracker_text, data_root, code_root);

    let followups_path = match followups_file(&state) {
        Ok(path) => path,
        Err(response) => return response,
    };
    let followups_text = match read_optional(&followups_path) {
        Ok(Some(text)) => text,
        Ok(None) => String::new(),
        Err(read_error) => return error(StatusCode::INTERNAL_SERVER_ERROR, &read_error),
    };
    let status_log_path = tracker_file
        .parent()
        .unwrap_or(data_root)
        .join("status-log.tsv");
    let status_log_text = match read_optional(&status_log_path) {
        Ok(Some(text)) => text,
        Ok(None) => String::new(),
        Err(read_error) => return error(StatusCode::INTERNAL_SERVER_ERROR, &read_error),
    };

    if applications.is_empty() {
        return project_report(empty_report(cadence, true, local_today()), full);
    }

    let state_aliases = load_state_aliases(code_root);
    let applied_on = status_log_applied_dates(&status_log_text, &state_aliases);
    let report = analyze(AnalysisInput {
        applications: &applications,
        followups_text: &followups_text,
        applied_on: &applied_on,
        aliases: &state_aliases,
        cadence: &cadence,
        profile: profile.as_ref(),
        tracker_dir: tracker_file.parent().unwrap_or(data_root),
        data_root,
        today: local_today(),
    });
    project_report(report, full)
}

#[derive(Clone)]
struct Report {
    metadata: Value,
    entries: Vec<Entry>,
    cadence: Cadence,
    enabled: bool,
}

struct AnalysisInput<'a> {
    applications: &'a [Application],
    followups_text: &'a str,
    applied_on: &'a HashMap<i64, String>,
    aliases: &'a HashMap<String, String>,
    cadence: &'a Cadence,
    profile: Option<&'a YamlValue>,
    tracker_dir: &'a Path,
    data_root: &'a Path,
    today: NaiveDate,
}

fn empty_report(cadence: Cadence, enabled: bool, today: NaiveDate) -> Report {
    Report {
        metadata: json!({
            "analysisDate": date_string(today),
            "totalTracked": 0,
            "actionable": 0,
            "overdue": 0,
            "urgent": 0,
            "cold": 0,
            "waiting": 0,
            "retired": 0,
        }),
        entries: Vec::new(),
        cadence,
        enabled,
    }
}

fn project_report(report: Report, full: bool) -> Response {
    let entries: Vec<Value> = report
        .entries
        .iter()
        .map(|entry| serde_json::to_value(entry).expect("entry serializes"))
        .collect();
    let upcoming = select_upcoming(&entries, if full { usize::MAX } else { 8 });
    if full {
        return Json(json!({
            "available": true,
            "metadata": report.metadata,
            "entries": entries,
            "upcoming": upcoming,
            "cadenceConfig": report.cadence,
            "followupsEnabled": report.enabled,
        }))
        .into_response();
    }

    let due = select_due(&entries, 8);
    let next_upcoming = if due.is_empty() {
        upcoming.first().cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Json(json!({
        "available": true,
        "metadata": report.metadata,
        "entries": due,
        "upcoming": upcoming,
        "nextUpcoming": next_upcoming,
        "followupsEnabled": report.enabled,
    }))
    .into_response()
}

fn analyze(input: AnalysisInput<'_>) -> Report {
    let AnalysisInput {
        applications,
        followups_text,
        applied_on,
        aliases,
        cadence,
        profile,
        tracker_dir,
        data_root,
        today,
    } = input;
    let followups = parse_followups(followups_text);
    let redirects = parse_redirects(followups_text);
    let live: HashSet<i64> = applications
        .iter()
        .filter_map(|application| application.n.parse::<i64>().ok())
        .collect();
    let followups_by_app = group_followups(&followups, &redirects, &live);
    let raw_pins = parse_pins(followups_text);
    let raw_retirements = parse_retirements(followups_text);
    let pins = carry_directives(&raw_pins, &redirects, &live);
    let retirements = carry_directives(&raw_retirements, &redirects, &live);
    let self_identities = self_identities(profile);

    let mut entries = Vec::new();
    for application in applications {
        let Some(num) = application.n.parse::<i64>().ok() else {
            continue;
        };
        let status = normalize_status(&application.status, aliases);
        if !matches!(
            status.as_str(),
            "applied" | "responded" | "assessment" | "interview"
        ) {
            continue;
        }
        if status == "interview" && !cadence.interview_followups {
            continue;
        }

        let (applied_date, app_date_source) =
            resolve_applied_date(application, applied_on.get(&num).map(String::as_str));
        let Some(app_date) = parse_date(&applied_date) else {
            continue;
        };
        let days_since_application = (today - app_date).num_days();
        let app_followups = followups_by_app.get(&num).cloned().unwrap_or_default();
        let mut sorted_followups = app_followups;
        sorted_followups.sort_by(|left, right| right.date.cmp(&left.date));
        let last_followup_date = sorted_followups.first().map(|item| item.date.as_str());
        let days_since_last_followup = last_followup_date
            .and_then(parse_date)
            .map(|date| (today - date).num_days());
        let contacts = extract_contacts(&application.notes, &self_identities);
        let has_repliable_contact = contacts.iter().any(|contact| {
            if let Some(email) = contact.email.as_deref() {
                !contains_case_insensitive(email, "no-reply")
                    && !contains_case_insensitive(email, "noreply")
                    && !contains_case_insensitive(email, "donotreply")
            } else {
                contact.name.is_some()
            }
        });
        let mut urgency = compute_urgency(
            &status,
            days_since_application,
            days_since_last_followup,
            sorted_followups.len(),
            has_repliable_contact,
            cadence,
        );
        let mut next_followup_date = compute_next_followup_date(
            &status,
            &applied_date,
            last_followup_date,
            sorted_followups.len(),
            cadence,
        );

        let next_override = pins
            .get(&num)
            .filter(|pin| last_followup_date.is_none_or(|last| last <= pin.set_date.as_str()))
            .map(|pin| pin.date.clone());
        if let Some(pin_date) = next_override.as_deref() {
            next_followup_date = Some(pin_date.to_owned());
            let pinned_day = parse_date(pin_date).expect("pins are calendar dates");
            urgency = if (today - pinned_day).num_days() >= 0 {
                "overdue".to_owned()
            } else {
                "waiting".to_owned()
            };
        }

        let retired = retirements.get(&num).is_some_and(|retirement| {
            last_followup_date.is_none_or(|last| last <= retirement.set_date.as_str())
        });
        if retired {
            urgency = "retired".to_owned();
            next_followup_date = None;
        }
        let days_until_next = next_followup_date
            .as_deref()
            .and_then(parse_date)
            .map(|date| (date - today).num_days());
        let report_path = resolve_report_path(&application.report, tracker_dir, data_root);
        entries.push(Entry {
            num,
            date: application.date.clone(),
            applied_date,
            app_date_source,
            company: application.company.clone(),
            via: (!application.via.is_empty() && application.via != "—")
                .then(|| application.via.clone()),
            role: application.role.clone(),
            status,
            score: application.score.clone(),
            notes: application.notes.clone(),
            report_path,
            contacts,
            days_since_application,
            days_since_last_followup,
            followup_count: sorted_followups.len(),
            followups: sorted_followups,
            urgency,
            next_followup_date,
            next_override,
            days_until_next,
        });
    }

    entries.sort_by(|left, right| {
        urgency_rank(&left.urgency)
            .cmp(&urgency_rank(&right.urgency))
            .then_with(|| {
                left.days_until_next
                    .unwrap_or(i64::MAX)
                    .cmp(&right.days_until_next.unwrap_or(i64::MAX))
            })
            .then_with(|| {
                right
                    .days_since_application
                    .cmp(&left.days_since_application)
            })
            .then_with(|| left.num.cmp(&right.num))
    });

    let retired = entries
        .iter()
        .filter(|entry| entry.urgency == "retired")
        .count();
    let active: Vec<Entry> = entries
        .into_iter()
        .filter(|entry| entry.urgency != "retired")
        .collect();
    let count = |urgency: &str| {
        active
            .iter()
            .filter(|entry| entry.urgency == urgency)
            .count()
    };
    let metadata = json!({
        "analysisDate": date_string(today),
        "totalTracked": applications.len(),
        "actionable": active.len(),
        "overdue": count("overdue"),
        "urgent": count("urgent"),
        "cold": count("cold"),
        "waiting": count("waiting"),
        "retired": retired,
    });
    Report {
        metadata,
        entries: active,
        cadence: cadence.clone(),
        enabled: true,
    }
}

pub(crate) fn read_profile_best_effort(path: &Path) -> Option<YamlValue> {
    let bytes = fs::read(path).ok()?;
    parse_yaml(&decode_utf8_lossy(&bytes)).ok()
}

pub(crate) fn cadence_from_profile(profile: Option<&YamlValue>) -> (Cadence, bool) {
    let mut cadence = Cadence::default();
    let Some(profile) = profile else {
        return (cadence, true);
    };
    let followups_enabled = !yaml_get(Some(profile), "follow_ups")
        .and_then(|section| yaml_get(Some(section), "enabled"))
        .is_some_and(|value| matches!(value, YamlValue::Bool(false)));
    let section = yaml_get(Some(profile), "followup_cadence");
    for (profile_key, config) in [
        ("applied_first_days", &mut cadence.applied_first),
        ("applied_subsequent_days", &mut cadence.applied_subsequent),
        ("applied_max_followups", &mut cadence.applied_max_followups),
        ("responded_initial_days", &mut cadence.responded_initial),
        (
            "responded_subsequent_days",
            &mut cadence.responded_subsequent,
        ),
        ("interview_thankyou_days", &mut cadence.interview_thankyou),
    ] {
        if let Some(value) = yaml_get(section, profile_key).and_then(whole_yaml_number) {
            *config = value;
        }
    }
    if let Some(YamlValue::Bool(enabled)) = yaml_get(section, "interview_followups") {
        cadence.interview_followups = *enabled;
    }
    (cadence, followups_enabled)
}

fn yaml_get<'a>(value: Option<&'a YamlValue>, key: &str) -> Option<&'a YamlValue> {
    let YamlValue::Mapping(mapping) = value? else {
        return None;
    };
    mapping.get(YamlValue::String(key.to_owned()))
}

fn whole_yaml_number(value: &YamlValue) -> Option<u64> {
    let number = match value {
        YamlValue::Number(number) => number
            .as_u64()
            .or_else(|| {
                number
                    .as_i64()
                    .filter(|number| *number >= 0)
                    .map(|number| number as u64)
            })
            .or_else(|| {
                number.as_f64().and_then(|number| {
                    (number.is_finite()
                        && number >= 0.0
                        && number.fract() == 0.0
                        && number <= MAX_SAFE_INTEGER as f64)
                        .then_some(number as u64)
                })
            }),
        YamlValue::String(value) => {
            let value = value.trim();
            let digits = value.strip_prefix('+').unwrap_or(value);
            (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| digits.parse::<u64>().ok())
                .flatten()
        }
        _ => None,
    }?;
    (number <= MAX_SAFE_INTEGER).then_some(number)
}

fn read_required_or_missing(path: &Path) -> Result<String, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(decode_utf8_lossy(&bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error.to_string()),
    }
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(decode_utf8_lossy(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn load_state_aliases(code_root: &Path) -> HashMap<String, String> {
    let mut aliases = HashMap::new();
    let Ok(bytes) = fs::read(code_root.join("templates/states.yml")) else {
        return aliases;
    };
    let Ok(YamlValue::Mapping(root)) = parse_yaml(&decode_utf8_lossy(&bytes)) else {
        return aliases;
    };
    let Some(YamlValue::Sequence(states)) = root.get(YamlValue::String("states".to_owned())) else {
        return aliases;
    };
    for state in states {
        let Some(id) = yaml_get(Some(state), "id").and_then(YamlValue::as_str) else {
            continue;
        };
        let id = id.to_lowercase();
        for value in [yaml_get(Some(state), "label")]
            .into_iter()
            .flatten()
            .chain(std::iter::once(yaml_get(Some(state), "id")).flatten())
            .chain(
                yaml_get(Some(state), "aliases")
                    .and_then(YamlValue::as_sequence)
                    .into_iter()
                    .flatten(),
            )
        {
            if let Some(value) = value.as_str() {
                aliases.insert(fold_status(value), id.clone());
            }
        }
    }
    aliases
}

pub(crate) fn normalize_status(raw: &str, aliases: &HashMap<String, String>) -> String {
    let clean = fold_status(&strip_status_decoration(raw));
    aliases.get(&clean).cloned().unwrap_or(clean)
}

fn fold_status(value: &str) -> String {
    value
        .replace("**", "")
        .nfkc()
        .collect::<String>()
        .trim()
        .to_lowercase()
        .replace('\u{0307}', "")
}

fn strip_status_decoration(raw: &str) -> String {
    let mut value = raw.replace("**", "");
    value = value.trim().to_owned();
    if is_iso_date_syntax(value.get(..10).unwrap_or_default())
        && value
            .get(10..)
            .and_then(|tail| tail.chars().next())
            .is_some_and(|ch| ch.is_whitespace() || matches!(ch, ',' | ':' | '–' | '—' | '-'))
    {
        value = value[10..]
            .trim_start_matches(|ch: char| {
                ch.is_whitespace() || matches!(ch, '-' | '–' | '—' | ',' | ':')
            })
            .to_owned();
    }
    let matched = status_date_regex().find(&value);
    if let Some(matched) = matched {
        value.truncate(matched.start());
    }
    value.trim().to_owned()
}

fn status_date_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)\s*(?:[-–—,:/(]\s*)?(?:\bon\s+)?[0-9]{4}-[0-9]{2}-[0-9]{2}\)?")
            .expect("valid status date regex")
    })
}

fn status_log_applied_dates(
    content: &str,
    aliases: &HashMap<String, String>,
) -> HashMap<i64, String> {
    let day_math_sources = ["set-status", "web", "correction", "reply-watch"];
    let mut timelines: HashMap<i64, Vec<Observation>> = HashMap::new();
    for line in content.replace('\r', "").lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cells: Vec<&str> = line.split('\t').map(str::trim).collect();
        if cells.len() < 5 {
            continue;
        }
        let Ok(num) = cells[0].parse::<i64>() else {
            continue;
        };
        if num.to_string() != cells[0] || parse_date(cells[1]).is_none() {
            continue;
        }
        let from = cells[2];
        let to = cells[3];
        if (from != "-" && canonical_state(from, aliases).is_none())
            || (to != "-" && canonical_state(to, aliases).is_none())
        {
            continue;
        }
        let source = cells[4];
        let observation = Observation {
            date: cells[1].to_owned(),
            to: if to == "-" {
                "-".to_owned()
            } else {
                canonical_state(to, aliases).unwrap_or_default()
            },
            source: source.to_owned(),
            day_math: day_math_sources.contains(&source),
        };
        let timeline = timelines.entry(num).or_default();
        if observation.to == "-" {
            timeline.pop();
        } else if observation.source == "correction"
            && let Some(index) = timeline.iter().rposition(|item| item.to == observation.to)
        {
            timeline[index] = Observation {
                to: observation.to.clone(),
                date: observation.date.clone(),
                source: observation.source.clone(),
                day_math: observation.day_math,
            };
        } else {
            timeline.push(observation);
        }
    }

    let mut result = HashMap::new();
    for (num, timeline) in &mut timelines {
        timeline.sort_by(|left, right| left.date.cmp(&right.date));
        if let Some(applied) = timeline
            .iter()
            .rev()
            .find(|observation| observation.to == "applied" && observation.day_math)
        {
            result.insert(*num, applied.date.clone());
        }
    }
    result
}

fn canonical_state(raw: &str, aliases: &HashMap<String, String>) -> Option<String> {
    aliases
        .get(&fold_status(&strip_status_decoration(raw)))
        .cloned()
}

fn resolve_applied_date(app: &Application, status_log_date: Option<&str>) -> (String, String) {
    if let Some(date) = parse_applied_date(&app.notes) {
        return (date, "notes".to_owned());
    }
    if let Some(date) = status_log_date {
        return (date.to_owned(), "status-log".to_owned());
    }
    (app.date.clone(), "evaluation-date-fallback".to_owned())
}

fn parse_applied_date(notes: &str) -> Option<String> {
    parse_applied_date_candidate(notes, true)
}

// followup-seed.mjs needs the syntactically valid owned date before calendar
// validation so it can return INVALID_DATE for an impossible date the user
// claimed. The cadence report instead skips that date and uses its labelled
// fallback, so its public helper below keeps calendar validation enabled.
pub(crate) fn parse_applied_date_for_seed(notes: &str) -> Option<String> {
    parse_applied_date_candidate(notes, false)
}

fn parse_applied_date_candidate(notes: &str, validate_calendar: bool) -> Option<String> {
    let matches: Vec<AppliedDateMatch> = applied_date_regex()
        .captures_iter(notes)
        .filter_map(|captures| {
            let full = captures.get(0)?;
            let date_capture = captures.get(1)?;
            let tail = notes.as_bytes().get(date_capture.end()).copied();
            if tail.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            {
                return None;
            }
            let date = date_capture.as_str();
            Some(AppliedDateMatch {
                date: date.to_owned(),
                index: full.start(),
                end: full.end(),
                approximate: notes[..date_capture.start()].ends_with('~'),
            })
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    let cited = cited_date_offsets(notes, &matches);
    matches
        .into_iter()
        .find(|matched| {
            !cited.contains(&matched.index)
                && (!validate_calendar || is_real_calendar_date(&matched.date))
        })
        .map(|matched| {
            let _estimated = matched.approximate;
            matched.date
        })
}

fn applied_date_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?-u:\b)(?i:applied)(?-u:\b)[^.;?!|\r\n\x{2028}\x{2029}]{0,39}?[^\S\r\n\x{2028}\x{2029}]~?([0-9]{4}-[0-9]{2}-[0-9]{2})",
        )
        .expect("valid applied date regex")
    })
}

fn cited_date_offsets(notes: &str, matches: &[AppliedDateMatch]) -> HashSet<usize> {
    let clauses = split_clauses(notes);
    let mut cited = HashSet::new();
    let clause_dates: Vec<Vec<&AppliedDateMatch>> = clauses
        .iter()
        .map(|clause| {
            matches
                .iter()
                .filter(|matched| matched.index >= clause.start && matched.index < clause.end)
                .collect()
        })
        .collect();
    let clause_pointers: Vec<Vec<Pointer>> = clauses
        .iter()
        .map(|clause| pointers_in(notes, clause.start, clause.end))
        .collect();

    for index in 0..clauses.len() {
        for pointer in &clause_pointers[index] {
            if let Some(owner) = pointer_owner(notes, pointer, &clause_dates[index]) {
                cited.insert(owner.index);
            }
        }
        if clause_dates[index].is_empty() || index == 0 {
            continue;
        }
        if clauses[index].soft_before
            && !clause_pointers[index - 1].is_empty()
            && clause_dates[index - 1].is_empty()
        {
            for matched in &clause_dates[index] {
                cited.insert(matched.index);
            }
        }
    }
    cited
}

fn split_clauses(text: &str) -> Vec<Clause> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut result = Vec::new();
    let mut start = 0;
    let mut soft_before = false;
    let mut index = 0;
    while index < chars.len() {
        let (byte, ch) = chars[index];
        let mut end = None;
        let soft = matches!(ch, ';' | '|');
        if soft {
            end = Some(byte + ch.len_utf8());
        } else if matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}') {
            let mut last_end = byte + ch.len_utf8();
            while index + 1 < chars.len()
                && matches!(chars[index + 1].1, '\r' | '\n' | '\u{2028}' | '\u{2029}')
            {
                index += 1;
                last_end = chars[index].0 + chars[index].1.len_utf8();
            }
            end = Some(last_end);
        } else if matches!(ch, '.' | '!' | '?')
            && chars
                .get(index + 1)
                .is_some_and(|(_, next)| next.is_whitespace())
        {
            end = Some(chars[index + 1].0 + chars[index + 1].1.len_utf8());
        }
        if let Some(end) = end {
            result.push(Clause {
                start,
                end: byte,
                soft_before,
            });
            start = end;
            soft_before = soft;
        }
        index += 1;
    }
    result.push(Clause {
        start,
        end: text.len(),
        soft_before,
    });
    result
}

fn pointers_in(text: &str, from: usize, to: usize) -> Vec<Pointer> {
    let limit = unclosed_group_start(text, from, to).unwrap_or(to);
    let scope = &text[from..limit];
    let row_matches: Vec<(usize, usize, String)> = row_pointer_regex()
        .find_iter(scope)
        .filter_map(|matched| {
            let start = from + matched.start();
            let end = from + matched.end();
            let previous = text[..start].chars().next_back();
            if (matched.start() == 0
                && previous.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
                || text
                    .as_bytes()
                    .get(end)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                || text.get(end..).is_some_and(continues_iso_date)
            {
                return None;
            }
            Some((start, end, matched.as_str().to_owned()))
        })
        .collect();
    let mut found = row_matches.clone();
    for matched in hash_pointer_regex().find_iter(scope) {
        let index = from + matched.start();
        let end = from + matched.end();
        let before = text[..index].chars().next_back();
        if before.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            || text
                .as_bytes()
                .get(end)
                .is_some_and(u8::is_ascii_alphanumeric)
            || row_matches
                .iter()
                .any(|(start, row_end, _)| *start <= index && index < *row_end)
            || request_label_regex().is_match(&text[from..index])
        {
            continue;
        }
        found.push((index, end, matched.as_str().to_owned()));
    }
    found.sort_by_key(|(index, _, _)| *index);
    found
        .into_iter()
        .map(|(index, _end, token)| {
            let group_end = bracket_group_end(text, from, limit, index).unwrap_or(0);
            Pointer {
                index,
                text: token,
                bracketed: group_end != 0,
                group_end,
            }
        })
        .collect()
}

fn continues_iso_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 6
        && bytes[0] == b'-'
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3] == b'-'
        && bytes[4].is_ascii_digit()
        && bytes[5].is_ascii_digit()
}

fn unclosed_group_start(text: &str, from: usize, to: usize) -> Option<usize> {
    let mut stack = Vec::new();
    for (offset, ch) in text[from..to].char_indices() {
        let index = from + offset;
        if matches!(ch, '(' | '[') {
            stack.push(index);
        } else if matches!(ch, ')' | ']') && !stack.is_empty() {
            stack.pop();
        }
    }
    stack.first().copied()
}

fn bracket_group_end(text: &str, from: usize, to: usize, at: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut depth_at = None;
    for (offset, ch) in text[from..to].char_indices() {
        let index = from + offset;
        if matches!(ch, '(' | '[') {
            depth += 1;
        } else if matches!(ch, ')' | ']') && depth > 0 {
            if Some(depth) == depth_at {
                return Some(index + ch.len_utf8());
            }
            depth -= 1;
        }
        if index == at {
            if depth == 0 {
                return None;
            }
            depth_at = Some(depth);
        }
    }
    None
}

fn pointer_owner<'a>(
    text: &str,
    pointer: &Pointer,
    dates: &[&'a AppliedDateMatch],
) -> Option<&'a AppliedDateMatch> {
    if let Some(containing) = dates
        .iter()
        .find(|date| pointer.index >= date.index && pointer.index < date.end)
    {
        return Some(containing);
    }
    let following = dates
        .iter()
        .find(|date| date.index > pointer.index)
        .copied();
    if pointer.bracketed && !pointer.text.starts_with('#') {
        let subject_of_following = following.is_some_and(|date| {
            date.index < pointer.group_end
                || text[pointer.group_end..date.index]
                    .chars()
                    .all(|ch| ch.is_whitespace() || matches!(ch, ')' | ']'))
        });
        if !subject_of_following
            && let Some(preceding) = dates.iter().rfind(|date| date.index < pointer.index)
        {
            return Some(preceding);
        }
    }
    following
}

fn row_pointer_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?-u:\b)(?i:rows?|entr(?:y|ies))[\s:]*#?\s*[0-9]{1,4}(?-u:\b)")
            .expect("valid row pointer regex")
    })
}

fn hash_pointer_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"#[0-9]+(?-u:\b)").expect("valid hash pointer regex"))
}

fn request_label_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)(?-u:\b)(?:(?:requisition|req|job|posting|ref(?:erence)?)(?:\s*(?:id|number|no\.?))?|jr|r_)[\s:_-]*$")
            .expect("valid requisition label regex")
    })
}

pub(crate) fn is_real_calendar_date(value: &str) -> bool {
    parse_date(value).is_some()
}

pub(crate) fn parse_date(value: &str) -> Option<NaiveDate> {
    let value = value.trim();
    if !is_iso_date_syntax(value) {
        return None;
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .filter(|date| date.format("%Y-%m-%d").to_string() == value)
}

fn is_iso_date_syntax(value: &str) -> bool {
    value.len() == 10
        && value.as_bytes().get(4) == Some(&b'-')
        && value.as_bytes().get(7) == Some(&b'-')
        && value
            .bytes()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
}

fn date_string(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

fn local_today() -> NaiveDate {
    Local::now().date_naive()
}

fn add_days(date: &str, days: u64) -> Option<String> {
    parse_date(date)?
        .checked_add_days(Days::new(days))
        .map(date_string)
}

fn compute_urgency(
    status: &str,
    days_since_app: i64,
    days_since_last_followup: Option<i64>,
    followup_count: usize,
    has_repliable_contact: bool,
    cadence: &Cadence,
) -> String {
    let due = if has_repliable_contact {
        "urgent"
    } else {
        "overdue"
    };
    if status == "applied" {
        if followup_count as u64 >= cadence.applied_max_followups {
            return "cold".to_owned();
        }
        if (followup_count == 0 && days_since_app >= cadence.applied_first as i64)
            || (followup_count > 0
                && days_since_last_followup
                    .is_some_and(|days| days >= cadence.applied_subsequent as i64))
        {
            return "overdue".to_owned();
        }
        return "waiting".to_owned();
    }
    if matches!(status, "responded" | "assessment") {
        if let Some(days) = days_since_last_followup {
            return if days >= cadence.responded_subsequent as i64 {
                due.to_owned()
            } else {
                "waiting".to_owned()
            };
        }
        if days_since_app < cadence.responded_initial as i64 {
            return "urgent".to_owned();
        }
        if days_since_app >= cadence.responded_subsequent as i64 {
            return due.to_owned();
        }
        return "waiting".to_owned();
    }
    if status == "interview" {
        if !cadence.interview_followups {
            return "waiting".to_owned();
        }
        if let Some(days) = days_since_last_followup {
            return if days >= cadence.responded_subsequent as i64 {
                due.to_owned()
            } else {
                "waiting".to_owned()
            };
        }
        return if days_since_app >= cadence.interview_thankyou as i64 {
            due.to_owned()
        } else {
            "waiting".to_owned()
        };
    }
    "waiting".to_owned()
}

fn compute_next_followup_date(
    status: &str,
    app_date: &str,
    last_followup_date: Option<&str>,
    followup_count: usize,
    cadence: &Cadence,
) -> Option<String> {
    if status == "applied" {
        if followup_count as u64 >= cadence.applied_max_followups {
            return None;
        }
        let (date, days) = if followup_count == 0 {
            (app_date, cadence.applied_first)
        } else if let Some(last) = last_followup_date {
            (last, cadence.applied_subsequent)
        } else {
            (app_date, cadence.applied_first)
        };
        return add_days(date, days);
    }
    if matches!(status, "responded" | "assessment") {
        let (date, days) = last_followup_date
            .map_or((app_date, cadence.responded_initial), |date| {
                (date, cadence.responded_subsequent)
            });
        return add_days(date, days);
    }
    if status == "interview" {
        if !cadence.interview_followups {
            return None;
        }
        let (date, days) = last_followup_date
            .map_or((app_date, cadence.interview_thankyou), |date| {
                (date, cadence.responded_subsequent)
            });
        return add_days(date, days);
    }
    None
}

pub(crate) fn followup_counts_by_app_num(content: &str) -> HashMap<i64, usize> {
    let mut counts = HashMap::new();
    for followup in parse_followups(content) {
        *counts.entry(followup.app_num).or_insert(0) += 1;
    }
    counts
}

pub(crate) fn unjoinable_company_count(content: &str) -> usize {
    parse_followups(content)
        .iter()
        .filter(|followup| {
            let normalized = followup
                .company
                .nfkc()
                .collect::<String>()
                .to_lowercase()
                .replace('\u{0307}', "");
            !normalized
                .chars()
                .any(|ch| ch.is_alphanumeric() || is_combining_mark(ch))
        })
        .count()
}

fn parse_followups(content: &str) -> Vec<Followup> {
    let mut entries = Vec::new();
    for line in content.split('\n') {
        if line.starts_with('|') {
            let parts: Vec<&str> = line.split('|').map(str::trim).collect();
            if parts.len() < 8 {
                continue;
            }
            let Some(num) = parts.get(1).and_then(|value| parse_int_prefix(value)) else {
                continue;
            };
            let Some(app_num) = parts.get(2).and_then(|value| parse_int_prefix(value)) else {
                continue;
            };
            entries.push(Followup {
                num: Some(num),
                app_num,
                date: parts.get(3).unwrap_or(&"").to_string(),
                company: parts.get(4).unwrap_or(&"").to_string(),
                role: parts.get(5).unwrap_or(&"").to_string(),
                channel: parts.get(6).unwrap_or(&"").to_string(),
                contact: parts.get(7).unwrap_or(&"").to_string(),
                notes: parts.get(8).unwrap_or(&"").to_string(),
            });
            continue;
        }
        let Some(captures) = legacy_bullet_regex().captures(line) else {
            continue;
        };
        let Some(app_num) = captures
            .get(2)
            .and_then(|value| value.as_str().parse::<i64>().ok())
        else {
            continue;
        };
        entries.push(Followup {
            num: None,
            app_num,
            date: captures.get(1).unwrap().as_str().to_owned(),
            company: captures.get(3).unwrap().as_str().to_owned(),
            role: String::new(),
            channel: "Other".to_owned(),
            contact: String::new(),
            notes: captures
                .get(4)
                .map_or_else(String::new, |value| value.as_str().to_owned()),
        });
    }
    entries
}

fn legacy_bullet_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"^-[\s]+([0-9]{4}-[0-9]{2}-[0-9]{2})\s+·\s+#([0-9]+)\s+(.+?)(?:\s+—\s+(.*))?$")
            .expect("valid legacy follow-up regex")
    })
}

fn parse_int_prefix(value: &str) -> Option<i64> {
    let value = value.trim_start();
    let bytes = value.as_bytes();
    let mut end = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end += 1;
    }
    let digits_start = end;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if end == digits_start {
        return None;
    }
    value[..end].parse::<i64>().ok()
}

fn parse_pins(content: &str) -> HashMap<i64, Pin> {
    let mut pins = HashMap::new();
    for line in content.split('\n') {
        let Some(captures) = pin_regex().captures(line) else {
            continue;
        };
        let app_num = captures.get(1).unwrap().as_str().parse::<i64>().ok();
        let date = captures.get(2).unwrap().as_str();
        if parse_date(date).is_none() {
            continue;
        }
        let Some(app_num) = app_num else { continue };
        pins.insert(
            app_num,
            Pin {
                date: date.to_owned(),
                set_date: captures
                    .get(3)
                    .map_or_else(|| date.to_owned(), |value| value.as_str().to_owned()),
            },
        );
    }
    pins
}

fn pin_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^-\s+next\s+#([0-9]+)\s+([0-9]{4}-[0-9]{2}-[0-9]{2})(?:\s+\(set\s+([0-9]{4}-[0-9]{2}-[0-9]{2})\))?(?:\s*[—–-].*)?\s*$")
            .expect("valid pin directive regex")
    })
}

fn parse_retirements(content: &str) -> HashMap<i64, Retirement> {
    let mut retirements = HashMap::new();
    for line in content.split('\n') {
        let Some(captures) = retirement_regex().captures(line) else {
            continue;
        };
        let Some(app_num) = captures
            .get(1)
            .and_then(|value| value.as_str().parse::<i64>().ok())
        else {
            continue;
        };
        let set_date = captures.get(2).unwrap().as_str();
        if parse_date(set_date).is_some() {
            retirements.insert(
                app_num,
                Retirement {
                    set_date: set_date.to_owned(),
                },
            );
        }
    }
    retirements
}

fn retirement_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?i)^-\s+cleared\s+#([0-9]+)\s+([0-9]{4}-[0-9]{2}-[0-9]{2})(?:\s*[—–-].*)?\s*$",
        )
        .expect("valid retirement directive regex")
    })
}

fn parse_redirects(content: &str) -> HashMap<i64, i64> {
    let mut redirects = HashMap::new();
    for line in content.split('\n') {
        let Some(captures) = redirect_regex().captures(line) else {
            continue;
        };
        let Some(from) = captures
            .get(1)
            .and_then(|value| value.as_str().parse::<i64>().ok())
        else {
            continue;
        };
        let Some(to) = captures
            .get(2)
            .and_then(|value| value.as_str().parse::<i64>().ok())
        else {
            continue;
        };
        if from != to {
            redirects.insert(from, to);
        }
    }
    redirects
}

fn redirect_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^-\s+moved\s+#([0-9]+)\s*(?:→|->)\s*#([0-9]+)(?:\s+\([0-9]{4}-[0-9]{2}-[0-9]{2}\))?(?:\s*[—–-].*)?\s*$")
            .expect("valid redirect directive regex")
    })
}

fn resolve_redirect(num: i64, redirects: &HashMap<i64, i64>, live: &HashSet<i64>) -> i64 {
    let mut current = num;
    let mut seen = HashSet::from([current]);
    while !live.contains(&current)
        && let Some(next) = redirects.get(&current).copied()
    {
        if !seen.insert(next) {
            break;
        }
        current = next;
    }
    current
}

pub(crate) fn has_seeded_activity(content: &str, app_num: i64, live: &HashSet<i64>) -> bool {
    if content.is_empty() {
        return false;
    }
    let redirects = parse_redirects(content);
    let is_for_application =
        |num| num == app_num || resolve_redirect(num, &redirects, live) == app_num;
    parse_pins(content).keys().copied().any(is_for_application)
        || parse_followups(content)
            .iter()
            .any(|followup| is_for_application(followup.app_num))
}

fn carry_directives<T: Clone>(
    directives: &HashMap<i64, T>,
    redirects: &HashMap<i64, i64>,
    live: &HashSet<i64>,
) -> HashMap<i64, T> {
    let mut keys: Vec<i64> = directives.keys().copied().collect();
    keys.sort_unstable();
    let mut carried = HashMap::new();
    for num in &keys {
        if resolve_redirect(*num, redirects, live) == *num
            && let Some(value) = directives.get(num)
        {
            carried.insert(*num, value.clone());
        }
    }
    for num in keys {
        let home = resolve_redirect(num, redirects, live);
        if home != num
            && !carried.contains_key(&home)
            && let Some(value) = directives.get(&num)
        {
            carried.insert(home, value.clone());
        }
    }
    carried
}

fn group_followups(
    followups: &[Followup],
    redirects: &HashMap<i64, i64>,
    live: &HashSet<i64>,
) -> HashMap<i64, Vec<Followup>> {
    let mut grouped: HashMap<i64, Vec<Followup>> = HashMap::new();
    for followup in followups {
        let home = resolve_redirect(followup.app_num, redirects, live);
        grouped.entry(home).or_default().push(followup.clone());
    }
    grouped
}

pub(crate) fn cold_application_numbers(
    applications: &[Application],
    followups_text: &str,
    cadence: &Cadence,
    aliases: &HashMap<String, String>,
    today: NaiveDate,
) -> HashSet<i64> {
    let followups = parse_followups(followups_text);
    let redirects = parse_redirects(followups_text);
    let live: HashSet<i64> = applications
        .iter()
        .filter_map(|application| application.n.parse::<i64>().ok())
        .collect();
    let followups_by_app = group_followups(&followups, &redirects, &live);
    let pins = carry_directives(&parse_pins(followups_text), &redirects, &live);
    let retirements = carry_directives(&parse_retirements(followups_text), &redirects, &live);
    let mut cold = HashSet::new();

    for application in applications {
        let Some(num) = application.n.parse::<i64>().ok() else {
            continue;
        };
        if normalize_status(&application.status, aliases) != "applied" {
            continue;
        }
        let applied_date = resolve_applied_date(application, None).0;
        let Some(applied_day) = parse_date(&applied_date) else {
            continue;
        };
        let app_followups = followups_by_app.get(&num).map_or(&[][..], Vec::as_slice);
        let last_followup = app_followups
            .iter()
            .map(|followup| followup.date.as_str())
            .max();
        let days_since_last = last_followup
            .and_then(parse_date)
            .map(|date| (today - date).num_days());
        let urgency = compute_urgency(
            "applied",
            (today - applied_day).num_days(),
            days_since_last,
            app_followups.len(),
            false,
            cadence,
        );
        let pinned = pins
            .get(&num)
            .is_some_and(|pin| last_followup.is_none_or(|last| last <= pin.set_date.as_str()));
        let retired = retirements.get(&num).is_some_and(|retirement| {
            last_followup.is_none_or(|last| last <= retirement.set_date.as_str())
        });
        if urgency == "cold" && !pinned && !retired {
            cold.insert(num);
        }
    }
    cold
}

fn resolve_report_path(report: &str, tracker_dir: &Path, data_root: &Path) -> Option<String> {
    let target = first_markdown_link_target(report)?;
    let target_path = Path::new(&target);
    let mut candidates = vec![tracker_dir.join(target_path)];
    if !target_path.is_absolute()
        && !target_path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        let from_root = data_root.join(target_path);
        if candidates[0] != from_root {
            candidates.push(from_root);
        }
    }
    for candidate in candidates {
        let Some(relative) = lexical_relative(&candidate, data_root) else {
            continue;
        };
        let mut components = relative.components();
        if components
            .next()
            .is_none_or(|component| component.as_os_str() != "reports")
        {
            continue;
        }
        if candidate.exists() {
            return Some(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    None
}

fn lexical_relative(path: &Path, root: &Path) -> Option<PathBuf> {
    fn normalize(path: &Path) -> PathBuf {
        let mut output = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    output.pop();
                }
                other => output.push(other.as_os_str()),
            }
        }
        output
    }
    normalize(path)
        .strip_prefix(normalize(root))
        .ok()
        .map(Path::to_owned)
}

fn self_identities(profile: Option<&YamlValue>) -> HashSet<String> {
    let mut identities = HashSet::new();
    if let Some(email) = yaml_get(yaml_get(profile, "candidate"), "email")
        .and_then(YamlValue::as_str)
        .filter(|email| email.contains('@'))
    {
        identities.insert(email.trim().to_lowercase());
    }
    if let Some(alternates) = yaml_get(yaml_get(profile, "candidate"), "alternate_emails")
        .and_then(YamlValue::as_sequence)
    {
        for email in alternates.iter().filter_map(YamlValue::as_str) {
            if email.contains('@') {
                identities.insert(email.trim().to_lowercase());
            }
        }
    }
    identities
}

fn extract_contacts(notes: &str, self_identities: &HashSet<String>) -> Vec<Contact> {
    if notes.is_empty() {
        return Vec::new();
    }
    let mut contacts: Vec<ParsedContact> = Vec::new();
    for span in split_statements(notes) {
        let emails: Vec<String> = email_regex()
            .find_iter(span)
            .map(|matched| matched.as_str().to_owned())
            .collect();
        let names: Vec<String> = outreach_name_regex()
            .captures_iter(span)
            .filter_map(|captures| captures.get(1).map(|name| name.as_str().trim().to_owned()))
            .collect();
        if emails.is_empty() && names.is_empty() {
            continue;
        }
        let channel = detect_channel(span, !emails.is_empty());
        if names.len() == 1 && emails.len() == 1 {
            add_contact(
                &mut contacts,
                Some(names[0].clone()),
                Some(emails[0].clone()),
                channel,
            );
            continue;
        }
        for email in emails {
            let before_email = span.split(&email).next().unwrap_or_default();
            let name = contact_name_before_email_regex()
                .captures(before_email)
                .and_then(|captures| captures.get(1))
                .map(|name| name.as_str().trim().to_owned());
            add_contact(&mut contacts, name, Some(email), channel.clone());
        }
        for name in names {
            add_contact(&mut contacts, Some(name), None, channel.clone());
        }
    }
    contacts
        .into_iter()
        .map(|contact| contact.value)
        .filter(|contact| {
            contact
                .email
                .as_ref()
                .is_none_or(|email| !self_identities.contains(&email.to_lowercase()))
        })
        .collect()
}

fn add_contact(
    contacts: &mut Vec<ParsedContact>,
    name: Option<String>,
    email: Option<String>,
    channel: Option<String>,
) {
    let email_key = email.as_ref().map(|value| value.to_lowercase());
    let name_key = name.as_ref().map(|value| value.to_lowercase());
    let email_index = email_key.as_ref().and_then(|key| {
        contacts.iter().position(|contact| {
            contact
                .value
                .email
                .as_ref()
                .is_some_and(|value| value.to_lowercase() == *key)
        })
    });
    let name_index = name_key.as_ref().and_then(|key| {
        contacts.iter().position(|contact| {
            contact
                .value
                .name
                .as_ref()
                .is_some_and(|value| value.to_lowercase() == *key)
        })
    });
    let existing = match (email_index, name_index) {
        (Some(email_index), Some(name_index)) if email_index != name_index => {
            let other = contacts.remove(name_index);
            let email_index = if name_index < email_index {
                email_index - 1
            } else {
                email_index
            };
            let target = &mut contacts[email_index].value;
            target.name = target.name.clone().or(other.value.name);
            target.email = target.email.clone().or(other.value.email);
            target.channel = target.channel.clone().or(other.value.channel);
            Some(email_index)
        }
        (Some(index), _) | (_, Some(index)) => Some(index),
        (None, None) => None,
    };
    if let Some(index) = existing {
        let target = &mut contacts[index].value;
        if target.name.is_none() {
            target.name = name;
        }
        if target.email.is_none() {
            target.email = email;
        }
        if target.channel.is_none() {
            target.channel = channel;
        }
        return;
    }
    contacts.push(ParsedContact {
        value: Contact {
            name,
            email,
            channel,
        },
    });
}

fn split_statements(notes: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = notes.char_indices().collect();
    let mut spans = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < chars.len() {
        let (byte, ch) = chars[index];
        let end = if ch == ';' || ch == '\n' {
            Some(byte + ch.len_utf8())
        } else if ch == '.'
            && chars
                .get(index + 1)
                .is_some_and(|(_, whitespace)| whitespace.is_whitespace())
        {
            let mut next = index + 1;
            while next < chars.len() && chars[next].1.is_whitespace() {
                next += 1;
            }
            if chars
                .get(next)
                .is_some_and(|(_, first)| first.is_ascii_uppercase())
            {
                Some(chars[next - 1].0 + chars[next - 1].1.len_utf8())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(end) = end {
            let span = notes[start..byte].trim();
            if !span.is_empty() {
                spans.push(span);
            }
            start = end;
        }
        index += 1;
    }
    let span = notes[start..].trim();
    if !span.is_empty() {
        spans.push(span);
    }
    spans
}

fn detect_channel(span: &str, has_email: bool) -> Option<String> {
    if linkedin_channel_regex().is_match(span) {
        Some("linkedin".to_owned())
    } else if phone_channel_regex().is_match(span) {
        Some("phone".to_owned())
    } else if email_channel_regex().is_match(span) || has_email {
        Some("email".to_owned())
    } else {
        None
    }
}

fn linkedin_channel_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?i)\blinkedin\b").expect("valid LinkedIn channel regex"))
}

fn phone_channel_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX
        .get_or_init(|| Regex::new(r"(?i)\bphone\b|\bcalled\b").expect("valid phone channel regex"))
}

fn email_channel_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?i)\bemail(?:ed)?\b").expect("valid email channel regex"))
}

fn email_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9_.+%-]+@[A-Za-z0-9_.-]+\.[A-Za-z0-9]+").expect("valid email regex")
    })
}

fn outreach_name_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"\b(?:recruiter|hiring manager|messaged|contacted|emailed|called|reached out to|spoke with|outreach)\b[\s(]*([A-Z][a-z]*(?:[-'’][A-Z]?[a-z]+)*(?:\s+[A-Z][a-z]*(?:[-'’][A-Z]?[a-z]+)*)+)")
            .expect("valid contact name regex")
    })
}

fn contact_name_before_email_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)(?:emailed|contact[:\s]+|to\s+)([A-Z][a-z]+ ?[A-Z]?[a-z]*)\s*(?:at|@|$)")
            .expect("valid contact fallback regex")
    })
}

fn contains_case_insensitive(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(needle)
}

fn select_due(entries: &[Value], limit: usize) -> Vec<Value> {
    let mut due: Vec<Value> = entries
        .iter()
        .filter(|entry| matches!(entry["urgency"].as_str(), Some("urgent" | "overdue")))
        .cloned()
        .collect();
    due.sort_by(|left, right| {
        urgency_rank(left["urgency"].as_str().unwrap_or_default())
            .cmp(&urgency_rank(right["urgency"].as_str().unwrap_or_default()))
    });
    due.truncate(limit);
    due
}

fn select_upcoming(entries: &[Value], limit: usize) -> Vec<Value> {
    let mut upcoming: Vec<Value> = entries
        .iter()
        .filter(|entry| {
            !matches!(entry["urgency"].as_str(), Some("urgent" | "overdue"))
                && entry["nextFollowupDate"].is_string()
        })
        .cloned()
        .collect();
    upcoming.sort_by(|left, right| {
        let left_date = left["nextFollowupDate"].as_str().unwrap_or_default();
        let right_date = right["nextFollowupDate"].as_str().unwrap_or_default();
        left_date.cmp(right_date)
    });
    upcoming.truncate(limit);
    upcoming
}

fn urgency_rank(urgency: &str) -> u8 {
    match urgency {
        "urgent" => 0,
        "overdue" => 1,
        "waiting" => 2,
        "cold" => 3,
        "retired" => 4,
        _ => 9,
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::{
        Cadence, cadence_from_profile, compute_next_followup_date, compute_urgency,
        extract_contacts, normalize_status, parse_applied_date, parse_followups, parse_pins,
        parse_yaml, resolve_redirect,
    };
    use std::collections::{HashMap, HashSet};

    #[test]
    fn ac_068_cadence_defaults_match_the_legacy_core() {
        assert_eq!(Cadence::default().applied_first, 7);
        assert_eq!(Cadence::default().applied_subsequent, 7);
        assert_eq!(Cadence::default().applied_max_followups, 2);
        assert_eq!(Cadence::default().responded_initial, 1);
        assert_eq!(Cadence::default().responded_subsequent, 3);
        assert_eq!(Cadence::default().interview_thankyou, 1);
        assert!(Cadence::default().interview_followups);
    }

    #[test]
    fn ac_068_profile_cadence_accepts_whole_yaml_numbers_and_only_boolean_flags() {
        let profile = parse_yaml(
            "followup_cadence:\n  applied_first_days: 7.0\n  applied_subsequent_days: '+12'\n  interview_followups: 'false'\nfollow_ups:\n  enabled: false\n",
        )
        .unwrap();
        let (cadence, enabled) = cadence_from_profile(Some(&profile));
        assert_eq!(cadence.applied_first, 7);
        assert_eq!(cadence.applied_subsequent, 12);
        assert!(cadence.interview_followups);
        assert!(!enabled);
    }

    #[test]
    fn ac_068_status_aliases_and_dated_decorations_normalize() {
        let aliases = HashMap::from([
            ("applied".to_owned(), "applied".to_owned()),
            ("mülakat".to_owned(), "interview".to_owned()),
        ]);
        assert_eq!(
            normalize_status("**Applied** (2026-01-02)", &aliases),
            "applied"
        );
        assert_eq!(normalize_status("MÜLAKAT", &aliases), "interview");
    }

    #[test]
    fn ac_071_applied_date_rejects_foreign_and_impossible_dates() {
        assert_eq!(parse_applied_date("Applied 2026-02-31"), None);
        assert_eq!(parse_applied_date("Sibling #154 applied 2026-08-04"), None);
        assert_eq!(
            parse_applied_date("Req #1311 - applied 2026-08-06"),
            Some("2026-08-06".to_owned())
        );
        assert_eq!(
            parse_applied_date("Applied ~2026-08-04 via Ashby"),
            Some("2026-08-04".to_owned())
        );
        assert_eq!(
            parse_applied_date("Applied 2026-08-04; Applied 2026-06-15"),
            Some("2026-08-04".to_owned())
        );
    }

    #[test]
    fn ac_074_matches_legacy_followup_cross_ref_case_table() {
        let cases: &[(&str, Option<&str>, &str)] = &[
            // Legacy FOREIGN vectors: every date is attributed to another row.
            (
                "Same posting as #140 (applied 2026-07-20). Not yet submitted.",
                None,
                "bare #id citation",
            ),
            (
                "Sibling #1311 - applied 2026-08-06.",
                None,
                "bare #id in req-label shape",
            ),
            (
                "#154 is already live; applied 2026-08-04. Not submitted here yet.",
                None,
                "undated citation, spaced separator",
            ),
            (
                "#154 is already live;applied 2026-08-04.",
                None,
                "undated citation, unspaced separator",
            ),
            (
                "#154 Sr PM (applied 2026-08-04)",
                None,
                "citation dated with no trailing text",
            ),
            (
                "row 51 (other Staff req, applied 2026-09-20)",
                None,
                "word pointer before date",
            ),
            (
                "tracker row 51 (applied 2026-09-20)",
                None,
                "tracker row pointer",
            ),
            ("entry 51 (applied 2026-09-20)", None, "entry pointer"),
            ("row #51 (applied 2026-09-20)", None, "row hash pointer"),
            (
                "applied 2026-09-20 to their other Staff req (row 51, 4.6/5)",
                None,
                "pointer after date",
            ),
            (
                "Applied 2026-09-20 (via Greenhouse) to their other Staff req (row 51)",
                None,
                "pointer in a later bracket group",
            ),
            (
                "Applied 2026-09-20 elsewhere (via Ashby (US), row 51)",
                None,
                "pointer after a nested bracket group",
            ),
            (
                "Applied to their other req (row 51) on 2026-09-20",
                None,
                "pointer between applied and date",
            ),
            (
                "Not applied | row 51 applied 2026-09-20",
                None,
                "match cannot cross a pipe",
            ),
            // Legacy OWN vectors: this row's first eligible date must survive.
            (
                "Applied 2026-06-09 via Personio; raised part-time",
                Some("2026-06-09"),
                "plain apply date",
            ),
            (
                "APPLIED 2026-06-17 (German CV; jobId=104170)",
                Some("2026-06-17"),
                "uppercase applied",
            ),
            (
                "Applied ~2026-06-09 (date estimated)",
                Some("2026-06-09"),
                "estimated date",
            ),
            (
                "Applied via Ashby 2026-08-31",
                Some("2026-08-31"),
                "channel before date",
            ),
            (
                "Applied on 2026-08-25 via Ashby",
                Some("2026-08-25"),
                "channel after date",
            ),
            (
                "Applied 2026-06-09 via Ashby; applied 2026-06-18 again by mistake",
                Some("2026-06-09"),
                "first of several own dates",
            ),
            (
                "Applied 2026-06-09. No response; discarded 2026-06-18.",
                Some("2026-06-09"),
                "later non-apply date",
            ),
            (
                "Sibling #140 was slow. Applied 2026-08-06.",
                Some("2026-08-06"),
                "sentence break after pointer",
            ),
            (
                "Applied 2026-11-20. Sibling row 51 is open.",
                Some("2026-11-20"),
                "sentence break before pointer",
            ),
            (
                "#154 Sr PM (applied 2026-08-04); applied 2026-06-15",
                Some("2026-06-15"),
                "dated citation then semicolon",
            ),
            (
                "#154 Sr PM (applied 2026-08-04) | applied 2026-06-15",
                Some("2026-06-15"),
                "dated citation then pipe",
            ),
            (
                "#154 Sr PM (applied 2026-08-04);applied 2026-06-15",
                Some("2026-06-15"),
                "unspaced semicolon",
            ),
            (
                "#154 Sr PM (applied 2026-08-04)|applied 2026-06-15",
                Some("2026-06-15"),
                "unspaced pipe",
            ),
            (
                "Applied 2026-09-20 to their other Staff req (row 51); Applied 2026-11-20",
                Some("2026-11-20"),
                "citation date before pointer then own date",
            ),
            (
                "Req #1311 - applied 2026-08-06.",
                Some("2026-08-06"),
                "req-labelled id",
            ),
            (
                "Job ID #65136; applied 2026-08-06.",
                Some("2026-08-06"),
                "job-id-labelled id",
            ),
            (
                "Posting #4471 — applied 2026-08-06.",
                Some("2026-08-06"),
                "posting-labelled id",
            ),
            (
                "Ref #R2857957 applied 2026-08-06.",
                Some("2026-08-06"),
                "ref-labelled id",
            ),
            (
                "Applied via req #1311 on 2026-08-06",
                Some("2026-08-06"),
                "labelled id inside match",
            ),
            (
                "job-search#7; Applied 2026-09-21",
                Some("2026-09-21"),
                "hash glued to word",
            ),
            (
                "Req 1311, job 88214, posting 4001; applied 2026-08-06",
                Some("2026-08-06"),
                "bare labelled ids",
            ),
            (
                "Narrow 51 roles scanned; applied 2026-09-21",
                Some("2026-09-21"),
                "narrow is not row",
            ),
            (
                "Data entry 2026-08-05; Applied 2026-08-06",
                Some("2026-08-06"),
                "date year is not row number",
            ),
            (
                "Applied 2026-11-20 and row 51 applied 2026-09-20",
                Some("2026-11-20"),
                "unbracketed pointer owns following date",
            ),
            (
                "Applied 2026-11-20 here, applied 2026-09-20 elsewhere (row 51)",
                Some("2026-11-20"),
                "bracketed appositive owns preceding date",
            ),
            (
                "Applied 2026-09-20 elsewhere (row 51), applied 2026-11-20 here",
                Some("2026-11-20"),
                "appositive before later own date",
            ),
            (
                "Applied 2026-11-20 and (row 51) applied 2026-09-20",
                Some("2026-11-20"),
                "bracketed pointer against next verb",
            ),
            (
                "Applied 2026-11-20 (row 51 applied 2026-09-20)",
                Some("2026-11-20"),
                "citation complete inside bracket",
            ),
            (
                "Applied 2026-11-20 and (row 51, row 52) applied 2026-09-20",
                Some("2026-11-20"),
                "two pointers in forward bracket",
            ),
            (
                "Applied 2026-09-20 elsewhere (row 51, row 52), applied 2026-11-20 here",
                Some("2026-11-20"),
                "two pointers in backward bracket",
            ),
            (
                "Applied 2026-11-20 and (via Ashby (US), row 51, row 52) applied 2026-09-20",
                Some("2026-11-20"),
                "two pointers after nested group",
            ),
            (
                "(Applied 2026-09-20 elsewhere (row 51), applied 2026-11-20 here)",
                Some("2026-11-20"),
                "wrapped backward pointer",
            ),
            (
                "(Applied 2026-11-20 and (row 51) applied 2026-09-20)",
                Some("2026-11-20"),
                "wrapped forward pointer",
            ),
            (
                "Applied 2026-11-20 and ((row 51)) applied 2026-09-20",
                Some("2026-11-20"),
                "double-bracketed subject",
            ),
            (
                "Applied 2026-09-20 elsewhere ((row 51)), applied 2026-11-20 here",
                Some("2026-11-20"),
                "double-bracketed appositive",
            ),
            (
                "Applied 2026-09-20 elsewhere (row 51) (via Ashby) applied 2026-11-20",
                Some("2026-11-20"),
                "second group in gap",
            ),
            (
                "APPLIED 2026-11-13 via the Ashby form (https://jobs.example.com/x), confirmed submitted, same day as #267",
                Some("2026-11-13"),
                "unbracketed trailing comparison",
            ),
            (
                "Applied 2026-08-06 (Req #1311)",
                Some("2026-08-06"),
                "labelled hash after date",
            ),
            (
                "Applied 2026-08-06 (#1311)",
                Some("2026-08-06"),
                "bare hash after date",
            ),
            (
                "Applied 2026-11-20 (via Greenhouse, see notes)",
                Some("2026-11-20"),
                "bracket without row pointer",
            ),
            (
                "Applied 2026-11-20; (row 51 is the other one)",
                Some("2026-11-20"),
                "separator blocks forward pointer",
            ),
            (
                "Applied 2026-11-20 (via Greenhouse; see row 51 for a different role)",
                Some("2026-11-20"),
                "separator inside bracket",
            ),
            (
                "Applied 2026-11-20 (compare with row 51",
                Some("2026-11-20"),
                "unfinished bracket is ignored",
            ),
            (
                "Applied 2026-09-20 elsewhere (row 51)\nApplied 2026-11-20",
                Some("2026-11-20"),
                "line break ends scope",
            ),
            (
                "Sibling #154 is live; same ATS; Applied 2026-08-04 for this role",
                Some("2026-08-04"),
                "two-clause-old pointer does not carry",
            ),
            (
                concat!(
                    "Not row 39 (a different employer); no prior application there; one-active-application policy ",
                    "unverified; posted: 2026-10-29; Applied 2026-10-30 via Greenhouse (job 9000001, req 1000)"
                ),
                Some("2026-10-30"),
                "pointer does not survive clause chain",
            ),
            // Legacy MALFORMED vectors, plus the later-valid-date recovery case.
            ("Applied 2026-06-091", None, "trailing date digit"),
            (
                "Applied ~2026-06-091",
                None,
                "trailing date digit after tilde",
            ),
            ("Applied 2026-06-09-foo", None, "hyphenated date suffix"),
            ("Applied 2026-06-09foo", None, "unseparated word suffix"),
            ("Applied 2026-06-09_v2", None, "underscore date suffix"),
            (
                "Applied 2026-06-09-2026-06-10",
                None,
                "ambiguous date range",
            ),
            ("Applied 12026-06-09", None, "leading extra date digit"),
            (
                "Applied 2026-06-091 (typo); Applied 2026-06-17 for real",
                Some("2026-06-17"),
                "continue past malformed candidate",
            ),
            (
                "row 51 applied 2026-02-30; Applied 2026-06-17",
                Some("2026-06-17"),
                "impossible cited date does not carry",
            ),
        ];

        for (notes, expected, why) in cases {
            assert_eq!(
                parse_applied_date(notes).as_deref(),
                *expected,
                "{why}: {notes}"
            );
        }
    }

    #[test]
    fn ac_068_contact_extraction_dedupes_names_and_emails_and_ignores_self() {
        let identities = HashSet::from(["me@work.example".to_owned()]);
        let contacts = extract_contacts(
            "contacted Dana Doe (dana+role@acme.example) on LinkedIn; called Sam Lee; searched me@work.example",
            &identities,
        );
        assert_eq!(contacts.len(), 2);
        assert_eq!(contacts[0].name.as_deref(), Some("Dana Doe"));
        assert_eq!(contacts[0].email.as_deref(), Some("dana+role@acme.example"));
        assert_eq!(contacts[0].channel.as_deref(), Some("linkedin"));
        assert_eq!(contacts[1].name.as_deref(), Some("Sam Lee"));
        assert_eq!(contacts[1].channel.as_deref(), Some("phone"));
    }

    #[test]
    fn ac_071_parses_legacy_followup_rows_and_last_pin() {
        let followups = parse_followups(
            "| 2 | 4 | 2026-01-02 | Company | Engineer | Email | | Note |\n- 2026-01-03 · #4 Company — called back",
        );
        assert_eq!(followups.len(), 2);
        assert_eq!(followups[1].channel, "Other");
        assert_eq!(followups[1].notes, "called back");
        let pins = parse_pins(
            "- next #4 2026-01-02 (set 2026-01-01)\n- next #4 2026-01-05 (set 2026-01-03)",
        );
        assert_eq!(pins[&4].date, "2026-01-05");
    }

    #[test]
    fn ac_068_urgency_and_next_dates_follow_profile_cadence() {
        let cadence = Cadence::default();
        assert_eq!(
            compute_urgency("applied", 8, None, 0, false, &cadence),
            "overdue"
        );
        assert_eq!(
            compute_urgency("responded", 5, None, 0, true, &cadence),
            "urgent"
        );
        assert_eq!(
            compute_next_followup_date("interview", "2026-01-01", None, 0, &cadence),
            Some("2026-01-02".to_owned())
        );
    }

    #[test]
    fn ac_071_redirect_stops_at_live_application_and_cycles() {
        let redirects = HashMap::from([(9, 7), (7, 3), (3, 9)]);
        assert_eq!(resolve_redirect(9, &redirects, &HashSet::from([3])), 3);
        assert_eq!(resolve_redirect(9, &redirects, &HashSet::new()), 3);
    }
}
