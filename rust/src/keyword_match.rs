//! Native implementation of the read-only keyword coverage endpoint.
//!
//! The keyword vocabulary is a build-time snapshot of the legacy
//! `skill-extract.mjs` data. Production requests do not start a JavaScript
//! process or load JavaScript modules.

use std::{
    collections::{HashMap, HashSet},
    fs,
    future::Future,
    path::Path,
    pin::Pin,
    sync::LazyLock,
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;
use url::form_urlencoded;

use crate::{AppState, answers, cv_pdf, storage};

const VOCABULARY_JSON: &str = include_str!("keyword_skill_vocabulary.json");
const MAX_POST_BODY_BYTES: usize = 1024 * 1024;
const MIN_JD_TEXT_UTF16_UNITS: usize = 200;

#[derive(Deserialize)]
struct Vocabulary {
    tokens: Vec<String>,
    display: HashMap<String, String>,
    canonical: HashMap<String, String>,
    synonyms: Vec<Vec<String>>,
}

static VOCABULARY: LazyLock<Vocabulary> = LazyLock::new(|| {
    serde_json::from_str(VOCABULARY_JSON).expect("keyword vocabulary snapshot is valid JSON")
});

static SKILL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    let alternation = VOCABULARY.tokens.join("|");
    Regex::new(&format!("(?i)(?:{alternation})"))
        .expect("keyword vocabulary snapshot contains valid Rust regex patterns")
});

static NEXT_REPORT_SECTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^##\s+(?:Machine Summary|Keywords extracted|[A-Z]\)|Block\s[A-Z]\b|Risk Summary|Cover Letter Draft|Post-evaluation|Liveness gate|Blacklist gate|Bounded Research Budget|Step 0\b)",
    )
    .expect("valid report section expression")
});

static SHORT_BOT_CHALLENGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:just a moment|performing security verification|checking your browser before|verify you are (?:a |not a )?human|enable javascript and cookies to continue|attention required.*cloudflare|\bray id\b|\bcf-ray\b|please complete the security check)",
    )
    .expect("valid short bot-challenge expression")
});

static SHORT_APPOINTMENT_DEADLINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\byou (?:can't|cannot) apply for this appointment\W+the application deadline has passed\b",
    )
    .expect("valid public-appointment deadline expression")
});

static SHORT_CLOSED_POSTING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bjob (?:is )?no longer available\b|\bthis (?:job|role|position)(?: listing)? (?:is )?no longer available\b|\bno longer accepting applications?\b|\bjob expired\b|\bclosed on (?:[0-9]{1,2} (?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)\w*(?: [0-9]{4})?|(?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)\w* [0-9]{1,2}(?:,? [0-9]{4})?)\b|\bthis (?:job|role|position)(?: listing)? (?:is )?(?:now )?closed\b|\bcan't view this job because it's not available\b|\bthe page you are looking for doesn.t exist\b|\bthis job has expired\b|\bjob posting has expired\b|\bjob (?:listing )?not found\b|\bapplications? (?:have |are |is )?closed\b|\bthe appointment has been closed for applications\b|\b(?:job|jobs|position|role|posting|opening|vacancy|requisition|req|listing)\b[^.!?\n]{0,60}?\bhas been filled\b|\bsorry,? this job was removed\b|\bthe job you (?:are )?looking for (?:may |might |could )?(?:have |has )?closed\b|\boffre n'est plus (?:disponible|en ligne|active)\b|\boffre (?:expiree|cloturee|desactivee|terminee)\b|\b(cette )?offre n'est plus (?:disponible|en ligne|active)\b|\b(offre|poste|annonce) (?:deja )?pourvu(e)?\b|\bce poste n'est plus (?:disponible|a pourvoir|ouvert)\b|\brecrutement (?:termine|cloture)\b|\bcandidatures (?:closes|cloturees)\b|\bdiese stelle (?:ist )?(?:nicht mehr|bereits) besetzt\b|\bdeze vacature is niet meer gepubliceerd\b|\boferta cerrada el [0-9]{1,2}/[0-9]{1,2}/[0-9]{4}\b|\bog[łl]oszenie wygas[łl]o\b|\bpracodawca zakonczy[łl] zbieranie zg[łl]oszen\b|\boferta (?:jest )?(?:nieaktualna|archiwalna)\b|\bkandydaci nie sa juz akceptowani\b|\bs(?:o|ø)knadsfristen (?:er utl(?:o|ø)pt|har gatt ut)\b|\b(?:stillingen|annonsen) er (?:ikke lenger (?:ledig|aktiv|tilgjengelig)|besatt|utl(?:o|ø)pt)\b|\bo anuncio que procura expirou\b)",
    )
    .expect("valid short closed-posting expression")
});
static SHORT_NO_LONGER_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\bthis (?:position|role|job) (?:is )?no longer open\b|\bjob\b[^.!?\n]{0,120}?\b(?:is|was) no longer open\b)",
    )
    .expect("valid no-longer-open expression")
});
static SHORT_NO_LONGER_STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bthis (?:position|role|job) (?:is )?no longer (?:active|being (?:accepted|considered|advertised)|exists?|posted|listed|advertised|vacant|hiring|offered)\b",
    )
    .expect("valid no-longer-status expression")
});
static SHORT_NO_LONGER_APPLICATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bthis (?:position|role|job) (?:is )?no longer (?:accepting (?:new )?(?:(?:job )?applications?|applicants?|candidates?)|taking (?:new )?(?:applications?|applicants?|candidates?|submissions?))\b",
    )
    .expect("valid no-longer-applications expression")
});
static SHORT_JOB_SEARCH_CLOSED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bthe job (?:you're (?:looking|searching)|you are searching) for (?:may |might |could )?(?:have |has )?closed\b",
    )
    .expect("valid job-search closure expression")
});
static SHORT_SOFT_EXPIRED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bjob expired\b").expect("valid soft-expiry expression"));
static CAREERVIET_DEADLINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bhet han nop\s+([0-9]{1,2})/([0-9]{1,2})/([0-9]{4})\b")
        .expect("valid CareerViet deadline expression")
});
static JOB_DESCRIPTION_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^##\s+Job Description\b[^\r\n]*\r?\n")
        .expect("valid job description heading expression")
});
static ARCHIVE_POINTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^See (jds/[A-Za-z0-9][\w.-]*) for the full archive\b")
        .expect("valid archive pointer expression")
});
static INLINE_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[\s*([^\[\]]*?)\s*\]\s?\[[^\[\]]*\]").expect("valid reference link expression")
});
static HTML_COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("valid comment expression"));
static HTML_SCRIPT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>").expect("valid script expression")
});
static HTML_STYLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<style\b[^>]*>.*?</style\s*>").expect("valid style expression")
});
static HTML_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<([^>]*)(>?)").expect("valid HTML tag expression"));
static PANDOC_SPAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[([^\]\n]*)\]\{[^}\n]*\}").expect("valid Pandoc span expression")
});
static INLINE_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`+([^`]+)`+").expect("valid inline code expression"));
static FINE_TUNING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)fine[- ]?tuning").expect("valid fine-tuning expression"));
static FINE_TUNING_ENTRY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[-*+]\s+)?[*_]*fine[- ]?tuning[*_.]*$")
        .expect("valid fine-tuning entry expression")
});
static MODEL_FINE_TUNING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:models?\s+fine[- ]?tuning|fine[- ]?tuning\s+(?:of\s+)?models?)")
        .expect("valid model fine-tuning expression")
});
static EXPAND_TERM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[-*+]|\d{1,9}[.)])\s+").expect("valid list marker expression")
});
static CJK_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\d{1,9}|[〇一二三四五六七八九十百千万]+)\s*、\s*")
        .expect("valid CJK list marker expression")
});
static LINE_HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ {0,3}(#{1,6})\s+(.+?)\s*$").expect("valid heading expression"));
static HTML_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<(br|p|li|div|ul|ol|section|article|header|footer|table|tr|td|th|dl|dt|dd|hr)\b[^>]*>")
        .expect("valid HTML block tag expression")
});
static LIST_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[-*+]\s+|\d+[.)]\s+)").expect("valid list marker expression")
});
static MARKDOWN_INLINE_IMAGE_OR_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\[([^\]\n]*)\]\((?:[^()\s]|\([^()\s]*\))*(?:\s+"[^"]*")?\)"#)
        .expect("valid inline link expression")
});

const SKILLS_HEADINGS: &[&str] = &[
    "skills",
    "skill",
    "technical skills",
    "core competencies",
    "competencies",
];

const MODEL_SKILLS: &[&str] = &[
    "PyTorch",
    "TensorFlow",
    "scikit-learn",
    "MLOps",
    "MLflow",
    "LangChain",
    "LlamaIndex",
    "Hugging Face",
    "RAG",
    "LLMs",
    "Prompt Engineering",
    "Computer Vision",
    "NLP",
];

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Coverage {
    total: usize,
    present_count: usize,
    coverage_pct: usize,
    present: Vec<String>,
    missing: Vec<String>,
    cv_terms_not_in_jd: Vec<String>,
    keyword_source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeywordMatchInput {
    url: Option<String>,
    jd_text: Option<String>,
    cv: Option<KeywordMatchCvInput>,
}

#[derive(Deserialize)]
struct KeywordMatchCvInput {
    format: String,
    text: String,
}

type UrlJdFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send + 'a>>;

trait UrlJdFetcher: Send + Sync {
    fn fetch<'a>(&'a self, url: &'a str) -> UrlJdFuture<'a>;
}

struct NativeUrlJdFetcher;

impl UrlJdFetcher for NativeUrlJdFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> UrlJdFuture<'a> {
        Box::pin(async move { crate::scan_feeds::fetch_known_job_description(url).await })
    }
}

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return unavailable("failed");
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let query = request.uri().query().unwrap_or_default();
    let report_selector = form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "report")
        .map(|(_, value)| value.trim().to_owned())
        .unwrap_or_default();
    let Some(report_number) = parse_javascript_integer(&report_selector) else {
        return unavailable("no-report");
    };
    let Some(report_path) =
        answers::find_report_file(&report_number.to_string(), data_root, code_root)
    else {
        return unavailable("no-report");
    };
    let report_bytes = match fs::read(&report_path) {
        Ok(bytes) => bytes,
        Err(_) => return unavailable("failed"),
    };
    let report_text = storage::decode_utf8_lossy(&report_bytes);

    let mut keywords = extract_report_keywords(&report_text);
    let keyword_source = if keywords.is_empty() {
        keywords = keywords_from_jd_text(&archived_jd_text(&report_text, data_root));
        if keywords.is_empty() {
            return unavailable("no-keywords");
        }
        "archived-jd"
    } else {
        "report"
    };

    let cv_path = cv_pdf::keyword_match_html(data_root, code_root, report_number)
        .unwrap_or_else(|| data_root.join("cv.md"));
    let cv_bytes = match fs::read(&cv_path) {
        Ok(bytes) => bytes,
        Err(_) => return unavailable("failed"),
    };
    let raw_cv = storage::decode_utf8_lossy(&cv_bytes);
    let is_html = matches!(
        cv_path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("html" | "htm")
    );
    let coverage = analyze_cv(&keywords, &raw_cv, is_html, keyword_source);
    Json(json!({
        "available": true,
        "reason": null,
        "result": coverage,
    }))
    .into_response()
}

pub async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    handle_post(state, request, &NativeUrlJdFetcher).await
}

async fn handle_post(
    state: AppState,
    request: Request<Body>,
    url_fetcher: &dyn UrlJdFetcher,
) -> Response {
    let body = match to_bytes(request.into_body(), MAX_POST_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => return unavailable_with_status("invalid-input", StatusCode::PAYLOAD_TOO_LARGE),
    };
    let input: KeywordMatchInput = match serde_json::from_slice(&body) {
        Ok(input) => input,
        Err(_) => return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST),
    };
    if input.url.is_some() == input.jd_text.is_some() {
        return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST);
    }
    let cv_is_html = match input.cv.as_ref() {
        Some(cv)
            if cv.format.eq_ignore_ascii_case("html") || cv.format.eq_ignore_ascii_case("htm") =>
        {
            true
        }
        Some(cv) if cv.format.eq_ignore_ascii_case("markdown") => false,
        Some(_) => return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST),
        None => false,
    };

    let (keywords, keyword_source, source_url) = if let Some(raw_url) = input.url {
        let url = raw_url.trim();
        if url.is_empty() || url.len() > 2_048 || crate::jd_fetch::resolve_jd_request(url).is_none()
        {
            return unavailable("fetch-miss");
        }
        let text = match url_fetcher.fetch(url).await {
            Ok(Some(text)) => text,
            Ok(None) => return unavailable("fetch-miss"),
            Err(_) => return unavailable("fetch-miss"),
        };
        if utf16_length(&text) < MIN_JD_TEXT_UTF16_UNITS {
            return unavailable(if is_short_closed_posting(&text) {
                "unavailable"
            } else {
                "insufficient"
            });
        }
        (keywords_from_jd_text(&text), "url", Some(url.to_owned()))
    } else if let Some(text) = input.jd_text {
        if utf16_length(&text) < MIN_JD_TEXT_UTF16_UNITS {
            return unavailable(if is_short_closed_posting(&text) {
                "unavailable"
            } else {
                "insufficient"
            });
        }
        (keywords_from_jd_text(&text), "jd-text", None)
    } else {
        return unavailable_with_status("invalid-input", StatusCode::BAD_REQUEST);
    };
    if keywords.is_empty() {
        return unavailable("no-keywords");
    }

    let Some(data_root) = state.data_root.as_deref() else {
        return unavailable("failed");
    };
    let (raw_cv, is_html) = if let Some(cv) = input.cv {
        (cv.text, cv_is_html)
    } else {
        let bytes = match fs::read(data_root.join("cv.md")) {
            Ok(bytes) => bytes,
            Err(_) => return unavailable("failed"),
        };
        (storage::decode_utf8_lossy(&bytes), false)
    };
    let mut coverage = analyze_cv(&keywords, &raw_cv, is_html, keyword_source);
    coverage.source_url = source_url;
    Json(json!({
        "available": true,
        "reason": null,
        "result": coverage,
    }))
    .into_response()
}

fn unavailable_with_status(reason: &str, status: StatusCode) -> Response {
    let mut response = Json(json!({
        "available": false,
        "reason": reason,
        "result": Value::Null,
    }))
    .into_response();
    *response.status_mut() = status;
    response
}

fn utf16_length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn is_short_closed_posting(text: &str) -> bool {
    let punctuation_normalized = text
        .chars()
        .map(|character| match character {
            '‘' | '’' | 'ʼ' | '′' | '´' | '`' => '\'',
            '“' | '”' | '″' => '"',
            other => other,
        })
        .collect::<String>();
    let folded = punctuation_normalized
        .nfd()
        .filter(|character| !('\u{0300}'..='\u{036f}').contains(character))
        .flat_map(char::to_lowercase)
        .collect::<String>();
    let normalized_lines = collapse_short_text_whitespace(&folded);
    let normalized = normalized_lines.replace('\n', " ");
    if SHORT_BOT_CHALLENGE_RE.is_match(&normalized) {
        return false;
    }
    let hard_expiry = SHORT_CLOSED_POSTING_RE
        .find_iter(&normalized)
        .chain(SHORT_APPOINTMENT_DEADLINE_RE.find_iter(&normalized))
        .chain(SHORT_NO_LONGER_OPEN_RE.find_iter(&normalized))
        .chain(SHORT_NO_LONGER_STATUS_RE.find_iter(&normalized))
        .chain(SHORT_NO_LONGER_APPLICATION_RE.find_iter(&normalized))
        .chain(SHORT_JOB_SEARCH_CLOSED_RE.find_iter(&normalized))
        .any(|matched| {
            let tail = &normalized[matched.end()..];
            let phrase = matched.as_str();
            if opens_time_or_condition_clause(&normalized_lines, matched.end())
                || (is_deadline_phrase(phrase)
                    && normalized_lines[..matched.start()].ends_with("etter "))
                || (phrase.starts_with("closed on")
                    && ends_with_word(normalized[..matched.start()].trim_end(), "be"))
                || (phrase.ends_with("no longer open") && has_open_scope_qualifier(tail))
                || (phrase.ends_with("no longer offered") && has_offered_scope_qualifier(tail))
                || (phrase.starts_with("applications") && tail.trim_start().starts_with('?'))
            {
                return false;
            }
            if phrase.contains("closed") {
                let remainder = tail.trim_start();
                if remainder.starts_with('-') || has_open_scope_qualifier(tail) {
                    return false;
                }
            }
            if phrase.contains("no longer available") && has_availability_qualifier(tail) {
                return false;
            }
            if (phrase.contains("no longer accepting") || phrase.contains("no longer taking"))
                && has_application_channel_qualifier(tail)
            {
                return false;
            }
            if phrase.contains("has been filled") {
                let prefix_end = matched.end() - "has been filled".len();
                let prefix = normalized[..prefix_end].trim_end();
                if ends_with_word(prefix, "application")
                    || ends_with_word(prefix, "form")
                    || begins_with_word(tail.trim_start(), "out")
                {
                    return false;
                }
            }
            true
        });
    if hard_expiry {
        return true;
    }
    if careerviet_deadline_passed(&normalized, careerviet_today_at(chrono::Utc::now())) {
        return false;
    }
    SHORT_SOFT_EXPIRED_RE.is_match(&normalized)
}

