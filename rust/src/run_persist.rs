use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::{
    application_kit,
    followups_log::{FollowupsLockError, with_report_lock, with_tracker_lock},
    inbox_skip, posting_urls, status,
    storage::{atomic_write_with_backup, decode_utf8_lossy},
    tracker,
};
use regex::Regex;
use serde_yaml_ng::Value as YamlValue;

const REPORT_OPEN: &str = "<<report-md>>";
const REPORT_CLOSE: &str = "<</report-md>>";
const GATE_OPEN: &str = "<<evaluation-gate>>";
const GATE_CLOSE: &str = "<</evaluation-gate>>";
const ADDITION_LABELS: &[&str] = &[
    "num", "date", "company", "role", "status", "score", "pdf", "report", "notes",
];

pub(crate) struct EvaluationGate {
    pub(crate) reason: String,
    pub(crate) message: String,
    pub(crate) confirmation_required: bool,
}

pub(crate) enum EvaluationOutcome {
    Report(String),
    Gate(EvaluationGate),
    Error(String),
}

pub(crate) struct PersistedEvaluation {
    pub(crate) report_number: u64,
    pub(crate) warnings: Vec<String>,
}

#[derive(Default)]
pub(crate) struct ReportEnvelopeStreamFilter {
    pending: String,
    carry: String,
    in_body: bool,
}

impl ReportEnvelopeStreamFilter {
    pub(crate) fn push(&mut self, chunk: &str) -> String {
        let with_carry = format!("{}{}", self.carry, chunk);
        self.carry = if with_carry.ends_with('\r') {
            "\r".to_owned()
        } else {
            String::new()
        };
        let complete = if self.carry.is_empty() {
            with_carry.as_str()
        } else {
            &with_carry[..with_carry.len() - 1]
        }
        .replace("\r\n", "\n");
        self.pending.push_str(&complete);
        let mut visible = String::new();
        loop {
            if !self.in_body {
                if let Some((start, end)) = complete_marker(&self.pending, REPORT_OPEN) {
                    visible.push_str(&self.pending[..start]);
                    self.pending.drain(..end);
                    self.in_body = true;
                    continue;
                }
                let tail_start = self.pending.rfind('\n').map_or(0, |index| index + 1);
                if !could_be_marker(&self.pending[tail_start..], REPORT_OPEN) {
                    visible.push_str(&self.pending);
                    self.pending.clear();
                } else if tail_start > 0 {
                    visible.push_str(&self.pending[..tail_start]);
                    self.pending.drain(..tail_start);
                }
                return visible;
            }
            if let Some((_, end)) = complete_marker(&self.pending, REPORT_CLOSE) {
                self.pending.drain(..end);
                self.in_body = false;
                continue;
            }
            let tail_start = self.pending.rfind('\n').map_or(0, |index| index + 1);
            if tail_start > 0 {
                self.pending.drain(..tail_start);
            }
            return visible;
        }
    }

    pub(crate) fn flush(&mut self) -> String {
        let visible = if self.in_body {
            String::new()
        } else {
            format!("{}{}", self.pending, self.carry)
        };
        self.pending.clear();
        self.carry.clear();
        visible
    }
}

fn complete_marker(text: &str, marker: &str) -> Option<(usize, usize)> {
    let expression = Regex::new(&format!(r"(?m)^{marker}[ \t]*$")).ok()?;
    expression.find_iter(text).find_map(|found| {
        (text.as_bytes().get(found.end()) == Some(&b'\n'))
            .then_some((found.start(), found.end() + 1))
    })
}

fn could_be_marker(line: &str, marker: &str) -> bool {
    line.starts_with(marker) || marker.starts_with(line)
}

