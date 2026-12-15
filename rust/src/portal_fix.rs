use std::{fs, path::Path, time::Duration};

use regex::Regex;
use serde_yaml_ng::Value as YamlValue;
use unicode_normalization::UnicodeNormalization;

use crate::{
    followups_log::{self, FollowupsLockError},
    profile::parse_yaml,
    storage::{atomic_write_durable, decode_utf8_lossy},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Ats {
    Greenhouse,
    Ashby,
    Lever,
}

#[derive(Clone, Debug)]
struct PortalEndpoints {
    greenhouse_api: String,
    greenhouse_board: String,
    ashby_api: String,
    ashby_board: String,
    lever_api: String,
    lever_board: String,
}

impl Default for PortalEndpoints {
    fn default() -> Self {
        Self {
            greenhouse_api: "https://boards-api.greenhouse.io/v1/boards".to_owned(),
            greenhouse_board: "https://boards-api.greenhouse.io/v1/boards".to_owned(),
            ashby_api: "https://api.ashbyhq.com/posting-api/job-board".to_owned(),
            ashby_board: "https://jobs.ashbyhq.com".to_owned(),
            lever_api: "https://api.lever.co/v0/postings".to_owned(),
            lever_board: "https://jobs.lever.co".to_owned(),
        }
    }
}

impl Ats {
    fn id(self) -> &'static str {
        match self {
            Self::Greenhouse => "greenhouse",
            Self::Ashby => "ashby",
            Self::Lever => "lever",
        }
    }

    fn careers_url(self, slug: &str) -> String {
        match self {
            Self::Greenhouse => format!("https://job-boards.greenhouse.io/{slug}"),
            Self::Ashby => format!("https://jobs.ashbyhq.com/{slug}"),
            Self::Lever => format!("https://jobs.lever.co/{slug}"),
        }
    }

    fn api_url(self, slug: &str, endpoints: &PortalEndpoints) -> String {
        match self {
            Self::Greenhouse => format!(
                "{}/{slug}/jobs",
                endpoints.greenhouse_api.trim_end_matches('/')
            ),
            Self::Ashby => format!(
                "{}/{slug}?includeCompensation=true",
                endpoints.ashby_api.trim_end_matches('/')
            ),
            Self::Lever => format!("{}/{slug}", endpoints.lever_api.trim_end_matches('/')),
        }
    }

    fn owner_url(self, slug: &str, endpoints: &PortalEndpoints) -> (String, bool) {
        match self {
            Self::Greenhouse => (
                format!(
                    "{}/{slug}",
                    endpoints.greenhouse_board.trim_end_matches('/')
                ),
                false,
            ),
            Self::Ashby => (
                format!("{}/{slug}", endpoints.ashby_board.trim_end_matches('/')),
                true,
            ),
            Self::Lever => (
                format!("{}/{slug}", endpoints.lever_board.trim_end_matches('/')),
                true,
            ),
        }
    }
}

