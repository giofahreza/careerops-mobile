use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use genpdf::{
    Document, Element, PaperSize, SimplePageDecorator, elements,
    fonts::{FontData, FontFamily},
    style::{Color, Style},
};
use lopdf::Document as PdfDocument;
use regex::Regex;
use serde_json::{Map, Value, json};
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::UnicodeNormalization;

use crate::{
    documents, followups_log, profile,
    storage::{atomic_write, decode_utf8_lossy},
    tracker,
};

const DEFAULT_PAGE_FORMAT: &str = "letter";
const LETTER_COUNTRIES: [&str; 14] = [
    "BZ", "CA", "CL", "CO", "CR", "GT", "MX", "NI", "PA", "PH", "PR", "SV", "US", "VE",
];
const FONT_REGULAR: &[u8] = include_bytes!("../assets/fonts/B612-Regular.ttf");
const FONT_BOLD: &[u8] = include_bytes!("../assets/fonts/B612-Bold.ttf");
const FONT_ITALIC: &[u8] = include_bytes!("../assets/fonts/B612-Italic.ttf");
const FONT_BOLD_ITALIC: &[u8] = include_bytes!("../assets/fonts/B612-BoldItalic.ttf");
pub(crate) const EXPERIENCE_ORDER_WARNING: &str = "Experience roles were put back into newest-first order. Bullets can move inside a role. Roles stay in date order.";
static EXPERIENCE_YEAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:19|20)\d{2}\b").unwrap());
static EXPERIENCE_DASH_ENTITY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)&(?:[nm]dash|#821[12]|#x201[34]);").unwrap());
static EXPERIENCE_ENTITY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)&(?:[a-z]+|#\d+|#x[0-9a-f]+);").unwrap());
static EXPERIENCE_MONTH_RANGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([a-z]{3})[a-z]*\.?\s*(?:[-–—]|\bto\b)\s*([a-z]+)\.?,?\s*$").unwrap()
});
static EXPERIENCE_MONTH_TAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b([a-z]{3})[a-z]*\.?,?\s*$").unwrap());
static EXPERIENCE_MONTH_FIRST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^0-9/.-])((?:0?[1-9]|1[0-2]))[/.-]$").unwrap());

#[derive(Debug)]
pub(crate) struct CvEnvelope {
    pub kind: String,
    pub payload: Option<Value>,
    pub format: Option<String>,
    pub country: Option<String>,
    pub warnings: Vec<String>,
}

pub(crate) struct PdfArtifact {
    pub report_number: u64,
    pub pdf_path: PathBuf,
    pub html_path: PathBuf,
    pub format: String,
    pub page_count: usize,
    pub warnings: Vec<String>,
}

pub(crate) struct PdfArtifactRequest<'a> {
    pub(crate) data_root: &'a Path,
    pub(crate) profile_override: Option<&'a Path>,
    pub(crate) report_file: &'a Path,
    pub(crate) report_selector: &'a str,
    pub(crate) today: &'a str,
    pub(crate) format: &'a str,
    pub(crate) payload: &'a Value,
    pub(crate) ats: bool,
}

pub(crate) struct PdfIndexFailure {
    pub message: String,
}

pub(crate) fn parse_cv_envelope(text: &str) -> Result<CvEnvelope, String> {
    let normalized = text.replace("\r\n", "\n");
    let opener = Regex::new(
        r#"(?m)^`?<<cv-(html|json)(?:[ \t]+format="([^"\n]*)")?(?:[ \t]+country="([^"\n]*)")?>>`?[ \t]*$"#,
    )
    .map_err(|error| error.to_string())?;
    let closers =
        Regex::new(r"(?m)^`?<<\/cv-(html|json)>>`?[ \t]*$").map_err(|error| error.to_string())?;
    let matches = opener.captures_iter(&normalized).collect::<Vec<_>>();
    if matches.is_empty() {
        return Err("The agent emitted no CV envelope, so there is no CV to render.".to_owned());
    }
    if matches.len() > 1 {
        let all_html = matches
            .iter()
            .all(|captures| captures.get(1).is_some_and(|kind| kind.as_str() == "html"));
        let label = if all_html { "<<cv-html>>" } else { "CV" };
        return Err(format!(
            "Found {} {label} envelopes; refusing to guess which is the real CV.",
            matches.len()
        ));
    }
    let captures = &matches[0];
    let kind = captures[1].to_owned();
    let opener_match = captures.get(0).expect("capture has a full match");
    let tail = &normalized[opener_match.end()..];
    let Some(closer) = closers.captures(tail) else {
        return Err(format!(
            "The <<cv-{kind}>> envelope was never closed. The CV output is incomplete."
        ));
    };
    if closer[1] != kind {
        return Err(format!(
            "The <<cv-{kind}>> envelope was closed by <</cv-{}>>.",
            &closer[1]
        ));
    }
    let closing = closer.get(0).expect("capture has a full match");
    let body = tail[..closing.start()]
        .strip_prefix('\n')
        .unwrap_or(&tail[..closing.start()])
        .strip_suffix('\n')
        .unwrap_or_else(|| {
            tail[..closing.start()]
                .strip_prefix('\n')
                .unwrap_or(&tail[..closing.start()])
        });
    if body.trim().is_empty() {
        return Err(format!(
            "The <<cv-{kind}>> envelope was empty. No CV was tailored."
        ));
    }

    let mut warnings = Vec::new();
    let format = captures.get(2).and_then(|value| {
        let declared = value.as_str().trim();
        match declared.to_ascii_lowercase().as_str() {
            "a4" => Some("a4".to_owned()),
            "letter" => Some("letter".to_owned()),
            _ => {
                warnings.push(format!(
                    "Unrecognized page format \"{declared}\"; ignoring it."
                ));
                None
            }
        }
    });
    let country = captures
        .get(3)
        .map(|value| value.as_str().trim().to_owned())
        .filter(|value| !value.is_empty());
    if kind == "html" {
        if !Regex::new(r"(?i)</html\s*>").unwrap().is_match(body) {
            return Err(
                "The CV was cut off before its closing </html> tag. The output is incomplete."
                    .to_owned(),
            );
        }
        return Ok(CvEnvelope {
            kind,
            payload: None,
            format,
            country,
            warnings,
        });
    }

    let json_body = strip_json_code_fence(body);
    if json_body != body {
        warnings.push(
            "The agent wrapped the payload in a markdown code fence; the fence was ignored."
                .to_owned(),
        );
    }
    let payload: Value = serde_json::from_str(json_body).map_err(|_| {
        "The <<cv-json>> envelope was not valid JSON, so there is no CV to render.".to_owned()
    })?;
    if !payload.is_object() {
        return Err(
            "The <<cv-json>> envelope must hold one JSON object, so there is no CV to render."
                .to_owned(),
        );
    }
    Ok(CvEnvelope {
        kind,
        payload: Some(payload),
        format,
        country,
        warnings,
    })
}

pub(crate) fn visible_run_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    let opener = Regex::new(r#"(?m)^`?<<cv-(?:html|json)(?:[ \t]+format="[^"\n]*")?(?:[ \t]+country="[^"\n]*")?>>`?[ \t]*$"#).unwrap();
    let Some(open) = opener.find(&normalized) else {
        return text.to_owned();
    };
    let closer = Regex::new(r"(?m)^`?<<\/cv-(?:html|json)>>`?[ \t]*$").unwrap();
    let Some(close) = closer.find_at(&normalized, open.end()) else {
        return normalized[..open.start()].to_owned();
    };
    let mut visible = String::new();
    visible.push_str(&normalized[..open.start()]);
    visible.push_str(&normalized[close.end()..]);
    visible
}

