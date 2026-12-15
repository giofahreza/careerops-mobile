use std::{
    fs,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::Local;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::form_urlencoded;

use crate::{
    AppState,
    answer_planner::{self, DraftError},
    followups_log::{FollowupsLockError, with_report_lock},
    posting_urls::first_markdown_link_target,
    tracker,
};

const MAX_QUESTIONS: usize = 40;
const MAX_QUESTION_CHARS: usize = 2_000;
pub(crate) const MAX_ANSWER_CHARS: usize = 20_000;
const UNREADABLE_ANSWERS_SECTION: &str = "this report already has an Application Answers section that could not be read, and saving replaces the whole section. Update application-answers.mjs in your career-ops checkout, then try again.";

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Source {
    Saved,
    BlockH,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Question {
    pub(crate) question: String,
    pub(crate) answer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_words: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AnswersResponse {
    present: bool,
    date: String,
    state: String,
    free_text: Vec<Question>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Source>,
}

impl AnswersResponse {
    fn empty(present: bool) -> Self {
        Self {
            present,
            date: String::new(),
            state: String::new(),
            free_text: Vec::new(),
            source: None,
        }
    }
}

#[derive(Clone, Default)]
struct Snapshot {
    date: String,
    state: String,
    free_text: Vec<Question>,
    selections: Vec<CompactEntry>,
    field_values: Vec<CompactEntry>,
    files: Vec<FileEntry>,
}

#[derive(Clone)]
struct CompactEntry {
    label: String,
    value: String,
}

#[derive(Clone)]
struct FileEntry {
    label: String,
    path: String,
    version: String,
}

struct ParsedSection {
    readable: bool,
    snapshot: Snapshot,
    version: Option<u64>,
    content_hash: Option<String>,
    supersedes: Option<String>,
    history: Vec<String>,
    has_structure: bool,
    unconsumed: Vec<String>,
}

impl ParsedSection {
    fn absent() -> Self {
        Self {
            readable: true,
            snapshot: Snapshot::default(),
            version: None,
            content_hash: None,
            supersedes: None,
            history: Vec::new(),
            has_structure: false,
            unconsumed: Vec::new(),
        }
    }

    fn has_version_metadata(&self) -> bool {
        self.version.is_some() || self.content_hash.is_some()
    }
}

struct SectionSpan {
    start: usize,
    body_start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
struct GroupSpan {
    start: usize,
    body_start: usize,
    end: usize,
    heading: &'static str,
}

#[derive(Default)]
struct VersionMetadata {
    version: Option<u64>,
    content_hash: Option<String>,
    supersedes: Option<String>,
}

enum SaveError {
    Unreadable,
    Failed(String),
}

fn sanitize_questions(raw: Option<&Value>) -> Vec<Question> {
    let Some(Value::Array(entries)) = raw else {
        return Vec::new();
    };
    let mut questions = Vec::new();
    for entry in entries.iter().take(MAX_QUESTIONS) {
        let record = entry.as_object();
        let question = js_string(
            record
                .and_then(|record| record.get("question"))
                .filter(|value| !value.is_null()),
        );
        let question = take_utf16_units(js_trim(&question), MAX_QUESTION_CHARS);
        if question.is_empty() {
            continue;
        }
        let answer = js_string(
            record
                .and_then(|record| record.get("answer"))
                .filter(|value| !value.is_null()),
        );
        let answer = take_utf16_units(&answer, MAX_ANSWER_CHARS);
        questions.push(Question {
            max_words: word_cap_from(&question),
            question,
            answer,
        });
    }
    questions
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    js_string(Some(value))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
}

fn inline(value: &str) -> String {
    value
        .split(|character: char| character.is_whitespace() || character == '\u{feff}')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let number = request.uri().query().unwrap_or_default().as_bytes();
    let number = form_urlencoded::parse(number)
        .find(|(key, _)| key == "n")
        .map(|(_, value)| value.trim().to_owned())
        .unwrap_or_default();
    if number.is_empty() {
        return error(StatusCode::BAD_REQUEST, "a report number is required");
    }

    let Some(data_root) = state.data_root.as_deref() else {
        return error(StatusCode::BAD_REQUEST, "data root refused");
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let Some(report) = find_report_file(&number, data_root, code_root) else {
        return error(
            StatusCode::NOT_FOUND,
            format!("no report found for #{number}"),
        );
    };

    let response = match fs::read(&report) {
        Ok(bytes) => read_answers(&String::from_utf8_lossy(&bytes)),
        // The legacy reader keeps the page displayable after a report read
        // failure, but marks the section present so a later save cannot replace
        // content that was not actually read. `readable` is intentionally not
        // returned to the browser.
        Err(_) => AnswersResponse::empty(true),
    };
    Json(response).into_response()
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, "bad json"),
    };
    let decoded = String::from_utf8_lossy(&bytes);
    let Ok(Value::Object(body)) = serde_json::from_str::<Value>(&decoded) else {
        return error(StatusCode::BAD_REQUEST, "bad json");
    };

    let number = js_string(body.get("n").filter(|value| !value.is_null()));
    let number = js_trim(&number).to_owned();
    if number.is_empty() {
        return error(StatusCode::BAD_REQUEST, "a report number is required");
    }
    let Some(data_root) = state.data_root.as_deref() else {
        return error(StatusCode::BAD_REQUEST, "data root refused");
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let Some(report) = find_report_file(&number, data_root, code_root) else {
        return error(
            StatusCode::NOT_FOUND,
            format!("no report found for #{number}"),
        );
    };

    let questions = sanitize_questions(body.get("questions"));
    if questions.is_empty() {
        return error(StatusCode::BAD_REQUEST, "add at least one question");
    }
    if body.get("draft").is_some_and(js_truthy) {
        // Refuse before spending planner time if the report already contains an
        // answer section the Rust reader cannot safely preserve. The save path
        // re-reads under the shared lock after drafting, because another writer
        // can update the other answer groups while the model is running.
        let current = match fs::read(&report) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => {
                return error(StatusCode::CONFLICT, UNREADABLE_ANSWERS_SECTION);
            }
        };
        if !parse_section(&current.replace("\r\n", "\n")).readable {
            return error(StatusCode::CONFLICT, UNREADABLE_ANSWERS_SECTION);
        }

        let cli_id = js_string(body.get("cliId").filter(|value| !value.is_null()));
        let cli_id = js_trim(&cli_id).to_owned();
        let draft = match answer_planner::draft(data_root, &report, &cli_id, &questions).await {
            Ok(draft) => draft,
            Err(DraftError::NoCliSelected) => {
                return error(StatusCode::BAD_REQUEST, "no CLI selected to draft with");
            }
            Err(DraftError::CliNotFound(id)) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!("CLI '{id}' not found on this machine"),
                );
            }
            Err(DraftError::UnsupportedCli(id)) => {
                return error(
                    StatusCode::NOT_IMPLEMENTED,
                    format!(
                        "CLI '{id}' has no verified read-only drafting fence in the Rust server; choose Claude Code, Codex, or Pi"
                    ),
                );
            }
            Err(DraftError::PromptSourcesUnreadable) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not read the answer drafting sources",
                );
            }
            Err(DraftError::CouldNotStart) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the planner produced no output",
                );
            }
            Err(DraftError::KilledBeforeAnswering) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the planner was killed before answering",
                );
            }
            Err(DraftError::NoOutput) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the planner produced no output",
                );
            }
            Err(DraftError::InvalidOutput) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not read the planner's answer",
                );
            }
            Err(DraftError::CliRefused(message)) => {
                return error(StatusCode::INTERNAL_SERVER_ERROR, message);
            }
        };

        let requested_state = body.get("state").and_then(Value::as_str);
        if let Err(response) = save_locked(&report, &draft.questions, requested_state, true).await {
            return response;
        }
        if let Some(note) = draft.note {
            Json(json!({
                "ok": true,
                "questions": draft.questions,
                "drafted": draft.drafted,
                "note": note,
            }))
            .into_response()
        } else {
            Json(json!({
                "ok": true,
                "questions": draft.questions,
                "drafted": draft.drafted,
                "truncated": draft.truncated,
            }))
            .into_response()
        }
    } else {
        let requested_state = body.get("state").and_then(Value::as_str);
        if let Err(response) = save_locked(&report, &questions, requested_state, false).await {
            return response;
        }
        Json(json!({"ok": true, "questions": questions, "drafted": 0})).into_response()
    }
}