pub(crate) fn parse_report_envelope(output: &str) -> Result<String, String> {
    let normalized = output.replace("\r\n", "\n");
    let openers = marker_offsets(&normalized, REPORT_OPEN);
    if openers.is_empty() {
        return Err(
            "The agent emitted no <<report-md>> envelope, so there is no report to save."
                .to_owned(),
        );
    }
    if openers.len() > 1 {
        return Err(format!(
            "Found {} <<report-md>> envelopes; refusing to guess which is the real report.",
            openers.len()
        ));
    }
    let after_open = openers[0].1;
    let closers = marker_offsets_from(&normalized, REPORT_CLOSE, after_open);
    if closers.is_empty() {
        return Err(
            "The <<report-md>> envelope was never closed — the report output is incomplete."
                .to_owned(),
        );
    }
    if closers.len() != 1 {
        return Err(format!(
            "Found {} <<report-md>> closers; refusing to guess where the report ends.",
            closers.len()
        ));
    }
    let markdown = normalized[after_open..closers[0].0]
        .strip_prefix('\n')
        .unwrap_or(&normalized[after_open..closers[0].0])
        .strip_suffix('\n')
        .unwrap_or_else(|| {
            normalized[after_open..closers[0].0]
                .strip_prefix('\n')
                .unwrap_or(&normalized[after_open..closers[0].0])
        });
    if markdown.trim().is_empty() {
        return Err("The <<report-md>> envelope was empty — no report was written.".to_owned());
    }
    if !markdown.lines().any(|line| line.starts_with("# ")) {
        return Err("The report has no markdown title — the output is incomplete.".to_owned());
    }
    if !markdown
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("## Machine Summary"))
    {
        return Err(
            "The report has no Machine Summary — the tracker row cannot be built from it."
                .to_owned(),
        );
    }
    Ok(markdown.to_owned())
}

pub(crate) fn parse_evaluation_outcome(
    output: &str,
    clean_exit: bool,
    saw_error: bool,
) -> EvaluationOutcome {
    let report = parse_report_envelope(output);
    let gate_text = if report.is_ok() {
        strip_report_body(output)
    } else if marker_offsets(output, REPORT_OPEN).is_empty()
        && marker_offsets(output, REPORT_CLOSE).is_empty()
    {
        output.to_owned()
    } else {
        String::new()
    };
    let gate = classify_gate(&gate_text);
    if report.is_ok() && gate.is_some() {
        return EvaluationOutcome::Error(
            "The evaluation returned both a report and a confirmation stop, so nothing was saved. Review the output before running it again.".to_owned(),
        );
    }
    if !clean_exit || saw_error {
        let detail = report
            .err()
            .map(|message| format!(" ({message})"))
            .unwrap_or_default();
        return EvaluationOutcome::Error(format!(
            "This evaluation didn't produce a report to save, so it isn't in your tracker — re-run it to verify.{detail}"
        ));
    }
    match report {
        Ok(markdown) => EvaluationOutcome::Report(markdown),
        Err(message)
            if message
                == "The agent emitted no <<report-md>> envelope, so there is no report to save." =>
        {
            if let Some(gate) = gate {
                EvaluationOutcome::Gate(gate)
            } else {
                EvaluationOutcome::Error(format!(
                    "This evaluation didn't produce a report, so it isn't in your tracker. Check the run log for what the agent saw. Re-running won't help if it could not read the posting. ({message})"
                ))
            }
        }
        Err(message) => EvaluationOutcome::Error(format!(
            "This evaluation didn't produce a report to save, so it isn't in your tracker — re-run it to verify. ({message})"
        )),
    }
}

fn strip_report_body(output: &str) -> String {
    let normalized = output.replace("\r\n", "\n");
    let opens = marker_offsets(&normalized, REPORT_OPEN);
    if opens.len() != 1 {
        return normalized;
    }
    let closes = marker_offsets_from(&normalized, REPORT_CLOSE, opens[0].1);
    if closes.len() != 1 {
        return normalized;
    }
    format!(
        "{}\n{}",
        &normalized[..opens[0].0],
        &normalized[closes[0].1..]
    )
}

fn classify_gate(output: &str) -> Option<EvaluationGate> {
    let normalized = output.replace("\r\n", "\n");
    let opens = marker_offsets(&normalized, GATE_OPEN);
    let closes = marker_offsets(&normalized, GATE_CLOSE);
    if opens.len() != 1 || closes.len() != 1 || opens[0].1 >= closes[0].0 {
        return None;
    }
    let body = normalized[opens[0].1..closes[0].0].trim();
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    let object = value.as_object()?;
    if object.len() != 3
        || object.get("status")?.as_str()? != "needs_confirmation"
        || !["dealbreaker", "agency_confirmation", "needs_confirmation"]
            .contains(&object.get("reason")?.as_str()?)
    {
        return None;
    }
    let message = object.get("message")?.as_str()?.trim();
    if message.is_empty()
        || message.encode_utf16().count() > 1200
        || message
            .chars()
            .any(|character| character.is_control() && character != '\n' && character != '\t')
    {
        return None;
    }
    let trailing = normalized[closes[0].1..].trim();
    let verdict = trailing.lines().last()?.trim();
    if !Regex::new(r"(?i)^VERDICT:[ \t]*N/A[ \t]*/[ \t]*5(?:[ \t]*[—–-][ \t]*.+)?$")
        .ok()?
        .is_match(verdict)
    {
        return None;
    }
    Some(EvaluationGate {
        reason: object.get("reason")?.as_str()?.to_owned(),
        message: message.to_owned(),
        confirmation_required: true,
    })
}

