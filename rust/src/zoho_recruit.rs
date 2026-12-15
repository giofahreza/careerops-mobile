use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use url::Url;

const BOARD_PATH: &str = "/jobs/Careers";

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Listing {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) company: String,
    pub(crate) location: String,
    pub(crate) description: Option<String>,
    pub(crate) posted_at: Option<i64>,
    pub(crate) external_id: Option<String>,
    pub(crate) salary: Option<crate::scan_feeds::Salary>,
    list_currency: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct DetailSalary {
    min: f64,
    max: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    currency: Option<String>,
}

static ZOHO_HOST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-z0-9][a-z0-9-]*\.zohorecruit\.(?:com|ca|eu|in|com\.au|jp|sa|com\.cn)$")
        .expect("valid Zoho Recruit host expression")
});
static INPUT_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<input\b(?:[^>"']|"[^"]*"|'[^']*')*>"#)
        .expect("valid Zoho Recruit input tag expression")
});
static ID_ATTRIBUTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)(?:^|\s)id\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s/>]+))"#)
        .expect("valid Zoho Recruit id attribute expression")
});
static VALUE_ATTRIBUTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)(?:^|\s)value\s*=\s*(?:"([^"]*)"|'([^']*)')"#)
        .expect("valid Zoho Recruit value attribute expression")
});
static PAGE_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<title[^>]*>([^<]*)</title>")
        .expect("valid Zoho Recruit page-title expression")
});

/// Resolve the same fixed list URL as the legacy provider. Only the hostname
/// survives; an entry's configured path and port do not affect the board.
pub(crate) fn board_url(entry: &Value) -> Result<String, String> {
    let raw = nonempty_string(entry.get("careers_url"))
        .or_else(|| nonempty_string(entry.get("api")))
        .ok_or_else(|| missing_board_error(entry))?;
    let url = Url::parse(raw).map_err(|_| missing_board_error(entry))?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https" || !supports_host(host) {
        return Err(missing_board_error(entry));
    }
    Ok(format!("https://{host}{BOARD_PATH}"))
}

pub(crate) fn supports_host(host: &str) -> bool {
    ZOHO_HOST_RE.is_match(host)
}

