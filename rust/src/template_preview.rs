use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    sync::LazyLock,
};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use regex::{Captures, Regex};
use serde_json::{Value, json};

use crate::{AppState, template_catalog};

const PREVIEW_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:";
const PREVIEW_HEADER_CSP: &str =
    "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:";
const PARTIAL_SECTIONS: [&str; 7] = [
    "competencies",
    "experience",
    "projects",
    "education",
    "certifications",
    "awards",
    "skills",
];

static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([^{}]*)\}\}").expect("valid template token regex"));
static COMMENT_OR_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<!--.*?-->|<head(?:\s[^>]*|)>").expect("valid HTML head regex")
});
static MANIFEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<!--\s*career-ops-template\s*(.*?)-->").expect("valid template manifest regex")
});
static MANIFEST_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*([a-zA-Z_]+)\s*:\s*(.*?)\s*$").expect("valid template manifest line regex")
});
static ENTRY_ZONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<!--ENTRY-->(.*?)<!--/ENTRY-->").expect("valid partial entry zone regex")
});
static BLOCK_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<!--([A-Z][A-Z0-9_]+)-->").expect("valid partial block start regex")
});
static CONTACT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)<div class="contact-row">.*?</div>"#).expect("valid contact row regex")
});
static TITLE_SLOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)\n([ \t]*)\{\{TITLE_BLOCK\}\}").expect("valid title block regex")
});

#[derive(Default)]
struct Partial {
    entry: String,
    blocks: HashMap<String, PartialBlock>,
}

