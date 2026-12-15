use std::{fs, path::Path, sync::LazyLock};

use regex::Regex;
use serde::Serialize;
use serde_yaml_ng::Value as YamlValue;

const MAX_DESCRIPTION_UTF16_UNITS: usize = 60_000;
const WORD_NUMBERS: &str = "zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen|twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety";
const NUMBER_PATTERN: &str = r"(?:\d{1,2}(?:\.\d)?|(?:twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety)[\s\u{2013}\u{2014}-]+(?:one|two|three|four|five|six|seven|eight|nine)|zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen|twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety)";

static MENTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(?P<between>between\s+)?(?P<a>{NUMBER_PATTERN})(?:\s*\(\s*(?:\d{{1,2}}|{WORD_NUMBERS})\s*\+?\s*\))?(?:\s*\+|[\s-]*plus\b)?(?:\s+(?:or\s+(?:more|greater|longer|higher|above|over)|and\s+(?:above|up|over)))?(?:\s*(?P<joiner>[-\u{{2013}}\u{{2014}}~～]\s*to\s*[-\u{{2013}}\u{{2014}}]?|[-\u{{2013}}\u{{2014}}~～]|to\s*[-\u{{2013}}\u{{2014}}]?|and)\s*(?P<b>{NUMBER_PATTERN})(?:\s*\(\s*(?:\d{{1,2}}|{WORD_NUMBERS})\s*\+?\s*\))?(?:\s*\+|[\s-]*plus\b)?)?[\s-]*(?P<unit>years?|yrs?|months?)\b"
    ))
    .expect("valid experience years expression")
});

static ZH_MENTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d{1,2}(?:\.\d)?|[一二两三四五六七八九十]{1,3})\s*(\+)?\s*(?:(?:-|–|—|~|～|至|到)\s*(\d{1,2}(?:\.\d)?|[一二两三四五六七八九十]{1,3})\s*)?年")
        .expect("valid Chinese experience years expression")
});
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)<script\b[^>]*>.*?</script\s*>|<style\b[^>]*>.*?</style\s*>|<!--.*?-->|<[^>]*>"#,
    )
    .expect("valid HTML tag expression")
});
static BLOCK_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</?(?:p|div|br|h[1-6]|ul|ol|table|tr|section|article|li)\b[^>]*>")
        .expect("valid HTML block tag expression")
});
static LIST_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<li\b[^>]*>").expect("valid HTML list tag expression"));
static LIST_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:[-*•·]|\d+[.)])(?:\s+|$)").expect("valid list marker expression")
});
static YEARS_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)\b(?:total\s+)?years?\s+of\s+(?:(?:relevant|professional|work|related|industry|minimum|required)\s+){{0,2}}experience(?:\s+required)?\s*[:–—-]\s*(?:{NUMBER_PATTERN})\b(?:\s*\(\s*(?:\d{{1,2}}|{WORD_NUMBERS})\s*\+?\s*\))?(?:\s*(?:[-–—]|to)\s*(?:{NUMBER_PATTERN})\b(?:\s*\(\s*(?:\d{{1,2}}|{WORD_NUMBERS})\s*\+?\s*\))?)?\s*\+?|\bexperience\s*\(\s*(?:in\s+)?years\s*\)\s*:?\s*(?:{NUMBER_PATTERN})\b(?:\s*\(\s*(?:\d{{1,2}}|{WORD_NUMBERS})\s*\+?\s*\))?(?:\s*(?:[-–—]|to)\s*(?:{NUMBER_PATTERN})\b(?:\s*\(\s*(?:\d{{1,2}}|{WORD_NUMBERS})\s*\+?\s*\))?)?\s*\+?"
    ))
    .expect("valid years label expression")
});

