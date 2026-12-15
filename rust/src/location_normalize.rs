use std::{collections::HashMap, sync::OnceLock};

use regex::Regex;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::workplace_policy::canonical_country_name;

const US_METRO_SPEC: &str = include_str!("us_metros.tsv");

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct NormalizedLocation {
    pub location: String,
    pub work_mode: String,
    pub metro: String,
}

pub(crate) fn normalize_location(raw: &str) -> NormalizedLocation {
    let mut places = Vec::new();
    let mut metros = Vec::new();
    let mut work_mode = String::new();
    let mut remote = false;

    for segment in raw.split([';', '|', '\u{00b7}']).map(collapse_whitespace) {
        let mode = mode_only_re()
            .captures(&segment)
            .or_else(|| mode_suffix_re().captures(&segment));
        if let Some(mode) = mode {
            let label = mode.get(1).map(|value| value.as_str()).unwrap_or_default();
            if label.eq_ignore_ascii_case("hybrid") {
                work_mode = "hybrid".to_owned();
            } else if work_mode.is_empty() {
                work_mode = "onsite".to_owned();
            }
        }

        let unmarked = if mode_only_re().is_match(&segment) {
            String::new()
        } else {
            mode_suffix_re().replace(&segment, "").trim().to_owned()
        };
        let text = remote_suffix_re().replace(&unmarked, "").trim().to_owned();
        let remote_here = text != unmarked;
        if remote_here {
            remote = true;
        }
        if text.is_empty() {
            continue;
        }

        let place = if remote_here {
            canonical_remote(&text).unwrap_or_else(|| canonical_place(&text))
        } else {
            canonical_place(&text)
        };
        if remote_here || remote_mode_re().is_match(&place) {
            remote = true;
        }
        if !places.contains(&place) {
            if let Some(metro) = metro_of_place(&place)
                && !metros.contains(&metro)
            {
                metros.push(metro);
            }
            places.push(place);
        }
    }

    if work_mode.is_empty() && remote {
        work_mode = "remote".to_owned();
    }

    NormalizedLocation {
        location: places.join("; "),
        work_mode,
        metro: metros.join("; "),
    }
}

fn canonical_remote(region: &str) -> Option<String> {
    let region = region.trim();
    if region.is_empty() {
        return Some("Remote".to_owned());
    }
    let country = named_country(region)?;
    Some(if country == "United States" {
        "Remote (US)".to_owned()
    } else {
        format!("Remote ({country})")
    })
}

fn canonical_place(place: &str) -> String {
    if let Some(remote) = remote_re().captures(place) {
        let region = remote
            .get(1)
            .map(|value| value.as_str())
            .unwrap_or_default();
        if let Some(place) = canonical_remote(region) {
            return place;
        }
    }
    if multiple_locations_re().is_match(place) {
        return "Multiple Locations".to_owned();
    }
    if place
        .rsplit_once(',')
        .is_some_and(|(_, last)| fold(last.trim()) == "georgia")
    {
        return place.to_owned();
    }

    let parts = place.split(',').map(str::trim).collect::<Vec<_>>();
    if !(2..=3).contains(&parts.len()) || parts.iter().any(|part| part.is_empty()) {
        return place.to_owned();
    }
    let city = parts[0];
    if parts.len() == 3 {
        let last = strip_zip(parts[2]);
        if state_codes().contains(&fold(&last)) {
            return place.to_owned();
        }
        let Some(country) = canonical_country_name(&last) else {
            return place.to_owned();
        };
        if country == "United States" {
            return state_code(&strip_zip(parts[1]))
                .map(|state| format!("{city}, {state}"))
                .unwrap_or_else(|| place.to_owned());
        }
        return format!("{city}, {country}");
    }

    let region = strip_zip(parts[1]);
    if let Some(state) = state_code(&region) {
        return format!("{city}, {state}");
    }
    named_country(&region)
        .map(|country| format!("{city}, {country}"))
        .unwrap_or_else(|| place.to_owned())
}

fn named_country(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() == 2 && !value.eq_ignore_ascii_case("us") && !value.eq_ignore_ascii_case("uk") {
        return None;
    }
    canonical_country_name(value)
}

fn strip_zip(value: &str) -> String {
    zip_re().replace(value.trim(), "").trim().to_owned()
}