pub(crate) fn read_profile_page_setting(
    data_root: &Path,
    profile_override: Option<&Path>,
) -> Option<String> {
    let profile_file = profile::profile_path(data_root, profile_override);
    let source = fs::read_to_string(profile_file).ok()?;
    let parsed = profile::parse_yaml(&source).ok()?;
    let YamlValue::Mapping(mapping) = parsed else {
        return None;
    };
    let value = mapping
        .get(YamlValue::String("page_format".to_owned()))?
        .as_str()?
        .trim();
    match value.to_ascii_lowercase().as_str() {
        "a4" => Some("a4".to_owned()),
        "letter" => Some("letter".to_owned()),
        "auto" => Some("auto".to_owned()),
        _ => None,
    }
}

pub(crate) fn page_format_instruction(setting: Option<&str>) -> String {
    match setting {
        Some(format @ ("a4" | "letter")) => format!("The user's profile sets page_format to {format}; use `<<cv-json format=\"{format}\">>` and do not choose a page size yourself."),
        Some("auto") => format!("The user's profile sets page_format to auto. Read the hiring entity's country from the evaluation report's market signals (for a remote role, use the entity that receives the CV). Put its ISO alpha-2 code in `<<cv-json country=\"DE\">>`. Letter countries are {}. If the country is unclear, omit it and the project default applies.", LETTER_COUNTRIES.join(", ")),
        _ => "Choose letter for a US or Canada company and A4 otherwise. Put the choice in `<<cv-json format=\"a4\">>` or `<<cv-json format=\"letter\">>`.".to_owned(),
    }
}

pub(crate) fn resolve_page_format(
    setting: Option<&str>,
    declared: Option<&str>,
    country: Option<&str>,
) -> (String, Vec<String>) {
    let mut warnings = Vec::new();
    match setting {
        Some("a4" | "letter") => {
            let format = setting.unwrap().to_owned();
            if declared.is_some_and(|declared| declared != format) {
                warnings.push(format!("The agent declared {}, but page_format in your profile is {format}; rendering {format}.", declared.unwrap()));
            }
            (format, warnings)
        }
        Some("auto") => {
            let country_code = country
                .map(str::trim)
                .unwrap_or_default()
                .to_ascii_uppercase();
            if country_code.len() == 2
                && country_code.bytes().all(|byte| byte.is_ascii_alphabetic())
            {
                let format = if LETTER_COUNTRIES.contains(&country_code.as_str()) {
                    "letter"
                } else {
                    "a4"
                };
                (format.to_owned(), warnings)
            } else {
                let label = if country.is_some_and(|value| !value.trim().is_empty()) {
                    format!(
                        "page_format is auto, but \"{}\" is not a two-letter country code; defaulting to {DEFAULT_PAGE_FORMAT}.",
                        country.unwrap().chars().take(16).collect::<String>()
                    )
                } else {
                    format!(
                        "page_format is auto, but the agent named no country; defaulting to {DEFAULT_PAGE_FORMAT}."
                    )
                };
                warnings.push(label);
                (DEFAULT_PAGE_FORMAT.to_owned(), warnings)
            }
        }
        _ => match declared {
            Some("a4" | "letter") => (declared.unwrap().to_owned(), warnings),
            _ => {
                warnings.push(format!(
                    "The agent declared no page format; defaulting to {DEFAULT_PAGE_FORMAT}."
                ));
                (DEFAULT_PAGE_FORMAT.to_owned(), warnings)
            }
        },
    }
}

