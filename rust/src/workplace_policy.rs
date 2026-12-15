use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
};

use regex::Regex;
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

#[derive(Clone, Debug)]
pub(crate) struct WorkplacePolicy {
    home_codes: HashSet<String>,
    onsite_codes: HashSet<String>,
    onsite_locations: Vec<String>,
    remote_regions: Vec<String>,
    home_aliases: Vec<String>,
}

const COUNTRY_NAMES: &str = include_str!("country_names.tsv");
const COUNTRY_ALPHA3: &str = include_str!("country_alpha3.tsv");
const COUNTRY_ALIASES: &[(&str, &str)] = &[
    ("US", "usa"),
    ("US", "u.s."),
    ("US", "u.s.a."),
    ("US", "united states of america"),
    ("GB", "uk"),
    ("GB", "u.k."),
    ("GB", "great britain"),
    ("GB", "england"),
    ("ES", "espana"),
    ("ES", "esp"),
    ("TR", "turkey"),
    ("CZ", "czech republic"),
    ("CI", "ivory coast"),
    ("AE", "uae"),
    ("HK", "hong kong"),
    ("MO", "macau"),
    ("MO", "macao"),
    ("PS", "palestine"),
    ("MM", "myanmar"),
    ("MM", "burma"),
];

const US_STATES: &[&str] = &[
    "al", "ak", "az", "ar", "ca", "co", "ct", "de", "fl", "ga", "hi", "id", "il", "in", "ia", "ks",
    "ky", "la", "me", "md", "ma", "mi", "mn", "ms", "mo", "mt", "ne", "nv", "nh", "nj", "nm", "ny",
    "nc", "nd", "oh", "ok", "or", "pa", "ri", "sc", "sd", "tn", "tx", "ut", "vt", "va", "wa", "wv",
    "wi", "wy",
];

const US_COUNTRY_PLACE_TOKENS: &[&str] = &[
    "us",
    "usa",
    "u.s.",
    "u.s.a.",
    "united states",
    "united states of america",
];

const WORKPLACE_PLACE_WORDS: &[&str] = &[
    "remote",
    "hybrid",
    "onsite",
    "on",
    "site",
    "in",
    "office",
    "based",
    "work",
    "from",
    "home",
    "anywhere",
    "global",
    "worldwide",
];

pub(crate) fn load(
    data_root: &Path,
    portals_override: Option<&Path>,
) -> Result<Option<WorkplacePolicy>, String> {
    let path = portals_path(data_root, portals_override);
    let contents = match fs::read(&path) {
        Ok(contents) => String::from_utf8_lossy(&contents).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not read portals.yml: {error}")),
    };
    let config: YamlValue =
        serde_yaml_ng::from_str(&contents).map_err(|error| format!("{error}"))?;
    let Some(config) = config.as_mapping() else {
        return Err("portals.yml must contain a YAML mapping".into());
    };
    let Some(location_filter) = config.get(key("location_filter")) else {
        return Ok(None);
    };
    let Some(location_filter) = location_filter.as_mapping() else {
        return Err("location_filter must be an object".into());
    };
    let Some(policy) = location_filter.get(key("workplace_policy")) else {
        return Ok(None);
    };
    let Some(policy) = policy.as_mapping() else {
        return Err("location_filter.workplace_policy must be an object".into());
    };
    for field in [
        "onsite_locations",
        "onsite_countries",
        "remote_countries",
        "remote_regions",
    ] {
        if let Some(value) = policy.get(key(field))
            && !value.is_null()
            && !value.is_sequence()
        {
            return Err(format!("workplace_policy.{field} must be a list"));
        }
    }

    let onsite_locations = list(policy.get(key("onsite_locations")));
    let home_values = list(policy.get(key("remote_countries")));
    let remote_regions = list(policy.get(key("remote_regions")));
    if onsite_locations.is_empty() || home_values.is_empty() {
        return Err("workplace_policy requires onsite_locations and remote_countries lists".into());
    }
    let home_codes = codes_for_values(&home_values);
    if home_codes.is_empty() {
        return Err(
            "workplace_policy.remote_countries must name a country or ISO country code".into(),
        );
    }
    let configured_onsite = list(policy.get(key("onsite_countries")));
    let onsite_values = if configured_onsite.is_empty() {
        &home_values
    } else {
        &configured_onsite
    };
    let onsite_codes = codes_for_values(onsite_values);
    if onsite_codes.is_empty() {
        return Err(
            "workplace_policy.onsite_countries must name a country or ISO country code".into(),
        );
    }

    let mut home_aliases = home_values.clone();
    for (code, name) in country_rows() {
        if home_codes.contains(code) {
            home_aliases.push(name.to_owned());
            let short_code = code.to_ascii_lowercase();
            if !is_prose_code(&short_code) {
                home_aliases.push(short_code);
            }
        }
    }
    for (code, alias) in COUNTRY_ALIASES {
        if home_codes.contains(*code) {
            home_aliases.push((*alias).to_owned());
        }
    }
    home_aliases.sort();
    home_aliases.dedup();

    Ok(Some(WorkplacePolicy {
        home_codes,
        onsite_codes,
        onsite_locations,
        remote_regions,
        home_aliases,
    }))
}