fn marker_offsets(text: &str, marker: &str) -> Vec<(usize, usize)> {
    marker_offsets_from(text, marker, 0)
}

fn marker_offsets_from(text: &str, marker: &str, offset: usize) -> Vec<(usize, usize)> {
    let expression =
        Regex::new(&format!(r"(?m)^{marker}[ \t]*$")).expect("static run marker regex is valid");
    expression
        .find_iter(&text[offset..])
        .map(|found| {
            let start = offset + found.start();
            let end = offset + found.end();
            let after = if text.as_bytes().get(end) == Some(&b'\n') {
                end + 1
            } else {
                end
            };
            (start, after)
        })
        .collect()
}

pub(crate) async fn persist_evaluation(
    data_root: &Path,
    code_root: &Path,
    markdown: &str,
    input: &str,
    today: &str,
    posted_at: Option<&str>,
    selected_sections: Option<&[String]>,
) -> Result<PersistedEvaluation, String> {
    if !tracker::is_iso_day(today) {
        return Err(format!(
            "Invalid evaluation date \"{today}\" — expected YYYY-MM-DD."
        ));
    }
    let markdown = apply_focused_scope(markdown, selected_sections);
    let meta = parse_report_meta(&markdown)?;
    if input.contains(['\t', '\r', '\n']) {
        return Err(
            "The posting URL has a tab or newline, so the tracker row cannot be built.".to_owned(),
        );
    }
    let url = if input.starts_with("http://") || input.starts_with("https://") {
        input
    } else {
        ""
    };
    if !url.is_empty() && url.contains(['\t', '\r', '\n']) {
        return Err(
            "The posting URL has a tab or newline, so the tracker row cannot be built.".to_owned(),
        );
    }
    let jd_reference = input.strip_prefix("local:jds/").map(|_| input);
    let notes = format!(
        "{}{}{}",
        if posted_at.is_some_and(tracker::is_iso_day) {
            format!("; posted: {}", posted_at.unwrap_or_default())
        } else {
            String::new()
        },
        selected_sections.map_or_else(String::new, |sections| {
            format!(
                "; Focused evaluation: {}",
                if sections.is_empty() {
                    "fit score only".to_owned()
                } else {
                    sections.join(", ")
                }
            )
        }),
        jd_reference.map_or_else(String::new, |reference| format!("; JD: {reference}")),
    );
    let reports_dir = confined_data_directory(data_root, Path::new("reports"))?;
    let additions_dir = confined_data_directory(data_root, Path::new("batch/tracker-additions"))?;
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let mut reservation =
        application_kit::reserve_report_number(data_root, code_root, &tracker_file).await?;
    let number = format!("{:03}", reservation.number);
    let slug = report_slug(&meta.company, meta.via.as_deref());
    let report_name = format!("{number}-{slug}-{today}.md");
    if report_name.contains("..")
        || Path::new(&report_name)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(report_name.as_str())
    {
        return Err(format!(
            "Refusing to write report \"{report_name}\" — the filename is not a single path segment."
        ));
    }

    let report_path = reports_dir.join(&report_name);
    let tsv_name = format!("{number}-{slug}.tsv");
    let tsv_path = additions_dir.join(&tsv_name);
    let report_link = format!("reports/{report_name}");
    let tsv = tracker_addition_tsv(&number, today, &meta, &report_name, &notes, url);
    let written = with_report_lock(&report_path, || {
        create_new_file(&report_path, markdown.as_bytes())?;
        if let Err(error) = create_new_file(&tsv_path, tsv.as_bytes()) {
            let _ = fs::remove_file(&report_path);
            return Err(error);
        }
        Ok::<(), io::Error>(())
    })
    .await;
    match written {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(format!("Could not save the evaluation report: {error}")),
        Err(FollowupsLockError::Busy) => {
            return Err(format!(
                "Could not save the evaluation report: report is busy: {}; retry the save",
                report_path.display()
            ));
        }
        Err(FollowupsLockError::Io(error)) => {
            return Err(format!("Could not save the evaluation report: {error}"));
        }
    }

    let lock_dir =
        status::tracker_lock_directory(&tracker_file).map_err(|error| error.to_string())?;
    let merge_result = with_tracker_lock(&tracker_file, lock_dir, || {
        merge_evaluation_tracker(EvaluationTrackerMerge {
            tracker_file: &tracker_file,
            data_root,
            code_root,
            report_number: &number,
            today,
            meta: &meta,
            report_link: &report_link,
            notes: &notes,
            url,
        })
    })
    .await;
    match merge_result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return Err(format!(
                "The report was saved but the tracker row could not be merged: {error}."
            ));
        }
        Err(FollowupsLockError::Busy) => {
            return Err(
                "The report was saved but the tracker lock is busy; retry the tracker update."
                    .to_owned(),
            );
        }
        Err(FollowupsLockError::Io(error)) => {
            return Err(format!(
                "The report was saved but the tracker lock failed: {error}."
            ));
        }
    }

    if let Err(error) = archive_pending_tsv(&additions_dir, &tsv_path, &tsv_name) {
        return Err(format!(
            "The report and tracker row were saved but the addition could not be archived: {error}"
        ));
    }
    reservation.release().map_err(|error| {
        format!(
            "The report was saved but the sentinel was not released. The report reservation {number} was not released: {error}."
        )
    })?;

    let mut warnings = Vec::new();
    let pipeline = data_root.join("data/pipeline.md");
    let inbox_target = if !url.is_empty() {
        Some(url)
    } else {
        jd_reference
    };
    if let Some(target) = inbox_target
        && pipeline.exists()
        && let Err(error) = inbox_skip::mark_completed(&pipeline, target, true).await
        && !matches!(error.as_str(), "unmatched" | "not-found")
    {
        warnings.push("Evaluation saved, but the inbox checkbox could not be updated.".to_owned());
    }
    Ok(PersistedEvaluation {
        report_number: reservation.number,
        warnings,
    })
}