/// Parse one server-rendered Zoho Recruit list page into open normalized jobs.
/// Missing/invalid list markup is an error; an explicit empty JSON array is a
/// successful empty board.
pub(crate) fn parse_list_page(
    html: &str,
    board_url: &str,
    company: &str,
) -> Result<Vec<Listing>, String> {
    if html.trim().is_empty() {
        return Err("zoho-recruit: empty careers page".to_owned());
    }

    let Some(value) = list_input_value(html) else {
        let title = PAGE_TITLE_RE
            .captures(html)
            .and_then(|captures| captures.get(1))
            .map(|value| {
                crate::portal_fix::decode_html_entities(value.as_str())
                    .trim()
                    .to_owned()
            })
            .filter(|value| !value.is_empty());
        let page = title
            .map(|title| format!(" (page title: \"{title}\")"))
            .unwrap_or_default();
        return Err(format!(
            "zoho-recruit: no id=\"jobs\" input on {BOARD_PATH} — an unknown tenant, or one with only the legacy career site, which is not supported{page}"
        ));
    };

    let decoded = crate::portal_fix::decode_html_entities(value.unwrap_or_default());
    let (decoded, invalid_surrogate_marker) = mark_lone_json_surrogates(&decoded);
    let records: Value = serde_json::from_str(&decoded)
        .map_err(|error| format!("zoho-recruit: id=\"jobs\" value is not JSON ({error})"))?;
    let Some(records) = records.as_array() else {
        let got = match &records {
            Value::Object(object) => format!(
                "{{{}}}",
                object
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Null => "object".to_owned(),
            value => value_type(value).to_owned(),
        };
        return Err(format!(
            "zoho-recruit: id=\"jobs\" value is not an array, got: {got}"
        ));
    };

    let mut seen = std::collections::HashSet::new();
    let mut listings = Vec::new();
    for record in records {
        let Some(listing) = normalize_record(record, board_url, company, invalid_surrogate_marker)
        else {
            continue;
        };
        if seen.insert(listing.url.clone()) {
            listings.push(listing);
        }
    }
    Ok(listings)
}

fn list_input_value(html: &str) -> Option<Option<&str>> {
    for tag in INPUT_TAG_RE.find_iter(html).map(|capture| capture.as_str()) {
        let is_jobs = ID_ATTRIBUTE_RE
            .captures(tag)
            .and_then(|captures| {
                captures
                    .get(1)
                    .or_else(|| captures.get(2))
                    .or_else(|| captures.get(3))
            })
            .is_some_and(|value| value.as_str().eq_ignore_ascii_case("jobs"));
        if !is_jobs {
            continue;
        }
        return Some(
            VALUE_ATTRIBUTE_RE
                .captures(tag)
                .and_then(|captures| captures.get(1).or_else(|| captures.get(2)))
                .map(|value| value.as_str()),
        );
    }
    None
}

fn mark_lone_json_surrogates(source: &str) -> (String, char) {
    let lowercase = source.to_ascii_lowercase();
    let marker = (0xE000..=0xF8FF)
        .filter_map(char::from_u32)
        .find(|marker| {
            let escaped = format!(r"\u{:04x}", *marker as u32);
            !source.contains(*marker) && !lowercase.contains(&escaped)
        })
        .unwrap_or('\u{E000}');

    let bytes = source.as_bytes();
    let marker_encoded = marker.to_string();
    let marker_bytes = marker_encoded.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if !in_string {
            output.push(byte);
            in_string = byte == b'"';
            index += 1;
            continue;
        }
        if byte == b'"' {
            output.push(byte);
            in_string = false;
            index += 1;
            continue;
        }
        if byte != b'\\' || bytes.get(index + 1) != Some(&b'u') {
            output.push(byte);
            if byte == b'\\' && index + 1 < bytes.len() {
                index += 1;
                output.push(bytes[index]);
            }
            index += 1;
            continue;
        }

        let Some(code_unit) = json_hex_unit(bytes, index) else {
            output.push(byte);
            index += 1;
            continue;
        };
        if (0xD800..=0xDBFF).contains(&code_unit) {
            let paired_low = index + 12 <= bytes.len()
                && bytes[index + 6] == b'\\'
                && bytes[index + 7] == b'u'
                && json_hex_unit(bytes, index + 6)
                    .is_some_and(|unit| (0xDC00..=0xDFFF).contains(&unit));
            if paired_low {
                output.extend_from_slice(&bytes[index..index + 12]);
                index += 12;
            } else {
                output.extend_from_slice(marker_bytes);
                index += 6;
            }
        } else if (0xDC00..=0xDFFF).contains(&code_unit) {
            output.extend_from_slice(marker_bytes);
            index += 6;
        } else {
            output.extend_from_slice(&bytes[index..index + 6]);
            index += 6;
        }
    }
    (
        String::from_utf8(output).expect("surrogate replacement preserves valid UTF-8"),
        marker,
    )
}

fn json_hex_unit(bytes: &[u8], index: usize) -> Option<u16> {
    if bytes.get(index..index + 2)? != b"\\u" {
        return None;
    }
    let raw = std::str::from_utf8(bytes.get(index + 2..index + 6)?).ok()?;
    u16::from_str_radix(raw, 16).ok()
}

