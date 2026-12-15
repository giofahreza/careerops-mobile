use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Map as JsonMap, Value as JsonValue, json};

use crate::{
    AppState,
    storage::{atomic_write_with_backup, resolve_user_file_write_target},
};

const PROFILE_FILE: &str = "_profile.md";
const TEMPLATE_FILE: &str = "_profile.template.md";
const NOTES_START: &str = "<!-- co-web-notes:start -->";
const NOTES_END: &str = "<!-- co-web-notes:end -->";
const BAD_JSON: &str = "bad json";

struct SectionSpec {
    id: &'static str,
    heading: &'static str,
    optional: bool,
}

const SECTIONS: &[SectionSpec] = &[
    SectionSpec {
        id: "targetRoles",
        heading: "## Your Target Roles",
        optional: false,
    },
    SectionSpec {
        id: "adaptiveFraming",
        heading: "## Your Adaptive Framing",
        optional: false,
    },
    SectionSpec {
        id: "naturalLevel",
        heading: "## Your Natural Level & Company-Stage Calibration",
        optional: true,
    },
    SectionSpec {
        id: "exitNarrative",
        heading: "## Your Exit Narrative",
        optional: false,
    },
    SectionSpec {
        id: "crossCuttingAdvantage",
        heading: "## Your Cross-cutting Advantage",
        optional: false,
    },
    SectionSpec {
        id: "portfolio",
        heading: "## Your Portfolio / Demo",
        optional: false,
    },
    SectionSpec {
        id: "compTargets",
        heading: "## Your Comp Targets",
        optional: false,
    },
    SectionSpec {
        id: "negotiationScripts",
        heading: "## Your Negotiation Scripts",
        optional: false,
    },
    SectionSpec {
        id: "locationPolicy",
        heading: "## Your Location Policy",
        optional: false,
    },
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProfileSectionState {
    pub id: &'static str,
    pub heading: &'static str,
    pub state: &'static str,
    pub optional: bool,
}

#[derive(Debug)]
enum PersonalizationError {
    Unsure(String),
    Internal(String),
}

impl PersonalizationError {
    fn unsure(reason: impl Into<String>) -> Self {
        Self::Unsure(format!(
            "modes/_profile.md was left untouched: {}",
            reason.into()
        ))
    }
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
    let file = profile_path(data_root);
    let user = match read_exact(&file) {
        Ok(user) => user,
        Err(problem) => return failure(problem),
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let template = match read_template(code_root) {
        Ok(template) => template,
        Err(problem) => return failure(problem),
    };
    Json(json!({
        "exists": user.is_some(),
        "sections": section_state(user.as_deref().unwrap_or(""), &template),
    }))
    .into_response()
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let uri = request.uri().clone();
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let payload = match serde_json::from_slice::<JsonValue>(&bytes) {
        Ok(JsonValue::Object(object)) => object,
        _ => return error(StatusCode::BAD_REQUEST, BAD_JSON),
    };
    let rendered = coerce_personalization(&payload);
    if rendered.is_empty() {
        return error(StatusCode::BAD_REQUEST, "nothing to write");
    }
    let Some(data_root) = state.data_root.as_deref() else {
        return error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let dry_run = query_dry_run(&uri) || payload.get("dryRun") == Some(&JsonValue::Bool(true));
    let file = profile_path(data_root);
    let source = match read_exact(&file) {
        Ok(Some(source)) => source,
        Ok(None) => {
            let code_root = state.code_root.as_deref().unwrap_or(data_root);
            match read_template(code_root) {
                Ok(template) => template,
                Err(problem) => return failure(problem),
            }
        }
        Err(problem) => return failure(problem),
    };
    let merged = match merge_sections(&source, &rendered) {
        Ok(merged) => merged,
        Err(problem) => return failure(problem),
    };
    let ids = rendered
        .iter()
        .map(|section| section.id)
        .collect::<Vec<_>>();
    if dry_run {
        return Json(json!({
            "ok": true,
            "dryRun": true,
            "sections": ids,
            "preview": merged,
        }))
        .into_response();
    }
    let target = match resolve_user_file_write_target(&file) {
        Ok(target) => target,
        Err(write_error) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, &write_error.to_string());
        }
    };
    if let Err(write_error) = atomic_write_with_backup(&target, merged.as_bytes()) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, &write_error.to_string());
    }
    let labels = rendered
        .iter()
        .map(|section| {
            SECTIONS
                .iter()
                .find(|spec| spec.id == section.id)
                .and_then(|spec| spec.heading.strip_prefix("## Your "))
                .unwrap_or(section.id)
        })
        .collect::<Vec<_>>();
    Json(json!({"ok": true, "sections": ids, "labels": labels})).into_response()
}