fn apply_focused_scope(markdown: &str, selected: Option<&[String]>) -> String {
    let Some(selected) = selected else {
        return markdown.to_owned();
    };
    let normalized_sections = [
        "summary",
        "strategy",
        "research",
        "customization",
        "interview",
        "application",
        "keywords",
    ]
    .into_iter()
    .filter(|section| selected.iter().any(|item| item == section))
    .collect::<Vec<_>>();
    if normalized_sections.len() == 7 {
        return markdown.to_owned();
    }
    let scope = if normalized_sections.is_empty() {
        "fit score only".to_owned()
    } else {
        normalized_sections.join(", ")
    };
    let body_start = markdown
        .match_indices("## ")
        .map(|(index, _)| index)
        .chain(markdown.match_indices("---").map(|(index, _)| index))
        .min()
        .unwrap_or(markdown.len());
    let header = &markdown[..body_start];
    let header = Regex::new(r"(?im)^\*\*Evaluation scope:\*\*[^\n]*\n?")
        .expect("static focused-scope regex")
        .replace_all(header, "")
        .to_string();
    let mut header = header;
    if let Some(title) = Regex::new(r"(?m)^(# .+)$")
        .expect("static report title regex")
        .find(&header)
    {
        header.insert_str(
            title.end(),
            &format!("\n\n**Evaluation scope:** Focused — {scope}."),
        );
    }
    format!("{header}{}", &markdown[body_start..])
}

struct ReportMeta {
    company: String,
    role: String,
    score: String,
    via: Option<String>,
}

