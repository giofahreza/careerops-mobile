//! Native parser for LaraJobs' public RSS feed.

use std::sync::LazyLock;

use chrono::DateTime;
use regex::Regex;
use url::Url;

pub(crate) const FEED_URL: &str = "https://larajobs.com/feed";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Posting {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) company: String,
    pub(crate) location: String,
    pub(crate) posted_at: Option<i64>,
}

static ITEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<item\b[^>]*>([\s\S]*?)</item\s*>")
        .expect("valid LaraJobs RSS item expression")
});
static TITLE_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("title"));
static LINK_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("link"));
static PUBDATE_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("pubDate"));
static COMPANY_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("job:company"));
static CREATOR_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("dc:creator"));
static LOCATION_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("job:location"));
static CDATA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^\s*<!\[CDATA\[([\s\S]*?)\]\]>\s*$").expect("valid LaraJobs CDATA expression")
});

fn tag_expression(name: &str) -> Regex {
    let name = regex::escape(name);
    Regex::new(&format!(r"(?is)<{name}\b[^>]*>([\s\S]*?)</{name}\s*>"))
        .expect("valid LaraJobs RSS tag expression")
}

/// Parse the same `<item>` rows the legacy provider exposes to the scanner.
pub(crate) fn parse_feed(xml: &str, fallback_company: &str) -> Vec<Posting> {
    let fallback_company = if fallback_company.trim().is_empty() {
        "LaraJobs"
    } else {
        fallback_company.trim()
    };
    ITEM_RE
        .captures_iter(xml)
        .filter_map(|item| {
            let block = item.get(1)?.as_str();
            let title = tag_text(&TITLE_RE, block);
            if title.is_empty() {
                return None;
            }
            let url = larajobs_url(&tag_text(&LINK_RE, block))?;
            let company = nonempty(tag_text(&COMPANY_RE, block))
                .or_else(|| nonempty(tag_text(&CREATOR_RE, block)))
                .unwrap_or_else(|| fallback_company.to_owned());
            let location = tag_text(&LOCATION_RE, block);
            let posted_at = DateTime::parse_from_rfc2822(&tag_text(&PUBDATE_RE, block))
                .ok()
                .map(|date| date.timestamp_millis());
            Some(Posting {
                title,
                url,
                company,
                location,
                posted_at,
            })
        })
        .collect()
}

fn nonempty(value: String) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.trim().to_owned())
}

fn tag_text(expression: &Regex, block: &str) -> String {
    let Some(inner) = expression
        .captures(block)
        .and_then(|captures| captures.get(1))
        .map(|capture| capture.as_str().trim())
    else {
        return String::new();
    };
    if let Some(cdata) = CDATA_RE
        .captures(inner)
        .and_then(|captures| captures.get(1))
    {
        cdata.as_str().trim().to_owned()
    } else {
        crate::scan_feeds::decode_entities(inner).trim().to_owned()
    }
}

fn larajobs_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    (url.scheme() == "https" && (host == "larajobs.com" || host.ends_with(".larajobs.com")))
        .then(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_397_parser_matches_legacy_feed_rows() {
        let xml = r#"<?xml version="1.0"?>
            <rss xmlns:job="https://larajobs.com/ns/job" xmlns:dc="http://purl.org/dc/elements/1.1/"><channel>
              <item>
                <title>Laravel &amp; Vue Developer</title>
                <link>https://larajobs.com/job/3899</link>
                <pubDate>Thu, 02 Jul 2026 13:09:40 +0000</pubDate>
                <dc:creator><![CDATA[Fallback Co]]></dc:creator>
                <job:company><![CDATA[Acme PHP]]></job:company>
                <job:location><![CDATA[Lakeland, FL]]></job:location>
              </item>
              <item>
                <title>Remote Backend Engineer</title>
                <link><![CDATA[https://jobs.larajobs.com/job/3900]]></link>
                <dc:creator>Only Creator Co</dc:creator>
              </item>
              <item>
                <title>Fallback Engineer</title>
                <link>https://larajobs.com/job/3901</link>
              </item>
              <item><title>Missing link</title></item>
              <item><title>Unsafe</title><link>https://evil.example/job/1</link></item>
              <item><title>HTTP</title><link>http://larajobs.com/job/2</link></item>
              <item><title> </title><link>https://larajobs.com/job/3</link></item>
            </channel></rss>"#;

        let jobs = parse_feed(xml, " Board Name ");
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[0].title, "Laravel & Vue Developer");
        assert_eq!(jobs[0].company, "Acme PHP");
        assert_eq!(jobs[0].location, "Lakeland, FL");
        assert_eq!(jobs[0].url, "https://larajobs.com/job/3899");
        assert_eq!(
            jobs[0].posted_at,
            DateTime::parse_from_rfc2822("Thu, 02 Jul 2026 13:09:40 +0000")
                .ok()
                .map(|date| date.timestamp_millis())
        );
        assert_eq!(jobs[1].company, "Only Creator Co");
        assert_eq!(jobs[1].location, "");
        assert_eq!(jobs[1].posted_at, None);
        assert_eq!(jobs[2].company, "Board Name");
        assert_eq!(parse_feed(xml, "  ")[2].company, "LaraJobs");
        assert!(parse_feed("<html>no feed</html>", "X").is_empty());
    }
}