fn normalize_record(
    record: &Value,
    board_url: &str,
    company: &str,
    invalid_surrogate_marker: char,
) -> Option<Listing> {
    if !record.is_object()
        || record.get("Is_Locked") == Some(&Value::Bool(true))
        || record.get("Publish") == Some(&Value::Bool(false))
    {
        return None;
    }

    let title = nonempty_string(record.get("Posting_Title"))
        .or_else(|| nonempty_string(record.get("Job_Opening_Name")))?;
    let id = match record.get("id")? {
        Value::String(value) if !value.contains(invalid_surrogate_marker) => {
            value.trim().to_owned()
        }
        Value::String(_) => return None,
        Value::Number(value) => value.to_string(),
        _ => String::new(),
    };
    if id.is_empty() {
        return None;
    }

    let url = format!("{board_url}/{}", encode_component(&id));
    let mut location_parts = Vec::new();
    for key in ["City", "State", "Country"] {
        if let Some(value) = nonempty_string(record.get(key))
            && !location_parts
                .iter()
                .any(|existing: &String| existing == value)
        {
            location_parts.push(value.replace(invalid_surrogate_marker, "\u{FFFD}"));
        }
    }
    if record.get("Remote_Job") == Some(&Value::Bool(true))
        && !location_parts.iter().any(|value| value == "Remote")
    {
        location_parts.push("Remote".to_owned());
    }
    let description = nonempty_string(record.get("Job_Description"))
        .map(crate::scan_feeds::html_to_text)
        .map(|value| value.replace(invalid_surrogate_marker, "\u{FFFD}"))
        .filter(|value| !value.is_empty());
    let posted_at = record
        .get("Date_Opened")
        .and_then(Value::as_str)
        .and_then(crate::scan_feeds::parse_epoch_ms_local);

    Some(Listing {
        title: title.replace(invalid_surrogate_marker, "\u{FFFD}"),
        url,
        company: company.trim().to_owned(),
        location: location_parts.join(", "),
        description,
        posted_at,
        external_id: Some(id),
        salary: None,
        list_currency: nonempty_string(record.get("Currency")).map(str::to_owned),
    })
}

/// Read the optional detail-enrichment switch and bounded request count using
/// the legacy `fetchDetails` and `detailLimit` coercion rules.
pub(crate) fn detail_config(entry: &Value) -> (bool, usize) {
    let config = entry.get("zohoRecruit");
    let enabled = config
        .and_then(|config| config.get("fetchDetails"))
        .is_some_and(|value| value == &Value::Bool(true));
    let limit = config
        .and_then(|config| config.get("detailLimit"))
        .and_then(legacy_number)
        .map(|value| value.trunc().clamp(1.0, 100.0) as usize)
        .unwrap_or(25);
    (enabled, limit)
}

fn legacy_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null | Value::Bool(_) => None,
        Value::Number(value) => value.as_f64().filter(|value| value.is_finite()),
        Value::String(value) => {
            let value = value.trim();
            if value.is_empty() {
                None
            } else {
                value.parse::<f64>().ok().filter(|value| value.is_finite())
            }
        }
        Value::Array(values) if values.is_empty() => None,
        Value::Array(values) if values.len() == 1 => match &values[0] {
            Value::Null => None,
            Value::String(value) => value.trim().parse::<f64>().ok(),
            Value::Number(value) => value.as_f64(),
            _ => None,
        },
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Best-effort detail enrichment. A malformed page, mismatched/closed record,
/// missing field, or unusable salary leaves the list row intact.
pub(crate) fn enrich_detail(listing: &mut Listing, html: &str) {
    let Some(expected_id) = listing.external_id.as_deref() else {
        return;
    };
    let Some(record) = crate::jd_fetch::parse_zoho_detail_record(html, expected_id) else {
        return;
    };
    if record.get("Is_Locked") == Some(&Value::Bool(true))
        || record.get("Publish") == Some(&Value::Bool(false))
    {
        return;
    }

    if let Some(description) = record
        .get("Job_Description")
        .and_then(Value::as_str)
        .map(crate::scan_feeds::html_to_text)
        .filter(|description| !description.is_empty())
    {
        listing.description = Some(description);
    }
    if listing.posted_at.is_none() {
        listing.posted_at = record
            .get("Date_Opened")
            .and_then(Value::as_str)
            .and_then(crate::scan_feeds::parse_epoch_ms_local);
    }
    if let Some(salary) = record
        .get("Salary")
        .and_then(Value::as_str)
        .and_then(|text| parse_zoho_salary(text, listing.list_currency.as_deref()))
    {
        listing.salary = Some(crate::scan_feeds::zoho_salary(
            salary.min,
            salary.max,
            salary.currency,
        ));
    }
}

