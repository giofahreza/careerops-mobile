use url::{Url, form_urlencoded};

const TRACKING_PARAMS: &[&str] = &[
    "gh_src",
    "fbclid",
    "gclid",
    "mc_cid",
    "mc_eid",
    "igshid",
    "_hsenc",
    "_hsmi",
    "trk",
    "trackingid",
    "msclkid",
    "gbraid",
    "wbraid",
    "yclid",
    "ttclid",
    "twclid",
    "li_fat_id",
    "mkt_tok",
];

const LANGUAGE_PARAMS: &[&str] = &["language", "lang", "locale"];
const SAME_JOB_TRACKING: &[&str] = &[
    "ref",
    "src",
    "source",
    "lever-origin",
    "lever-source",
    "rltr",
];

pub fn read_tracker_url(raw: &str) -> String {
    let value = raw.trim();
    if is_http(value) {
        return value.to_owned();
    }
    markdown_link_targets(value)
        .into_iter()
        .find(|target| is_http(target))
        .unwrap_or_else(|| value.to_owned())
}

pub fn posting_href(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() || value == "—" || value == "-" {
        return None;
    }
    if is_http(value) {
        return Some(
            value
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned(),
        );
    }
    markdown_link_targets(value)
        .into_iter()
        .find(|target| is_http(target))
}

pub fn first_markdown_link_target(raw: &str) -> Option<String> {
    markdown_link_targets(raw).into_iter().next()
}

/// A report link is usable for posting identity only when the whole cell is
/// exactly one Markdown link. Multiple links are ambiguous and must not guess.
pub fn sole_markdown_link_target(raw: &str) -> Option<String> {
    let value = raw.trim();
    let mut links = markdown_link_spans(value);
    if links.len() != 1 {
        return None;
    }
    let (_, target, start, end) = links.pop()?;
    (start == 0 && end == value.len()).then_some(target)
}

fn is_http(value: &str) -> bool {
    value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || value
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

pub(crate) fn markdown_link_targets(value: &str) -> Vec<String> {
    markdown_link_spans(value)
        .into_iter()
        .map(|(_, target, _, _)| target)
        .collect()
}

pub(crate) fn markdown_link_pairs(value: &str) -> Vec<(String, String)> {
    markdown_link_spans(value)
        .into_iter()
        .map(|(label, target, _, _)| (label, target))
        .collect()
}

fn markdown_link_spans(value: &str) -> Vec<(String, String, usize, usize)> {
    let bytes = value.as_bytes();
    let mut links = Vec::new();
    let mut cursor = 0;
    while cursor < bytes.len() {
        let Some(rel) = bytes[cursor..].iter().position(|byte| *byte == b'[') else {
            break;
        };
        let start = cursor + rel;
        let mut label_end = None;
        let mut index = start + 1;
        while index < bytes.len() {
            if bytes[index] == b'\\' {
                index = next_char_boundary(value, index + 1);
            } else if bytes[index] == b']' {
                label_end = Some(index);
                break;
            } else {
                index = next_char_boundary(value, index);
            }
        }
        let Some(label_end) = label_end else {
            cursor = start + 1;
            continue;
        };
        if bytes.get(label_end + 1) != Some(&b'(') {
            cursor = start + 1;
            continue;
        }
        let mut depth = 1usize;
        let mut end = None;
        index = label_end + 2;
        while index < bytes.len() {
            match bytes[index] {
                b'\\' => index = next_char_boundary(value, index + 1),
                b'(' => {
                    depth += 1;
                    index += 1;
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(index);
                        break;
                    }
                    index += 1;
                }
                _ => index = next_char_boundary(value, index),
            }
        }
        let Some(end) = end else {
            cursor = start + 1;
            continue;
        };
        if let Some(target) = link_destination(&value[label_end + 2..end]) {
            links.push((
                value[start + 1..label_end].to_owned(),
                target,
                start,
                end + 1,
            ));
        }
        cursor = end + 1;
    }
    links
}

fn next_char_boundary(value: &str, index: usize) -> usize {
    if index >= value.len() {
        value.len()
    } else {
        index
            + value[index..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1)
    }
}