pub(crate) fn validate_payload(payload: &Value) -> Result<Vec<String>, Vec<String>> {
    let Some(root) = payload.as_object() else {
        return Err(vec![
            "The <<cv-json>> envelope must hold one JSON object, so there is no CV to render."
                .to_owned(),
        ]);
    };
    let mut warnings = Vec::new();
    let specs: [(&str, &[&str], &[&str]); 6] = [
        (
            "experience",
            &["company", "role"],
            &[
                "company", "role", "location", "context", "dates", "period", "bullets",
            ],
        ),
        (
            "projects",
            &["name"],
            &["name", "badge", "description", "bullets", "tech", "url"],
        ),
        (
            "education",
            &["title"],
            &["title", "org", "location", "year", "description"],
        ),
        ("certifications", &["title"], &["title", "org", "year"]),
        ("awards", &["title"], &["title", "org", "year"]),
        ("skills", &["items"], &["category", "items"]),
    ];
    let mut errors = Vec::new();
    for (section, required, known) in specs {
        let Some(value) = root.get(section) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let Some(entries) = value.as_array() else {
            errors.push(format!(
                "{section}: expected an array, got {}",
                value_kind(value)
            ));
            continue;
        };
        for (index, entry) in entries.iter().enumerate() {
            let Some(entry) = entry.as_object() else {
                errors.push(format!(
                    "{section}[{index}]: expected an object with keys {}",
                    known.join(", ")
                ));
                continue;
            };
            let missing = required
                .iter()
                .filter(|key| !required_cv_field(entry, key))
                .copied()
                .collect::<Vec<_>>();
            let unknown = entry
                .keys()
                .filter(|key| !known.contains(&key.as_str()))
                .map(String::as_str)
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                let mut message = format!(
                    "{section}[{index}]: missing required field{} {}",
                    if missing.len() > 1 { "s" } else { "" },
                    missing.join(", ")
                );
                if !unknown.is_empty() {
                    message.push_str(&format!(
                        " — unrecognised key{} present: {}",
                        if unknown.len() > 1 { "s" } else { "" },
                        unknown.join(", ")
                    ));
                }
                message.push_str(&format!(" (known keys: {})", known.join(", ")));
                errors.push(message);
            } else if !unknown.is_empty() {
                warnings.push(format!(
                    "{section}[{index}]: unrecognised key{} {} will be ignored (known keys: {})",
                    if unknown.len() > 1 { "s" } else { "" },
                    unknown.join(", "),
                    known.join(", ")
                ));
            }
        }
    }
    if let Some(value) = root.get("competencies")
        && !value.is_null()
        && !value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    {
        errors.push("competencies: expected an array of strings".to_owned());
    }
    let known = [
        "lang",
        "page_format",
        "country",
        "candidate",
        "sections",
        "summary",
        "competencies",
        "experience",
        "projects",
        "education",
        "certifications",
        "awards",
        "interests",
        "skills",
        "consent",
    ];
    for key in root.keys().filter(|key| !known.contains(&key.as_str())) {
        if populated(&root[key]) {
            let key_prefix = key.chars().take(4).collect::<String>();
            let nearby = known
                .iter()
                .filter(|candidate| {
                    candidate.starts_with(&key_prefix)
                        || key.starts_with(&candidate.chars().take(4).collect::<String>())
                })
                .copied()
                .collect::<Vec<_>>();
            let hint = if nearby.is_empty() {
                String::new()
            } else {
                format!(" — did you mean {}?", nearby.join(" or "))
            };
            warnings.push(format!("{key}: not a section the html builder reads, so its content will not appear in the output{hint} (known keys: {})", known.join(", ")));
        }
    }
    if errors.is_empty() {
        Ok(warnings)
    } else {
        Err(errors)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExperienceStart {
    year: i32,
    month: Option<u8>,
}

fn parse_experience_start(period: &str) -> Option<ExperienceStart> {
    let text = EXPERIENCE_DASH_ENTITY_RE.replace_all(period, "-");
    let text = EXPERIENCE_ENTITY_RE.replace_all(&text, " ");
    let year_match = EXPERIENCE_YEAR_RE.find(&text)?;
    let year = year_match.as_str().parse::<i32>().ok()?;
    let before = &text[..year_match.start()];
    let after = &text[year_match.end()..];

    let (first_month, last_month) =
        if let Some(captures) = EXPERIENCE_MONTH_RANGE_RE.captures(before) {
            (
                month_number(captures.get(1)?.as_str()),
                month_number(captures.get(2)?.as_str()),
            )
        } else {
            let month = EXPERIENCE_MONTH_TAIL_RE
                .captures(before)
                .and_then(|captures| captures.get(1))
                .and_then(|month| month_number(month.as_str()));
            (month, None)
        };
    let crossed_year = first_month
        .zip(last_month)
        .is_some_and(|(first, last)| first > last);
    Some(ExperienceStart {
        year: year - i32::from(crossed_year),
        month: first_month.or_else(|| numeric_month(before, after)),
    })
}

fn month_number(value: &str) -> Option<u8> {
    match value.get(..3)?.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn numeric_month(before: &str, after: &str) -> Option<u8> {
    if let Some(captures) = EXPERIENCE_MONTH_FIRST_RE.captures(before) {
        return captures.get(1)?.as_str().parse().ok();
    }
    let before = before.as_bytes();
    if before.len() >= 2
        && before[before.len() - 2].is_ascii_digit()
        && matches!(before[before.len() - 1], b'/' | b'.' | b'-')
    {
        // The text before the year is the tail of a full numeric date, whose
        // month/day order cannot be inferred without the candidate's locale.
        return None;
    }

    let after = after.as_bytes();
    if !after
        .first()
        .is_some_and(|byte| matches!(byte, b'/' | b'.' | b'-'))
    {
        return None;
    }
    let digits = after[1..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits == 0 || digits > 2 {
        return None;
    }
    let month = std::str::from_utf8(&after[1..=digits])
        .ok()?
        .parse::<u8>()
        .ok()?;
    (1..=12).contains(&month).then_some(month)
}

fn compare_experience_start(left: ExperienceStart, right: ExperienceStart) -> std::cmp::Ordering {
    left.year
        .cmp(&right.year)
        .then_with(|| match (left.month, right.month) {
            (Some(left), Some(right)) => left.cmp(&right),
            _ => std::cmp::Ordering::Equal,
        })
}

pub(crate) fn restore_newest_first(payload: &mut Value) -> bool {
    let Some(experience) = payload.get_mut("experience").and_then(Value::as_array_mut) else {
        return false;
    };
    let starts = experience
        .iter()
        .map(|entry| {
            entry
                .get("dates")
                .and_then(Value::as_str)
                .and_then(parse_experience_start)
        })
        .collect::<Vec<_>>();
    let indexes = starts
        .iter()
        .enumerate()
        .filter_map(|(index, start)| start.map(|_| index))
        .collect::<Vec<_>>();
    if indexes.windows(2).all(|pair| {
        compare_experience_start(starts[pair[0]].unwrap(), starts[pair[1]].unwrap())
            != std::cmp::Ordering::Less
    }) {
        return false;
    }

    // Keep entries without a readable start date in their original slots and
    // use a stable insertion sort for the entries the legacy guard can order.
    let mut sorted_indexes = indexes.clone();
    for index in 1..sorted_indexes.len() {
        let current = sorted_indexes[index];
        let mut destination = index;
        while destination > 0
            && compare_experience_start(
                starts[current].unwrap(),
                starts[sorted_indexes[destination - 1]].unwrap(),
            ) == std::cmp::Ordering::Greater
        {
            sorted_indexes[destination] = sorted_indexes[destination - 1];
            destination -= 1;
        }
        sorted_indexes[destination] = current;
    }
    let original = experience.clone();
    for (slot, source) in indexes.into_iter().zip(sorted_indexes) {
        experience[slot] = original[source].clone();
    }
    true
}

fn required_cv_field(entry: &Map<String, Value>, key: &str) -> bool {
    let Some(value) = entry.get(key) else {
        return false;
    };
    if key == "items" {
        return value.as_str().is_some_and(|text| !text.trim().is_empty())
            || value.as_array().is_some_and(|items| {
                !items.is_empty()
                    && items
                        .iter()
                        .all(|item| item.as_str().is_some_and(|text| !text.trim().is_empty()))
            });
    }
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn populated(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(value) => !value.trim().is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(values) => !values.is_empty(),
        _ => true,
    }
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub(crate) fn prepare_artifact(request: PdfArtifactRequest<'_>) -> Result<PdfArtifact, String> {
    let PdfArtifactRequest {
        data_root,
        profile_override,
        report_file,
        report_selector,
        today,
        format,
        payload,
        ats,
    } = request;
    let mut render_payload = payload.clone();
    let mut warnings = Vec::new();
    if restore_newest_first(&mut render_payload) {
        warnings.push(EXPERIENCE_ORDER_WARNING.to_owned());
    }
    warnings.extend(
        validate_payload(&render_payload)
            .map_err(|errors| format!("Could not build the tailored CV. {}", errors.join("; ")))?,
    );
    let profile_file = profile::profile_path(data_root, profile_override);
    let profile = read_profile(&profile_file);
    let page_budget = read_page_budget(&profile)?;
    let report_number = report_file
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| {
            name.split_once('-')
                .and_then(|(digits, _)| digits.parse::<u64>().ok())
        })
        .or_else(|| report_selector.parse::<u64>().ok())
        .ok_or_else(|| "Could not determine the report number for the PDF.".to_owned())?;
    let report_num = format!("{report_number:03}");
    let company_slug = report_company_slug(report_file).unwrap_or_else(|| "company".to_owned());
    let candidate = payload.get("candidate").and_then(Value::as_object);
    let full_name = profile
        .as_ref()
        .and_then(|profile| profile.get("candidate"))
        .and_then(|candidate| candidate.get("full_name"))
        .and_then(YamlValue::as_str)
        .or_else(|| {
            candidate
                .and_then(|candidate| candidate.get("name"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default();
    let candidate_slug = slugify(full_name).unwrap_or_else(|| "candidate".to_owned());
    let output_dir = data_root.join("output");
    let output_path = output_dir.join(format!(
        "cv-{candidate_slug}-{report_num}-{company_slug}-{today}.pdf"
    ));
    ensure_output_contained(data_root, &output_path)?;
    let html_path = output_path.with_extension("html");
    let (pdf, page_count) = render_pdf(&render_payload, format)?;
    if page_count as u64 > page_budget.0 {
        let draft_path = overflow_path(&output_path);
        atomic_write(&draft_path, &pdf).map_err(|error| {
            format!(
                "Could not save the rejected page-budget render to {}: {error}",
                draft_path.display()
            )
        })?;
        let message = format!(
            "CV is {page_count} pages; the allowed maximum is {} pages. Trim lower-priority bullets, older roles, secondary projects, or the competencies strip, then regenerate. Rejected draft: {}.",
            page_budget.0,
            draft_path.display()
        );
        if page_budget.1 {
            return Err(format!("{message} (strict page budget: cv.strict_pages)."));
        }
        return Err(format!(
            "{message} Overflow is warning-only by default; the tracker was not marked ready."
        ));
    }
    atomic_write(&output_path, &pdf).map_err(|error| {
        format!(
            "Could not save the tailored CV to {}: {error}",
            output_path.display()
        )
    })?;
    let html = build_html(&render_payload, format);
    if let Err(error) = atomic_write(&html_path, html.as_bytes()) {
        warnings.push(format!(
            "The PDF rendered, but its HTML copy could not be saved: {error}"
        ));
    }
    if let Some(limit) = profile
        .as_ref()
        .and_then(|profile| profile.get("candidate"))
        .and_then(|candidate| candidate.get("full_name"))
        .and_then(YamlValue::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        && limit.encode_utf16().count() > 64
    {
        warnings.push(format!(
            "CV filename candidate name is longer than 64 characters: \"{}\".",
            limit
        ));
    }
    if ats {
        let ats_path = output_path.with_file_name(format!(
            "{}.ats.pdf",
            output_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("cv")
        ));
        let ats_html_path = output_path.with_file_name(format!(
            "{}-ats.html",
            output_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("cv")
        ));
        let folded = ats_payload(&render_payload);
        let ats_result = render_pdf(&folded, format).and_then(|(bytes, pages)| {
            if pages as u64 > page_budget.0 {
                return Err(format!(
                    "ATS CV is {pages} pages; the configured maximum is {} pages.",
                    page_budget.0
                ));
            }
            atomic_write(&ats_path, &bytes)
                .map_err(|error| format!("Could not save the ATS PDF: {error}"))?;
            let html = build_html(&folded, format);
            atomic_write(&ats_html_path, html.as_bytes())
                .map_err(|error| format!("Could not save the ATS HTML: {error}"))?;
            Ok(())
        });
        if let Err(error) = ats_result {
            let _ = fs::remove_file(&ats_path);
            warnings.push(format!(
                "ATS PDF was not created: {error}. Apply will use the styled PDF."
            ));
        }
    }
    Ok(PdfArtifact {
        report_number,
        pdf_path: output_path,
        html_path,
        format: format.to_owned(),
        page_count,
        warnings,
    })
}

fn ats_payload(payload: &Value) -> Value {
    let mut folded = payload.clone();
    let Some(root) = folded.as_object_mut() else {
        return folded;
    };
    let competencies = root
        .remove("competencies")
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let items = competencies
        .into_iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect::<Vec<_>>()
        .join(", ");
    if !items.trim().is_empty() {
        let skills = root
            .entry("skills")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(skills) = skills.as_array_mut() {
            skills.push(json!({"category":"Skills","items":items}));
        }
    }
    folded
}

fn read_profile(path: &Path) -> Option<YamlValue> {
    let bytes = fs::read(path).ok()?;
    profile::parse_yaml(&decode_utf8_lossy(&bytes)).ok()
}

fn read_page_budget(profile: &Option<YamlValue>) -> Result<(u64, bool), String> {
    let cv = profile.as_ref().and_then(|profile| profile.get("cv"));
    let Some(cv) = cv.and_then(YamlValue::as_mapping) else {
        return Ok((2, false));
    };
    let max_pages = match cv.get(YamlValue::String("max_pages".to_owned())) {
        None | Some(YamlValue::Null) => 2,
        Some(YamlValue::Number(number)) => number.as_u64().filter(|number| *number > 0).ok_or_else(|| format!("Invalid page budget in config/profile.yml: cv.max_pages \"{number}\" is not a positive integer."))?,
        Some(YamlValue::String(value)) if value.trim().bytes().all(|byte| byte.is_ascii_digit()) && !value.trim().is_empty() => value.trim().parse::<u64>().ok().filter(|number| *number > 0).ok_or_else(|| format!("Invalid page budget in config/profile.yml: cv.max_pages \"{value}\" is not a positive integer."))?,
        Some(value) => return Err(format!("Invalid page budget in config/profile.yml: cv.max_pages \"{value:?}\" is not a positive integer.")),
    };
    let strict = match cv.get(YamlValue::String("strict_pages".to_owned())) {
        None | Some(YamlValue::Null) | Some(YamlValue::Bool(false)) => false,
        Some(YamlValue::Bool(true)) => true,
        Some(value) => {
            return Err(format!(
                "Invalid page budget in config/profile.yml: cv.strict_pages \"{value:?}\" is not true or false."
            ));
        }
    };
    Ok((max_pages, strict))
}

pub(crate) async fn record_pdf_index(
    data_root: &Path,
    code_root: &Path,
    artifact: &PdfArtifact,
) -> Result<(), PdfIndexFailure> {
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let manifest = documents::resolve_manifest_path(&tracker_file);
    let pdf = relative_manifest_path(data_root, &artifact.pdf_path)?;
    let html = relative_manifest_path(data_root, &artifact.html_path).unwrap_or_default();
    let report = format!("{:03}", artifact.report_number);
    let row = format!(
        "{report}\t{pdf}\t{html}\t{}\t{}\tcv",
        artifact.format,
        chrono::Local::now().format("%Y-%m-%d")
    );
    let result = followups_log::with_report_lock(&manifest, || -> io::Result<()> {
        let existing = match fs::read_to_string(&manifest) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let mut lines = existing.lines().filter(|line| {
            if line.trim().is_empty() || line.starts_with('#') { return false; }
            let columns = line.split('\t').collect::<Vec<_>>();
            let same_path = columns.get(1).is_some_and(|existing_path| *existing_path == pdf);
            let same_report = columns.first().is_some_and(|number| number.trim().trim_start_matches('0') == report.trim_start_matches('0'));
            let existing_kind = columns.get(5).copied().unwrap_or_default().trim();
            !same_path && (!same_report || existing_kind == "cover")
        }).map(str::to_owned).collect::<Vec<_>>();
        lines.push(row.clone());
        let contents = format!("# report\tpdf\thtml\tformat\tdate\tkind - written by generate-pdf.mjs, do not edit\n{}\n", lines.join("\n"));
        atomic_write(&manifest, contents.as_bytes())
    }).await;
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(PdfIndexFailure {
            message: format!("Could not update {}: {error}", manifest.display()),
        }),
        Err(followups_log::FollowupsLockError::Busy) => Err(PdfIndexFailure {
            message: "PDF index is busy; retry the render".to_owned(),
        }),
        Err(followups_log::FollowupsLockError::Io(error)) => Err(PdfIndexFailure {
            message: format!("Could not acquire the PDF index lock: {error}"),
        }),
    }
}

pub(crate) fn write_upload_copy_if_configured(
    data_root: &Path,
    code_root: &Path,
    profile_override: Option<&Path>,
    report_file: &Path,
    artifact: &PdfArtifact,
    payload: &Value,
) -> Result<Option<PathBuf>, String> {
    let profile_file = profile::profile_path(data_root, profile_override);
    let profile = read_profile(&profile_file);
    let Some(cv) = profile.as_ref().and_then(|profile| profile.get("cv")) else {
        return Ok(None);
    };
    let Some(settings) = cv.as_mapping() else {
        return Ok(None);
    };
    let upload_copy = settings.get(YamlValue::String("upload_copy".to_owned()));
    match upload_copy {
        None | Some(YamlValue::Null) | Some(YamlValue::Bool(false)) => return Ok(None),
        Some(YamlValue::Bool(true)) => {}
        Some(value) => return Err(format!("cv.upload_copy \"{value:?}\" is not true or false")),
    }
    let full_name = profile
        .as_ref()
        .and_then(|profile| profile.get("candidate"))
        .and_then(|candidate| candidate.get("full_name"))
        .and_then(YamlValue::as_str)
        .unwrap_or_default();
    let tracker_file = tracker::resolve_tracker_path(data_root, code_root);
    let role = fs::read(&tracker_file)
        .ok()
        .map(|bytes| decode_utf8_lossy(&bytes))
        .map(|contents| tracker::parse_applications(&contents, data_root, code_root))
        .and_then(|applications| {
            let report_name = report_file.file_name()?.to_str()?;
            applications.into_iter().find_map(|application| {
                let linked = crate::posting_urls::markdown_link_pairs(&application.report)
                    .into_iter()
                    .any(|(_, target)| {
                        Path::new(&target)
                            .file_name()
                            .and_then(|name| name.to_str())
                            == Some(report_name)
                    });
                linked.then_some(application.role)
            })
        })
        .filter(|role| !role.trim().is_empty())
        .or_else(|| {
            payload
                .get("candidate")
                .and_then(|candidate| candidate.get("title"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut name = cv_upload_name(full_name, &role);
    if name.chars().count() > 64 {
        name = cv_upload_name(full_name, "");
    }
    let stem = artifact
        .pdf_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("cv");
    let target = artifact
        .pdf_path
        .parent()
        .unwrap_or(data_root)
        .join("upload")
        .join(stem)
        .join(name);
    ensure_output_contained(data_root, &target)?;
    let bytes = fs::read(&artifact.pdf_path)
        .map_err(|error| format!("Could not read the rendered PDF for its upload copy: {error}"))?;
    atomic_write(&target, &bytes)
        .map_err(|error| format!("Could not write upload copy {}: {error}", target.display()))?;
    Ok(Some(target))
}

pub(crate) fn cv_upload_name(full_name: &str, role: &str) -> String {
    let name = file_words(full_name, true);
    let role = file_words(&short_role(role), false);
    [name, role, "CV".to_owned()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        + ".pdf"
}

fn short_role(role: &str) -> String {
    let mut value = role;
    if let Some(position) = value.find(" @ ") {
        value = &value[..position];
    } else {
        let lower = value.to_ascii_lowercase();
        if let Some(position) = lower.find(" at ")
            && value[position + 4..]
                .chars()
                .next()
                .is_some_and(char::is_uppercase)
        {
            value = &value[..position];
        }
    }
    let parenthetical = Regex::new(r"\s*\([^()]*\)").unwrap();
    let without_parenthetical = parenthetical.replace_all(value, "");
    let chars = without_parenthetical.char_indices().collect::<Vec<_>>();
    for (index, (position, character)) in chars.iter().enumerate() {
        if *character == ',' || *character == '(' {
            return without_parenthetical[..*position].trim().to_owned();
        }
        if matches!(character, '-' | '–' | '—' | '|' | '·' | '•')
            && index > 0
            && index + 1 < chars.len()
            && chars[index - 1].1.is_whitespace()
            && chars[index + 1].1.is_whitespace()
        {
            return without_parenthetical[..*position].trim().to_owned();
        }
    }
    without_parenthetical.trim().to_owned()
}

fn file_words(value: &str, recase_caps: bool) -> String {
    let decomposed = value.nfd().collect::<String>();
    let mut words = Vec::new();
    let mut current = String::new();
    let mut previous_latin = false;
    for character in decomposed.chars() {
        if unicode_normalization::char::is_combining_mark(character) {
            let dropped_latin_accent =
                previous_latin && ('\u{0300}'..='\u{036f}').contains(&character);
            if !dropped_latin_accent && !current.is_empty() {
                current.push(character);
            }
        } else if character.is_alphanumeric() {
            current.push(character);
            previous_latin = is_latin_letter(character);
        } else {
            if !current.is_empty() {
                words.push(recase_word(std::mem::take(&mut current), recase_caps));
            }
            previous_latin = false;
        }
    }
    if !current.is_empty() {
        words.push(recase_word(current, recase_caps));
    }
    words.join("-")
}

fn recase_word(word: String, recase_caps: bool) -> String {
    if !recase_caps {
        return word.nfc().collect();
    }
    let has_upper = word.chars().any(char::is_uppercase);
    let has_lower = word.chars().any(char::is_lowercase);
    if word.chars().count() < 2 || !has_upper || has_lower {
        return word.nfc().collect();
    }
    let mut characters = word.chars();
    let first = characters
        .next()
        .unwrap()
        .to_uppercase()
        .collect::<String>();
    first + &characters.as_str().to_lowercase()
}

fn is_latin_letter(character: char) -> bool {
    character.is_ascii_alphabetic()
        || matches!(character as u32, 0x00c0..=0x024f | 0x1e00..=0x1eff | 0xa720..=0xa7ff)
}

fn relative_manifest_path(root: &Path, path: &Path) -> Result<String, PdfIndexFailure> {
    path.strip_prefix(root)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .map_err(|_| PdfIndexFailure {
            message: format!("{} is outside the tracker workspace", path.display()),
        })
}

fn report_company_slug(report_file: &Path) -> Option<String> {
    let name = report_file.file_name()?.to_str()?;
    let rest = name.split_once('-')?.1;
    let suffix = Regex::new(r"-\d{4}-\d{2}-\d{2}\.md$").ok()?;
    let company = suffix.replace(rest, "");
    (company != rest && !company.is_empty()).then(|| company.into_owned())
}

fn slugify(value: &str) -> Option<String> {
    let mut result = String::new();
    let mut dash = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            result.push(character);
            dash = false;
        } else if !dash && !result.is_empty() {
            result.push('-');
            dash = true;
        }
    }
    let slug = result.trim_matches('-').to_owned();
    (!slug.is_empty()).then_some(slug)
}

fn overflow_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("cv");
    let mut candidate = path.with_file_name(format!("{stem}.overflow.pdf"));
    let mut number = 2_u32;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{stem}.overflow-{number}.pdf"));
        number += 1;
    }
    candidate
}

fn ensure_output_contained(root: &Path, target: &Path) -> Result<(), String> {
    if target.strip_prefix(root).is_err() {
        return Err(format!("{} is outside the data root", target.display()));
    }
    let canonical_root = root
        .canonicalize()
        .map_err(|error| format!("Could not resolve the data root: {error}"))?;
    let mut anchor = target.to_owned();
    while !anchor.exists() {
        anchor = anchor
            .parent()
            .ok_or_else(|| format!("{} has no existing parent", target.display()))?
            .to_owned();
    }
    let canonical_anchor = anchor
        .canonicalize()
        .map_err(|error| format!("Could not resolve the output path: {error}"))?;
    if !canonical_anchor.starts_with(&canonical_root) {
        return Err(format!(
            "{} resolves outside the data root",
            target.display()
        ));
    }
    Ok(())
}

fn strip_json_code_fence(body: &str) -> &str {
    let lines = body.split('\n').collect::<Vec<_>>();
    if lines.first().is_none_or(|line| {
        let line = line.trim();
        !(line == "```"
            || (line.starts_with("```")
                && line[3..]
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_')))
    }) {
        return body;
    }
    let Some(last) = lines.iter().rposition(|line| !line.trim().is_empty()) else {
        return body;
    };
    if last == 0 || lines[last].trim() != "```" {
        return body;
    }
    &body[lines[0].len() + 1..body.rfind("```").unwrap_or(body.len())]
}

fn render_pdf(payload: &Value, format: &str) -> Result<(Vec<u8>, usize), String> {
    let regular = FontData::new(FONT_REGULAR.to_vec(), None)
        .map_err(|error| format!("Could not load the bundled PDF font: {error}"))?;
    let bold = FontData::new(FONT_BOLD.to_vec(), None)
        .map_err(|error| format!("Could not load the bundled PDF font: {error}"))?;
    let italic = FontData::new(FONT_ITALIC.to_vec(), None)
        .map_err(|error| format!("Could not load the bundled PDF font: {error}"))?;
    let bold_italic = FontData::new(FONT_BOLD_ITALIC.to_vec(), None)
        .map_err(|error| format!("Could not load the bundled PDF font: {error}"))?;
    let font = FontFamily {
        regular,
        bold,
        italic,
        bold_italic,
    };
    let mut doc = Document::new(font);
    doc.set_title(
        payload
            .get("candidate")
            .and_then(|candidate| candidate.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("Career Ops CV"),
    );
    doc.set_minimal_conformance();
    doc.set_paper_size(if format == "a4" {
        PaperSize::A4
    } else {
        PaperSize::Letter
    });
    doc.set_font_size(10);
    doc.set_line_spacing(1.15);
    let mut decorator = SimplePageDecorator::new();
    decorator.set_margins(15);
    doc.set_page_decorator(decorator);

    let accent = Color::Rgb(8, 118, 130);
    let purple = Color::Rgb(106, 72, 152);
    let candidate = payload.get("candidate").and_then(Value::as_object);
    let name = candidate
        .and_then(|candidate| candidate.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !name.trim().is_empty() {
        push_paragraph(&mut doc, name, 25, true, None);
    }
    let title = candidate
        .and_then(|candidate| candidate.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !title.trim().is_empty() {
        push_paragraph(&mut doc, title, 13, false, Some(accent));
    }
    let contact = ["location", "phone", "email"]
        .into_iter()
        .filter_map(|key| {
            candidate
                .and_then(|candidate| candidate.get(key))
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    let mut contact = contact;
    for key in ["linkedin", "github", "portfolio"] {
        if let Some(value) = candidate.and_then(|candidate| candidate.get(key)) {
            let display = value
                .get("display")
                .and_then(Value::as_str)
                .or_else(|| value.get("url").and_then(Value::as_str))
                .filter(|value| !value.trim().is_empty());
            if let Some(display) = display {
                contact.push(display.to_owned());
            }
        }
    }
    if !contact.is_empty() {
        push_paragraph(&mut doc, &contact.join("  ·  "), 9, false, None);
    }
    doc.push(elements::Break::new(0.8));
    let sections = payload.get("sections").and_then(Value::as_object);
    let summary = text(payload.get("summary"));
    if !summary.trim().is_empty() {
        push_section(
            &mut doc,
            section_name(sections, "summary", "Professional Summary"),
            accent,
        );
        push_paragraph(&mut doc, &summary, 10, false, None);
    }
    let competencies = payload
        .get("competencies")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !competencies.is_empty() {
        push_section(
            &mut doc,
            section_name(sections, "competencies", "Core Competencies"),
            accent,
        );
        push_paragraph(
            &mut doc,
            &competencies.join("  ·  "),
            9,
            false,
            Some(purple),
        );
    }
    let experience = payload
        .get("experience")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !experience.is_empty() {
        push_section(
            &mut doc,
            section_name(sections, "experience", "Work Experience"),
            accent,
        );
        for item in &experience {
            let company = text(item.get("company"));
            let role = text(item.get("role"));
            let mut line = format!("{company} — {role}");
            let metadata = ["location", "dates"]
                .into_iter()
                .filter_map(|key| {
                    item.get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .map(str::to_owned)
                })
                .collect::<Vec<_>>();
            if !metadata.is_empty() {
                line.push_str(&format!("  |  {}", metadata.join("  |  ")));
            }
            push_paragraph(&mut doc, &line, 10, true, Some(purple));
            let context = text(item.get("context"));
            if !context.trim().is_empty() {
                push_paragraph(&mut doc, &context, 9, false, None);
            }
            if let Some(bullets) = item.get("bullets").and_then(Value::as_array) {
                for bullet in bullets
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                {
                    doc.push(elements::BulletPoint::new(
                        elements::Paragraph::new(strip_markdown_bold(bullet))
                            .styled(Style::new().with_font_size(9)),
                    ));
                }
            }
            doc.push(elements::Break::new(0.35));
        }
    }
    let projects = payload
        .get("projects")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !projects.is_empty() {
        push_section(
            &mut doc,
            section_name(sections, "projects", "Projects"),
            accent,
        );
        for item in &projects {
            let mut line = text(item.get("name"));
            for key in ["badge", "tech"] {
                let value = text(item.get(key));
                if !value.trim().is_empty() {
                    line.push_str(&format!("  |  {value}"));
                }
            }
            push_paragraph(&mut doc, &line, 10, true, Some(purple));
            let description = text(item.get("description"));
            if !description.trim().is_empty() {
                push_paragraph(&mut doc, &description, 9, false, None);
            }
            if let Some(bullets) = item.get("bullets").and_then(Value::as_array) {
                for bullet in bullets
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                {
                    doc.push(elements::BulletPoint::new(
                        elements::Paragraph::new(strip_markdown_bold(bullet))
                            .styled(Style::new().with_font_size(9)),
                    ));
                }
            }
        }
    }
    for (key, fallback, title_key, other_keys) in [
        (
            "education",
            "Education",
            "title",
            ["org", "location", "year", "description"],
        ),
        (
            "certifications",
            "Certifications",
            "title",
            ["org", "year", "", ""],
        ),
        (
            "awards",
            "Awards & Honors",
            "title",
            ["org", "year", "", ""],
        ),
    ] {
        let entries = payload
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if entries.is_empty() {
            continue;
        }
        push_section(&mut doc, section_name(sections, key, fallback), accent);
        for item in entries {
            let mut line = text(item.get(title_key));
            let detail = other_keys
                .into_iter()
                .filter(|key| !key.is_empty())
                .filter_map(|key| {
                    item.get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .map(str::to_owned)
                })
                .collect::<Vec<_>>();
            if !detail.is_empty() {
                line.push_str(&format!("  |  {}", detail.join("  |  ")));
            }
            push_paragraph(&mut doc, &line, 9, true, None);
            let description = text(item.get("description"));
            if !description.trim().is_empty() {
                push_paragraph(&mut doc, &description, 9, false, None);
            }
        }
    }
    let skills = payload
        .get("skills")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !skills.is_empty() {
        push_section(&mut doc, section_name(sections, "skills", "Skills"), accent);
        for item in skills {
            let category = text(item.get("category"));
            let items = match item.get("items") {
                Some(Value::String(items)) => items.clone(),
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => String::new(),
            };
            let line = if category.trim().is_empty() {
                items
            } else {
                format!("{category}: {items}")
            };
            if !line.trim().is_empty() {
                push_paragraph(&mut doc, &line, 9, false, None);
            }
        }
    }
    let interests = payload
        .get("interests")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    if !interests.trim().is_empty() {
        push_section(
            &mut doc,
            section_name(sections, "interests", "Interests"),
            accent,
        );
        push_paragraph(&mut doc, &interests, 9, false, None);
    }
    let consent = text(payload.get("consent"));
    if !consent.trim().is_empty() {
        push_paragraph(&mut doc, &consent, 8, false, None);
    }

    let mut bytes = Vec::new();
    doc.render(&mut bytes)
        .map_err(|error| format!("Could not render the tailored CV: {error}"))?;
    let parsed = PdfDocument::load_mem(&bytes)
        .map_err(|error| format!("The rendered CV is not a readable PDF: {error}"))?;
    let pages = parsed.get_pages().len();
    if pages == 0 {
        return Err("The PDF renderer produced no pages.".to_owned());
    }
    Ok((bytes, pages))
}

fn push_section(doc: &mut Document, title: String, color: Color) {
    doc.push(elements::Break::new(0.5));
    doc.push(
        elements::Paragraph::new(title.to_ascii_uppercase())
            .styled(Style::new().bold().with_font_size(11).with_color(color)),
    );
    doc.push(elements::Break::new(0.2));
}

fn push_paragraph(doc: &mut Document, value: &str, size: u8, bold: bool, color: Option<Color>) {
    let mut style = Style::new().with_font_size(size);
    if bold {
        style = style.bold();
    }
    if let Some(color) = color {
        style = style.with_color(color);
    }
    doc.push(elements::Paragraph::new(strip_markdown_bold(value)).styled(style));
}

fn text(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn section_name(sections: Option<&Map<String, Value>>, key: &str, fallback: &str) -> String {
    sections
        .and_then(|sections| sections.get(key))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

fn strip_markdown_bold(value: &str) -> String {
    value.replace("**", "")
}

fn build_html(payload: &Value, format: &str) -> String {
    let title = payload
        .get("candidate")
        .and_then(|candidate| candidate.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let candidate = payload.get("candidate");
    let sections = payload.get("sections").and_then(Value::as_object);
    let mut body = format!("<header><h1>{}</h1>", escape_html(title));
    for key in ["title", "location", "phone", "email"] {
        if let Some(value) = candidate
            .and_then(|candidate| candidate.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        {
            body.push_str(&format!("<p>{}</p>", escape_html(value)));
        }
    }
    for key in ["linkedin", "github", "portfolio"] {
        let value = candidate.and_then(|candidate| candidate.get(key));
        if let Some(label) = value
            .and_then(|value| {
                value
                    .get("display")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("url").and_then(Value::as_str))
            })
            .filter(|value| !value.trim().is_empty())
        {
            body.push_str(&format!("<p>{}</p>", escape_html(label)));
        }
    }
    body.push_str("</header>");
    let summary = text(payload.get("summary"));
    if !summary.trim().is_empty() {
        append_html_section(
            &mut body,
            sections,
            "summary",
            "Professional Summary",
            &format!("<p>{}</p>", escape_html(&summary)),
        );
    }
    let competencies = payload
        .get("competencies")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(|value| format!("<li>{}</li>", escape_html(value)))
                .collect::<String>()
        })
        .unwrap_or_default();
    if !competencies.is_empty() {
        append_html_section(
            &mut body,
            sections,
            "competencies",
            "Core Competencies",
            &format!("<ul>{competencies}</ul>"),
        );
    }
    if let Some(entries) = payload.get("experience").and_then(Value::as_array) {
        let mut content = String::new();
        for item in entries {
            content.push_str(&format!(
                "<article><strong>{}</strong> — {}",
                escape_html(&text(item.get("company"))),
                escape_html(&text(item.get("role")))
            ));
            let metadata = ["location", "dates", "context"]
                .into_iter()
                .filter_map(|key| {
                    item.get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .map(escape_html)
                })
                .collect::<Vec<_>>();
            if !metadata.is_empty() {
                content.push_str(&format!("<p class=\"meta\">{}</p>", metadata.join(" · ")));
            }
            if let Some(bullets) = item.get("bullets").and_then(Value::as_array) {
                content.push_str("<ul>");
                for bullet in bullets
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                {
                    content.push_str(&format!(
                        "<li>{}</li>",
                        escape_html(&strip_markdown_bold(bullet))
                    ));
                }
                content.push_str("</ul>");
            }
            content.push_str("</article>");
        }
        if !content.is_empty() {
            append_html_section(
                &mut body,
                sections,
                "experience",
                "Work Experience",
                &content,
            );
        }
    }
    if let Some(entries) = payload.get("projects").and_then(Value::as_array) {
        let mut content = String::new();
        for item in entries {
            content.push_str(&format!(
                "<article><strong>{}</strong>",
                escape_html(&text(item.get("name")))
            ));
            let metadata = ["badge", "tech", "url"]
                .into_iter()
                .filter_map(|key| {
                    item.get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .map(escape_html)
                })
                .collect::<Vec<_>>();
            if !metadata.is_empty() {
                content.push_str(&format!("<p class=\"meta\">{}</p>", metadata.join(" · ")));
            }
            let description = text(item.get("description"));
            if !description.trim().is_empty() {
                content.push_str(&format!(
                    "<p>{}</p>",
                    escape_html(&strip_markdown_bold(&description))
                ));
            }
            content.push_str("</article>");
        }
        if !content.is_empty() {
            append_html_section(&mut body, sections, "projects", "Projects", &content);
        }
    }
    for (key, fallback, title_key, detail_keys) in [
        (
            "education",
            "Education",
            "title",
            ["org", "location", "year", "description"],
        ),
        (
            "certifications",
            "Certifications",
            "title",
            ["org", "year", "", ""],
        ),
        (
            "awards",
            "Awards & Honors",
            "title",
            ["org", "year", "", ""],
        ),
    ] {
        if let Some(entries) = payload.get(key).and_then(Value::as_array) {
            let mut content = String::new();
            for item in entries {
                content.push_str(&format!(
                    "<article><strong>{}</strong>",
                    escape_html(&text(item.get(title_key)))
                ));
                let details = detail_keys
                    .into_iter()
                    .filter(|key| !key.is_empty() && *key != "description")
                    .filter_map(|key| {
                        item.get(key)
                            .and_then(Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                            .map(escape_html)
                    })
                    .collect::<Vec<_>>();
                if !details.is_empty() {
                    content.push_str(&format!("<p class=\"meta\">{}</p>", details.join(" · ")));
                }
                let description = text(item.get("description"));
                if !description.trim().is_empty() {
                    content.push_str(&format!("<p>{}</p>", escape_html(&description)));
                }
                content.push_str("</article>");
            }
            if !content.is_empty() {
                append_html_section(&mut body, sections, key, fallback, &content);
            }
        }
    }
    if let Some(entries) = payload.get("skills").and_then(Value::as_array) {
        let content = entries
            .iter()
            .filter_map(|item| {
                let category = escape_html(&text(item.get("category")));
                let items = match item.get("items") {
                    Some(Value::String(items)) => items.clone(),
                    Some(Value::Array(items)) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                    _ => String::new(),
                };
                (!items.trim().is_empty()).then(|| {
                    if category.is_empty() {
                        format!("<p>{}</p>", escape_html(&items))
                    } else {
                        format!(
                            "<p><strong>{category}:</strong> {}</p>",
                            escape_html(&items)
                        )
                    }
                })
            })
            .collect::<String>();
        append_html_section(&mut body, sections, "skills", "Skills", &content);
    }
    let interests = payload
        .get("interests")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(escape_html)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    if !interests.is_empty() {
        append_html_section(
            &mut body,
            sections,
            "interests",
            "Interests",
            &format!("<p>{interests}</p>"),
        );
    }
    let consent = text(payload.get("consent"));
    if !consent.trim().is_empty() {
        body.push_str(&format!("<footer>{}</footer>", escape_html(&consent)));
    }
    format!(
        "<!doctype html><html lang=\"{}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{}</title><style>@page{{size:{};margin:0.6in}}body{{font:11pt/1.5 'B612',Arial,sans-serif;color:#20242a;max-width:8.5in;margin:0 auto}}h1{{font-size:28pt;margin:0}}h2{{font-size:12pt;text-transform:uppercase;letter-spacing:.06em;color:#087682;border-bottom:1px solid #087682;padding-bottom:3px}}.meta{{font-size:9pt;color:#4b5563}}article{{margin:.55em 0}}li{{margin:.2em 0}}footer{{border-top:1px solid #bbb;margin-top:1.5em;padding-top:.5em;font-size:8pt}}</style></head><body>{body}</body></html>",
        escape_html(payload.get("lang").and_then(Value::as_str).unwrap_or("en")),
        escape_html(title),
        if format == "a4" { "A4" } else { "Letter" }
    )
}

fn append_html_section(
    body: &mut String,
    sections: Option<&Map<String, Value>>,
    key: &str,
    fallback: &str,
    content: &str,
) {
    if content.is_empty() {
        return;
    }
    body.push_str(&format!(
        "<section><h2>{}</h2>{content}</section>",
        escape_html(&section_name(sections, key, fallback))
    ));
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::{
        cv_upload_name, page_format_instruction, parse_cv_envelope, parse_experience_start,
        resolve_page_format, restore_newest_first, short_role, strip_json_code_fence,
        validate_payload, visible_run_text,
    };
    use serde_json::json;

    #[test]
    fn ac_200_parses_json_envelope_and_fenced_body() {
        let result = parse_cv_envelope("intro\n<<cv-json format=\"a4\">>\n```json\n{\"candidate\":{}}\n```\n<</cv-json>>\nVERDICT: 5/5").unwrap();
        assert_eq!(result.kind, "json");
        assert_eq!(result.format.as_deref(), Some("a4"));
        assert_eq!(result.payload.unwrap()["candidate"], json!({}));
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("code fence"))
        );
    }

    #[test]
    fn ac_200_rejects_missing_duplicate_mismatched_and_bad_json_envelopes() {
        assert!(
            parse_cv_envelope("nothing")
                .unwrap_err()
                .contains("no CV envelope")
        );
        assert!(
            parse_cv_envelope("<<cv-json>>\n{}\n<</cv-json>>\n<<cv-json>>\n{}\n<</cv-json>>")
                .unwrap_err()
                .contains("2 CV envelopes")
        );
        assert!(
            parse_cv_envelope("<<cv-json>>\n{}\n<</cv-html>>")
                .unwrap_err()
                .contains("closed by")
        );
        assert!(
            parse_cv_envelope("<<cv-json>>\nnope\n<</cv-json>>")
                .unwrap_err()
                .contains("valid JSON")
        );
    }

    #[test]
    fn ac_200_filters_cv_body_from_stream_text() {
        assert_eq!(
            visible_run_text("before\n<<cv-json>>\n{\"x\":1}\n<</cv-json>>\nafter"),
            "before\n\nafter"
        );
        assert_eq!(visible_run_text("plain output"), "plain output");
    }

    #[test]
    fn ac_200_page_format_precedence_matches_profile_and_country_rules() {
        assert_eq!(
            resolve_page_format(Some("a4"), Some("letter"), None).0,
            "a4"
        );
        assert_eq!(
            resolve_page_format(Some("auto"), None, Some("US")).0,
            "letter"
        );
        assert_eq!(resolve_page_format(Some("auto"), None, Some("ID")).0, "a4");
        assert_eq!(resolve_page_format(Some("auto"), None, None).0, "letter");
        assert_eq!(resolve_page_format(None, Some("a4"), None).0, "a4");
        assert_eq!(resolve_page_format(None, None, None).0, "letter");
        assert!(page_format_instruction(Some("auto")).contains("Letter countries"));
    }

    #[test]
    fn ac_200_validates_rendered_cv_sections_and_required_fields() {
        let payload = json!({"experience":[{"company":"Acme","role":"Engineer","bullets":["Built it"]}], "skills":[{"category":"Tools","items":["Rust"]}]});
        assert!(validate_payload(&payload).unwrap().is_empty());
        let invalid = json!({"education":[{"org":"School"}], "projects":"not a list"});
        let errors = validate_payload(&invalid).unwrap_err();
        assert!(errors.iter().any(|error| error.contains("education[0]")));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("projects: expected an array"))
        );
    }

    #[test]
    fn ac_202_restores_parseable_roles_and_keeps_unknown_date_slots_stable() {
        assert_eq!(
            parse_experience_start("Nov - Feb 2023"),
            Some(super::ExperienceStart {
                year: 2022,
                month: Some(11)
            })
        );
        assert_eq!(
            parse_experience_start("09/2021 - 04/2022"),
            Some(super::ExperienceStart {
                year: 2021,
                month: Some(9)
            })
        );
        assert_eq!(
            parse_experience_start("2022-09"),
            Some(super::ExperienceStart {
                year: 2022,
                month: Some(9)
            })
        );
        assert_eq!(
            parse_experience_start("Aug&nbsp;2022 &ndash; Present"),
            Some(super::ExperienceStart {
                year: 2022,
                month: Some(8)
            })
        );
        assert_eq!(
            parse_experience_start("03/04/2024"),
            Some(super::ExperienceStart {
                year: 2024,
                month: None
            })
        );

        let mut payload = json!({
            "experience":[
                {"company":"Older","dates":"2018 - 2020","bullets":["Older role bullet"]},
                {"company":"Unknown date","dates":"to present"},
                {"company":"Newer","dates":"2022 - Present","bullets":["Newer role bullet"]},
                {"company":"Same year, unknown month","dates":"2020 - 2023"}
            ]
        });
        assert!(restore_newest_first(&mut payload));
        assert_eq!(
            payload["experience"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["company"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["Newer", "Unknown date", "Same year, unknown month", "Older"]
        );
        assert_eq!(payload["experience"][0]["bullets"][0], "Newer role bullet");
        assert_eq!(payload["experience"][3]["bullets"][0], "Older role bullet");

        let mut tied = json!({
            "experience":[
                {"company":"First tie","dates":"2020"},
                {"company":"Second tie","dates":"2020"}
            ]
        });
        assert!(!restore_newest_first(&mut tied));
        assert_eq!(tied["experience"][0]["company"], "First tie");

        let mut same_year = json!({
            "experience":[
                {"company":"January","dates":"Jan 2020 - Present"},
                {"company":"December","dates":"Dec 2020 - Present"}
            ]
        });
        assert!(restore_newest_first(&mut same_year));
        assert_eq!(same_year["experience"][0]["company"], "December");
    }

    #[test]
    fn ac_200_renders_a_selectable_text_pdf_with_bundled_fonts() {
        let payload = json!({
            "candidate":{"name":"Jane Smith","title":"Backend Engineer","email":"jane@example.test"},
            "summary":"Builds reliable systems.",
            "experience":[{"company":"Acme","role":"Engineer","dates":"2022–Present","bullets":["Built Rust services"]}],
            "skills":[{"category":"Languages","items":["Rust", "Go"]}]
        });
        let (bytes, pages) = super::render_pdf(&payload, "letter").unwrap();
        assert_eq!(&bytes[..5], b"%PDF-");
        assert_eq!(pages, 1);
        let extracted = pdf_extract::extract_text_from_mem(&bytes).unwrap();
        assert!(extracted.contains("Jane Smith"), "{extracted}");
        assert!(extracted.contains("Backend Engineer"), "{extracted}");
        assert!(extracted.contains("Built Rust services"), "{extracted}");
        assert!(extracted.contains("jane@example.test"), "{extracted}");
    }

    #[test]
    fn ac_200_json_fence_strip_requires_a_pair() {
        assert_eq!(strip_json_code_fence("```json\n{}\n```"), "{}\n");
        assert_eq!(strip_json_code_fence("```json\n{}"), "```json\n{}");
    }

    #[test]
    fn ac_200_upload_copy_names_keep_candidate_and_role_rules() {
        assert_eq!(short_role("Data Engineer, Data Quality"), "Data Engineer");
        assert_eq!(short_role("Analyst at Acme"), "Analyst");
        assert_eq!(
            cv_upload_name("José Müller", "Data Engineer, Data Quality"),
            "Jose-Muller-Data-Engineer-CV.pdf"
        );
        assert_eq!(
            cv_upload_name("JANE DOE", "Analyst"),
            "Jane-Doe-Analyst-CV.pdf"
        );
        assert_eq!(
            cv_upload_name("ИВАН ПЕТРОВ", "COBOL Engineer"),
            "Иван-Петров-COBOL-Engineer-CV.pdf"
        );
    }

    #[test]
    fn ac_351_upload_name_matches_apply_filename_rules() {
        assert_eq!(
            cv_upload_name("JANE DOE", "Senior Data Engineer, Data Quality"),
            "Jane-Doe-Senior-Data-Engineer-CV.pdf"
        );
        assert_eq!(cv_upload_name("", ""), "CV.pdf");
        let outside_latin_accent_range = '\u{1ab0}';
        assert_eq!(
            cv_upload_name(&format!("Jane{outside_latin_accent_range} Doe"), ""),
            format!("Jane{outside_latin_accent_range}-Doe-CV.pdf")
        );
    }
}