fn collapse_short_text_whitespace(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut pending_whitespace: Option<bool> = None;
    for character in text.chars() {
        if character.is_whitespace() {
            let contains_line_break = character == '\n';
            pending_whitespace = Some(pending_whitespace.unwrap_or(false) || contains_line_break);
            continue;
        }
        if let Some(contains_line_break) = pending_whitespace.take() {
            normalized.push(if contains_line_break { '\n' } else { ' ' });
        }
        normalized.push(character);
    }
    if let Some(contains_line_break) = pending_whitespace {
        normalized.push(if contains_line_break { '\n' } else { ' ' });
    }
    normalized
}

fn careerviet_today_at(now: chrono::DateTime<chrono::Utc>) -> chrono::NaiveDate {
    now.with_timezone(&chrono_tz::Asia::Ho_Chi_Minh)
        .date_naive()
}

fn careerviet_deadline_passed(text: &str, today: chrono::NaiveDate) -> bool {
    let Some(captures) = CAREERVIET_DEADLINE_RE.captures(text) else {
        return false;
    };
    let Some(day) = captures
        .get(1)
        .and_then(|value| value.as_str().parse::<u32>().ok())
    else {
        return false;
    };
    let Some(month) = captures
        .get(2)
        .and_then(|value| value.as_str().parse::<u32>().ok())
    else {
        return false;
    };
    let Some(year) = captures
        .get(3)
        .and_then(|value| value.as_str().parse::<i32>().ok())
    else {
        return false;
    };
    chrono::NaiveDate::from_ymd_opt(year, month, day).is_some_and(|deadline| deadline < today)
}

fn opens_time_or_condition_clause(lines: &str, match_end: usize) -> bool {
    let prefix = &lines[..match_end];
    let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
    let line_prefix = &prefix[line_start..];
    let clause_start = line_prefix
        .rfind(|character| {
            matches!(
                character,
                '.' | ',' | ';' | ':' | '!' | '?' | '…' | '|' | '•' | '·'
            )
        })
        .map_or(0, |index| index + 1);
    let tokens = line_prefix[clause_start..]
        .split_whitespace()
        .collect::<Vec<_>>();
    for index in 0..tokens.len() {
        let remaining = &tokens[index..];
        let opener_length = if remaining.starts_with(&["as", "soon", "as"]) {
            3
        } else if remaining.starts_with(&["etter", "at"]) || remaining.starts_with(&["sa", "snart"])
        {
            2
        } else if [
            "until", "till", "once", "when", "whenever", "after", "before", "unless", "if",
            "whether", "nar", "inntil", "hvis", "dersom", "før",
        ]
        .contains(&remaining[0])
        {
            1
        } else {
            continue;
        };
        let trailing_words = tokens.len() - index - opener_length;
        if (1..=10).contains(&trailing_words) {
            return true;
        }
    }
    false
}