impl WorkplacePolicy {
    pub(crate) fn eligible(&self, location: &str, title: &str) -> bool {
        let loc = fold(location);
        let heading = fold(title);
        let all = format!("{loc}. {heading}");
        if self.excludes_home(&all) || self.exclusive_foreign(&all) {
            return false;
        }

        let office_words = [
            "hybrid",
            "on-site",
            "on site",
            "onsite",
            "in-office",
            "in office",
            "office-based",
            "office based",
        ];
        let office = office_words
            .iter()
            .any(|word| contains_word(&loc, word) || contains_word(&heading, word));
        let not_remote = Regex::new(r"\b(?:non|not|no)[^a-z]*remote\b")
            .expect("valid regex")
            .is_match(&loc)
            || Regex::new(r"\b(?:non|not|no)[^a-z]*remote\b")
                .expect("valid regex")
                .is_match(&heading);
        let remote = !office
            && !not_remote
            && (contains_word(&loc, "remote")
                || contains_word(&loc, "work from home")
                || contains_word(&loc, "work from anywhere")
                || contains_word(&loc, "home-based")
                || contains_word(&loc, "home based")
                || contains_word(&loc, "distributed")
                || remote_title(&heading));

        if remote {
            let countries = country_codes(&loc, true);
            let state_home = state_matches_allowed_country(&loc, &self.home_codes);
            if !countries.is_empty()
                && !countries.iter().any(|code| self.home_codes.contains(code))
                && !state_alternative_for_remote(&loc, &self.home_codes)
            {
                return false;
            }
            if state_outside_allowed_countries(&loc, &self.home_codes, &countries) {
                return false;
            }
            return countries.iter().any(|code| self.home_codes.contains(code))
                || state_home
                || contains_any(&loc, &self.remote_regions);
        }

        place_segments(&loc).iter().any(|segment| {
            if !contains_any(segment, &self.onsite_locations) {
                return false;
            }
            let countries = country_codes(segment, true);
            if !countries.is_empty()
                && !countries
                    .iter()
                    .any(|code| self.onsite_codes.contains(code))
            {
                return false;
            }
            !state_outside_allowed_countries(segment, &self.onsite_codes, &countries)
        })
    }

    /// Apply the workplace policy to an offer whose scanner supplied structured
    /// geography facts. These fields survive discovery and review because a
    /// generic `Remote` label alone is not enough to prove the role accepts the
    /// user's country.
    pub(crate) fn eligible_with_evidence(
        &self,
        location: &str,
        title: &str,
        evidence: Option<&JsonValue>,
    ) -> bool {
        let Some(JsonValue::Object(evidence)) = evidence else {
            return self.eligible(location, title);
        };

        let description = evidence
            .get("description")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let description = fold(description);
        let location_text = fold(location);
        let title_text = fold(title);
        let mut context = format!("{location_text}. {title_text}. {description}");

        let metadata_keys = [
            "applicantLocationRequirements",
            "eligibleCountries",
            "allowedCountries",
            "remoteCountries",
            "hiringCountries",
            "countriesAllowed",
        ];
        let mut metadata = Vec::new();
        for field in metadata_keys {
            if let Some(value) = evidence.get(field) {
                flatten_geography_values(value, &mut metadata);
            }
        }
        let metadata_text = metadata.join("; ");
        context.push_str(". ");
        context.push_str(&metadata_text);

        if self.excludes_home(&context) || self.exclusive_foreign(&context) {
            return false;
        }

        // A specific country requirement in the description narrows a broad
        // region label. For example, "Remote Europe" must not admit a UK-only
        // role for a Spain policy.
        for clause in description.split(['.', '!', '?', ';', '\n']) {
            let lower = clause.trim();
            let restricted = [
                "restricted to ",
                "only available in ",
                "only available to ",
                "only open to ",
                "hiring only in ",
                "must be based in ",
                "must be located in ",
                "must reside in ",
                "must live in ",
                "must work in ",
            ]
            .iter()
            .find_map(|phrase| lower.split_once(phrase).map(|(_, tail)| tail));
            if let Some(target) = restricted {
                let countries = country_codes(target, false);
                if !countries.is_empty()
                    && !countries.iter().any(|code| self.home_codes.contains(code))
                {
                    return false;
                }
            }
        }

        let required = country_codes(&metadata_text, true);
        if !required.is_empty() && !required.iter().any(|code| self.home_codes.contains(code)) {
            return false;
        }

        if self.eligible(location, title) {
            return true;
        }

        // The structured country list can be the only positive signal on a
        // provider result (its location column just says "Remote"). Accept it
        // only when the offer also identifies a remote arrangement.
        let workplace = ["workplaceType", "workplace_type", "workArrangement"]
            .iter()
            .find_map(|key| evidence.get(*key).and_then(JsonValue::as_str))
            .map(fold)
            .unwrap_or_default();
        let remote = workplace == "remote"
            || evidence.get("isRemote").and_then(JsonValue::as_bool) == Some(true)
            || contains_word(&location_text, "remote")
            || contains_word(&title_text, "remote");
        remote && required.iter().any(|code| self.home_codes.contains(code))
    }