pub(crate) fn parse_zoho_salary(text: &str, list_currency: Option<&str>) -> Option<DetailSalary> {
    let text = text.trim();
    if text.is_empty() || has_nonannual_period(text) {
        return None;
    }

    let currency = match named_currency(text) {
        Ok(Some(currency)) => Some(currency),
        Ok(None) => list_currency
            .filter(|currency| {
                currency.len() == 3 && currency.bytes().all(|byte| byte.is_ascii_alphabetic())
            })
            .map(str::to_ascii_uppercase),
        Err(()) => None,
    };
    let amount = extract_annual_bounds(text)?;
    (amount.1 > 0.0).then_some(DetailSalary {
        min: amount.0,
        max: amount.1,
        currency,
    })
}

fn has_nonannual_period(text: &str) -> bool {
    static NONANNUAL_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:/\s*(?:hr|hour|hours|mo|month|months|week|wk|day|daily|weekly|monthly|hourly)\b|\b(?:per|a)\s+(?:hour|month|week|day)\b|\b(?:hourly|monthly|weekly|daily)\b)")
            .expect("valid salary period expression")
    });
    NONANNUAL_RE.is_match(text)
}

fn named_currency(text: &str) -> Result<Option<String>, ()> {
    let mut codes = std::collections::BTreeSet::new();
    for token in text.split(|character: char| !character.is_ascii_alphabetic()) {
        if token.len() == 3 {
            let code = token.to_ascii_uppercase();
            if is_currency_code(&code) {
                codes.insert(code);
            }
        }
    }
    if codes.len() == 1 {
        return Ok(codes.into_iter().next());
    }
    if !codes.is_empty() {
        return Err(());
    }
    if text.contains('€') {
        Ok(Some("EUR".to_owned()))
    } else if text.contains('£') {
        Ok(Some("GBP".to_owned()))
    } else {
        Ok(None)
    }
}

fn is_currency_code(code: &str) -> bool {
    matches!(
        code,
        "AED"
            | "AFN"
            | "ALL"
            | "AMD"
            | "ANG"
            | "AOA"
            | "ARS"
            | "AUD"
            | "AWG"
            | "AZN"
            | "BAM"
            | "BBD"
            | "BDT"
            | "BGN"
            | "BHD"
            | "BIF"
            | "BMD"
            | "BND"
            | "BOB"
            | "BRL"
            | "BSD"
            | "BTN"
            | "BWP"
            | "BYN"
            | "BZD"
            | "CAD"
            | "CDF"
            | "CHF"
            | "CLP"
            | "CNY"
            | "COP"
            | "CRC"
            | "CUP"
            | "CVE"
            | "CZK"
            | "DJF"
            | "DKK"
            | "DOP"
            | "DZD"
            | "EGP"
            | "ERN"
            | "ETB"
            | "EUR"
            | "FJD"
            | "FKP"
            | "GBP"
            | "GEL"
            | "GHS"
            | "GIP"
            | "GMD"
            | "GNF"
            | "GTQ"
            | "GYD"
            | "HKD"
            | "HNL"
            | "HTG"
            | "HUF"
            | "IDR"
            | "ILS"
            | "INR"
            | "IQD"
            | "IRR"
            | "ISK"
            | "JMD"
            | "JOD"
            | "JPY"
            | "KES"
            | "KGS"
            | "KHR"
            | "KMF"
            | "KPW"
            | "KRW"
            | "KWD"
            | "KYD"
            | "KZT"
            | "LAK"
            | "LBP"
            | "LKR"
            | "LRD"
            | "LSL"
            | "LYD"
            | "MAD"
            | "MDL"
            | "MGA"
            | "MKD"
            | "MMK"
            | "MNT"
            | "MOP"
            | "MRU"
            | "MUR"
            | "MVR"
            | "MWK"
            | "MXN"
            | "MYR"
            | "MZN"
            | "NAD"
            | "NGN"
            | "NIO"
            | "NOK"
            | "NPR"
            | "NZD"
            | "OMR"
            | "PAB"
            | "PEN"
            | "PGK"
            | "PHP"
            | "PKR"
            | "PLN"
            | "PYG"
            | "QAR"
            | "RON"
            | "RSD"
            | "RUB"
            | "RWF"
            | "SAR"
            | "SBD"
            | "SCR"
            | "SDG"
            | "SEK"
            | "SGD"
            | "SHP"
            | "SLE"
            | "SLL"
            | "SOS"
            | "SRD"
            | "SSP"
            | "STN"
            | "SVC"
            | "SYP"
            | "SZL"
            | "THB"
            | "TJS"
            | "TMT"
            | "TND"
            | "TOP"
            | "TRY"
            | "TTD"
            | "TWD"
            | "TZS"
            | "UAH"
            | "UGX"
            | "USD"
            | "UYU"
            | "UZS"
            | "VES"
            | "VND"
            | "VUV"
            | "WST"
            | "XAF"
            | "XCD"
            | "XOF"
            | "XPF"
            | "YER"
            | "ZAR"
            | "ZMW"
            | "ZWL"
    )
}