fn is_deadline_phrase(phrase: &str) -> bool {
    phrase.starts_with("søknadsfrist") || phrase.starts_with("soknadsfrist")
}

fn has_open_scope_qualifier(tail: &str) -> bool {
    let remainder = tail.trim_start();
    if !begins_with_word(remainder, "to") {
        return false;
    }
    let after_to = remainder["to".len()..].trim_start();
    let after_modifier = ["new ", "all ", "further "]
        .iter()
        .find_map(|modifier| after_to.strip_prefix(modifier))
        .unwrap_or(after_to);
    let mut words = after_modifier.split_whitespace();
    let Some(target) = words.next() else {
        return true;
    };
    let target = target.trim_matches(|character: char| !character.is_ascii_alphabetic());
    let broad_applicant_group = matches!(
        target,
        "applicant"
            | "applicants"
            | "application"
            | "applications"
            | "candidate"
            | "candidates"
            | "submission"
            | "submissions"
            | "everyone"
            | "anyone"
            | "public"
    );
    let group_qualifier = if target == "the" {
        if words.next().is_some_and(|word| {
            word.trim_matches(|character: char| !character.is_ascii_alphabetic()) == "public"
        }) {
            words.next()
        } else {
            return true;
        }
    } else if broad_applicant_group {
        words.next()
    } else {
        return true;
    };
    group_qualifier.is_some_and(|qualifier| {
        matches!(
            qualifier.trim_matches(|character: char| !character.is_ascii_alphabetic()),
            "outside"
                | "in"
                | "from"
                | "who"
                | "based"
                | "residing"
                | "living"
                | "located"
                | "within"
                | "except"
                | "other"
                | "without"
                | "that"
                | "with"
                | "currently"
                | "not"
        )
    })
}

fn has_availability_qualifier(tail: &str) -> bool {
    let remainder = tail.trim_start();
    if let Some(after_in) = remainder.strip_prefix("in ") {
        return !(after_in.starts_with("this ")
            || after_in.starts_with("the role")
            || after_in.starts_with("you ")
            || after_in.starts_with("your ")
            || after_in.starts_with("our ")
            || after_in.starts_with("a "));
    }
    if [
        "near",
        "remotely",
        "hybrid",
        "on-site",
        "on site",
        "onsite",
        "in-office",
        "in office",
        "inoffice",
        "in-person",
        "in person",
        "inperson",
    ]
    .iter()
    .any(|word| begins_with_word(remainder, word))
    {
        return true;
    }
    remainder
        .strip_prefix("at ")
        .is_some_and(|after_at| !after_at.starts_with("this time"))
}

fn begins_with_word(text: &str, word: &str) -> bool {
    text.strip_prefix(word).is_some_and(|tail| {
        tail.is_empty()
            || tail
                .chars()
                .next()
                .is_some_and(|character| !character.is_alphanumeric() && character != '_')
    })
}

fn ends_with_word(text: &str, word: &str) -> bool {
    text.strip_suffix(word)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(' '))
}

fn has_application_channel_qualifier(tail: &str) -> bool {
    let remainder = tail.trim_start();
    for channel in ["via ", "through ", "by ", "using ", "outside "] {
        if remainder
            .strip_prefix(channel)
            .is_some_and(|after_channel| {
                !["any ", "all ", "every ", "each "]
                    .iter()
                    .any(|prefix| after_channel.starts_with(prefix))
            })
        {
            return true;
        }
    }
    if let Some(after_from) = remainder.strip_prefix("from ") {
        let starts_with_scope = ["new ", "all ", "further "]
            .iter()
            .any(|prefix| after_from.starts_with(prefix));
        let applicants = if starts_with_scope {
            after_from
                .split_once(' ')
                .map_or(after_from, |(_, rest)| rest)
        } else {
            after_from
        };
        return !["candidate", "applicant", "anyone", "everyone", "the public"]
            .iter()
            .any(|prefix| applicants.starts_with(prefix));
    }
    false
}

fn has_offered_scope_qualifier(tail: &str) -> bool {
    let remainder = tail.trim_start();
    let horizontal_remainder = tail.trim_start_matches([' ', '\t']);
    if begins_with_word(horizontal_remainder, "in") {
        let after_in = &horizontal_remainder["in".len()..];
        if after_in.starts_with([' ', '\t']) {
            let after_location = after_in.trim_start_matches([' ', '\t']);
            let begins_with_location = after_location
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_lowercase());
            if begins_with_location
                && !begins_with_word(after_location, "the")
                && !begins_with_word(after_location, "this")
            {
                return true;
            }
        }
    }
    [
        "remotely", "on-site", "on site", "onsite", "hybrid", "full", "part", "at this", "in this",
    ]
    .iter()
    .any(|qualifier| begins_with_word(remainder, qualifier))
}

fn analyze_cv(
    keywords: &[String],
    raw_cv: &str,
    is_html: bool,
    keyword_source: &'static str,
) -> Coverage {
    let cv_text = if is_html {
        html_to_text(raw_cv)
    } else {
        collapse_markdown_links(raw_cv)
    };
    let review_text = if is_html {
        cv_html_sections(raw_cv)
    } else {
        HTML_COMMENT_RE
            .replace_all(&collapse_markdown_links(raw_cv), " ")
            .into_owned()
    };
    analyze_coverage(keywords, &cv_text, &review_text, is_html, keyword_source)
}

fn unavailable(reason: &str) -> Response {
    Json(json!({
        "available": false,
        "reason": reason,
        "result": Value::Null,
    }))
    .into_response()
}

/// JavaScript's parseInt behavior used by findReportFile(), limited to report
/// identifiers representable by the tracker's integer fields.
fn parse_javascript_integer(value: &str) -> Option<u64> {
    let text = value.trim_start();
    let (negative, unsigned) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if negative {
        return None;
    }
    let (radix, digits) = if unsigned.starts_with("0x") || unsigned.starts_with("0X") {
        (16, &unsigned[2..])
    } else {
        (10, unsigned)
    };
    let digit_end = digits
        .bytes()
        .take_while(|byte| match radix {
            16 => byte.is_ascii_hexdigit(),
            _ => byte.is_ascii_digit(),
        })
        .count();
    if digit_end == 0 {
        return None;
    }
    u64::from_str_radix(&digits[..digit_end], radix).ok()
}

