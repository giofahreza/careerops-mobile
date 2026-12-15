//! Native parser for NoDesk's public RSS feed.

use std::sync::LazyLock;

use chrono::DateTime;
use regex::Regex;
use url::Url;

pub(crate) const FEED_URL: &str = "https://nodesk.co/remote-jobs/index.xml";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Posting {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) company: String,
    pub(crate) posted_at: Option<i64>,
}

static ITEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<item\b[^>]*>([\s\S]*?)</item\s*>").expect("valid NoDesk RSS item expression")
});
static TITLE_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("title"));
static LINK_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("link"));
static PUBDATE_RE: LazyLock<Regex> = LazyLock::new(|| tag_expression("pubDate"));
static CDATA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^\s*<!\[CDATA\[([\s\S]*?)\]\]>\s*$").expect("valid NoDesk CDATA expression")
});

fn tag_expression(name: &str) -> Regex {
    let name = regex::escape(name);
    Regex::new(&format!(r"(?is)<{name}\b[^>]*>([\s\S]*?)</{name}\s*>"))
        .expect("valid NoDesk RSS tag expression")
}

/// Parse valid RSS rows and preserve NoDesk's title entity decoding passes.
pub(crate) fn parse_feed(xml: &str, fallback_company: &str) -> Vec<Posting> {
    let fallback_company = if fallback_company.trim().is_empty() {
        "NoDesk"
    } else {
        fallback_company.trim()
    };

    ITEM_RE
        .captures_iter(xml)
        .filter_map(|item| {
            let block = item.get(1)?.as_str();
            let title = crate::scan_feeds::decode_entities(&tag_text(&TITLE_RE, block))
                .trim()
                .to_owned();
            if title.is_empty() {
                return None;
            }
            let url = nodesk_url(&tag_text(&LINK_RE, block))?;
            let (title, company) = split_title(&title, fallback_company);
            let posted_at = parse_date(&tag_text(&PUBDATE_RE, block));
            Some(Posting {
                title,
                url,
                company,
                posted_at,
            })
        })
        .collect()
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

fn nodesk_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    (url.scheme() == "https" && (host == "nodesk.co" || host.ends_with(".nodesk.co")))
        .then(|| url.to_string())
}

fn split_title(raw: &str, fallback_company: &str) -> (String, String) {
    let split_at = raw
        .as_bytes()
        .windows(4)
        .enumerate()
        .rev()
        .find(|(index, separator)| *index > 0 && separator.eq_ignore_ascii_case(b" at "))
        .map(|(index, _)| index);
    if let Some(index) = split_at {
        let title = raw[..index].trim();
        let company = raw[index + 4..].trim();
        if !title.is_empty() && !company.is_empty() {
            return (title.to_owned(), company.to_owned());
        }
    }
    (raw.trim().to_owned(), fallback_company.to_owned())
}

fn parse_date(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc2822(value)
        .or_else(|_| DateTime::parse_from_rfc3339(value))
        .ok()
        .map(|date| date.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_398_parser_matches_legacy_feed_rows() {
        let xml = r#"<rss><channel>
            <item><title>Senior Backend Engineer at Acme</title><link>https://nodesk.co/remote-jobs/acme-backend/</link><pubDate>Mon, 02 Jun 2025 12:00:00 GMT</pubDate></item>
            <item><title>Platform Engineer at Example Corp</title><link>https://www.nodesk.co/remote-jobs/example/</link><pubDate>not-a-date</pubDate></item>
            <item><title>Senior Product Manager, Hybrid Platform &amp;amp; Deployment Models at Temporal</title><link>https://nodesk.co/jobs/temporal</link></item>
            <item><title>Engineering at Acme at Group</title><link>https://nodesk.co/jobs/group</link></item>
            <item><title>R&amp;D Engineer at Acme</title><link>https://nodesk.co/jobs/research</link></item>
            <item><title><![CDATA[Finance &amp;amp; Strategy Manager at Johnson &amp;amp; Johnson]]></title><link><![CDATA[https://jobs.nodesk.co/jobs/jnj]]></link></item>
            <item><title>Fallback Engineer</title><link>https://nodesk.co/jobs/fallback</link></item>
            <item><title>Bad Host at Evil Inc</title><link>https://evil.com/job</link></item>
            <item><title>HTTP at Acme</title><link>http://nodesk.co/job</link></item>
            <item><title>Suffix Attack at Evil</title><link>https://nodesk.co.evil.example/job</link></item>
            <item><title></title><link>https://nodesk.co/job/empty</link></item>
            <item><title>Missing URL</title></item>
        </channel></rss>"#;

        let jobs = parse_feed(xml, " Entry Name ");
        assert_eq!(jobs.len(), 7);
        assert_eq!(jobs[0].title, "Senior Backend Engineer");
        assert_eq!(jobs[0].company, "Acme");
        assert_eq!(jobs[0].url, "https://nodesk.co/remote-jobs/acme-backend/");
        assert_eq!(
            jobs[0].posted_at,
            DateTime::parse_from_rfc2822("Mon, 02 Jun 2025 12:00:00 GMT")
                .ok()
                .map(|date| date.timestamp_millis())
        );
        assert_eq!(jobs[1].title, "Platform Engineer");
        assert_eq!(jobs[1].company, "Example Corp");
        assert_eq!(jobs[1].posted_at, None);
        assert_eq!(
            (jobs[2].title.as_str(), jobs[2].company.as_str()),
            (
                "Senior Product Manager, Hybrid Platform & Deployment Models",
                "Temporal"
            )
        );
        assert_eq!(
            (jobs[3].title.as_str(), jobs[3].company.as_str()),
            ("Engineering at Acme", "Group")
        );
        assert_eq!(
            (jobs[4].title.as_str(), jobs[4].company.as_str()),
            ("R&D Engineer", "Acme")
        );
        assert_eq!(
            (jobs[5].title.as_str(), jobs[5].company.as_str()),
            ("Finance &amp; Strategy Manager", "Johnson &amp; Johnson")
        );
        assert_eq!(jobs[5].url, "https://jobs.nodesk.co/jobs/jnj");
        assert_eq!(jobs[6].title, "Fallback Engineer");
        assert_eq!(jobs[6].company, "Entry Name");
        assert!(parse_feed(xml, "  ")[6].company == "NoDesk");
        assert_eq!(
            split_title("QA AT Example", "Fallback"),
            ("QA".to_owned(), "Example".to_owned())
        );
        assert!(parse_feed("<html>no feed</html>", "X").is_empty());
    }
}