fn link_destination(raw: &str) -> Option<String> {
    let value = raw.trim_start();
    if let Some(rest) = value.strip_prefix('<') {
        let mut escaped = false;
        for (index, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '>' {
                return Some(unescape_destination(&rest[..index]));
            }
        }
        return None;
    }

    let mut depth = 0usize;
    let mut end = value.len();
    let mut chars = value.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ch if ch.is_whitespace() && depth == 0 => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    let destination = value[..end].trim();
    (!destination.is_empty()).then(|| unescape_destination(destination))
}

fn unescape_destination(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek().is_some_and(|next| "\\()<> ".contains(*next)) {
            out.push(chars.next().unwrap());
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_tracking_param(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("utm_") || TRACKING_PARAMS.contains(&name.as_str())
}

fn fold_hostname(url: &mut Url) {
    let Some(host) = url.host_str() else { return };
    let mut folded = host.to_ascii_lowercase();
    if folded.len() > 1 && folded.ends_with('.') && !folded.ends_with("..") {
        folded.pop();
    }
    let _ = url.set_host(Some(&folded));
}

fn is_language_param(name: &str) -> bool {
    LANGUAGE_PARAMS.contains(&name.to_ascii_lowercase().as_str())
}

fn is_same_job_tracking_param(name: &str) -> bool {
    SAME_JOB_TRACKING.contains(&name.to_ascii_lowercase().as_str())
}

fn set_sorted_query(url: &mut Url, drop_language: bool, drop_same_job_tracking: bool) {
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| {
            !is_tracking_param(name)
                && !(drop_language && is_language_param(name))
                && !(drop_same_job_tracking && is_same_job_tracking_param(name))
        })
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    pairs.sort();
    url.set_query(None);
    if pairs.is_empty() {
        return;
    }
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    serializer.extend_pairs(pairs);
    url.set_query(Some(&serializer.finish()));
}

fn canonicalize_microsoft(url: &mut Url) {
    if url.host_str() != Some("apply.careers.microsoft.com") {
        return;
    }
    let path = url.path();
    let pid_from_path = path
        .strip_prefix("/careers/job/")
        .filter(|id| !id.contains('/') && id.bytes().all(|byte| byte.is_ascii_digit()));
    let is_careers = path == "/careers" || path == "/careers/";
    if !is_careers && pid_from_path.is_none() {
        return;
    }
    let pid_from_query = url
        .query_pairs()
        .find(|(name, _)| name == "pid")
        .map(|(_, value)| value.into_owned());
    let pid = pid_from_path.map(str::to_owned).or(pid_from_query);
    let Some(pid) =
        pid.filter(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
    else {
        return;
    };
    url.set_path("/careers");
    url.set_query(None);
    url.query_pairs_mut()
        .append_pair("pid", &pid)
        .append_pair("domain", "microsoft.com");
}

fn promote_fragment_identity(url: &mut Url) {
    let Some(fragment) = url.fragment() else {
        return;
    };
    let fragment = fragment.strip_prefix('!').unwrap_or(fragment);
    let (path, query) = fragment.split_once('?').unwrap_or((fragment, ""));
    let mut segments = path.trim_matches('/').split('/');
    let Some(kind) = segments.next() else { return };
    if !kind.eq_ignore_ascii_case("job") && !kind.eq_ignore_ascii_case("jobs") {
        return;
    }
    let Some(id) = segments.next().filter(|id| !id.is_empty()) else {
        return;
    };
    if segments.next().is_some() {
        return;
    }
    let Some(id) = percent_decode(id) else { return };
    if id.is_empty() {
        return;
    }
    let param = if url.host_str() == Some("app.mokahr.com") {
        "mokahr_job_id"
    } else {
        "_career_ops_fragment_job_id"
    };
    let mut additions = Vec::new();
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        if LANGUAGE_PARAMS.contains(&name.to_ascii_lowercase().as_str())
            && !value.is_empty()
            && !url
                .query_pairs()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(&name))
        {
            additions.push((name.into_owned(), value.into_owned()));
        }
    }
    url.query_pairs_mut().append_pair(param, &id);
    for (name, value) in additions {
        url.query_pairs_mut().append_pair(&name, &value);
    }
}