async fn save_locked(
    report: &Path,
    questions: &[Question],
    requested_state: Option<&str>,
    drafted: bool,
) -> Result<(), Response> {
    match with_report_lock(report, || save_report(report, questions, requested_state)).await {
        Err(FollowupsLockError::Busy) => Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "could not save: report is busy: {}; retry saving the answers",
                report.display()
            ),
        )),
        Err(FollowupsLockError::Io(write_error)) => Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not save: {write_error}"),
        )),
        Ok(Err(SaveError::Unreadable)) => {
            Err(error(StatusCode::CONFLICT, UNREADABLE_ANSWERS_SECTION))
        }
        Ok(Err(SaveError::Failed(message))) => Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            if drafted {
                format!("drafted, but could not save: {message}")
            } else {
                format!("could not save: {message}")
            },
        )),
        Ok(Ok(())) => Ok(()),
    }
}

fn save_report(
    report: &Path,
    questions: &[Question],
    requested_state: Option<&str>,
) -> Result<(), SaveError> {
    let bytes = fs::read(report).map_err(|_| SaveError::Unreadable)?;
    let text = String::from_utf8_lossy(&bytes);
    let updated = update_report(&text, questions, requested_state)?;
    fs::write(report, updated).map_err(|error| SaveError::Failed(error.to_string()))
}

