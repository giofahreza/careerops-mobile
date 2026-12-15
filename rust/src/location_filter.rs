use std::{collections::HashSet, sync::OnceLock};

use regex::Regex;
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::char::is_combining_mark;
use url::Url;

use crate::{
    location_normalize::normalize_location,
    workplace_policy::{self, WorkplacePolicy},
};

const US_STATES: &[(&str, &str)] = &[
    ("alabama", "AL"),
    ("alaska", "AK"),
    ("arizona", "AZ"),
    ("arkansas", "AR"),
    ("california", "CA"),
    ("colorado", "CO"),
    ("connecticut", "CT"),
    ("delaware", "DE"),
    ("district of columbia", "DC"),
    ("florida", "FL"),
    ("georgia", "GA"),
    ("hawaii", "HI"),
    ("idaho", "ID"),
    ("illinois", "IL"),
    ("indiana", "IN"),
    ("iowa", "IA"),
    ("kansas", "KS"),
    ("kentucky", "KY"),
    ("louisiana", "LA"),
    ("maine", "ME"),
    ("maryland", "MD"),
    ("massachusetts", "MA"),
    ("michigan", "MI"),
    ("minnesota", "MN"),
    ("mississippi", "MS"),
    ("missouri", "MO"),
    ("montana", "MT"),
    ("nebraska", "NE"),
    ("nevada", "NV"),
    ("new hampshire", "NH"),
    ("new jersey", "NJ"),
    ("new mexico", "NM"),
    ("new york", "NY"),
    ("north carolina", "NC"),
    ("north dakota", "ND"),
    ("ohio", "OH"),
    ("oklahoma", "OK"),
    ("oregon", "OR"),
    ("pennsylvania", "PA"),
    ("rhode island", "RI"),
    ("south carolina", "SC"),
    ("south dakota", "SD"),
    ("tennessee", "TN"),
    ("texas", "TX"),
    ("utah", "UT"),
    ("vermont", "VT"),
    ("virginia", "VA"),
    ("washington", "WA"),
    ("west virginia", "WV"),
    ("wisconsin", "WI"),
    ("wyoming", "WY"),
];

const US_COUNTRY_ALWAYS_ALLOW: &[&str] = &["united states", "usa", "u.s.", "u.s.a."];
const US_STATE_NAMES_ALSO_COUNTRIES: &[&str] = &["georgia"];
const GENERIC_REMOTE_ALLOW: &[&str] = &[
    "remote",
    "remote work",
    "work from home",
    "anywhere",
    "distributed",
];
const WORLDWIDE_LABELS: &[&str] = &["worldwide", "anywhere in the world", "remote (worldwide)"];
const REGION_KEYWORDS: &[&str] = &[
    "eu",
    "european union",
    "europe",
    "emea",
    "apac",
    "asia",
    "africa",
    "latam",
    "north america",
    "south america",
    "latin america",
    "worldwide",
    "global",
    "international",
];
const NORTH_AMERICA: &[&str] = &["CA", "US"];
const PLACE_ALIASES: &[(&str, &str)] = &[
    ("TW", "taiwan"),
    ("KR", "korea"),
    ("RU", "russia"),
    ("VN", "vietnam"),
    ("GB", "scotland"),
    ("GB", "wales"),
    ("CA", "toronto"),
    ("CA", "vancouver"),
    ("CA", "montreal"),
    ("CA", "ottawa"),
    ("CA", "calgary"),
    ("IN", "bangalore"),
    ("IN", "bengaluru"),
    ("IN", "hyderabad"),
    ("IN", "mumbai"),
    ("IN", "pune"),
    ("IN", "delhi"),
    ("IN", "gurgaon"),
    ("IN", "gurugram"),
    ("IN", "chennai"),
    ("IN", "noida"),
    ("IN", "kolkata"),
    ("JP", "tokyo"),
    ("AU", "sydney"),
    ("AU", "melbourne"),
    ("NL", "amsterdam"),
    ("ES", "madrid"),
    ("PL", "warsaw"),
    ("PL", "krakow"),
    ("PH", "manila"),
    ("CN", "shanghai"),
    ("CN", "beijing"),
    ("CN", "shenzhen"),
    ("KR", "seoul"),
    ("IL", "tel aviv"),
    ("MX", "mexico city"),
    ("BR", "sao paulo"),
    ("AR", "buenos aires"),
    ("AE", "dubai"),
    ("CH", "zurich"),
    ("DE", "munich"),
    ("SE", "stockholm"),
    ("PT", "lisbon"),
    ("CZ", "prague"),
    ("HU", "budapest"),
    ("RO", "bucharest"),
    ("MY", "kuala lumpur"),
    ("ID", "jakarta"),
    ("TH", "bangkok"),
];
const AMBIGUOUS_CITIES: &[(&[&str], &str)] = &[
    (&["GB"], "london"),
    (&["FR"], "paris"),
    (&["IE"], "dublin"),
    (&["DE"], "berlin"),
    (&["GB"], "manchester"),
    (&["GB"], "birmingham"),
    (&["GB"], "cambridge"),
    (&["AU"], "perth"),
    (&["AU", "CA"], "victoria"),
    (&["AT"], "vienna"),
    (&["IT"], "rome"),
    (&["RU"], "moscow"),
    (&["PE"], "lima"),
    (&["EG"], "cairo"),
    (&["GR"], "athens"),
];

#[derive(Clone, Debug)]
enum Matcher {
    Text {
        value: String,
        case_sensitive: bool,
        skip_dc_city: bool,
    },
    DistrictOfColumbia,
    UsStateAbbreviation(String),
}

pub(crate) struct LocationFilter {
    always_allow: Vec<Matcher>,
    allow: Vec<Matcher>,
    block: Vec<Matcher>,
    block_hard: Vec<Matcher>,
    generic_remote_allow: HashSet<usize>,
    home_countries: HashSet<String>,
    country_only_allow: bool,
    strict: bool,
    remote_title_fallback: bool,
    workplace_policy: Option<WorkplacePolicy>,
}