#[derive(Clone, Debug)]
struct Candidate {
    ats: Ats,
    slug: String,
    count: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct RepairResult {
    pub(crate) ats: &'static str,
    pub(crate) slug: String,
    pub(crate) careers_url: String,
    pub(crate) job_count: usize,
}

pub(crate) async fn repair(file: &Path, company: &str) -> Result<RepairResult, String> {
    repair_with_endpoints(file, company, &PortalEndpoints::default()).await
}

async fn repair_with_endpoints(
    file: &Path,
    company: &str,
    endpoints: &PortalEndpoints,
) -> Result<RepairResult, String> {
    let before = fs::read(file).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "portals.yml is missing; add this company before repairing its portal.".to_owned()
        } else {
            format!("Could not read portals.yml: {error}")
        }
    })?;
    let source = decode_utf8_lossy(&before);
    let entry = find_company_entry(&source, company)?;
    if derive_slug_candidates(company).is_empty() {
        return Err(format!(
            "No ASCII slug can be derived from '{company}'. Add its ATS board URL to portals.yml directly."
        ));
    }

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(6))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("career-ops-rust-portal-check/1")
        .build()
        .map_err(|error| format!("Could not prepare the portal checker: {error}"))?;
    let candidate = find_live_candidate(&client, company, endpoints).await?;
    let careers_url = candidate.ats.careers_url(&candidate.slug);
    let api_url = candidate
        .ats
        .api_url(&candidate.slug, &PortalEndpoints::default());
    let result = RepairResult {
        ats: candidate.ats.id(),
        slug: candidate.slug.clone(),
        careers_url: careers_url.clone(),
        job_count: candidate.count,
    };

    let lock_result = followups_log::with_followups_lock(file, || {
        let current = fs::read(file).map_err(|error| error.to_string())?;
        if current != before {
            return Err(
                "portals.yml changed during the check; no changes were written. Retry the repair."
                    .to_owned(),
            );
        }
        let patched =
            patch_company_entry(&source, &entry, &careers_url, &api_url, &candidate.slug)?;
        atomic_write_durable(file, patched.as_bytes())
            .map_err(|error| format!("Could not update portals.yml: {error}"))?;
        Ok::<(), String>(())
    })
    .await;
    match lock_result {
        Ok(Ok(())) => Ok(result),
        Ok(Err(message)) => Err(message),
        Err(FollowupsLockError::Busy) => {
            Err("Another portal configuration update is in progress; retry the repair.".to_owned())
        }
        Err(FollowupsLockError::Io(error)) => Err(format!("Could not lock portals.yml: {error}")),
    }
}

async fn find_live_candidate(
    client: &reqwest::Client,
    company: &str,
    endpoints: &PortalEndpoints,
) -> Result<Candidate, String> {
    let names = derive_slug_candidates(company);
    let mut best_empty = None;
    for slug in names {
        let (greenhouse, ashby, lever) = tokio::join!(
            probe(client, Ats::Greenhouse, &slug, endpoints),
            probe(client, Ats::Ashby, &slug, endpoints),
            probe(client, Ats::Lever, &slug, endpoints),
        );
        for result in [greenhouse, ashby, lever].into_iter().flatten() {
            if owner_matches(client, &result, company, endpoints).await {
                if result.count > 0 {
                    return Ok(result);
                }
                // Keep the first confirmed empty board, but continue looking for
                // a live board just as verify-portals --add prefers one.
                if best_empty.is_none() {
                    best_empty = Some(result);
                }
            }
        }
    }
    if let Some(candidate) = best_empty {
        return Ok(candidate);
    }
    Err(format!(
        "No live, identity-confirmed Greenhouse, Ashby, or Lever board matched {company}; portals.yml was not changed."
    ))
}