fn update_report(
    report: &str,
    questions: &[Question],
    requested_state: Option<&str>,
) -> Result<String, SaveError> {
    let normalized_report = report.replace("\r\n", "\n");
    let mut current = parse_section(&normalized_report);
    if !current.readable {
        return Err(SaveError::Unreadable);
    }

    let state = match requested_state {
        Some("filled") => "filled",
        Some("submitted") => "submitted",
        _ if current.snapshot.state == "submitted" => "submitted",
        _ => "filled",
    }
    .to_owned();
    let snapshot = Snapshot {
        date: Local::now().format("%Y-%m-%d").to_string(),
        state,
        free_text: questions.to_vec(),
        selections: current.snapshot.selections.clone(),
        field_values: current.snapshot.field_values.clone(),
        files: current.snapshot.files.clone(),
    };

    let new_hash = content_hash(&snapshot);
    let Some(span) = section_span(&normalized_report) else {
        let section = render_full_section(&snapshot, 1, &new_hash, None, &[]);
        let updated = format!("{}\n\n{}\n", normalized_report.trim_end(), section);
        return Ok(restore_line_endings(updated, report));
    };

    let previous_state = if current.snapshot.state.is_empty() {
        "filled"
    } else {
        current.snapshot.state.as_str()
    };
    let previous_hash_observed = if current.readable || previous_state == "submitted" {
        content_hash(&current.snapshot)
    } else {
        String::new()
    };
    let body_diverged = current
        .content_hash
        .as_ref()
        .is_some_and(|sealed| current.readable && sealed != &previous_hash_observed);
    let previous_hash = if body_diverged {
        previous_hash_observed.clone()
    } else {
        current
            .content_hash
            .clone()
            .unwrap_or_else(|| previous_hash_observed.clone())
    };
    let sealed_hash = (!body_diverged)
        .then(|| current.content_hash.clone())
        .flatten();
    let diverged_provenance = body_diverged
        .then_some("edited after sealing (body does not match the stored Content-Hash)");

    let same_content =
        previous_hash == new_hash && (current.readable || current.has_version_metadata());
    let is_replay = same_content
        && previous_state == snapshot.state
        && (current.has_version_metadata() || previous_state == "submitted");
    let has_structure =
        current.has_version_metadata() || previous_state == "submitted" || current.has_structure;
    if !is_replay && has_structure && !current.unconsumed.is_empty() {
        let count = current.unconsumed.len();
        let joined = current.unconsumed.join(" | ");
        return Err(SaveError::Failed(format!(
            "Application Answers section has {count} line{} outside the answer groups that a rewrite would drop: {joined}",
            if count == 1 { "" } else { "s" }
        )));
    }

    let mut version = current.version.unwrap_or(1);
    let mut supersedes = current.supersedes.clone();

    if same_content {
        if previous_state == snapshot.state {
            if current.has_version_metadata() || previous_state == "submitted" {
                return Ok(restore_line_endings(normalized_report, report));
            }
        } else if previous_state == "filled" && snapshot.state == "submitted" {
            // A pure promotion keeps the current version and does not archive a duplicate.
        } else if previous_state == "submitted" && snapshot.state == "filled" {
            current.history.push(format_archive_block(
                &current.snapshot,
                current.version,
                sealed_hash.as_deref(),
                if sealed_hash.is_none() {
                    Some(&previous_hash)
                } else {
                    None
                },
                diverged_provenance.or_else(|| {
                    (!current.has_version_metadata())
                        .then_some("prior-on-disk (unsealed before versioning)")
                }),
                current.supersedes.as_deref(),
            ));
            version = current.version.map_or(1, |old| old + 1);
            supersedes = Some(if current.has_version_metadata() {
                format!(
                    "Version {} ({})",
                    current.version.unwrap_or(1),
                    sealed_hash.as_deref().unwrap_or(&previous_hash)
                )
            } else {
                format!("prior-on-disk ({previous_hash})")
            });
        }
    } else if current.has_version_metadata() || current.readable || previous_state == "submitted" {
        let observed = if previous_hash.is_empty() {
            content_hash(&current.snapshot)
        } else {
            previous_hash.clone()
        };
        current.history.push(format_archive_block(
            &current.snapshot,
            current.version,
            sealed_hash.as_deref(),
            if sealed_hash.is_none() {
                Some(&observed)
            } else {
                None
            },
            diverged_provenance.or_else(|| {
                (!current.has_version_metadata())
                    .then_some("prior-on-disk (unsealed before versioning)")
            }),
            current.supersedes.as_deref(),
        ));
        version = current.version.map_or(1, |old| old + 1);
        supersedes = Some(if current.has_version_metadata() {
            format!(
                "Version {} ({})",
                current.version.unwrap_or(1),
                sealed_hash.as_deref().unwrap_or(&observed)
            )
        } else {
            format!("prior-on-disk ({observed})")
        });
    } else {
        version = 1;
        supersedes = None;
    }

    let section = render_full_section(
        &snapshot,
        version,
        &new_hash,
        supersedes.as_deref(),
        &current.history,
    );
    let before = normalized_report[..span.start].trim_end();
    let after = &normalized_report[span.end..];
    let updated = [before, &section, after]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let updated = if updated.ends_with('\n') {
        updated
    } else {
        format!("{updated}\n")
    };
    Ok(restore_line_endings(updated, report))
}

fn restore_line_endings(updated: String, original: &str) -> String {
    if original.contains("\r\n") {
        updated.replace('\n', "\r\n")
    } else {
        updated
    }
}

fn section_span(report: &str) -> Option<SectionSpan> {
    let (start, body_start) = find_unfenced_heading(report, 0, is_answers_heading)?;
    let (end, _) = find_unfenced_heading(report, body_start, is_section_end)
        .unwrap_or((report.len(), report.len()));
    Some(SectionSpan {
        start,
        body_start,
        end,
    })
}

fn parse_section(report: &str) -> ParsedSection {
    let Some(span) = section_span(report) else {
        return ParsedSection::absent();
    };
    let body = report[span.body_start..span.end].to_owned();
    let groups = group_spans(&body);
    let free_text = group_content(&body, &groups, "### Free-text answers").unwrap_or_default();
    let selections = group_content(&body, &groups, "### Selections made").unwrap_or_default();
    let fields = group_content(&body, &groups, "### Other field values").unwrap_or_default();
    let files = group_content(&body, &groups, "### Files used").unwrap_or_default();
    let history_body = group_content(&body, &groups, "### Version history").unwrap_or_default();
    let snapshot = Snapshot {
        date: metadata_value(&body, "Date").unwrap_or_default(),
        state: metadata_value(&body, "State")
            .unwrap_or_default()
            .to_lowercase(),
        free_text: parse_qa_entries(free_text),
        selections: parse_compact_entries(selections),
        field_values: parse_compact_entries(fields),
        files: parse_file_entries(files),
    };
    let metadata = version_metadata(&body);
    let unconsumed = unconsumed_section_lines(&body, &groups);
    let has_structure = groups
        .iter()
        .any(|group| group.heading != "### Version history");
    ParsedSection {
        readable: qa_entries_readable(free_text)
            && compact_entries_readable(selections)
            && compact_entries_readable(fields)
            && file_entries_readable(files),
        snapshot,
        version: metadata.version,
        content_hash: metadata.content_hash,
        supersedes: metadata.supersedes,
        history: parse_history_blocks(history_body),
        has_structure,
        unconsumed,
    }
}

fn group_spans(body: &str) -> Vec<GroupSpan> {
    const HEADINGS: [&str; 5] = [
        "### Free-text answers",
        "### Selections made",
        "### Other field values",
        "### Files used",
        "### Version history",
    ];
    let mut found = HEADINGS
        .into_iter()
        .filter_map(|heading| {
            find_unfenced_heading(body, 0, |line| exact_heading(line, heading)).map(
                |(start, end)| GroupSpan {
                    start,
                    body_start: end,
                    end: body.len(),
                    heading,
                },
            )
        })
        .collect::<Vec<_>>();
    found.sort_by_key(|group| group.start);
    for index in 0..found.len().saturating_sub(1) {
        found[index].end = found[index + 1].start;
    }
    found
}