impl LocationFilter {
    pub(crate) fn parse(
        value: Option<&YamlValue>,
        workplace_policy: Option<WorkplacePolicy>,
    ) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(None);
        };
        let Some(config) = value.as_mapping() else {
            return Err("location_filter must be an object".to_owned());
        };
        validate_workplace_policy_keywords(config.get(key("workplace_policy")))?;

        let always_keywords = parse_keyword_list(
            config.get(key("always_allow")),
            "location_filter.always_allow",
        )?;
        let allow_keywords = parse_keyword_list(config.get(key("allow")), "location_filter.allow")?;
        let block_keywords = parse_keyword_list(config.get(key("block")), "location_filter.block")?;
        let block_hard_keywords =
            parse_keyword_list(config.get(key("block_hard")), "location_filter.block_hard")?;
        let strict =
            optional_bool(config.get(key("strict")), "location_filter.strict")?.unwrap_or(false);
        let remote_title_fallback = optional_bool(
            config.get(key("remote_title_fallback")),
            "location_filter.remote_title_fallback",
        )?
        .unwrap_or(true);

        let always_allow = compile_keyword_list(&always_keywords, true);
        let mut allow = compile_keyword_list(&allow_keywords, true);
        let block = compile_keyword_list(&block_keywords, false);
        let block_hard = compile_keyword_list(&block_hard_keywords, false);

        let normalized_always = always_keywords
            .iter()
            .map(|value| fold_spaces(value))
            .collect::<Vec<_>>();
        let normalized_allow = allow_keywords
            .iter()
            .map(|value| fold_spaces(value))
            .collect::<Vec<_>>();
        let us_expansion = normalized_always
            .iter()
            .any(|value| US_COUNTRY_ALWAYS_ALLOW.contains(&value.as_str()));
        let mut always_allow = always_allow;
        if us_expansion {
            always_allow.extend(us_state_always_allow_matchers());
        }
        if us_expansion && !allow.is_empty() {
            // Georgia is both a country and a US state. It belongs in the
            // ordinary allow tier so a block of the country still wins.
            allow.extend(
                US_STATE_NAMES_ALSO_COUNTRIES
                    .iter()
                    .map(|name| Matcher::Text {
                        value: (*name).to_owned(),
                        case_sensitive: false,
                        skip_dc_city: false,
                    }),
            );
        }

        let country_only_allow = !allow_keywords.is_empty()
            && normalized_always
                .iter()
                .chain(normalized_allow.iter())
                .all(|keyword| workplace_policy::is_country_keyword(keyword));
        let generic_remote_allow = allow_keywords
            .iter()
            .enumerate()
            .filter_map(|(index, _)| {
                GENERIC_REMOTE_ALLOW
                    .contains(&normalized_allow[index].as_str())
                    .then_some(index)
            })
            .collect();
        let mut home_countries = home_country_codes(&normalized_always);
        home_countries.extend(home_country_codes(&normalized_allow));
        if normalized_always
            .iter()
            .chain(normalized_allow.iter())
            .any(|keyword| REGION_KEYWORDS.contains(&keyword.as_str()))
        {
            home_countries.clear();
        }
        let strict = strict && (!allow.is_empty() || !block.is_empty() || !block_hard.is_empty());

        Ok(Some(Self {
            always_allow,
            allow,
            block,
            block_hard,
            generic_remote_allow,
            home_countries,
            country_only_allow,
            strict,
            remote_title_fallback,
            workplace_policy,
        }))
    }

    pub(crate) fn keeps(
        &self,
        location: &str,
        url: &str,
        title: &str,
        evidence: Option<&JsonValue>,
    ) -> bool {
        if self
            .workplace_policy
            .as_ref()
            .is_some_and(|policy| !policy.eligible_with_evidence(location, title, evidence))
        {
            return false;
        }

        let original = collapse_whitespace(location);
        let lower = original.to_lowercase();
        let hint = location_hint_from_url(url);
        if lower.is_empty() && hint.is_empty() {
            return !self.strict;
        }

        let matches = |matcher: &Matcher| {
            (!lower.is_empty() && matcher.matches(&lower, Some(&original), None))
                || (!hint.is_empty() && matcher.matches(&hint, None, Some(&lower)))
        };

        if self.block_hard.iter().any(matches) {
            return false;
        }
        if self.always_allow.iter().any(matches) {
            return true;
        }
        if self.block.iter().any(matches) {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }

        let allow_hits = self
            .allow
            .iter()
            .enumerate()
            .filter_map(|(index, matcher)| matches(matcher).then_some(index))
            .collect::<Vec<_>>();
        if allow_hits
            .iter()
            .any(|index| !self.generic_remote_allow.contains(index))
        {
            return true;
        }
        if self.matches_metro(&original) {
            return true;
        }
        if !allow_hits.is_empty() {
            return !self.outside_home(&lower, &hint);
        }

        if !self.strict && self.country_only_allow && WORLDWIDE_LABELS.contains(&lower.as_str()) {
            return true;
        }
        if self.outside_home(&lower, &hint) {
            return false;
        }
        self.remote_title_fallback && title_signals_remote(title)
    }

    fn outside_home(&self, location: &str, hint: &str) -> bool {
        if self.home_countries.is_empty() {
            return false;
        }
        let text = if hint.is_empty() {
            location.to_owned()
        } else {
            format!("{location}; {hint}")
        };
        names_place_outside_home(&text, &self.home_countries)
    }

    fn matches_metro(&self, location: &str) -> bool {
        let metro = normalize_location(location).metro;
        metro.split("; ").any(|name| {
            let Some((_, code)) = name.rsplit_once(", ") else {
                return false;
            };
            let state_name = US_STATES
                .iter()
                .find(|(_, abbreviation)| abbreviation.eq_ignore_ascii_case(code))
                .map(|(name, _)| *name)
                .unwrap_or_default();
            self.always_allow
                .iter()
                .chain(self.allow.iter())
                .any(|matcher| {
                    matcher.matches(&name.to_lowercase(), Some(name), None)
                        && !matcher.matches(&code.to_lowercase(), Some(code), None)
                        && !matcher.matches(state_name, Some(state_name), None)
                        && !matcher.matches(
                            &format!(", {}", code.to_lowercase()),
                            Some(&format!(", {code}")),
                            None,
                        )
                })
        })
    }
}