fn parse_report_meta(markdown: &str) -> Result<ReportMeta, String> {
    let section = machine_summary_section(markdown)
        .ok_or_else(|| "The report's Machine Summary is missing company or role, so the tracker row cannot be built.".to_owned())?;
    let block = yaml_block(section).unwrap_or_default();
    let yaml = serde_yaml_ng::from_str::<YamlValue>(block).ok();
    let scalar = |key: &str| yaml.as_ref().and_then(|value| yaml_scalar(value.get(key)));
    let title = Regex::new(r"(?m)^#\s+Evaluation:\s+(.+?)\s+(?:—|--|–|-)\s+(.+)$")
        .expect("static report title regex")
        .captures(markdown);
    let company = scalar("company")
        .filter(|value| !value.is_empty())
        .or_else(|| {
            title
                .as_ref()
                .and_then(|captures| captures.get(1))
                .map(|value| value.as_str().trim().to_owned())
        });
    let role = scalar("role")
        .filter(|value| !value.is_empty())
        .or_else(|| {
            title
                .as_ref()
                .and_then(|captures| captures.get(2))
                .map(|value| value.as_str().trim().to_owned())
        });
    let Some(company) = company else {
        return Err("The report's Machine Summary is missing company or role, so the tracker row cannot be built.".to_owned());
    };
    let Some(role) = role else {
        return Err("The report's Machine Summary is missing company or role, so the tracker row cannot be built.".to_owned());
    };
    let score_raw = scalar("score").unwrap_or_default();
    let score = format_score(&score_raw).ok_or_else(|| {
        "The report's Machine Summary is missing a numeric score, so the tracker row cannot be built.".to_owned()
    })?;
    let via = scalar("via").filter(|value| !value.is_empty());
    for (field, value) in [
        ("company", Some(company.as_str())),
        ("role", Some(role.as_str())),
        ("score", Some(score.as_str())),
        ("via", via.as_deref()),
    ] {
        if value.is_some_and(|value| value.contains(['\t', '\r', '\n'])) {
            return Err(format!(
                "The report's Machine Summary has a tab or newline in {field}, so the tracker row cannot be built."
            ));
        }
    }
    Ok(ReportMeta {
        company,
        role,
        score,
        via,
    })
}

fn machine_summary_section(markdown: &str) -> Option<&str> {
    let mut archive_seen = false;
    let mut first_before_archive = None;
    let mut last_after_archive = None;
    let mut last_after_archive_fenced = false;
    let mut fence: Option<(char, usize)> = None;
    let mut offset = 0;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if archive_seen && is_machine_summary_heading(trimmed) {
            last_after_archive = Some(offset);
            last_after_archive_fenced = fence.is_some();
        }
        let marker = fence_line(trimmed);
        if let Some((kind, length)) = fence {
            if marker.is_some_and(|(next_kind, next_length, rest)| {
                next_kind == kind && next_length >= length && rest.trim().is_empty()
            }) {
                fence = None;
            }
        } else if let Some((kind, length, _)) = marker {
            fence = Some((kind, length));
        } else if !archive_seen && is_machine_summary_heading(trimmed) {
            first_before_archive = Some(offset);
        } else if is_job_description_heading(trimmed) {
            archive_seen = true;
        }
        offset += line.len();
    }
    let start = first_before_archive.or_else(|| {
        (!last_after_archive_fenced)
            .then_some(last_after_archive)
            .flatten()
    })?;
    markdown.get(start..)
}

fn is_machine_summary_heading(line: &str) -> bool {
    Regex::new(r"(?i)^##[ \t]*Machine Summary[ \t]*$")
        .expect("static Machine Summary heading regex")
        .is_match(line)
}

fn is_job_description_heading(line: &str) -> bool {
    Regex::new(r"(?i)^##[ \t]+Job Description\b")
        .expect("static job description heading regex")
        .is_match(line)
}

fn fence_line(line: &str) -> Option<(char, usize, &str)> {
    let spaces = line.bytes().take_while(|byte| *byte == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let kind = rest.chars().next()?;
    if !matches!(kind, '`' | '~') {
        return None;
    }
    let length = rest
        .chars()
        .take_while(|character| *character == kind)
        .count();
    (length >= 3).then_some((kind, length, &rest[length..]))
}

fn yaml_block(section: &str) -> Option<&str> {
    let start = section.find("## Machine Summary")? + "## Machine Summary".len();
    let rest = &section[start..];
    let fence = Regex::new(r"(?is)^[\t ]*\n+```(?:yaml|yml)?[\t ]*\n([\s\S]*?)\n```")
        .ok()?
        .captures(rest)?;
    fence.get(1).map(|value| value.as_str())
}

fn yaml_scalar(value: Option<&YamlValue>) -> Option<String> {
    let value = value?;
    let scalar = match value {
        YamlValue::String(value) => value.clone(),
        YamlValue::Number(value) => value.to_string(),
        YamlValue::Bool(value) => value.to_string(),
        YamlValue::Null => return None,
        _ => return None,
    };
    let value = scalar.trim().to_owned();
    (!value.is_empty() && value != "null" && value != "~").then_some(value)
}

fn format_score(raw: &str) -> Option<String> {
    let raw = raw.trim().strip_suffix("/5").unwrap_or(raw.trim());
    let number = raw.parse::<f64>().ok()?;
    if !number.is_finite() || !(0.0..=5.0).contains(&number) {
        return None;
    }
    let rounded = (number * 10.0).round() / 10.0;
    let rounded = if number < 4.0 && rounded >= 4.0 {
        (number * 10.0).floor() / 10.0
    } else {
        rounded
    };
    Some(format!("{rounded:.1}/5"))
}

fn report_slug(company: &str, via: Option<&str>) -> String {
    if company == "?" {
        return via
            .map(slugify)
            .filter(|value| !value.is_empty())
            .map(|value| format!("confidential-{value}"))
            .unwrap_or_else(|| "confidential".to_owned());
    }
    let slug = slugify(company);
    if slug.is_empty() {
        "company".to_owned()
    } else {
        slug
    }
}

fn slugify(value: &str) -> String {
    let mut slug = String::new();
    let mut separator = false;
    for character in value.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(character);
            separator = false;
        } else {
            separator = true;
        }
    }
    slug
}