fn group_content<'a>(body: &'a str, groups: &[GroupSpan], heading: &str) -> Option<&'a str> {
    groups
        .iter()
        .find(|group| group.heading == heading)
        .map(|group| &body[group.body_start..group.end])
}

fn parse_compact_entries(block: &str) -> Vec<CompactEntry> {
    if block.trim().is_empty() || block.trim() == "- None captured." {
        return Vec::new();
    }
    static ENTRY: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^\d+\.\s+\*\*(.+):\*\*\s*(.*)$").unwrap());
    let mut entries = Vec::new();
    let mut current: Option<CompactEntry> = None;
    let flush = |current: &mut Option<CompactEntry>, entries: &mut Vec<CompactEntry>| {
        if let Some(mut entry) = current.take() {
            let value = js_trim(&entry.value).to_owned();
            entry.value = if value == "Not recorded." || value == "Not recorded" {
                String::new()
            } else {
                value
            };
            entries.push(entry);
        }
    };
    for line in block.lines() {
        if let Some(captures) = ENTRY.captures(line) {
            flush(&mut current, &mut entries);
            current = Some(CompactEntry {
                label: captures[1].trim().to_owned(),
                value: captures[2].to_owned(),
            });
        } else if let Some(entry) = current.as_mut()
            && let Some(continuation) = line.strip_prefix("   ")
        {
            entry.value.push('\n');
            entry.value.push_str(continuation);
        }
    }
    flush(&mut current, &mut entries);
    entries
}

fn parse_file_entries(block: &str) -> Vec<FileEntry> {
    if block.trim().is_empty() || block.trim() == "- None captured." {
        return Vec::new();
    }
    static ENTRY: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^\d+\.\s+\*\*(.+):\*\*\s*(.*)$").unwrap());
    static VERSION: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^(.*\S)\s+\(([^()]*)\)$").unwrap());
    block
        .lines()
        .filter_map(|line| {
            let captures = ENTRY.captures(line)?;
            let raw = captures[2].trim();
            let (path, version) = if let Some(versioned) = VERSION.captures(raw) {
                (
                    versioned[1].trim().to_owned(),
                    versioned[2].trim().to_owned(),
                )
            } else {
                (raw.to_owned(), String::new())
            };
            Some(FileEntry {
                label: captures[1].trim().to_owned(),
                path: if path == "Not recorded" {
                    String::new()
                } else {
                    path
                },
                version,
            })
        })
        .collect()
}

fn qa_entries_readable(block: &str) -> bool {
    if block.trim().is_empty() || block.trim() == "- None captured." {
        return true;
    }
    let mut current = false;
    for line in block.lines() {
        if parse_numbered_bold(line).is_some() {
            current = true;
        } else if line.starts_with('>') && current {
            // Quote lines belong to the current answer.
        } else if !line.trim().is_empty() {
            return false;
        }
    }
    true
}

fn compact_entries_readable(block: &str) -> bool {
    if block.trim().is_empty() || block.trim() == "- None captured." {
        return true;
    }
    static ENTRY: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^\d+\.\s+\*\*(.+):\*\*\s*(.*)$").unwrap());
    let mut current = false;
    for line in block.lines() {
        if ENTRY.is_match(line) {
            current = true;
        } else if line.starts_with("   ") && current {
            // Indented continuation line belongs to the current compact value.
        } else if !line.trim().is_empty() {
            return false;
        }
    }
    true
}

fn file_entries_readable(block: &str) -> bool {
    if block.trim().is_empty() || block.trim() == "- None captured." {
        return true;
    }
    static ENTRY: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^\d+\.\s+\*\*(.+):\*\*\s*(.*)$").unwrap());
    block
        .lines()
        .all(|line| line.trim().is_empty() || ENTRY.is_match(line))
}

fn unconsumed_section_lines(body: &str, groups: &[GroupSpan]) -> Vec<String> {
    static DETAILS: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?s)<details>\s*\n.*?\n</details>").unwrap());
    let first_group = groups.first().map_or(body.len(), |group| group.start);
    let mut unconsumed = body[..first_group]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !is_metadata_line(line))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if let Some(history) = group_content(body, groups, "### Version history") {
        let rest = DETAILS.replace_all(history, "");
        unconsumed.extend(
            rest.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned),
        );
    }
    unconsumed
}