    fn excludes_home(&self, text: &str) -> bool {
        let before = Regex::new(
            r"(?:excluding|except|excludes|not(?: available| eligible| supported| open)?(?: in| from)?|no candidates from)\s+$",
        )
        .expect("valid exclusion prefix regex");
        let after = Regex::new(
            r"^(?:[ -]based)?(?:\s+(?:candidates|applicants|residents))?\s+(?:(?:is|are)\s+)?(?:excluded|not (?:eligible|supported|available|included))",
        )
        .expect("valid exclusion suffix regex");
        self.home_aliases.iter().any(|home| {
            word_spans(text, home)
                .into_iter()
                .any(|(start, end)| before.is_match(&text[..start]) || after.is_match(&text[end..]))
        })
    }

    fn exclusive_foreign(&self, text: &str) -> bool {
        country_rows().any(|(code, name)| {
            !self.home_codes.contains(code) && country_only_restriction(text, name)
        }) || COUNTRY_ALIASES.iter().any(|(code, alias)| {
            !self.home_codes.contains(*code) && country_only_restriction(text, alias)
        })
    }
}

pub(crate) fn portals_path(data_root: &Path, override_path: Option<&Path>) -> PathBuf {
    if let Some(path) = override_path {
        if path.is_absolute() {
            return path.to_owned();
        }
        return env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path);
    }
    if let Ok(value) = env::var("CAREER_OPS_PORTALS") {
        let value = value.trim();
        if !value.is_empty() {
            let path = PathBuf::from(value);
            return if path.is_absolute() {
                path
            } else {
                env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(path)
            };
        }
    }
    data_root.join("portals.yml")
}

fn flatten_geography_values(value: &JsonValue, output: &mut Vec<String>) {
    match value {
        JsonValue::String(value) => output.push(value.clone()),
        JsonValue::Array(values) => {
            for value in values {
                flatten_geography_values(value, output);
            }
        }
        JsonValue::Object(values) => {
            for key in ["name", "country", "addressCountry"] {
                if let Some(value) = values.get(key) {
                    flatten_geography_values(value, output);
                }
            }
        }
        _ => {}
    }
}

fn key(value: &str) -> YamlValue {
    YamlValue::String(value.to_owned())
}