fn tracker_addition_tsv(
    number: &str,
    today: &str,
    meta: &ReportMeta,
    report_name: &str,
    notes: &str,
    url: &str,
) -> String {
    let mut labels = ADDITION_LABELS
        .iter()
        .map(|value| (*value).to_owned())
        .collect::<Vec<_>>();
    let mut values = vec![
        number.to_owned(),
        today.to_owned(),
        meta.company.clone(),
        meta.role.clone(),
        "Evaluated".to_owned(),
        meta.score.clone(),
        "❌".to_owned(),
        format!("[{number}](reports/{report_name})"),
        notes.to_owned(),
    ];
    if let Some(via) = meta.via.as_deref() {
        labels.push("via".to_owned());
        values.push(via.to_owned());
    }
    if !url.is_empty() {
        labels.push("url".to_owned());
        values.push(url.to_owned());
    }
    format!("{}\n{}\n", labels.join("\t"), values.join("\t"))
}

struct EvaluationTrackerMerge<'a> {
    tracker_file: &'a Path,
    data_root: &'a Path,
    code_root: &'a Path,
    report_number: &'a str,
    today: &'a str,
    meta: &'a ReportMeta,
    report_link: &'a str,
    notes: &'a str,
    url: &'a str,
}

fn merge_evaluation_tracker(update: EvaluationTrackerMerge<'_>) -> io::Result<()> {
    let EvaluationTrackerMerge {
        tracker_file,
        data_root,
        code_root,
        report_number,
        today,
        meta,
        report_link,
        notes,
        url,
    } = update;
    const DEFAULT_TRACKER: &str = "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|------|---------|------|-------|--------|-----|--------|-------|\n";
    let existing = match fs::read(tracker_file) {
        Ok(bytes) => decode_utf8_lossy(&bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let content = if existing.trim().is_empty() {
        DEFAULT_TRACKER.to_owned()
    } else {
        existing
    };
    let aliases = tracker::load_header_aliases(data_root, code_root);
    let mut lines = content.split('\n').map(str::to_owned).collect::<Vec<_>>();
    let Some((header_index, columns, header_cells)) = find_tracker_header(&lines, &aliases) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "applications tracker has no readable table",
        ));
    };
    let separator_index = header_index + 1;
    if !lines
        .get(separator_index)
        .is_some_and(|line| line.trim_start().starts_with('|') && line.contains('-'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "applications tracker has no table separator row",
        ));
    }
    let existing_rows = tracker::parse_applications(&content, data_root, code_root);
    let normalized_input = posting_urls::normalize_url(url);
    let jd_ref = notes
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix("JD: "));
    let duplicate = existing_rows.iter().find(|row| {
        if !row.company.trim().eq_ignore_ascii_case(meta.company.trim())
            && !crate::company_history::companies_match_ignoring_corporate_form(
                &row.company,
                &meta.company,
            )
        {
            return false;
        }
        if let Some(input) = normalized_input.as_deref() {
            posting_urls::normalize_url(&row.url).as_deref() == Some(input)
        } else if let Some(jd_ref) = jd_ref {
            row.notes
                .split(';')
                .map(str::trim)
                .any(|part| part == format!("JD: {jd_ref}"))
        } else {
            false
        }
    });
    let row_number = duplicate
        .and_then(|row| row.n.parse::<u64>().ok())
        .unwrap_or_else(|| {
            if existing_rows
                .iter()
                .any(|row| row.n.parse::<u64>().ok() == report_number.parse::<u64>().ok())
            {
                existing_rows
                    .iter()
                    .filter_map(|row| row.n.parse::<u64>().ok())
                    .max()
                    .unwrap_or_default()
                    .saturating_add(1)
            } else {
                report_number.parse::<u64>().unwrap_or_default()
            }
        });
    let tracker_dir = tracker_file.parent().unwrap_or(data_root);
    let report_abs = data_root.join(report_link);
    let report_cell = format!(
        "[{}]({})",
        report_number,
        relative_path(tracker_dir, &report_abs)
    );
    let mut values = vec![String::new(); header_cells.len()];
    let duplicate_line = duplicate.and_then(|row| {
        lines.iter().position(|line| {
            let cells = table_cells(line);
            columns
                .get("num")
                .and_then(|index| cells.get(*index))
                .is_some_and(|cell| cell.trim() == row.n)
        })
    });
    let old_cells = duplicate_line
        .and_then(|index| lines.get(index))
        .map(|line| table_cells(line));
    for (label, index) in columns.iter() {
        let old = old_cells
            .as_ref()
            .and_then(|cells| cells.get(*index))
            .cloned()
            .unwrap_or_default();
        let value = match label.as_str() {
            "num" => row_number.to_string(),
            "date" => today.to_owned(),
            "company" => meta.company.clone(),
            "role" => meta.role.clone(),
            "location" => old,
            "via" => meta.via.clone().unwrap_or(old),
            "score" => meta.score.clone(),
            "status" => {
                if old.is_empty() || duplicate_line.is_none() {
                    "Evaluated".to_owned()
                } else {
                    old
                }
            }
            "pdf" => {
                if old.is_empty() {
                    "❌".to_owned()
                } else {
                    old
                }
            }
            "report" => report_cell.clone(),
            "notes" => notes.to_owned(),
            "url" => {
                if url.is_empty() {
                    old
                } else {
                    url.to_owned()
                }
            }
            "applyLink" | "followUp" => old,
            _ => old,
        };
        if *index < values.len() {
            values[*index] = markdown_cell(&value);
        }
    }
    let row_line = format!("| {} |", values.join(" | "));
    if let Some(index) = duplicate_line {
        let ending = lines[index].ends_with('\r');
        lines[index] = if ending {
            format!("{row_line}\r")
        } else {
            row_line
        };
    } else {
        let number_column = columns.get("num").copied().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "applications tracker has no number column",
            )
        })?;
        let mut insert_index = separator_index + 1;
        for (index, line) in lines.iter().enumerate().skip(separator_index + 1) {
            if !line.trim_start().starts_with('|') {
                continue;
            }
            let cells = table_cells(line);
            if cells
                .get(number_column)
                .and_then(|cell| cell.trim().parse::<u64>().ok())
                .is_some_and(|number| number > row_number)
            {
                insert_index = index;
                break;
            }
            insert_index = index + 1;
        }
        let crlf = lines.iter().filter(|line| line.ends_with('\r')).count();
        let bare_lf = lines.len().saturating_sub(1).saturating_sub(crlf);
        let row_line = if crlf >= bare_lf && crlf > 0 {
            format!("{row_line}\r")
        } else {
            row_line
        };
        let final_empty = lines.last().is_some_and(String::is_empty);
        if insert_index >= lines.len() && final_empty {
            insert_index = lines.len().saturating_sub(1);
        }
        lines.insert(insert_index, row_line);
    }
    atomic_write_with_backup(tracker_file, lines.join("\n").as_bytes()).map(|_| ())
}