async fn probe(
    client: &reqwest::Client,
    ats: Ats,
    slug: &str,
    endpoints: &PortalEndpoints,
) -> Option<Candidate> {
    let response = client.get(ats.api_url(slug, endpoints)).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    if response
        .content_length()
        .is_some_and(|length| length > 10 * 1024 * 1024)
    {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    if bytes.len() > 10 * 1024 * 1024 {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let count = match ats {
        Ats::Greenhouse | Ats::Ashby => json.get("jobs")?.as_array()?.len(),
        Ats::Lever => json.as_array()?.len(),
    };
    Some(Candidate {
        ats,
        slug: slug.to_owned(),
        count,
    })
}

async fn owner_matches(
    client: &reqwest::Client,
    candidate: &Candidate,
    company: &str,
    endpoints: &PortalEndpoints,
) -> bool {
    let (url, html) = candidate.ats.owner_url(&candidate.slug, endpoints);
    let response = match client.get(url).send().await {
        Ok(response) if response.status().is_success() => response,
        _ => return false,
    };
    if response
        .content_length()
        .is_some_and(|length| length > 512 * 1024)
    {
        return false;
    }
    let bytes = match response.bytes().await {
        Ok(bytes) if bytes.len() <= 512 * 1024 => bytes,
        _ => return false,
    };
    let text = String::from_utf8_lossy(&bytes);
    let owner = if html {
        Regex::new(r"(?is)<title[^>]*>(.*?)</title>")
            .ok()
            .and_then(|regex| regex.captures(&text))
            .and_then(|captures| captures.get(1))
            .map(|capture| decode_html_entities(capture.as_str()))
            .map(|value| {
                let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
                if normalized.to_ascii_lowercase().ends_with(" jobs") {
                    normalized[..normalized.len() - 5].to_owned()
                } else {
                    normalized
                }
                .trim()
                .to_owned()
            })
    } else {
        serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| {
                value
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
    };
    owner.is_some_and(|owner| board_identity_matches(company, &owner))
}

fn find_company_entry(source: &str, company: &str) -> Result<usize, String> {
    let document = parse_yaml(source)
        .map_err(|_| "portals.yml contains invalid YAML; no changes were written.".to_owned())?;
    let companies = document
        .as_mapping()
        .and_then(|mapping| mapping.get(YamlValue::String("tracked_companies".to_owned())))
        .and_then(YamlValue::as_sequence)
        .ok_or_else(|| {
            "portals.yml has no tracked_companies list; no changes were written.".to_owned()
        })?;
    let matches = companies
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let name = entry
                .as_mapping()?
                .get(YamlValue::String("name".to_owned()))?
                .as_str()?;
            name.trim()
                .eq_ignore_ascii_case(company.trim())
                .then_some(index)
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [index] => Ok(*index),
        [] => Err(format!(
            "{company} is not a tracked_companies entry in portals.yml; no changes were written."
        )),
        _ => Err(format!(
            "More than one tracked_companies entry matches {company}; no changes were written."
        )),
    }
}

fn patch_company_entry(
    source: &str,
    entry_index: &usize,
    careers_url: &str,
    api_url: &str,
    slug: &str,
) -> Result<String, String> {
    let mut document = parse_yaml(source)
        .map_err(|_| "portals.yml contains invalid YAML; no changes were written.".to_owned())?;
    let companies = document
        .as_mapping_mut()
        .and_then(|mapping| mapping.get_mut(YamlValue::String("tracked_companies".to_owned())))
        .and_then(YamlValue::as_sequence_mut)
        .ok_or_else(|| {
            "portals.yml has no tracked_companies list; no changes were written.".to_owned()
        })?;
    let entry = companies
        .get_mut(*entry_index)
        .and_then(YamlValue::as_mapping_mut)
        .ok_or_else(|| {
            "The selected tracked company is not a mapping; no changes were written.".to_owned()
        })?;
    entry.insert(
        YamlValue::String("careers_url".to_owned()),
        YamlValue::String(careers_url.to_owned()),
    );
    for (field, value) in [("api", api_url), ("slug", slug)] {
        let key = YamlValue::String(field.to_owned());
        if entry.contains_key(&key) {
            entry.insert(key, YamlValue::String(value.to_owned()));
        }
    }
    let expected = document;

    let mut lines = source
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect::<Vec<_>>();
    let (start, end, key_indent) = locate_entry_block(&lines, *entry_index)?;
    let mut patch = vec![("careers_url", careers_url)];
    let block = &lines[start..end];
    for field in ["api", "slug"] {
        if block
            .iter()
            .any(|line| is_entry_field(line, key_indent, field))
        {
            patch.push((field, if field == "api" { api_url } else { slug }));
        }
    }
    for (field, value) in patch {
        if !replace_or_append_field(&mut lines, start, end, key_indent, field, value)? {
            return Err(format!(
                "Could not safely update {field} in the selected portals.yml entry; no changes were written."
            ));
        }
    }
    let result = lines.join(if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    });
    let actual = parse_yaml(&result).map_err(|_| {
        "The portal update did not produce valid YAML; no changes were written.".to_owned()
    })?;
    if actual != expected {
        return Err("The portal update would change data outside the selected company entry; no changes were written.".to_owned());
    }
    Ok(result)
}

fn locate_entry_block(lines: &[String], wanted: usize) -> Result<(usize, usize, usize), String> {
    let section = lines
        .iter()
        .position(|line| is_top_level_section(line, "tracked_companies"))
        .ok_or_else(|| {
            "portals.yml has no tracked_companies section; no changes were written.".to_owned()
        })?;
    let section_end = (section + 1..lines.len())
        .find(|index| is_top_level_line(&lines[*index]))
        .unwrap_or(lines.len());
    let candidates = (section + 1..section_end)
        .filter(|index| is_list_entry(&lines[*index]))
        .collect::<Vec<_>>();
    let list_indent = candidates
        .first()
        .map(|index| lines[*index].len() - lines[*index].trim_start().len())
        .ok_or_else(|| "The tracked_companies layout is not supported for a safe update; no changes were written.".to_owned())?;
    let starts = candidates
        .into_iter()
        .filter(|index| lines[*index].len() - lines[*index].trim_start().len() == list_indent)
        .collect::<Vec<_>>();
    let start = *starts
        .get(wanted)
        .ok_or_else(|| "The tracked_companies layout is not supported for a safe update; no changes were written.".to_owned())?;
    let indent = lines[start].len() - lines[start].trim_start().len();
    let end = starts.get(wanted + 1).copied().unwrap_or(section_end);
    let key_indent = indent + 2;
    Ok((start, end, key_indent))
}

fn replace_or_append_field(
    lines: &mut Vec<String>,
    start: usize,
    end: usize,
    key_indent: usize,
    field: &str,
    value: &str,
) -> Result<bool, String> {
    let prefix = format!("{}{}:", " ".repeat(key_indent), field);
    if let Some(index) = (start..end).find(|index| lines[*index].starts_with(&prefix)) {
        let raw = &lines[index][prefix.len()..];
        let comment = inline_comment(raw);
        let suffix = comment.map_or_else(String::new, |position| {
            format!(" {}", raw[position..].trim_start())
        });
        let content = comment.map_or(raw, |position| &raw[..position]);
        if content.trim().is_empty() || content.trim() == ">" || content.trim() == "|" {
            return Ok(false);
        }
        lines[index] = format!(
            "{prefix} {}{suffix}",
            serde_json::to_string(value).unwrap_or_default()
        );
        return Ok(true);
    }
    let insert_at = (start..end)
        .rev()
        .find(|index| {
            !lines[*index].trim().is_empty() && !lines[*index].trim_start().starts_with('#')
        })
        .map_or(end, |index| index + 1);
    lines.insert(
        insert_at,
        format!(
            "{prefix} {}",
            serde_json::to_string(value).unwrap_or_default()
        ),
    );
    Ok(true)
}

fn is_entry_field(line: &str, indent: usize, field: &str) -> bool {
    line.starts_with(&format!("{}{}:", " ".repeat(indent), field))
}

fn inline_comment(value: &str) -> Option<usize> {
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' && quoted {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if character == '#'
            && !quoted
            && index > 0
            && value[..index]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
        {
            return Some(index);
        }
    }
    None
}

