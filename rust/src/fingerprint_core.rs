use std::sync::LazyLock;

use chrono::NaiveDate;
use regex::Regex;
use serde::Serialize;
use sha1::{Digest, Sha1};
use unicode_normalization::UnicodeNormalization;

pub(crate) const MIN_TEXT_UNITS: usize = 200;
pub(crate) const CROSSLIST_THRESHOLD: f64 = 0.92;
const CROSSLIST_WINDOW_MS: i64 = 90 * 24 * 60 * 60 * 1000;

static TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]*(>)?").expect("valid tag regex"));
static ENTITIES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)&[a-z#0-9]+;").expect("valid entity regex"));
static URLS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://\S+").expect("valid URL regex"));
static NON_ALNUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").expect("valid Unicode token regex"));
static MULTI_SPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" {2,}").expect("valid space regex"));
static NON_COMPANY_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{M}\p{N}]+").expect("valid Unicode company regex"));

pub(crate) fn normalize_jd_text(text: &str) -> String {
    let lowercase = text.to_lowercase();
    let no_tags = TAGS.replace_all(&lowercase, |captures: &regex::Captures<'_>| {
        if captures.get(1).is_some() {
            " ".to_owned()
        } else {
            captures[0].to_owned()
        }
    });
    let no_entities = ENTITIES.replace_all(&no_tags, " ");
    let no_urls = URLS.replace_all(&no_entities, " ");
    let alphanumeric = NON_ALNUM.replace_all(&no_urls, " ");
    MULTI_SPACE
        .replace_all(&alphanumeric, " ")
        .trim()
        .to_owned()
}

pub(crate) fn fingerprint_text(text: &str) -> String {
    let normalized = normalize_jd_text(text);
    if normalized.encode_utf16().count() < MIN_TEXT_UNITS {
        return String::new();
    }
    let tokens = normalized.split(' ').collect::<Vec<_>>();
    if tokens.len() < 3 {
        return String::new();
    }
    let mut weights = [0i32; 64];
    for window in tokens.windows(3) {
        let shingle = format!("{} {} {}", window[0], window[1], window[2]);
        let digest = Sha1::digest(shingle.as_bytes());
        for (bit, weight) in weights.iter_mut().enumerate() {
            let byte = digest[bit >> 3];
            *weight += if (byte >> (7 - (bit & 7))) & 1 == 1 {
                1
            } else {
                -1
            };
        }
    }
    let mut fingerprint = 0u64;
    for (bit, weight) in weights.iter().enumerate() {
        if *weight > 0 {
            fingerprint |= 1u64 << (63 - bit);
        }
    }
    format!("{fingerprint:016x}")
}

pub(crate) fn similarity(first: &str, second: &str) -> f64 {
    if !valid_fingerprint(first) || !valid_fingerprint(second) {
        return 0.0;
    }
    let first = u64::from_str_radix(first, 16).unwrap_or_default();
    let second = u64::from_str_radix(second, 16).unwrap_or_default();
    1.0 - f64::from((first ^ second).count_ones()) / 64.0
}