fn is_metadata_line(line: &str) -> bool {
    [
        "**Date:**",
        "**State:**",
        "**Version:**",
        "**Content-Hash:**",
        "**Observed-Hash:**",
        "**Provenance:**",
        "**Supersedes:**",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn version_metadata(body: &str) -> VersionMetadata {
    let version = metadata_value(body, "Version").and_then(|value| value.parse::<u64>().ok());
    let content_hash = metadata_value(body, "Content-Hash").and_then(|value| {
        let lower = value.to_ascii_lowercase();
        let hash = lower.strip_prefix("sha256:")?;
        (!hash.is_empty() && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(lower)
    });
    VersionMetadata {
        version,
        content_hash,
        supersedes: metadata_value(body, "Supersedes"),
    }
}

fn parse_history_blocks(history: &str) -> Vec<String> {
    static BLOCK: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?s)<details>\s*\n(.*?)\n</details>").unwrap());
    BLOCK
        .captures_iter(history)
        .filter_map(|captures| {
            let inner = captures.get(1)?.as_str().trim_end();
            Some(format!("<details>\n{inner}\n</details>"))
        })
        .collect()
}

fn content_hash(snapshot: &Snapshot) -> String {
    let digest = Sha256::digest(format_snapshot_groups(snapshot, "###").as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("sha256:{hex}")
}

fn format_snapshot_groups(snapshot: &Snapshot, heading_prefix: &str) -> String {
    let free_text = if snapshot.free_text.is_empty() {
        "- None captured.".to_owned()
    } else {
        let mut lines = Vec::new();
        for (index, item) in snapshot.free_text.iter().enumerate() {
            let label = inline(&item.question);
            let label = if label.is_empty() {
                format!("Answer {}", index + 1)
            } else {
                label
            };
            lines.push(format!("{}. **{}**", index + 1, label));
            lines.push(String::new());
            lines.push(quote_block(&item.answer));
            lines.push(String::new());
        }
        if lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines.join("\n")
    };
    let selections = format_compact_entries(&snapshot.selections, "Selection");
    let fields = format_compact_entries(&snapshot.field_values, "Field");
    let files = format_file_entries(&snapshot.files);
    format!(
        "{heading_prefix} Free-text answers\n\n{free_text}\n\n{heading_prefix} Selections made\n\n{selections}\n\n{heading_prefix} Other field values\n\n{fields}\n\n{heading_prefix} Files used\n\n{files}\n"
    )
}

fn quote_block(value: &str) -> String {
    let normalized = value.replace("\r\n", "\n");
    let text = js_trim(&normalized);
    if text.is_empty() {
        return "> Not recorded.".to_owned();
    }
    text.split('\n')
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_compact_entries(entries: &[CompactEntry], fallback: &str) -> String {
    if entries.is_empty() {
        return "- None captured.".to_owned();
    }
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let label = inline(&entry.label);
            let label = if label.is_empty() {
                format!("{fallback} {}", index + 1)
            } else {
                label
            };
            let value = js_trim(&entry.value);
            let value = if value.is_empty() {
                "Not recorded"
            } else {
                value
            };
            let normalized = value.replace("\r\n", "\n");
            let mut lines = normalized.split('\n');
            let first = lines.next().unwrap_or_default();
            let mut rendered = format!("{}. **{}:** {}", index + 1, label, first);
            for line in lines {
                rendered.push('\n');
                rendered.push_str("   ");
                rendered.push_str(line);
            }
            rendered
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_file_entries(entries: &[FileEntry]) -> String {
    if entries.is_empty() {
        return "- None captured.".to_owned();
    }
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let label = inline(&entry.label);
            let label = if label.is_empty() {
                format!("File {}", index + 1)
            } else {
                label
            };
            let path = if entry.path.is_empty() {
                "Not recorded".to_owned()
            } else {
                entry.path.clone()
            };
            let version = inline(&entry.version);
            let value = if version.is_empty() {
                path
            } else {
                format!("{path} ({version})")
            };
            format!("{}. **{}:** {}", index + 1, label, value)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_full_section(
    snapshot: &Snapshot,
    version: u64,
    content_hash: &str,
    supersedes: Option<&str>,
    history: &[String],
) -> String {
    let mut metadata = vec![
        "## Application Answers".to_owned(),
        String::new(),
        format!("**Date:** {}", snapshot.date),
        format!("**State:** {}", snapshot.state),
        format!("**Version:** {version}"),
        format!("**Content-Hash:** {content_hash}"),
    ];
    if let Some(supersedes) = supersedes {
        metadata.push(format!("**Supersedes:** {supersedes}"));
    }
    metadata.push(String::new());
    let current_body = format_snapshot_groups(snapshot, "###");
    let mut section = format!("{}\n{}", metadata.join("\n"), current_body.trim_end());
    if !history.is_empty() {
        section.push_str("\n\n### Version history\n\n");
        section.push_str(&history.join("\n\n"));
    }
    section
}

fn format_archive_block(
    snapshot: &Snapshot,
    version: Option<u64>,
    content_hash: Option<&str>,
    observed_hash: Option<&str>,
    provenance: Option<&str>,
    supersedes: Option<&str>,
) -> String {
    let hash = content_hash
        .or(observed_hash)
        .map(str::to_owned)
        .unwrap_or_else(|| content_hash_fn(snapshot));
    let short_hash = hash.chars().take("sha256:".len() + 12).collect::<String>();
    let label = version.map_or_else(
        || "Prior on disk (unsealed)".to_owned(),
        |value| format!("Version {value}"),
    );
    let date = if snapshot.date.is_empty() {
        "Not recorded"
    } else {
        &snapshot.date
    };
    let mut metadata = vec![
        format!("**Date:** {date}"),
        format!("**State:** {}", snapshot.state),
    ];
    if let Some(version) = version {
        metadata.push(format!("**Version:** {version}"));
    }
    if let Some(content_hash) = content_hash {
        metadata.push(format!("**Content-Hash:** {content_hash}"));
    } else {
        metadata.push(format!("**Observed-Hash:** {hash}"));
    }
    if let Some(provenance) = provenance {
        metadata.push(format!("**Provenance:** {provenance}"));
    }
    if let Some(supersedes) = supersedes {
        metadata.push(format!("**Supersedes:** {supersedes}"));
    }
    format!(
        "<details>\n<summary>{label} ({}, {}, {short_hash})</summary>\n\n{}\n\n{}\n</details>",
        if snapshot.date.is_empty() {
            "undated"
        } else {
            &snapshot.date
        },
        snapshot.state,
        metadata.join("\n"),
        format_snapshot_groups(snapshot, "####").trim_end()
    )
}

fn content_hash_fn(snapshot: &Snapshot) -> String {
    content_hash(snapshot)
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

pub(crate) fn find_report_file(
    number: &str,
    data_root: &Path,
    code_root: &Path,
) -> Option<PathBuf> {
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let target = number.parse::<u64>().ok()?;
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let raw_tracker_path = raw_tracker_path(data_root, code_root);
    let row = fs::read(&tracker_path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .map(|contents| tracker::parse_applications(&contents, data_root, code_root))
        .and_then(|rows| {
            rows.into_iter()
                .find(|row| row.n.parse::<u64>().ok() == Some(target))
        });

    if let Some(row) = row
        && let Some(link) = first_markdown_link_target(&row.report)
    {
        let link = PathBuf::from(link);
        let mut link_dirs = Vec::new();
        if let Some(parent) = tracker_path.parent() {
            link_dirs.push(parent.to_owned());
        }
        if let Some(parent) = raw_tracker_path.parent() {
            link_dirs.push(parent.to_owned());
        }
        link_dirs.push(data_root.to_owned());
        let mut seen = std::collections::HashSet::new();
        for directory in link_dirs {
            if !seen.insert(directory.clone()) {
                continue;
            }
            let candidate = directory.join(&link);
            if has_markdown_extension(&candidate)
                && !is_reserved_report(&candidate)
                && contained_real_file(&candidate, data_root)
            {
                return fs::canonicalize(candidate).ok();
            }
        }
    }

    let reports = data_root.join("reports");
    for entry in fs::read_dir(reports).ok()? {
        let entry = entry.ok()?;
        let candidate = entry.path();
        if !has_markdown_extension(&candidate)
            || is_reserved_report(&candidate)
            || parse_int_prefix(entry.file_name().to_string_lossy().as_ref()) != Some(target)
            || !contained_real_file(&candidate, data_root)
        {
            continue;
        }
        return fs::canonicalize(candidate).ok();
    }
    None
}

fn raw_tracker_path(data_root: &Path, code_root: &Path) -> PathBuf {
    if let Ok(value) = std::env::var("CAREER_OPS_TRACKER") {
        let value = value.trim();
        if !value.is_empty() {
            let path = PathBuf::from(value);
            return if path.is_absolute() {
                path
            } else {
                code_root.join(path)
            };
        }
    }
    let data_layout = data_root.join("data/applications.md");
    if data_layout.exists() {
        data_layout
    } else {
        data_root.join("applications.md")
    }
}

fn parse_int_prefix(filename: &str) -> Option<u64> {
    let digits = filename.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0)
        .then(|| filename.get(..digits)?.parse().ok())
        .flatten()
}

fn has_markdown_extension(path: &Path) -> bool {
    path.to_string_lossy().ends_with(".md")
}

fn is_reserved_report(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(prefix) = name.strip_suffix("-RESERVED.md") else {
        return false;
    };
    !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_digit())
}

fn contained_real_file(path: &Path, data_root: &Path) -> bool {
    let Ok(root) = fs::canonicalize(data_root) else {
        return false;
    };
    let Ok(real) = fs::canonicalize(path) else {
        return false;
    };
    real != root && real.starts_with(root)
}

fn read_answers(report: &str) -> AnswersResponse {
    let normalized = report.replace("\r\n", "\n");
    if let Some((_, heading_end)) = find_unfenced_heading(&normalized, 0, is_answers_heading) {
        let Some((_, body_end)) = find_unfenced_heading(&normalized, heading_end, is_section_end)
        else {
            let body = &normalized[heading_end..];
            return saved_answers(body);
        };
        return saved_answers(&normalized[heading_end..body_end]);
    }

    if let Some(questions) = parse_block_h(&normalized) {
        let mut response = AnswersResponse::empty(false);
        response.free_text = questions;
        response.source = Some(Source::BlockH);
        return response;
    }
    AnswersResponse::empty(false)
}

fn saved_answers(body: &str) -> AnswersResponse {
    let mut response = AnswersResponse::empty(true);
    response.date = metadata_value(body, "Date").unwrap_or_default();
    response.state = metadata_value(body, "State")
        .unwrap_or_default()
        .to_lowercase();
    response.free_text = parse_free_text(body);
    response.source = Some(Source::Saved);
    response
}

fn metadata_value(body: &str, key: &str) -> Option<String> {
    let prefix = format!("**{key}:**");
    body.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(str::trim)
        .map(str::to_owned)
}

fn parse_free_text(body: &str) -> Vec<Question> {
    let recognized = [
        "### Free-text answers",
        "### Selections made",
        "### Other field values",
        "### Files used",
        "### Version history",
    ];
    let mut marks = Vec::new();
    for heading in recognized {
        if let Some((start, end)) =
            find_unfenced_heading(body, 0, |line| exact_heading(line, heading))
        {
            marks.push((start, end, heading));
        }
    }
    marks.sort_by_key(|(start, _, _)| *start);
    let Some(index) = marks
        .iter()
        .position(|(_, _, heading)| *heading == "### Free-text answers")
    else {
        return Vec::new();
    };
    let heading_end = marks[index].1;
    let end = marks
        .iter()
        .skip(index + 1)
        .map(|(start, _, _)| *start)
        .next()
        .unwrap_or(body.len());
    parse_qa_entries(&body[heading_end..end])
}

fn parse_qa_entries(block: &str) -> Vec<Question> {
    let mut questions = Vec::new();
    let mut current: Option<String> = None;
    let mut quoted = Vec::new();

    let flush =
        |current: &mut Option<String>, quoted: &mut Vec<String>, questions: &mut Vec<Question>| {
            let Some(question) = current.take() else {
                return;
            };
            let answer = quoted.join("\n").trim().to_owned();
            let answer = if answer == "Not recorded." {
                String::new()
            } else {
                answer
            };
            push_question(questions, question, answer);
            quoted.clear();
        };

    for line in block.lines() {
        if let Some(question) = parse_numbered_bold(line) {
            flush(&mut current, &mut quoted, &mut questions);
            current = Some(question.trim().to_owned());
        } else if let Some(content) = line.strip_prefix('>')
            && current.is_some()
        {
            quoted.push(content.strip_prefix(' ').unwrap_or(content).to_owned());
        }
    }
    flush(&mut current, &mut quoted, &mut questions);
    questions
}

fn parse_numbered_bold(line: &str) -> Option<String> {
    let line = line.trim_end();
    let dot = line.find('.')?;
    if dot == 0 || !line[..dot].bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let rest = line.get(dot + 1..)?;
    if !rest.chars().next()?.is_whitespace() {
        return None;
    }
    let rest = rest.trim_start_matches(char::is_whitespace);
    let rest = rest.strip_prefix("**")?;
    let end = rest.rfind("**")?;
    if !rest[end + 2..].trim().is_empty() {
        return None;
    }
    Some(rest[..end].to_owned())
}

fn push_question(questions: &mut Vec<Question>, question: String, answer: String) {
    if questions.len() >= MAX_QUESTIONS {
        return;
    }
    let question = take_utf16_units(question.trim(), MAX_QUESTION_CHARS);
    if question.is_empty() {
        return;
    }
    questions.push(Question {
        max_words: word_cap_from(&question),
        question,
        answer: take_utf16_units(&answer, MAX_ANSWER_CHARS),
    });
}

pub(crate) fn take_utf16_units(value: &str, maximum: usize) -> String {
    let mut output = String::new();
    let mut used = 0usize;
    for character in value.chars() {
        let width = character.len_utf16();
        if used + width > maximum {
            break;
        }
        output.push(character);
        used += width;
    }
    output
}

fn word_cap_from(question: &str) -> Option<usize> {
    static FIRST: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:under|below|max(?:imum)?(?:\s+of)?|no more than|fewer than|less than|within)\s+(\d{2,4})\s*words",
        )
        .unwrap()
    });
    static SECOND: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)(\d{2,4})\s*words\s*(?:or\s*(?:fewer|less)|max(?:imum)?)").unwrap()
    });
    [FIRST.captures(question), SECOND.captures(question)]
        .into_iter()
        .flatten()
        .find_map(|captures| captures.get(1)?.as_str().parse::<usize>().ok())
        .filter(|value| (1..=5_000).contains(value))
}

