use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader},
    path::Path,
};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::json;

use crate::{
    AppState, posting_urls,
    tracker::{self, Application},
};

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxJob {
    pub url: String,
    pub company: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compensation: Option<String>,
    pub done: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub posted_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank_stamp: Option<String>,
}

pub(crate) struct StructuralData {
    pub applications: Vec<Application>,
    pub inbox: Vec<InboxJob>,
    pub tracker_markdown: Option<String>,
    pub pipeline_markdown: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PipelineResponse {
    inbox: Vec<InboxJob>,
    applications: Vec<Application>,
    root: String,
    root_exists: bool,
}

pub async fn get(State(state): State<AppState>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    match load_pipeline(data_root, code_root) {
        Ok(response) => Json(response).into_response(),
        Err(()) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read the user's pipeline data.",
        ),
    }
}

fn load_pipeline(data_root: &Path, code_root: &Path) -> Result<PipelineResponse, ()> {
    let scan_history = read_scan_history(data_root)?;
    let mut applications = read_applications(data_root, code_root)?;
    let mut inbox = read_inbox(data_root)?;
    reconcile_inbox(&applications, &mut inbox);
    for job in &mut inbox {
        if job.posted_at.is_none() {
            job.posted_at = scan_history.first_seen.get(&job.url).cloned();
        }
    }
    for application in &mut applications {
        let Some(href) = posting_urls::posting_href(&application.url) else {
            continue;
        };
        application.closes_at = scan_history.close_date_for(&href);
    }

    Ok(PipelineResponse {
        inbox,
        applications,
        root: data_root.display().to_string(),
        root_exists: data_root.exists(),
    })
}

fn read_applications(data_root: &Path, code_root: &Path) -> Result<Vec<Application>, ()> {
    let file = tracker::resolve_tracker_path(data_root, code_root);
    let contents = match fs::read_to_string(file) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    Ok(tracker::parse_applications(&contents, data_root, code_root))
}

pub(crate) fn read_structural_data(
    data_root: &Path,
    code_root: &Path,
) -> Result<StructuralData, ()> {
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let tracker_markdown = read_optional_text(&tracker_path)?;
    let applications = tracker_markdown
        .as_deref()
        .map(|text| tracker::parse_applications(text, data_root, code_root))
        .unwrap_or_default();

    let pipeline_path = data_root.join("data/pipeline.md");
    let pipeline_markdown = read_optional_text(&pipeline_path)?;
    let mut inbox = pipeline_markdown
        .as_deref()
        .map(parse_inbox)
        .unwrap_or_default();
    reconcile_inbox(&applications, &mut inbox);

    Ok(StructuralData {
        applications,
        inbox,
        tracker_markdown,
        pipeline_markdown,
    })
}

fn read_optional_text(path: &Path) -> Result<Option<String>, ()> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn read_inbox(data_root: &Path) -> Result<Vec<InboxJob>, ()> {
    let path = data_root.join("data/pipeline.md");
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    Ok(parse_inbox(&text))
}

pub fn parse_inbox(markdown: &str) -> Vec<InboxJob> {
    let mut jobs = Vec::new();
    for line in markdown.split('\n') {
        let Some((done, content)) = checkbox_row(line) else {
            continue;
        };
        let cells: Vec<String> = content
            .split('|')
            .map(|cell| cell.trim().to_owned())
            .collect();
        let Some(url_index) = cells.iter().position(|cell| row_target(cell)) else {
            continue;
        };
        let mut positional = Vec::new();
        let mut labels: HashMap<String, String> = HashMap::new();
        for (index, segment) in cells.iter().enumerate().skip(url_index + 1) {
            if index >= url_index + 3
                && let Some((key, value)) = labeled_segment(segment)
            {
                labels.insert(key, value);
            } else {
                positional.push(segment.clone());
            }
        }
        let posted_at = labels
            .get("posted")
            .filter(|value| is_iso_day_syntax(value))
            .cloned();
        let rank_stamp = labels
            .get("rank")
            .filter(|value| !value.is_empty())
            .cloned();
        jobs.push(InboxJob {
            done,
            url: cells[url_index].clone(),
            company: positional.first().cloned().unwrap_or_default(),
            role: positional.get(1).cloned().unwrap_or_default(),
            location: nonempty(positional.get(2)),
            compensation: nonempty(positional.get(3)),
            posted_at,
            rank_stamp,
        });
    }
    jobs
}