fn extract_annual_bounds(text: &str) -> Option<(f64, f64)> {
    static BOUNDS_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[^\d])(?:[A-Z]{3}\s*)?[$€£]?\s*(\d[\d.,]*)\s*([kK])?(?:\s*[A-Z]{3})?(?:\s*(?:[-–—~〜]|\bto\b)\s*(?:[A-Z]{3}\s*)?[$€£]?\s*(\d[\d.,]*)\s*([kK])?)?")
            .expect("valid salary bounds expression")
    });
    let capture = BOUNDS_RE.captures(text)?;
    let has_thousands = capture.get(2).is_some() || capture.get(4).is_some();
    let low = parse_salary_number(capture.get(1)?.as_str(), has_thousands)?;
    let high = capture
        .get(3)
        .map(|value| parse_salary_number(value.as_str(), has_thousands))
        .unwrap_or(Some(low))?;
    Some((low.min(high), low.max(high)))
}

fn parse_salary_number(raw: &str, thousands: bool) -> Option<f64> {
    let last_comma = raw.rfind(',');
    let last_dot = raw.rfind('.');
    let normalized = match (last_comma, last_dot) {
        (Some(comma), Some(dot)) => {
            let (decimal, grouping) = if comma > dot { (',', '.') } else { ('.', ',') };
            raw.chars()
                .filter(|character| *character != grouping)
                .map(|character| if character == decimal { '.' } else { character })
                .collect::<String>()
        }
        (Some(_), None) => normalize_single_separator(raw, ','),
        (None, Some(_)) => normalize_single_separator(raw, '.'),
        (None, None) => raw.to_owned(),
    };
    let mut amount = normalized
        .parse::<f64>()
        .ok()
        .filter(|amount| amount.is_finite())?;
    if thousands {
        amount *= 1_000.0;
    }
    Some(amount)
}

fn normalize_single_separator(raw: &str, separator: char) -> String {
    let Some(index) = raw.rfind(separator) else {
        return raw.to_owned();
    };
    let digits_after = raw[index + separator.len_utf8()..].len();
    if digits_after == 3 {
        raw.chars()
            .filter(|character| *character != separator)
            .collect()
    } else {
        raw.replace(separator, ".")
    }
}