fn find_tracker_header(
    lines: &[String],
    aliases: &HashMap<String, String>,
) -> Option<(usize, HashMap<String, usize>, Vec<String>)> {
    for (line_index, line) in lines.iter().enumerate() {
        if !line.trim_start().starts_with('|') {
            continue;
        }
        let cells = table_cells(line);
        let mut columns = HashMap::new();
        for (index, cell) in cells.iter().enumerate() {
            if let Some(label) = aliases.get(&cell.to_lowercase()) {
                columns.insert(label.clone(), index);
            }
        }
        if ["num", "company", "role", "score", "status"]
            .iter()
            .all(|field| columns.contains_key(*field))
        {
            return Some((line_index, columns, cells));
        }
    }
    None
}

fn table_cells(line: &str) -> Vec<String> {
    let mut line = line.trim_end_matches('\r').trim();
    if let Some(value) = line.strip_prefix('|') {
        line = value;
    }
    if let Some(value) = line.strip_suffix('|') {
        line = value;
    }
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for character in line.chars() {
        if escaped {
            current.push(character);
            escaped = false;
        } else if character == '\\' {
            current.push(character);
            escaped = true;
        } else if character == '|' {
            cells.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(character);
        }
    }
    cells.push(current.trim().to_owned());
    cells
}