pub fn normalize_url(raw: &str) -> Option<String> {
    normalize_url_with_options(raw, false, false)
}

fn normalize_url_with_options(
    raw: &str,
    drop_language: bool,
    drop_same_job_tracking: bool,
) -> Option<String> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    let _ = url.set_scheme("https");
    fold_hostname(&mut url);
    promote_fragment_identity(&mut url);
    canonicalize_microsoft(&mut url);
    url.set_fragment(None);
    set_sorted_query(&mut url, drop_language, drop_same_job_tracking);
    if url.path().len() > 1 && url.path().ends_with('/') {
        let path = url.path().trim_end_matches('/').to_owned();
        url.set_path(&path);
    }
    Some(url.to_string())
}

fn host_and_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

pub fn canonical_job_key(raw: &str) -> Option<String> {
    let mut url = host_and_url(raw)?;
    fold_hostname(&mut url);
    let host = url.host_str()?.to_owned();
    if (host == "linkedin.com" || host.ends_with(".linkedin.com"))
        && let Some(id) = linkedin_job_id(&url)
    {
        return Some(format!("linkedin.com:{id}"));
    }
    canonicalize_microsoft(&mut url);

    if (host == "google.com" || host == "www.google.com")
        && let Some(id) = google_job_id(url.path())
    {
        return Some(format!("google-careers:{id}"));
    }

    let greenhouse_hosts = [
        "boards.greenhouse.io",
        "boards.eu.greenhouse.io",
        "job-boards.greenhouse.io",
        "job-boards.eu.greenhouse.io",
        "boards-api.greenhouse.io",
    ];
    let path_id = if greenhouse_hosts.contains(&host.as_str()) {
        url.path()
            .trim_end_matches('/')
            .rsplit_once("/jobs/")
            .map(|(_, id)| id)
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
            .map(str::to_owned)
            .or_else(|| {
                if url.path().trim_end_matches('/') == "/embed/job_app" {
                    url.query_pairs()
                        .find(|(key, _)| key == "token")
                        .map(|(_, value)| value.into_owned())
                        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
                } else {
                    None
                }
            })
    } else {
        None
    };
    let query_id = url
        .query_pairs()
        .find(|(key, _)| key == "gh_jid")
        .map(|(_, value)| value.into_owned())
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()));
    if (path_id.is_none() || query_id.is_none() || path_id == query_id)
        && let Some(id) = path_id.or(query_id)
    {
        return Some(format!("greenhouse:{id}"));
    }

    if host == "indeed.com" || host.ends_with(".indeed.com") {
        let id = url
            .query_pairs()
            .find(|(key, _)| key == "jk")
            .or_else(|| url.query_pairs().find(|(key, _)| key == "vjk"))
            .map(|(_, value)| value.into_owned())
            .filter(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            });
        if let Some(id) = id {
            return Some(format!("indeed.com:{id}"));
        }
    }

    if host == "jobs.smartrecruiters.com" {
        if let Some((company, id)) = smartrecruiters_path(url.path()) {
            return Some(format!(
                "smartrecruiters:{}/{}",
                company.to_lowercase(),
                id.to_lowercase()
            ));
        }
    } else if host == "api.smartrecruiters.com"
        && let Some((company, id)) = smartrecruiters_api_path(url.path())
    {
        return Some(format!(
            "smartrecruiters:{}/{}",
            company.to_lowercase(),
            id.to_lowercase()
        ));
    }

    if host.ends_with(".icims.com") {
        let ignored = [
            "in_iframe",
            "mobile",
            "width",
            "height",
            "bga",
            "wga",
            "needsredirect",
            "jan1offset",
            "jun1offset",
            "hashed",
        ];
        let pairs = url
            .query_pairs()
            .filter(|(key, _)| !ignored.contains(&key.to_ascii_lowercase().as_str()))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        url.set_query(None);
        url.query_pairs_mut().extend_pairs(pairs);
    }

    let pairs = url
        .query_pairs()
        .filter(|(key, _)| !is_language_param(key) && !is_same_job_tracking_param(key))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(pairs);

    let mut key = normalize_url_with_options(url.as_str(), false, false)?;
    let mut normalized = Url::parse(&key).ok()?;
    let path = normalized.path().to_ascii_lowercase();
    normalized.set_path(&fold_ats_path(&host, &path));
    key = normalized.to_string();
    Some(key)
}