fn list(value: Option<&YamlValue>) -> Vec<String> {
    value
        .and_then(YamlValue::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(YamlValue::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(fold)
        .collect()
}

fn country_rows() -> impl Iterator<Item = (&'static str, &'static str)> {
    COUNTRY_NAMES.lines().filter_map(|line| {
        let (code, name) = line.split_once('\t')?;
        Some((code, name))
    })
}

fn codes_for_values(values: &[String]) -> HashSet<String> {
    values
        .iter()
        .flat_map(|value| country_codes(&country_value(value), true))
        .collect()
}

fn country_value(value: &str) -> String {
    let value = fold(value);
    let code = value.to_ascii_uppercase();
    if code.len() == 2 {
        if let Some((_, name)) = country_rows().find(|(candidate, _)| *candidate == code) {
            return name.to_owned();
        }
    } else if let Some(alpha2) = alpha3_to_alpha2(&code)
        && let Some((_, name)) = country_rows().find(|(candidate, _)| *candidate == alpha2)
    {
        return name.to_owned();
    }
    value
}

pub(crate) fn canonical_country_name(raw: &str) -> Option<String> {
    let value = fold(raw);
    let code = value.to_ascii_uppercase();
    let alias = COUNTRY_ALIASES
        .iter()
        .find(|(_, alias)| fold(alias) == value)
        .map(|(candidate, _)| (*candidate).to_owned());
    let country_code = alias.or_else(|| {
        if code.len() == 2 {
            country_rows()
                .find(|(candidate, _)| *candidate == code)
                .map(|(candidate, _)| candidate.to_owned())
        } else if code.len() == 3 {
            alpha3_to_alpha2(&code).map(str::to_owned)
        } else {
            country_rows()
                .find(|(_, name)| *name == value)
                .map(|(candidate, _)| candidate.to_owned())
        }
    })?;
    country_display_rows()
        .find(|(candidate, _)| *candidate == country_code)
        .map(|(_, name)| name.to_owned())
}

pub(crate) fn country_code_for_keyword(raw: &str) -> Option<String> {
    let value = fold(raw);
    let code = value.to_ascii_uppercase();
    let candidate = if value == "kosovo" || code == "XK" {
        Some("XK".to_owned())
    } else {
        COUNTRY_ALIASES
            .iter()
            .find(|(_, alias)| fold(alias) == value)
            .map(|(candidate, _)| (*candidate).to_owned())
            .or_else(|| {
                if code.len() == 2 {
                    country_rows()
                        .find(|(candidate, _)| {
                            *candidate == code && is_assigned_country_code(candidate)
                        })
                        .map(|(candidate, _)| candidate.to_owned())
                } else if code.len() == 3 {
                    alpha3_to_alpha2(&code).map(str::to_owned)
                } else {
                    country_rows()
                        .find(|(candidate, name)| {
                            fold(name) == value && is_assigned_country_code(candidate)
                        })
                        .map(|(candidate, _)| candidate.to_owned())
                        .or_else(|| {
                            country_display_rows()
                                .find(|(candidate, name)| {
                                    fold(name) == value && is_assigned_country_code(candidate)
                                })
                                .map(|(candidate, _)| candidate.to_owned())
                        })
                }
            })
    };
    candidate.filter(|candidate| is_assigned_country_code(candidate))
}

pub(crate) fn is_country_keyword(raw: &str) -> bool {
    country_code_for_keyword(raw).is_some()
}

fn is_assigned_country_code(code: &str) -> bool {
    code == "XK"
        || COUNTRY_ALPHA3.lines().any(|line| {
            line.split_once('\t')
                .is_some_and(|(_, alpha2)| alpha2 == code)
        })
}

fn country_display_rows() -> impl Iterator<Item = (&'static str, &'static str)> {
    include_str!("country_display.tsv")
        .lines()
        .filter_map(|line| {
            let (code, name) = line.split_once('\t')?;
            Some((code, name))
        })
}

pub(crate) fn country_codes(text: &str, allow_codes: bool) -> HashSet<String> {
    let text = fold(text);
    let mut found = HashSet::new();
    for (code, name) in country_rows() {
        if contains_word(&text, name) {
            found.insert(code.to_owned());
        }
    }
    for (code, alias) in COUNTRY_ALIASES {
        if contains_word(&text, alias) {
            found.insert((*code).to_owned());
        }
    }
    if contains_word(&text, "kosovo") {
        found.insert("XK".to_owned());
    }
    if allow_codes {
        for raw in place_segments(&text) {
            let segment = raw.trim();
            if segment.is_empty() {
                continue;
            }
            let state_codes = usps_state_codes_beating_iso(&without_trailing_hybrid(segment));
            let city_tokens = city_head_iso_tokens(segment);
            for token in segment.split(|character: char| {
                matches!(character, ',' | ';' | '/' | '|' | '(' | ')' | '-')
                    || character.is_whitespace()
            }) {
                if token.len() < 2
                    || token.len() > 3
                    || is_prose_code(token)
                    || state_codes.contains(token)
                    || city_tokens.contains(token)
                {
                    continue;
                }
                let code = if token.len() == 3 {
                    alpha3_to_alpha2(token).unwrap_or_default().to_owned()
                } else {
                    token.to_uppercase()
                };
                if country_rows().any(|(candidate, _)| candidate == code) {
                    found.insert(code);
                }
            }
        }
    }
    found
}

fn alpha3_to_alpha2(code: &str) -> Option<&'static str> {
    let code = code.to_ascii_uppercase();
    COUNTRY_ALPHA3.lines().find_map(|line| {
        let (alpha3, alpha2) = line.split_once('\t')?;
        (alpha3 == code).then_some(alpha2)
    })
}

fn recognized_state_codes(text: &str) -> HashSet<String> {
    place_segments(text)
        .iter()
        .flat_map(|segment| usps_state_codes_beating_iso(&without_trailing_hybrid(segment)))
        .collect()
}

fn usps_state_codes_beating_iso(text: &str) -> HashSet<String> {
    let mut ignored = HashSet::new();
    for raw in place_segments(text) {
        let place = raw.trim();
        if place.is_empty() {
            continue;
        }
        let parts = place
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let last = parts.last().copied().unwrap_or_default();

        if parts.len() >= 2 && US_COUNTRY_PLACE_TOKENS.contains(&last) {
            let code = trailing_usps_code(parts[parts.len() - 2]);
            if !code.is_empty() {
                ignored.insert(code);
            }
            continue;
        }
        if parts.len() >= 3 && is_alpha2(last) {
            if US_STATES.contains(&last) && parts[parts.len() - 2] == last {
                ignored.insert(last.to_owned());
            }
            continue;
        }
        if parts.len() == 2 && US_STATES.contains(&last) {
            let head_code = trailing_usps_code(parts[0]);
            if !head_code.is_empty() && head_code == parts[0] {
                ignored.insert(head_code);
                ignored.insert(last.to_owned());
            } else if !city_words(parts[0]).is_empty() && !region_label(parts[0]) {
                ignored.insert(last.to_owned());
            }
            continue;
        }
        if parts.len() == 1 && !has_hyphen_alpha_code_suffix(place) {
            let code = trailing_usps_code(place);
            let head = place.strip_suffix(&code).unwrap_or(place);
            if !code.is_empty()
                && code != place
                && !city_words(head).is_empty()
                && !region_label(head)
            {
                ignored.insert(code);
            }
        }
    }
    ignored
}

fn trailing_usps_code(text: &str) -> String {
    let text = fold(text);
    let suffix = text
        .chars()
        .rev()
        .take_while(|character| character.is_ascii_lowercase())
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    if suffix.len() == 2
        && US_STATES.contains(&suffix.as_str())
        && text[..text.len() - suffix.len()]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_alphanumeric() && !is_combining_mark(character))
    {
        suffix
    } else {
        String::new()
    }
}