fn parse_block_h(report: &str) -> Option<Vec<Question>> {
    let archive_start = lines_with_offsets(report)
        .into_iter()
        .find(|(_, _, line)| is_job_description_heading(line))
        .map(|(start, _, _)| start)
        .unwrap_or(report.len());
    let before_archive = &report[..archive_start];

    let headings = lines_with_offsets(before_archive)
        .into_iter()
        .filter_map(|(start, end, line)| parse_h2_heading(line).map(|title| (start, end, title)))
        .collect::<Vec<_>>();
    let heading = headings
        .iter()
        .find(|(_, _, title)| title.trim_end().to_lowercase().ends_with("(draft)"))
        .or_else(|| {
            headings.iter().find(|(_, _, title)| {
                canonical_heading_name(title).eq_ignore_ascii_case("Draft Application Answers")
            })
        })
        .or_else(|| {
            headings.iter().find(|(_, _, title)| {
                title
                    .get(..2)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("H)"))
                    && title.get(2..).is_some_and(|rest| !rest.trim().is_empty())
            })
        })?;

    let next_heading = headings
        .iter()
        .filter(|(start, _, _)| start > &heading.0)
        .map(|(start, _, _)| *start)
        .min()
        .unwrap_or(before_archive.len());
    let body = before_archive.get(heading.1..next_heading)?;
    let marks = lines_with_offsets(body)
        .into_iter()
        .filter_map(|(start, end, line)| {
            parse_bold_line(line).map(|question| (start, end, question))
        })
        .collect::<Vec<_>>();

    let mut questions = Vec::new();
    for (index, (_, answer_start, question)) in marks.iter().enumerate() {
        let answer_end = marks
            .get(index + 1)
            .map(|(start, _, _)| *start)
            .unwrap_or(body.len());
        let mut answer = body.get(*answer_start..answer_end)?.to_owned();
        answer = answer
            .lines()
            .filter(|line| !is_horizontal_rule(line))
            .collect::<Vec<_>>()
            .join("\n");
        push_question(&mut questions, question.clone(), answer.trim().to_owned());
    }
    (!questions.is_empty()).then_some(questions)
}