#[derive(Debug)]
struct RenderedSection {
    id: &'static str,
    body: String,
}

struct Row {
    first: Option<String>,
    second: Option<String>,
    third: Option<String>,
}

#[derive(Clone, Copy)]
enum TableStyle {
    Plain,
    BoldFirst,
    ProofDefault,
}

fn coerce_personalization(payload: &JsonMap<String, JsonValue>) -> Vec<RenderedSection> {
    let mut rendered = Vec::new();

    if let Some(JsonValue::Array(rows)) = payload.get("targetRoles") {
        let rows = rows
            .iter()
            .filter_map(|row| {
                let object = row.as_object()?;
                let row = Row {
                    first: field(object, "archetype", 80),
                    second: field(object, "axes", 200),
                    third: field(object, "buys", 200),
                };
                row.first.as_ref()?;
                Some(row)
            })
            .take(8)
            .collect::<Vec<_>>();
        if !rows.is_empty() {
            rendered.push(RenderedSection {
                id: "targetRoles",
                body: render_table(
                    &[
                        "| Archetype | Thematic axes | What they buy |",
                        "|-----------|---------------|---------------|",
                    ],
                    &rows,
                    TableStyle::BoldFirst,
                ),
            });
        }
    }

    if let Some(JsonValue::Array(rows)) = payload.get("adaptiveFraming") {
        let rows = rows
            .iter()
            .filter_map(|row| {
                let object = row.as_object()?;
                let row = Row {
                    first: field(object, "role", 80),
                    second: field(object, "emphasize", 200),
                    third: field(object, "proof", 160),
                };
                row.first.as_ref()?;
                row.second.as_ref()?;
                Some(row)
            })
            .take(8)
            .collect::<Vec<_>>();
        if !rows.is_empty() {
            rendered.push(RenderedSection {
                id: "adaptiveFraming",
                body: render_table(
                    &[
                        "| If the role is... | Emphasize about you... | Proof point sources |",
                        "|-------------------|------------------------|---------------------|",
                    ],
                    &rows,
                    TableStyle::ProofDefault,
                ),
            });
        }
    }

    if let Some(JsonValue::Array(rows)) = payload.get("naturalLevel") {
        let rows = rows
            .iter()
            .filter_map(|row| {
                let object = row.as_object()?;
                let row = Row {
                    first: field(object, "stage", 80),
                    second: field(object, "title", 120),
                    third: field(object, "why", 200),
                };
                row.first.as_ref()?;
                row.second.as_ref()?;
                Some(row)
            })
            .take(6)
            .collect::<Vec<_>>();
        if !rows.is_empty() {
            rendered.push(RenderedSection {
                id: "naturalLevel",
                body: render_table(
                    &[
                        "| Company stage | Title that fits you | Why (your evidence) |",
                        "|---------------|---------------------|---------------------|",
                    ],
                    &rows,
                    TableStyle::Plain,
                ),
            });
        }
    }

    for (id, name, limit) in [
        ("exitNarrative", "exitNarrative", 1200),
        ("crossCuttingAdvantage", "crossCuttingAdvantage", 600),
        ("compTargets", "compTargets", 800),
    ] {
        if let Some(value) = payload.get(name).and_then(|value| js_string(value, limit)) {
            rendered.push(RenderedSection {
                id,
                body: strip_prose_heading(&value),
            });
        }
    }

    if let Some(object) = payload.get("portfolio").and_then(JsonValue::as_object)
        && let Some(url) = field(object, "url", 300).filter(|url| {
            url.get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
                || url
                    .get(..8)
                    .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        })
    {
        let mut lines = vec![format!("- url: {url}")];
        if let Some(description) = field(object, "description", 300) {
            lines.push(format!("- what: {description}"));
        }
        if let Some(when) = field(object, "whenToShare", 200) {
            lines.push(format!("- when_to_share: {when}"));
        }
        rendered.push(RenderedSection {
            id: "portfolio",
            body: lines.join("\n"),
        });
    }

    if let Some(items) = payload
        .get("negotiationScripts")
        .and_then(|v| string_list(v, 300, 6))
        && !items.is_empty()
    {
        rendered.push(RenderedSection {
            id: "negotiationScripts",
            body: items
                .iter()
                .map(|item| format!("> \"{}\"", strip_script_quotes(item)))
                .collect::<Vec<_>>()
                .join("\n\n"),
        });
    }

    if let Some(items) = payload
        .get("locationPolicy")
        .and_then(|v| string_list(v, 300, 8))
        && !items.is_empty()
    {
        rendered.push(RenderedSection {
            id: "locationPolicy",
            body: items
                .iter()
                .map(|item| format!("- {item}"))
                .collect::<Vec<_>>()
                .join("\n"),
        });
    }

    rendered.sort_by_key(|section| {
        SECTIONS
            .iter()
            .position(|spec| spec.id == section.id)
            .unwrap_or(usize::MAX)
    });
    rendered
}