fn city_head_iso_tokens(segment: &str) -> HashSet<String> {
    let segment = without_trailing_hybrid(&fold(segment));
    let segment = segment.trim();
    let parts = segment
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() != 2 || !US_STATES.contains(&parts[1]) {
        return HashSet::new();
    }
    if city_words(parts[0]).is_empty() || region_label(parts[0]) {
        return HashSet::new();
    }
    let head_code = trailing_usps_code(parts[0]);
    if !head_code.is_empty() && head_code == parts[0] {
        return HashSet::new();
    }
    parts[0]
        .split(|character: char| {
            matches!(character, ',' | ';' | '/' | '|' | '(' | ')' | '-')
                || character.is_whitespace()
        })
        .filter(|token| is_alpha2_or_alpha3(token))
        .map(str::to_owned)
        .collect()
}

fn state_matches_allowed_country(text: &str, allowed: &HashSet<String>) -> bool {
    let codes = recognized_state_codes(text);
    if codes.is_empty() {
        return false;
    }
    if allowed.contains("US") {
        return true;
    }
    codes
        .iter()
        .filter_map(|code| iso_country_code(code))
        .any(|code| allowed.contains(code))
}

fn state_alternative_for_remote(text: &str, allowed: &HashSet<String>) -> bool {
    if recognized_state_codes(text).is_empty() {
        return false;
    }
    place_segments(text).iter().any(|segment| {
        let codes = recognized_state_codes(segment);
        if codes.is_empty() {
            return false;
        }
        let named = country_codes(segment, true);
        if !named.is_empty() && !named.iter().any(|code| allowed.contains(code)) {
            return false;
        }
        if allowed.contains("US") {
            return true;
        }
        codes
            .iter()
            .filter_map(|code| iso_country_code(code))
            .any(|code| allowed.contains(code))
    })
}

