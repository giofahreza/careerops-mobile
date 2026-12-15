use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    sync::OnceLock,
};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{Local, NaiveDate};
use regex::Regex;
use serde_json::json;
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::{
    AppState,
    company_history::companies_match_ignoring_corporate_form,
    followups,
    profile::{self, parse_yaml},
    storage::decode_utf8_lossy,
    tracker,
};

const DEFAULT_COURTESY_DAYS: u64 = 30;
const DISCLAIMER: &str = "Elapsed-time observation only — not legal advice or a claim that the employer did anything wrong.";

#[derive(Clone)]
struct TrackerInterview {
    number: i64,
    company: String,
    role: String,
}

#[derive(Clone)]
struct FlagCandidate {
    company: String,
    role: String,
    last_date: NaiveDate,
    tracker_rows: Vec<TrackerInterview>,
}

#[derive(Clone)]
struct Flag {
    company: String,
    role: String,
    tracker_nums: Vec<i64>,
    last_interview_date: String,
    days_since: i64,
    reason: String,
    suggestion: String,
}

pub async fn get(State(state): State<AppState>) -> Response {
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
    let active_path = default_interviews_path(data_root);
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let active_text = match read_normalized(&active_path) {
        Ok(text) => text,
        Err(()) => return unparseable(),
    };
    let tracker_text = match read_normalized(&tracker_path) {
        Ok(text) => text,
        Err(()) => return unparseable(),
    };

    let today = Local::now().date_naive();
    let courtesy_days = configured_courtesy_days(&profile::profile_path(
        data_root,
        state.profile_override.as_deref(),
    ));
    let interview_rows = parse_active_interviews(&active_text);
    let (tracker_by_company, excluded_tracker_rows) =
        parse_tracker_rows(&tracker_text, data_root, code_root);
    let (mut flags, mut warnings, companies_checked, placeholder_rounds) =
        compute_flags(&interview_rows, &tracker_by_company, today, courtesy_days);

    if placeholder_rounds > 0 {
        warnings.push(format!(
            "{placeholder_rounds} interview round{} in data/active-interviews.md could not be attributed: the employer cell is a placeholder and no via= channel is set, so there is nothing to group by. Adding via= groups them under that channel.",
            if placeholder_rounds == 1 { "" } else { "s" },
        ));
    }
    if !excluded_tracker_rows.is_empty() {
        let nums = excluded_tracker_rows
            .iter()
            .map(|number| format!("#{number}"))
            .collect::<Vec<_>>()
            .join(", ");
        warnings.push(format!(
            "{} Interview-state application{} ({nums}) excluded: the employer cell is a placeholder and no via= channel is set, so there is nothing to group by. Setting via= groups them under that channel — the only remediation this check reads.",
            excluded_tracker_rows.len(),
            if excluded_tracker_rows.len() == 1 { "" } else { "s" },
        ));
    }

    flags.sort_by(|left, right| {
        right
            .days_since
            .cmp(&left.days_since)
            .then_with(|| {
                left.company
                    .to_lowercase()
                    .cmp(&right.company.to_lowercase())
            })
            .then_with(|| left.company.cmp(&right.company))
    });
    let metadata = json!({
        "today": today.format("%Y-%m-%d").to_string(),
        "courtesyDays": courtesy_days,
        "interviewRows": interview_rows.len(),
        "companiesChecked": companies_checked,
        "placeholderApplicationsExcluded": excluded_tracker_rows.len(),
        "flagged": flags.len(),
        "disclaimer": DISCLAIMER,
    });
    let flags = flags
        .iter()
        .map(|flag| {
            json!({
                "company": flag.company,
                "role": flag.role,
                "trackerNums": flag.tracker_nums,
                "lastInterviewDate": flag.last_interview_date,
                "daysSinceLastInterview": flag.days_since,
                "tier": "courtesy",
                "thresholdDays": courtesy_days,
                "courtesyDays": courtesy_days,
                "reason": flag.reason,
                "reasonCode": "courtesy-threshold-exceeded",
                "blacklistSuggestion": flag.suggestion,
            })
        })
        .collect::<Vec<_>>();

    Json(json!({
        "available": true,
        "reason": null,
        "data": {"metadata": metadata, "flags": flags, "warnings": warnings},
    }))
    .into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn unparseable() -> Response {
    Json(json!({"available": false, "reason": "unparseable", "data": null})).into_response()
}

fn default_interviews_path(data_root: &Path) -> std::path::PathBuf {
    let preferred = data_root.join("data").join("active-interviews.md");
    if preferred.exists() {
        preferred
    } else {
        data_root.join("active-interviews.md")
    }
}

fn read_normalized(path: &Path) -> Result<String, ()> {
    if !path.exists() {
        return Ok(String::new());
    }
    fs::read(path)
        .map(|bytes| decode_utf8_lossy(&bytes).replace("\r\n", "\n"))
        .map_err(|_| ())
}

fn configured_courtesy_days(profile_file: &Path) -> u64 {
    let Ok(bytes) = fs::read(profile_file) else {
        return DEFAULT_COURTESY_DAYS;
    };
    let Ok(profile) = parse_yaml(&decode_utf8_lossy(&bytes)) else {
        return DEFAULT_COURTESY_DAYS;
    };
    let key = YamlValue::String("rejection_latency".to_owned());
    let days_key = YamlValue::String("courtesy_days".to_owned());
    let Some(raw) = profile
        .as_mapping()
        .and_then(|mapping| mapping.get(&key))
        .and_then(YamlValue::as_mapping)
        .and_then(|mapping| mapping.get(&days_key))
    else {
        return DEFAULT_COURTESY_DAYS;
    };
    match raw {
        YamlValue::String(value) => parse_positive_days(value),
        YamlValue::Number(number) => number
            .as_u64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|value| *value >= 1.0 && value.fract() == 0.0)
                    .map(|value| value as u64)
            })
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_COURTESY_DAYS),
        _ => DEFAULT_COURTESY_DAYS,
    }
}