fn render_table(headers: &[&str; 2], rows: &[Row], style: TableStyle) -> String {
    let mut lines = headers
        .iter()
        .map(|line| (*line).to_owned())
        .collect::<Vec<_>>();
    for row in rows {
        let first = cell(row.first.as_deref());
        let second = cell(row.second.as_deref());
        let third = cell(row.third.as_deref());
        let line = match style {
            TableStyle::BoldFirst => format!("| **{first}** | {second} | {third} |"),
            TableStyle::ProofDefault if third.is_empty() => {
                format!("| {first} | {second} | cv.md |")
            }
            TableStyle::Plain | TableStyle::ProofDefault => {
                format!("| {first} | {second} | {third} |")
            }
        };
        lines.push(line);
    }
    lines.join("\n")
}

fn field(object: &JsonMap<String, JsonValue>, name: &str, max: usize) -> Option<String> {
    object.get(name).and_then(|value| js_string(value, max))
}

fn js_string(value: &JsonValue, max: usize) -> Option<String> {
    let JsonValue::String(raw) = value else {
        return None;
    };
    let normalized = normalize_whitespace(raw);
    (!normalized.is_empty()).then(|| truncate_js_string(&normalized, max))
}

fn string_list(value: &JsonValue, item_limit: usize, item_count: usize) -> Option<Vec<String>> {
    let JsonValue::Array(values) = value else {
        return None;
    };
    let values = values
        .iter()
        .filter_map(|value| js_string(value, item_limit))
        .take(item_count)
        .collect::<Vec<_>>();
    (!values.is_empty()).then_some(values)
}

fn normalize_whitespace(input: &str) -> String {
    let mut output = String::new();
    let mut pending = false;
    for character in input.chars() {
        if is_js_whitespace(character) {
            pending |= !output.is_empty();
        } else {
            if pending {
                output.push(' ');
                pending = false;
            }
            output.push(character);
        }
    }
    output
}