fn checkbox_row(line: &str) -> Option<(bool, &str)> {
    let mut value = line.trim_start().strip_prefix('-')?.trim_start();
    value = value.strip_prefix('[')?;
    let mark = value.chars().next()?;
    if !matches!(mark, ' ' | 'x' | 'X') {
        return None;
    }
    value = value
        .get(mark.len_utf8()..)?
        .strip_prefix(']')?
        .trim_start();
    (!value.is_empty()).then_some((mark.eq_ignore_ascii_case(&'x'), value))
}

fn row_target(value: &str) -> bool {
    value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || value
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || value
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("local:"))
            && value.chars().nth(6).is_some_and(|ch| !ch.is_whitespace())
}

fn labeled_segment(segment: &str) -> Option<(String, String)> {
    let (name, value) = segment.split_once(':')?;
    let key = name.to_ascii_lowercase();
    if !["posted", "trust", "yrs", "note", "rank"].contains(&key.as_str()) {
        return None;
    }
    let value = value.strip_prefix(char::is_whitespace)?;
    Some((key, value.trim().to_owned()))
}

fn nonempty(value: Option<&String>) -> Option<String> {
    value.filter(|value| !value.is_empty()).cloned()
}

fn is_iso_day_syntax(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
}

fn reconcile_inbox(applications: &[Application], inbox: &mut [InboxJob]) {
    let tracked: HashSet<String> = applications
        .iter()
        .filter_map(|application| {
            let url = posting_urls::read_tracker_url(&application.url);
            posting_urls::canonical_job_key(&url)
        })
        .collect();
    for job in inbox {
        if job.done {
            continue;
        }
        if posting_urls::canonical_job_key(&job.url).is_some_and(|key| tracked.contains(&key)) {
            job.done = true;
        }
    }
}

#[derive(Default)]
struct ScanHistory {
    first_seen: HashMap<String, String>,
    close_by_key: HashMap<String, String>,
    close_added_keys: HashSet<String>,
    close_sources: Vec<CloseSource>,
}

struct CloseSource {
    url: String,
    status: String,
    day: String,
}

impl ScanHistory {
    fn close_date_for(&self, url: &str) -> Option<String> {
        if let Some(key) = posting_urls::normalize_url(url)
            && let Some(day) = self.close_by_key.get(&key)
        {
            return Some(day.clone());
        }
        let mut day = None;
        let mut pinned = false;
        let mut found = false;
        for source in &self.close_sources {
            if !posting_urls::same_posting_relation(&source.url, url) {
                continue;
            }
            found = true;
            if source.status == "added" {
                pinned = true;
                day = Some(source.day.clone());
                continue;
            }
            if pinned && is_observational_status(&source.status) {
                continue;
            }
            day = Some(source.day.clone());
        }
        found.then_some(day).flatten()
    }
}