fn state_code(value: &str) -> Option<String> {
    let value = fold(&strip_zip(value));
    let states = [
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
    if value.len() == 2
        && states
            .iter()
            .any(|(_, code)| code.eq_ignore_ascii_case(&value))
    {
        return Some(value.to_ascii_uppercase());
    }
    states
        .iter()
        .find(|(name, _)| *name == value)
        .map(|(_, code)| (*code).to_owned())
}

fn state_codes() -> &'static std::collections::HashSet<String> {
    static CODES: OnceLock<std::collections::HashSet<String>> = OnceLock::new();
    CODES.get_or_init(|| {
        [
            "al", "ak", "az", "ar", "ca", "co", "ct", "de", "dc", "fl", "ga", "hi", "id", "il",
            "in", "ia", "ks", "ky", "la", "me", "md", "ma", "mi", "mn", "ms", "mo", "mt", "ne",
            "nv", "nh", "nj", "nm", "ny", "nc", "nd", "oh", "ok", "or", "pa", "ri", "sc", "sd",
            "tn", "tx", "ut", "vt", "va", "wa", "wv", "wi", "wy",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    })
}

fn metro_of_place(place: &str) -> Option<String> {
    let captures = metro_place_re().captures(place)?;
    let city = captures.get(1)?.as_str();
    let state = captures.get(2)?.as_str();
    metro_map().get(&city_key(city, state)).cloned()
}

fn metro_map() -> &'static HashMap<String, String> {
    static MAP: OnceLock<HashMap<String, String>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut map = HashMap::new();
        for line in US_METRO_SPEC
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let entries = line.split('|').collect::<Vec<_>>();
            let Some((metro_city, metro_state)) = entries[0].rsplit_once(", ") else {
                continue;
            };
            let metro = entries[0].to_owned();
            for entry in entries {
                let (city, state) = entry.rsplit_once(", ").unwrap_or((entry, metro_state));
                map.insert(city_key(city, state), metro.clone());
            }
            map.insert(city_key(metro_city, metro_state), metro);
        }
        map
    })
}

fn city_key(city: &str, state: &str) -> String {
    let city = city.to_lowercase().replace('.', "");
    let city = city
        .strip_prefix("saint ")
        .map_or(city.clone(), |rest| format!("st {rest}"));
    format!("{city}|{}", state.to_ascii_lowercase())
}

fn fold(value: &str) -> String {
    value
        .nfkd()
        .filter(|character| !is_combining_mark(*character))
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .replace(['–', '—', '−'], "-")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn multiple_locations_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?i)^(?:\d+\+? locations|multiple locations)$").unwrap())
}

fn remote_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^(?:remote|work from home)(?:(?:\s*[-,:(–—]\s*|\s+in\s+|\s+)(.*?)\)?)?$")
            .unwrap()
    })
}

fn remote_suffix_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)\s*(?:\(|-\s+|,\s*)(?:remote|work from home)\)?$").unwrap()
    })
}

fn remote_mode_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?i)^(?:remote|work from home)(?:$|\s*[-,:(–—])").unwrap())
}

fn mode_only_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(?i)^(?:(hybrid)|on[- ]?site|in[- ]office)$").unwrap())
}

fn mode_suffix_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)\s*(?:\(|-\s+|,\s*)(hybrid|on[- ]?site|in[- ]office)\)?$").unwrap()
    })
}

fn zip_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"\s+\d{5}(?:-\d{4})?$").unwrap())
}

fn metro_place_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"^(.+), ([A-Z]{2})$").unwrap())
}

#[cfg(test)]
mod tests {
    use super::normalize_location;