impl Matcher {
    fn matches(&self, lower: &str, original: Option<&str>, display: Option<&str>) -> bool {
        match self {
            Self::Text {
                value,
                case_sensitive,
                skip_dc_city,
            } => {
                if *case_sensitive {
                    return original.is_some_and(|text| word_match(text, value));
                }
                let mut candidate = lower.to_owned();
                if *skip_dc_city {
                    if display.is_some_and(contains_dc_city)
                        && is_leading_washington_hint(&candidate)
                    {
                        candidate = candidate.replacen("washington", "district of columbia", 1);
                    }
                    candidate = remove_dc_city(&candidate);
                }
                word_match(&candidate, value)
            }
            Self::DistrictOfColumbia => contains_dc_token(lower),
            Self::UsStateAbbreviation(abbreviation) => {
                state_abbreviation_match(lower, abbreviation)
            }
        }
    }
}

fn parse_keyword_list(value: Option<&YamlValue>, path: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let values = value
        .as_sequence()
        .map_or_else(|| vec![value], |values| values.iter().collect());
    values
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            let Some(keyword) = value.as_str() else {
                return Err(format!("{path}[{index}] keyword must be a string"));
            };
            let keyword = collapse_whitespace(keyword);
            if keyword.is_empty() {
                return Err(format!("{path}[{index}] keyword must not be empty"));
            }
            Ok(keyword)
        })
        .collect()
}

fn optional_bool(value: Option<&YamlValue>, path: &str) -> Result<Option<bool>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    value
        .as_bool()
        .map(Some)
        .ok_or_else(|| format!("{path} must be a boolean when set"))
}

fn validate_workplace_policy_keywords(value: Option<&YamlValue>) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    let Some(policy) = value.as_mapping() else {
        return Err("location_filter.workplace_policy must be an object".to_owned());
    };
    for field in [
        "onsite_locations",
        "onsite_countries",
        "remote_countries",
        "remote_regions",
    ] {
        let Some(value) = policy.get(key(field)) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let Some(values) = value.as_sequence() else {
            return Err(format!("workplace_policy.{field} must be a list"));
        };
        for (index, value) in values.iter().enumerate() {
            let Some(keyword) = value.as_str() else {
                return Err(format!(
                    "location_filter.workplace_policy.{field}[{index}] keyword must be a string"
                ));
            };
            if keyword.trim().is_empty() {
                return Err(format!(
                    "location_filter.workplace_policy.{field}[{index}] keyword must not be empty"
                ));
            }
        }
    }
    Ok(())
}

fn compile_keyword_list(keywords: &[String], state_name_skips_dc: bool) -> Vec<Matcher> {
    keywords
        .iter()
        .map(|keyword| compile_keyword(keyword, state_name_skips_dc))
        .collect()
}

fn compile_keyword(keyword: &str, state_name_skips_dc: bool) -> Matcher {
    let keyword = collapse_whitespace(keyword);
    let lower = keyword.to_lowercase();
    if matches!(
        lower.as_str(),
        "dc" | "d.c." | "d.c" | "d c" | "d. c." | "d. c"
    ) {
        return Matcher::DistrictOfColumbia;
    }
    if state_name_skips_dc && lower == "washington" {
        return Matcher::Text {
            value: lower,
            case_sensitive: false,
            skip_dc_city: true,
        };
    }
    let case_sensitive = keyword.len() == 2
        && keyword
            .chars()
            .all(|character| character.is_ascii_uppercase());
    Matcher::Text {
        value: if case_sensitive { keyword } else { lower },
        case_sensitive,
        skip_dc_city: false,
    }
}

fn us_state_always_allow_matchers() -> Vec<Matcher> {
    US_STATES
        .iter()
        .flat_map(|(name, abbreviation)| {
            let mut matchers = Vec::with_capacity(2);
            if !US_STATE_NAMES_ALSO_COUNTRIES.contains(name) {
                matchers.push(Matcher::Text {
                    value: (*name).to_owned(),
                    case_sensitive: false,
                    skip_dc_city: false,
                });
            }
            matchers.push(Matcher::UsStateAbbreviation(
                abbreviation.to_ascii_lowercase(),
            ));
            matchers
        })
        .collect()
}

fn home_country_codes(keywords: &[String]) -> HashSet<String> {
    if keywords
        .iter()
        .any(|keyword| REGION_KEYWORDS.contains(&keyword.as_str()))
    {
        return HashSet::new();
    }
    let mut codes = HashSet::new();
    for keyword in keywords {
        if keyword.len() != 2
            && let Some(code) = workplace_policy::country_code_for_keyword(keyword)
        {
            codes.insert(code);
        }
        if US_STATES
            .iter()
            .any(|(name, _)| *name == keyword && !US_STATE_NAMES_ALSO_COUNTRIES.contains(name))
        {
            codes.insert("US".to_owned());
        }
    }
    codes
}

fn location_hint_from_url(raw: &str) -> String {
    let Ok(url) = Url::parse(raw) else {
        return String::new();
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if !host.ends_with(".myworkdayjobs.com") && !host.ends_with(".myworkdaysite.com") {
        return String::new();
    }
    let segments = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let Some(job_index) = segments.iter().rposition(|segment| *segment == "job") else {
        return String::new();
    };
    if segments.len().saturating_sub(job_index + 1) < 2 {
        return String::new();
    }
    let segment = percent_decode_lossy(segments[job_index + 1]);
    let segment = segment.replace(['-', '_', '+'], " ");
    collapse_whitespace(&segment).to_lowercase()
}

fn percent_decode_lossy(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2]))
        {
            decoded.push(high * 16 + low);
            index += 3;
        } else if bytes[index] == b'%' {
            return value.to_owned();
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).unwrap_or_else(|_| value.to_owned())
}