fn state_outside_allowed_countries(
    text: &str,
    allowed: &HashSet<String>,
    found: &HashSet<String>,
) -> bool {
    if allowed.contains("US") || found.iter().any(|code| allowed.contains(code)) {
        return false;
    }
    let mut saw_outside = false;
    for segment in place_segments(text) {
        let codes = recognized_state_codes(&segment);
        if codes.is_empty() {
            continue;
        }
        let named = country_codes(&segment, true);
        if named.iter().any(|code| allowed.contains(code)) {
            return false;
        }
        if codes
            .iter()
            .filter_map(|code| iso_country_code(code))
            .any(|code| allowed.contains(code))
        {
            return false;
        }
        saw_outside = true;
    }
    saw_outside
}

fn iso_country_code(state: &str) -> Option<&'static str> {
    let code = state.to_ascii_uppercase();
    country_rows().find_map(|(candidate, _)| (candidate == code).then_some(candidate))
}

fn is_alpha2(value: &str) -> bool {
    value.len() == 2 && value.bytes().all(|byte| byte.is_ascii_lowercase())
}

fn is_alpha2_or_alpha3(value: &str) -> bool {
    (2..=3).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_lowercase())
}

fn has_hyphen_alpha_code_suffix(value: &str) -> bool {
    value
        .rsplit_once('-')
        .is_some_and(|(_, suffix)| is_alpha2_or_alpha3(suffix.trim_start()))
}

fn without_trailing_hybrid(value: &str) -> String {
    value
        .strip_suffix("(hybrid)")
        .map(str::trim_end)
        .unwrap_or(value)
        .to_owned()
}

fn is_prose_code(value: &str) -> bool {
    matches!(
        value,
        "in" | "as" | "at" | "be" | "is" | "it" | "no" | "so" | "to" | "do" | "me" | "my" | "am"
    )
}

fn place_segments(text: &str) -> Vec<String> {
    let mut places = Vec::new();
    for chunk in text.split([';', '·', '|']) {
        let mut current = String::new();
        let mut pieces = Vec::new();
        let chars = chunk.char_indices().collect::<Vec<_>>();
        for (index, (byte, ch)) in chars.iter().enumerate() {
            let next_byte = chars.get(index + 1).map(|(_, next)| *next);
            let previous_byte = if index == 0 {
                None
            } else {
                Some(chars[index - 1].1)
            };
            let spaced_separator = matches!(ch, '/' | '-' | '–' | '—')
                && previous_byte.is_some_and(char::is_whitespace)
                && next_byte.is_some_and(char::is_whitespace);
            if spaced_separator {
                pieces.push(current.trim().to_owned());
                current.clear();
            } else {
                let end = chars
                    .get(index + 1)
                    .map(|(offset, _)| *offset)
                    .unwrap_or(chunk.len());
                current.push_str(&chunk[*byte..end]);
            }
        }
        pieces.push(current.trim().to_owned());
        let mut merged = String::new();
        for piece in pieces.into_iter().filter(|piece| !piece.is_empty()) {
            if merged.is_empty() {
                merged = piece;
            } else if country_only_piece(&piece) {
                merged.push(' ');
                merged.push_str(&piece);
            } else {
                places.push(merged);
                merged = piece;
            }
        }
        if !merged.is_empty() {
            places.push(merged);
        }
    }
    if places.is_empty() && !text.trim().is_empty() {
        places.push(text.trim().to_owned());
    }
    places
}

fn city_words(head: &str) -> Vec<String> {
    fold(head)
        .replace(['-', '–', '—', ':', '|', '/'], " ")
        .split_whitespace()
        .filter(|word| !WORKPLACE_PLACE_WORDS.contains(word))
        .map(str::to_owned)
        .collect()
}

fn region_label(head: &str) -> bool {
    matches!(
        city_words(head).join(" ").as_str(),
        "eu" | "europe"
            | "asia"
            | "africa"
            | "emea"
            | "apac"
            | "latam"
            | "north america"
            | "south america"
            | "latin america"
    )
}

fn country_only_piece(piece: &str) -> bool {
    let mut value = fold(piece);
    if value.ends_with(')')
        && let Some(open) = value.rfind('(')
        && let Some((index, character)) = value[..open]
            .char_indices()
            .rev()
            .find(|(_, character)| !character.is_whitespace())
    {
        value.truncate(index + character.len_utf8());
    }
    value = value
        .strip_prefix('(')
        .unwrap_or(&value)
        .strip_suffix(')')
        .unwrap_or_else(|| value.strip_prefix('(').unwrap_or(&value))
        .trim()
        .to_owned();
    country_rows().any(|(_, name)| name == value)
        || COUNTRY_ALIASES.iter().any(|(_, alias)| *alias == value)
        || (value.len() == 2 && country_rows().any(|(code, _)| code.eq_ignore_ascii_case(&value)))
        || alpha3_to_alpha2(&value).is_some()
}

