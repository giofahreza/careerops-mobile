use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::posting_urls::read_tracker_url;

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Application {
    pub n: String,
    pub date: String,
    pub company: String,
    pub via: String,
    #[serde(skip)]
    pub via_present: bool,
    pub role: String,
    pub location: String,
    pub score: String,
    pub status: String,
    pub pdf: String,
    pub report: String,
    pub notes: String,
    pub url: String,
    pub apply_link: String,
    pub follow_up: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closes_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub posted_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reposted_at: Option<String>,
}

const REQUIRED_FIELDS: &[&str] = &["n", "company", "role", "score", "status"];

pub fn resolve_tracker_path(data_root: &Path, code_root: &Path) -> PathBuf {
    if let Ok(value) = env::var("CAREER_OPS_TRACKER") {
        let value = value.trim();
        if !value.is_empty() {
            let candidate = Path::new(value);
            let candidate = if candidate.is_absolute() {
                candidate.to_owned()
            } else {
                code_root.join(candidate)
            };
            return fs::canonicalize(&candidate).unwrap_or(candidate);
        }
    }
    let data_layout = data_root.join("data/applications.md");
    if data_layout.exists() {
        fs::canonicalize(&data_layout).unwrap_or(data_layout)
    } else {
        let legacy_layout = data_root.join("applications.md");
        fs::canonicalize(&legacy_layout).unwrap_or(legacy_layout)
    }
}

/// Invalidate the optional SQLite cache after a source-of-truth tracker write.
/// The legacy index is explicitly safe to delete: its next sync rebuilds every
/// row from Markdown. The Rust production path does not start Node to refresh it.
pub(crate) fn invalidate_derived_index(
    tracker_file: &Path,
    code_root: &Path,
) -> Result<(), String> {
    let override_path = env::var_os("CAREER_OPS_TRACKER_DB").filter(|value| !value.is_empty());
    let index_path = if let Some(path) = override_path {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            code_root.join(path)
        }
    } else if tracker_file
        .to_str()
        .is_some_and(|path| path.ends_with(".md"))
    {
        let mut path = tracker_file.to_path_buf();
        path.set_extension("db");
        path
    } else {
        let mut path = tracker_file.as_os_str().to_os_string();
        path.push(".db");
        PathBuf::from(path)
    };

    let same_path = match (
        fs::canonicalize(&index_path),
        fs::canonicalize(tracker_file),
    ) {
        (Ok(index), Ok(tracker)) => index == tracker,
        _ => index_path == tracker_file,
    };
    if same_path {
        return Err(format!(
            "Error: DB path must differ from the markdown path ({}).",
            tracker_file.display()
        ));
    }

    for suffix in ["-wal", "-shm", "-journal", ""] {
        let mut path = index_path.as_os_str().to_os_string();
        path.push(suffix);
        let _ = fs::remove_file(PathBuf::from(path));
    }
    Ok(())
}

pub fn load_header_aliases(data_root: &Path, code_root: &Path) -> HashMap<String, String> {
    let mut roots = vec![data_root];
    if data_root != code_root {
        roots.push(code_root);
    }
    for (index, root) in roots.iter().enumerate() {
        let file = root.join("tracker-aliases.json");
        let Ok(contents) = fs::read_to_string(file) else {
            continue;
        };
        let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&contents) else {
            continue;
        };
        let aliases: HashMap<String, String> = object
            .into_iter()
            .filter_map(|(key, value)| {
                value
                    .as_str()
                    .map(|value| (key.to_lowercase(), value.to_owned()))
            })
            .collect();
        let mapped: std::collections::HashSet<&str> =
            aliases.values().map(String::as_str).collect();
        if index + 1 < roots.len() && !REQUIRED_FIELDS.iter().all(|field| mapped.contains(field)) {
            continue;
        }
        return aliases;
    }
    serde_json::from_str(include_str!("../../career-ops-1.41.0/tracker-aliases.json"))
        .unwrap_or_default()
}

pub fn parse_applications(markdown: &str, data_root: &Path, code_root: &Path) -> Vec<Application> {
    parse_applications_with_aliases(markdown, &load_header_aliases(data_root, code_root))
}