fn hex(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn title_signals_remote(title: &str) -> bool {
    let lower = title.to_lowercase();
    if title_has_negated_remote(&lower) {
        return false;
    }
    lower.match_indices("remote").any(|(start, _)| {
        let before = lower[..start].chars().next_back();
        if before.is_some_and(|character| character.is_ascii_alphabetic()) {
            return false;
        }
        let tail = &lower[start + "remote".len()..];
        if tail.is_empty() {
            return true;
        }
        let trimmed = tail.trim_start();
        let remote_in = tail.chars().next().is_some_and(char::is_whitespace)
            && trimmed.strip_prefix("in").is_some_and(|rest| {
                !rest
                    .chars()
                    .next()
                    .is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
            });
        remote_in
            || trimmed.chars().next().is_some_and(|character| {
                !character.is_ascii_alphabetic() && !character.is_whitespace()
            })
    })
}

fn title_has_negated_remote(title: &str) -> bool {
    ["non", "not", "no"].iter().any(|prefix| {
        title.match_indices(prefix).any(|(start, matched)| {
            let before = title[..start].chars().next_back();
            if before.is_some_and(is_ascii_word_character) {
                return false;
            }
            let tail = &title[start + matched.len()..];
            let separator_len = tail
                .char_indices()
                .take_while(|(_, character)| !character.is_ascii_lowercase())
                .map(|(_, character)| character.len_utf8())
                .sum::<usize>();
            tail[separator_len..].starts_with("remote")
        })
    })
}

fn is_ascii_word_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

fn word_match(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let characters = needle.chars().collect::<Vec<_>>();
    let needs_prefix = characters.first().is_some_and(|character| {
        is_location_word_character(*character) && !is_unspaced_script(*character)
    });
    let needs_suffix = characters.last().is_some_and(|character| {
        is_location_word_character(*character) && !is_unspaced_script(*character)
    });
    haystack.match_indices(needle).any(|(start, matched)| {
        let end = start + matched.len();
        let before = haystack[..start].chars().next_back();
        let after = haystack[end..].chars().next();
        (!needs_prefix || !before.is_some_and(is_location_word_character))
            && (!needs_suffix || !after.is_some_and(is_location_word_character))
    })
}

fn is_location_word_character(character: char) -> bool {
    character.is_alphanumeric() || is_combining_mark(character)
}

fn is_unspaced_script(character: char) -> bool {
    matches!(character as u32,
        0x3400..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
        | 0x3040..=0x30FF | 0x31F0..=0x31FF | 0x1B000..=0x1B16F)
}

fn contains_dc_token(text: &str) -> bool {
    if word_match(text, "district of columbia") {
        return true;
    }
    text.char_indices().any(|(start, character)| {
        if character != 'd'
            || text[..start]
                .chars()
                .next_back()
                .is_some_and(is_location_word_character)
        {
            return false;
        }
        let mut tail = &text[start + 1..];
        if let Some(rest) = tail.strip_prefix('.') {
            tail = rest;
        }
        tail = tail.trim_start_matches(char::is_whitespace);
        let Some(rest) = tail.strip_prefix('c') else {
            return false;
        };
        if let Some(rest) = rest.strip_prefix('.') {
            return !rest.chars().next().is_some_and(is_location_word_character);
        }
        !rest.chars().next().is_some_and(is_location_word_character)
    })
}

fn contains_dc_city(text: &str) -> bool {
    text.match_indices("washington").any(|(start, matched)| {
        if text[..start]
            .chars()
            .next_back()
            .is_some_and(is_location_word_character)
            || text[start + matched.len()..]
                .chars()
                .next()
                .is_some_and(is_location_word_character)
        {
            return false;
        }
        dc_city_suffix(&text[start + matched.len()..]).is_some()
    })
}

fn dc_city_suffix(tail: &str) -> Option<usize> {
    let mut tail = tail;
    let whitespace = tail.len() - tail.trim_start().len();
    tail = &tail[whitespace..];
    let punctuation = tail
        .chars()
        .take_while(|character| matches!(character, ',' | '(' | '-' | '–' | '—'))
        .map(char::len_utf8)
        .sum::<usize>();
    tail = &tail[punctuation..];
    let whitespace = tail.len() - tail.trim_start().len();
    tail = &tail[whitespace..];
    if let Some(rest) = tail.strip_prefix("district of columbia")
        && !rest.chars().next().is_some_and(is_location_word_character)
    {
        return Some(tail.len() - rest.len());
    }
    if contains_dc_token_at_start(tail) {
        return Some(
            tail.chars()
                .take_while(|c| !c.is_whitespace() && *c != ',')
                .map(char::len_utf8)
                .sum(),
        );
    }
    None
}

fn contains_dc_token_at_start(text: &str) -> bool {
    let mut tail = text;
    if let Some(rest) = tail.strip_prefix('d') {
        tail = rest;
        if let Some(rest) = tail.strip_prefix('.') {
            tail = rest;
        }
        tail = tail.trim_start_matches(char::is_whitespace);
        if let Some(rest) = tail.strip_prefix('c') {
            tail = rest.strip_prefix('.').unwrap_or(rest);
            return !tail.chars().next().is_some_and(is_location_word_character);
        }
    }
    false
}

fn is_leading_washington_hint(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("washington") else {
        return false;
    };
    if rest.chars().next().is_some_and(is_location_word_character) {
        return false;
    }
    let rest = rest.trim_start();
    !rest
        .strip_prefix("state")
        .is_some_and(|tail| !tail.chars().next().is_some_and(is_location_word_character))
}

fn remove_dc_city(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, matched) in text.match_indices("washington") {
        if start < cursor {
            continue;
        }
        let end = start + matched.len();
        let before_is_word = text[..start]
            .chars()
            .next_back()
            .is_some_and(is_location_word_character);
        if !before_is_word && dc_city_suffix(&text[end..]).is_some() {
            output.push_str(&text[cursor..start]);
            output.push_str("          ");
            cursor = end;
        }
    }
    output.push_str(&text[cursor..]);
    output
}