fn contains_any(text: &str, values: &[String]) -> bool {
    values.iter().any(|value| contains_word(text, value))
}

fn contains_word(text: &str, needle: &str) -> bool {
    if needle.trim().is_empty() {
        return false;
    }
    !word_spans(text, needle.trim()).is_empty()
}

fn word_spans(text: &str, needle: &str) -> Vec<(usize, usize)> {
    text.match_indices(needle)
        .filter_map(|(start, matched)| {
            let end = start + matched.len();
            (is_word_boundary(text[..start].chars().next_back())
                && is_word_boundary(text[end..].chars().next()))
            .then_some((start, end))
        })
        .collect()
}

fn is_word_char(character: char) -> bool {
    character.is_alphanumeric() || is_combining_mark(character)
}

fn is_word_boundary(character: Option<char>) -> bool {
    !character.is_some_and(is_word_char)
}

fn country_only_restriction(text: &str, country: &str) -> bool {
    text.match_indices(country).any(|(start, _)| {
        let end = start + country.len();
        let before = text[..start].chars().next_back();
        if before.is_some_and(is_word_char) {
            return false;
        }
        let mut tail = text[end..].trim_start();
        if let Some(rest) = tail
            .strip_prefix("-based")
            .or_else(|| tail.strip_prefix(" based"))
        {
            tail = rest.trim_start();
        }
        for role in ["candidates", "applicants", "residents"] {
            if let Some(rest) = tail.strip_prefix(role) {
                tail = rest.trim_start();
                break;
            }
        }
        tail = tail.strip_prefix('-').unwrap_or(tail).trim_start();
        tail.strip_prefix("only")
            .is_some_and(|rest| !rest.chars().next().is_some_and(is_word_char))
    })
}