fn normalize_text(value: &str) -> String {
    value
        .to_lowercase()
        .nfc()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_heading(value: &str) -> String {
    normalize_text(value)
        .nfd()
        .filter(|character| !('\u{0300}'..='\u{036f}').contains(character))
        .collect()
}

fn is_report_keyword_heading(line: &str) -> bool {
    let Some(title) = line
        .strip_prefix("##")
        .filter(|rest| rest.chars().next().is_some_and(char::is_whitespace))
        .map(str::trim)
    else {
        return false;
    };
    let title = normalize_heading(title);
    KEYWORD_HEADINGS.iter().any(|heading| {
        let heading = normalize_heading(heading);
        title.starts_with(&heading)
            && !title[heading.len()..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric)
    })
}

const KEYWORD_HEADINGS: &[&str] = &[
    "Keywords extracted",
    "Extracted Keywords",
    "Udtrukne nøgleord",
    "Uttrukne nøkkelord",
    "Extrahierte Keywords",
    "Palabras clave extraídas",
    "Mots-cles extraits",
    "निकाले गए Keywords",
    "Kata kunci terekstraksi",
    "Parole chiave estratte",
    "추출한 키워드",
    "Geextraheerde trefwoorden",
    "Wyekstrahowane słowa kluczowe",
    "Keywords extraídas",
    "Извлечённые ключевые слова",
    "Çıkarılan Anahtar Kelimeler",
    "Витягнуті ключові слова",
    "ATS 关键词提取",
    "ATS 關鍵字擷取",
];

fn is_thematic_break(line: &str) -> bool {
    let indentation = line.len() - line.trim_start_matches(' ').len();
    if indentation > 3 || line.starts_with('\t') {
        return false;
    }
    let line = line.trim_start_matches(' ');
    let mut marker = None;
    let mut count = 0;
    for character in line.chars() {
        if character == ' ' || character == '\t' {
            continue;
        }
        if !matches!(character, '*' | '-' | '_') || marker.is_some_and(|seen| seen != character) {
            return false;
        }
        marker = Some(character);
        count += 1;
    }
    count >= 3
}

fn fence_marker(line: &str) -> Option<(char, usize, bool)> {
    let trimmed = line.trim_start();
    let indentation = line.len() - trimmed.len();
    let leading_spaces = line.bytes().take_while(|byte| *byte == b' ').count();
    let first = trimmed.chars().next()?;
    if !matches!(first, '`' | '~') {
        return None;
    }
    let run = trimmed
        .chars()
        .take_while(|character| *character == first)
        .count();
    (run >= 3).then_some((
        first,
        run,
        indentation != leading_spaces || leading_spaces > 3,
    ))
}

fn fence_closes(line: &str, marker: char, length: usize, indented: bool) -> bool {
    let trimmed = if indented {
        line.trim()
    } else {
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent > 3 || line.starts_with('\t') {
            return false;
        }
        &line[indent..]
    };
    let run = trimmed
        .chars()
        .take_while(|character| *character == marker)
        .count();
    run >= length && trimmed[run..].trim().is_empty()
}

fn strip_keyword_line(line: &str) -> String {
    let mut body = line.trim().to_owned();
    if is_thematic_break(&body) {
        return String::new();
    }
    if let Some(marker) = EXPAND_TERM_RE.find(&body) {
        body.replace_range(..marker.end(), "");
    }
    if let Some(marker) = CJK_MARKER_RE.find(&body) {
        body.replace_range(..marker.end(), "");
    }
    let mut pieces = Vec::new();
    let chars = body.char_indices().collect::<Vec<_>>();
    let mut start = 0;
    for (index, (byte, character)) in chars.iter().enumerate() {
        let separator = matches!(character, ',' | '、' | '，' | '،')
            || (*character == '·'
                && index > 0
                && index + 1 < chars.len()
                && chars[index - 1].1.is_whitespace()
                && chars[index + 1].1.is_whitespace());
        if separator {
            pieces.push(body[start..*byte].to_owned());
            start = byte + character.len_utf8();
            if *character == '·'
                && let Some(next) = body[start..].chars().next()
                && next.is_whitespace()
            {
                start += next.len_utf8();
            }
        }
    }
    pieces.push(body[start..].to_owned());
    pieces
        .into_iter()
        .filter_map(|piece| {
            let mut word = piece.trim().to_owned();
            loop {
                let before = word.clone();
                word = word
                    .trim_start_matches('`')
                    .trim_end_matches('`')
                    .trim_end_matches(['.', '。', '．', '।'])
                    .trim()
                    .to_owned();
                if word == before {
                    break;
                }
            }
            (!word.is_empty() && !(word.starts_with('(') && word.ends_with(')'))).then_some(word)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn extract_report_keywords(report: &str) -> Vec<String> {
    let lines = report.split('\n').collect::<Vec<_>>();
    let mut output = Vec::new();
    let mut in_block = false;
    let mut index = 0;
    while index < lines.len() {
        let raw = lines[index].strip_suffix('\r').unwrap_or(lines[index]);
        let line = raw.trim();
        if is_report_keyword_heading(line) {
            in_block = true;
            index += 1;
            continue;
        }
        if !in_block {
            index += 1;
            continue;
        }
        if line.starts_with("## ") {
            break;
        }
        if is_thematic_break(line) {
            index += 1;
            continue;
        }
        if let Some((marker, length, indented)) = fence_marker(raw) {
            if line.starts_with("```") && line.len() > 6 && line.ends_with("```") {
                let inner = line.trim_start_matches('`').trim_end_matches('`');
                output.extend(strip_keyword_line(inner).lines().map(str::to_owned));
                index += 1;
                continue;
            }
            let close = lines[index + 1..]
                .iter()
                .position(|candidate| fence_closes(candidate, marker, length, indented))
                .map(|relative| index + 1 + relative);
            if let Some(close) = close {
                for content in &lines[index + 1..close] {
                    output.extend(strip_keyword_line(content).lines().map(str::to_owned));
                }
                index = close + 1;
            } else {
                index += 1;
            }
            continue;
        }
        output.extend(strip_keyword_line(line).lines().map(str::to_owned));
        index += 1;
    }
    let mut seen = HashSet::new();
    output
        .into_iter()
        .filter(|keyword| seen.insert(normalize_text(keyword)))
        .collect()
}

fn archived_jd_text(report: &str, data_root: &Path) -> String {
    let Some(heading) = JOB_DESCRIPTION_HEADING_RE.find(report) else {
        return String::new();
    };
    let rest = &report[heading.end()..];
    let end = NEXT_REPORT_SECTION_RE
        .find(rest)
        .map_or(rest.len(), |section| section.start());
    let body = &rest[..end];
    let section = body.trim();
    if section.starts_with("See jds/") {
        let Some(pointer) = ARCHIVE_POINTER_RE
            .captures(section)
            .and_then(|captures| captures.get(1))
        else {
            return String::new();
        };
        return fs::read(data_root.join(pointer.as_str()))
            .map(|bytes| storage::decode_utf8_lossy(&bytes))
            .unwrap_or_default();
    }
    body.to_owned()
}

fn is_ascii_word(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

fn has_skill_boundaries(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    !before.is_some_and(is_ascii_word) && !after.is_some_and(is_ascii_word)
}

fn canonical_skill(token: &str) -> String {
    let key = token.to_lowercase();
    VOCABULARY
        .canonical
        .get(&key)
        .or_else(|| VOCABULARY.display.get(&key))
        .cloned()
        .unwrap_or_else(|| token.to_owned())
}

fn skill_mentions(text: &str) -> Vec<String> {
    SKILL_PATTERN
        .find_iter(text)
        .filter(|found| has_skill_boundaries(text, found.start(), found.end()))
        .map(|found| canonical_skill(found.as_str()))
        .collect()
}

fn next_word(text: &str) -> &str {
    text.trim_start_matches(char::is_whitespace)
        .split(|character: char| !character.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default()
}

fn is_sentence_or_list_opener(text: &str, start: usize) -> bool {
    let prefix = &text[..start];
    let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
    let before_on_line = prefix[line_start..].trim();
    if before_on_line.is_empty() || matches!(before_on_line, "-" | "*" | "+" | "•" | "·") {
        let previous_line = prefix[..line_start].trim_end();
        if !matches!(previous_line.split_whitespace().last(), Some("or" | "and")) {
            return true;
        }
    }

    for (index, character) in prefix.char_indices().rev() {
        if !matches!(character, '.' | '!' | '?') {
            continue;
        }
        if character == '.' {
            let before_dot = &prefix[..index];
            let tail = before_dot.chars().rev().take(2).collect::<Vec<_>>();
            if tail.len() == 2 && tail[1] == '.' && tail[0].is_ascii_alphanumeric() {
                continue;
            }
        }
        if prefix[index + character.len_utf8()..].trim().is_empty() {
            return true;
        }
        break;
    }
    false
}

fn capitalized_skill_mentions(text: &str, skill: &str, verb_words: &[&str]) -> bool {
    for (start, _) in text.match_indices(skill) {
        let end = start + skill.len();
        if skill == "Go" && text[end..].starts_with('-') {
            continue;
        }
        if !has_skill_boundaries(text, start, end) || !is_sentence_or_list_opener(text, start) {
            continue;
        }
        let after = &text[end..];
        let next = next_word(after);
        if verb_words.contains(&next) {
            continue;
        }
        return true;
    }
    false
}

fn mentions_fine_tuning(text: &str) -> bool {
    for line in text.lines() {
        let has_mention = FINE_TUNING_RE
            .find_iter(line)
            .any(|found| has_skill_boundaries(line, found.start(), found.end()));
        if !has_mention {
            continue;
        }
        if MODEL_FINE_TUNING_RE
            .find_iter(line)
            .any(|found| has_skill_boundaries(line, found.start(), found.end()))
        {
            return true;
        }
        let separators = line
            .char_indices()
            .filter(|(_, character)| {
                matches!(
                    character,
                    ',' | ';' | ':' | '|' | '/' | '(' | ')' | '[' | ']' | '"' | '•' | '·'
                )
            })
            .collect::<Vec<_>>();
        let mut start = 0;
        for (index, (byte, separator)) in separators.iter().enumerate() {
            let segment = line[start..*byte].trim();
            let next_is_colon = *separator == ':';
            if !next_is_colon && FINE_TUNING_ENTRY_RE.is_match(segment) {
                return true;
            }
            start = byte + separator.len_utf8();
            if index + 1 == separators.len() {
                let tail = line[start..].trim();
                if FINE_TUNING_ENTRY_RE.is_match(tail) {
                    return true;
                }
            }
        }
        if separators.is_empty() && FINE_TUNING_ENTRY_RE.is_match(line.trim()) {
            return true;
        }
        if skill_mentions(line)
            .iter()
            .any(|skill| MODEL_SKILLS.contains(&skill.as_str()))
        {
            return true;
        }
    }
    false
}

pub(crate) fn extract_skills_in_match_order(text: &str) -> Vec<String> {
    let mut found = HashSet::new();
    let mut ordered = Vec::new();
    let mut insert = |skill: String| {
        if found.insert(skill.clone()) {
            ordered.push(skill);
        }
    };

    for skill in skill_mentions(text) {
        insert(skill);
    }

    if capitalized_skill_mentions(
        text,
        "Go",
        &[
            "Above", "above", "Beyond", "beyond", "The", "the", "To", "to", "Live", "live",
        ],
    ) {
        insert("Go".to_owned());
    }
    for (start, _) in text.match_indices("SAFe") {
        let end = start + "SAFe".len();
        if has_skill_boundaries(text, start, end) {
            insert("SAFe".to_owned());
            break;
        }
    }
    if capitalized_skill_mentions(text, "Excel", &["at", "in"]) {
        insert("Excel".to_owned());
    }
    if mentions_fine_tuning(text) {
        insert("Fine-tuning".to_owned());
    }

    ordered
}

/// Extract skill names with the legacy `skill-extract.mjs` rules used by
/// upskill. The keyword-match route intentionally treats ambiguous names more
/// conservatively; the upskill report must retain the shared extractor's
/// case-sensitive Go/Excel semantics across both the CV and JD sides.
pub(crate) fn extract_upskill_skills_in_match_order(text: &str) -> Vec<String> {
    let mut found = HashSet::new();
    let mut ordered = Vec::new();
    let mut insert = |skill: String| {
        if found.insert(skill.clone()) {
            ordered.push(skill);
        }
    };

    for skill in skill_mentions(text) {
        insert(skill);
    }
    if legacy_case_sensitive_mentions(
        text,
        "Go",
        &[
            "Above", "above", "Beyond", "beyond", "The", "the", "To", "to", "Live", "live",
        ],
    ) {
        insert("Go".to_owned());
    }
    if text
        .match_indices("SAFe")
        .any(|(start, found)| has_skill_boundaries(text, start, start + found.len()))
    {
        insert("SAFe".to_owned());
    }
    if legacy_case_sensitive_mentions(text, "Excel", &["at", "in"]) {
        insert("Excel".to_owned());
    }
    if mentions_fine_tuning(text) {
        insert("Fine-tuning".to_owned());
    }

    ordered
}

fn legacy_case_sensitive_mentions(text: &str, skill: &str, verb_words: &[&str]) -> bool {
    for (start, found) in text.match_indices(skill) {
        let end = start + found.len();
        if (skill == "Go" && text[end..].starts_with('-'))
            || !has_skill_boundaries(text, start, end)
        {
            continue;
        }
        let next = next_word(&text[end..]);
        if is_sentence_or_list_opener(text, start) && verb_words.contains(&next) {
            continue;
        }
        return true;
    }
    false
}

fn extract_skills(text: &str) -> Vec<String> {
    let mut sorted = extract_skills_in_match_order(text);
    sorted.sort();
    sorted
}

fn keywords_from_jd_text(text: &str) -> Vec<String> {
    extract_skills(text)
}

fn variant_forms(term: &str) -> Vec<String> {
    let term = normalize_text(term);
    let mut forms = vec![term.clone()];
    let utf16_length = term.encode_utf16().count();
    if utf16_length > 3 && !term.ends_with('s') {
        forms.push(format!("{term}s"));
    } else if utf16_length > 3 && term.ends_with('s') {
        let mut chars = term.chars().collect::<Vec<_>>();
        chars.pop();
        forms.push(chars.into_iter().collect());
    }
    forms
}

static CANONICAL_GROUPS: LazyLock<HashMap<String, Vec<String>>> = LazyLock::new(|| {
    let ambiguous = ["go", "excel", "fine-tuning"]
        .into_iter()
        .collect::<HashSet<_>>();
    let mut groups = HashMap::<String, Vec<String>>::new();
    let mut aliases = VOCABULARY.canonical.iter().collect::<Vec<_>>();
    aliases.sort_by(|left, right| left.0.cmp(right.0));
    for (alias, canonical) in aliases {
        let key = normalize_text(canonical);
        if ambiguous.contains(key.as_str()) {
            continue;
        }
        let group = groups.entry(key.clone()).or_default();
        if key != "programmatic" && !group.contains(&key) {
            group.push(key.clone());
        }
        let alias = normalize_text(alias);
        if !group.contains(&alias) {
            group.push(alias);
        }
    }
    groups
});

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn expand_terms(keyword: &str) -> Vec<String> {
    let keyword = normalize_text(keyword);
    let forms = variant_forms(&keyword);
    let mut terms = forms.clone();
    for group in &VOCABULARY.synonyms {
        if !forms.iter().any(|form| group.contains(form)) {
            continue;
        }
        for member in group {
            if member == &keyword {
                continue;
            }
            for variant in variant_forms(member) {
                push_unique(&mut terms, variant);
            }
        }
    }

    let canonical = canonical_skill(&keyword);
    let canonical_key = normalize_text(&canonical);
    if canonical_key == "go" {
        push_unique(&mut terms, "golang".to_owned());
    } else if let Some(group) = CANONICAL_GROUPS.get(&canonical_key) {
        for member in group {
            if member == &keyword {
                continue;
            }
            for variant in variant_forms(member) {
                push_unique(&mut terms, variant);
            }
        }
    }
    terms
}

pub(crate) fn keyword_count(keyword: &str, text: &str) -> usize {
    let mut spans = Vec::new();
    let haystack = normalize_text(text);
    for term in expand_terms(keyword) {
        if term.is_empty() {
            continue;
        }
        for (start, found) in haystack.match_indices(&term) {
            let end = start + found.len();
            let before = haystack[..start].chars().next_back();
            let after = haystack[end..].chars().next();
            if !before.is_some_and(|character| character.is_ascii_alphanumeric())
                && !after.is_some_and(|character| character.is_ascii_alphanumeric())
            {
                spans.push((start, end));
            }
        }
    }
    spans.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.cmp(&left.1)));
    let mut count = 0;
    let mut end = 0;
    for (start, finish) in spans {
        if start >= end {
            count += 1;
            end = finish;
        }
    }
    count
}

fn analyze_coverage(
    keywords: &[String],
    cv_text: &str,
    review_text: &str,
    html: bool,
    keyword_source: &'static str,
) -> Coverage {
    let mut seen = HashSet::new();
    let cleaned = keywords
        .iter()
        .map(|keyword| keyword.trim().to_owned())
        .filter(|keyword| !keyword.is_empty())
        .filter(|keyword| seen.insert(normalize_text(keyword)))
        .collect::<Vec<_>>();
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for keyword in &cleaned {
        if keyword_count(keyword, cv_text) > 0 {
            present.push(keyword.clone());
        } else {
            missing.push(keyword.clone());
        }
    }
    let total = cleaned.len();
    let present_count = present.len();
    let coverage_pct = if total == 0 {
        0
    } else {
        ((present_count as f64 * 100.0 / total as f64).round()) as usize
    };
    let cv_terms_not_in_jd = cv_terms_not_in_jd(&cleaned, review_text, html);
    Coverage {
        total,
        present_count,
        coverage_pct,
        present,
        missing,
        cv_terms_not_in_jd,
        keyword_source,
        source_url: None,
    }
}

fn cv_terms_not_in_jd(keywords: &[String], text: &str, html: bool) -> Vec<String> {
    let normalized = if html {
        text.to_owned()
    } else {
        HTML_COMMENT_RE.replace_all(text, " ").into_owned()
    };
    let mut terms = Vec::<String>::new();
    let mut seen = HashSet::new();
    let mut skills_level: Option<usize> = None;
    let mut fence: Option<(char, usize)> = None;
    for raw in normalized.lines() {
        let line = normalize_pandoc_line(raw).trim().to_owned();
        if let Some((marker, length, _)) = fence_marker(&line) {
            if let Some((open_marker, open_length)) = fence {
                if marker == open_marker
                    && length >= open_length
                    && fence_closes(&line, open_marker, open_length, false)
                {
                    fence = None;
                }
            } else {
                fence = Some((marker, length));
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        if let Some((level, heading)) = markdown_heading(&line) {
            let heading = heading_text(&heading);
            if SKILLS_HEADINGS
                .iter()
                .any(|candidate| heading.eq_ignore_ascii_case(candidate))
            {
                skills_level = Some(skills_level.map_or(level, |current| current.min(level)));
            } else if skills_level.is_some_and(|current| level <= current) {
                skills_level = None;
            }
            continue;
        }
        if skills_level.is_none() || is_thematic_break(&line) {
            continue;
        }
        let visible = LIST_MARKER_RE.replace(&line, "");
        let visible = visible.replace("**", "").replace("__", "");
        let visible = INLINE_CODE_RE.replace_all(&visible, "$1");
        let visible = strip_italic_spans(&visible);
        let visible = plain_markdown_text(&visible);
        let items = visible
            .find(':')
            .map(|index| visible[index + 1..].trim().to_owned())
            .unwrap_or(visible);
        for term in split_cv_skill_terms(&items) {
            let term = term.trim();
            let key = normalize_text(term);
            if !key.is_empty() && seen.insert(key) {
                terms.push(term.to_owned());
            }
        }
    }
    terms
        .into_iter()
        .filter(|term| {
            !keywords
                .iter()
                .any(|keyword| keyword_count(term, keyword) > 0)
        })
        .collect()
}

fn split_cv_skill_terms(text: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (index, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' | ';' | '|' if depth == 0 => {
                items.push(text[start..index].to_owned());
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    items.push(text[start..].to_owned());
    items
}

fn normalize_pandoc_line(line: &str) -> String {
    let mut normalized = line.strip_suffix('\r').unwrap_or(line).to_owned();
    normalized = PANDOC_SPAN_RE.replace_all(&normalized, "$1").into_owned();
    if normalized.ends_with('\\') && !normalized.ends_with("\\\\") {
        normalized.pop();
    }
    if !is_thematic_break(&normalized) && !normalized.trim_start().starts_with('|') {
        normalized = normalized.replace("---", "—").replace("--", "–");
    }
    normalized
}

fn markdown_heading(line: &str) -> Option<(usize, String)> {
    let captures = LINE_HEADING_RE.captures(line)?;
    let level = captures.get(1)?.as_str().len();
    Some((level, captures.get(2)?.as_str().to_owned()))
}

fn heading_text(heading: &str) -> String {
    let heading = Regex::new(r"\s*\{[^}]*\}\s*$")
        .expect("valid Pandoc heading attributes expression")
        .replace(heading, "");
    let heading = Regex::new(r"\s+#+\s*$")
        .expect("valid closing heading marker expression")
        .replace(&heading, "");
    let heading = heading.replace("**", "").replace("__", "");
    plain_markdown_text(&strip_italic_spans(heading.trim()))
}

fn strip_italic_spans(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let character = text[index..].chars().next().unwrap();
        if matches!(character, '*' | '_')
            && (index == 0
                || !text[..index]
                    .chars()
                    .next_back()
                    .is_some_and(|previous| is_ascii_word(previous) || previous == '\\'))
        {
            let content_start = index + character.len_utf8();
            if text[content_start..]
                .chars()
                .next()
                .is_some_and(|next| !next.is_whitespace())
            {
                let mut cursor = content_start;
                let mut replacement = None;
                while cursor < text.len() {
                    let current = text[cursor..].chars().next().unwrap();
                    if current == character
                        && !is_escaped(text, cursor)
                        && !text[..cursor]
                            .chars()
                            .next_back()
                            .is_some_and(char::is_whitespace)
                    {
                        let end = cursor + current.len_utf8();
                        if !text[end..].chars().next().is_some_and(is_ascii_word) {
                            replacement = Some((cursor, end));
                            break;
                        }
                    }
                    cursor += current.len_utf8();
                }
                if let Some((closing, end)) = replacement {
                    output.push_str(&text[content_start..closing]);
                    index = end;
                    continue;
                }
            }
        }
        output.push(character);
        index += character.len_utf8();
    }
    output
}

fn is_escaped(text: &str, index: usize) -> bool {
    let backslashes = text[..index]
        .chars()
        .rev()
        .take_while(|character| *character == '\\')
        .count();
    backslashes % 2 == 1
}

fn plain_markdown_text(text: &str) -> String {
    let text = PANDOC_SPAN_RE.replace_all(text, "$1");
    let mut output = String::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\\' && chars.peek().is_some_and(|next| next.is_ascii_punctuation()) {
            output.push(chars.next().unwrap());
        } else {
            output.push(character);
        }
    }
    output.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn collapse_markdown_links(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if text.as_bytes()[index] == b'['
            && let Some(close) = text[index + 1..].find(']')
        {
            let close = index + 1 + close;
            let label = &text[index + 1..close];
            let target_start = close + 1;
            if text.as_bytes().get(target_start) == Some(&b'(') {
                let mut depth = 1usize;
                let mut cursor = target_start + 1;
                while cursor < text.len() && depth > 0 {
                    match text.as_bytes()[cursor] {
                        b'\\' => cursor = (cursor + 2).min(text.len()),
                        b'(' => {
                            depth += 1;
                            cursor += 1;
                        }
                        b')' => {
                            depth -= 1;
                            cursor += 1;
                        }
                        _ => cursor += 1,
                    }
                }
                if depth == 0 {
                    output.push_str(label.trim());
                    index = cursor;
                    continue;
                }
            }
        }
        let character = text[index..].chars().next().unwrap();
        output.push(character);
        index += character.len_utf8();
    }
    let output = INLINE_LINK_RE.replace_all(&output, "$1");
    let output = MARKDOWN_INLINE_IMAGE_OR_LINK_RE.replace_all(&output, "$1");
    remove_reference_definitions(&output)
}

fn remove_reference_definitions(text: &str) -> String {
    let lines = text.split_inclusive('\n').collect::<Vec<_>>();
    let mut output = String::new();
    let mut previous_was_definition = true;
    let mut index = 0;
    while index < lines.len() {
        let previous_line = index.checked_sub(1).map(|previous| lines[previous].trim());
        let at_block_start = previous_was_definition
            || previous_line.is_none()
            || previous_line.is_some_and(str::is_empty)
            || previous_line.is_some_and(is_markdown_heading_line);
        if at_block_start && let Some(consumed) = reference_definition_line_count(&lines, index) {
            output.push(' ');
            if lines[index + consumed - 1].ends_with('\n') {
                output.push('\n');
            }
            previous_was_definition = true;
            index += consumed;
            continue;
        }
        output.push_str(lines[index]);
        previous_was_definition = false;
        index += 1;
    }
    output
}

fn is_markdown_heading_line(line: &str) -> bool {
    let line = line.trim_start_matches(' ');
    let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
    hashes > 0
        && hashes <= 6
        && line
            .as_bytes()
            .get(hashes)
            .is_none_or(|byte| byte.is_ascii_whitespace())
}

fn reference_definition_line_count(lines: &[&str], start: usize) -> Option<usize> {
    let first = lines[start].trim_end_matches(['\r', '\n']);
    let indentation = first.len() - first.trim_start_matches(' ').len();
    if indentation > 3 || first.starts_with('\t') {
        return None;
    }
    let definition = &first[indentation..];
    let label_end = definition.find(']')?;
    if label_end == 1 || definition.as_bytes().get(label_end + 1) != Some(&b':') {
        return None;
    }
    if definition[1..label_end].contains('[') {
        return None;
    }
    let mut consumed = 1;
    let mut rest = definition[label_end + 2..].trim();
    if rest.is_empty() {
        let next = *lines.get(start + consumed)?;
        if next.trim().is_empty() {
            return None;
        }
        rest = next.trim();
        consumed += 1;
    }
    let after_target = if let Some(after_open) = rest.strip_prefix('<') {
        let end = after_open.find('>')?;
        &after_open[end + 1..]
    } else {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        &rest[end..]
    };
    let mut title = after_target.trim();
    if title.is_empty()
        && let Some(next) = lines.get(start + consumed)
        && !next.trim().is_empty()
        && looks_like_reference_title(next.trim())
    {
        title = next.trim();
        consumed += 1;
    }
    if !title.is_empty() {
        let opener = title.chars().next()?;
        let closer = match opener {
            '"' | '\'' => opener,
            '(' => ')',
            _ => return None,
        };
        let mut complete = title[opener.len_utf8()..].contains(closer);
        while !complete {
            let next = *lines.get(start + consumed)?;
            if next.trim().is_empty() {
                return None;
            }
            complete = next.contains(closer);
            consumed += 1;
        }
        let final_line = lines[start + consumed - 1].trim_end_matches(['\r', '\n']);
        let close = final_line.rfind(closer)? + closer.len_utf8();
        if !final_line[close..].trim().is_empty() {
            return None;
        }
    }
    Some(consumed)
}

fn looks_like_reference_title(line: &str) -> bool {
    line.starts_with('"') || line.starts_with('\'') || line.starts_with('(')
}

fn html_to_text(html: &str) -> String {
    let text = HTML_COMMENT_RE.replace_all(html, " ");
    let text = HTML_SCRIPT_RE.replace_all(&text, " ");
    let text = HTML_STYLE_RE.replace_all(&text, " ");
    let text = HTML_TAG_RE.replace_all(&text, |captures: &regex::Captures<'_>| {
        let body = captures.get(1).map_or("", |value| value.as_str());
        let close = captures.get(2).map_or("", |value| value.as_str());
        if !body.is_empty() && close == ">" {
            " ".to_owned()
        } else {
            captures.get(0).unwrap().as_str().to_owned()
        }
    });
    html_escape::decode_html_entities(&text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Default)]
struct HtmlHeading {
    level: usize,
    parts: String,
}

fn append_html_text(output: &mut String, heading: &mut Option<HtmlHeading>, text: &str) {
    if let Some(heading) = heading {
        heading.parts.push_str(text);
    } else {
        output.push_str(text);
    }
}

fn finish_html_heading(output: &mut String, heading: &mut Option<HtmlHeading>) {
    if let Some(heading) = heading.take() {
        let content = heading
            .parts
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        output.push('\n');
        output.push_str(&"#".repeat(heading.level));
        output.push(' ');
        output.push_str(&content);
        output.push('\n');
    }
}

fn parse_html_tag(source: &str, start: usize) -> Option<(bool, String, usize)> {
    let bytes = source.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut index = start + 1;
    let closing = bytes.get(index) == Some(&b'/');
    if closing {
        index += 1;
    }
    if !bytes.get(index).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let name_start = index;
    while bytes
        .get(index)
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-'))
    {
        index += 1;
    }
    if !bytes
        .get(index)
        .is_some_and(|byte| matches!(byte, b'\t' | b'\n' | b'\r' | b'\x0c' | b' ' | b'/' | b'>'))
    {
        return None;
    }
    let name = source[name_start..index].to_ascii_lowercase();
    let mut quote = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            if byte == open {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
        } else if byte == b'>' {
            return Some((closing, name, index + 1));
        }
        index += 1;
    }
    None
}

fn cv_html_sections(html: &str) -> String {
    let mut output = String::new();
    let mut heading: Option<HtmlHeading> = None;
    let mut raw_tag: Option<&str> = None;
    let mut position = 0;
    while position < html.len() {
        let Some(relative) = html[position..].find('<') else {
            if raw_tag.is_none() {
                append_html_text(
                    &mut output,
                    &mut heading,
                    &html[position..].replace('\n', " "),
                );
            }
            break;
        };
        let open = position + relative;
        if raw_tag.is_none() {
            append_html_text(
                &mut output,
                &mut heading,
                &html[position..open].replace('\n', " "),
            );
        }
        if raw_tag.is_none() && html[open..].starts_with("<!--") {
            let comment = &html[open + 4..];
            let end = ["-->", "--!>"]
                .into_iter()
                .filter_map(|ending| comment.find(ending).map(|index| index + ending.len()))
                .min()
                .map(|relative| open + 4 + relative)
                .unwrap_or(html.len());
            position = end;
            continue;
        }
        let Some((closing, name, end)) = parse_html_tag(html, open) else {
            if raw_tag.is_none() {
                append_html_text(&mut output, &mut heading, "<");
            }
            position = open + 1;
            continue;
        };
        if let Some(raw) = raw_tag {
            if closing && name == raw {
                raw_tag = None;
                append_html_text(&mut output, &mut heading, " ");
                position = end;
            } else {
                position = open + 1;
            }
            continue;
        }
        if let Some(level) = name
            .strip_prefix('h')
            .filter(|level| level.len() == 1 && level.as_bytes()[0].is_ascii_digit())
            .and_then(|level| level.parse::<usize>().ok())
            .filter(|level| (1..=6).contains(level))
        {
            finish_html_heading(&mut output, &mut heading);
            if !closing {
                heading = Some(HtmlHeading {
                    level,
                    parts: String::new(),
                });
            }
        } else if !closing && matches!(name.as_str(), "script" | "style") {
            raw_tag = Some(if name == "script" { "script" } else { "style" });
            append_html_text(&mut output, &mut heading, " ");
        } else if HTML_BLOCK_RE.is_match(&html[open..end]) {
            append_html_text(&mut output, &mut heading, "\n");
        }
        position = end;
    }
    finish_html_heading(&mut output, &mut heading);
    output
        .split('\n')
        .map(html_to_text)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StaticUrlJdFetcher {
        result: Result<Option<String>, String>,
    }

    impl UrlJdFetcher for StaticUrlJdFetcher {
        fn fetch<'a>(&'a self, _url: &'a str) -> UrlJdFuture<'a> {
            let result = self.result.clone();
            Box::pin(async move { result })
        }
    }

    fn test_app_state() -> AppState {
        AppState {
            data_root: Some(Path::new("/tmp/keyword-match-test-data").to_owned()),
            code_root: None,
            data_root_refusal: None,
            profile_override: None,
            portals_override: None,
            followups_override: None,
            scheduled_jobs_override: None,
            jd_pdf_worker_executable: None,
            usage: crate::usage::UsageService::default(),
            apply_sessions: Default::default(),
        }
    }

    #[test]
    fn ac_253_coverage_matches_aliases_plurals_and_boundaries() {
        let keywords = vec![
            "JavaScript".to_owned(),
            "Kubernetes".to_owned(),
            "PostgreSQL".to_owned(),
            "Java".to_owned(),
            "LLM".to_owned(),
            "C++".to_owned(),
            "Café".to_owned(),
        ];
        let coverage = analyze_coverage(
            &keywords,
            "JS, k8s, Postgres, LLMs, C++, cafe\u{301}",
            "",
            false,
            "report",
        );
        assert_eq!(
            coverage.present,
            [
                "JavaScript",
                "Kubernetes",
                "PostgreSQL",
                "LLM",
                "C++",
                "Café"
            ]
        );
        assert_eq!(coverage.missing, ["Java"]);
        assert_eq!(coverage.coverage_pct, 86);
        assert_eq!(keyword_count("React.js", "React.js and React.js"), 2);
        assert_eq!(keyword_count("Java", "JavaScript"), 0);
    }

    #[test]
    fn ac_254_report_reader_handles_localized_lists_fences_and_sections() {
        let report = "## Mots-clés extraits (18)\r\n\r\nSQL · Tableau\r\n1) Python\r\n1、Kubernetes。\r\n```\r\nCICD\r\n## not a heading\r\n```\r\n---\r\n\r\n## Machine Summary\r\nRust must not leak into the keyword block.\r\n";
        assert_eq!(
            extract_report_keywords(report),
            [
                "SQL",
                "Tableau",
                "Python",
                "Kubernetes",
                "CICD",
                "## not a heading"
            ]
        );
        assert_eq!(
            extract_report_keywords("## Keyword Coverage\n- Python"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn ac_254_archived_jd_skill_extraction_matches_context_rules() {
        assert_eq!(
            keywords_from_jd_text(
                "Go to market with Python.\nGo and Rust.\nGo-to-market lead.\nSAFe delivery.\nA safe work environment.\nExcel at communication.\nExcel and SQL.\nFine-tuning the funnel.\nfine-tuning LLMs.\n"
            ),
            [
                "Excel",
                "Fine-tuning",
                "Go",
                "LLMs",
                "Python",
                "Rust",
                "SAFe",
                "SQL"
            ]
        );
        assert_eq!(
            keywords_from_jd_text("Improved conversion with fine tuning the funnel."),
            Vec::<String>::new()
        );
        assert_eq!(
            keywords_from_jd_text("Go-to-market lead."),
            Vec::<String>::new()
        );
        assert_eq!(
            keywords_from_jd_text("superfine-tuning LLMs for funnel spend"),
            ["LLMs"]
        );
    }

    #[test]
    fn ac_281_upskill_tokenizer_keeps_legacy_go_and_excel_context_rules() {
        let names = extract_upskill_skills_in_match_order(
            "We need Go experience, Excel proficiency, Python, and Kubernetes.",
        );
        assert!(names.contains(&"Go".to_owned()), "{names:?}");
        assert!(names.contains(&"Excel".to_owned()), "{names:?}");
        assert!(names.contains(&"Python".to_owned()), "{names:?}");

        let verbs = extract_upskill_skills_in_match_order(
            "Go to market.\nExcel at communication.\nGo-live support.",
        );
        assert!(!verbs.contains(&"Go".to_owned()), "{verbs:?}");
        assert!(!verbs.contains(&"Excel".to_owned()), "{verbs:?}");
    }

    #[tokio::test]
    async fn ac_258_url_source_returns_legacy_result_and_source_url() {
        let text = format!(
            "Experience with Python and JavaScript. {}",
            "The successful candidate will work with a collaborative product team. ".repeat(5)
        );
        let request = Request::builder()
            .method("POST")
            .uri("/api/keyword-match")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "url": "https://boards.greenhouse.io/acme/jobs/123",
                    "cv": {"format": "markdown", "text": "# Skills\n- Python"}
                })
                .to_string(),
            ))
            .unwrap();
        let fetcher = StaticUrlJdFetcher {
            result: Ok(Some(text)),
        };

        let response = handle_post(test_app_state(), request, &fetcher).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["available"], true);
        assert_eq!(body["result"]["keywordSource"], "url");
        assert_eq!(
            body["result"]["sourceUrl"],
            "https://boards.greenhouse.io/acme/jobs/123"
        );
        assert_eq!(body["result"]["total"], 2);
        assert_eq!(body["result"]["present"], json!(["Python"]));
        assert_eq!(body["result"]["missing"], json!(["JavaScript"]));
    }

    #[tokio::test]
    async fn ac_258_short_expired_url_text_returns_unavailable() {
        let request = Request::builder()
            .method("POST")
            .uri("/api/keyword-match")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "url": "https://boards.greenhouse.io/acme/jobs/123",
                    "cv": {"format": "markdown", "text": "Python"}
                })
                .to_string(),
            ))
            .unwrap();
        let fetcher = StaticUrlJdFetcher {
            result: Ok(Some("This job is no longer available.".to_owned())),
        };

        let response = handle_post(test_app_state(), request, &fetcher).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["available"], false);
        assert_eq!(body["reason"], "unavailable");
    }

    #[tokio::test]
    async fn ac_365_missing_known_ats_job_description_returns_fetch_miss() {
        let request = Request::builder()
            .method("POST")
            .uri("/api/keyword-match")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "url": "https://boards.greenhouse.io/acme/jobs/123",
                    "cv": {"format": "markdown", "text": "Python"}
                })
                .to_string(),
            ))
            .unwrap();
        let fetcher = StaticUrlJdFetcher { result: Ok(None) };

        let response = handle_post(test_app_state(), request, &fetcher).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["available"], false);
        assert_eq!(body["reason"], "fetch-miss");
        assert_eq!(body["result"], Value::Null);
    }

    #[tokio::test]
    async fn ac_365_known_ats_adapter_errors_return_fetch_miss() {
        let request = Request::builder()
            .method("POST")
            .uri("/api/keyword-match")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "url": "https://boards.greenhouse.io/acme/jobs/123",
                    "cv": {"format": "markdown", "text": "Python"}
                })
                .to_string(),
            ))
            .unwrap();
        let fetcher = StaticUrlJdFetcher {
            result: Err("Greenhouse API returned HTTP 503".to_owned()),
        };

        let response = handle_post(test_app_state(), request, &fetcher).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["available"], false);
        assert_eq!(body["reason"], "fetch-miss");
        assert_eq!(body["result"], Value::Null);
    }

    #[tokio::test]
    async fn ac_366_short_french_closure_banners_match_legacy() {
        for (text, expected_reason) in [
            ("Cette offre n’est plus disponible", "unavailable"),
            ("Offre expirée", "unavailable"),
            ("Offre pourvue", "unavailable"),
            ("Ce poste n’est plus à pourvoir", "unavailable"),
            ("Recrutement terminé", "unavailable"),
            ("Candidatures clôturées", "unavailable"),
            (
                "Nous recherchons une personne pour ce poste.",
                "insufficient",
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_302_short_text_matches_legacy_liveness_closure_rules() {
        let cases = [
            ("This position is no longer available.", "unavailable"),
            ("No longer accepting applications.", "unavailable"),
            ("This job has been filled.", "unavailable"),
            (
                "Applications may be accepted until the position has been filled.",
                "insufficient",
            ),
            (
                "The advert will be removed once the position has been filled.",
                "insufficient",
            ),
            (
                "We will contact shortlisted candidates once applications have closed.",
                "insufficient",
            ),
            (
                "How to apply\nYou will receive final notification via email when this vacancy has been filled.",
                "insufficient",
            ),
            (
                "Please read the full posting before you apply this position is no longer available.",
                "insufficient",
            ),
            (
                "Applications will be accepted until the position has been filled. This position has been filled.",
                "unavailable",
            ),
            (
                "Sign in if you have an account\nThis job has been filled.",
                "unavailable",
            ),
            (
                "Sign in if you already have a profile The job you are trying to apply for has been filled.",
                "unavailable",
            ),
            (
                "Please read the full posting before you apply\nThis position is no longer available.",
                "unavailable",
            ),
            ("This position is no longer\navailable.", "unavailable"),
            (
                "We are no longer accepting\napplications for this role.",
                "unavailable",
            ),
            (
                "This position is no longer available in Canada.",
                "insufficient",
            ),
            ("Applications closed?", "insufficient"),
            ("This position is no longer available?", "unavailable"),
            (
                "No longer accepting applications via email.",
                "insufficient",
            ),
            (
                "No longer accepting applications from staffing agencies.",
                "insufficient",
            ),
            (
                "No longer accepting applications from candidates.",
                "unavailable",
            ),
            (
                "This role is closed-loop control of the platform.",
                "insufficient",
            ),
        ];
        for (text, expected_reason) in cases {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_303_short_soft_expiry_marker_matches_legacy_job_expired() {
        for (text, expected_reason) in [
            ("JOB EXPIRED", "unavailable"),
            ("The short banner says job expired", "unavailable"),
            ("What happens when a job expired?", "unavailable"),
            ("JOB EXPIRED?", "unavailable"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_324_bot_challenges_take_precedence_over_short_closure_markers() {
        for text in [
            "Checking your browser before accessing this page. Job expired.",
            "Attention Required! Cloudflare. This job has been filled.",
            "Verify you are a human. No longer accepting applications.",
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], "insufficient", "{text}");
        }
    }

    #[tokio::test]
    async fn ac_325_public_appointment_deadline_banner_matches_legacy_liveness() {
        for (text, expected_reason) in [
            (
                "You cannot apply for this appointment. The application deadline has passed.",
                "unavailable",
            ),
            (
                "You can’t apply for this appointment if you are currently employed by the agency.",
                "insufficient",
            ),
            (
                "You cannot apply for this appointment. The application deadline has passed?",
                "unavailable",
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_336_short_job_search_closure_banners_match_legacy() {
        for (text, expected_reason) in [
            ("The job you're looking for has closed.", "unavailable"),
            (
                "The job you are searching for may have closed.",
                "unavailable",
            ),
            (
                "The job you’re searching for might have closed.",
                "unavailable",
            ),
            (
                "The job you are looking for could have closed?",
                "unavailable",
            ),
            ("I am searching for a job that has closed.", "insufficient"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_337_short_listing_page_signals_remain_insufficient_under_legacy_jd_failure() {
        for (text, expected_reason) in [
            ("Acme Careers\n12 jobs found", "insufficient"),
            ("1 job found", "insufficient"),
            ("Search for jobs page is loaded", "insufficient"),
            ("12 jobs found?", "insufficient"),
            ("١٢ jobs found", "insufficient"),
            ("This job page has 12 open roles", "insufficient"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_338_short_careerviet_deadline_text_remains_insufficient_under_legacy_jd_failure() {
        for (text, expected_reason) in [
            ("Hết hạn nộp 01/01/2000", "insufficient"),
            ("Hết hạn nộp 01/01/2099", "insufficient"),
            ("Hết hạn nộp 31/02/2026", "insufficient"),
            (
                "Hết hạn nộp 31/12/2099\nViệc làm tương tự\nHết hạn nộp 01/01/2000",
                "insufficient",
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_364_short_text_matches_legacy_jd_failure_codes() {
        for (text, expected_reason) in [
            ("This position is no longer available?", "unavailable"),
            ("What happens when a job expired?", "unavailable"),
            ("Applications closed?", "insufficient"),
            (
                "Checking your browser before accessing this page. Job expired.",
                "insufficient",
            ),
            ("Hết hạn nộp 01/01/2000", "insufficient"),
            ("Acme Careers\n12 jobs found", "insufficient"),
            (
                "This position is closed to candidates outside Canada.",
                "insufficient",
            ),
            ("This position is closed to new applicants.", "unavailable"),
            (
                "This role is closed-loop control of the platform.",
                "insufficient",
            ),
            (
                "This posting has been closed on 15 September 2026?",
                "unavailable",
            ),
            (
                "No longer accepting applications via email.",
                "insufficient",
            ),
            (
                "You cannot apply for this appointment — the application deadline has passed?",
                "unavailable",
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[test]
    fn ac_338_careerviet_deadline_uses_vietnam_calendar_and_first_occurrence() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap();
        assert!(careerviet_deadline_passed("het han nop 29/09/2025", today));
        assert!(!careerviet_deadline_passed("het han nop 17/10/2026", today));
        assert!(!careerviet_deadline_passed("het han nop 18/10/2026", today));
        assert!(!careerviet_deadline_passed("het han nop 31/02/2026", today));
        assert!(!careerviet_deadline_passed("het han nop ٠١/٠١/2000", today));
        assert!(!careerviet_deadline_passed(
            "het han nop 31/12/2099; het han nop 01/01/2000",
            today
        ));
        assert!(careerviet_deadline_passed(
            "het han nop 01/01/2000; het han nop 31/12/2099",
            today
        ));

        let before_vietnam_midnight = chrono::DateTime::parse_from_rfc3339("2026-10-17T16:59:59Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let after_vietnam_midnight = chrono::DateTime::parse_from_rfc3339("2026-10-17T17:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            careerviet_today_at(before_vietnam_midnight),
            chrono::NaiveDate::from_ymd_opt(2026, 10, 17).unwrap()
        );
        assert_eq!(
            careerviet_today_at(after_vietnam_midnight),
            chrono::NaiveDate::from_ymd_opt(2026, 10, 18).unwrap()
        );
        assert!(careerviet_deadline_passed(
            "het han nop 17/10/2026",
            careerviet_today_at(after_vietnam_midnight)
        ));
    }

    #[tokio::test]
    async fn ac_304_short_past_closed_on_date_is_expired_only_after_closure() {
        for (text, expected_reason) in [
            (
                "This posting has been closed on 15 September 2026.",
                "unavailable",
            ),
            ("The role was closed on 15 Dec.", "unavailable"),
            (
                "This posting will be closed on December 15, 2026.",
                "insufficient",
            ),
            (
                "The advert is to be closed on 15 December 2026.",
                "insufficient",
            ),
            (
                "This posting has been closed on 15 September 2026?",
                "unavailable",
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_305_short_missing_page_closures_match_legacy() {
        for (text, expected_reason) in [
            (
                "You can't view this job because it's not available at this time.",
                "unavailable",
            ),
            (
                "You can’t view this job because it’s not available at this time.",
                "unavailable",
            ),
            ("The page you are looking for doesn't exist.", "unavailable"),
            (
                "You can't view this job because it's not available at this time?",
                "unavailable",
            ),
            ("Salary data is not available at this time.", "insufficient"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_306_short_spanish_dated_closure_matches_legacy() {
        for (text, expected_reason) in [
            ("Oferta cerrada el 26/12/2023", "unavailable"),
            ("Oferta cerrada el 26-12-2023", "insufficient"),
            ("Oferta cerrada el 26/12/2023?", "unavailable"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_307_short_polish_closure_banners_match_legacy() {
        for (text, expected_reason) in [
            ("Ogłoszenie wygasło", "unavailable"),
            ("Pracodawca zakończył zbieranie zgłoszeń", "unavailable"),
            ("Ogłoszenie wygaśnie jutro", "insufficient"),
            ("Ogłoszenie wygasło?", "unavailable"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_308_short_no_longer_open_closures_match_legacy() {
        for (text, expected_reason) in [
            ("This position is no longer open.", "unavailable"),
            ("This role is no longer open.", "unavailable"),
            ("The job is no longer open.", "unavailable"),
            (
                "This job is no longer open to new applicants.",
                "unavailable",
            ),
            ("This job is no longer open to the public.", "unavailable"),
            (
                "This role is no longer open to candidates outside Canada.",
                "insufficient",
            ),
            (
                "This role is no longer open to relocation candidates.",
                "insufficient",
            ),
            ("This position is no longer open?", "unavailable"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_309_short_no_longer_status_closures_match_legacy() {
        for (text, expected_reason) in [
            ("This position is no longer active.", "unavailable"),
            ("This role is no longer listed.", "unavailable"),
            ("This job is no longer being advertised.", "unavailable"),
            ("This position no longer exists.", "unavailable"),
            ("This role is no longer being considered.", "unavailable"),
            ("This position is no longer active?", "unavailable"),
            ("Our team is no longer active in Europe.", "insufficient"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_310_short_no_longer_applicant_closures_match_legacy() {
        for (text, expected_reason) in [
            (
                "This position is no longer accepting applicants.",
                "unavailable",
            ),
            ("This role is no longer taking submissions.", "unavailable"),
            (
                "This job is no longer taking new applications.",
                "unavailable",
            ),
            (
                "This role is no longer accepting applicants via email.",
                "insufficient",
            ),
            (
                "This role is no longer taking applications outside consultants.",
                "insufficient",
            ),
            (
                "This position is no longer accepting applications from staffing agencies.",
                "insufficient",
            ),
            (
                "This position is no longer accepting applications from candidates.",
                "unavailable",
            ),
            (
                "This position is no longer accepting applicants?",
                "unavailable",
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[tokio::test]
    async fn ac_311_short_no_longer_offered_closures_match_legacy() {
        for (text, expected_reason) in [
            ("This position is no longer offered.", "unavailable"),
            ("This position no longer offered.", "unavailable"),
            (
                "This position is no longer offered in the United States.",
                "unavailable",
            ),
            ("This role is no longer offered in Toronto.", "insufficient"),
            ("This job is no longer offered remotely.", "insufficient"),
            ("This role is no longer offered full time.", "insufficient"),
            (
                "This position is no longer offered in this location.",
                "insufficient",
            ),
            ("This position is no longer offered?", "unavailable"),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/api/keyword-match")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "jdText": text,
                        "cv": {"format": "markdown", "text": "Python"}
                    })
                    .to_string(),
                ))
                .unwrap();
            let fetcher = StaticUrlJdFetcher { result: Ok(None) };
            let response = handle_post(test_app_state(), request, &fetcher).await;
            assert_eq!(response.status(), StatusCode::OK, "{text}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["reason"], expected_reason, "{text}");
        }
    }

    #[test]
    fn ac_255_html_cv_sections_exclude_hidden_content_and_review_only_skills() {
        let cv = cv_html_sections(
            "<html><body><h1>Skills</h1><p>Python, AWS</p><script>SQL</script><style>Rust</style><h1>Experience</h1><p>Terraform</p></body></html>",
        );
        assert!(cv.contains("# Skills"), "{cv}");
        assert!(cv.contains("# Experience"), "{cv}");
        assert!(!cv.contains("SQL"), "{cv}");
        assert!(!cv.contains("Rust"), "{cv}");
        assert_eq!(
            cv_terms_not_in_jd(&["Python".to_owned()], &cv, true),
            ["AWS"]
        );
        assert_eq!(
            html_to_text("<p>Python &amp; <b>SQL</b></p>"),
            "Python & SQL"
        );
    }

    #[test]
    fn ac_253_review_terms_match_legacy_markdown_sections_and_formatting() {
        let cv = "# Example\n\n## Summary\nRust specialist.\n\n## Core Competencies\nStrategic planning | Stakeholder engagement\n\n## Skills\n- **Languages:** Python, Java, C++\n- **Infrastructure:** k8s; Terraform; AWS\n\n## Experience\nBuilt Rust services.\n";
        let review = collapse_markdown_links(cv);
        assert_eq!(
            cv_terms_not_in_jd(
                &[
                    "Python".to_owned(),
                    "Kubernetes".to_owned(),
                    "Amazon Web Services".to_owned()
                ],
                &review,
                false
            ),
            [
                "Strategic planning",
                "Stakeholder engagement",
                "Java",
                "C++",
                "Terraform"
            ]
        );

        let formatted = "## Skills\n`Python`, *Rust*, _Rust_, **Python**, C++, Node.js\n";
        assert_eq!(
            cv_terms_not_in_jd(&[], formatted, false),
            ["Python", "Rust", "C++", "Node.js"]
        );
    }

    #[test]
    fn ac_253_canonical_skill_snapshot_keeps_ambiguity_guards() {
        assert!(
            expand_terms("Programmatic Advertising").contains(&"programmatic display".to_owned())
        );
        assert!(!expand_terms("Programmatic Advertising").contains(&"programmatic".to_owned()));
        assert_eq!(keyword_count(".NET", "dotnet"), 1);
        assert_eq!(keyword_count("scikit-learn", "sklearn"), 1);
        assert_eq!(VOCABULARY.tokens.len(), 212);
    }

    #[test]
    fn ac_253_markdown_links_only_score_reader_visible_text() {
        let visible = collapse_markdown_links(
            "[visible SQL](https://example.test/hidden-Python)\n\n[ref]: https://example.test/hidden-Rust\n",
        );
        assert!(visible.contains("visible SQL"), "{visible}");
        assert!(!visible.contains("hidden-Python"), "{visible}");
        assert!(!visible.contains("hidden-Rust"), "{visible}");
        assert!(keyword_count("SQL", &visible) > 0);
        assert_eq!(keyword_count("Python", &visible), 0);

        let paragraph_definition = collapse_markdown_links(
            "ordinary prose keeps this line visible\n[ref]: https://example.test/Python\n",
        );
        assert!(keyword_count("Python", &paragraph_definition) > 0);
    }

    #[test]
    fn ac_254_fence_indentation_matches_commonmark_report_rules() {
        let report =
            "## Keywords extracted\n```\nSQL\n    ````\n## not a heading\n```\n\n## Next\n";
        assert_eq!(extract_report_keywords(report), ["SQL", "## not a heading"]);
        let indented = "## Keywords extracted\n    ```\n    SQL, Tableau\n    ```\n\n## Next\n";
        assert_eq!(extract_report_keywords(indented), ["SQL", "Tableau"]);
    }
}