pub fn same_posting_relation(left: &str, right: &str) -> bool {
    if source_params(left) != source_params(right) {
        return false;
    }
    let (left_language, left_script) = language_identity(left);
    let (right_language, right_script) = language_identity(right);
    if left_language != right_language
        || (!left_script.is_empty() && !right_script.is_empty() && left_script != right_script)
    {
        return false;
    }
    let left_key = normalize_url_with_options(left, true, false);
    let right_key = normalize_url_with_options(right, true, false);
    if left_key.is_some() && left_key == right_key {
        return true;
    }
    match (canonical_job_key(left), canonical_job_key(right)) {
        (Some(a), Some(b)) if a == b => {
            let Ok(a_url) = Url::parse(left) else {
                return false;
            };
            let host = a_url.host_str().unwrap_or_default();
            a.starts_with("greenhouse:")
                || a.starts_with("indeed.com:")
                || a.starts_with("smartrecruiters:")
                || host == "google.com"
                || host == "www.google.com"
                || is_path_fold_host(host)
        }
        _ => false,
    }
}

fn source_params(raw: &str) -> Vec<String> {
    let Some(url) = host_and_url(raw) else {
        return Vec::new();
    };
    url.query_pairs()
        .filter(|(key, _)| key.eq_ignore_ascii_case("src"))
        .map(|(_, value)| value.into_owned())
        .collect()
}

fn language_identity(raw: &str) -> (String, String) {
    let Some(url) = host_and_url(raw) else {
        return (String::new(), String::new());
    };
    let value = url
        .query_pairs()
        .find(|(key, _)| LANGUAGE_PARAMS.contains(&key.to_ascii_lowercase().as_str()))
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    if value.is_empty() {
        return (String::new(), String::new());
    }
    let parts: Vec<_> = value
        .replace('_', "-")
        .split('-')
        .map(str::to_owned)
        .collect();
    let language = parts
        .first()
        .cloned()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let script = parts
        .iter()
        .skip(1)
        .find(|part| part.len() == 4 && part.bytes().all(|byte| byte.is_ascii_alphabetic()))
        .cloned()
        .unwrap_or_default()
        .to_ascii_lowercase();
    (language, script)
}

fn google_job_id(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/about/careers/applications/jobs/results/")?;
    let id = rest.split(['-', '/']).next()?;
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
}

fn smartrecruiters_path(path: &str) -> Option<(&str, &str)> {
    let mut parts = path.trim_matches('/').split('/');
    let company = parts.next()?;
    let raw_id = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let id = if is_uuid(raw_id) {
        raw_id
    } else if raw_id.len() >= 36
        && raw_id.get(..36).is_some_and(is_uuid)
        && raw_id.as_bytes().get(36) == Some(&b'-')
    {
        &raw_id[..36]
    } else {
        raw_id.split_once('-').map_or(raw_id, |(id, _)| id)
    };
    let numeric_or_uuid = id.bytes().all(|byte| byte.is_ascii_digit()) || is_uuid(id);
    (numeric_or_uuid && !company.is_empty()).then_some((company, id))
}

fn smartrecruiters_api_path(path: &str) -> Option<(&str, &str)> {
    let parts: Vec<_> = path.trim_matches('/').split('/').collect();
    if parts.len() == 5 && parts[0] == "v1" && parts[1] == "companies" && parts[3] == "postings" {
        let id = parts[4];
        return (id.bytes().all(|byte| byte.is_ascii_digit()) || is_uuid(id))
            .then_some((parts[2], id));
    }
    None
}