fn read_scan_history(data_root: &Path) -> Result<ScanHistory, ()> {
    let path = data_root.join("data/scan-history.tsv");
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ScanHistory::default());
        }
        Err(_) => return Err(()),
    };
    let mut index = ScanHistory::default();
    let reader = BufReader::new(file);
    let mut first_line = true;
    for line in reader.lines() {
        let mut line = line.map_err(|_| ())?;
        if first_line {
            first_line = false;
            if let Some(stripped) = line.strip_prefix('\u{feff}') {
                line = stripped.to_owned();
            }
            if line.starts_with("url\t") {
                continue;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        let cells: Vec<String> = line.split('\t').map(unescape_formula_cell).collect();
        let url = cells.first().cloned().unwrap_or_default();
        if !url.is_empty()
            && let Some(first_seen) = cells.get(1).filter(|day| is_iso_day_syntax(day))
            && !index.first_seen.contains_key(&url)
        {
            index.first_seen.insert(url.clone(), first_seen.clone());
        }
        let status = cells.get(5).cloned().unwrap_or_default();
        let Some(day) = cells.get(15).and_then(|value| closes_at_iso(value)) else {
            continue;
        };
        let Some(key) = posting_urls::normalize_url(&url) else {
            continue;
        };
        index.close_sources.push(CloseSource {
            url: url.clone(),
            status: status.clone(),
            day: day.clone(),
        });
        if status == "added" {
            index.close_added_keys.insert(key.clone());
            index.close_by_key.insert(key, day);
            continue;
        }
        if index.close_added_keys.contains(&key) && is_observational_status(&status) {
            continue;
        }
        index.close_by_key.insert(key, day);
    }
    Ok(index)
}

pub(crate) fn read_first_seen(data_root: &Path, url: &str) -> Option<String> {
    read_scan_history(data_root)
        .ok()?
        .first_seen
        .get(url)
        .cloned()
}

fn unescape_formula_cell(cell: &str) -> String {
    if !cell.starts_with('\'') {
        return cell.to_owned();
    }
    let apostrophes = cell.bytes().take_while(|byte| *byte == b'\'').count();
    if cell
        .as_bytes()
        .get(apostrophes)
        .is_some_and(|byte| matches!(byte, b'=' | b'+' | b'-' | b'@'))
    {
        cell[1..].to_owned()
    } else {
        cell.to_owned()
    }
}

fn is_observational_status(status: &str) -> bool {
    matches!(
        status,
        "skipped_title"
            | "skipped_location"
            | "skipped_age"
            | "skipped_no_apply_control"
            | "skipped_content"
            | "skipped_visa"
            | "skipped_country_eligibility"
            | "skipped_experience"
    )
}

fn closes_at_iso(value: &str) -> Option<String> {
    let text = value.trim();
    if tracker::is_iso_day(text) {
        return Some(text.to_owned());
    }
    let (day, rest) = text.split_once('T')?;
    if !tracker::is_iso_day(day) {
        return None;
    }
    let mut rest = rest;
    let zone_index = rest.find(['Z', '+', '-']).unwrap_or(rest.len());
    let zone = rest[zone_index..].to_owned();
    rest = &rest[..zone_index];
    let (clock, fraction) = rest
        .split_once('.')
        .map_or((rest, None), |(clock, fraction)| (clock, Some(fraction)));
    let parts: Vec<_> = clock.split(':').collect();
    if (parts.len() != 2 && parts.len() != 3)
        || (fraction.is_some() && parts.len() != 3)
        || fraction.is_some_and(|value| {
            value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    let hours = parts[0].parse::<i32>().ok()?;
    let minutes = parts[1].parse::<i32>().ok()?;
    let seconds = parts
        .get(2)
        .map_or(Some(0), |value| value.parse::<i32>().ok())?;
    if hours > 23 || minutes > 59 || seconds > 59 || fraction.is_some_and(str::is_empty) {
        return None;
    }
    let offset = if zone.is_empty() || zone == "Z" {
        0
    } else {
        let sign = if zone.starts_with('+') {
            1
        } else if zone.starts_with('-') {
            -1
        } else {
            return None;
        };
        let digits: String = zone[1..].chars().filter(|ch| *ch != ':').collect();
        if digits.len() != 4 {
            return None;
        }
        let offset_hours = digits[..2].parse::<i32>().ok()?;
        let offset_minutes = digits[2..].parse::<i32>().ok()?;
        if offset_hours > 14 || offset_minutes > 59 {
            return None;
        }
        sign * (offset_hours * 60 + offset_minutes)
    };
    let utc_minutes = hours * 60 + minutes - offset;
    if utc_minutes < 0 {
        return previous_day(day);
    }
    if utc_minutes >= 24 * 60 {
        return next_day(day);
    }
    Some(day.to_owned())
}

fn previous_day(day: &str) -> Option<String> {
    shift_day(day, -1)
}

fn next_day(day: &str) -> Option<String> {
    shift_day(day, 1)
}

fn shift_day(day: &str, shift: i32) -> Option<String> {
    let year = day[..4].parse::<i32>().ok()?;
    let month = day[5..7].parse::<u32>().ok()?;
    let day_num = day[8..].parse::<u32>().ok()?;
    let mut y = year;
    let mut m = month;
    let mut d = day_num as i32 + shift;
    if d < 1 {
        if m == 1 {
            y -= 1;
            m = 12;
        } else {
            m -= 1;
        }
        d = days_in_month(y, m) as i32;
    } else if d > days_in_month(y, m) as i32 {
        d = 1;
        if m == 12 {
            y += 1;
            m = 1;
        } else {
            m += 1;
        }
    }
    (0..=9999)
        .contains(&y)
        .then(|| format!("{y:04}-{m:02}-{d:02}"))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use axum::{body::to_bytes, http::Request};
    use serde_json::Value;
    use tower::ServiceExt;

    use crate::{app_with_data_root, origin_guard::AccessPolicy};

    use super::{closes_at_iso, parse_inbox};

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "career-ops-rust-pipeline-{}-{}",
                std::process::id(),
                NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(root.join("data")).unwrap();
            Self(root)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn inbox_parser_keeps_positional_columns_and_labels() {
        let jobs = parse_inbox(
            "- [ ] #42 | https://example.test/jobs/42 | Acme | Engineer | Remote: US | USD 120k | posted: 2026-07-14 | rank: 4.2/5 — Strong\r\n- [x] local:jds/role.md | Example | Writer",
        );
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].url, "https://example.test/jobs/42");
        assert_eq!(jobs[0].location.as_deref(), Some("Remote: US"));
        assert_eq!(jobs[0].compensation.as_deref(), Some("USD 120k"));
        assert_eq!(jobs[0].posted_at.as_deref(), Some("2026-07-14"));
        assert_eq!(jobs[0].rank_stamp.as_deref(), Some("4.2/5 — Strong"));
        assert!(jobs[1].done);
        assert_eq!(jobs[1].url, "local:jds/role.md");
    }

    #[test]
    fn inbox_labels_do_not_consume_company_or_role_cells() {
        let jobs = parse_inbox(
            "- [ ] https://example.test | note: Company | role: Engineer | posted: 2026-07-14",
        );
        assert_eq!(jobs[0].company, "note: Company");
        assert_eq!(jobs[0].role, "role: Engineer");
        assert!(jobs[0].location.is_none());
    }

    #[test]
    fn close_date_timezone_offsets_use_the_utc_calendar_day() {
        assert_eq!(
            closes_at_iso("2026-01-01T00:30:00+02:00").as_deref(),
            Some("2025-12-31")
        );
        assert_eq!(
            closes_at_iso("2026-12-31T23:45:00-02:00").as_deref(),
            Some("2027-01-01")
        );
        assert_eq!(closes_at_iso("2026-02-29"), None);
        assert_eq!(closes_at_iso("2028-02-29"), Some("2028-02-29".into()));
    }

    #[tokio::test]
    async fn pipeline_route_joins_tracker_inbox_and_scan_history() {
        let root = TempRoot::new();
        fs::write(
            root.0.join("tracker-aliases.json"),
            include_str!("../../career-ops-1.41.0/tracker-aliases.json"),
        )
        .unwrap();
        fs::write(
            root.0.join("data/applications.md"),
            "| # | Date | Company | Role | Score | Status | PDF | Report | Notes | URL |\n| 3 | 2026-01-02 | Acme | Engineer | 4/5 | Applied | ✅ | [3](report.md) | note | https://boards.greenhouse.io/acme/jobs/42 |",
        )
        .unwrap();
        fs::write(
            root.0.join("data/pipeline.md"),
            "- [ ] https://job-boards.greenhouse.io/acme/jobs/42?utm_source=mail | Acme | Engineer\n- [ ] https://example.test/new | NewCo | Analyst",
        )
        .unwrap();
        fs::write(
            root.0.join("data/scan-history.tsv"),
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\tlisting_key\tcloses_at\nhttps://boards.greenhouse.io/acme/jobs/42\t2026-01-01\t\t\t\tadded\t\t\t\t\t\t\t\t\t\t2026-02-03\nhttps://example.test/new\t2026-01-04\t\t\t\tadded\t\t\t\t\t\t\t\t\t\t2027-02-03\n",
        )
        .unwrap();

        let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/pipeline")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["root"], root.0.display().to_string());
        assert_eq!(value["rootExists"], true);
        assert_eq!(value["inbox"][0]["done"], true);
        assert_eq!(value["inbox"][1]["postedAt"], "2026-01-04");
        assert_eq!(value["applications"][0]["closesAt"], "2026-02-03");
        assert_eq!(value["applications"][0]["applyLink"], "");
    }

    #[tokio::test]
    async fn missing_pipeline_files_return_empty_views_without_creating_data() {
        let root = TempRoot::new();
        let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/pipeline")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["inbox"], serde_json::json!([]));
        assert_eq!(value["applications"], serde_json::json!([]));
        assert!(!root.0.join("data/pipeline.md").exists());
        assert!(!root.0.join("data/applications.md").exists());
    }
}