    #[test]
    fn matches_the_legacy_location_normalization_fixtures() {
        let canonical = [
            ("Austin, TX", "Austin, TX"),
            ("Austin, Texas", "Austin, TX"),
            ("Austin, Texas, United States", "Austin, TX"),
            ("Austin, TX, USA", "Austin, TX"),
            ("Austin, TX 78701", "Austin, TX"),
            ("Washington, District of Columbia", "Washington, DC"),
            ("Atlanta, Georgia, United States", "Atlanta, GA"),
            ("Bengaluru, Karnataka, India", "Bengaluru, India"),
            ("London, England, GB", "London, United Kingdom"),
            ("London, UK", "London, United Kingdom"),
            ("Remote - US", "Remote (US)"),
            ("Remote (United States)", "Remote (US)"),
            ("Remote in Germany", "Remote (Germany)"),
            ("remote", "Remote"),
            ("3 Locations", "Multiple Locations"),
            (
                "Austin, Texas | London, UK",
                "Austin, TX; London, United Kingdom",
            ),
            ("Austin, TX · Austin, Texas", "Austin, TX"),
        ];
        for (raw, expected) in canonical {
            assert_eq!(normalize_location(raw).location, expected, "{raw}");
        }

        let unchanged = [
            "Tbilisi, Georgia",
            "Atlanta, Fulton County, Georgia",
            "Bengaluru, Karnataka, IN",
            "Chicago, Cook County, IL",
            "Toronto, ON, CA",
            "Toronto, ON",
            "Regina, SK",
            "Adelaide, SA",
            "Recife, PE",
            "Berlin, DE",
            "Remote - CA",
            "Remote - Austin, TX",
            "Remotely",
            "Remote Sensing Lab",
            "US - Austin (78701)",
            "Austin",
            "bangalore",
            "北京市",
            "N/A",
        ];
        for raw in unchanged {
            assert_eq!(normalize_location(raw).location, raw, "{raw}");
        }
    }

    #[test]
    fn matches_legacy_work_mode_and_metro_fixtures() {
        assert_eq!(
            normalize_location("New York, NY · Hybrid"),
            super::NormalizedLocation {
                location: "New York, NY".to_owned(),
                work_mode: "hybrid".to_owned(),
                metro: "New York, NY".to_owned(),
            }
        );
        assert_eq!(
            normalize_location("Austin, TX (On-site)"),
            super::NormalizedLocation {
                location: "Austin, TX".to_owned(),
                work_mode: "onsite".to_owned(),
                metro: "Austin, TX".to_owned(),
            }
        );
        assert_eq!(
            normalize_location("Round Rock, TX (Remote)"),
            super::NormalizedLocation {
                location: "Round Rock, TX".to_owned(),
                work_mode: "remote".to_owned(),
                metro: "Austin, TX".to_owned(),
            }
        );
        assert_eq!(
            normalize_location("(Work from home)"),
            super::NormalizedLocation {
                location: String::new(),
                work_mode: "remote".to_owned(),
                metro: String::new(),
            }
        );
        assert_eq!(normalize_location("Austin or Remote").work_mode, "");
        assert_eq!(
            normalize_location("Saint Paul, MN").metro,
            "Minneapolis, MN"
        );
        assert_eq!(
            normalize_location("Overland Park, KS").metro,
            "Kansas City, MO"
        );
        assert_eq!(
            normalize_location("Round Rock, TX; Naperville, IL").metro,
            "Austin, TX; Chicago, IL"
        );
        assert_eq!(normalize_location("Georgetown, KY").metro, "");
    }

    #[test]
    fn normalizes_remote_us_and_metro_locations() {
        assert_eq!(
            normalize_location("Remote Spain"),
            super::NormalizedLocation {
                location: "Remote (Spain)".to_owned(),
                work_mode: "remote".to_owned(),
                metro: String::new(),
            }
        );
        assert_eq!(
            normalize_location("Austin, Texas, United States"),
            super::NormalizedLocation {
                location: "Austin, TX".to_owned(),
                work_mode: String::new(),
                metro: "Austin, TX".to_owned(),
            }
        );
        assert_eq!(
            normalize_location("London, England, GB"),
            super::NormalizedLocation {
                location: "London, United Kingdom".to_owned(),
                work_mode: String::new(),
                metro: String::new(),
            }
        );
        assert_eq!(
            normalize_location("Round Rock, TX (Remote); Dallas, TX (Hybrid)"),
            super::NormalizedLocation {
                location: "Round Rock, TX; Dallas, TX".to_owned(),
                work_mode: "hybrid".to_owned(),
                metro: "Austin, TX; Dallas, TX".to_owned(),
            }
        );
        assert_eq!(
            normalize_location("United States (Remote)"),
            super::NormalizedLocation {
                location: "Remote (US)".to_owned(),
                work_mode: "remote".to_owned(),
                metro: String::new(),
            }
        );
        assert_eq!(
            normalize_location("Remote - Austin, TX"),
            super::NormalizedLocation {
                location: "Remote - Austin, TX".to_owned(),
                work_mode: "remote".to_owned(),
                metro: String::new(),
            }
        );
    }
}