fn parse_h2_heading(line: &str) -> Option<String> {
    let rest = line.strip_prefix("##")?;
    let rest = rest.strip_prefix([' ', '\t'])?;
    let title = rest.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

fn canonical_heading_name(title: &str) -> String {
    let mut title = title.trim().to_owned();
    if title.to_lowercase().ends_with("(draft)") {
        title.truncate(title.len() - "(draft)".len());
        title = title.trim_end().to_owned();
    }
    static PREFIX: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)^(?:Block\s+[A-Z](?:[).:]\s*|\s+(?:[—–-]+\s*)?)|[A-Z][).:]\s*)").unwrap()
    });
    PREFIX.replace(&title, "").trim().to_owned()
}

fn parse_bold_line(line: &str) -> Option<String> {
    let line = line.trim_end();
    let inner = line.strip_prefix("**")?.strip_suffix("**")?.trim();
    (!inner.is_empty()).then(|| inner.to_owned())
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3 && trimmed.bytes().all(|byte| byte == b'-')
}

fn is_job_description_heading(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("##") else {
        return false;
    };
    let Some(rest) = rest.strip_prefix([' ', '\t']) else {
        return false;
    };
    let rest = rest.trim_start();
    let lower = rest.to_lowercase();
    let phrase = "job description";
    lower.get(..phrase.len()) == Some(phrase)
        && lower
            .get(phrase.len()..)
            .and_then(|suffix| suffix.chars().next())
            .is_none_or(|character| !character.is_ascii_alphanumeric() && character != '_')
}

fn lines_with_offsets(text: &str) -> Vec<(usize, usize, &str)> {
    let mut offset = 0usize;
    text.split_inclusive('\n')
        .map(|raw| {
            let start = offset;
            offset += raw.len();
            let line = raw.strip_suffix('\n').unwrap_or(raw);
            let line = line.strip_suffix('\r').unwrap_or(line);
            (start, offset, line)
        })
        .collect()
}

fn is_answers_heading(line: &str) -> bool {
    line == "## Application Answers"
        || line.trim_end_matches([' ', '\t']) == "## Application Answers"
}