fn is_top_level_section(line: &str, name: &str) -> bool {
    let trimmed = line.trim_end();
    trimmed == format!("{name}:") || trimmed.starts_with(&format!("{name}: #"))
}

fn is_top_level_line(line: &str) -> bool {
    line.chars()
        .next()
        .is_some_and(|character| !character.is_whitespace() && character != '#')
}

fn is_list_entry(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed == "-" || trimmed.starts_with("- ")
}

fn derive_slug_candidates(name: &str) -> Vec<String> {
    derive_slug_candidates_with_first_word_suffixes(name, true)
}

pub(crate) fn derive_verification_slug_candidates(name: &str) -> Vec<String> {
    derive_slug_candidates_with_first_word_suffixes(name, false)
}

fn derive_slug_candidates_with_first_word_suffixes(
    name: &str,
    first_word_suffixes: bool,
) -> Vec<String> {
    let words = ascii_fold_name(name)
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if words.is_empty() {
        return Vec::new();
    }
    let first = &words[0];
    let whole = words.join("");
    let mut candidates = vec![
        whole.clone(),
        words.join("-"),
        words.join("_"),
        first.clone(),
    ];
    let bases = if first_word_suffixes {
        vec![whole.as_str(), first]
    } else {
        vec![whole.as_str()]
    };
    for base in bases {
        for suffix in ["ai", "tech", "io", "hq", "labs"] {
            candidates.push(format!("{base}{suffix}"));
        }
        candidates.push(format!("{base}.tech"));
        candidates.push(format!("{base}.io"));
    }
    let mut unique = Vec::new();
    for candidate in candidates {
        if !candidate.is_empty() && !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    unique
}

fn ascii_fold_name(name: &str) -> String {
    let spaced_ampersand = Regex::new(r"\s&\s").unwrap().replace_all(name, " and ");
    let expanded = spaced_ampersand
        .replace('ß', "ss")
        .replace('ẞ', "SS")
        .replace('æ', "ae")
        .replace('Æ', "AE")
        .replace('œ', "oe")
        .replace('Œ', "OE")
        .replace('ø', "o")
        .replace('Ø', "O")
        .replace('ł', "l")
        .replace('Ł', "L")
        .replace('đ', "d")
        .replace('Đ', "D")
        .replace('ð', "d")
        .replace('Ð', "D")
        .replace('þ', "th")
        .replace('Þ', "TH");
    let decomposed = expanded.nfkd();
    let mut result = String::new();
    let mut pending_space = false;
    for character in decomposed {
        if unicode_normalization::char::is_combining_mark(character) {
            continue;
        }
        if character.is_ascii_alphanumeric() {
            if pending_space && !result.is_empty() {
                result.push(' ');
            }
            result.push(character.to_ascii_lowercase());
            pending_space = false;
        } else if character.is_whitespace() {
            pending_space = true;
        } else {
            // Legacy slug folding deletes punctuation, except a spaced ampersand
            // above, which becomes the word "and".
        }
    }
    result
}

pub(crate) fn board_identity_matches(company: &str, board: &str) -> bool {
    fn tokens(value: &str) -> Vec<String> {
        let value = Regex::new(r"\s&\s").unwrap().replace_all(value, " and ");
        let words = ascii_fold_name(&value)
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let articles = ["the"];
        let designators = [
            "inc",
            "incorporated",
            "llc",
            "llp",
            "lp",
            "ltd",
            "limited",
            "plc",
            "corp",
            "corporation",
            "co",
            "company",
            "gmbh",
            "ag",
            "kg",
            "sa",
            "sas",
            "sarl",
            "srl",
            "spa",
            "bv",
            "nv",
            "ab",
            "as",
            "oy",
            "aps",
            "pty",
            "pte",
            "kk",
            "kft",
        ];
        let start = usize::from(words.len() > 1 && articles.contains(&words[0].as_str()));
        let mut end = words.len();
        if end.saturating_sub(start) > 1 && words[end - 1] == "jobs" {
            end -= 1;
        }
        while end.saturating_sub(start) > 1 && designators.contains(&words[end - 1].as_str()) {
            end -= 1;
        }
        words[start..end].to_vec()
    }
    let company = tokens(company);
    let board = tokens(board);
    !company.is_empty() && company == board
}

pub(crate) fn decode_html_entities(input: &str) -> String {
    html_escape::decode_html_entities(input).into_owned()
}

#[cfg(test)]
mod tests {
    use super::{
        PortalEndpoints, board_identity_matches, derive_slug_candidates, find_company_entry,
        patch_company_entry, repair_with_endpoints,
    };

    #[test]
    fn ac_201_slug_candidates_match_legacy_order_and_unicode_folding() {
        let candidates = derive_slug_candidates("Acme Corp");
        assert_eq!(
            &candidates[..4],
            ["acmecorp", "acme-corp", "acme_corp", "acme"]
        );
        assert!(candidates.contains(&"acmecorpai".to_owned()));
        assert!(candidates.contains(&"acme.tech".to_owned()));
        assert_eq!(derive_slug_candidates("Nestlé S.A.")[0], "nestlesa");
        assert!(derive_slug_candidates("株式会社").is_empty());
    }

    #[test]
    fn ac_201_board_identity_rejects_prefixes_and_matches_legal_suffixes() {
        assert!(board_identity_matches("Acme, Inc.", "The Acme Inc"));
        assert!(board_identity_matches("Hims & Hers", "Hims and Hers Jobs"));
        assert!(!board_identity_matches("Mercury", "Mercury Systems"));
    }

    #[test]
    fn ac_201_portal_patch_changes_only_one_company_and_preserves_comments() {
        let source = "# Keep this note\r\ntracked_companies:\r\n  - name: Acme\r\n    careers_url: https://old.invalid/acme # stale\r\n    api: https://old.invalid/api\r\n    slug: old\r\n  - name: Other\r\n    careers_url: https://other.invalid\r\njob_boards: []\r\n";
        let entry = find_company_entry(source, "Acme").unwrap();
        let result = patch_company_entry(
            source,
            &entry,
            "https://jobs.lever.co/acme",
            "https://api.lever.co/v0/postings/acme",
            "acme",
        )
        .unwrap();
        assert!(result.contains("# Keep this note\r\n"));
        assert!(result.contains("careers_url: \"https://jobs.lever.co/acme\" # stale\r\n"));
        assert!(result.contains("api: \"https://api.lever.co/v0/postings/acme\"\r\n"));
        assert!(result.contains("slug: \"acme\"\r\n"));
        assert!(result.contains("name: Other\r\n    careers_url: https://other.invalid\r\n"));
    }

    #[test]
    fn ac_201_portal_patch_refuses_duplicate_or_missing_company_entries() {
        let source = "tracked_companies:\n  - name: Acme\n  - name: Acme\n";
        assert!(find_company_entry(source, "Acme").is_err());
        assert!(find_company_entry("tracked_companies: []\n", "Acme").is_err());
    }

    #[tokio::test]
    async fn ac_201_repair_probes_a_live_owned_board_and_updates_only_its_entry() {
        use axum::{
            Json, Router,
            http::{StatusCode, Uri},
            response::IntoResponse,
        };
        use serde_json::json;
        use std::{
            fs,
            time::{SystemTime, UNIX_EPOCH},
        };
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().fallback(|uri: Uri| async move {
            match uri.path() {
                "/lever-api/acmecorp" => {
                    (StatusCode::OK, Json(json!([{"id":"job-1"}]))).into_response()
                }
                "/lever-board/acmecorp" => (
                    StatusCode::OK,
                    [("content-type", "text/html; charset=utf-8")],
                    "<html><title>Acme Corp Jobs</title></html>",
                )
                    .into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let root = std::env::temp_dir().join(format!(
            "career-ops-portal-repair-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("portals.yml");
        let source = "# Keep this note\ntracked_companies:\n  - name: Acme Corp\n    careers_url: https://old.invalid/acme # stale\n    api: https://old.invalid/api/acme\n    slug: old\n  - name: Other\n    careers_url: https://other.invalid\njob_boards: []\n";
        fs::write(&file, source).unwrap();
        let prefix = format!("http://{address}");
        let endpoints = PortalEndpoints {
            greenhouse_api: format!("{prefix}/greenhouse-api"),
            greenhouse_board: format!("{prefix}/greenhouse-board"),
            ashby_api: format!("{prefix}/ashby-api"),
            ashby_board: format!("{prefix}/ashby-board"),
            lever_api: format!("{prefix}/lever-api"),
            lever_board: format!("{prefix}/lever-board"),
        };

        let result = repair_with_endpoints(&file, "Acme Corp", &endpoints).await;
        server.abort();
        let result = result.unwrap();
        let updated = fs::read_to_string(&file).unwrap();
        assert_eq!(result.ats, "lever");
        assert_eq!(result.slug, "acmecorp");
        assert_eq!(result.job_count, 1);
        assert!(updated.contains("# Keep this note\n"));
        assert!(updated.contains("careers_url: \"https://jobs.lever.co/acmecorp\" # stale\n"));
        assert!(updated.contains("api: \"https://api.lever.co/v0/postings/acmecorp\"\n"));
        assert!(updated.contains("slug: \"acmecorp\"\n"));
        assert!(updated.contains("name: Other\n    careers_url: https://other.invalid\n"));
        let _ = fs::remove_dir_all(&root);
    }
}