fn markdown_cell(value: &str) -> String {
    value.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn relative_path(from: &Path, to: &Path) -> String {
    let from = fs::canonicalize(from).unwrap_or_else(|_| from.to_owned());
    let to = fs::canonicalize(to).unwrap_or_else(|_| to.to_owned());
    let from_components = from.components().collect::<Vec<_>>();
    let to_components = to.components().collect::<Vec<_>>();
    let common = from_components
        .iter()
        .zip(&to_components)
        .take_while(|(left, right)| left == right)
        .count();
    let mut parts = vec!["..".to_owned(); from_components.len().saturating_sub(common)];
    parts.extend(
        to_components
            .iter()
            .skip(common)
            .map(|component| component.as_os_str().to_string_lossy().to_string()),
    );
    parts.join("/")
}

fn confined_data_directory(data_root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let root = data_root
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let path = data_root.join(relative);
    fs::create_dir_all(&path).map_err(|error| error.to_string())?;
    let canonical = path.canonicalize().map_err(|error| error.to_string())?;
    if !canonical.starts_with(&root) {
        return Err(format!(
            "Refusing to persist outside {}/.",
            relative.display()
        ));
    }
    Ok(canonical)
}

fn create_new_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    if let Err(error) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

fn archive_pending_tsv(additions: &Path, pending: &Path, name: &str) -> io::Result<()> {
    if !pending.exists() {
        return Ok(());
    }
    let merged = additions.join("merged");
    fs::create_dir_all(&merged)?;
    fs::rename(pending, merged.join(name))
}

#[cfg(test)]
mod tests {
    use super::{
        EvaluationOutcome, REPORT_CLOSE, REPORT_OPEN, parse_evaluation_outcome,
        parse_report_envelope, parse_report_meta,
    };

    const REPORT: &str = "# Evaluation: Acme — Engineer\n\n## Machine Summary\n```yaml\ncompany: Acme\nrole: Engineer\nscore: 4.2\nvia: Greenhouse\n```\n";

    #[test]
    fn report_envelope_requires_unique_complete_markers_and_machine_summary() {
        assert_eq!(
            parse_report_envelope("<<report-md>>\n"),
            Err(
                "The <<report-md>> envelope was never closed — the report output is incomplete."
                    .to_owned()
            )
        );
        assert!(
            parse_report_envelope(&format!("{REPORT_OPEN}\n{REPORT}\n{REPORT_CLOSE}\n")).is_ok()
        );
    }

    #[test]
    fn report_metadata_formats_score_and_requires_company_role() {
        let meta = parse_report_meta(REPORT).unwrap();
        assert_eq!(meta.company, "Acme");
        assert_eq!(meta.role, "Engineer");
        assert_eq!(meta.score, "4.2/5");
        assert!(
            parse_report_meta("# Title\n## Machine Summary\n```yaml\nscore: 4\n```\n").is_err()
        );
    }

    #[test]
    fn dedicated_confirmation_gate_is_typed_and_requires_na_verdict() {
        let output = "Stopped before scoring.\n<<evaluation-gate>>\n{\"status\":\"needs_confirmation\",\"reason\":\"dealbreaker\",\"message\":\"Confirm the work authorization requirement.\"}\n<</evaluation-gate>>\nVERDICT: N/A/5 — confirmation required\n";
        assert!(matches!(
            parse_evaluation_outcome(output, true, false),
            EvaluationOutcome::Gate(_)
        ));
        assert!(matches!(
            parse_evaluation_outcome(&output.replace("N/A/5", "4/5"), true, false),
            EvaluationOutcome::Error(_)
        ));
    }

    #[test]
    fn ac_199_report_stream_filter_hides_the_envelope_across_chunk_boundaries() {
        let mut filter = super::ReportEnvelopeStreamFilter::default();
        let visible = [
            "Working\n<<rep",
            "ort-md>>\n# private report\nbody\n<</report-",
            "md>>\nVERDICT: 4/5\n",
        ]
        .into_iter()
        .map(|chunk| filter.push(chunk))
        .collect::<String>()
            + &filter.flush();
        assert_eq!(visible, "Working\nVERDICT: 4/5\n");
    }
}