#[derive(Default)]
struct PartialBlock {
    present: String,
    absent: String,
}

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let mut name = String::new();
    let mut kind = "cv".to_owned();
    let mut name_seen = false;
    let mut kind_seen = false;
    if let Some(query) = request.uri().query() {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "name" if !name_seen => {
                    name = value.into_owned();
                    name_seen = true;
                }
                "kind" if !kind_seen => {
                    kind = value.into_owned();
                    kind_seen = true;
                }
                _ => {}
            }
        }
    }
    if kind != "cv" && kind != "cover" {
        return error(StatusCode::BAD_REQUEST, "kind must be cv or cover");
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
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let templates = match template_catalog::discover_templates(data_root, code_root, &kind) {
        Ok(templates) => templates,
        Err(message) => return error(StatusCode::NOT_FOUND, &message),
    };
    let Some(template) = templates.get(&name) else {
        return error(
            StatusCode::NOT_FOUND,
            &format!(
                "Template not found: {}",
                name.chars().take(80).collect::<String>()
            ),
        );
    };
    if let Err(message) = template_catalog::validate_selectable_template(&template.path, &kind) {
        return error(StatusCode::NOT_FOUND, &message);
    }
    let rendered = if kind == "cv" {
        render_cv(&template.path)
    } else {
        render_cover(&template.path)
    };
    let html = match rendered {
        Ok(html) => inject_preview_csp(&html),
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .header("content-security-policy", PREVIEW_HEADER_CSP)
        .body(Body::from(html))
        .expect("static preview response headers are valid")
}

fn render_cv(template_path: &Path) -> Result<String, String> {
    let template = read_template(template_path)?;
    let payload = sample_cv();
    let partials = load_partials(template_path)?;
    let candidate = payload
        .get("candidate")
        .and_then(Value::as_object)
        .ok_or_else(|| "sample CV candidate is missing".to_owned())?;
    let phone = json_text(candidate.get("phone"));
    let email = json_text(candidate.get("email"));
    let location = json_text(candidate.get("location"));
    let name = json_text(candidate.get("name"));
    let contact_row = build_cv_contact_row(&phone, &email, &location);
    let mut html = CONTACT_ROW
        .replace_all(&template, contact_row.as_str())
        .into_owned();
    // The sample has no headline. Match the legacy renderer by removing the
    // title slot's newline and indentation with it.
    html = TITLE_SLOT.replace_all(&html, "").into_owned();

    let mut fields = HashMap::new();
    fields.insert("LANG".to_owned(), "en".to_owned());
    fields.insert("PAGE_WIDTH".to_owned(), "8.5in".to_owned());
    fields.insert("NAME".to_owned(), escape_html(&name));
    fields.insert(
        "SECTION_SUMMARY".to_owned(),
        "Professional Summary".to_owned(),
    );
    fields.insert(
        "SUMMARY_TEXT".to_owned(),
        escape_html(json_text(payload.get("summary"))),
    );
    for (key, label) in [
        ("competencies", "Core Competencies"),
        ("experience", "Work Experience"),
        ("projects", "Projects"),
        ("education", "Education"),
        ("certifications", "Certifications"),
        ("awards", "Awards & Honors"),
        ("interests", "Interests"),
        ("skills", "Skills"),
    ] {
        fields.insert(
            format!("SECTION_{}", key.to_ascii_uppercase()),
            escape_html(label),
        );
        fields.insert(
            key.to_ascii_uppercase(),
            render_cv_section(key, &payload, &partials)?,
        );
    }
    fields.insert("CONSENT".to_owned(), String::new());
    fields.insert("PHOTO".to_owned(), String::new());
    fields.insert("PHONE".to_owned(), escape_html(&phone));
    fields.insert("EMAIL".to_owned(), escape_html(&email));
    fields.insert("LOCATION".to_owned(), escape_html(&location));
    fields.insert("LINKEDIN_URL".to_owned(), String::new());
    fields.insert("LINKEDIN_DISPLAY".to_owned(), String::new());
    fields.insert("PORTFOLIO_URL".to_owned(), String::new());
    fields.insert("PORTFOLIO_DISPLAY".to_owned(), String::new());
    fill_template(&html, &fields)
}

fn render_cover(template_path: &Path) -> Result<String, String> {
    let template = read_template(template_path)?;
    let candidate = json!({
        "name": "Jordan Rivera",
        "phone": "+1 555 010 0142",
        "email": "jordan.rivera@example.com",
        "location": "Springfield, USA"
    });
    let letter = json!({
        "company": "Northwind Example Co.",
        "role_title": "Head of Operations",
        "greeting": "Dear Hiring Team,",
        "opening": "I am writing about the Head of Operations role. Running operations for a growing company is the work I have done for the last eight years.",
        "profile_intro": "At Harbor & Pine Labs I rebuilt the planning cycle and led a team of 14. Before that I opened a second fulfilment site on budget and two weeks early.",
        "achievements": [
            {"lead":"Planning", "impact":"cut the quarterly cycle from six weeks to three."},
            {"lead":"Vendors", "impact":"consolidated four contracts into two, saving 18% of annual spend."}
        ],
        "closing": "I would welcome a conversation about how I can help your team.",
        "signature": {"valediction":"Sincerely,"}
    });
    let name = json_text(candidate.get("name"));
    let email = json_text(candidate.get("email"));
    let phone = json_text(candidate.get("phone"));
    let location = json_text(candidate.get("location"));
    let mut fields = HashMap::new();
    fields.insert("NAME".to_owned(), escape_html(&name));
    fields.insert(
        "CONTACT_LINE".to_owned(),
        [
            escape_html(&location),
            format!(
                "<a href=\"mailto:{}\">{}</a>",
                escape_html(&email),
                escape_html(&email)
            ),
            escape_html(&phone),
        ]
        .join(" &nbsp;|&nbsp; "),
    );
    fields.insert("CREDENTIALS_BLOCK".to_owned(), String::new());
    fields.insert(
        "ROLE_TITLE".to_owned(),
        escape_html(json_text(letter.get("role_title"))),
    );
    fields.insert(
        "DATELINE".to_owned(),
        [json_text(letter.get("company"))]
            .into_iter()
            .map(|value| escape_html(&value))
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(" &nbsp;&nbsp; "),
    );
    fields.insert("RECIPIENT_BLOCK".to_owned(), String::new());
    fields.insert(
        "GREETING_BLOCK".to_owned(),
        format!(
            "<p class=\"greeting\">{}</p>",
            escape_html(json_text(letter.get("greeting")))
        ),
    );
    fields.insert(
        "OPENING".to_owned(),
        escape_html(json_text(letter.get("opening"))),
    );
    fields.insert(
        "PROFILE_INTRO".to_owned(),
        escape_html(json_text(letter.get("profile_intro"))),
    );
    fields.insert("ACHIEVEMENTS_BLOCK".to_owned(), cover_achievements(&letter));
    fields.insert("PROBLEMS_BLOCK".to_owned(), String::new());
    fields.insert(
        "CLOSING_BLOCK".to_owned(),
        format!("<p>{}</p>", escape_html(json_text(letter.get("closing")))),
    );
    fields.insert("LANGUAGE_CLOSING_BLOCK".to_owned(), String::new());
    fields.insert(
        "SIGNATURE_BLOCK".to_owned(),
        format!(
            "<p class=\"signature\">Sincerely,<br>{}</p>",
            escape_html(&name)
        ),
    );
    fields.insert("FOOTNOTES_BLOCK".to_owned(), String::new());
    fill_template(&template, &fields)
}

fn sample_cv() -> Value {
    json!({
        "lang":"en",
        "page_format":"letter",
        "candidate":{
            "name":"Jordan Rivera",
            "phone":"+1 555 010 0142",
            "email":"jordan.rivera@example.com",
            "location":"Springfield, USA"
        },
        "summary":"Operations leader who builds small teams and the systems they run on. Eight years turning unclear processes into dependable ones, with a record of shipping on schedule.",
        "competencies":["Process design", "Team leadership", "Budgeting", "Vendor management", "Reporting"],
        "experience":[
            {
                "company":"Harbor & Pine Labs", "role":"Director of Operations", "location":"Remote",
                "context":"Mid-size product company, 120 people.", "dates":"2021 - Present",
                "bullets":[
                    "Rebuilt the quarterly planning cycle, cutting planning time from six weeks to three.",
                    "Led a team of 14 across support, logistics and finance operations.",
                    "Consolidated four vendor contracts into two, saving 18% of the annual spend."
                ]
            },
            {
                "company":"Cedar Row Trading", "role":"Operations Manager", "location":"Springfield, USA",
                "dates":"2016 - 2021",
                "bullets":[
                    "Introduced weekly metrics reviews that the leadership team kept using after the first year.",
                    "Opened a second fulfilment site on budget and two weeks early."
                ]
            }
        ],
        "projects":[{
            "name":"Onboarding playbook", "badge":"Internal", "tech":"Docs, checklists",
            "description":"A one-page-per-role guide that cut new-hire ramp time from 90 days to 60."
        }],
        "education":[{
            "title":"BA in Business Administration", "org":"Springfield State University",
            "location":"Springfield, USA", "year":"2016", "description":"Graduated with honors."
        }],
        "certifications":[{"title":"Project Management Professional", "org":"Sample Institute", "year":"2019"}],
        "awards":[{"title":"Operations Excellence Award", "org":"Harbor & Pine Labs", "year":"2023"}],
        "skills":[
            {"category":"Tools", "items":"Spreadsheets, SQL, workflow automation"},
            {"category":"Languages", "items":["English", "Spanish"]}
        ],
        "interests":["Trail running", "Board games", "Woodworking"]
    })
}

fn render_cv_section(
    section: &str,
    payload: &Value,
    partials: &HashMap<String, Partial>,
) -> Result<String, String> {
    let partial = partials.get(section);
    let values = payload
        .get(section)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    match section {
        "competencies" => values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| {
                if let Some(partial) = partial {
                    fill_entry(
                        partial,
                        &[ ("TAG", escape_html(value)) ],
                        &[],
                    )
                } else {
                    Ok(format!("<span class=\"competency-tag\">{}</span>", escape_html(value)))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|items| items.join("\n      ")),
        "experience" => values
            .iter()
            .filter(|entry| has_text(entry, "company") && has_text(entry, "role"))
            .map(|entry| {
                let company = escape_html(json_text(entry.get("company")));
                let role = escape_html(json_text(entry.get("role")));
                let location = escape_html(json_text(entry.get("location")));
                let context = escape_html(json_text(entry.get("context")));
                let period = escape_html(if has_text(entry, "dates") {
                    json_text(entry.get("dates"))
                } else {
                    json_text(entry.get("period"))
                });
                let bullets = entry
                    .get("bullets")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(|value| format!("<li>{}</li>", escape_html(value)))
                    .collect::<Vec<_>>()
                    .join("\n    ");
                if let Some(partial) = partial {
                    fill_entry(
                        partial,
                        &[
                            ("COMPANY", company),
                            ("PERIOD", period),
                            ("ROLE", role),
                            ("LOCATION", location.clone()),
                            ("CONTEXT", context.clone()),
                            ("BULLETS", bullets),
                        ],
                        &[
                            ("LOCATION_BLOCK", present_value(location)),
                            ("CONTEXT_BLOCK", present_value(context)),
                        ],
                    )
                } else {
                    Ok(format!(
                        "<div class=\"job\">\n    <div class=\"job-header\"><span class=\"job-company\">{company}</span><span class=\"job-period\">{period}</span></div>\n    <div class=\"job-role\">{role}</div>{context_block}{location_block}\n    <ul>\n{bullets}\n    </ul>\n  </div>",
                        context_block = if context.is_empty() { String::new() } else { format!("\n    <div class=\"job-context\">{context}</div>") },
                        location_block = if location.is_empty() { String::new() } else { format!("\n    <div class=\"job-location\">{location}</div>") },
                    ))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|items| items.join("\n  ")),
        "projects" => values
            .iter()
            .filter(|entry| has_text(entry, "name"))
            .map(|entry| {
                let name = escape_html(json_text(entry.get("name")));
                let badge = escape_html(json_text(entry.get("badge")));
                let tech = escape_html(json_text(entry.get("tech")));
                let description = if has_text(entry, "description") {
                    json_text(entry.get("description"))
                } else {
                    entry
                        .get("bullets")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                let description = escape_html(&description);
                if let Some(partial) = partial {
                    fill_entry(
                        partial,
                        &[
                            ("NAME", name),
                            ("BADGE", badge.clone()),
                            ("DESC", description.clone()),
                            ("TECH", tech.clone()),
                        ],
                        &[
                            ("BADGE_BLOCK", present_value(badge)),
                            ("DESC_BLOCK", present_value(description)),
                            ("TECH_BLOCK", present_value(tech)),
                        ],
                    )
                } else {
                    Ok(format!(
                        "<div class=\"project\"><div class=\"project-title\">{name}{badge_block}</div>{description_block}{tech_block}</div>",
                        badge_block = if badge.is_empty() { String::new() } else { format!("<span class=\"project-badge\">{badge}</span>") },
                        description_block = if description.is_empty() { String::new() } else { format!("<div class=\"project-desc\">{description}</div>") },
                        tech_block = if tech.is_empty() { String::new() } else { format!("<div class=\"project-tech\">{tech}</div>") },
                    ))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|items| items.join("\n  ")),
        "education" => values
            .iter()
            .filter(|entry| has_text(entry, "title"))
            .map(|entry| {
                let title = escape_html(json_text(entry.get("title")));
                let org = escape_html(json_text(entry.get("org")));
                let location = escape_html(json_text(entry.get("location")));
                let year = escape_html(json_text(entry.get("year")));
                let description = escape_html(json_text(entry.get("description")));
                if let Some(partial) = partial {
                    fill_entry(
                        partial,
                        &[
                            ("TITLE", title),
                            ("ORG", org.clone()),
                            ("LOCATION", location.clone()),
                            ("YEAR", year),
                            ("DESC", description.clone()),
                        ],
                        &[
                            ("ORG_BLOCK", present_value(org)),
                            ("LOCATION_BLOCK", present_value(location)),
                            ("DESC_BLOCK", present_value(description)),
                        ],
                    )
                } else {
                    Ok(format!(
                        "<div class=\"edu-item\"><div class=\"edu-header\"><div class=\"edu-title\">{title}{org}</div><div class=\"edu-year\">{year}</div></div>{location_block}{description_block}</div>",
                        org = if org.is_empty() { String::new() } else { format!(" <span class=\"edu-org\">{org}</span>") },
                        location_block = if location.is_empty() { String::new() } else { format!("<div class=\"edu-location\">{location}</div>") },
                        description_block = if description.is_empty() { String::new() } else { format!("<div class=\"edu-desc\">{description}</div>") },
                    ))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|items| items.join("\n  ")),
        "certifications" | "awards" => values
            .iter()
            .filter(|entry| has_text(entry, "title"))
            .map(|entry| {
                let title = escape_html(json_text(entry.get("title")));
                let org = escape_html(json_text(entry.get("org")));
                let year = escape_html(json_text(entry.get("year")));
                let (container, org_class, year_class, title_class) = if section == "awards" {
                    ("award-item", "award-org", "award-year", "award-title")
                } else {
                    ("cert-item", "cert-org", "cert-year", "cert-title")
                };
                if let Some(partial) = partial {
                    fill_entry(
                        partial,
                        &[("TITLE", title), ("ORG", org.clone()), ("YEAR", year.clone())],
                        &[
                            ("ORG_BLOCK", present_value(org)),
                            ("YEAR_BLOCK", present_value(year)),
                        ],
                    )
                } else {
                    Ok(format!(
                        "<div class=\"{container}\"><span class=\"{title_class}\">{title}</span><span class=\"{org_class}\">{org}</span><span class=\"{year_class}\">{year}</span></div>"
                    ))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|items| items.join("\n    ")),
        "skills" => values
            .iter()
            .filter(|entry| has_text(entry, "category") || has_text(entry, "items"))
            .map(|entry| {
                let category = escape_html(json_text(entry.get("category")));
                let items = match entry.get("items") {
                    Some(Value::Array(items)) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                    other => other.and_then(Value::as_str).unwrap_or_default().to_owned(),
                };
                let items = escape_html(&items);
                if let Some(partial) = partial {
                    fill_entry(
                        partial,
                        &[
                            ("CATEGORY", category.clone()),
                            ("ITEMS_TEXT", items),
                        ],
                        &[("CATEGORY_BLOCK", present_value(category))],
                    )
                } else {
                    Ok(format!(
                        "<div class=\"skill-item\">{category_block}{items}</div>",
                        category_block = if category.is_empty() { String::new() } else { format!("<span class=\"skill-category\">{category}:</span> ") },
                    ))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|items| format!("<div class=\"skills-grid\">\n{}\n</div>", items.join("\n"))),
        "interests" => Ok(values
            .iter()
            .filter_map(Value::as_str)
            .enumerate()
            .map(|(index, item)| {
                let item = if index == 0 {
                    item.to_owned()
                } else {
                    lowercase_first(item)
                };
                escape_html(&item)
            })
            .collect::<Vec<_>>()
            .join(", ")),
        _ => Err(format!("unknown CV sample section: {section}")),
    }
}

fn load_partials(template_path: &Path) -> Result<HashMap<String, Partial>, String> {
    let declared = declared_sections(template_path)?;
    let directory = template_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sections");
    let mut partials = HashMap::new();
    for section in PARTIAL_SECTIONS {
        let path = directory.join(format!("{section}.html"));
        let source = match fs::read(&path) {
            Ok(bytes) => crate::storage::decode_utf8_lossy(&bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                if declared.contains(section) {
                    return Err(format!("{}: {error}", path.display()));
                }
                continue;
            }
        };
        match parse_partial(&source) {
            Ok(partial) if !declared.contains(section) || !partial.entry.trim().is_empty() => {
                partials.insert(section.to_owned(), partial);
            }
            Ok(_) => {
                return Err(format!(
                    "sections/{section}.html is declared but its ENTRY zone is empty"
                ));
            }
            Err(message) if declared.contains(section) => {
                return Err(format!(
                    "sections/{section}.html is declared but malformed: {message}"
                ));
            }
            Err(_) => {}
        }
    }
    Ok(partials)
}

fn declared_sections(template_path: &Path) -> Result<HashSet<String>, String> {
    let source = read_template(template_path)?;
    let Some(meta) = MANIFEST
        .captures(&source)
        .and_then(|captures| captures.get(1))
    else {
        return Ok(HashSet::new());
    };
    let mut raw = None;
    for line in meta.as_str().split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(captures) = MANIFEST_LINE.captures(line)
            && captures
                .get(1)
                .is_some_and(|key| key.as_str().eq_ignore_ascii_case("sections"))
        {
            raw = captures
                .get(2)
                .map(|value| value.as_str().trim().to_owned());
        }
    }
    let Some(raw) = raw else {
        return Ok(HashSet::new());
    };
    if raw.eq_ignore_ascii_case("all") {
        return Ok(PARTIAL_SECTIONS
            .iter()
            .map(|name| (*name).to_owned())
            .collect());
    }
    Ok(raw
        .split(|character: char| character.is_whitespace() || character == ',')
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase)
        .collect())
}

fn parse_partial(source: &str) -> Result<Partial, String> {
    let Some(zone) = ENTRY_ZONE
        .captures(source)
        .and_then(|captures| captures.get(1))
    else {
        return Err("Malformed partial: missing <!--ENTRY-->...<!--/ENTRY--> tags".to_owned());
    };
    let mut entry = zone.as_str().to_owned();
    let mut definitions = Vec::new();
    let mut offset = 0;
    while let Some(open) = BLOCK_START.find_at(zone.as_str(), offset) {
        let name = BLOCK_START
            .captures(&zone.as_str()[open.start()..open.end()])
            .and_then(|captures| captures.get(1))
            .map(|capture| capture.as_str().to_owned())
            .expect("block start has a captured name");
        let close = format!("<!--/{name}-->");
        let content_start = open.end();
        let Some(close_relative) = zone.as_str()[content_start..].find(&close) else {
            offset = open.end();
            continue;
        };
        let close_start = content_start + close_relative;
        let end = close_start + close.len();
        if name != "ENTRY" {
            definitions.push((
                name,
                zone.as_str()[open.start()..end].to_owned(),
                zone.as_str()[content_start..close_start].to_owned(),
            ));
        }
        offset = end;
    }
    let mut raw_blocks = HashMap::new();
    for (name, definition, content) in definitions {
        entry = entry.replace(&definition, "");
        raw_blocks.insert(name, content);
    }
    let mut blocks = HashMap::<String, PartialBlock>::new();
    for (name, content) in &raw_blocks {
        if !name.ends_with("_EMPTY") {
            blocks.entry(name.clone()).or_default().present = content.clone();
        }
    }
    for (name, content) in &raw_blocks {
        if !name.ends_with("_EMPTY") {
            continue;
        }
        let stem = name.trim_end_matches("_EMPTY");
        let base = if raw_blocks.contains_key(&format!("{stem}_BLOCK")) {
            format!("{stem}_BLOCK")
        } else {
            stem.to_owned()
        };
        blocks.entry(base).or_default().absent = content.clone();
    }
    Ok(Partial {
        entry: entry.trim().to_owned(),
        blocks,
    })
}

fn fill_entry(
    partial: &Partial,
    fields: &[(&str, String)],
    block_values: &[(&str, Option<String>)],
) -> Result<String, String> {
    let mut entry = partial.entry.clone();
    for (block_name, value) in block_values {
        let Some(block) = partial.blocks.get(*block_name) else {
            continue;
        };
        let markup = if let Some(value) = value {
            let scalar = block_name.strip_suffix("_BLOCK").unwrap_or(block_name);
            fill_template(
                &block.present,
                &[
                    ((*block_name).to_owned(), value.clone()),
                    (scalar.to_owned(), value.clone()),
                ]
                .into_iter()
                .collect(),
            )?
        } else {
            block.absent.clone()
        };
        entry = entry.replace(&format!("{{{{{block_name}}}}}"), &markup);
    }
    fill_template(
        &entry,
        &fields
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    )
}

fn present_value(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn fill_template(source: &str, fields: &HashMap<String, String>) -> Result<String, String> {
    let mut unresolved = Vec::new();
    let result = TOKEN
        .replace_all(source, |captures: &Captures<'_>| {
            let token = &captures[1];
            if let Some(value) = fields.get(token) {
                value.clone()
            } else {
                unresolved.push(captures[0].to_owned());
                captures[0].to_owned()
            }
        })
        .into_owned();
    if unresolved.is_empty() {
        Ok(result)
    } else {
        unresolved.sort();
        unresolved.dedup();
        Err(format!(
            "Unresolved placeholders: {}",
            unresolved.join(", ")
        ))
    }
}

fn build_cv_contact_row(phone: &str, email: &str, location: &str) -> String {
    let mut items = Vec::new();
    if !phone.is_empty() {
        let tel = phone
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect::<String>();
        items.push(format!(
            "<a href=\"tel:{}\">{}</a>",
            escape_html(&tel),
            escape_html(phone)
        ));
    }
    if !email.is_empty() {
        let escaped = escape_html(email);
        items.push(format!("<a href=\"mailto:{escaped}\">{escaped}</a>"));
    }
    if !location.is_empty() {
        items.push(format!("<span>{}</span>", escape_html(location)));
    }
    format!(
        "<div class=\"contact-row\">\n      {}\n    </div>",
        items.join("\n      ")
    )
}

fn cover_achievements(letter: &Value) -> String {
    let items = letter
        .get("achievements")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|achievement| {
            let lead = json_text(achievement.get("lead"));
            let lead = lead.trim_end_matches(',');
            let impact = json_text(achievement.get("impact"));
            format!(
                "    <li><b>{},</b> {}</li>",
                escape_html(lead),
                escape_html(&impact)
            )
        })
        .collect::<Vec<_>>();
    if items.is_empty() {
        String::new()
    } else {
        format!("<ul class=\"achievements\">\n{}\n  </ul>", items.join("\n"))
    }
}

fn read_template(path: &Path) -> Result<String, String> {
    fs::read(path)
        .map(|bytes| crate::storage::decode_utf8_lossy(&bytes))
        .map_err(|error| error.to_string())
}

fn json_text(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn has_text(value: &Value, key: &str) -> bool {
    !json_text(value.get(key)).trim().is_empty()
}

fn lowercase_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn escape_html(value: impl AsRef<str>) -> String {
    value
        .as_ref()
        .chars()
        .map(|character| match character {
            '&' => "&amp;".to_owned(),
            '<' => "&lt;".to_owned(),
            '>' => "&gt;".to_owned(),
            '"' => "&quot;".to_owned(),
            '\'' => "&#39;".to_owned(),
            '{' => "&#123;".to_owned(),
            '}' => "&#125;".to_owned(),
            other => other.to_string(),
        })
        .collect()
}

fn inject_preview_csp(html: &str) -> String {
    let meta = format!("<meta http-equiv=\"Content-Security-Policy\" content=\"{PREVIEW_CSP}\">");
    for captures in COMMENT_OR_HEAD.find_iter(html) {
        if captures.as_str().starts_with("<!--") {
            continue;
        }
        let mut output = String::with_capacity(html.len() + meta.len());
        output.push_str(&html[..captures.end()]);
        output.push_str(&meta);
        output.push_str(&html[captures.end()..]);
        return output;
    }
    format!("{meta}{html}")
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_276_inserts_csp_after_the_real_head_and_skips_comments() {
        let source = "<!-- <head> -->\n<html><head><title>x</title></head></html>";
        let rendered = inject_preview_csp(source);
        assert!(rendered.contains("<head><meta http-equiv=\"Content-Security-Policy\""));
        assert!(rendered.starts_with("<!-- <head> -->"));
    }

    #[test]
    fn ac_276_fills_partial_blocks_and_escapes_sample_text() {
        let partial = parse_partial("<!--ENTRY--><span>{{CONTEXT_BLOCK}}</span><!--CONTEXT_BLOCK--><b>{{CONTEXT}}</b><!--/CONTEXT_BLOCK--><!--CONTEXT_BLOCK_EMPTY--><!--/CONTEXT_BLOCK_EMPTY--><!--/ENTRY-->").unwrap();
        let rendered = fill_entry(
            &partial,
            &[],
            &[("CONTEXT_BLOCK", present_value(escape_html("R&D")))],
        )
        .unwrap();
        assert_eq!(rendered, "<span><b>R&amp;D</b></span>");
    }
}