fn parse_positive_days(raw: &str) -> u64 {
    let value = raw.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return DEFAULT_COURTESY_DAYS;
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|days| *days > 0)
        .unwrap_or(DEFAULT_COURTESY_DAYS)
}

fn parse_active_interviews(content: &str) -> Vec<Vec<(String, String)>> {
    let lines = content.split('\n').collect::<Vec<_>>();
    let Some(start) = lines.iter().position(is_table_line) else {
        return Vec::new();
    };
    let mut table = Vec::new();
    for line in lines.iter().skip(start) {
        if !is_table_line(line) {
            break;
        }
        table.push(split_markdown_row(line));
    }
    if table.len() < 2 {
        return Vec::new();
    }
    let headers = &table[0];
    let mut rows = Vec::new();
    for cells in table.iter().skip(1) {
        if cells.iter().all(|cell| is_separator_cell(cell)) || cells.len() != headers.len() {
            continue;
        }
        rows.push(headers.iter().cloned().zip(cells.iter().cloned()).collect());
    }
    rows
}

fn is_table_line(line: &&str) -> bool {
    let line = line.trim();
    line.starts_with('|') && line.ends_with('|')
}

fn split_markdown_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    trimmed
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

fn is_separator_cell(cell: &str) -> bool {
    let value = cell.trim().trim_start_matches(':').trim_end_matches(':');
    !value.is_empty() && value.bytes().all(|byte| byte == b'-')
}

