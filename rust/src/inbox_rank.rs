use std::{collections::HashSet, sync::OnceLock};

use regex::{Regex, RegexBuilder};
use serde_yaml_ng::Value as YamlValue;

#[derive(Clone, Debug, Default)]
pub(crate) struct FitTargets {
    roles: Vec<String>,
    places: Vec<String>,
    wants_remote: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Fit {
    pub score: f64,
}

pub(crate) fn targets_from_profile(profile: &YamlValue) -> FitTargets {
    let roles_block = get(profile, "target_roles");
    let mut roles = Vec::new();
    if let Some(mapping) = roles_block.and_then(YamlValue::as_mapping) {
        if let Some(values) = mapping
            .get(YamlValue::String("primary".into()))
            .and_then(YamlValue::as_sequence)
        {
            roles.extend(
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_owned)),
            );
        }
        if let Some(values) = mapping
            .get(YamlValue::String("archetypes".into()))
            .and_then(YamlValue::as_sequence)
        {
            roles.extend(values.iter().filter_map(|value| {
                get(value, "name")
                    .and_then(YamlValue::as_str)
                    .map(str::to_owned)
            }));
        }
    }

    let location = get(profile, "location");
    let candidate = get(profile, "candidate");
    let places = [
        get(location.unwrap_or(&YamlValue::Null), "city"),
        get(location.unwrap_or(&YamlValue::Null), "country"),
        get(candidate.unwrap_or(&YamlValue::Null), "location"),
    ]
    .into_iter()
    .flatten()
    .filter_map(YamlValue::as_str)
    .map(str::trim)
    .filter(|value| value.chars().count() >= 3)
    .map(str::to_owned)
    .collect();

    let compensation = get(profile, "compensation");
    let remote_text = [
        get(
            compensation.unwrap_or(&YamlValue::Null),
            "location_flexibility",
        ),
        get(location.unwrap_or(&YamlValue::Null), "onsite_availability"),
    ]
    .into_iter()
    .flatten()
    .filter_map(YamlValue::as_str)
    .collect::<Vec<_>>()
    .join(" ");
    let wants_remote = get(location.unwrap_or(&YamlValue::Null), "remote")
        .and_then(YamlValue::as_bool)
        .unwrap_or(false)
        || remote_text.to_lowercase().contains("remote");

    FitTargets {
        roles,
        places,
        wants_remote,
    }
}

pub(crate) fn score_posting(title: &str, location: &str, targets: &FitTargets) -> Option<Fit> {
    let title_tokens = token_set(title);
    let mut score = 0.0;
    let mut has_clause = false;
    if let Some(points) = title_points(title, &title_tokens, &targets.roles) {
        score += points as f64;
        has_clause = true;
    }
    if targets.wants_remote && contains_word(location, "remote", true) {
        score += 1.0;
        has_clause = true;
    }
    if let Some(place) = targets
        .places
        .iter()
        .filter(|place| place.chars().count() >= 3)
        .max_by_key(|place| place.len())
        && contains_word(location, place, true)
    {
        score += 1.0;
        has_clause = true;
    }
    has_clause.then_some(Fit {
        score: score.min(5.0),
    })
}

fn get<'a>(value: &'a YamlValue, key: &str) -> Option<&'a YamlValue> {
    value.as_mapping()?.get(YamlValue::String(key.to_owned()))
}

fn token_set(text: &str) -> HashSet<String> {
    static TOKEN_PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = TOKEN_PATTERN
        .get_or_init(|| Regex::new(r"[\p{L}\p{N}+#.]+").expect("valid tokenizer regex"));
    let seniority = [
        "junior",
        "jr",
        "mid",
        "middle",
        "senior",
        "sr",
        "staff",
        "principal",
        "lead",
        "head",
        "chief",
        "associate",
        "assistant",
        "intern",
        "internship",
        "entry",
        "level",
        "ii",
        "iii",
        "iv",
    ];
    pattern
        .find_iter(text)
        .map(|found| found.as_str().trim_end_matches('.').to_lowercase())
        .filter(|token| token.chars().count() > 1 && !seniority.contains(&token.as_str()))
        .collect()
}

fn title_points(title: &str, title_tokens: &HashSet<String>, roles: &[String]) -> Option<u8> {
    if title_tokens.is_empty() {
        return None;
    }
    let mut best: Option<(u8, f64, usize)> = None;
    for role in roles.iter().filter(|role| !role.trim().is_empty()) {
        let phrase = role.trim();
        let role_tokens = token_set(phrase);
        if role_tokens.is_empty() {
            continue;
        }
        let hits = role_tokens
            .iter()
            .filter(|token| title_tokens.contains(*token))
            .count();
        let ratio = hits as f64 / role_tokens.len() as f64;
        let phrase_hit = title.to_lowercase().contains(&phrase.to_lowercase());
        let points = if phrase_hit || hits == role_tokens.len() {
            3
        } else if ratio >= 0.6 {
            2
        } else if ratio >= 0.34 {
            1
        } else {
            continue;
        };
        let candidate = (points, ratio, phrase.chars().count());
        let replace = best.is_none_or(|current| {
            candidate.0 > current.0
                || (candidate.0 == current.0 && candidate.1 > current.1)
                || (candidate.0 == current.0 && candidate.1 == current.1 && candidate.2 > current.2)
        });
        if replace {
            best = Some(candidate);
        }
    }
    best.map(|candidate| candidate.0)
}

fn contains_word(haystack: &str, needle: &str, case_insensitive: bool) -> bool {
    let pattern = format!(
        r"(?:^|[^\p{{L}}\p{{N}}]){}(?:$|[^\p{{L}}\p{{N}}])",
        regex::escape(needle.trim())
    );
    RegexBuilder::new(&pattern)
        .case_insensitive(case_insensitive)
        .build()
        .is_ok_and(|regex| regex.is_match(haystack))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_189_profile_fit_keeps_unranked_distinct_from_zero() {
        let profile: YamlValue = serde_yaml_ng::from_str(
            "target_roles:\n  primary: [Senior Data Analyst]\nlocation:\n  city: Austin\n  remote: true\n",
        )
        .unwrap();
        let targets = targets_from_profile(&profile);
        assert_eq!(
            score_posting("Senior Data Analyst", "Remote", &targets)
                .unwrap()
                .score,
            4.0
        );
        assert!(score_posting("Office Manager", "Berlin", &targets).is_none());
    }
}