fn state_abbreviation_match(text: &str, abbreviation: &str) -> bool {
    let mut locations = Vec::new();
    for chunk in text.split([';', '\u{00b7}']) {
        locations.extend(places_without_country_code(chunk));
    }
    locations.into_iter().any(|location| {
        let comma_match = location.split(',').skip(1).any(|part| {
            let code = part.trim_start();
            code.starts_with(abbreviation)
                && !code[abbreviation.len()..]
                    .chars()
                    .next()
                    .is_some_and(is_location_word_character)
        });
        let trailing_match = location
            .match_indices(abbreviation)
            .any(|(start, matched)| {
                let before = location[..start].chars().next_back();
                let after = &location[start + matched.len()..];
                !before.is_some_and(is_location_word_character)
                    && !after.chars().next().is_some_and(is_location_word_character)
                    && after
                        .chars()
                        .all(|character| !is_location_word_character(character))
            });
        comma_match || trailing_match
    })
}

fn places_without_country_code(location: &str) -> Vec<String> {
    let parts = location.split(',').map(str::trim).collect::<Vec<_>>();
    if parts.len() < 2 {
        return vec![location.to_owned()];
    }
    let code = parts[parts.len() - 1];
    if code.len() != 2
        || !code
            .chars()
            .all(|character| character.is_ascii_alphabetic())
    {
        return vec![location.to_owned()];
    }
    let code = code.to_ascii_lowercase();
    let is_state = is_us_state_code(&code);
    if parts.len() == 2 {
        let city_code = trailing_state_code(parts[0]);
        if !city_code.as_deref().is_some_and(is_us_state_code) {
            return vec![location.to_owned()];
        }
        if is_state {
            return vec![location.to_owned()];
        }
        return if code == "us" {
            vec![parts[0].to_owned()]
        } else {
            Vec::new()
        };
    }
    let previous = parts[parts.len() - 2].to_ascii_lowercase();
    if is_state && previous == code {
        return vec![location.to_owned()];
    }
    if code == "us" {
        return vec![parts[..parts.len() - 1].join(", ")];
    }
    Vec::new()
}

fn trailing_state_code(head: &str) -> Option<String> {
    let trimmed = head.trim_end();
    let start = trimmed.len().checked_sub(2)?;
    let code = &trimmed[start..];
    if !code
        .chars()
        .all(|character| character.is_ascii_alphabetic())
    {
        return None;
    }
    let before = trimmed[..start].chars().next_back();
    (!before.is_some_and(is_location_word_character)).then(|| code.to_ascii_lowercase())
}

fn is_us_state_code(code: &str) -> bool {
    US_STATES
        .iter()
        .any(|(_, abbreviation)| abbreviation.eq_ignore_ascii_case(code))
}

fn names_place_outside_home(text: &str, home: &HashSet<String>) -> bool {
    let mut named = Vec::<Vec<String>>::new();
    for segment in text.split(';') {
        if word_match(segment, "georgia") {
            named.push(vec!["GE".to_owned(), "US".to_owned()]);
        }
        let stripped = replace_state_country_homonyms(segment);
        named.extend(
            workplace_policy::country_codes(&stripped, false)
                .into_iter()
                .map(|code| vec![code]),
        );
        for (code, alias) in PLACE_ALIASES {
            if word_match(&stripped, alias) {
                named.push(vec![(*code).to_owned()]);
            }
        }

        let has_state_name = US_STATES.iter().any(|(name, _)| {
            !US_STATE_NAMES_ALSO_COUNTRIES.contains(name) && word_match(segment, name)
        });
        let has_state_code = US_STATES.iter().any(|(_, code)| {
            let code = code.to_ascii_lowercase();
            let Some(country_code) = workplace_policy::country_code_for_keyword(&code) else {
                return segment
                    .match_indices(&format!(", {code}"))
                    .any(|(start, found)| {
                        let end = start + found.len();
                        !segment[end..]
                            .chars()
                            .next()
                            .is_some_and(is_location_word_character)
                    });
            };
            !home.contains(&country_code)
                && segment
                    .match_indices(&format!(", {code}"))
                    .any(|(start, found)| {
                        let end = start + found.len();
                        !segment[end..]
                            .chars()
                            .next()
                            .is_some_and(is_location_word_character)
                    })
        });
        if has_state_name || has_state_code || us_marker_re().is_match(segment) {
            named.push(vec!["US".to_owned()]);
        } else {
            for (codes, city) in AMBIGUOUS_CITIES {
                if word_match(segment, city) {
                    named.push(codes.iter().map(|code| (*code).to_owned()).collect());
                }
            }
        }
    }
    let folded = text.to_lowercase();
    let has_non_north_america_home = home
        .iter()
        .any(|code| !NORTH_AMERICA.contains(&code.as_str()));
    let has_region = ["emea", "apac", "europe", "latam"]
        .iter()
        .any(|region| word_match(&folded, region));
    if has_region && !has_non_north_america_home {
        named.push(Vec::new());
    }
    !named.is_empty()
        && !named
            .iter()
            .any(|codes| codes.iter().any(|code| home.contains(code)))
}

fn replace_state_country_homonyms(text: &str) -> String {
    let mut result = text.to_owned();
    for word in ["new mexico", "new jersey", "georgia"] {
        result = replace_word(&result, word, " ");
    }
    result
}

fn replace_word(text: &str, needle: &str, replacement: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, found) in text.match_indices(needle) {
        let end = start + found.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(is_location_word_character)
            && !after.is_some_and(is_location_word_character)
        {
            result.push_str(&text[cursor..start]);
            result.push_str(replacement);
            cursor = end;
        }
    }
    result.push_str(&text[cursor..]);
    result
}

fn us_marker_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^\p{L}\p{M}\p{N}])(?:united states(?: of america)?|usa|u\.s\.a?\.?|us)(?:$|[^\p{L}\p{M}\p{N}])").unwrap()
    })
}