fn encode_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'~' | b'!' | b'*' | b'\'' | b'(' | b')'
            )
        {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn missing_board_error(entry: &Value) -> String {
    let name = nonempty_string(entry.get("name")).unwrap_or("(unnamed)");
    format!(
        "zoho-recruit: {name} needs an https://<tenant>.zohorecruit.<com|ca|eu|in|com.au|jp|sa|com.cn> careers_url"
    )
}

fn value_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "object",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) | Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_248_zoho_detail_parser_preserves_list_fallback_and_same_posting_fields() {
        let board_url = "https://exampleco.zohorecruit.com/jobs/Careers";
        let page = include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-list.html");
        let mut listings = parse_list_page(page, board_url, "ExampleCo").unwrap();
        let mut qa = listings.remove(0);
        let expected_id = qa.external_id.as_deref().unwrap();
        let detail =
            include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-detail.html")
                .replace("100000000001853029", expected_id);

        enrich_detail(&mut qa, &detail);
        assert!(qa.description.as_deref().is_some_and(|description| {
            description.starts_with("This is a remote position. Job Title:")
        }));
        assert_eq!(
            qa.posted_at,
            crate::scan_feeds::parse_epoch_ms_local("2026-05-14")
        );
        assert_eq!(
            serde_json::to_value(&qa.salary).unwrap(),
            serde_json::json!({"min": 65000.0, "max": 75000.0, "currency": "EUR"})
        );

        let mut unchanged = parse_list_page(page, board_url, "ExampleCo")
            .unwrap()
            .remove(0);
        let before = unchanged.clone();
        let wrong_id =
            include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-detail.html");
        enrich_detail(&mut unchanged, wrong_id);
        assert_eq!(unchanged, before);

        let mut unchanged = parse_list_page(page, board_url, "ExampleCo")
            .unwrap()
            .remove(0);
        let before = unchanged.clone();
        let removed =
            include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-detail-gone.html");
        enrich_detail(&mut unchanged, removed);
        assert_eq!(unchanged, before);

        let mut unchanged = Listing {
            external_id: Some("100000000009803001".to_owned()),
            ..Listing::default()
        };
        let before = unchanged.clone();
        let closed =
            include_str!("../../career-ops-1.41.0/tests/fixtures/zoho-recruit-detail-locked.html");
        enrich_detail(&mut unchanged, closed);
        assert_eq!(unchanged, before);
    }

    #[test]
    fn ac_248_zoho_salary_matches_legacy_vectors() {
        let cases = [
            (
                "$75,000-$100,000 USD",
                None,
                serde_json::json!({"min": 75000.0, "max": 100000.0, "currency": "USD"}),
            ),
            (
                "65.000 EUR-75.000 EUR",
                None,
                serde_json::json!({"min": 65000.0, "max": 75000.0, "currency": "EUR"}),
            ),
            (
                "$70,000 - $90,000",
                None,
                serde_json::json!({"min": 70000.0, "max": 90000.0}),
            ),
            (
                "$70,000 - $90,000",
                Some("cad"),
                serde_json::json!({"min": 70000.0, "max": 90000.0, "currency": "CAD"}),
            ),
            (
                "€60.000 - €70.000",
                Some("PLN"),
                serde_json::json!({"min": 60000.0, "max": 70000.0, "currency": "EUR"}),
            ),
            (
                "£55,000 - £65,000 per year",
                None,
                serde_json::json!({"min": 55000.0, "max": 65000.0, "currency": "GBP"}),
            ),
            (
                "80-90k",
                Some("EUR"),
                serde_json::json!({"min": 80000.0, "max": 90000.0, "currency": "EUR"}),
            ),
            ("$20-25/hr", Some("USD"), serde_json::Value::Null),
            ("5.000 EUR per month", None, serde_json::Value::Null),
            ("Competitive", Some("USD"), serde_json::Value::Null),
        ];
        for (text, currency, expected) in cases {
            let actual = parse_zoho_salary(text, currency)
                .map(|salary| serde_json::to_value(salary).unwrap())
                .unwrap_or(serde_json::Value::Null);
            assert_eq!(actual, expected, "salary {text:?}, currency {currency:?}");
        }
    }

    #[test]
    fn ac_248_zoho_detail_config_uses_legacy_defaults_and_clamps() {
        for (entry, expected_fetch, expected_limit) in [
            (serde_json::json!({}), false, 25),
            (
                serde_json::json!({"zohoRecruit":{"fetchDetails":true,"detailLimit":0}}),
                true,
                1,
            ),
            (
                serde_json::json!({"zohoRecruit":{"fetchDetails":true,"detailLimit":101}}),
                true,
                100,
            ),
            (
                serde_json::json!({"zohoRecruit":{"fetchDetails":true,"detailLimit":"3.9"}}),
                true,
                3,
            ),
            (
                serde_json::json!({"zohoRecruit":{"fetchDetails":"true","detailLimit":"bad"}}),
                false,
                25,
            ),
        ] {
            assert_eq!(detail_config(&entry), (expected_fetch, expected_limit));
        }
    }
}