static NOT_A_REQUIREMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:year[- ]over[- ]year|years? old|years? of age|ago\b|founded|anniversary|in business|vest(?:s|ed|ing)?\b|contract (?:term|length|duration)|fixed[- ]term|warranty|retention bonus|sabbatical|parental leave|commitment of|\d+[- ]year (?:degree|program|programme|course|plan|contract|term|appointment)|(?:four|two|three)[- ]year (?:degree|college|university|program))")
        .expect("valid non-requirement expression")
});
static CEILING_TRAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:'s|')?\s*(?:\+\s*)?(?:of\s+)?(?:[\w/&-]+\s+){0,4}?(?:experience\s+)?(?:or (?:less|fewer|under)|maximum|max\b|at most|at the most)")
        .expect("valid years ceiling expression")
});
static COMPANY_VOICE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:[Ww]e|[Ww]e've|[Ww]e're|[Oo]ur|us)\b")
        .expect("valid company voice expression")
});
static CANDIDATE_VOICE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:you|your|candidate|applicant|required|requirements?|minimum|must|should|ideal(?:ly)?|qualif\w*|looking for|seeking|need)\b")
        .expect("valid candidate voice expression")
});
static CANDIDATE_HAS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\byou(?:'ve| have| bring| possess|'ll (?:need|have|bring)| will (?:need|have|bring)| should have| must have)\b")
        .expect("valid candidate requirement expression")
});
static REQUIRED_CUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:require[ds]?|requirements?|minimum|must|at least|basic qualifications?|mandatory|essential|need(?:ed|s)?)\b")
        .expect("valid required cue expression")
});
static PREFERRED_CUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:prefer(?:red|ably|ence)?|nice[- ]to[- ]have|bonus|a (?:big |huge |strong )?plus|is a plus|are a plus|ideally|desired|desirable|advantageous|would be (?:great|nice|helpful|ideal)|is helpful|not required|extra credit|stand out)\b")
        .expect("valid preferred cue expression")
});
static TRAILING_PREFERRED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:preferred|desired|desirable|a (?:big |huge |strong )?plus|nice[- ]to[- ]have|helpful|advantageous)\W*$")
        .expect("valid trailing preferred cue expression")
});
static FIGURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b(?:{NUMBER_PATTERN})(?:\s*\+)?\b"))
        .expect("valid figure expression")
});
static PREFERRED_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:prefer|nice[- ]to[- ]have|good[- ]to[- ]have|great[- ]to[- ]have|bonus|desir|plus|ideal|extra credit|stand out|even better|would be (?:great|nice)|great if|added advantage|differentiat|love to see|also have)")
        .expect("valid preferred heading expression")
});
static REQUIRED_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:require|minimum|basic|must|qualif|what you(?:'ll)? (?:need|bring)|you (?:have|bring)|looking for|about you|who you are|experience|skills)")
        .expect("valid required heading expression")
});
static EQUIVALENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bequivalent combination\b|\bor (?:an? )?equivalent (?:amount|level|mix) of\b|\bcombination of (?:education|training) and (?:work )?experience\b")
        .expect("valid equivalent experience expression")
});
static NO_EXPERIENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bno (?:prior |previous )?(?:work |professional |industry )?experience (?:is )?(?:required|necessary|needed)\b")
        .expect("valid no-experience expression")
});
static THIRD_PARTY_SENTENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:alongside|learn from|mentored by|surrounded by|led by)\b")
        .expect("valid third-party sentence expression")
});
static THIRD_PARTY_LEAD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:engineers|experts|colleagues|peers|leaders|mentors|teammates|team members|veterans|specialists|founders|partners|advisors|people)\s+(?:with|who have|who bring|having)\s+(?:over\s+|more than\s+|a combined\s+|decades and\s+)?$")
        .expect("valid third-party lead expression")
});
static THIRD_PARTY_AVERAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\baverag(?:e|es|ing)\s+(?:of\s+)?(?:over\s+|more than\s+)?$")
        .expect("valid third-party average expression")
});
static THIRD_PARTY_OBJECT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:manag\w*|lead|leading|supervis\w*|support\w*|serv(?:e|es|ing)|coach\w*|mentor(?:s|ing)?|hir(?:e|es|ing)|recruit\w*|sourc(?:e|es|ing)|interview\w*|team of|group of)\b[^.;]{0,50}\b[a-z]+s\s+with\s+(?:over\s+|more than\s+)?$")
        .expect("valid third-party object expression")
});
static SINGLE_YEAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:a|an|one)\s+(?:full\s+)?year\b").expect("valid single-year expression")
});
static SINGLE_YEAR_TRAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:'s|')?(?:\s+(?:of\s+)?(?:[\w/&-]+\s+){0,3}?(?:experience|exp)\b|\s+(?:in|as|working|managing|leading)\b)")
        .expect("valid single-year context expression")
});
static TENS_BEFORE_YEAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety)[\s\u{2013}\u{2014}-]+$",
    )
    .expect("valid compound-year expression")
});
static SKILL_TRAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:'s|')?\s*(?:\+\s*)?(?:of\s+)?(?:(?:hands[- ]on|direct|professional|practical|relevant|production|commercial)\s+)?(?:experience\s+)?(?:with|using|programming|coding|writing|scripting)\b")
        .expect("valid experience skill expression")
});
static DEGREE_TRAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:'s|')?\s*(?:\+\s*)?(?:of\s+(?:\w+\s+){0,2}?)?(?:experience\s+)?(?:with|and|plus|\+)\s+(?:an?\s+|the\s+)?(?:relevant\s+|related\s+)?(?:degree|bachelor|master|mba|ph\.?\s?d|doctorate|b\.?s\b|b\.?a\b|m\.?s\b|m\.?a\b|bsc|msc|advanced|graduate|undergraduate)")
        .expect("valid experience degree expression")
});
static DEGREE_WORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:degree|bachelor'?s?|master'?s?|mba|ph\.?\s?d|doctorate|b\.?s\.?|b\.?a\.?|m\.?s\.?|m\.?a\.?|bsc|msc|undergraduate|graduate|diploma)\b")
        .expect("valid degree word expression")
});
static CJK_EXPERIENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"经验|经历|工作年限|从业|工龄|經驗|經歷|從業|工齡")
        .expect("valid CJK experience expression")
});
static CJK_PREFERRED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"优先|加分|更佳|尤佳|为佳|優先|為佳").expect("valid CJK preferred expression")
});
static CJK_REQUIRED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"要求|必须|需要|至少|不少于|不低于|最少|任职资格|任职条件|必須|任職資格|任職條件")
        .expect("valid CJK required expression")
});
static CJK_TERM_LEAD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:合同期限?|合约期限?|服务期限?|任期|聘期|聘用期|签约期?|试用期|有效期|合約期限?|服務期限?|簽約期?|試用期)(?:为|為|是|[:：]|至少|不少于|不低于|最少|\s)*$")
        .expect("valid Chinese employment term expression")
});

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct YearsMention {
    floor: f64,
    ceiling: Option<f64>,
    kind: &'static str,
    scope: &'static str,
    #[serde(rename = "degreeAlt")]
    degree_alt: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    alternative: Option<bool>,
    quote: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct YearsRequirement {
    status: &'static str,
    min: Option<f64>,
    max: Option<f64>,
    confident: bool,
    display: String,
    mentions: Vec<YearsMention>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ExperienceBand {
    pub years: f64,
    pub stretch_years: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ExperienceAction {
    Label,
    Drop,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ExperienceFilter {
    pub band: ExperienceBand,
    pub action: ExperienceAction,
    pub concurrency: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct YearsVerdict {
    pub req: Option<YearsRequirement>,
    pub verdict: &'static str,
    pub source: Option<&'static str>,
    pub error: Option<String>,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Section {
    Required,
    Preferred,
    Unclear,
}

#[derive(Clone, Debug)]
struct LocatedMention {
    mention: YearsMention,
    at: usize,
    end: usize,
}

pub(crate) fn parse_years_requirement(input: &str) -> YearsRequirement {
    let input = truncate_utf16(input, MAX_DESCRIPTION_UTF16_UNITS);
    let text = plain_text(&input);
    let mut section = Section::Required;
    let mut mentions: Vec<YearsMention> = Vec::new();
    let mut no_experience = false;
    let mut previous_range: Option<std::ops::Range<usize>> = None;

    for (line, item) in to_lines(&text) {
        no_experience |= NO_EXPERIENCE_RE.is_match(&line);
        if let Some(heading) = heading_kind(&line, item) {
            section = heading;
            continue;
        }
        for sentence in split_sentences(&line) {
            let mut found = mentions_in(&sentence, section);
            if EQUIVALENT_RE.is_match(&sentence) {
                if found.is_empty() {
                    if let Some(range) = &previous_range {
                        for mention in &mut mentions[range.clone()] {
                            mention.alternative = Some(true);
                        }
                    }
                } else {
                    for mention in &mut found {
                        mention.mention.alternative = Some(true);
                    }
                }
            }
            if !found.is_empty() {
                let first = mentions.len();
                mentions.extend(found.into_iter().map(|value| value.mention));
                previous_range = Some(first..mentions.len());
            }
        }
    }

    summarize(mentions, no_experience)
}

pub(crate) fn classify_years(
    requirement: Option<&YearsRequirement>,
    band: ExperienceBand,
) -> &'static str {
    let Some(requirement) = requirement.filter(|value| value.status == "stated") else {
        return "unknown";
    };
    let Some(minimum) = requirement.min else {
        return "unknown";
    };
    if minimum <= band.years + band.stretch_years {
        "in"
    } else if requirement.confident {
        "out"
    } else {
        "unknown"
    }
}

pub(crate) fn format_years_segment(
    requirement: Option<&YearsRequirement>,
    verdict: &str,
) -> String {
    match requirement {
        None => "unread".to_owned(),
        Some(requirement) if verdict == "out" => {
            format!("{} above band", requirement.display)
        }
        Some(requirement) => requirement.display.clone(),
    }
}

pub(crate) fn listing_verdict(description: Option<&str>, filter: ExperienceFilter) -> YearsVerdict {
    experience_verdict(None, description, None, filter)
}

pub(crate) fn experience_verdict(
    full_text: Option<&str>,
    listing_text: Option<&str>,
    error: Option<String>,
    filter: ExperienceFilter,
) -> YearsVerdict {
    let full_text = full_text
        .map(cap_description)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let listing_text = listing_text
        .map(cap_description)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let (requirement, source) = if let Some(text) = full_text {
        (Some(parse_years_requirement(&text)), Some("ats"))
    } else if let Some(text) = listing_text {
        let mut requirement = parse_years_requirement(&text);
        // A feed description can be a teaser that omits an alternative or a
        // preferred qualifier later in the complete JD. It can label a row,
        // but cannot establish a confident out-of-band result.
        requirement.confident = false;
        (Some(requirement), Some("listing"))
    } else {
        (None, None)
    };
    let verdict = classify_years(requirement.as_ref(), filter.band);
    let label = format_years_segment(requirement.as_ref(), verdict);
    YearsVerdict {
        req: requirement,
        verdict,
        source,
        error,
        label,
    }
}

pub(crate) fn cap_description(input: &str) -> String {
    truncate_utf16(input, MAX_DESCRIPTION_UTF16_UNITS)
}

pub(crate) fn normalize_description(input: &str) -> String {
    let text = plain_text(input);
    truncate_utf16(&text, MAX_DESCRIPTION_UTF16_UNITS)
}

pub(crate) fn needs_profile_years(block: Option<&YamlValue>) -> bool {
    let Some(YamlValue::Mapping(mapping)) = block else {
        return false;
    };
    let enabled = mapping.get(YamlValue::String("enabled".to_owned()));
    let years = mapping.get(YamlValue::String("years".to_owned()));
    !matches!(enabled, Some(YamlValue::Bool(false)))
        && (enabled.is_none() || matches!(enabled, Some(YamlValue::Bool(true))))
        && years.is_none_or(YamlValue::is_null)
}

pub(crate) fn resolve_filter(
    block: Option<&YamlValue>,
    profile_years: Option<f64>,
) -> (Option<ExperienceFilter>, Option<String>) {
    let Some(block) = block.filter(|value| !value.is_null()) else {
        return (None, None);
    };
    let Some(mapping) = block.as_mapping() else {
        return (None, Some("experience_filter must be an object".to_owned()));
    };
    if matches!(
        mapping.get(YamlValue::String("enabled".to_owned())),
        Some(YamlValue::Bool(false))
    ) {
        return (None, None);
    }
    let enabled = mapping.get(YamlValue::String("enabled".to_owned()));
    if enabled.is_some_and(|value| !matches!(value, YamlValue::Bool(true))) {
        return (
            None,
            Some("experience_filter.enabled must be true or false".to_owned()),
        );
    }
    let years_value = mapping.get(YamlValue::String("years".to_owned()));
    let years = years_value
        .filter(|value| !value.is_null())
        .and_then(yaml_finite_number)
        .or_else(|| {
            if years_value.is_none_or(YamlValue::is_null) {
                profile_years
            } else {
                None
            }
        });
    let Some(years) = years.filter(|value| *value >= 0.0 && *value <= 60.0) else {
        return (
            None,
            Some("experience_filter is on but no years are set: add candidate.years_of_experience to config/profile.yml (or experience_filter.years)".to_owned()),
        );
    };
    let stretch = mapping
        .get(YamlValue::String("stretch_years".to_owned()))
        .filter(|value| !value.is_null())
        .and_then(yaml_finite_number)
        .filter(|value| *value >= 0.0)
        .unwrap_or(1.0);
    let action = if mapping
        .get(YamlValue::String("action".to_owned()))
        .and_then(YamlValue::as_str)
        == Some("drop")
    {
        ExperienceAction::Drop
    } else {
        ExperienceAction::Label
    };
    let concurrency = mapping
        .get(YamlValue::String("concurrency".to_owned()))
        .and_then(YamlValue::as_u64)
        .filter(|value| (1..=16).contains(value))
        .map_or(4, |value| value as usize);
    (
        Some(ExperienceFilter {
            band: ExperienceBand {
                years,
                stretch_years: stretch,
            },
            action,
            concurrency,
        }),
        None,
    )
}

pub(crate) fn read_candidate_years(path: &Path) -> Option<f64> {
    let bytes = fs::read(path).ok()?;
    let source = crate::storage::decode_utf8_lossy(&bytes);
    let profile = crate::profile::parse_yaml(&source).ok()?;
    let candidate = profile
        .as_mapping()?
        .get(YamlValue::String("candidate".to_owned()))?;
    let years = candidate
        .as_mapping()?
        .get(YamlValue::String("years_of_experience".to_owned()))?;
    yaml_finite_number(years)
}

fn yaml_finite_number(value: &YamlValue) -> Option<f64> {
    value.as_f64().filter(|value| value.is_finite())
}

fn summarize(mentions: Vec<YearsMention>, no_experience: bool) -> YearsRequirement {
    let gating = mentions
        .iter()
        .filter(|mention| {
            matches!(mention.kind, "required" | "unclear") && mention.scope == "overall"
        })
        .collect::<Vec<_>>();
    if gating.is_empty() && no_experience {
        return YearsRequirement {
            status: "stated",
            min: Some(0.0),
            max: None,
            confident: true,
            display: "0+".to_owned(),
            mentions,
        };
    }
    if gating.is_empty() {
        let preferred = mentions
            .iter()
            .filter(|mention| mention.kind == "preferred" && mention.scope == "overall")
            .min_by(|a, b| a.floor.total_cmp(&b.floor));
        if let Some(lowest) = preferred {
            return YearsRequirement {
                status: "preferred-only",
                min: None,
                max: None,
                confident: false,
                display: format!("pref {}", range_text(lowest.floor, lowest.ceiling)),
                mentions,
            };
        }
        let skill = mentions
            .iter()
            .filter(|mention| mention.kind == "required" && mention.scope == "skill")
            .min_by(|a, b| a.floor.total_cmp(&b.floor));
        if let Some(lowest) = skill {
            return YearsRequirement {
                status: "skill-only",
                min: None,
                max: None,
                confident: false,
                display: format!("skill {}", range_text(lowest.floor, lowest.ceiling)),
                mentions,
            };
        }
        return YearsRequirement {
            status: "none",
            min: None,
            max: None,
            confident: false,
            display: "none stated".to_owned(),
            mentions,
        };
    }

    let lowest = gating
        .iter()
        .min_by(|a, b| a.floor.total_cmp(&b.floor))
        .expect("non-empty gating requirements");
    let mut floors = gating.iter().map(|value| value.floor).collect::<Vec<_>>();
    floors.sort_by(f64::total_cmp);
    floors.dedup_by(|a, b| (*a - *b).abs() < f64::EPSILON);
    let mut display = if floors.len() > 1 {
        let values = floors
            .iter()
            .map(|value| number_text(*value))
            .collect::<Vec<_>>()
            .join("/");
        if gating.iter().all(|mention| mention.degree_alt) {
            format!("{values}+ by degree")
        } else {
            format!("{values}+")
        }
    } else {
        range_text(lowest.floor, lowest.ceiling)
    };
    let alternative = gating
        .iter()
        .any(|mention| mention.alternative == Some(true));
    let unclear = gating
        .iter()
        .any(|mention| mention.kind == "unclear" && mention.floor == lowest.floor);
    if alternative {
        display.push_str(" or equivalent");
    }
    YearsRequirement {
        status: "stated",
        min: Some(lowest.floor),
        max: lowest.ceiling,
        confident: !alternative && !unclear,
        display,
        mentions,
    }
}

fn range_text(floor: f64, ceiling: Option<f64>) -> String {
    match ceiling {
        Some(ceiling) if ceiling > floor => {
            format!("{}-{}", number_text(floor), number_text(ceiling))
        }
        _ => format!("{}+", number_text(floor)),
    }
}

fn number_text(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

fn mentions_in(sentence: &str, section: Section) -> Vec<LocatedMention> {
    let sentence = with_years_unit(sentence);
    if NOT_A_REQUIREMENT_RE.is_match(&sentence)
        || (COMPANY_VOICE_RE.is_match(&sentence) && !CANDIDATE_VOICE_RE.is_match(&sentence))
        || THIRD_PARTY_SENTENCE_RE.is_match(&sentence)
    {
        return Vec::new();
    }
    let equivalent = EQUIVALENT_RE.is_match(&sentence);
    let mut found = Vec::new();
    for captures in MENTION_RE.captures_iter(&sentence) {
        let Some(whole) = captures.get(0) else {
            continue;
        };
        let Some(first) = captures.name("a") else {
            continue;
        };
        let between = captures.name("between").is_some();
        let joiner = captures.name("joiner").map(|value| value.as_str());
        let second = captures.name("b");
        let (at, end, floor, ceiling) =
            if joiner.is_some_and(|value| value.eq_ignore_ascii_case("and")) && !between {
                let Some(second) = second else { continue };
                let floor = parse_english_number(second.as_str());
                (second.start(), whole.end(), floor, None)
            } else {
                (
                    whole.start(),
                    whole.end(),
                    parse_english_number(first.as_str()),
                    second.map(|value| parse_english_number(value.as_str())),
                )
            };
        let unit = captures
            .name("unit")
            .map(|value| value.as_str())
            .unwrap_or_default();
        let scale = if unit.to_ascii_lowercase().starts_with("mo") {
            1.0 / 12.0
        } else {
            1.0
        };
        let floor = round_tenth(floor * scale);
        let ceiling = ceiling.map(|value| round_tenth(value * scale));
        let lead = &sentence[..at];
        let trail = &sentence[end..];
        if floor > 20.0
            || is_time_window(lead)
            || is_ceiling(lead, trail)
            || THIRD_PARTY_LEAD_RE.is_match(lead)
            || THIRD_PARTY_AVERAGE_RE.is_match(lead)
            || THIRD_PARTY_OBJECT_RE.is_match(lead)
            || !is_experience_trail(trail, &sentence)
            || (scale < 1.0 && !trail.to_ascii_lowercase().trim_start().starts_with("of "))
        {
            continue;
        }
        push_mention(
            &mut found,
            &sentence,
            at,
            end,
            floor,
            ceiling.filter(|value| *value > floor),
            section,
            equivalent,
        );
    }
    for matched in SINGLE_YEAR_RE.find_iter(&sentence) {
        let at = matched.start();
        let end = matched.end();
        if found.iter().any(|value| at >= value.at && at < value.end)
            || TENS_BEFORE_YEAR_RE.is_match(&sentence[..at])
            || !SINGLE_YEAR_TRAIL_RE.is_match(&sentence[end..])
            || is_time_window(&sentence[..at])
        {
            continue;
        }
        push_mention(
            &mut found, &sentence, at, end, 1.0, None, section, equivalent,
        );
    }
    add_chinese_mentions(&mut found, &sentence, section, equivalent);
    let overall = found
        .iter()
        .filter(|mention| mention.mention.scope == "overall")
        .count();
    if overall >= 2
        && DEGREE_WORD_RE.is_match(&sentence)
        && (sentence.to_ascii_lowercase().contains("or") || sentence.contains('/'))
    {
        for mention in &mut found {
            if mention.mention.scope != "overall" {
                continue;
            }
            let mut start = mention.at.saturating_sub(45);
            while !sentence.is_char_boundary(start) {
                start -= 1;
            }
            let mut end = mention.end.saturating_add(45).min(sentence.len());
            while !sentence.is_char_boundary(end) {
                end -= 1;
            }
            if DEGREE_WORD_RE.is_match(&sentence[start..end]) {
                mention.mention.degree_alt = true;
            }
        }
    }
    if overall >= 2 {
        let overall_indices = found
            .iter()
            .enumerate()
            .filter(|(_, mention)| mention.mention.scope == "overall")
            .map(|(index, mention)| (index, mention.at))
            .collect::<Vec<_>>();
        let degree_words = [
            "本科",
            "硕士",
            "博士",
            "大专",
            "专科",
            "学士",
            "研究生",
            "碩士",
            "大專",
            "專科",
            "學士",
        ];
        let with_degree = overall_indices
            .iter()
            .filter(|(_, at)| {
                let (start, end) = clause_range(&sentence, *at);
                degree_words
                    .iter()
                    .any(|word| sentence[start..end].contains(word))
            })
            .count();
        if with_degree >= 2 {
            for (index, at) in overall_indices {
                let (start, end) = clause_range(&sentence, at);
                if degree_words
                    .iter()
                    .any(|word| sentence[start..end].contains(word))
                {
                    found[index].mention.degree_alt = true;
                }
            }
        }
    }
    found
}

fn plain_text(input: &str) -> String {
    let markup = if Regex::new(r"(?i)<[a-z!/][^<>]*>")
        .expect("valid HTML detector")
        .is_match(input)
    {
        let lists = LIST_TAG_RE.replace_all(input, "\n- ");
        let blocks = BLOCK_TAG_RE.replace_all(&lists, "\n");
        TAG_RE.replace_all(&blocks, " ").into_owned()
    } else {
        input.to_owned()
    };
    crate::portal_fix::decode_html_entities(&markup).replace(['’', '‘'], "'")
}

fn to_lines(input: &str) -> Vec<(String, bool)> {
    let mut lines = Vec::new();
    let mut marker_only = false;
    for raw_line in input.replace('\r', "").split('\n') {
        let line = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        let marker = LIST_MARKER_RE.find(&line);
        let rest = marker
            .map_or(line.as_str(), |value| &line[value.end()..])
            .trim();
        if rest.is_empty() {
            marker_only |= marker.is_some();
            continue;
        }
        lines.push((rest.to_owned(), marker.is_some() || marker_only));
        marker_only = false;
    }
    lines
}

fn heading_kind(line: &str, item: bool) -> Option<Section> {
    let is_cjk = line
        .chars()
        .any(|character| ('\u{4e00}'..='\u{9fff}').contains(&character));
    if is_cjk {
        let normalized = line.replace('：', ":");
        let bare = normalized.trim_end_matches(':').trim();
        if bare.chars().count() <= 12
            && !bare.chars().any(|character| character.is_ascii_digit())
            && !CJK_EXPERIENCE_RE.is_match(bare)
            && (!item || line.trim_end().ends_with([':', '：']))
        {
            if CJK_PREFERRED_RE.is_match(bare) {
                return Some(Section::Preferred);
            }
            if CJK_REQUIRED_RE.is_match(bare) {
                return Some(Section::Required);
            }
        }
        let colon = line.trim_end().ends_with([':', '：']);
        if colon {
            return Some(Section::Unclear);
        }
        return None;
    }

    let normalized = line.replace(['（', '）'], "(");
    let bare = Regex::new(r"\s*\([^)]*\)\s*")
        .expect("valid parenthetical expression")
        .replace_all(&normalized, " ")
        .trim()
        .to_owned();
    let has_figure = MENTION_RE.is_match(&bare)
        || ZH_MENTION_RE.is_match(&bare)
        || YEARS_LABEL_RE.is_match(&bare)
        || bare.chars().any(|character| character.is_ascii_digit());
    let colon = bare.ends_with(':');
    let lower = bare.to_ascii_lowercase();
    if bare.chars().count() <= 120
        && !has_figure
        && PREFERRED_HEADING_RE.is_match(&bare)
        && (colon || lower.ends_with("following") || lower.ends_with("following things"))
    {
        return Some(Section::Preferred);
    }
    if bare.chars().count() > 60 || has_figure {
        return None;
    }
    let words = bare.split_whitespace().count();
    if !colon && (words > 6 || bare.ends_with(['.', '!', '?'])) {
        return None;
    }
    let known = if PREFERRED_HEADING_RE.is_match(&bare) {
        Some(Section::Preferred)
    } else if REQUIRED_HEADING_RE.is_match(&bare) && !lower.starts_with("additional ") {
        Some(Section::Required)
    } else {
        None
    };
    if has_figure && known.is_none() {
        return None;
    }
    if known == Some(Section::Required)
        && ((item && !colon)
            || lower.starts_with("experience in ")
            || lower.starts_with("experience with ")
            || lower.starts_with("experience of ")
            || lower == "experience in:"
            || lower == "experience with:"
            || lower == "experience of:")
    {
        return None;
    }
    Some(known.unwrap_or(Section::Unclear))
}

fn split_sentences(line: &str) -> Vec<String> {
    let chars = line.char_indices().collect::<Vec<_>>();
    let mut result = Vec::new();
    let mut start = 0;
    for (index, character) in chars.iter().copied() {
        let end = index + character.len_utf8();
        let is_cjk_stop = matches!(character, '。' | '！' | '？' | '；');
        let punctuation = matches!(character, '.' | '!' | '?' | ';') || is_cjk_stop;
        if !punctuation {
            continue;
        }
        let next = &line[end..];
        if !is_cjk_stop && character != ';' && !next.chars().next().is_some_and(char::is_whitespace)
        {
            continue;
        }
        if character == '.' && is_abbreviation(&line[start..end]) {
            continue;
        }
        let sentence = line[start..end].trim();
        if !sentence.is_empty() {
            result.push(sentence.to_owned());
        }
        start = end;
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        result.push(tail.to_owned());
    }
    if result.is_empty() && !line.trim().is_empty() {
        result.push(line.trim().to_owned());
    }
    result
}

fn is_abbreviation(sentence: &str) -> bool {
    let tail = sentence
        .trim()
        .rsplit_once(char::is_whitespace)
        .map_or(sentence, |(_, word)| word)
        .to_ascii_lowercase();
    matches!(
        tail.as_str(),
        "e.g."
            | "i.e."
            | "u.s."
            | "b.s."
            | "b.a."
            | "m.s."
            | "m.a."
            | "ph.d."
            | "approx."
            | "est."
            | "min."
            | "max."
    )
}

fn with_years_unit(sentence: &str) -> String {
    YEARS_LABEL_RE
        .replace_all(sentence, |captures: &regex::Captures<'_>| {
            let matched = captures.get(0).expect("label match");
            let following = sentence[matched.end()..].trim_start().to_ascii_lowercase();
            if following.starts_with("years")
                || following.starts_with("year")
                || following.starts_with("yrs")
                || following.starts_with("months")
                || following.starts_with("month")
                || following
                    .chars()
                    .next()
                    .is_some_and(|character| character.is_ascii_digit())
            {
                matched.as_str().to_owned()
            } else {
                let raw = matched.as_str();
                let trimmed = raw.trim_end();
                let trailing_space = &raw[trimmed.len()..];
                format!("{trimmed} years{trailing_space}")
            }
        })
        .into_owned()
}

fn parse_english_number(raw: &str) -> f64 {
    let raw = raw.to_ascii_lowercase();
    if let Ok(value) = raw.parse::<f64>() {
        return value;
    }
    let normalized = raw.replace(['–', '—'], "-").replace('-', " ");
    let words = normalized.split_whitespace().collect::<Vec<_>>();
    let units = [
        ("zero", 0.0),
        ("one", 1.0),
        ("two", 2.0),
        ("three", 3.0),
        ("four", 4.0),
        ("five", 5.0),
        ("six", 6.0),
        ("seven", 7.0),
        ("eight", 8.0),
        ("nine", 9.0),
        ("ten", 10.0),
        ("eleven", 11.0),
        ("twelve", 12.0),
        ("thirteen", 13.0),
        ("fourteen", 14.0),
        ("fifteen", 15.0),
        ("sixteen", 16.0),
        ("seventeen", 17.0),
        ("eighteen", 18.0),
        ("nineteen", 19.0),
        ("twenty", 20.0),
        ("thirty", 30.0),
        ("forty", 40.0),
        ("fifty", 50.0),
        ("sixty", 60.0),
        ("seventy", 70.0),
        ("eighty", 80.0),
        ("ninety", 90.0),
    ];
    let value = |word: &str| {
        units
            .iter()
            .find(|(name, _)| *name == word)
            .map(|(_, value)| *value)
    };
    if words.len() == 2 {
        return value(words[0])
            .zip(value(words[1]))
            .map_or(f64::NAN, |(tens, unit)| {
                if tens >= 20.0 && unit < 10.0 {
                    tens + unit
                } else {
                    f64::NAN
                }
            });
    }
    words
        .first()
        .and_then(|word| value(word))
        .unwrap_or(f64::NAN)
}

fn round_tenth(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn is_time_window(lead: &str) -> bool {
    let lead = lead.to_ascii_lowercase();
    [
        "within ",
        "after ",
        "every ",
        "per ",
        "ago ",
        "the first ",
        "the next ",
        "the last ",
        "the past ",
        "first ",
        "next ",
        "last ",
        "past ",
        "in the ",
        "for the ",
        "over the ",
        "up to the ",
        "aged ",
        "age of ",
    ]
    .iter()
    .any(|value| lead.ends_with(value))
}

fn is_ceiling(lead: &str, trail: &str) -> bool {
    let lead = lead.to_ascii_lowercase();
    let trail = trail.to_ascii_lowercase();
    [
        "up to ",
        "less than ",
        "fewer than ",
        "no more than ",
        "not more than ",
        "under ",
        "at most ",
        "maximum of ",
        "max ",
        "maximum ",
    ]
    .iter()
    .any(|value| lead.ends_with(value))
        || CEILING_TRAIL_RE.is_match(&trail)
}

fn is_experience_trail(trail: &str, sentence: &str) -> bool {
    let trail = trail.to_ascii_lowercase();
    let trail = trail.trim_start();
    let allowed = [
        "-",
        "—",
        "–",
        "of ",
        "in ",
        "as ",
        "at ",
        "on ",
        "within ",
        "across ",
        "working",
        "leading",
        "managing",
        "building",
        "doing",
        "designing",
        "developing",
        "running",
        "owning",
        "delivering",
        "supporting",
        "selling",
        "practicing",
        "practising",
        "teaching",
        "serving",
        "consulting",
        "operating",
        "experience",
        "exp",
        "professional",
        "relevant",
        "related",
        "direct",
        "hands",
        "industry",
        "work",
        "progressive",
        "combined",
        "total",
        "post",
        "full-time",
        "full time",
        "practical",
        "prior",
        "previous",
        "demonstrated",
        "proven",
        "minimum",
        "min",
        "or more",
        "or greater",
        "or longer",
        "plus",
        "(",
        ")",
        ",",
        ";",
        ":",
        ".",
        "and ",
        "with ",
        "using ",
        "required",
        "preferred",
    ];
    if trail.is_empty() {
        return sentence.to_ascii_lowercase().contains("experience");
    }
    if allowed.iter().any(|prefix| trail.starts_with(prefix)) {
        return true;
    }
    let lead = trail
        .split(|character: char| {
            !character.is_alphanumeric() && character != '/' && character != '&' && character != '-'
        })
        .take(5)
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(position) = lead.find("experience") {
        return lead[..position].split_whitespace().count() <= 3;
    }
    sentence.to_ascii_lowercase().contains("experience")
        && (trail.starts_with('.') || trail.starts_with(',') || trail.starts_with(';'))
}

fn has_figure(text: &str) -> bool {
    FIGURE_RE.find_iter(text).any(|matched| {
        let trailing = text.get(matched.end()..).unwrap_or_default().trim_start();
        if let Some(after_hyphen) = trailing.strip_prefix('-') {
            let after_hyphen = after_hyphen.trim_start();
            if after_hyphen.chars().next().is_some_and(char::is_alphabetic)
                && !after_hyphen.to_ascii_lowercase().starts_with("year")
            {
                return false;
            }
        }
        true
    })
}

#[allow(clippy::too_many_arguments)]
fn push_mention(
    found: &mut Vec<LocatedMention>,
    sentence: &str,
    at: usize,
    end: usize,
    floor: f64,
    ceiling: Option<f64>,
    section: Section,
    equivalent: bool,
) {
    if !floor.is_finite() || found.iter().any(|value| at >= value.at && at < value.end) {
        return;
    }
    let lead = &sentence[..at];
    let trail = &sentence[end..];
    let lead_lower = lead.to_ascii_lowercase();
    let trail_lower = trail.to_ascii_lowercase();
    let degree_substitute = [
        "degree or",
        "bachelor or",
        "diploma or",
        "b.s. or",
        "b.a. or",
    ]
    .iter()
    .any(|phrase| lead_lower.ends_with(phrase))
        || [
            "in lieu of",
            "instead of",
            "in place of",
            "substitute",
            "equivalent experience",
        ]
        .iter()
        .any(|phrase| trail_lower.contains(phrase));
    let scope = if degree_substitute {
        "degree-substitute"
    } else if SKILL_TRAIL_RE.is_match(trail) && !DEGREE_TRAIL_RE.is_match(trail) {
        "skill"
    } else if [
        "including",
        "incl.",
        "of which",
        "of those",
        "of this",
        "within that",
        "with at least",
    ]
    .iter()
    .any(|phrase| lead_lower.trim_end().ends_with(phrase))
        && found.iter().any(|value| value.mention.scope == "overall")
    {
        "sub"
    } else {
        "overall"
    };
    let kind = mention_kind(sentence, at, section);
    let quote = truncate_chars(sentence.trim(), 220);
    found.push(LocatedMention {
        mention: YearsMention {
            floor,
            ceiling,
            kind,
            scope,
            degree_alt: false,
            alternative: equivalent.then_some(true),
            quote,
        },
        at,
        end,
    });
}

fn mention_kind(sentence: &str, at: usize, section: Section) -> &'static str {
    if let Some(trailing) = TRAILING_PREFERRED_RE.find(sentence) {
        let own_clause = clause_range(sentence, at);
        let trailing_clause = clause_range(sentence, trailing.start());
        let foreign_preferred = trailing_clause != own_clause
            && has_figure(&sentence[trailing_clause.0..trailing_clause.1]);
        if !foreign_preferred {
            return "preferred";
        }
    }
    let mut cues = Vec::new();
    for captures in PREFERRED_CUE_RE.find_iter(sentence) {
        cues.push((captures.start(), "preferred"));
    }
    for captures in REQUIRED_CUE_RE.find_iter(sentence) {
        cues.push((captures.start(), "required"));
    }
    let (own_start, own_end) = clause_range(sentence, at);
    let own_cues = cues
        .iter()
        .filter(|(position, _)| *position >= own_start && *position < own_end)
        .collect::<Vec<_>>();
    if !own_cues.is_empty() && own_cues.iter().all(|(_, kind)| *kind == own_cues[0].1) {
        return own_cues[0].1;
    }

    let useful = cues
        .into_iter()
        .filter(|(position, kind)| {
            if *kind != "preferred" {
                return true;
            }
            let (start, end) = clause_range(sentence, *position);
            if start == own_start && end == own_end {
                return true;
            }
            if has_figure(&sentence[start..end]) {
                start == own_start && end == own_end
            } else {
                true
            }
        })
        .collect::<Vec<_>>();
    if let Some((_, kind)) = useful
        .iter()
        .filter(|(position, _)| *position < at)
        .max_by_key(|(position, _)| *position)
    {
        return kind;
    }
    if let Some((_, kind)) = useful.iter().min_by_key(|(position, _)| *position) {
        return kind;
    }
    match section {
        Section::Required => "required",
        Section::Preferred => "preferred",
        Section::Unclear if CANDIDATE_HAS_RE.is_match(sentence) => "required",
        Section::Unclear => "unclear",
    }
}

fn clause_range(sentence: &str, at: usize) -> (usize, usize) {
    let mut start = 0;
    let mut end = sentence.len();
    let mut skip_until = 0;
    for (index, character) in sentence.char_indices() {
        if index < skip_until {
            continue;
        }
        if character == '(' {
            let after_open = index + character.len_utf8();
            if let Some(close_offset) = sentence[after_open..].find(')') {
                let close = after_open + close_offset;
                let content = sentence[after_open..close].trim();
                if !content.is_empty()
                    && content
                        .trim_end_matches('+')
                        .chars()
                        .all(|value| value.is_ascii_digit() || value.is_whitespace())
                {
                    skip_until = close + 1;
                    continue;
                }
            }
        }
        if !matches!(character, ',' | ';' | '，' | '；' | '。' | '(' | ')') {
            continue;
        }
        let next = index + character.len_utf8();
        if index < at {
            start = next;
        } else {
            end = index;
            break;
        }
    }
    (start, end)
}

fn add_chinese_mentions(
    found: &mut Vec<LocatedMention>,
    sentence: &str,
    section: Section,
    equivalent: bool,
) {
    if !sentence.contains('年') || !CJK_EXPERIENCE_RE.is_match(sentence) {
        return;
    }
    for captures in ZH_MENTION_RE.captures_iter(sentence) {
        let Some(matched) = captures.get(0) else {
            continue;
        };
        let at = matched.start();
        let end = matched.end();
        if found.iter().any(|value| at >= value.at && at < value.end) {
            continue;
        }
        let before = &sentence[..at];
        if before.chars().next_back().is_some_and(|character| {
            character.is_ascii_digit()
                || matches!(
                    character,
                    '.' | '一'
                        | '二'
                        | '两'
                        | '三'
                        | '四'
                        | '五'
                        | '六'
                        | '七'
                        | '八'
                        | '九'
                        | '十'
                        | '百'
                        | '千'
                        | '万'
                        | '第'
                )
        }) {
            continue;
        }
        let after = &sentence[end..];
        if after.chars().next().is_some_and(|character| {
            matches!(
                character,
                '级' | '代'
                    | '度'
                    | '前'
                    | '来'
                    | '薪'
                    | '终'
                    | '假'
                    | '龄'
                    | '份'
                    | '期'
                    | '内'
                    | '制'
            )
        }) || (after.starts_with('后')
            && !after.starts_with("后端")
            && !after.starts_with("后台"))
        {
            continue;
        }
        let lead = before.trim_end();
        let trail = after.trim_start();
        let (clause_start, clause_end) = clause_range(sentence, at);
        let clause = &sentence[clause_start..clause_end];
        if ["近", "过去", "未来", "今后", "此前", "每", "過去", "未來"]
            .iter()
            .any(|word| lead.ends_with(word))
            || ["不超过", "不多于", "小于", "最多", "不满", "未满", "不足"]
                .iter()
                .any(|word| lead.ends_with(word))
            || (lead.ends_with("少于") && !lead.ends_with("不少于"))
            || (lead.ends_with("低于") && !lead.ends_with("不低于"))
            || ["以下", "以内", "之内"]
                .iter()
                .any(|word| trail.starts_with(word))
            || CJK_TERM_LEAD_RE.is_match(lead)
            || ((clause.contains("成立") || clause.contains("创立") || clause.contains("創立"))
                && !clause.contains("候选")
                && !clause.contains("要求"))
            || (["团队拥有", "團隊擁有", "团队成员平均", "團隊成員平均"]
                .iter()
                .any(|phrase| clause.contains(phrase))
                && !clause.contains("候选")
                && !clause.contains("要求"))
        {
            continue;
        }
        let floor = captures
            .get(1)
            .map(|value| parse_chinese_number(value.as_str()))
            .unwrap_or(f64::NAN);
        let ceiling = captures
            .get(3)
            .map(|value| parse_chinese_number(value.as_str()));
        if !floor.is_finite() || floor > 20.0 {
            continue;
        }
        let kind = chinese_mention_kind(sentence, at, section);
        let scope = if ["本科", "硕士", "博士", "大专", "专科", "学士", "研究生"]
            .iter()
            .any(|word| lead.contains(word))
            && lead.contains('或')
        {
            "degree-substitute"
        } else if ["其中", "包括", "包含"]
            .iter()
            .any(|word| lead.ends_with(word))
            && found.iter().any(|value| value.mention.scope == "overall")
        {
            "sub"
        } else {
            "overall"
        };
        let _ = scope;
        let mut mention = YearsMention {
            floor,
            ceiling: ceiling.filter(|value| *value > floor),
            kind,
            scope,
            degree_alt: false,
            alternative: equivalent.then_some(true),
            quote: truncate_chars(sentence.trim(), 220),
        };
        if mention.scope == "degree-substitute" {
            mention.degree_alt = false;
        }
        found.push(LocatedMention { mention, at, end });
    }
}

fn parse_chinese_number(raw: &str) -> f64 {
    if let Ok(number) = raw.parse::<f64>() {
        return number;
    }
    if raw == "十" {
        return 10.0;
    }
    let Some(ten) = raw.chars().position(|character| character == '十') else {
        return if raw.chars().count() == 1 {
            chinese_digit(raw.chars().next().unwrap_or_default())
        } else {
            f64::NAN
        };
    };
    let digits = raw.chars().collect::<Vec<_>>();
    if ten > 1 || digits.len().saturating_sub(ten) > 2 {
        return f64::NAN;
    }
    let tens = if ten == 0 {
        1.0
    } else {
        chinese_digit(digits[0])
    };
    let units = digits
        .get(ten + 1)
        .map_or(0.0, |character| chinese_digit(*character));
    tens * 10.0 + units
}

fn chinese_mention_kind(sentence: &str, at: usize, section: Section) -> &'static str {
    let (start, end) = clause_range(sentence, at);
    let clause = &sentence[start..end];
    if CJK_PREFERRED_RE.is_match(clause) {
        return "preferred";
    }
    if CJK_REQUIRED_RE.is_match(clause) {
        return "required";
    }
    let next = sentence
        .get(end..)
        .unwrap_or_default()
        .trim_start_matches(|character: char| {
            matches!(character, ',' | ';' | '，' | '；' | ':' | '：')
        })
        .trim_start();
    if next.starts_with("优先") || next.starts_with("優先") || next.starts_with("加分") {
        return "preferred";
    }
    mention_kind(sentence, at, section)
}

fn chinese_digit(character: char) -> f64 {
    match character {
        '一' => 1.0,
        '二' | '两' => 2.0,
        '三' => 3.0,
        '四' => 4.0,
        '五' => 5.0,
        '六' => 6.0,
        '七' => 7.0,
        '八' => 8.0,
        '九' => 9.0,
        _ => f64::NAN,
    }
}

fn truncate_utf16(input: &str, maximum: usize) -> String {
    let mut units = 0;
    let mut end = input.len();
    for (index, character) in input.char_indices() {
        let next = units + character.len_utf16();
        if next > maximum {
            end = index;
            break;
        }
        units = next;
    }
    input[..end].to_owned()
}

fn truncate_chars(input: &str, maximum: usize) -> String {
    if input.chars().count() <= maximum {
        return input.to_owned();
    }
    let end = input
        .char_indices()
        .nth(maximum.saturating_sub(3))
        .map_or(input.len(), |(index, _)| index);
    format!("{}...", &input[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct LegacyParityFixture {
        parse_cases: Vec<LegacyParseCase>,
        digit_sentence_cases: Vec<LegacyParseCase>,
        never_out: Vec<String>,
        chinese_cases: Vec<LegacyParseCase>,
        chinese_not_a_bar: Vec<String>,
    }

    #[derive(Deserialize)]
    struct LegacyParseCase {
        text: String,
        status: String,
        min: Option<f64>,
        max: Option<f64>,
        confident: bool,
        display: String,
    }

    #[test]
    fn ac_231_listing_requirement_vectors_match_legacy() {
        let fixture: LegacyParityFixture =
            serde_json::from_str(include_str!("../tests/fixtures/jd-years-legacy.json"))
                .expect("legacy JD years parity fixture parses");
        let LegacyParityFixture {
            parse_cases,
            digit_sentence_cases,
            never_out,
            chinese_cases,
            chinese_not_a_bar,
        } = fixture;
        assert_eq!(parse_cases.len(), 114, "legacy parser vector count drifted");
        assert_eq!(
            digit_sentence_cases.len(),
            8,
            "digit-sentence vector count drifted"
        );
        assert_eq!(
            never_out.len(),
            23,
            "legacy false-drop vector count drifted"
        );
        assert_eq!(
            chinese_cases.len(),
            39,
            "Chinese parser vector count drifted"
        );
        assert_eq!(
            chinese_not_a_bar.len(),
            22,
            "Chinese no-bar vector count drifted"
        );

        let mut mismatches = Vec::new();
        for case in parse_cases
            .into_iter()
            .chain(digit_sentence_cases)
            .chain(chinese_cases)
        {
            let actual = parse_years_requirement(&case.text);
            let actual_tuple = (
                actual.status,
                actual.min,
                actual.max,
                actual.confident,
                actual.display.as_str(),
            );
            let expected_tuple = (
                case.status.as_str(),
                case.min,
                case.max,
                case.confident,
                case.display.as_str(),
            );
            if actual_tuple != expected_tuple {
                mismatches.push(format!(
                    "{:?}: expected {:?}, got {:?}; transformed={:?}; mentions={:?}",
                    case.text,
                    expected_tuple,
                    actual_tuple,
                    with_years_unit(&case.text),
                    actual.mentions
                ));
            }
        }
        assert!(
            mismatches.is_empty(),
            "legacy parser mismatches:\n{}",
            mismatches.join("\n")
        );

        let band = ExperienceBand {
            years: 3.0,
            stretch_years: 1.0,
        };
        let mut false_drops = Vec::new();
        for text in never_out {
            let requirement = parse_years_requirement(&text);
            if classify_years(Some(&requirement), band) == "out" {
                false_drops.push(text);
            }
        }
        assert!(
            false_drops.is_empty(),
            "legacy false-drop vectors rejected:\n{}",
            false_drops.join("\n")
        );

        let mut chinese_false_bars = Vec::new();
        for text in chinese_not_a_bar {
            let requirement = parse_years_requirement(&text);
            if requirement.status != "none" || !requirement.mentions.is_empty() {
                chinese_false_bars.push(format!(
                    "{text:?}: expected none/no mentions, got {} with {} mention(s)",
                    requirement.status,
                    requirement.mentions.len()
                ));
            }
        }
        assert!(
            chinese_false_bars.is_empty(),
            "legacy Chinese no-bar vectors were parsed as requirements:\n{}",
            chinese_false_bars.join("\n")
        );
    }

    #[test]
    fn ac_231_listing_band_verdict_never_drops_an_uncertain_listing() {
        let requirement = YearsRequirement {
            status: "stated",
            min: Some(8.0),
            max: None,
            confident: false,
            display: "8+".to_owned(),
            mentions: Vec::new(),
        };
        let band = ExperienceBand {
            years: 3.0,
            stretch_years: 1.0,
        };
        assert_eq!(classify_years(Some(&requirement), band), "unknown");
        assert_eq!(format_years_segment(Some(&requirement), "unknown"), "8+");
        assert_eq!(format_years_segment(None, "unknown"), "unread");
    }
}