fn fold(value: &str) -> String {
    value
        .nfkd()
        .filter(|character| !is_combining_mark(*character))
        .flat_map(char::to_lowercase)
        .map(|character| match character {
            '–' | '—' | '−' => '-',
            _ => character,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn remote_title(title: &str) -> bool {
    let lower = title.to_lowercase();
    lower.match_indices("remote").any(|(start, _)| {
        let before = lower[..start].chars().next_back();
        let end = start + "remote".len();
        let tail = &lower[end..];
        if before.is_some_and(|character| character.is_ascii_alphabetic()) {
            return false;
        }
        if tail.is_empty() || tail.trim_start().starts_with("in ") {
            return true;
        }
        tail.trim_start()
            .chars()
            .next()
            .is_some_and(|character| !character.is_ascii_alphabetic() && !character.is_whitespace())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured_policy(
        onsite_locations: &[&str],
        onsite_countries: &[&str],
        remote_countries: &[&str],
        remote_regions: &[&str],
    ) -> WorkplacePolicy {
        let list = |values: &[&str]| format!("{values:?}");
        let contents = format!(
            "location_filter:\n  workplace_policy:\n    onsite_locations: {}\n    onsite_countries: {}\n    remote_countries: {}\n    remote_regions: {}\n",
            list(onsite_locations),
            list(onsite_countries),
            list(remote_countries),
            list(remote_regions),
        );
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "workplace-policy-test-{}-{id}.yml",
            std::process::id()
        ));
        fs::write(&path, contents).unwrap();
        let policy = load(path.parent().unwrap(), Some(&path)).unwrap().unwrap();
        fs::remove_file(path).unwrap();
        policy
    }

    #[test]
    fn ac_190_remote_and_onsite_policy_uses_country_and_place() {
        let yaml: YamlValue = serde_yaml_ng::from_str(
            "location_filter:\n  workplace_policy:\n    onsite_locations: [Austin]\n    onsite_countries: [US]\n    remote_countries: [US]\n    remote_regions: [North America]\n",
        )
        .unwrap();
        let mapping = yaml.as_mapping().unwrap();
        let location_filter = mapping
            .get(key("location_filter"))
            .unwrap()
            .as_mapping()
            .unwrap();
        let policy = location_filter.get(key("workplace_policy")).unwrap();
        let text = serde_yaml_ng::to_string(&yaml).unwrap();
        let temp =
            std::env::temp_dir().join(format!("workplace-policy-{}.yml", std::process::id()));
        fs::write(&temp, text).unwrap();
        let root = temp.parent().unwrap();
        let loaded = load(root, Some(&temp)).unwrap().unwrap();
        assert!(loaded.eligible("Remote - United States", "Engineer"));
        assert!(!loaded.eligible("Remote - Germany", "Engineer"));
        assert!(loaded.eligible("Austin, TX", "Engineer"));
        assert!(!loaded.eligible("Berlin, Germany", "Engineer"));
        let _ = fs::remove_file(temp);
        let _ = policy;
    }

    #[test]
    fn ac_190_matches_legacy_state_and_country_disambiguation() {
        let us = configured_policy(
            &[
                "Office City",
                "River Bend",
                "Cedar Grove",
                "LA",
                "Berlin",
                "Toronto",
                "Bengaluru",
            ],
            &["US"],
            &["US"],
            &["North America"],
        );
        assert!(us.home_aliases.contains(&"us".to_owned()));
        for state in [
            "AL", "AZ", "AR", "CA", "CO", "DE", "GA", "ID", "IL", "IN", "KY", "LA", "MA", "MD",
            "ME", "MN", "MO", "MS", "MT", "NC", "NE", "NH", "PA", "SC", "SD", "TN", "VA",
        ] {
            assert!(
                us.eligible(&format!("Office City, {state}"), ""),
                "{state} must be recognized as a US state"
            );
        }
        assert!(us.eligible("Remote, SC, US", ""));
        assert!(us.eligible("Office City, SC, USA", ""));
        assert!(us.eligible("Office City, SC | Wilmington, DE", ""));
        assert!(us.eligible("Remote in US", ""));
        assert!(!us.eligible("Remote - US residents are excluded", ""));
        assert!(!us.eligible("Remote - excluding US", ""));
        assert!(!us.eligible("Berlin - Germany(Hybrid)", ""));
        assert!(!us.eligible("Berlin - Germany (Hybrid)", ""));

        let seychelles = configured_policy(
            &["Office City", "Victoria"],
            &["SC"],
            &["SC"],
            &["Worldwide"],
        );
        assert!(!seychelles.eligible("Remote, SC, US", ""));
        assert!(!seychelles.eligible("Office City, SC, US", ""));

        let germany = configured_policy(
            &["Berlin", "Bremen"],
            &["Germany"],
            &["Germany"],
            &["Europe"],
        );
        assert!(germany.eligible("Berlin, BE, DE", ""));
        assert!(germany.eligible("Remote Europe - DE", ""));
        assert!(germany.eligible("Remote Germany, DE", ""));
        assert!(!germany.eligible("Berlin, TX", ""));
        assert!(!germany.eligible("Berlin, TX | Munich, Germany", ""));

        let spain = configured_policy(&["Barcelona"], &["Spain"], &["Spain"], &["Europe"]);
        assert!(!spain.eligible("Remote Europe - DE", ""));
        assert!(!spain.eligible("Remote Europe - DE | Wilmington, DE", ""));
        assert!(spain.eligible("Remote (ES)", ""));

        let spain = configured_policy(
            &["Barcelona"],
            &["Spain"],
            &["Spain"],
            &[
                "Europe",
                "European Union",
                "EU",
                "EMEA",
                "Worldwide",
                "Anywhere",
                "Global",
            ],
        );
        for location in [
            "Barcelona, Spain",
            "Barcelona (Hybrid)",
            "On-site — Barcelona",
            "Remote, Spain",
            "Remote - España",
            "Remote - Europe",
            "Remote in Europe",
            "European Union - Remote",
            "Remote EMEA",
            "Worldwide — Remote",
            "Remote Anywhere",
            "Global Remote",
            "Remote — Germany or Spain",
        ] {
            assert!(
                spain.eligible(location, ""),
                "compatible location: {location}"
            );
        }
        for location in [
            "Remote — Perth, Australia",
            "Remote - Australia",
            "Remote - US only",
            "Remote - UK-only",
            "Remote - Germany only",
            "Remote Europe — UK only",
            "Remote Europe - DE",
            "Remote EU - FRA",
            "Madrid, Spain (Hybrid)",
            "London, UK (Hybrid)",
            "Spain — Onsite",
            "Remote",
            "",
            "Remote CET working hours",
            "Remote EU — excluding Spain",
            "Remote Worldwide except Spain",
            "Remote Europe — Spain excluded",
            "Barcelona, Venezuela",
            "Hybrid Madrid (remote Friday)",
        ] {
            assert!(
                !spain.eligible(location, ""),
                "incompatible location: {location}"
            );
        }
        assert!(spain.eligible("Spain", "Sales Engineer - Remote"));
        assert!(!spain.eligible("Spain", "Remote Sensing Engineer"));
        assert!(spain.eligible("Spain", "Remote Sensing Engineer - Remote"));
    }
}