fn parse_applications_with_aliases(
    markdown: &str,
    aliases: &HashMap<String, String>,
) -> Vec<Application> {
    let lines: Vec<&str> = markdown.split('\n').collect();
    let header = detect_header(&lines, aliases);
    let map = header.as_ref().map(|header| &header.columns);
    let mapped_width = map
        .and_then(|columns| columns.values().max())
        .map_or(0, |index| index + 1);
    let min_cells = 8.min(header.as_ref().map_or(8, |header| header.width));
    let mut rows = Vec::new();
    for raw in lines {
        let line = raw.trim();
        if !line.starts_with('|') {
            continue;
        }
        let cells = tracker_cells(line);
        if cells.len() < min_cells {
            continue;
        }
        if let Some(map) = map {
            if cells.len() < mapped_width {
                continue;
            }
            let get = |field: &str| {
                map.get(field)
                    .and_then(|index| cells.get(*index))
                    .cloned()
                    .unwrap_or_default()
            };
            let n = get("n");
            if n.is_empty() || !n.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            rows.push(Application {
                n,
                date: get("date"),
                company: get("company"),
                via: get("via"),
                via_present: map.contains_key("via"),
                role: get("role"),
                location: get("location"),
                score: get("score"),
                status: get("status"),
                pdf: get("pdf"),
                report: get("report"),
                notes: get("notes"),
                url: read_tracker_url(&get("url")),
                apply_link: get("applyLink"),
                follow_up: get("followUp"),
                ..Application::default()
            });
        } else {
            if cells.len() < 8
                || cells[0].is_empty()
                || !cells[0].bytes().all(|byte| byte.is_ascii_digit())
            {
                continue;
            }
            let notes = cells
                .iter()
                .skip(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(" | ");
            rows.push(Application {
                n: cells[0].clone(),
                date: cells[1].clone(),
                company: cells[2].clone(),
                role: cells[3].clone(),
                score: cells[4].clone(),
                status: cells[5].clone(),
                pdf: cells[6].clone(),
                report: cells[7].clone(),
                notes,
                ..Application::default()
            });
        }
    }
    rows
}

struct Header {
    columns: HashMap<String, usize>,
    width: usize,
}

fn detect_header(lines: &[&str], aliases: &HashMap<String, String>) -> Option<Header> {
    for raw in lines {
        let line = raw.trim();
        if !line.starts_with('|') {
            continue;
        }
        let cells = tracker_cells(line);
        let mut columns = HashMap::new();
        for (index, cell) in cells.iter().enumerate() {
            let Some(canonical) = aliases.get(&cell.to_lowercase()) else {
                continue;
            };
            let Some(web_field) = web_field(canonical) else {
                continue;
            };
            columns.insert(web_field.to_owned(), index);
        }
        if REQUIRED_FIELDS
            .iter()
            .all(|field| columns.contains_key(*field))
        {
            return Some(Header {
                columns,
                width: cells.len(),
            });
        }
    }
    None
}

fn web_field(canonical: &str) -> Option<&'static str> {
    match canonical {
        "num" => Some("n"),
        "date" => Some("date"),
        "company" => Some("company"),
        "via" => Some("via"),
        "role" => Some("role"),
        "location" => Some("location"),
        "score" => Some("score"),
        "status" => Some("status"),
        "pdf" => Some("pdf"),
        "report" => Some("report"),
        "notes" => Some("notes"),
        "url" => Some("url"),
        "applylink" => Some("applyLink"),
        "followup" => Some("followUp"),
        _ => None,
    }
}

fn tracker_cells(line: &str) -> Vec<String> {
    let parts: Vec<String> = line.split('|').map(|cell| cell.trim().to_owned()).collect();
    let end = if line.trim_end().ends_with('|') {
        parts.len().saturating_sub(1)
    } else {
        parts.len()
    };
    parts
        .into_iter()
        .skip(1)
        .take(end.saturating_sub(1))
        .collect()
}

pub fn is_iso_day(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let Some(year) = value[..4].parse::<i32>().ok() else {
        return false;
    };
    let Some(month) = value[5..7].parse::<u32>().ok() else {
        return false;
    };
    let Some(day) = value[8..].parse::<u32>().ok() else {
        return false;
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return false,
    };
    day >= 1 && day <= days
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, path::Path};

    use super::{parse_applications_with_aliases, tracker_cells};

    fn aliases() -> HashMap<String, String> {
        serde_json::from_str(include_str!("../../career-ops-1.41.0/tracker-aliases.json"))
            .unwrap_or_else(|_| {
                HashMap::from([
                    ("#".into(), "num".into()),
                    ("date".into(), "date".into()),
                    ("company".into(), "company".into()),
                    ("via".into(), "via".into()),
                    ("role".into(), "role".into()),
                    ("location".into(), "location".into()),
                    ("score".into(), "score".into()),
                    ("status".into(), "status".into()),
                    ("pdf".into(), "pdf".into()),
                    ("report".into(), "report".into()),
                    ("notes".into(), "notes".into()),
                    ("url".into(), "url".into()),
                    ("apply link".into(), "applylink".into()),
                    ("follow-up".into(), "followup".into()),
                ])
            })
    }

    #[test]
    fn header_aliases_emit_every_application_field() {
        let markdown = "| Num | Date | Company | Via | Role | Location | Score | Status | PDF | Report | Notes | URL | Apply Link | Follow-up |\n| 2 | 2026-01-02 | Example | Agency | Engineer | Remote | 4/5 | Applied | ✅ | [2](report.md) | Note | [job](https://jobs.example/a) | [apply](https://jobs.example/apply) | 2026-01-03 |";
        let rows = parse_applications_with_aliases(markdown, &aliases());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].n, "2");
        assert_eq!(rows[0].via, "Agency");
        assert_eq!(rows[0].location, "Remote");
        assert_eq!(rows[0].url, "https://jobs.example/a");
        assert_eq!(rows[0].apply_link, "[apply](https://jobs.example/apply)");
        assert_eq!(rows[0].follow_up, "2026-01-03");
    }

    #[test]
    fn old_fixed_tracker_rows_keep_notes_and_drop_invalid_numbers() {
        let rows = parse_applications_with_aliases(
            "| # | Date | Company | Role | Score | Status | PDF | Report | Notes | URL |\n|--|--|--|--|--|--|--|--|--|--|\n| x | 2026-01-01 | ignored | ignored | 0 | New | - | - | - | - |\n| 9 | 2026-01-02 | Acme | Engineer | 4/5 | Applied | ✅ | [9](report.md) | A note | https://jobs.example/a |",
            &HashMap::new(),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].notes, "A note | https://jobs.example/a");
        assert!(rows[0].url.is_empty());
    }

    #[test]
    fn markdown_table_cells_tolerate_rows_without_a_trailing_pipe() {
        assert_eq!(tracker_cells("| a | b | c"), ["a", "b", "c"]);
        assert_eq!(tracker_cells("| a | b | c |"), ["a", "b", "c"]);
    }

    #[test]
    fn system_alias_file_fallback_is_read_from_the_code_root() {
        let code_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../career-ops-1.41.0");
        assert!(!super::load_header_aliases(Path::new("/missing/data"), &code_root).is_empty());
    }
}