fn find_column(row: &[(String, String)], name: &str) -> String {
    row.iter()
        .find(|(key, _)| key.trim().to_lowercase() == name)
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

fn parse_tracker_rows(
    markdown: &str,
    data_root: &Path,
    code_root: &Path,
) -> (Vec<(String, Vec<TrackerInterview>)>, Vec<i64>) {
    let rows = tracker::parse_applications(markdown, data_root, code_root);
    let mut grouped = Vec::<(String, Vec<TrackerInterview>)>::new();
    let mut excluded = Vec::new();
    for row in rows {
        if row.status.replace("**", "").trim().to_lowercase() != "interview" {
            continue;
        }
        let Some((key, _)) = group_identity(&row.company, &row.via) else {
            if let Some(number) = parse_int_prefix(&row.n) {
                excluded.push(number);
            }
            continue;
        };
        let Some(number) = parse_int_prefix(&row.n) else {
            continue;
        };
        let row = TrackerInterview {
            number,
            company: row.company,
            role: row.role,
        };
        if let Some((_, rows)) = grouped.iter_mut().find(|(group_key, _)| group_key == &key) {
            rows.push(row);
        } else {
            grouped.push((key, vec![row]));
        }
    }
    (grouped, excluded)
}

fn parse_int_prefix(value: &str) -> Option<i64> {
    let value = value.trim_start();
    let prefix = value
        .char_indices()
        .take_while(|(index, ch)| ch.is_ascii_digit() || (*index == 0 && matches!(ch, '+' | '-')))
        .map(|(_, ch)| ch)
        .collect::<String>();
    if prefix.is_empty() || prefix == "+" || prefix == "-" {
        None
    } else {
        prefix.parse().ok()
    }
}

fn is_placeholder(value: &str) -> bool {
    !value.chars().any(|character| character.is_alphanumeric())
}

fn normalize_text_key(value: &str) -> String {
    value
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .chars()
        .filter(|character| {
            *character != '\u{0307}'
                && (character.is_alphanumeric() || is_combining_mark(*character))
        })
        .collect()
}

fn group_identity(company: &str, via: &str) -> Option<(String, String)> {
    if !is_placeholder(company) {
        let key = normalize_text_key(company);
        return (!key.is_empty()).then(|| (key, company.trim().to_owned()));
    }
    let via = via.trim();
    if is_placeholder(via) {
        return None;
    }
    let key = normalize_text_key(via);
    (!key.is_empty()).then(|| (format!("?via:{key}"), format!("? (via {via})")))
}

fn compute_flags(
    interview_rows: &[Vec<(String, String)>],
    tracker_by_company: &[(String, Vec<TrackerInterview>)],
    today: NaiveDate,
    courtesy_days: u64,
) -> (Vec<Flag>, Vec<String>, usize, usize) {
    let mut candidate_indices = HashMap::<String, usize>::new();
    let mut candidates = Vec::<FlagCandidate>::new();
    let mut warnings = Vec::new();
    let mut companies_seen = HashSet::new();
    let mut placeholder_rounds = 0;

    for row in interview_rows {
        let company = find_column(row, "company");
        if company.is_empty() {
            continue;
        }
        let Some((company_key, company_label)) = group_identity(&company, &find_column(row, "via"))
        else {
            placeholder_rounds += 1;
            continue;
        };
        let date_cell = {
            let date_time = find_column(row, "date/time");
            if date_time.is_empty() {
                find_column(row, "date")
            } else {
                date_time
            }
        };
        let Some(date) = extract_date(&date_cell) else {
            warnings.push(format!(
                "Skipped a \"{company}\" interview row with no parseable YYYY-MM-DD date (Date/Time cell: \"{}\").",
                if date_cell.trim().is_empty() { "empty" } else { date_cell.trim() }
            ));
            continue;
        };
        companies_seen.insert(company_key.clone());
        let role = find_column(row, "role").trim().to_owned();
        let tracker_rows = matching_tracker_rows(&company, &company_key, tracker_by_company);
        if tracker_rows.is_empty() {
            continue;
        }

        let role_key = normalize_text_key(&role);
        let matching = if role_key.is_empty() {
            tracker_rows
        } else {
            tracker_rows
                .into_iter()
                .filter(|candidate| {
                    normalize_text_key(&candidate.role) == role_key
                        || role_fuzzy_match(&role, &candidate.role)
                })
                .collect()
        };
        if matching.is_empty() {
            let elapsed = today.signed_duration_since(date).num_days();
            if elapsed > courtesy_days.min(i64::MAX as u64) as i64 {
                warnings.push(format!(
                    "\"{company}\" has tracker row(s) still in Interview state, but none match the interviewed role \"{role}\" — skipped (check role naming between data/active-interviews.md and data/applications.md)."
                ));
            }
            continue;
        }

        let mut sorted_numbers = matching.iter().map(|row| row.number).collect::<Vec<_>>();
        sorted_numbers.sort_unstable();
        let app_key = sorted_numbers
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        match candidate_indices.get(&app_key).copied() {
            Some(index) if date > candidates[index].last_date => {
                let candidate = &mut candidates[index];
                candidate.last_date = date;
                candidate.role = role;
            }
            Some(_) => {}
            None => {
                candidate_indices.insert(app_key, candidates.len());
                candidates.push(FlagCandidate {
                    company: company_label,
                    role,
                    last_date: date,
                    tracker_rows: matching.iter().map(|row| (*row).clone()).collect(),
                });
            }
        }
    }

    let today_str = today.format("%Y-%m-%d").to_string();
    let mut flags = Vec::new();
    for candidate in candidates {
        let days = today.signed_duration_since(candidate.last_date).num_days();
        if days < 0 || days <= courtesy_days.min(i64::MAX as u64) as i64 {
            continue;
        }
        let reason = format!(
            "{days} days post-interview silence exceeds the {courtesy_days}-day courtesy threshold"
        );
        let tracker_nums = candidate
            .tracker_rows
            .iter()
            .map(|row| row.number)
            .collect::<Vec<_>>();
        flags.push(Flag {
            company: candidate.company.clone(),
            role: candidate.role,
            tracker_nums,
            last_interview_date: candidate.last_date.format("%Y-%m-%d").to_string(),
            days_since: days,
            suggestion: format!(
                "| {} | {today_str} | company | {reason} |",
                candidate.company
            ),
            reason,
        });
    }
    (flags, warnings, companies_seen.len(), placeholder_rounds)
}

fn matching_tracker_rows<'a>(
    company: &str,
    key: &str,
    tracker_by_company: &'a [(String, Vec<TrackerInterview>)],
) -> Vec<&'a TrackerInterview> {
    if let Some((_, rows)) = tracker_by_company
        .iter()
        .find(|(group_key, _)| group_key == key)
    {
        return rows.iter().collect();
    }
    tracker_by_company
        .iter()
        .filter(|(_, rows)| {
            rows.first()
                .is_some_and(|row| companies_match_ignoring_corporate_form(company, &row.company))
        })
        .flat_map(|(_, rows)| rows)
        .collect()
}