pub(crate) fn valid_fingerprint(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FingerprintHistoryRow {
    pub(crate) url: String,
    pub(crate) date_str: String,
    pub(crate) company: String,
    pub(crate) title: String,
    pub(crate) fingerprint: String,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CrossListingCandidate<'a> {
    pub(crate) url: &'a str,
    pub(crate) company: &'a str,
    pub(crate) title: &'a str,
    pub(crate) description: &'a str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CrossListingMatch {
    pub(crate) offer: CrossListingPosting,
    pub(crate) row: CrossListingHistoryPosting,
    pub(crate) score: f64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CrossListingPosting {
    pub(crate) url: String,
    pub(crate) company: String,
    pub(crate) title: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CrossListingHistoryPosting {
    pub(crate) url: String,
    pub(crate) date_str: String,
    pub(crate) company: String,
    pub(crate) title: String,
}

pub(crate) fn find_cross_listings<'a>(
    candidates: impl IntoIterator<Item = CrossListingCandidate<'a>>,
    history: &[FingerprintHistoryRow],
    now_ms: i64,
) -> Vec<CrossListingMatch> {
    let cutoff = now_ms.saturating_sub(CROSSLIST_WINDOW_MS);
    let recent = history
        .iter()
        .filter_map(|row| {
            if !valid_fingerprint(&row.fingerprint) {
                return None;
            }
            let date = NaiveDate::parse_from_str(&row.date_str, "%Y-%m-%d").ok()?;
            let timestamp = date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
            (timestamp >= cutoff).then_some((row, company_key(&row.company)))
        })
        .collect::<Vec<_>>();

    let mut matches = Vec::new();
    for candidate in candidates {
        let fingerprint = fingerprint_text(candidate.description);
        if fingerprint.is_empty() {
            continue;
        }
        let company = company_key(candidate.company);
        for (row, row_company) in &recent {
            if company == *row_company || candidate.url == row.url {
                continue;
            }
            let score = similarity(&fingerprint, &row.fingerprint);
            if score >= CROSSLIST_THRESHOLD {
                matches.push(CrossListingMatch {
                    offer: CrossListingPosting {
                        url: candidate.url.to_owned(),
                        company: candidate.company.to_owned(),
                        title: candidate.title.to_owned(),
                    },
                    row: CrossListingHistoryPosting {
                        url: row.url.clone(),
                        date_str: row.date_str.clone(),
                        company: row.company.clone(),
                        title: row.title.clone(),
                    },
                    score,
                });
            }
        }
    }
    matches.sort_by(|first, second| {
        second
            .score
            .partial_cmp(&first.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    matches
}

fn company_key(company: &str) -> String {
    let normalized = company
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|character| *character != '\u{0307}')
        .collect::<String>();
    NON_COMPANY_KEY.replace_all(&normalized, "").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_390_fingerprint_matches_legacy_vectors_and_threshold_boundaries() {
        let body = "Hiring engineers to build reliable systems through collaboration and careful testing. ".repeat(5);
        assert_eq!(fingerprint_text(&body), "507bad4abb9c4eaa");
        let html_body = "<p>Hiring &amp; engineering</p> Build reliable systems at https://example.test/jobs/123 with café and 雇用. ".repeat(5);
        assert_eq!(fingerprint_text(&html_body), "1a019144f0156e64");
        assert_eq!(fingerprint_text("short job description"), "");
        assert_eq!(fingerprint_text(&"人".repeat(220)), "");
        assert_eq!(
            similarity("0000000000000000", "000000000000001f"),
            59.0 / 64.0
        );
        assert_eq!(
            similarity("0000000000000000", "000000000000003f"),
            58.0 / 64.0
        );
        assert!(similarity("0000000000000000", "000000000000001f") >= CROSSLIST_THRESHOLD);
        assert!(similarity("0000000000000000", "000000000000003f") < CROSSLIST_THRESHOLD);
    }

    #[test]
    fn ac_390_cross_listing_requires_recent_different_company_and_url() {
        let body = "Hiring engineers to build reliable systems through collaboration and careful testing. ".repeat(5);
        let fingerprint = fingerprint_text(&body);
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-14T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        let near_fingerprint = format!(
            "{:016x}",
            u64::from_str_radix(&fingerprint, 16).unwrap() ^ 0x1f
        );
        let history = vec![
            FingerprintHistoryRow {
                url: "https://jobs.test/same".into(),
                date_str: "2026-12-01".into(),
                company: "Acme, Inc.".into(),
                title: "same company".into(),
                fingerprint: fingerprint.clone(),
            },
            FingerprintHistoryRow {
                url: "https://jobs.test/current".into(),
                date_str: "2026-12-01".into(),
                company: "Other".into(),
                title: "same url".into(),
                fingerprint: fingerprint.clone(),
            },
            FingerprintHistoryRow {
                url: "https://jobs.test/recent".into(),
                date_str: "2026-10-01".into(),
                company: "Other".into(),
                title: "recent".into(),
                fingerprint: fingerprint.clone(),
            },
            FingerprintHistoryRow {
                url: "https://jobs.test/window".into(),
                date_str: "2026-09-15".into(),
                company: "Other".into(),
                title: "at inclusive window boundary".into(),
                fingerprint: near_fingerprint,
            },
            FingerprintHistoryRow {
                url: "https://jobs.test/old".into(),
                date_str: "2026-09-14".into(),
                company: "Other".into(),
                title: "old".into(),
                fingerprint,
            },
            FingerprintHistoryRow {
                url: "https://jobs.test/malformed".into(),
                date_str: "2026-12-01".into(),
                company: "Other".into(),
                title: "malformed fingerprint".into(),
                fingerprint: "BAD".into(),
            },
        ];
        let matches = find_cross_listings(
            [CrossListingCandidate {
                url: "https://jobs.test/current",
                company: "Acme Inc",
                title: "Engineer",
                description: &body,
            }],
            &history,
            now,
        );
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].row.url, "https://jobs.test/recent");
        assert_eq!(matches[1].row.url, "https://jobs.test/window");
        assert_eq!(matches[0].score, 1.0);
        assert_eq!(matches[1].score, 59.0 / 64.0);
    }
}