fn truncate_js_string(input: &str, max: usize) -> String {
    let mut used = 0;
    let mut end = 0;
    for (index, character) in input.char_indices() {
        let units = character.len_utf16();
        if used + units > max {
            break;
        }
        used += units;
        end = index + character.len_utf8();
    }
    input[..end].to_owned()
}

fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'..='\u{000D}' | '\u{0020}' | '\u{00A0}' | '\u{1680}'
            | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}'
            | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

fn cell(value: Option<&str>) -> String {
    value.unwrap_or("").replace('|', "/")
}

fn strip_prose_heading(value: &str) -> String {
    let hashes = value.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&hashes) {
        return value.to_owned();
    }
    let after = &value[hashes..];
    let whitespace = after
        .char_indices()
        .take_while(|(_, c)| is_js_whitespace(*c))
        .map(|(index, c)| index + c.len_utf8())
        .last();
    match whitespace {
        Some(length) if length > 0 => after[length..].to_owned(),
        _ => value.to_owned(),
    }
}

fn strip_script_quotes(value: &str) -> String {
    let mut value = value;
    if let Some(first) = value.chars().next()
        && matches!(first, '"' | '“')
    {
        value = &value[first.len_utf8()..];
    }
    if let Some(last) = value.chars().next_back()
        && matches!(last, '"' | '”')
    {
        value = &value[..value.len() - last.len_utf8()];
    }
    value.to_owned()
}

fn query_dry_run(uri: &Uri) -> bool {
    uri.query().is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "dryRun")
            .is_some_and(|(_, value)| value == "1")
    })
}

#[derive(Clone)]
struct Heading {
    level: u8,
    heading: String,
    start: usize,
    body_start: usize,
    end: usize,
}

struct HeadingScan {
    heads: Vec<Heading>,
    unsure: Option<String>,
}