fn exact_heading(line: &str, heading: &str) -> bool {
    line == heading || line.trim_end_matches([' ', '\t']) == heading
}

fn is_section_end(line: &str) -> bool {
    let leading_spaces = line.bytes().take_while(|byte| *byte == b' ').count();
    if leading_spaces > 3 {
        return false;
    }
    let rest = &line[leading_spaces..];
    let hashes = rest.bytes().take_while(|byte| *byte == b'#').count();
    (1..=2).contains(&hashes)
        && rest
            .get(hashes..)
            .is_some_and(|suffix| suffix.starts_with([' ', '\t']) || suffix.is_empty())
}

fn find_unfenced_heading(
    text: &str,
    after: usize,
    predicate: impl Fn(&str) -> bool,
) -> Option<(usize, usize)> {
    let mut offset = 0usize;
    let mut fence: Option<(u8, usize)> = None;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let start = offset;
        offset += raw.len();
        if let Some((marker, count)) = fence {
            if closes_fence(line, marker, count) {
                fence = None;
            }
            continue;
        }
        if let Some(open) = opens_fence(line) {
            fence = Some(open);
            continue;
        }
        if start >= after && predicate(line) {
            return Some((start, offset));
        }
    }
    None
}

fn opens_fence(line: &str) -> Option<(u8, usize)> {
    let spaces = line.bytes().take_while(|byte| *byte == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = line.get(spaces..)?;
    let marker = *rest.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let count = rest.bytes().take_while(|byte| *byte == marker).count();
    if count < 3 || (marker == b'`' && rest[count..].contains('`')) {
        return None;
    }
    Some((marker, count))
}

fn closes_fence(line: &str, marker: u8, minimum: usize) -> bool {
    let spaces = line.bytes().take_while(|byte| *byte == b' ').count();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    let count = rest.bytes().take_while(|byte| *byte == marker).count();
    count >= minimum && rest[count..].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::{
        CompactEntry, FileEntry, Question, Snapshot, content_hash, read_answers, take_utf16_units,
        word_cap_from,
    };

    #[test]
    fn ac_095_word_caps_follow_legacy_question_patterns() {
        assert_eq!(word_cap_from("Under 150 words, please"), Some(150));
        assert_eq!(word_cap_from("150 words or fewer"), Some(150));
        assert_eq!(word_cap_from("No cap stated"), None);
    }

    #[test]
    fn ac_095_question_limits_count_utf16_units_without_splitting_scalars() {
        let clipped = take_utf16_units(&"😀".repeat(1_501), 2_000);
        assert_eq!(clipped.encode_utf16().count(), 2_000);
        assert_eq!(clipped.chars().count(), 1_000);
    }

    #[test]
    fn ac_096_ignores_fenced_answer_headings_and_keeps_orphans_separate() {
        let value = read_answers(
            "```md\n## Application Answers\n```\n## Application Answers\n\n### Free-text answers\n\n1. **Q1**\n> A1\norphan\n2. **Q2**\n> A2\n",
        );
        assert!(value.present);
        assert_eq!(value.free_text.len(), 2);
        assert_eq!(value.free_text[0].answer, "A1");
        assert_eq!(value.free_text[1].answer, "A2");
    }

    #[test]
    fn ac_097_does_not_read_block_h_from_the_archived_job_description() {
        let value = read_answers(
            "## H) Draft Application Answers (draft)\n\n**Why?**\nDraft answer.\n\n## Job Description (archived verbatim)\n\n**Question?**\nUntrusted text.\n",
        );
        assert_eq!(value.free_text.len(), 1);
        assert_eq!(value.free_text[0].question, "Why?");
        assert_eq!(value.free_text[0].answer, "Draft answer.");
    }

    #[test]
    fn ac_101_content_hash_matches_the_application_answers_core() {
        let snapshot = Snapshot {
            date: "2026-01-02".to_owned(),
            state: "submitted".to_owned(),
            free_text: vec![Question {
                question: "Why this role?".to_owned(),
                answer: "Submitted answer to preserve.".to_owned(),
                max_words: None,
            }],
            selections: vec![CompactEntry {
                label: "Work authorization".to_owned(),
                value: "Yes".to_owned(),
            }],
            field_values: vec![CompactEntry {
                label: "Notice period".to_owned(),
                value: "30 days".to_owned(),
            }],
            files: vec![FileEntry {
                label: "CV".to_owned(),
                path: "output/cv.pdf".to_owned(),
                version: "v2".to_owned(),
            }],
        };
        assert_eq!(
            content_hash(&snapshot),
            "sha256:83e59246b71c4fab75148d29fa8da4202cd963633d77a7eb9e2d4ae9bdf84c7c"
        );
    }

    #[test]
    fn ac_101_content_hash_matches_multiline_and_empty_core_values() {
        let snapshot = Snapshot {
            date: "2026-01-02".to_owned(),
            state: "submitted".to_owned(),
            free_text: vec![
                Question {
                    question: "\tWhy  this\nrole?  ".to_owned(),
                    answer: "First paragraph.\n\nSecond paragraph.".to_owned(),
                    max_words: None,
                },
                Question {
                    question: "Empty answer".to_owned(),
                    answer: String::new(),
                    max_words: None,
                },
            ],
            selections: vec![CompactEntry {
                label: "Work authorization".to_owned(),
                value: "Yes\nManual review".to_owned(),
            }],
            field_values: vec![CompactEntry {
                label: "Notice period".to_owned(),
                value: "30 days\nConfirm later".to_owned(),
            }],
            files: vec![FileEntry {
                label: "CV".to_owned(),
                path: String::new(),
                version: String::new(),
            }],
        };
        assert_eq!(
            content_hash(&snapshot),
            "sha256:ef2a4b38e48c0a5266606fc80597ba8ce464c098d3d5e8e7a1e3654d8592652f"
        );
    }
}