fn is_uuid(value: &str) -> bool {
    let parts: Vec<_> = value.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12].iter().zip(parts).all(|(size, part)| {
            part.len() == *size && part.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn is_path_fold_host(host: &str) -> bool {
    host == "jobs.lever.co"
        || host == "jobs.eu.lever.co"
        || host == "jobs.ashbyhq.com"
        || host == "apply.workable.com"
        || (host.contains(".wd") && host.ends_with(".myworkdayjobs.com"))
        || (host.starts_with("wd") && host.ends_with(".myworkdaysite.com"))
        || host == "jobs.jobvite.com"
        || host.ends_with(".teamtailor.com")
        || host.ends_with(".recruitee.com")
}

fn fold_ats_path(host: &str, path: &str) -> String {
    if host == "jobs.ashbyhq.com" && path.ends_with("/application") {
        return path.trim_end_matches("/application").to_owned();
    }
    if host == "apply.workable.com" {
        let parts: Vec<_> = path.trim_matches('/').split('/').collect();
        if parts.len() >= 2 && parts[parts.len() - 2] == "j" {
            return format!("/j/{}", parts[parts.len() - 1]);
        }
        if parts.len() >= 3 && parts[1] == "j" {
            return format!("/j/{}", parts[2]);
        }
    }
    if host == "jobs.lever.co" || host == "jobs.eu.lever.co" {
        return path.strip_suffix("/apply").unwrap_or(path).to_owned();
    }
    if host == "jobs.jobvite.com" {
        return path.strip_suffix("/apply").unwrap_or(path).to_owned();
    }
    path.to_owned()
}

fn percent_decode(value: &str) -> Option<String> {
    let input = value.as_bytes();
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'%' {
            let high = *input.get(index + 1)?;
            let low = *input.get(index + 2)?;
            output.push((hex(high)? << 4) | hex(low)?);
            index += 3;
        } else {
            output.push(input[index]);
            index += 1;
        }
    }
    String::from_utf8(output).ok()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn linkedin_job_id(url: &Url) -> Option<String> {
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let tail = path
        .strip_prefix("/jobs/view/")
        .or_else(|| path.strip_prefix("/comm/jobs/view/"));
    if let Some(tail) = tail {
        if tail.bytes().all(|byte| byte.is_ascii_digit()) {
            return Some(tail.to_owned());
        }
        if let Some((slug, id)) = tail.rsplit_once('-')
            && !slug.is_empty()
            && id.len() >= 7
            && id.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Some(id.to_owned());
        }
    }
    url.query_pairs()
        .find(|(name, _)| name == "currentJobId")
        .map(|(_, value)| value.into_owned())
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::{
        canonical_job_key, normalize_url, posting_href, read_tracker_url, same_posting_relation,
    };

    #[test]
    fn tracker_links_keep_balanced_parentheses_and_escaped_spaces() {
        assert_eq!(
            read_tracker_url("[role](https://jobs.example.test/a-(b)\\ c)"),
            "https://jobs.example.test/a-(b) c"
        );
        assert_eq!(
            posting_href("[role](https://jobs.example.test/a-(b))"),
            Some("https://jobs.example.test/a-(b)".into())
        );
    }

    #[test]
    fn normalized_urls_remove_campaign_data_but_keep_functional_query_values() {
        assert_eq!(
            normalize_url("http://example.test/role/?utm_source=email&gh_jid=42#details"),
            Some("https://example.test/role?gh_jid=42".into())
        );
        assert_ne!(
            canonical_job_key("https://example.test/role?gh_jid=1"),
            canonical_job_key("https://example.test/role?gh_jid=2")
        );
    }

    #[test]
    fn greenhouse_alias_urls_share_the_posting_identity() {
        let board = "https://boards.greenhouse.io/acme/jobs/42?utm_source=li";
        let alias = "https://job-boards.greenhouse.io/acme/jobs/42";
        assert_eq!(canonical_job_key(board), canonical_job_key(alias));
        assert!(same_posting_relation(board, alias));
    }
}