fn extract_date(cell: &str) -> Option<NaiveDate> {
    static DATE: OnceLock<Regex> = OnceLock::new();
    let date = DATE
        .get_or_init(|| Regex::new(r"\d{4}-\d{2}-\d{2}").expect("date regex"))
        .find(cell)?
        .as_str();
    followups::parse_date(date)
}

fn normalized_title(value: &str) -> String {
    let mut decomposed = String::new();
    let mut after_ascii_letter = false;
    for character in value.to_lowercase().nfd() {
        if is_combining_mark(character) && after_ascii_letter {
            continue;
        }
        after_ascii_letter = character.is_ascii_alphabetic();
        decomposed.push(character);
    }
    decomposed.nfc().collect()
}

fn role_tokens(role: &str) -> Vec<String> {
    static MTS_PREFIX: OnceLock<Regex> = OnceLock::new();
    static SLASH_ACRONYM: OnceLock<Regex> = OnceLock::new();
    let value = normalized_title(role);
    let value = MTS_PREFIX
        .get_or_init(|| Regex::new(r"(?i)\bmember\s+of\s+technical\s+staff\b").unwrap())
        .replace_all(&value, " engineer ");
    let value = SLASH_ACRONYM
        .get_or_init(|| Regex::new(r"\b([a-z0-9]{1,3})/([a-z0-9]{1,3})\b").unwrap())
        .replace_all(&value, "$1$2");
    let text = value
        .chars()
        .map(|character| {
            if character.is_alphanumeric()
                || is_combining_mark(character)
                || character.is_whitespace()
            {
                character
            } else {
                ' '
            }
        })
        .collect::<String>();
    let stopwords = role_stopwords();
    let mut seen = HashSet::new();
    text.split_whitespace()
        .filter(|word| {
            (word.encode_utf16().count() > 3 || short_specialty().contains(*word))
                && !stopwords.contains(*word)
        })
        .filter_map(|word| {
            let word = word.to_owned();
            seen.insert(word.clone()).then_some(word)
        })
        .collect()
}

