use std::sync::LazyLock;

use regex::Regex;

pub(crate) const FEED_URL: &str = "https://cryptocurrencyjobs.co/index.xml";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Posting {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) company: String,
    pub(crate) location: String,
    pub(crate) eligibility_text: Option<String>,
    pub(crate) posted_at: Option<i64>,
}

static RSS_ITEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<item[\s>]").expect("valid CryptocurrencyJobs item separator")
});
static RSS_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<title[^>]*>(?:<!\[CDATA\[([\s\S]*?)\]\]>|([^<]*))</title>")
        .expect("valid CryptocurrencyJobs title tag")
});
static RSS_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<link[^>]*>(?:<!\[CDATA\[([\s\S]*?)\]\]>|([^<]*))</link>")
        .expect("valid CryptocurrencyJobs link tag")
});
static RSS_GUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<guid[^>]*>(?:<!\[CDATA\[([\s\S]*?)\]\]>|([^<]*))</guid>")
        .expect("valid CryptocurrencyJobs guid tag")
});
static RSS_PUBDATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<pubDate[^>]*>(?:<!\[CDATA\[([\s\S]*?)\]\]>|([^<]*))</pubDate>")
        .expect("valid CryptocurrencyJobs pubDate tag")
});
static RSS_DESCRIPTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<description[^>]*>(?:<!\[CDATA\[([\s\S]*?)\]\]>|([^<]*))</description>")
        .expect("valid CryptocurrencyJobs description tag")
});
static TEASER_LOCATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bThis is an? [A-Za-z0-9_-]+(?: [A-Za-z0-9_-]+)? position that\s+([\s\S]+?)\s*\.?\s*$")
        .expect("valid CryptocurrencyJobs teaser clause expression")
});
static TEASER_TRAILING_REMOTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.\s*Work remotely from anywhere\.?$")
        .expect("valid CryptocurrencyJobs trailing remote expression")
});
static WORLDWIDE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^is 100% remote with no geographical restrictions$")
        .expect("valid CryptocurrencyJobs worldwide expression")
});
static BASED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(is remote or )?(?:is |can be )?based in (.+)$")
        .expect("valid CryptocurrencyJobs based-location expression")
});
static REMOTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^can be done remotely anywhere in (.+?)(?: or on-site in (.+))?$")
        .expect("valid CryptocurrencyJobs remote-location expression")
});
static SPLIT_PLACES_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i),\s*(?:or\s+)?|\s+or\s+").expect("valid CryptocurrencyJobs place separator")
});
static CITY_REGION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.*\S)\s+([A-Z]{2})$").expect("valid CryptocurrencyJobs city/region expression")
});

/// Parse RSS using the same acceptance rules used to produce scanner-visible jobs.
pub(crate) fn parse_rss(xml: &str) -> Vec<Posting> {
    let items = RSS_ITEM_RE.find_iter(xml).collect::<Vec<_>>();
    let mut postings = Vec::new();

    for (index, item) in items.iter().enumerate() {
        let end = items
            .get(index + 1)
            .map(|next| next.start())
            .unwrap_or(xml.len());
        let block = &xml[item.end()..end];
        let raw_title = decode_text(&extract_tag(&RSS_TITLE_RE, block));
        if raw_title.is_empty() {
            continue;
        }

        let Some(url) = [
            extract_tag(&RSS_LINK_RE, block),
            extract_tag(&RSS_GUID_RE, block),
        ]
        .into_iter()
        .find(|value| !value.is_empty()) else {
            continue;
        };

        let (title, company) = split_title(&raw_title);
        if title.is_empty() {
            continue;
        }

        let pub_date = extract_tag(&RSS_PUBDATE_RE, block);
        let posted_at = chrono::DateTime::parse_from_rfc2822(&pub_date)
            .ok()
            .map(|date| date.timestamp_millis())
            .filter(|timestamp| *timestamp != 0);
        let teaser = decode_text(&extract_tag(&RSS_DESCRIPTION_RE, block));
        let eligibility_text = teaser_location_clause(&teaser);
        let location = location_from_clause(&eligibility_text);

        postings.push(Posting {
            title,
            url,
            company,
            location,
            eligibility_text: (!eligibility_text.is_empty()).then_some(eligibility_text),
            posted_at,
        });
    }

    postings
}

fn extract_tag(expression: &Regex, block: &str) -> String {
    expression
        .captures(block)
        .and_then(|captures| captures.get(1).or_else(|| captures.get(2)))
        .map(|value| value.as_str().trim().to_owned())
        .unwrap_or_default()
}

fn decode_text(value: &str) -> String {
    crate::scan_feeds::decode_entities(&crate::scan_feeds::decode_entities(value))
}

fn split_title(raw: &str) -> (String, String) {
    const SEPARATOR: &str = " at ";
    let Some(index) = raw.rfind(SEPARATOR).filter(|index| *index > 0) else {
        return (raw.trim().to_owned(), String::new());
    };
    (
        raw[..index].trim().to_owned(),
        raw[index + SEPARATOR.len()..].trim().to_owned(),
    )
}

fn teaser_location_clause(teaser: &str) -> String {
    TEASER_LOCATION_RE
        .captures(teaser)
        .and_then(|captures| captures.get(1))
        .map(|value| {
            value
                .as_str()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

pub(crate) fn location_from_clause(clause: &str) -> String {
    let clause = TEASER_TRAILING_REMOTE_RE
        .replace(clause, "")
        .trim()
        .to_owned();
    if WORLDWIDE_RE.is_match(&clause) {
        return "Remote (worldwide)".to_owned();
    }

    if let Some(captures) = BASED_RE.captures(&clause) {
        let mut places = Vec::new();
        if captures.get(1).is_some() {
            places.push("Remote".to_owned());
        }
        if let Some(raw_places) = captures.get(2) {
            places.extend(split_places(raw_places.as_str()).map(city_region));
        }
        return places.join("; ");
    }

    if let Some(captures) = REMOTE_RE.captures(&clause) {
        let regions = captures
            .get(1)
            .map(|value| split_places(value.as_str()).collect::<Vec<_>>())
            .unwrap_or_default();
        if regions.is_empty() {
            return String::new();
        }
        let onsite = captures
            .get(2)
            .map(|value| {
                split_places(value.as_str())
                    .map(city_region)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut locations = vec![format!("Remote ({})", regions.join(", "))];
        locations.extend(onsite);
        return locations.join("; ");
    }

    String::new()
}

fn split_places(value: &str) -> impl Iterator<Item = String> + '_ {
    SPLIT_PLACES_RE.split(value).filter_map(|place| {
        let place = place.trim();
        let place = place
            .get(..4)
            .filter(|prefix| prefix.eq_ignore_ascii_case("the "))
            .map_or(place, |_| &place[4..])
            .trim();
        (!place.is_empty()).then(|| place.to_owned())
    })
}

fn city_region(place: String) -> String {
    CITY_REGION_RE
        .captures(&place)
        .map(|captures| format!("{}, {}", &captures[1], &captures[2]))
        .unwrap_or(place)
}