fn fold_spaces(value: &str) -> String {
    collapse_whitespace(value).to_lowercase()
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn key(value: &str) -> YamlValue {
    YamlValue::String(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{LocationFilter, location_hint_from_url};
    use crate::profile;
    use crate::workplace_policy;
    use serde_json::json;
    use serde_yaml_ng::Value as YamlValue;

    fn filter(source: &str) -> LocationFilter {
        let config = profile::parse_yaml(source).unwrap();
        let location = config
            .as_mapping()
            .unwrap()
            .get(YamlValue::String("location_filter".to_owned()));
        LocationFilter::parse(location, None).unwrap().unwrap()
    }

    #[test]
    fn ac_225_location_filter_matches_legacy_rules() {
        let precedence = filter(
            "location_filter:\n  block_hard: [Berlin]\n  always_allow: [Berlin]\n  block: [Berlin]\n  allow: [Berlin]\n",
        );
        assert!(!precedence.keeps("Berlin", "", "Engineer", None));
        let precedence = filter(
            "location_filter:\n  always_allow: [Berlin]\n  block: [Berlin]\n  allow: [Shenzhen]\n",
        );
        assert!(precedence.keeps("Berlin", "", "Engineer", None));
        let precedence = filter("location_filter:\n  block: [Berlin]\n  allow: [Berlin]\n");
        assert!(!precedence.keeps("Berlin", "", "Engineer - Remote", None));

        let strict = filter("location_filter:\n  strict: true\n  allow: [Puerto Rico, San Juan]\n");
        assert!(!strict.keeps("", "", "Engineer", None));
        assert!(strict.keeps("San Juan, PR", "", "Engineer", None));
        let strict_no_tiers = filter("location_filter:\n  strict: true\n");
        assert!(strict_no_tiers.keeps("", "", "Engineer", None));
        let lenient = filter("location_filter:\n  allow: [Puerto Rico]\n");
        assert!(lenient.keeps("", "", "Engineer", None));

        let boundaries = filter("location_filter:\n  allow: [India]\n");
        assert!(!boundaries.keeps("Indian Head, MD", "", "Engineer", None));
        assert!(!boundaries.keeps("Indiana", "", "Engineer", None));
        assert!(!boundaries.keeps("Indianapolis", "", "Engineer", None));
        let nbsp = filter("location_filter:\n  allow: ['st. gallen']\n");
        assert!(nbsp.keeps("St.\u{00a0}Gallen", "", "Engineer", None));
        let cjk = filter("location_filter:\n  allow: [北京]\n");
        assert!(cjk.keeps("北京市", "", "Engineer", None));
        let cjk_block = filter("location_filter:\n  block: [上海]\n");
        assert!(!cjk_block.keeps("上海市", "", "Engineer", None));

        let washington = filter("location_filter:\n  allow: [Washington]\n");
        assert!(!washington.keeps("Washington, D.C.", "", "Engineer", None));
        assert!(washington.keeps("Seattle, Washington", "", "Engineer", None));
        let dc = filter("location_filter:\n  allow: [DC]\n");
        assert!(dc.keeps("Washington, District of Columbia", "", "Engineer", None));
        let us = filter("location_filter:\n  always_allow: [United States]\n  block: [Dublin]\n");
        assert!(us.keeps("Dublin, OH", "", "Engineer", None));
        assert!(!us.keeps("Dublin, Ireland", "", "Engineer", None));
        let country_slots = filter(
            "location_filter:\n  always_allow: [united states]\n  block: [india, bengaluru, canada, toronto, germany, berlin, perth]\n",
        );
        for location in [
            "Bengaluru, Karnataka, IN",
            "Bengaluru, KA, IN",
            "Toronto, ON, CA",
            "Berlin, BE, DE",
            "Perth WA, AU",
            "Perth WA, AU; Remote",
        ] {
            assert!(
                !country_slots.keeps(location, "", "Engineer", None),
                "{location}"
            );
        }
        for location in [
            "Toronto, ON, CA · Austin, TX, US",
            "Toronto, Canada; Austin TX, US",
            "Austin TX, US",
            "Austin TX · Toronto, ON, CA",
            "Austin TX; Toronto, Canada",
            "Santa Fe, NM; Toronto, Canada",
            "Dublin, OH",
            "LA, CA",
            "LA, CA · Toronto, Canada",
            "Brooklyn, NY, NY · Toronto, Canada",
        ] {
            assert!(
                country_slots.keeps(location, "", "Engineer", None),
                "{location}"
            );
        }

        let iso = filter("location_filter:\n  allow: [IN]\n  strict: true\n");
        assert!(!iso.keeps("Anywhere in the World", "", "Engineer", None));
        assert!(iso.keeps("IN", "", "Engineer", None));
        let lowercase = filter("location_filter:\n  allow: [in]\n");
        assert!(lowercase.keeps("Anywhere in the World", "", "Engineer", None));

        let workday =
            "https://fixture.wd5.myworkdayjobs.com/en-US/Careers/job/Shenzhen-China/Engineer_R1";
        let shenzhen = filter("location_filter:\n  allow: [Shenzhen]\n");
        assert!(shenzhen.keeps("5 Locations", workday, "Engineer", None));
        let germany = filter("location_filter:\n  block: [Germany]\n");
        assert!(!germany.keeps(
            "5 Locations",
            "https://fixture.wd5.myworkdayjobs.com/en-US/Careers/job/Berlin-Germany/Engineer_R1",
            "Engineer",
            None
        ));
        assert!(location_hint_from_url(workday).contains("shenzhen china"));
        assert!(
            location_hint_from_url("https://example.com/job/Shenzhen-China/Engineer").is_empty()
        );

        let remote = filter(
            "location_filter:\n  allow: [Remote, United States]\n  remote_title_fallback: false\n",
        );
        assert!(remote.keeps("Remote", "", "Engineer", None));
        assert!(!remote.keeps("Remote (Hong Kong)", "", "Engineer", None));
        assert!(!remote.keeps("Berlin", "", "Engineer - Remote", None));
        let title_rescue = filter("location_filter:\n  strict: true\n  allow: [Shenzhen]\n");
        assert!(title_rescue.keeps("Berlin", "", "Engineer - Remote", None));
        assert!(title_rescue.keeps("Berlin", "", "Engineer - Remote in", None));
        assert!(!title_rescue.keeps("Berlin", "", "Remote Sensing Engineer", None));
        assert!(!title_rescue.keeps("Berlin", "", "Engineer - Non–Remote", None));
        assert!(!title_rescue.keeps("Berlin", "", "工程师 Non–Remote", None));
        let title_rescue_off = filter(
            "location_filter:\n  strict: true\n  allow: [Shenzhen]\n  remote_title_fallback: false\n",
        );
        assert!(!title_rescue_off.keeps("Berlin", "", "Engineer - Remote", None));

        let metro = filter("location_filter:\n  allow: [Austin]\n");
        assert!(metro.keeps("Round Rock, TX", "", "Engineer", None));
        let worldwide =
            filter("location_filter:\n  allow: [United States]\n  remote_title_fallback: false\n");
        assert!(worldwide.keeps("Anywhere in the World", "", "Engineer", None));
        assert!(worldwide.keeps(" ANYWHERE IN THE   WORLD ", "", "Engineer", None));
        for country in [
            "Bangladesh",
            "Canada",
            "United Kingdom",
            "U.K.",
            "United States of America",
            "DE",
            "DEU",
            "IN",
            "Puerto Rico",
            "PRI",
            "Kosovo",
            "XK",
        ] {
            let country_only = filter(&format!(
                "location_filter:\n  allow: ['{country}']\n  remote_title_fallback: false\n"
            ));
            assert!(
                country_only.keeps("Worldwide", "", "Engineer", None),
                "{country}"
            );
        }
        for tier in ["block", "block_hard"] {
            let blocked = filter(&format!(
                "location_filter:\n  allow: [United States]\n  {tier}: [Worldwide]\n"
            ));
            assert!(!blocked.keeps("Worldwide", "", "Engineer", None), "{tier}");
        }
        let always_worldwide = filter(
            "location_filter:\n  always_allow: [Worldwide]\n  allow: [United States]\n  block: [Worldwide]\n",
        );
        assert!(always_worldwide.keeps("Worldwide", "", "Engineer", None));
        let hard_block = filter(
            "location_filter:\n  always_allow: [Worldwide]\n  allow: [United States]\n  block: [Worldwide]\n  block_hard: [Worldwide]\n",
        );
        assert!(!hard_block.keeps("Worldwide", "", "Engineer", None));
        let worldwide_strict = filter(
            "location_filter:\n  allow: [United States]\n  strict: true\n  remote_title_fallback: false\n",
        );
        assert!(!worldwide_strict.keeps("Worldwide", "", "Engineer", None));
        let city_and_country = filter(
            "location_filter:\n  allow: [United States, New York]\n  remote_title_fallback: false\n",
        );
        assert!(!city_and_country.keeps("Worldwide", "", "Engineer", None));
        let aggregate = filter("location_filter:\n  allow: [QO]\n  remote_title_fallback: false\n");
        assert!(!aggregate.keeps("Worldwide", "", "Engineer", None));
        assert!(aggregate.keeps("QO", "", "Engineer", None));

        let remote_germany = filter("location_filter:\n  allow: [Remote, Germany]\n");
        assert!(remote_germany.keeps("Remote - Berlin", "", "Engineer", None));
        assert!(!remote_germany.keeps("Remote - Hong Kong", "", "Engineer", None));
        let remote_us = filter("location_filter:\n  allow: [Remote, United States]\n");
        assert!(remote_us.keeps("Remote - Austin, TX", "", "Engineer", None));
        assert!(!remote_us.keeps("Remote - London", "", "Engineer", None));
    }

    #[test]
    fn ac_225_location_filter_unicode_boundaries_match_legacy() {
        let boundary_cases = [
            (
                "al,",
                "Huntsville, AL, United States",
                "Montréal, Quebec, Canada",
            ),
            ("montr", "Montr", "Montréal"),
            (
                "al,",
                "AL, United States",
                "Montre\u{0301}al, Quebec, Canada",
            ),
            ("\u{0301}al", "(\u{0301}al)", "e\u{0301}al"),
            ("cafe", "Cafe", "Cafe\u{0301}"),
            ("cafe\u{0301}", "(Cafe\u{0301})", "Cafe\u{0301}teria"),
            ("é", "(É)", "Pré"),
            ("é", "(É)", "Évry"),
            ("𐐀", "(𐐀)", "x𐐀"),
            ("𐐀", "(𐐀)", "𐐀x"),
            ("al,", "AL, United States", "𐐀al,"),
            ("al", "(AL)", "al𐐀"),
            ("al,", "AL, United States", "٢al,"),
            ("al", "(AL)", "al٢"),
            ("٢", "(٢)", "x٢"),
            ("٢", "(٢)", "٢x"),
        ];
        for tier in ["block_hard", "always_allow", "block", "allow"] {
            let admits = matches!(tier, "always_allow" | "allow");
            for (keyword, standalone, embedded) in boundary_cases {
                let source = if tier == "always_allow" {
                    format!("location_filter:\n  allow: [Neverland]\n  {tier}: ['{keyword}']\n")
                } else {
                    format!("location_filter:\n  {tier}: ['{keyword}']\n")
                };
                let location_filter = filter(&source);
                assert_eq!(
                    location_filter.keeps(standalone, "", "Engineer", None),
                    admits,
                    "{tier} standalone {keyword:?} {standalone:?}"
                );
                assert_eq!(
                    location_filter.keeps(embedded, "", "Engineer", None),
                    !admits,
                    "{tier} embedded {keyword:?} {embedded:?}"
                );
            }
        }

        for (keyword, containing, other) in [
            (
                "北京",
                vec![
                    "北京",
                    "北京市",
                    "北京市海淀区",
                    "中国北京",
                    "北京市 海淀区",
                ],
                "上海市",
            ),
            (
                "上海",
                vec!["上海市", "上海市浦东新区", "中国上海", "杭州/上海"],
                "北京市",
            ),
            (
                "远程",
                vec![
                    "远程",
                    "远程办公",
                    "全国远程",
                    "远程（仅限国内）",
                    "北京，可远程",
                ],
                "北京市",
            ),
            (
                "東京",
                vec!["東京", "東京都", "東京都渋谷区", "日本東京"],
                "大阪府",
            ),
            (
                "リモート",
                vec!["リモート", "フルリモート", "リモート可"],
                "東京都",
            ),
            ("とうきょう", vec!["とうきょうと"], "おおさか"),
            (
                "ニュージャージー",
                vec![
                    "ニュージャージー",
                    "ニュージャージー州",
                    "米国ニュージャージー州",
                ],
                "東京都",
            ),
        ] {
            let accepted = filter(&format!("location_filter:\n  allow: ['{keyword}']\n"));
            for location in containing {
                assert!(
                    accepted.keeps(location, "", "Engineer", None),
                    "{keyword} {location}"
                );
            }
            assert!(
                !accepted.keeps(other, "", "Engineer", None),
                "{keyword} {other}"
            );
        }
        let mixed_cjk = filter("location_filter:\n  allow: ['base北京']\n");
        assert!(mixed_cjk.keeps("base北京市", "", "Engineer", None));
        assert!(!mixed_cjk.keeps("database北京市", "", "Engineer", None));
        let latin_cjk = filter("location_filter:\n  allow: [remote]\n");
        assert!(latin_cjk.keeps("北京 remote", "", "Engineer", None));
        let no_accent_normalization = filter("location_filter:\n  allow: ['Montréal']\n");
        assert!(!no_accent_normalization.keeps("Montre\u{0301}al", "", "Engineer", None));
    }

    #[test]
    fn ac_225_generic_remote_respects_home_country_and_state_evidence() {
        let us = filter(
            "location_filter:\n  always_allow: [Chicago, Illinois, IL]\n  allow: [Remote, Chicago, Illinois, IL]\n  block_hard: [Canada]\n",
        );
        for location in [
            "Remote (Hong Kong)",
            "Remote - Poland",
            "Remote, Germany",
            "Remote - Toronto",
            "Remote (London, UK)",
            "Remote - Singapore",
            "Remote - EMEA",
            "Remote — Perth, Australia",
        ] {
            assert!(!us.keeps(location, "", "Analyst", None), "{location}");
        }
        for location in [
            "Remote",
            "Remote (US)",
            "Remote - United States",
            "Remote, USA",
            "Remote - New Mexico",
            "Remote - Atlanta, Georgia",
            "Remote - Georgia",
            "Remote - London, KY",
            "Remote - Dublin, OH",
            "Remote - US or Mexico",
        ] {
            assert!(us.keeps(location, "", "Analyst", None), "{location}");
        }

        let germany = filter("location_filter:\n  allow: [Remote, Germany]\n");
        for location in [
            "Remote",
            "Remote (Berlin)",
            "Remote - Munich",
            "Remote (Bremen, DE)",
            "Remote - Europe",
        ] {
            assert!(germany.keeps(location, "", "Analyst", None), "{location}");
        }
        for location in [
            "Remote (Hong Kong)",
            "Remote (US)",
            "Remote - Austin, TX",
            "Remote - Texas",
            "Remote - London",
        ] {
            assert!(!germany.keeps(location, "", "Analyst", None), "{location}");
        }

        let canada = filter("location_filter:\n  allow: [Remote, Canada]\n");
        for location in [
            "Remote - Toronto",
            "Remote - Victoria, BC",
            "Remote, Canada",
        ] {
            assert!(canada.keeps(location, "", "Analyst", None), "{location}");
        }
        for location in ["Remote - Seattle, WA", "Remote (US)", "Remote - Bangalore"] {
            assert!(!canada.keeps(location, "", "Analyst", None), "{location}");
        }

        let workday = "https://acme.wd1.myworkdayjobs.com/en-US/careers/job/";
        let us_remote = filter("location_filter:\n  allow: [Remote, United States]\n");
        assert!(!us_remote.keeps(
            "Remote",
            &format!("{workday}Hong-Kong/Analyst_R-1"),
            "Analyst",
            None
        ));
        assert!(us_remote.keeps(
            "Remote",
            &format!("{workday}Austin-TX/Analyst_R-1"),
            "Analyst",
            None
        ));
        assert!(us_remote.keeps("Remote", "", "Analyst", None));
        assert!(us_remote.keeps(
            "Remote, United States",
            &format!("{workday}Hong-Kong/Analyst_R-1"),
            "Analyst",
            None
        ));
    }

    #[test]
    fn ac_225_location_filter_applies_workplace_policy_first() {
        use std::{fs, time::SystemTime};

        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "career-ops-location-policy-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("portals.yml");
        let source = "location_filter:\n  always_allow: [Germany]\n  allow: [Spain]\n  workplace_policy:\n    onsite_locations: [Barcelona]\n    onsite_countries: [Spain]\n    remote_countries: [Spain]\n    remote_regions: [Europe, Worldwide]\n";
        fs::write(&path, source).unwrap();
        let policy = workplace_policy::load(&root, Some(&path)).unwrap().unwrap();
        let config = profile::parse_yaml(source).unwrap();
        let location = config
            .as_mapping()
            .unwrap()
            .get(YamlValue::String("location_filter".to_owned()));
        let filter = LocationFilter::parse(location, Some(policy))
            .unwrap()
            .unwrap();

        assert!(!filter.keeps(
            "Remote (Germany)",
            "",
            "Engineer",
            Some(&json!({"eligibleCountries": ["United States"]})),
        ));
        assert!(filter.keeps(
            "Remote (Spain)",
            "",
            "Engineer",
            Some(&json!({"eligibleCountries": ["Spain"]})),
        ));
        fs::remove_dir_all(root).unwrap();
    }
}