fn scan_headings(text: &str) -> HeadingScan {
    let mut heads = Vec::new();
    let mut unsure = None;
    let mut fence: Option<(char, usize)> = None;
    let mut in_comment = false;
    let mut position = 0;

    while position < text.len() {
        let newline = text[position..].find('\n').map(|offset| position + offset);
        let next = newline.map_or(text.len(), |index| index + 1);
        let mut line_end = newline.unwrap_or(text.len());
        if newline.is_some() && line_end > position && text.as_bytes()[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        let line = &text[position..line_end];
        let marker = fence_marker(line);

        if let Some((fence_char, fence_len)) = fence {
            if marker.is_some_and(|(character, length, marker_end)| {
                character == fence_char
                    && length >= fence_len
                    && trim_js(&line[marker_end..]).is_empty()
            }) {
                fence = None;
            }
        } else {
            let is_heading = line.starts_with("# ") || line.starts_with("## ");
            if is_heading && in_comment {
                let line_name = truncate_js_string(trim_js(line), 60);
                unsure.get_or_insert_with(|| {
                    format!("a heading-looking line (\"{line_name}\") sits inside an HTML comment")
                });
            } else if is_heading {
                heads.push(Heading {
                    level: u8::from(line.starts_with("## ")) + 1,
                    heading: trim_js(line).to_owned(),
                    start: position,
                    body_start: next,
                    end: text.len(),
                });
            } else if let Some((character, length, _)) = marker
                && !in_comment
            {
                fence = Some((character, length));
            }
            if fence.is_none() {
                scan_comment_delimiters(line, &mut in_comment);
            }
        }
        position = next;
    }

    if fence.is_some() {
        unsure.get_or_insert_with(|| "a code fence is never closed".to_owned());
    }
    if in_comment {
        unsure.get_or_insert_with(|| "an HTML comment is never closed".to_owned());
    }
    for index in 0..heads.len() {
        if let Some(next) = heads.get(index + 1) {
            heads[index].end = next.start;
        }
    }
    HeadingScan { heads, unsure }
}

fn fence_marker(line: &str) -> Option<(char, usize, usize)> {
    let spaces = line.bytes().take_while(|byte| *byte == b' ').count();
    if spaces > 3 {
        return None;
    }
    let character = line.get(spaces..)?.chars().next()?;
    if character != '\x60' && character != '~' {
        return None;
    }
    let length = line[spaces..]
        .chars()
        .take_while(|value| *value == character)
        .count();
    (length >= 3).then_some((character, length, spaces + length))
}

fn scan_comment_delimiters(line: &str, in_comment: &mut bool) {
    let mut position = 0;
    loop {
        let delimiter = if *in_comment { "-->" } else { "<!--" };
        let Some(offset) = line[position..].find(delimiter) else {
            break;
        };
        position += offset + delimiter.len();
        *in_comment = !*in_comment;
    }
}

fn section_state(user: &str, template: &str) -> Vec<JsonValue> {
    profile_section_states(user, template)
        .into_iter()
        .map(|section| {
            json!({
                "id": section.id,
                "heading": section.heading,
                "state": section.state
            })
        })
        .collect()
}

pub(crate) fn unfilled_profile_sections(
    user: &str,
    template: &str,
) -> Option<Vec<ProfileSectionState>> {
    let user_headings = scan_headings(user)
        .heads
        .into_iter()
        .filter(|heading| heading.level == 2)
        .map(|heading| heading.heading)
        .collect::<HashSet<_>>();
    if !SECTIONS
        .iter()
        .any(|section| user_headings.contains(section.heading))
    {
        return None;
    }
    Some(
        profile_section_states(user, template)
            .into_iter()
            .filter(|section| {
                section.state != "filled"
                    && !(section.optional && !user_headings.contains(section.heading))
            })
            .collect(),
    )
}

/// Section names that still match the shipped template, as used in the
/// assistant's setup context. A missing user file is compared as empty text;
/// unreadable files or templates remain an unknown state for the caller.
pub(crate) fn assistant_generic_sections(
    data_root: &Path,
    code_root: &Path,
) -> Result<Vec<String>, ()> {
    let user = read_exact(&profile_path(data_root))
        .map_err(|_| ())?
        .unwrap_or_default();
    let template = read_template(code_root).map_err(|_| ())?;
    Ok(profile_section_states(&user, &template)
        .into_iter()
        .filter(|section| section.state != "filled")
        .map(|section| {
            section
                .heading
                .strip_prefix("## Your ")
                .unwrap_or(section.heading)
                .to_lowercase()
        })
        .collect())
}

fn profile_section_states(user: &str, template: &str) -> Vec<ProfileSectionState> {
    let user = section_bodies(user);
    let template = section_bodies(template);
    SECTIONS
        .iter()
        .map(|section| {
            let state = match user.get(section.heading) {
                None => "missing",
                Some(body) if body.is_empty() => "missing",
                Some(body)
                    if body
                        == template
                            .get(section.heading)
                            .map(String::as_str)
                            .unwrap_or("") =>
                {
                    "template"
                }
                Some(_) => "filled",
            };
            ProfileSectionState {
                id: section.id,
                heading: section.heading,
                state,
                optional: section.optional,
            }
        })
        .collect()
}

fn section_bodies(markdown: &str) -> HashMap<String, String> {
    scan_headings(markdown)
        .heads
        .into_iter()
        .filter(|heading| heading.level == 2)
        .map(|heading| {
            let body = strip_html_comments(&markdown[heading.body_start..heading.end]);
            (heading.heading, normalize_whitespace(&body))
        })
        .collect()
}

fn strip_html_comments(body: &str) -> String {
    let mut current = body.to_owned();
    loop {
        let mut output = String::new();
        let mut position = 0;
        loop {
            let Some(offset) = current[position..].find("<!--") else {
                output.push_str(&current[position..]);
                break;
            };
            let start = position + offset;
            output.push_str(&current[position..start]);
            let Some(end_offset) = current[start + 4..].find("-->") else {
                break;
            };
            position = start + 4 + end_offset + 3;
        }
        if output == current {
            return current;
        }
        current = output;
    }
}

fn merge_sections(
    source: &str,
    rendered: &[RenderedSection],
) -> Result<String, PersonalizationError> {
    let scan = scan_headings(source);
    if let Some(reason) = scan.unsure {
        return Err(PersonalizationError::unsure(reason));
    }
    let eol = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let body_for = |id: &str| {
        rendered
            .iter()
            .find(|section| section.id == id)
            .map(|section| section.body.replace("\r\n", "\n").replace('\n', eol))
            .expect("requested section has a rendered body")
    };
    let mut edits = Vec::new();
    let mut missing = Vec::new();

    for section in SECTIONS {
        if !rendered.iter().any(|value| value.id == section.id) {
            continue;
        }
        let found = scan
            .heads
            .iter()
            .filter(|heading| heading.level == 2 && heading.heading == section.heading)
            .collect::<Vec<_>>();
        if found.len() > 1 {
            return Err(PersonalizationError::unsure(format!(
                "\"{}\" appears {} times",
                section.heading,
                found.len()
            )));
        }
        let Some(heading) = found.first() else {
            missing.push(section);
            continue;
        };
        let region = &source[heading.body_start..heading.end];
        if region.contains(NOTES_START) || region.contains(NOTES_END) {
            return Err(PersonalizationError::unsure(format!(
                "\"{}\" contains the assistant's notes block",
                section.heading
            )));
        }
        let lead = leading_blank_prefix_len(region);
        let trail = trailing_whitespace_len(region);
        if lead == region.len() {
            let open = if heading.body_start > heading.start
                && source.as_bytes()[heading.body_start - 1] == b'\n'
            {
                eol.to_owned()
            } else {
                format!("{eol}{eol}")
            };
            edits.push(Edit {
                start: heading.body_start,
                end: heading.end,
                replacement: format!(
                    "{open}{}{eol}{}",
                    body_for(section.id),
                    if heading.end < source.len() { eol } else { "" }
                ),
            });
        } else {
            edits.push(Edit {
                start: heading.body_start + lead,
                end: heading.end - trail,
                replacement: body_for(section.id),
            });
        }
    }

    let notes_index = scan.heads.iter().position(|heading| {
        heading.level == 2 && source[heading.body_start..heading.end].contains(NOTES_START)
    });
    if !missing.is_empty() {
        let at = notes_index
            .and_then(|index| scan.heads.get(index).map(|heading| heading.start))
            .unwrap_or(source.len());
        let before = &source[..at];
        let empty_body_ends_at_insertion =
            edits.iter().any(|edit| edit.start == at && edit.end == at);
        let gap = if before.is_empty() {
            String::new()
        } else if empty_body_ends_at_insertion {
            eol.to_owned()
        } else if !before.ends_with('\n') {
            format!("{eol}{eol}")
        } else if ends_in_blank_line(before) {
            String::new()
        } else {
            eol.to_owned()
        };
        let block = missing
            .iter()
            .map(|section| format!("{}{eol}{eol}{}{eol}", section.heading, body_for(section.id)))
            .collect::<Vec<_>>()
            .join(eol);
        edits.push(Edit {
            start: at,
            end: at,
            replacement: format!("{gap}{block}{}", if at < source.len() { eol } else { "" }),
        });
    }

    edits.sort_by_key(|edit| std::cmp::Reverse(edit.start));
    let mut merged = source.to_owned();
    let mut cursor = 0;
    while cursor < edits.len() {
        let start = edits[cursor].start;
        let mut group_end = cursor + 1;
        while group_end < edits.len() && edits[group_end].start == start {
            group_end += 1;
        }
        let group = &edits[cursor..group_end];
        let mut end = start;
        let mut replacement = String::new();
        for edit in group.iter().filter(|edit| edit.end > start) {
            end = end.max(edit.end);
            replacement.push_str(&edit.replacement);
        }
        for edit in group.iter().filter(|edit| edit.end == start) {
            replacement.push_str(&edit.replacement);
        }
        merged.replace_range(start..end, &replacement);
        cursor = group_end;
    }

    let mut expected = scan
        .heads
        .iter()
        .map(|heading| heading.heading.clone())
        .collect::<Vec<_>>();
    let insertion = notes_index.unwrap_or(expected.len());
    expected.splice(
        insertion..insertion,
        missing.iter().map(|section| section.heading.to_owned()),
    );
    let after = scan_headings(&merged);
    if after.unsure.is_some()
        || after.heads.len() != expected.len()
        || after
            .heads
            .iter()
            .zip(&expected)
            .any(|(heading, name)| heading.heading != *name)
    {
        return Err(PersonalizationError::unsure(
            "the new text would change where the file's sections begin and end",
        ));
    }
    Ok(merged)
}

struct Edit {
    start: usize,
    end: usize,
    replacement: String,
}

fn leading_blank_prefix_len(region: &str) -> usize {
    let bytes = region.as_bytes();
    let mut position = 0;
    loop {
        let mut indent_end = position;
        while matches!(bytes.get(indent_end), Some(b' ' | b'\t')) {
            indent_end += 1;
        }
        if bytes.get(indent_end) == Some(&b'\n') {
            position = indent_end + 1;
        } else if bytes.get(indent_end) == Some(&b'\r') && bytes.get(indent_end + 1) == Some(&b'\n')
        {
            position = indent_end + 2;
        } else {
            return position;
        }
    }
}

fn trailing_whitespace_len(region: &str) -> usize {
    let mut start = region.len();
    for (index, character) in region.char_indices().rev() {
        if is_js_whitespace(character) {
            start = index;
        } else {
            break;
        }
    }
    region.len() - start
}

fn ends_in_blank_line(text: &str) -> bool {
    let last_nl = text.len() - 1;
    let line_start = text[..last_nl].rfind('\n').map_or(0, |index| index + 1);
    let mut line = &text[line_start..last_nl];
    if let Some(without_cr) = line.strip_suffix('\r') {
        line = without_cr;
    }
    line.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
}

fn profile_path(data_root: &Path) -> PathBuf {
    data_root.join("modes").join(PROFILE_FILE)
}
fn template_path(code_root: &Path) -> PathBuf {
    code_root.join("modes").join(TEMPLATE_FILE)
}

fn read_exact(file: &Path) -> Result<Option<String>, PersonalizationError> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(PersonalizationError::Internal(error.to_string())),
    };
    String::from_utf8(bytes).map(Some).map_err(|_| {
        PersonalizationError::unsure(format!(
            "{} is not valid UTF-8",
            file.file_name().unwrap_or_default().to_string_lossy()
        ))
    })
}

fn read_template(code_root: &Path) -> Result<String, PersonalizationError> {
    match read_exact(&template_path(code_root))? {
        Some(template) if !trim_js(&template).is_empty() => Ok(template),
        _ => Err(PersonalizationError::Internal(
            "modes/_profile.template.md is missing from the career-ops checkout".to_owned(),
        )),
    }
}

pub(crate) fn trim_js(value: &str) -> &str {
    let start = value
        .char_indices()
        .find(|(_, ch)| !is_js_whitespace(*ch))
        .map_or(value.len(), |(i, _)| i);
    let end = value
        .char_indices()
        .rev()
        .find(|(_, ch)| !is_js_whitespace(*ch))
        .map_or(start, |(i, ch)| i + ch.len_utf8());
    &value[start..end]
}

fn failure(problem: PersonalizationError) -> Response {
    match problem {
        PersonalizationError::Unsure(message) => (
            StatusCode::CONFLICT,
            Json(json!({"error": message, "code": "PROFILE_PARSE_UNSURE"})),
        )
            .into_response(),
        PersonalizationError::Internal(message) => {
            error(StatusCode::INTERNAL_SERVER_ERROR, &message)
        }
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