fn role_fuzzy_match(left: &str, right: &str) -> bool {
    static PIPE: OnceLock<Regex> = OnceLock::new();
    let stored = |value: &str| {
        PIPE.get_or_init(|| Regex::new(r"\s*\|\s*").unwrap())
            .replace_all(&value.to_lowercase(), " / ")
            .trim()
            .to_owned()
    };
    let text_left = stored(left);
    let text_right = stored(right);
    if !text_left.is_empty() && text_left == text_right {
        return true;
    }

    let seniorities_left = extract_seniorities(left);
    let seniorities_right = extract_seniorities(right);
    if !seniorities_left.is_empty() && !seniorities_right.is_empty() {
        if !seniorities_left
            .iter()
            .any(|word| seniorities_right.contains(word))
        {
            return false;
        }
    } else if !seniorities_left.is_empty() || !seniorities_right.is_empty() {
        let lone = if seniorities_left.is_empty() {
            &seniorities_right
        } else {
            &seniorities_left
        };
        if lone
            .iter()
            .any(|word| sub_baseline_seniority().contains(word.as_str()))
        {
            return false;
        }
    }

    let levels_left = extract_levels(left);
    let levels_right = extract_levels(right);
    if !levels_left.is_empty()
        && !levels_right.is_empty()
        && !levels_left.iter().any(|level| levels_right.contains(level))
    {
        return false;
    }

    let words_left = role_tokens(left);
    let words_right = role_tokens(right);
    if words_left.is_empty() || words_right.is_empty() {
        return false;
    }
    let left_set = words_left.iter().collect::<HashSet<_>>();
    let right_set = words_right.iter().collect::<HashSet<_>>();
    let overlap = words_left
        .iter()
        .filter(|word| right_set.contains(word))
        .cloned()
        .collect::<Vec<_>>();
    if overlap.len() < 2
        || !overlap
            .iter()
            .any(|word| !baseline_tokens().contains(word.as_str()))
    {
        return false;
    }

    let (smaller, larger) = if words_left.len() <= words_right.len() {
        (&words_left, &words_right)
    } else {
        (&words_right, &words_left)
    };
    let proper_subset = larger.len() > smaller.len() && overlap.len() == smaller.len();
    if proper_subset {
        let smaller_set = smaller.iter().collect::<HashSet<_>>();
        if larger
            .iter()
            .filter(|word| !smaller_set.contains(word))
            .any(|word| !baseline_tokens().contains(word.as_str()))
        {
            return false;
        }
    }

    let unique_left = words_left
        .iter()
        .filter(|word| !right_set.contains(word) && !baseline_tokens().contains(word.as_str()))
        .collect::<Vec<_>>();
    let unique_right = words_right
        .iter()
        .filter(|word| !left_set.contains(word) && !baseline_tokens().contains(word.as_str()))
        .collect::<Vec<_>>();
    let unmatched_left = unique_left
        .iter()
        .filter(|left_word| {
            !unique_right
                .iter()
                .any(|right_word| plural_pair(left_word, right_word))
        })
        .count();
    let unmatched_right = unique_right
        .iter()
        .filter(|right_word| {
            !unique_left
                .iter()
                .any(|left_word| plural_pair(left_word, right_word))
        })
        .count();
    if unmatched_left > 0 && unmatched_right > 0 {
        return false;
    }

    let acronyms_left = extract_short_acronyms(left);
    let acronyms_right = extract_short_acronyms(right);
    if acronyms_left
        .iter()
        .any(|word| !acronyms_right.contains(word))
        && acronyms_right
            .iter()
            .any(|word| !acronyms_left.contains(word))
    {
        return false;
    }

    let union = left_set.union(&right_set).count();
    union > 0 && overlap.len() as f64 / union as f64 >= 0.6
}

fn extract_seniorities(title: &str) -> HashSet<String> {
    normalized_title(title)
        .chars()
        .map(|character| {
            if character.is_alphanumeric()
                || is_combining_mark(character)
                || character.is_whitespace()
            {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .filter(|word| seniority_tokens().contains(*word))
        .map(str::to_owned)
        .collect()
}

fn extract_levels(title: &str) -> HashSet<u8> {
    let text = normalized_title(title);
    let chars = text.chars().collect::<Vec<_>>();
    let mut levels = HashSet::new();
    for start in 0..chars.len() {
        if start > 0 && !level_start_delimiter(chars[start - 1]) {
            continue;
        }
        let mut cursor = start;
        let remainder = chars[cursor..].iter().collect::<String>();
        if let Some(prefix) = ["level", "lvl", "grade", "tier"]
            .iter()
            .find(|prefix| remainder.starts_with(**prefix))
        {
            cursor += prefix.chars().count();
            while chars
                .get(cursor)
                .is_some_and(|character| character.is_whitespace())
            {
                cursor += 1;
            }
        }
        let token_start = cursor;
        while chars
            .get(cursor)
            .is_some_and(|character| character.is_ascii_alphabetic() || character.is_ascii_digit())
        {
            cursor += 1;
        }
        if cursor == token_start || (cursor < chars.len() && !level_end_delimiter(chars[cursor])) {
            continue;
        }
        let token = chars[token_start..cursor].iter().collect::<String>();
        let level = match token.as_str() {
            "i" | "1" => Some(1),
            "ii" | "2" => Some(2),
            "iii" | "3" => Some(3),
            "iv" | "4" => Some(4),
            "v" | "5" => Some(5),
            "vi" | "6" => Some(6),
            _ => None,
        };
        if let Some(level) = level {
            levels.insert(level);
        }
    }
    levels
}

fn level_start_delimiter(character: char) -> bool {
    character.is_whitespace() || matches!(character, ',' | '(' | '/' | '-' | '–' | '—')
}

fn level_end_delimiter(character: char) -> bool {
    character.is_whitespace() || matches!(character, ',' | ')' | '/' | '-' | '–' | '—')
}

fn extract_short_acronyms(title: &str) -> HashSet<String> {
    let letters = title
        .chars()
        .filter(|character| character.is_alphabetic())
        .collect::<Vec<_>>();
    if letters.is_empty() || letters.iter().all(|character| character.is_uppercase()) {
        return HashSet::new();
    }
    let noise = short_acronym_noise();
    title
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| {
            (2..=3).contains(&word.len())
                && word.bytes().all(|byte| byte.is_ascii_uppercase())
                && !noise.contains(*word)
        })
        .map(str::to_owned)
        .collect()
}

fn plural_pair(left: &str, right: &str) -> bool {
    left == format!("{right}s") || right == format!("{left}s")
}

fn seniority_tokens() -> &'static HashSet<&'static str> {
    static VALUES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    VALUES.get_or_init(|| {
        [
            "junior",
            "mid",
            "middle",
            "senior",
            "staff",
            "principal",
            "lead",
            "head",
            "chief",
            "associate",
            "intern",
            "entry",
        ]
        .into_iter()
        .collect()
    })
}

fn sub_baseline_seniority() -> &'static HashSet<&'static str> {
    static VALUES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    VALUES.get_or_init(|| {
        ["associate", "junior", "entry", "intern"]
            .into_iter()
            .collect()
    })
}

fn short_specialty() -> &'static HashSet<&'static str> {
    static VALUES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    VALUES.get_or_init(|| {
        [
            "api", "sre", "sdk", "cli", "gpu", "cpu", "ios", "qa", "ux", "ui", "ar", "vr", "ocr",
            "crm", "erp",
        ]
        .into_iter()
        .collect()
    })
}

fn role_stopwords() -> &'static HashSet<&'static str> {
    static VALUES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    VALUES.get_or_init(|| {
        [
            "junior",
            "mid",
            "middle",
            "senior",
            "staff",
            "principal",
            "lead",
            "head",
            "chief",
            "associate",
            "intern",
            "entry",
            "level",
            "remote",
            "hybrid",
            "onsite",
            "contract",
            "contractor",
            "freelance",
            "fulltime",
            "parttime",
            "permanent",
            "temporary",
            "internship",
            "role",
            "position",
            "opportunity",
            "team",
            "based",
            "repost",
            "reposted",
            "relisted",
            "bangalore",
            "bengaluru",
            "mumbai",
            "delhi",
            "hyderabad",
            "pune",
            "chennai",
            "london",
            "berlin",
            "paris",
            "madrid",
            "barcelona",
            "amsterdam",
            "dublin",
            "york",
            "francisco",
            "seattle",
            "boston",
            "austin",
            "chicago",
            "toronto",
            "tokyo",
            "singapore",
            "sydney",
            "melbourne",
            "lisbon",
            "warsaw",
            "europe",
            "emea",
            "apac",
            "latam",
            "americas",
            "india",
            "spain",
            "germany",
            "france",
            "italy",
            "canada",
            "brazil",
            "mexico",
            "japan",
            "with",
            "from",
            "into",
            "over",
            "this",
            "that",
        ]
        .into_iter()
        .collect()
    })
}

fn baseline_tokens() -> &'static HashSet<&'static str> {
    static VALUES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    VALUES.get_or_init(|| {
        [
            "software",
            "engineer",
            "developer",
            "manager",
            "architect",
            "analyst",
            "designer",
            "consultant",
            "specialist",
            "platform",
            "systems",
            "services",
            "backend",
            "frontend",
            "full",
            "stack",
            "fullstack",
            "product",
        ]
        .into_iter()
        .collect()
    })
}

fn short_acronym_noise() -> &'static HashSet<&'static str> {
    static VALUES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    VALUES.get_or_init(|| {
        [
            "ALL", "AND", "FOR", "THE", "NEW", "FTE", "PTE", "LLC", "INC", "LTD", "SR", "JR", "II",
            "III", "IV", "VI",
        ]
        .into_iter()
        .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::{extract_levels, group_identity, role_fuzzy_match};

    #[test]
    fn role_matching_keeps_role_variants_and_sibling_guards() {
        assert!(role_fuzzy_match("Senior Data Engineer", "Sr Data Engineer"));
        assert!(role_fuzzy_match("VP | Engineering", "VP / Engineering"));
        assert!(!role_fuzzy_match(
            "Customer Success Manager, Enterprise",
            "Customer Success Manager, Commercial"
        ));
        assert!(!role_fuzzy_match(
            "Insurance Specialist II",
            "Insurance Specialist III"
        ));
        assert!(!role_fuzzy_match(
            "Enterprise Account Executive - DNB",
            "Enterprise Account Executive - FSI"
        ));
        assert!(role_fuzzy_match(
            "Senior Analytics Engineer",
            "Senior Engineer Analytics"
        ));
    }

    #[test]
    fn role_levels_and_non_latin_company_keys_are_preserved() {
        assert_eq!(
            extract_levels("Registered Nurse Level II / III"),
            [2, 3].into()
        );
        assert_eq!(group_identity("?", "Hays").unwrap().0, "?via:hays");
        assert_ne!(
            group_identity("公司甲", "").unwrap().0,
            group_identity("公司乙", "").unwrap().0
        );
    }
}
