use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind},
    path::{Path, PathBuf},
};

use chrono::{Local, NaiveDate};
use regex::Regex;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use url::Url;

use crate::{fingerprint_core::FingerprintHistoryRow, listing_fingerprint, posting_urls, tracker};

const OBSERVATIONAL_STATUSES: &[&str] = &[
    "skipped_title",
    "skipped_location",
    "skipped_age",
    "skipped_no_apply_control",
    "skipped_content",
    "skipped_visa",
    "skipped_country_eligibility",
    "skipped_experience",
];
const PERMANENT_STATUSES: &[&str] = &["skipped_invalid_url", "skipped_blocked_host"];
const RECHECKABLE_STATUSES: &[&str] = &["added", "skipped_expired", "skipped_dup"];

#[derive(Clone, Debug)]
struct BlacklistEntry {
    value: String,
    domain: bool,
}

#[derive(Debug)]
struct DeferredDuplicateRow {
    url: String,
    first_seen: String,
    title: String,
    language: String,
}

#[derive(Debug)]
struct PipelineRoleRow {
    url: String,
    company: String,
    role: String,
    location: String,
}

#[derive(Clone, Debug, Default)]
struct SeenCompanyRole {
    requisition_id: Option<String>,
    language: Option<String>,
    unrecorded_requisition: bool,
}

#[derive(Clone, Debug, Default)]
struct PostingAttributes {
    requisition_id: Option<String>,
    language: Option<String>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CompanyRoleKey {
    base: String,
    location: Option<String>,
}

#[derive(Debug, Default)]
struct CompanyCanonicalizer {
    aliases: HashMap<String, String>,
    ambiguous_explicit: HashSet<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PostingLanguageVariant {
    pub(crate) language: Option<String>,
    pub(crate) title: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScanHistorySettings {
    pub(crate) recheck_after_days: Option<i64>,
    pub(crate) dedup_include_language: bool,
    pub(crate) dedup_include_location: bool,
}

#[derive(Debug, Default)]
pub(crate) struct ExploreDedup {
    seen_keys: HashSet<String>,
    fingerprint_history: Vec<FingerprintHistoryRow>,
    recheck_listing_tokens: HashMap<String, String>,
    seen_language_variants: HashMap<String, Vec<PostingLanguageVariant>>,
    recheck_candidates: HashSet<String>,
    blacklist: Vec<BlacklistEntry>,
    deferred_duplicate_rows: Vec<DeferredDuplicateRow>,
    seen_company_roles: HashMap<CompanyRoleKey, Vec<SeenCompanyRole>>,
    posting_attributes: HashMap<String, PostingAttributes>,
    added_history_urls: HashSet<String>,
    company_canonicalizer: CompanyCanonicalizer,
    dedup_include_language: bool,
    dedup_include_location: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RequestCompanyRoles {
    roles: HashMap<CompanyRoleKey, Vec<SeenCompanyRole>>,
}

#[derive(Debug, Default)]
pub(crate) struct RequestPostingVariants {
    postings: HashMap<String, Vec<PostingLanguageVariant>>,
}

#[derive(Clone, Copy)]
pub(crate) struct CompanyRoleCandidate<'a> {
    pub(crate) company: &'a str,
    pub(crate) title: &'a str,
    pub(crate) location: &'a str,
    pub(crate) requisition_id: Option<&'a str>,
    pub(crate) language: Option<&'a str>,
    pub(crate) url: &'a str,
}

impl ExploreDedup {
    #[cfg(test)]
    pub(crate) fn load(data_root: &Path, code_root: &Path) -> Result<Self, String> {
        Self::load_with_recheck_after_days(data_root, code_root, None)
    }

    #[cfg(test)]
    pub(crate) fn load_with_recheck_after_days(
        data_root: &Path,
        code_root: &Path,
        recheck_after_days: Option<i64>,
    ) -> Result<Self, String> {
        Self::load_with_settings(data_root, code_root, recheck_after_days, false)
    }

    #[cfg(test)]
    pub(crate) fn load_with_settings(
        data_root: &Path,
        code_root: &Path,
        recheck_after_days: Option<i64>,
        dedup_include_language: bool,
    ) -> Result<Self, String> {
        Self::load_with_settings_and_location(
            data_root,
            code_root,
            recheck_after_days,
            dedup_include_language,
            false,
            None,
        )
    }

    pub(crate) fn load_with_settings_and_location(
        data_root: &Path,
        code_root: &Path,
        recheck_after_days: Option<i64>,
        dedup_include_language: bool,
        dedup_include_location: bool,
        company_aliases: Option<&serde_yaml_ng::Value>,
    ) -> Result<Self, String> {
        let history_path = configured_path(
            "CAREER_OPS_SCAN_HISTORY",
            data_root.join("data/scan-history.tsv"),
        );
        let pipeline_path =
            configured_path("CAREER_OPS_PIPELINE", data_root.join("data/pipeline.md"));
        let applications_path = tracker::resolve_tracker_path(data_root, code_root);
        let blacklist_path = data_root.join("data/blacklist.md");

        let today = Local::now().format("%Y-%m-%d").to_string();
        let mut result = Self {
            dedup_include_language,
            dedup_include_location,
            company_canonicalizer: CompanyCanonicalizer::from_yaml(company_aliases),
            ..Self::default()
        };
        result.load_scan_history(&history_path, &today, recheck_after_days)?;
        if let Some(text) = read_optional_text(&pipeline_path)? {
            result.load_pipeline(&text, data_root);
        }
        if let Some(text) = read_optional_text(&applications_path)? {
            result.load_applications(&text, data_root, code_root);
        }
        if let Some(text) = read_optional_text(&blacklist_path)? {
            result.blacklist = parse_blacklist(&text);
        }
        Ok(result)
    }

    pub(crate) fn load_with_portals_settings(
        data_root: &Path,
        code_root: &Path,
        portals_path: &Path,
    ) -> Result<Self, String> {
        let config = read_portals_config_file(portals_path)?;
        let settings = scan_history_settings(config.as_ref());
        let company_aliases = config.as_ref().and_then(|config| {
            config.get(serde_yaml_ng::Value::String("company_aliases".to_owned()))
        });
        Self::load_with_settings_and_location(
            data_root,
            code_root,
            settings.recheck_after_days,
            settings.dedup_include_language,
            settings.dedup_include_location,
            company_aliases,
        )
    }

    pub(crate) fn parse_dedup_include_language(config: &serde_yaml_ng::Mapping) -> bool {
        config
            .get(serde_yaml_ng::Value::String("scan_history".to_owned()))
            .and_then(serde_yaml_ng::Value::as_mapping)
            .and_then(|history| {
                history
                    .get(serde_yaml_ng::Value::String(
                        "dedup_include_language".to_owned(),
                    ))
                    .and_then(serde_yaml_ng::Value::as_bool)
            })
            == Some(true)
    }

    pub(crate) fn parse_dedup_include_location(config: &serde_yaml_ng::Mapping) -> bool {
        let history = config
            .get(serde_yaml_ng::Value::String("scan_history".to_owned()))
            .and_then(serde_yaml_ng::Value::as_mapping);
        if let Some(explicit) = history
            .and_then(|history| {
                history.get(serde_yaml_ng::Value::String(
                    "dedup_include_location".to_owned(),
                ))
            })
            .and_then(serde_yaml_ng::Value::as_bool)
        {
            return explicit;
        }
        config
            .get(serde_yaml_ng::Value::String("location_filter".to_owned()))
            .and_then(serde_yaml_ng::Value::as_mapping)
            .and_then(|location| {
                location.get(serde_yaml_ng::Value::String("workplace_policy".to_owned()))
            })
            .and_then(serde_yaml_ng::Value::as_mapping)
            .is_some()
    }

    #[cfg(test)]
    pub(crate) fn parse_scan_history_settings_file(
        path: &Path,
    ) -> Result<ScanHistorySettings, String> {
        Ok(scan_history_settings(
            read_portals_config_file(path)?.as_ref(),
        ))
    }

    pub(crate) fn parse_recheck_after_days(config: &serde_yaml_ng::Mapping) -> Option<i64> {
        let value = config
            .get(serde_yaml_ng::Value::String("scan_history".to_owned()))?
            .as_mapping()?
            .get(serde_yaml_ng::Value::String(
                "recheck_after_days".to_owned(),
            ))?;
        let raw = match value {
            serde_yaml_ng::Value::Number(number) => number.to_string(),
            serde_yaml_ng::Value::String(value) => value.clone(),
            _ => return None,
        };
        let days = parse_integer_prefix(&raw)?;
        (days >= 0).then_some(days)
    }

    pub(crate) fn dedup_key(source: &str, url: &str) -> String {
        if source == "workday"
            && let Some(key) = workday_dedup_key(url)
        {
            return key;
        }
        seen_job_key(url)
    }

    pub(crate) fn language_variant_key(url: &str) -> String {
        seen_job_key(url)
    }

    pub(crate) fn has_seen_listing_key(&self, key: &str) -> bool {
        self.seen_keys.contains(&format!("listing:{key}"))
    }

    pub(crate) fn fingerprint_history(&self) -> &[FingerprintHistoryRow] {
        &self.fingerprint_history
    }

    pub(crate) fn has_seen_key(&self, key: &str) -> bool {
        self.seen_keys.contains(key)
    }

    pub(crate) fn has_seen_posting_with_language(
        &self,
        source: &str,
        url: &str,
        language: Option<&str>,
        title: &str,
        siblings: &[PostingLanguageVariant],
    ) -> bool {
        let key = Self::dedup_key(source, url);
        if !self.seen_keys.contains(&key) {
            return false;
        }
        if !self.dedup_include_language {
            return true;
        }

        let variant_key = seen_job_key(url);
        if !self.seen_keys.contains(&variant_key) {
            return true;
        }
        let Some(seen_rows) = self.seen_language_variants.get(&variant_key) else {
            return true;
        };
        !is_unseen_language_version(
            seen_rows,
            &PostingLanguageVariant {
                language: language.and_then(language_form),
                title: variant_title_key(title),
            },
            siblings,
        )
    }

    pub(crate) fn has_seen_request_posting(
        &self,
        request_postings: &RequestPostingVariants,
        source: &str,
        url: &str,
        language: Option<&str>,
        title: &str,
        siblings: &[PostingLanguageVariant],
    ) -> bool {
        let key = Self::dedup_key(source, url);
        let Some(seen_rows) = request_postings.postings.get(&key) else {
            return false;
        };
        if !self.dedup_include_language {
            return true;
        }
        !is_unseen_language_version(
            seen_rows,
            &PostingLanguageVariant {
                language: language
                    .and_then(language_form)
                    .or_else(|| language_from_url(url)),
                title: variant_title_key(title),
            },
            siblings,
        )
    }

    pub(crate) fn record_request_posting(
        &self,
        request_postings: &mut RequestPostingVariants,
        source: &str,
        url: &str,
        language: Option<&str>,
        title: &str,
    ) {
        request_postings
            .postings
            .entry(Self::dedup_key(source, url))
            .or_default()
            .push(PostingLanguageVariant {
                language: language
                    .and_then(language_form)
                    .or_else(|| language_from_url(url)),
                title: variant_title_key(title),
            });
    }

    pub(crate) fn has_seen_company_role(
        &self,
        company: &str,
        title: &str,
        location: &str,
        requisition_id: Option<&str>,
        language: Option<&str>,
        url: &str,
    ) -> bool {
        self.has_seen_company_role_inner(
            None,
            CompanyRoleCandidate {
                company,
                title,
                location,
                requisition_id,
                language,
                url,
            },
        )
    }

    pub(crate) fn has_seen_company_role_with_request(
        &self,
        request_roles: &RequestCompanyRoles,
        candidate: CompanyRoleCandidate<'_>,
    ) -> bool {
        self.has_seen_company_role_inner(Some(request_roles), candidate)
    }

    fn has_seen_company_role_inner(
        &self,
        request_roles: Option<&RequestCompanyRoles>,
        candidate: CompanyRoleCandidate<'_>,
    ) -> bool {
        let Some(key) = company_role_key(
            candidate.company,
            candidate.title,
            candidate.location,
            self.dedup_include_location,
            &self.company_canonicalizer,
        ) else {
            return false;
        };
        let requisition_id =
            tracker_requisition_id(candidate.url, candidate.title, candidate.requisition_id);
        self.matching_company_role_rows(&key, request_roles)
            .iter()
            .any(|rows| {
                role_rows_match(
                    rows,
                    requisition_id.as_deref(),
                    candidate.language,
                    candidate.url,
                    self.dedup_include_language,
                )
            })
    }

    pub(crate) fn record_request_company_role(
        &self,
        request_roles: &mut RequestCompanyRoles,
        candidate: CompanyRoleCandidate<'_>,
    ) {
        if !is_valid_company_role_seed(candidate.company, candidate.title) {
            return;
        }
        let Some(key) = company_role_key(
            candidate.company,
            candidate.title,
            candidate.location,
            self.dedup_include_location,
            &self.company_canonicalizer,
        ) else {
            return;
        };
        let requisition_id =
            tracker_requisition_id(candidate.url, candidate.title, candidate.requisition_id)
                .as_deref()
                .and_then(normalize_requisition_id);
        request_roles
            .roles
            .entry(key)
            .or_default()
            .push(SeenCompanyRole {
                requisition_id,
                language: candidate
                    .language
                    .and_then(language_form)
                    .or_else(|| language_from_url(candidate.url)),
                unrecorded_requisition: false,
            });
    }

    fn company_role_rows_for_key(
        &self,
        key: &CompanyRoleKey,
        request_roles: Option<&RequestCompanyRoles>,
    ) -> Vec<SeenCompanyRole> {
        let mut rows = self
            .seen_company_roles
            .get(key)
            .cloned()
            .unwrap_or_default();
        if let Some(request_roles) = request_roles {
            rows.extend(request_roles.roles.get(key).into_iter().flatten().cloned());
        }
        rows
    }

    fn matching_company_role_rows(
        &self,
        candidate: &CompanyRoleKey,
        request_roles: Option<&RequestCompanyRoles>,
    ) -> Vec<Vec<SeenCompanyRole>> {
        let mut matches = Vec::new();
        if !self.dedup_include_location {
            let rows = self.company_role_rows_for_key(candidate, request_roles);
            if !rows.is_empty() {
                matches.push(rows);
            }
            return matches;
        }

        if candidate.location.is_some() {
            let exact = self.company_role_rows_for_key(candidate, request_roles);
            if !exact.is_empty() {
                matches.push(exact);
            }
            let wildcard = CompanyRoleKey {
                base: candidate.base.clone(),
                location: None,
            };
            let wildcard_rows = self.company_role_rows_for_key(&wildcard, request_roles);
            if !wildcard_rows.is_empty() {
                matches.push(wildcard_rows);
            }
        } else {
            let wildcard = CompanyRoleKey {
                base: candidate.base.clone(),
                location: None,
            };
            let wildcard_rows = self.company_role_rows_for_key(&wildcard, request_roles);
            if !wildcard_rows.is_empty() {
                matches.push(wildcard_rows);
            }
            let mut located_rows = Vec::new();
            for (key, rows) in &self.seen_company_roles {
                if key.base == candidate.base && key.location.is_some() {
                    located_rows.extend(rows.iter().cloned());
                }
            }
            if let Some(request_roles) = request_roles {
                for (key, rows) in &request_roles.roles {
                    if key.base == candidate.base && key.location.is_some() {
                        located_rows.extend(rows.iter().cloned());
                    }
                }
            }
            if !located_rows.is_empty() {
                matches.push(located_rows);
            }
        }
        matches
    }

    pub(crate) fn is_blacklisted(&self, company: &str, url: &str) -> bool {
        let company_key = normalize_company(company);
        if self
            .blacklist
            .iter()
            .any(|entry| !entry.domain && entry.value == company_key)
        {
            return true;
        }

        let Some(host) = Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(normalize_domain))
        else {
            return false;
        };
        self.blacklist.iter().any(|entry| {
            entry.domain && (host == entry.value || host.ends_with(&format!(".{}", entry.value)))
        })
    }

    fn load_scan_history(
        &mut self,
        path: &Path,
        today: &str,
        recheck_after_days: Option<i64>,
    ) -> Result<(), String> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(read_error(path, error)),
        };
        let mut reader = BufReader::new(file);
        let mut bytes = Vec::new();
        let mut first_line = true;
        loop {
            bytes.clear();
            let count = reader
                .read_until(b'\n', &mut bytes)
                .map_err(|error| read_error(path, error))?;
            if count == 0 {
                break;
            }
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            let line = String::from_utf8_lossy(&bytes);
            let mut line = line.as_ref();
            if first_line {
                first_line = false;
                line = line.strip_prefix('\u{feff}').unwrap_or(line);
                if line.starts_with("url\t") {
                    continue;
                }
            }
            self.add_history_row(line, today, recheck_after_days);
        }
        self.finish_duplicate_history_rows(today, recheck_after_days);
        Ok(())
    }

    fn add_history_row(&mut self, line: &str, today: &str, recheck_after_days: Option<i64>) {
        if line.trim().is_empty() {
            return;
        }
        let cells = line.split('\t').collect::<Vec<_>>();
        let url = unescape_formula_cell(cells.first().copied().unwrap_or_default());
        if url.is_empty() {
            return;
        }
        let first_seen = unescape_formula_cell(cells.get(1).copied().unwrap_or_default());
        let status = unescape_formula_cell(cells.get(5).copied().unwrap_or_default());
        let status = if status.is_empty() { "added" } else { status };
        let title = unescape_formula_cell(cells.get(3).copied().unwrap_or_default());
        let company = unescape_formula_cell(cells.get(4).copied().unwrap_or_default());
        let location = unescape_formula_cell(cells.get(6).copied().unwrap_or_default());
        let language = unescape_formula_cell(cells.get(13).copied().unwrap_or_default());
        let requisition_id = unescape_formula_cell(cells.get(12).copied().unwrap_or_default());
        self.record_posting_attributes(url, requisition_id, language);
        let fingerprint = unescape_formula_cell(cells.get(7).copied().unwrap_or_default());
        if !fingerprint.trim().is_empty() {
            self.fingerprint_history.push(FingerprintHistoryRow {
                url: url.trim().to_owned(),
                date_str: first_seen.trim().to_owned(),
                company: company.trim().to_owned(),
                title: title.trim().to_owned(),
                fingerprint: fingerprint.trim().to_owned(),
            });
        }
        let listing_key = cells
            .get(14)
            .map(|value| unescape_formula_cell(value))
            .filter(|value| listing_fingerprint::is_valid_listing_key(value));
        if status == "added" {
            self.added_history_urls.insert(seen_job_key(url));
            if let Some(listing_key) = listing_key.as_ref() {
                self.recheck_listing_tokens
                    .insert(seen_job_key(url), format!("listing:{listing_key}"));
            }
        }
        if status == "skipped_dup" && recheck_after_days.is_some() {
            self.deferred_duplicate_rows.push(DeferredDuplicateRow {
                url: url.to_owned(),
                first_seen: first_seen.to_owned(),
                title: title.to_owned(),
                language: language.to_owned(),
            });
            return;
        }
        let key = seen_job_key(url);
        if !history_status_pins(status, first_seen, today, recheck_after_days) {
            if !OBSERVATIONAL_STATUSES.contains(&status) {
                self.recheck_candidates.insert(key);
            }
            return;
        }

        self.seen_keys.insert(key);
        if (status == "added" || status.starts_with("cooldown:"))
            && let Some(listing_key) = listing_key
        {
            self.seen_keys.insert(format!("listing:{listing_key}"));
        }
        self.record_history_language_variant(url, language, title);
        if status == "added" {
            self.record_company_role(company, title, location, requisition_id, language, url);
        }
        let source = unescape_formula_cell(cells.get(2).copied().unwrap_or_default());
        if is_workday_source(source)
            && (status == "added" || status.starts_with("cooldown:"))
            && let Some(key) = workday_dedup_key(url)
        {
            self.seen_keys.insert(key);
        }
    }

    fn finish_duplicate_history_rows(&mut self, today: &str, recheck_after_days: Option<i64>) {
        for row in std::mem::take(&mut self.deferred_duplicate_rows) {
            let key = seen_job_key(&row.url);
            if self.seen_keys.contains(&key) {
                self.record_history_language_variant(&row.url, &row.language, &row.title);
                continue;
            }
            if history_status_pins("skipped_dup", &row.first_seen, today, recheck_after_days) {
                self.seen_keys.insert(key);
                self.record_history_language_variant(&row.url, &row.language, &row.title);
            } else {
                self.recheck_candidates.insert(key);
            }
        }
    }

    fn record_history_language_variant(&mut self, url: &str, language: &str, title: &str) {
        if !self.dedup_include_language {
            return;
        }
        self.record_language_variant(
            url,
            language_form(language).or_else(|| language_from_url(url)),
            title,
        );
    }

    fn record_company_role(
        &mut self,
        company: &str,
        title: &str,
        location: &str,
        requisition_id: &str,
        language: &str,
        url: &str,
    ) {
        self.record_company_role_parts(
            company,
            title,
            location,
            normalize_requisition_id(requisition_id),
            language_form(language).or_else(|| language_from_url(url)),
        );
    }

    fn record_company_role_parts(
        &mut self,
        company: &str,
        title: &str,
        location: &str,
        requisition_id: Option<String>,
        language: Option<String>,
    ) {
        if !is_valid_company_role_seed(company, title) {
            return;
        }
        let Some(key) = company_role_key(
            company,
            title,
            location,
            self.dedup_include_location,
            &self.company_canonicalizer,
        ) else {
            return;
        };
        self.seen_company_roles
            .entry(key)
            .or_default()
            .push(SeenCompanyRole {
                requisition_id,
                language,
                unrecorded_requisition: false,
            });
    }

    fn record_unrecorded_pipeline_role(
        &mut self,
        company: &str,
        title: &str,
        location: &str,
        language: Option<String>,
    ) {
        if !is_valid_company_role_seed(company, title) {
            return;
        }
        let Some(key) = company_role_key(
            company,
            title,
            location,
            self.dedup_include_location,
            &self.company_canonicalizer,
        ) else {
            return;
        };
        self.seen_company_roles
            .entry(key)
            .or_default()
            .push(SeenCompanyRole {
                requisition_id: None,
                language,
                unrecorded_requisition: true,
            });
    }

    fn record_posting_attributes(&mut self, url: &str, requisition_id: &str, language: &str) {
        let key = seen_job_key(url);
        let attributes = self.posting_attributes.entry(key).or_default();
        if !requisition_id.trim().is_empty() {
            attributes.requisition_id = Some(requisition_id.to_owned());
        }
        if !language.trim().is_empty() {
            attributes.language = Some(language.to_owned());
        }
    }

    fn record_language_variant(&mut self, url: &str, language: Option<String>, title: &str) {
        if !self.dedup_include_language {
            return;
        }
        let key = seen_job_key(url);
        self.seen_language_variants
            .entry(key)
            .or_default()
            .push(PostingLanguageVariant {
                language,
                title: variant_title_key(title),
            });
    }

    fn load_pipeline(&mut self, text: &str, data_root: &Path) {
        static CHECKBOX: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
            Regex::new(r"^\s*- \[([ xX])\]\s+").expect("valid pipeline checkbox pattern")
        });
        static URL: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
            Regex::new(r"https?://[^\s|]+").expect("valid pipeline URL pattern")
        });
        static HEADING: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
            Regex::new(r"^(#+)\s+(.*)$").expect("valid pipeline heading pattern")
        });
        static PROCESSED: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
            Regex::new(r"(?i)^processed\b").expect("valid processed heading pattern")
        });
        let mut in_processed = false;
        for line in text.lines() {
            if let Some(heading) = HEADING.captures(line) {
                let level = heading
                    .get(1)
                    .map(|value| value.as_str().len())
                    .unwrap_or_default();
                if level <= 2 {
                    let name = heading
                        .get(2)
                        .map(|value| value.as_str())
                        .unwrap_or_default();
                    in_processed = level == 2 && PROCESSED.is_match(name.trim());
                }
            }
            let Some(entry) = CHECKBOX.captures(line) else {
                continue;
            };
            let marker = entry.get(1).map(|value| value.as_str()).unwrap_or_default();
            let finished = marker.eq_ignore_ascii_case("x") || in_processed;
            let Some(entry_match) = entry.get(0) else {
                continue;
            };
            if let Some(found) = URL.find(&line[entry_match.end()..]) {
                let url = &line[entry_match.end() + found.start()..entry_match.end() + found.end()];
                let key = seen_job_key(url);
                if !(finished && self.recheck_candidates.contains(&key)) {
                    self.seen_keys.insert(key.clone());
                    if let Some(listing_token) = self.recheck_listing_tokens.get(&key) {
                        self.seen_keys.insert(listing_token.clone());
                    }
                    let cells = line.split('|').map(str::trim).collect::<Vec<_>>();
                    let url_cell = cells
                        .iter()
                        .position(|cell| URL.is_match(cell))
                        .unwrap_or_default();
                    let title = cells
                        .get(url_cell.saturating_add(2))
                        .copied()
                        .unwrap_or_default();
                    self.record_language_variant(url, language_from_url(url), title);
                }
            }

            if let Some(row) = pipeline_role_row(line) {
                let posting_url =
                    local_jd_posting_url(data_root, &row.url).unwrap_or_else(|| row.url.clone());
                let key = seen_job_key(&posting_url);
                let attributes = self.posting_attributes.get(&key);
                let requisition_id = tracker_requisition_id(
                    &posting_url,
                    "",
                    attributes.and_then(|attributes| attributes.requisition_id.as_deref()),
                );
                let language = attributes
                    .and_then(|attributes| attributes.language.as_deref())
                    .and_then(language_form)
                    .or_else(|| language_from_url(&posting_url));
                if requisition_id.is_none()
                    && !self.added_history_urls.contains(&key)
                    && !posting_url.is_empty()
                {
                    self.record_unrecorded_pipeline_role(
                        &row.company,
                        &row.role,
                        &row.location,
                        language,
                    );
                } else {
                    self.record_company_role_parts(
                        &row.company,
                        &row.role,
                        &row.location,
                        requisition_id.as_deref().and_then(normalize_requisition_id),
                        language,
                    );
                }
            }
        }
    }

    fn load_applications(&mut self, text: &str, data_root: &Path, code_root: &Path) {
        static URL: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
            Regex::new(r"https?://[^\s|)]+").expect("valid tracker URL pattern")
        });

        for application in tracker::parse_applications(text, data_root, code_root) {
            let url_key = (!application.url.is_empty()).then(|| seen_job_key(&application.url));
            let attributes = url_key
                .as_ref()
                .and_then(|key| self.posting_attributes.get(key));
            let requisition_id = tracker_requisition_id(
                &application.url,
                &application.notes,
                attributes.and_then(|attributes| attributes.requisition_id.as_deref()),
            );
            let language = attributes.and_then(|attributes| attributes.language.as_deref());
            self.record_company_role_parts(
                &application.company,
                &application.role,
                &application.location,
                requisition_id.as_deref().and_then(normalize_requisition_id),
                language.and_then(language_form),
            );
        }

        for found in URL.find_iter(text) {
            let url = found.as_str();
            self.seen_keys.insert(seen_job_key(url));
            self.record_language_variant(url, language_from_url(url), "");
        }
    }

    #[cfg(test)]
    pub(crate) fn load_documents(
        scan_history: Option<&str>,
        pipeline: Option<&str>,
        applications: Option<&str>,
        blacklist: Option<&str>,
        today: &str,
    ) -> Self {
        Self::load_documents_with_recheck_after_days(
            scan_history,
            pipeline,
            applications,
            blacklist,
            today,
            None,
        )
    }

    #[cfg(test)]
    fn load_documents_with_recheck_after_days(
        scan_history: Option<&str>,
        pipeline: Option<&str>,
        applications: Option<&str>,
        blacklist: Option<&str>,
        today: &str,
        recheck_after_days: Option<i64>,
    ) -> Self {
        Self::load_documents_with_settings(
            scan_history,
            pipeline,
            applications,
            blacklist,
            today,
            recheck_after_days,
            false,
        )
    }

    #[cfg(test)]
    pub(crate) fn load_documents_with_settings(
        scan_history: Option<&str>,
        pipeline: Option<&str>,
        applications: Option<&str>,
        blacklist: Option<&str>,
        today: &str,
        recheck_after_days: Option<i64>,
        dedup_include_language: bool,
    ) -> Self {
        Self::load_documents_with_location_settings(
            scan_history,
            pipeline,
            applications,
            blacklist,
            today,
            ScanHistorySettings {
                recheck_after_days,
                dedup_include_language,
                ..ScanHistorySettings::default()
            },
        )
    }

    #[cfg(test)]
    fn load_documents_with_location_settings(
        scan_history: Option<&str>,
        pipeline: Option<&str>,
        applications: Option<&str>,
        blacklist: Option<&str>,
        today: &str,
        settings: ScanHistorySettings,
    ) -> Self {
        let mut result = Self {
            dedup_include_language: settings.dedup_include_language,
            dedup_include_location: settings.dedup_include_location,
            ..Self::default()
        };
        if let Some(text) = scan_history {
            let mut first_line = true;
            for raw_line in text.lines() {
                let mut line = raw_line;
                if first_line {
                    first_line = false;
                    line = line.strip_prefix('\u{feff}').unwrap_or(line);
                    if line.starts_with("url\t") {
                        continue;
                    }
                }
                result.add_history_row(line, today, settings.recheck_after_days);
            }
        }
        result.finish_duplicate_history_rows(today, settings.recheck_after_days);
        if let Some(text) = pipeline {
            result.load_pipeline(text, Path::new("."));
        }
        if let Some(text) = applications {
            result.load_applications(text, Path::new("."), Path::new("."));
        }
        if let Some(text) = blacklist {
            result.blacklist = parse_blacklist(text);
        }
        result
    }
}

impl CompanyCanonicalizer {
    fn from_yaml(value: Option<&serde_yaml_ng::Value>) -> Self {
        let Some(serde_yaml_ng::Value::Mapping(entries)) = value else {
            return Self::default();
        };

        let mut canonical_keys = HashSet::new();
        let mut aliases = Vec::new();
        for (canonical, list) in entries {
            let Some(canonical) = canonical.as_str() else {
                continue;
            };
            let canonical = default_company_normalizer(canonical);
            if canonical.is_empty() {
                continue;
            }
            canonical_keys.insert(canonical.clone());
            let values = match list {
                serde_yaml_ng::Value::Sequence(values) => values.iter().collect::<Vec<_>>(),
                value => vec![value],
            };
            aliases.push((canonical, values));
        }

        let mut result = Self::default();
        for canonical in &canonical_keys {
            result.aliases.insert(canonical.clone(), canonical.clone());
        }

        let mut explicit_targets: HashMap<String, HashSet<String>> = HashMap::new();
        let mut stem_targets: HashMap<String, HashSet<String>> = HashMap::new();
        for (canonical, values) in aliases {
            for value in values {
                let alias = default_company_normalizer(&company_alias_value(value));
                claim_company_alias(&mut explicit_targets, &alias, &canonical, &canonical_keys);
                let spelled = company_alias_spelling(&alias);
                if spelled != alias {
                    claim_company_alias(
                        &mut explicit_targets,
                        &spelled,
                        &canonical,
                        &canonical_keys,
                    );
                }
                let stemmed = company_role_company_stem(&alias);
                if !stemmed.is_empty() && stemmed != alias {
                    claim_company_alias(&mut stem_targets, &stemmed, &canonical, &canonical_keys);
                }
            }
        }

        for (alias, targets) in &explicit_targets {
            let spelled = company_alias_spelling(alias);
            if explicit_targets
                .get(&spelled)
                .is_some_and(|spelled_targets| spelled_targets.len() > 1)
            {
                result.ambiguous_explicit.insert(spelled.clone());
                if spelled != *alias {
                    result.ambiguous_explicit.insert(alias.clone());
                }
                continue;
            }
            if targets.len() == 1 {
                if let Some(target) = targets.iter().next() {
                    result.aliases.insert(alias.clone(), target.clone());
                }
            } else {
                result.ambiguous_explicit.insert(alias.clone());
            }
        }
        for (stem, targets) in stem_targets {
            if explicit_targets.contains_key(&stem) || targets.len() != 1 {
                continue;
            }
            if let Some(target) = targets.iter().next() {
                result.aliases.insert(stem, target.clone());
            }
        }
        result
    }

    fn canonicalize(&self, name: &str) -> String {
        let key = default_company_normalizer(name);
        let spelled = company_alias_spelling(&key);
        let own_name = self
            .aliases
            .get(&key)
            .is_some_and(|canonical| canonical == &key);
        if !own_name && self.ambiguous_explicit.contains(&spelled) {
            return spelled;
        }
        if self.ambiguous_explicit.contains(&key) {
            return key;
        }
        if let Some(canonical) = self.aliases.get(&key) {
            return canonical.clone();
        }
        if spelled != key
            && let Some(canonical) = self.aliases.get(&spelled)
        {
            return canonical.clone();
        }
        let stemmed = company_role_company_stem(&key);
        if stemmed != key
            && let Some(canonical) = self.aliases.get(&stemmed)
        {
            return canonical.clone();
        }
        key
    }
}

fn claim_company_alias(
    targets: &mut HashMap<String, HashSet<String>>,
    form: &str,
    canonical: &str,
    canonical_keys: &HashSet<String>,
) {
    if form.is_empty() || canonical_keys.contains(form) {
        return;
    }
    targets
        .entry(form.to_owned())
        .or_default()
        .insert(canonical.to_owned());
}

fn company_alias_value(value: &serde_yaml_ng::Value) -> String {
    match value {
        serde_yaml_ng::Value::String(value) => value.clone(),
        serde_yaml_ng::Value::Null => String::new(),
        serde_yaml_ng::Value::Bool(value) => value.to_string(),
        serde_yaml_ng::Value::Number(value) => value.to_string(),
        serde_yaml_ng::Value::Sequence(values) => values
            .iter()
            .map(company_alias_value)
            .collect::<Vec<_>>()
            .join(","),
        serde_yaml_ng::Value::Mapping(_) => "[object Object]".to_owned(),
        _ => String::new(),
    }
}

fn default_company_normalizer(name: &str) -> String {
    name.trim().to_lowercase()
}

fn scan_history_settings(config: Option<&serde_yaml_ng::Mapping>) -> ScanHistorySettings {
    let Some(config) = config else {
        return ScanHistorySettings::default();
    };
    ScanHistorySettings {
        recheck_after_days: ExploreDedup::parse_recheck_after_days(config),
        dedup_include_language: ExploreDedup::parse_dedup_include_language(config),
        dedup_include_location: ExploreDedup::parse_dedup_include_location(config),
    }
}

fn is_unseen_language_version(
    seen_rows: &[PostingLanguageVariant],
    candidate: &PostingLanguageVariant,
    siblings: &[PostingLanguageVariant],
) -> bool {
    let Some(candidate_language) = candidate.language.as_deref() else {
        return false;
    };
    if seen_rows.is_empty() {
        return false;
    }
    let known_siblings = siblings
        .iter()
        .filter_map(|sibling| {
            Some((
                language_form(sibling.language.as_deref()?)?,
                variant_title_key(&sibling.title),
            ))
        })
        .collect::<Vec<_>>();
    seen_rows.iter().all(|row| {
        let language = row.language.as_deref().or_else(|| {
            let matching = if row.title.is_empty() {
                Vec::new()
            } else {
                known_siblings
                    .iter()
                    .filter(|sibling| sibling.1 == row.title)
                    .collect::<Vec<_>>()
            };
            if matching.len() == 1 {
                Some(matching[0].0.as_str())
            } else {
                known_siblings.first().map(|sibling| sibling.0.as_str())
            }
        });
        language.is_some_and(|language| language != candidate_language)
    })
}

fn language_form(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('_', "-");
    let Ok(mut locale) = normalized.parse::<icu_locale::Locale>() else {
        return Some(trimmed.to_lowercase());
    };
    std::thread_local! {
        static CANONICALIZER: std::cell::RefCell<icu_locale::LocaleCanonicalizer> =
            const { std::cell::RefCell::new(icu_locale::LocaleCanonicalizer::new_extended()) };
    }
    CANONICALIZER.with(|canonicalizer| canonicalizer.borrow().canonicalize(&mut locale));
    Some(locale.id.language.to_string().to_ascii_lowercase())
}

pub(crate) fn language_from_url(raw: &str) -> Option<String> {
    Url::parse(raw.trim())
        .ok()?
        .query_pairs()
        .find(|(name, _)| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "language" | "lang" | "locale"
            )
        })
        .and_then(|(_, value)| language_form(&value))
}

fn variant_title_key(title: &str) -> String {
    let normalized = title.nfkc().collect::<String>().to_lowercase();
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn configured_path(name: &str, fallback: PathBuf) -> PathBuf {
    let Some(value) = env::var_os(name).filter(|value| !value.is_empty()) else {
        return fallback;
    };
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn read_portals_config_file(path: &Path) -> Result<Option<serde_yaml_ng::Mapping>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(read_error(path, error)),
    };
    let source = String::from_utf8_lossy(&bytes);
    let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(&source)
        .map_err(|error| format!("failed to parse portals.yml: {error}"))?;
    config
        .as_mapping()
        .cloned()
        .map(Some)
        .ok_or_else(|| "portals.yml must contain a YAML mapping".to_owned())
}

fn read_optional_text(path: &Path) -> Result<Option<String>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(read_error(path, error)),
    }
}

fn read_error(path: &Path, error: std::io::Error) -> String {
    format!(
        "Could not read Explore dedup data at {}: {error}",
        path.display()
    )
}

fn unescape_formula_cell(value: &str) -> &str {
    let apostrophes = value.bytes().take_while(|byte| *byte == b'\'').count();
    if apostrophes > 0
        && value
            .as_bytes()
            .get(apostrophes)
            .is_some_and(|byte| matches!(byte, b'=' | b'+' | b'-' | b'@'))
    {
        &value[1..]
    } else {
        value
    }
}

fn history_status_pins(
    status: &str,
    first_seen: &str,
    today: &str,
    recheck_after_days: Option<i64>,
) -> bool {
    if OBSERVATIONAL_STATUSES.contains(&status) {
        return false;
    }
    if let Some(cooldown_until) = status
        .strip_prefix("cooldown:")
        .and_then(|value| value.rsplit(':').next())
    {
        return today < cooldown_until;
    }
    if PERMANENT_STATUSES.contains(&status) || !RECHECKABLE_STATUSES.contains(&status) {
        return true;
    }
    let Some(recheck_after_days) = recheck_after_days else {
        return true;
    };
    let (Ok(first_seen), Ok(today)) = (
        NaiveDate::parse_from_str(first_seen, "%Y-%m-%d"),
        NaiveDate::parse_from_str(today, "%Y-%m-%d"),
    ) else {
        return true;
    };
    (today - first_seen).num_days() < recheck_after_days
}

fn parse_integer_prefix(value: &str) -> Option<i64> {
    let value = value
        .trim_start_matches(|character: char| character.is_whitespace() || character == '\u{feff}');
    let digits_start = usize::from(value.starts_with(['+', '-']));
    let digit_count = value[digits_start..]
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    if digit_count == 0 {
        return None;
    }
    let end = digits_start + digit_count;
    let prefix = value.get(..end)?;
    match prefix.parse::<i64>() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            let parsed = prefix.parse::<f64>().ok()?;
            if !parsed.is_finite() {
                return None;
            }
            Some(if parsed.is_sign_negative() {
                i64::MIN
            } else {
                i64::MAX
            })
        }
    }
}

fn is_workday_source(source: &str) -> bool {
    let source = source.strip_suffix("-full").unwrap_or(source);
    source.strip_suffix("-history").unwrap_or(source) == "workday"
}

fn seen_job_key(url: &str) -> String {
    posting_urls::canonical_job_key(url)
        .or_else(|| posting_urls::normalize_url(url))
        .unwrap_or_else(|| url.to_owned())
}

fn pipeline_role_row(line: &str) -> Option<PipelineRoleRow> {
    static CHECKBOX: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^- \[[ xX]\]\s+").expect("valid strict pipeline role checkbox")
    });
    static URL: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"https?://[^\s|]+").expect("valid pipeline role URL")
    });
    static LOCAL_JD_REF: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^local:jds/[A-Za-z0-9._-]+\.md$").expect("valid local JD reference")
    });
    static LABELED_SEGMENT: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)^(?:posted|trust|yrs|note|rank):\s")
            .expect("valid pipeline metadata segment")
    });

    let checkbox = CHECKBOX.find(line)?;
    let body = &line[checkbox.end()..];
    if body.starts_with("~~") {
        return None;
    }
    let cells = body.split('|').map(str::trim).collect::<Vec<_>>();
    if cells.first().is_some_and(|cell| cell.starts_with("#--")) {
        return None;
    }
    let url_index = cells
        .iter()
        .position(|cell| URL.is_match(cell) || LOCAL_JD_REF.is_match(cell))?;
    let url = *cells.get(url_index)?;
    let company = cells.get(url_index + 1).copied().unwrap_or_default();
    let role = cells.get(url_index + 2).copied().unwrap_or_default();
    let third = cells.get(url_index + 3).copied().unwrap_or_default();
    let location = if url_index == 0 && !LABELED_SEGMENT.is_match(third) {
        third
    } else {
        ""
    };

    Some(PipelineRoleRow {
        url: url.to_owned(),
        company: company.to_owned(),
        role: role.to_owned(),
        location: location.to_owned(),
    })
}

fn local_jd_posting_url(data_root: &Path, reference: &str) -> Option<String> {
    let name = reference.strip_prefix("local:jds/")?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        || !name.ends_with(".md")
    {
        return None;
    }
    let text = fs::read_to_string(data_root.join("jds").join(name)).ok()?;
    let body = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))?;
    let end = body.find("\n---")?;
    let frontmatter = &body[..end];
    let value: serde_yaml_ng::Value = serde_yaml_ng::from_str(frontmatter).ok()?;
    let url = value
        .as_mapping()?
        .get(serde_yaml_ng::Value::String("url".to_owned()))?
        .as_str()?
        .trim();
    let parsed = Url::parse(url).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| url.to_owned())
}

fn workday_dedup_key(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_jobs_host = host.ends_with(".myworkdayjobs.com");
    let is_site_host = host.ends_with(".myworkdaysite.com");
    if !is_jobs_host && !is_site_host {
        return None;
    }
    let segment = parsed.path_segments()?.rfind(|part| !part.is_empty())?;
    let req_id = valid_workday_req_token(segment)?.to_ascii_lowercase();
    let mut scope = host;
    if is_site_host {
        let recruiting_path = parsed.path().strip_prefix("/recruiting/")?;
        let (tenant, _) = recruiting_path.split_once('/')?;
        if !tenant
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return None;
        }
        scope.push_str("/recruiting/");
        scope.push_str(&tenant.to_ascii_lowercase());
    }
    Some(format!("workday:{scope}:{req_id}"))
}

fn valid_workday_req_token(segment: &str) -> Option<String> {
    let (_, raw) = segment.split_once('_')?;
    let token = strip_workday_repost_suffix(raw);
    if token.len() < 3
        || !token
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        || !token.bytes().any(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(token.to_owned())
}

fn strip_workday_repost_suffix(token: &str) -> &str {
    let Some((base, suffix)) = token.rsplit_once('-') else {
        return token;
    };
    if suffix.is_empty()
        || suffix.len() > 2
        || !suffix.bytes().all(|byte| byte.is_ascii_digit())
        || !workday_req_base_shape(base)
    {
        return token;
    }
    if base.contains('-') && (suffix.len() != 1 || suffix == "0") {
        return token;
    }
    base
}

fn workday_req_base_shape(base: &str) -> bool {
    let Some(first_digit) = base.bytes().position(|byte| byte.is_ascii_digit()) else {
        return false;
    };
    let prefix = &base[..first_digit];
    let allowed_prefix = if base.contains('-') {
        prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || byte == b'-')
    } else {
        prefix.bytes().all(|byte| byte.is_ascii_alphabetic())
    };
    if !allowed_prefix
        || !base
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return false;
    }
    let trailing_digits = base
        .bytes()
        .rev()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    trailing_digits >= 2
}

fn parse_blacklist(text: &str) -> Vec<BlacklistEntry> {
    let mut entries = Vec::new();
    let mut keys = HashSet::new();
    for line in text.replace('\r', "").lines() {
        if !line.trim_start().starts_with('|') {
            continue;
        }
        let cells = line.split('|').map(str::trim).collect::<Vec<_>>();
        let company = cells.get(1).copied().unwrap_or_default();
        if company.is_empty()
            || company.eq_ignore_ascii_case("company")
            || company.chars().all(|ch| matches!(ch, '-' | ':' | ' '))
        {
            continue;
        }
        let domain = cells
            .get(3)
            .copied()
            .unwrap_or("company")
            .eq_ignore_ascii_case("domain");
        let value = if domain {
            normalize_domain(company)
        } else {
            normalize_company(company)
        };
        if value.is_empty() {
            continue;
        }
        let key = (domain, value.clone());
        if keys.insert(key) {
            entries.push(BlacklistEntry { value, domain });
        }
    }
    entries
}

fn normalize_company(value: &str) -> String {
    value
        .nfkc()
        .flat_map(char::to_lowercase)
        .filter(|ch| *ch != '\u{0307}')
        .filter(|ch| ch.is_alphanumeric() || is_combining_mark(*ch))
        .collect()
}

#[cfg(test)]
fn company_role_identity_key(company: &str, title: &str) -> Option<String> {
    company_role_identity_key_with_canonicalizer(company, title, &CompanyCanonicalizer::default())
}

fn company_role_identity_key_with_canonicalizer(
    company: &str,
    title: &str,
    canonicalizer: &CompanyCanonicalizer,
) -> Option<String> {
    let company = company_role_company_stem(&canonicalizer.canonicalize(company));
    let title = normalize_role_for_dedup(title);
    if company.is_empty() || title.is_empty() {
        return None;
    }
    Some(format!("{company}::{title}"))
}

fn is_valid_company_role_seed(company: &str, title: &str) -> bool {
    static MARKER: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^[-:]+$").expect("valid tracker marker"));
    let company = company.trim();
    let title = title.trim();
    !company.is_empty()
        && !title.is_empty()
        && !company.eq_ignore_ascii_case("company")
        && !MARKER.is_match(company)
        && !MARKER.is_match(title)
}

fn company_role_key(
    company: &str,
    title: &str,
    location: &str,
    include_location: bool,
    canonicalizer: &CompanyCanonicalizer,
) -> Option<CompanyRoleKey> {
    let base = company_role_identity_key_with_canonicalizer(company, title, canonicalizer)?;
    let location = include_location
        .then(|| normalize_location_for_dedup(location))
        .filter(|location| !location.is_empty());
    Some(CompanyRoleKey { base, location })
}

fn normalize_location_for_dedup(location: &str) -> String {
    static LIST_SEPARATOR: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?iu)\s*(?:[;|·/]\s*|\bor\b)\s*")
            .expect("valid location-list separator pattern")
    });
    static NON_TEXT: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"[^\p{L}\p{M}\p{N}]+").expect("valid location normalization pattern")
    });

    let mut places = std::collections::BTreeSet::new();
    for segment in LIST_SEPARATOR.split(location) {
        let folded = segment
            .nfkc()
            .flat_map(char::to_lowercase)
            .filter(|character| *character != '\u{0307}')
            .collect::<String>();
        let place = NON_TEXT.replace_all(&folded, " ");
        let place = place.split_whitespace().collect::<Vec<_>>().join(" ");
        if !place.is_empty() {
            places.insert(place);
        }
    }
    places.into_iter().collect::<Vec<_>>().join("+")
}

fn trailing_legal_suffix_regex() -> &'static Regex {
    static TRAILING_LEGAL_SUFFIX: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:^|[\s,.])(?:incorporated|corporation|company|limited|",
            r"kgaa|inc|corp|co|llc|llp|lp|plc|pc|apc|gmbh|ag|mbh|ug|",
            r"sas|sarl|eurl|snc|scs|sca|sa|spa|srl|ltda|saa|sll|slu|sl|",
            r"bv|nv|cv|ab|as|oyj|oy|kf|sf|aps|se|pjsc|jsc|zao|ooo|doo|",
            r"kft|zrt|rt|pty|pte|pvt|sdn|bhd)\.?$"
        ))
        .expect("valid company legal suffix pattern")
    });
    &TRAILING_LEGAL_SUFFIX
}

fn company_role_company_stem(value: &str) -> String {
    let mut folded = value
        .nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let original = folded.clone();
    let mut guard = 0;
    while !folded.is_empty() && guard < 80 {
        guard += 1;
        let Some(found) = trailing_legal_suffix_regex().find(&folded) else {
            break;
        };
        if found.start() == 0 {
            break;
        }
        folded = folded[..found.start()]
            .trim_end_matches(|character: char| {
                character.is_whitespace() || matches!(character, ',' | '.')
            })
            .trim()
            .to_owned();
    }
    if folded.is_empty() { original } else { folded }
}

fn company_alias_spelling(name: &str) -> String {
    let key = name
        .nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let Some(found) = trailing_legal_suffix_regex().find(&key) else {
        return key;
    };
    if found.start() == 0 {
        return key;
    }
    let suffix = found
        .as_str()
        .trim_start_matches(|character: char| {
            character.is_whitespace() || matches!(character, ',' | '.')
        })
        .trim_end_matches('.');
    let head = key[..found.start()]
        .trim_end_matches(|character: char| {
            character.is_whitespace() || matches!(character, ',' | '.')
        })
        .trim();
    if head.is_empty() || suffix.is_empty() {
        key
    } else {
        format!("{head} {suffix}")
    }
}

const ROLE_LOCATION_SUFFIXES: &[&str] = &[
    "amer",
    "americas",
    "amsterdam",
    "apac",
    "austin",
    "barcelona",
    "bay area",
    "belgium",
    "berlin",
    "boston",
    "brussels",
    "budapest",
    "canada",
    "chicago",
    "copenhagen",
    "distributed",
    "dublin",
    "emea",
    "eu",
    "europe",
    "finland",
    "france",
    "frankfurt",
    "germany",
    "hamburg",
    "helsinki",
    "hybrid",
    "india",
    "ireland",
    "italy",
    "la",
    "latin america",
    "lisbon",
    "london",
    "los angeles",
    "madrid",
    "melbourne",
    "milan",
    "montreal",
    "munich",
    "netherlands",
    "new york",
    "north america",
    "nyc",
    "on site",
    "onsite",
    "oslo",
    "paris",
    "poland",
    "porto",
    "prague",
    "remote",
    "rome",
    "san francisco",
    "seattle",
    "sf",
    "singapore",
    "spain",
    "stockholm",
    "sydney",
    "tokyo",
    "toronto",
    "uk",
    "united kingdom",
    "united states",
    "us",
    "u s",
    "usa",
    "u s a",
    "vancouver",
    "vienna",
    "warsaw",
    "wfh",
    "work from home",
    "zurich",
];

const ROLE_REMOTE_SUFFIXES: &[&str] = &[
    "distributed",
    "hybrid",
    "on site",
    "onsite",
    "remote",
    "wfh",
    "work from home",
];

fn normalize_role_suffix_tag(tag: &str) -> String {
    let mut normalized = String::new();
    let mut separated = false;
    for character in tag.nfkc().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            if separated && !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push(character);
            separated = false;
        } else {
            separated = true;
        }
    }
    normalized
}

fn is_role_location_suffix(tag: &str) -> bool {
    static MULTI_SEPARATOR: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"[,/|;]+|\s+(?:and|or)\s+").expect("valid role location separator")
    });
    let normalized = normalize_role_suffix_tag(tag);
    if ROLE_LOCATION_SUFFIXES.contains(&normalized.as_str()) {
        return true;
    }
    let parts = MULTI_SEPARATOR
        .split(&tag.to_lowercase())
        .map(normalize_role_suffix_tag)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() > 1
        && parts
            .iter()
            .all(|part| ROLE_LOCATION_SUFFIXES.contains(&part.as_str()))
    {
        return true;
    }
    ROLE_REMOTE_SUFFIXES.iter().any(|remote| {
        normalized
            .strip_prefix(&format!("{remote} "))
            .is_some_and(|location| ROLE_LOCATION_SUFFIXES.contains(&location))
    })
}

fn is_role_gender_tag(tag: &str) -> bool {
    static GENDER_TAG: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^(?:[mwfdx](?:\s*/\s*(?:[mwfdx]|div|divers)){1,3}|(?:h\s*/\s*f|f\s*/\s*h)(?:\s*/\s*[xd])?|all genders?)$")
            .expect("valid role gender tag")
    });
    GENDER_TAG.is_match(tag.trim())
}

fn normalize_role_for_dedup(value: &str) -> String {
    static BRACKETED: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"\s*[\[(]([^\[\]\(\)]+)[\])]\s*$").expect("valid bracketed role suffix")
    });
    static PIPED: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"\s*\|\s*([^|]+?)\s*$").expect("valid piped role suffix")
    });
    static TRAILED: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^(.*)\s*[-–—,]\s+([^,|–—]+)\s*$").expect("valid trailed role suffix")
    });
    let mut title = value
        .nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>();
    loop {
        if let Some(captures) = BRACKETED.captures(&title)
            && let (Some(full), Some(tag)) = (captures.get(0), captures.get(1))
            && (is_role_location_suffix(tag.as_str()) || is_role_gender_tag(tag.as_str()))
        {
            title.truncate(full.start());
            title = title.trim_end().to_owned();
            continue;
        }
        if let Some(captures) = PIPED.captures(&title)
            && let (Some(full), Some(tag)) = (captures.get(0), captures.get(1))
            && is_role_location_suffix(tag.as_str())
        {
            title.truncate(full.start());
            title = title.trim_end().to_owned();
            continue;
        }
        if let Some(captures) = TRAILED.captures(&title)
            && let (Some(base), Some(tag)) = (captures.get(1), captures.get(2))
            && is_role_location_suffix(tag.as_str())
        {
            title = base.as_str().trim_end().to_owned();
            continue;
        }
        break;
    }
    let mut normalized = String::new();
    let mut separated = false;
    for character in title.chars() {
        if character == '\u{0307}' {
            continue;
        }
        if character.is_alphanumeric() || is_combining_mark(character) {
            if separated && !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push(character);
            separated = false;
        } else {
            separated = true;
        }
    }
    normalized
}

fn normalize_requisition_id(value: &str) -> Option<String> {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() || matches!(normalized.as_str(), "*" | "?") {
        return None;
    }
    Some(normalized.to_uppercase())
}

fn tracker_requisition_id(
    url: &str,
    notes: &str,
    history_requisition_id: Option<&str>,
) -> Option<String> {
    if let Some(requisition_id) = history_requisition_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(requisition_id.to_owned());
    }
    if let Some(workday_key) = workday_dedup_key(url) {
        return workday_key.rsplit(':').next().map(str::to_owned);
    }
    if let Some(google_key) = posting_urls::canonical_job_key(url)
        && let Some(requisition_id) = google_key.strip_prefix("google-careers:")
    {
        return Some(requisition_id.to_owned());
    }
    tracker_note_requisition_id(notes, url)
}

fn tracker_note_requisition_id(notes: &str, url: &str) -> Option<String> {
    static REQUISITION: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:job\s*id|posting\s*id|",
            r"(?:requisition|req|job|posting|ref(?:erence)?)(?:\s*(?:id|number|no\.?))?|",
            r"jr|r_)[\s:#_-]*",
            r"([a-z][a-z0-9-]*\d[a-z0-9-]*|\d[a-z0-9-]*)\b"
        ))
        .expect("valid tracker requisition-number pattern")
    });
    static ATTACHED_PREFIX: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)^(?:JR[-_]?|R_)\d").expect("valid attached requisition prefix")
    });
    static SEPARATED_PREFIX: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?i)(JR|R_)[\s:#]+$").expect("valid separated requisition prefix")
    });

    let captures = REQUISITION.captures(notes)?;
    let matched = captures.get(0)?.as_str();
    let raw = captures.get(1)?.as_str();
    let raw_start = captures
        .get(1)?
        .start()
        .checked_sub(captures.get(0)?.start())?;
    let before_id = matched.get(..raw_start)?;
    let labelled = if ATTACHED_PREFIX.is_match(matched) {
        matched.to_owned()
    } else if let Some(prefix) = SEPARATED_PREFIX.captures(before_id) {
        format!("{}{}", prefix.get(1)?.as_str(), raw)
    } else {
        raw.to_owned()
    };
    if labelled
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'-')
    {
        return None;
    }
    if is_workday_url(url) {
        Some(strip_workday_repost_suffix(&labelled).to_owned())
    } else {
        Some(labelled.to_uppercase())
    }
}

fn is_workday_url(raw: &str) -> bool {
    Url::parse(raw.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| {
            host.ends_with(".myworkdayjobs.com") || host.ends_with(".myworkdaysite.com")
        })
}

fn distinct_requisition(rows: &[SeenCompanyRole], candidate: Option<&str>) -> bool {
    let Some(candidate) = candidate.and_then(normalize_requisition_id) else {
        return false;
    };
    if rows.iter().any(|row| row.unrecorded_requisition) {
        return false;
    }
    let named = rows
        .iter()
        .filter_map(|row| row.requisition_id.as_deref())
        .collect::<HashSet<_>>();
    named.is_empty() || !named.contains(candidate.as_str())
}

fn distinct_role_language(
    rows: &[SeenCompanyRole],
    requisition_id: Option<&str>,
    language: Option<&str>,
    url: &str,
) -> bool {
    let Some(candidate_language) = language
        .and_then(language_form)
        .or_else(|| language_from_url(url))
    else {
        return false;
    };
    let candidate_requisition = requisition_id.and_then(normalize_requisition_id);
    let mut overlapping: HashMap<Option<String>, Vec<Option<String>>> = HashMap::new();
    for row in rows {
        if candidate_requisition.as_ref().is_some_and(|candidate| {
            row.requisition_id
                .as_ref()
                .is_some_and(|seen| seen != candidate)
        }) {
            continue;
        }
        overlapping
            .entry(row.requisition_id.clone())
            .or_default()
            .push(row.language.clone());
    }
    !overlapping.is_empty()
        && overlapping.values().all(|languages| {
            !languages.is_empty()
                && languages.iter().all(Option::is_some)
                && languages
                    .iter()
                    .flatten()
                    .all(|seen| seen != &candidate_language)
        })
}

fn role_rows_match(
    rows: &[SeenCompanyRole],
    requisition_id: Option<&str>,
    language: Option<&str>,
    url: &str,
    dedup_include_language: bool,
) -> bool {
    !distinct_requisition(rows, requisition_id)
        && (!dedup_include_language || !distinct_role_language(rows, requisition_id, language, url))
}

fn normalize_domain(value: &str) -> String {
    let mut result = value.trim().to_ascii_lowercase();
    if result.len() > 1 && result.ends_with('.') && !result.ends_with("..") {
        result.pop();
    }
    result
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    #[test]
    fn ac_331_scan_history_status_and_cooldown_rules_match_legacy() {
        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\n",
            "https://example.test/added\t2026-01-01\tgreenhouse-full\tEngineer\tExample\tadded\n",
            "https://example.test/observed\t2026-01-01\tgreenhouse-full\tEngineer\tExample\tskipped_title\n",
            "https://example.test/expired-cooldown\t2026-01-01\tgreenhouse-full\tEngineer\tExample\tcooldown:scan:2026-12-11\n",
            "https://example.test/active-cooldown\t2026-01-01\tgreenhouse-full\tEngineer\tExample\tcooldown:scan:2026-12-13\n",
            "https://example.test/unknown-status\t2026-01-01\tgreenhouse-full\tEngineer\tExample\tskipped_invalid_url\n",
        );
        let dedup = ExploreDedup::load_documents(Some(history), None, None, None, "2026-12-12");
        assert!(dedup.has_seen_key(&seen_job_key("https://example.test/added")));
        assert!(!dedup.has_seen_key(&seen_job_key("https://example.test/observed")));
        assert!(!dedup.has_seen_key(&seen_job_key("https://example.test/expired-cooldown")));
        assert!(dedup.has_seen_key(&seen_job_key("https://example.test/active-cooldown")));
        assert!(dedup.has_seen_key(&seen_job_key("https://example.test/unknown-status")));
    }

    #[test]
    fn ac_331_workday_history_uses_provider_requisition_keys_only_for_promotable_rows() {
        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\n",
            "https://acme.myworkdayjobs.com/en-US/site/job/Remote/Engineer_R123456\t2026-12-12\tworkday-full\tEngineer\tAcme\tadded\n",
            "https://other.myworkdayjobs.com/en-US/site/job/Remote/Engineer_R123457\t2026-12-12\tworkday-full\tEngineer\tOther\tskipped_title\n",
            "https://old.myworkdayjobs.com/en-US/site/job/Remote/Engineer_R123458\t2026-12-12\tgreenhouse-full\tEngineer\tOld\tadded\n",
        );
        let dedup = ExploreDedup::load_documents(Some(history), None, None, None, "2026-12-12");
        let repost = "https://acme.myworkdayjobs.com/en-US/another/job/Chicago/Engineer_R123456-1";
        let hidden = "https://other.myworkdayjobs.com/en-US/another/job/Chicago/Engineer_R123457-1";
        let not_promoted =
            "https://old.myworkdayjobs.com/en-US/another/job/Chicago/Engineer_R123458-1";
        assert!(dedup.has_seen_key(&ExploreDedup::dedup_key("workday", repost)));
        assert!(!dedup.has_seen_key(&ExploreDedup::dedup_key("workday", hidden)));
        assert!(!dedup.has_seen_key(&ExploreDedup::dedup_key("workday", not_promoted)));
        assert_ne!(
            ExploreDedup::dedup_key("workday", repost),
            ExploreDedup::dedup_key(
                "workday",
                "https://other.myworkdayjobs.com/en-US/another/job/Chicago/Engineer_R123456-1"
            )
        );
    }

    #[test]
    fn ac_331_company_and_domain_blacklist_matching_matches_legacy() {
        let blacklist = concat!(
            "| Company | Since | Scope | Reason |\n",
            "| --- | --- | --- | --- |\n",
            "| Ａｃｍｅ, Inc. | 2026-01-01 | company | first row |\n",
            "| ACME INC | 2026-02-01 | company | ignored duplicate |\n",
            "| example.test. | 2026-01-01 | domain | host suffix |\n",
        );
        let dedup = ExploreDedup::load_documents(None, None, None, Some(blacklist), "2026-12-12");
        assert!(dedup.is_blacklisted("  ACME Inc ", "https://other.test/job"));
        assert!(dedup.is_blacklisted("Other", "https://careers.example.test/job"));
        assert!(dedup.is_blacklisted("Other", "https://example.test./job"));
        assert!(!dedup.is_blacklisted("Other", "https://notexample.test/job"));
    }

    #[test]
    fn ac_379_scan_history_recheck_policy_matches_legacy() {
        let config: serde_yaml_ng::Value =
            serde_yaml_ng::from_str("scan_history:\n  recheck_after_days: '5 days'\n").unwrap();
        assert_eq!(
            ExploreDedup::parse_recheck_after_days(config.as_mapping().unwrap()),
            Some(5)
        );
        for (yaml, expected) in [
            ("2.5", Some(2)),
            ("2e5", Some(200_000)),
            ("'  +12days'", Some(12)),
            ("'-1days'", None),
            ("true", None),
            ("'days12'", None),
        ] {
            let raw = format!("scan_history:\n  recheck_after_days: {yaml}\n");
            let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(&raw).unwrap();
            assert_eq!(
                ExploreDedup::parse_recheck_after_days(config.as_mapping().unwrap()),
                expected,
                "{yaml}"
            );
        }

        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\n",
            "https://example.test/recent\t2026-12-10\tremotive\tEngineer\tExample\tadded\n",
            "https://example.test/stale\t2026-12-08\tremotive\tEngineer\tExample\tadded\n",
            "https://example.test/expired\t2026-12-08\tremotive\tEngineer\tExample\tskipped_expired\n",
            "https://example.test/duplicate\t2026-12-08\tremotive\tEngineer\tExample\tskipped_dup\n",
            "https://example.test/duplicate-with-original\t2026-12-08\tremotive\tEngineer\tExample\tskipped_dup\n",
            "https://example.test/duplicate-with-original\t2026-12-10\tremotive\tEngineer\tExample\tadded\n",
            "https://example.test/permanent\t2020-01-01\tremotive\tEngineer\tExample\tskipped_invalid_url\n",
            "https://example.test/observed\t2020-01-01\tremotive\tEngineer\tExample\tskipped_title\n",
            "https://example.test/observed-only\t2020-01-01\tremotive\tEngineer\tExample\tskipped_title\n",
            "https://example.test/active-cooldown\t2026-12-13\tremotive\tEngineer\tExample\tcooldown:scan:2026-12-14\n",
            "https://example.test/expired-cooldown\t2026-12-13\tremotive\tEngineer\tExample\tcooldown:scan:2026-12-12\n",
            "https://example.test/invalid-date\tnot-a-date\tremotive\tEngineer\tExample\tadded\n",
            "https://example.test/unknown\t2020-01-01\tremotive\tEngineer\tExample\tskipped_unknown\n",
            "https://example.test/pending\t2026-12-08\tremotive\tEngineer\tExample\tadded\n",
            "https://example.test/processed\t2026-12-08\tremotive\tEngineer\tExample\tadded\n",
        );
        let pipeline = concat!(
            "# Pipeline\n",
            "## Pending\n",
            "- [ ] https://example.test/pending | Example | Engineer\n",
            "## Processed\n",
            "- [x] https://example.test/processed | Example | Engineer\n",
            "- [x] https://example.test/observed | Example | Engineer\n",
            "- [x] https://example.test/processed-only | Example | Engineer\n",
            "# Other\n",
            "- [x] https://example.test/checked-outside | Example | Engineer\n",
        );
        let applications = "| 1 | Example | Engineer | https://example.test/tracker | Applied |\n";
        let dedup = ExploreDedup::load_documents_with_recheck_after_days(
            Some(history),
            Some(pipeline),
            Some(applications),
            None,
            "2026-12-13",
            ExploreDedup::parse_recheck_after_days(config.as_mapping().unwrap()),
        );
        let seen = |url: &str| dedup.has_seen_key(&seen_job_key(url));

        assert!(seen("https://example.test/recent"));
        assert!(!seen("https://example.test/stale"));
        assert!(!seen("https://example.test/expired"));
        assert!(!seen("https://example.test/duplicate"));
        assert!(seen("https://example.test/duplicate-with-original"));
        assert!(seen("https://example.test/permanent"));
        assert!(!seen("https://example.test/observed-only"));
        assert!(seen("https://example.test/active-cooldown"));
        assert!(!seen("https://example.test/expired-cooldown"));
        assert!(seen("https://example.test/invalid-date"));
        assert!(seen("https://example.test/unknown"));
        assert!(seen("https://example.test/pending"));
        assert!(!seen("https://example.test/processed"));
        assert!(seen("https://example.test/observed"));
        assert!(seen("https://example.test/processed-only"));
        assert!(seen("https://example.test/checked-outside"));
        assert!(seen("https://example.test/tracker"));
    }

    #[test]
    fn ac_380_language_aware_history_is_opt_in_and_conservative() {
        let enabled: serde_yaml_ng::Value =
            serde_yaml_ng::from_str("scan_history:\n  dedup_include_language: true\n").unwrap();
        assert!(ExploreDedup::parse_dedup_include_language(
            enabled.as_mapping().unwrap()
        ));
        for yaml in [
            "scan_history:\n  dedup_include_language: 'true'\n",
            "scan_history:\n  dedup_include_language: 1\n",
            "scan_history: {}\n",
            "{}\n",
        ] {
            let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
            assert!(!ExploreDedup::parse_dedup_include_language(
                config.as_mapping().unwrap()
            ));
        }
        static NEXT_ROOT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-language-policy-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("portals.yml");
        assert_eq!(
            ExploreDedup::parse_scan_history_settings_file(&path).unwrap(),
            ScanHistorySettings::default()
        );
        fs::write(&path, "scan_history:\n  dedup_include_language: true\n").unwrap();
        assert!(
            ExploreDedup::parse_scan_history_settings_file(&path)
                .unwrap()
                .dedup_include_language
        );
        fs::write(&path, "scan_history:\n  dedup_include_language: 'true'\n").unwrap();
        assert!(
            !ExploreDedup::parse_scan_history_settings_file(&path)
                .unwrap()
                .dedup_include_language
        );
        fs::write(&path, "[]\n").unwrap();
        assert!(ExploreDedup::parse_scan_history_settings_file(&path).is_err());
        fs::remove_dir_all(root).unwrap();

        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
            "https://acme.jobs.personio.de/job/1\t2026-12-12\tpersonio\tGerman role\tAcme\tadded\t\t\t\t\t\t\t\tde-DE\n",
            "https://acme.jobs.personio.de/job/2?Language=de\t2026-12-12\tpersonio\tGerman query\tAcme\tadded\n",
            "https://acme.jobs.personio.de/job/3\t2026-12-12\tpersonio\tGerman fallback\tAcme\tadded\n",
        );
        let pipeline = "- [ ] https://acme.jobs.personio.de/job/4?lang=de | Acme | Pipeline DE\n";
        let applications =
            "| 1 | Acme | Role | https://acme.jobs.personio.de/job/5?locale=de | Applied |\n";
        let dedup = ExploreDedup::load_documents_with_settings(
            Some(history),
            Some(pipeline),
            Some(applications),
            None,
            "2026-12-13",
            None,
            true,
        );
        let siblings = [
            PostingLanguageVariant {
                language: Some("de".to_owned()),
                title: "German role".to_owned(),
            },
            PostingLanguageVariant {
                language: Some("en".to_owned()),
                title: "English role".to_owned(),
            },
        ];
        assert!(dedup.has_seen_posting_with_language(
            "personio",
            "https://acme.jobs.personio.de/job/1",
            Some("de-DE"),
            "German role",
            &siblings,
        ));
        assert!(!dedup.has_seen_posting_with_language(
            "personio",
            "https://acme.jobs.personio.de/job/1",
            Some("en-GB"),
            "English role",
            &siblings,
        ));
        assert!(dedup.has_seen_posting_with_language(
            "personio",
            "https://acme.jobs.personio.de/job/1",
            None,
            "English role",
            &siblings,
        ));

        let query_siblings = [
            PostingLanguageVariant {
                language: Some("de".to_owned()),
                title: "German query".to_owned(),
            },
            PostingLanguageVariant {
                language: Some("en".to_owned()),
                title: "English query".to_owned(),
            },
        ];
        assert!(!dedup.has_seen_posting_with_language(
            "personio",
            "https://acme.jobs.personio.de/job/2",
            Some("en"),
            "English query",
            &query_siblings,
        ));

        assert!(!dedup.has_seen_posting_with_language(
            "personio",
            "https://acme.jobs.personio.de/job/3",
            Some("en"),
            "English fallback",
            &siblings,
        ));
        assert!(dedup.has_seen_posting_with_language(
            "personio",
            "https://acme.jobs.personio.de/job/3",
            Some("de"),
            "German role",
            &siblings,
        ));
        assert!(dedup.has_seen_posting_with_language(
            "personio",
            "https://acme.jobs.personio.de/job/3",
            Some("en"),
            "English fallback",
            &[],
        ));

        let url_siblings = [
            PostingLanguageVariant {
                language: Some("de".to_owned()),
                title: "Pipeline DE".to_owned(),
            },
            PostingLanguageVariant {
                language: Some("en".to_owned()),
                title: "Pipeline EN".to_owned(),
            },
        ];
        for (url, title) in [
            ("https://acme.jobs.personio.de/job/4", "Pipeline EN"),
            ("https://acme.jobs.personio.de/job/5", "Tracker EN"),
        ] {
            assert!(!dedup.has_seen_posting_with_language(
                "personio",
                url,
                Some("en"),
                title,
                &url_siblings,
            ));
        }

        let default_off =
            ExploreDedup::load_documents(Some(history), None, None, None, "2026-12-13");
        assert!(default_off.has_seen_posting_with_language(
            "personio",
            "https://acme.jobs.personio.de/job/1",
            Some("en"),
            "English role",
            &siblings,
        ));
    }

    #[test]
    fn ac_380_language_forms_match_legacy_primary_subtags_and_fallbacks() {
        assert_eq!(language_form("en-GB"), Some("en".to_owned()));
        assert_eq!(language_form("EN_us"), Some("en".to_owned()));
        assert_eq!(language_form("deu"), Some("de".to_owned()));
        assert_eq!(language_form("iw"), Some("he".to_owned()));
        assert_eq!(language_form("German"), Some("german".to_owned()));
        assert_eq!(
            language_form("English (US)"),
            Some("english (us)".to_owned())
        );
        assert_eq!(language_form("  "), None);
    }

    #[test]
    fn ac_381_explore_uses_portals_recheck_policy_with_history_and_pipeline_pins() {
        static NEXT_ROOT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-explore-recheck-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let portals = data_root.join("portals.yml");
        fs::write(
            &portals,
            "scan_history:\n  recheck_after_days: '5 days'\n  dedup_include_language: true\n",
        )
        .unwrap();
        let settings = ExploreDedup::parse_scan_history_settings_file(&portals).unwrap();
        assert_eq!(settings.recheck_after_days, Some(5));
        assert!(settings.dedup_include_language);

        let today = Local::now().date_naive();
        let recent = (today - chrono::Days::new(2)).to_string();
        let aged = (today - chrono::Days::new(6)).to_string();
        let history = format!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\nhttps://jobs.test/recent\t{recent}\tremotive\tEngineer\tAcme\tadded\nhttps://jobs.test/aged\t{aged}\tremotive\tEngineer\tAcme\tadded\nhttps://jobs.test/pending\t{aged}\tremotive\tEngineer\tAcme\tadded\nhttps://jobs.test/processed\t{aged}\tremotive\tEngineer\tAcme\tadded\nhttps://jobs.test/tracker\t{aged}\tremotive\tEngineer\tAcme\tadded\n"
        );
        let pipeline = concat!(
            "## Pending\n",
            "- [ ] https://jobs.test/pending | Acme | Engineer\n",
            "## Processed\n",
            "- [x] https://jobs.test/processed | Acme | Engineer\n",
        );
        let applications = "| 1 | Acme | Engineer | https://jobs.test/tracker | Applied |\n";
        let history_path = data_dir.join("scan-history.tsv");
        let pipeline_path = data_dir.join("pipeline.md");
        let applications_path = data_dir.join("applications.md");
        fs::write(&history_path, &history).unwrap();
        fs::write(&pipeline_path, pipeline).unwrap();
        fs::write(&applications_path, applications).unwrap();
        let read_only_inputs = [
            history_path.clone(),
            pipeline_path.clone(),
            applications_path.clone(),
        ]
        .into_iter()
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect::<Vec<_>>();
        let dedup =
            ExploreDedup::load_with_portals_settings(&data_root, &code_root, &portals).unwrap();
        assert!(dedup.has_seen_key(&seen_job_key("https://jobs.test/recent")));
        assert!(!dedup.has_seen_key(&seen_job_key("https://jobs.test/aged")));
        assert!(dedup.has_seen_key(&seen_job_key("https://jobs.test/pending")));
        assert!(!dedup.has_seen_key(&seen_job_key("https://jobs.test/processed")));
        assert!(dedup.has_seen_key(&seen_job_key("https://jobs.test/tracker")));
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_382_role_identity_matches_legacy_and_preserves_distinct_requisitions() {
        assert_eq!(
            company_role_identity_key("Acme, Inc.", "Senior Platform Engineer (Remote)"),
            company_role_identity_key("Acme", "Senior Platform Engineer [Remote]"),
        );
        assert_ne!(
            company_role_identity_key("C++ Consulting", "Engineer"),
            company_role_identity_key("C Consulting", "Engineer"),
        );
        assert_ne!(
            company_role_identity_key("Acme", "Engineer | Payments"),
            company_role_identity_key("Acme", "Engineer | Remote"),
        );
        assert_ne!(
            company_role_identity_key("Acme", "エンジニア（東京）"),
            company_role_identity_key("Acme", "エンジニア（大阪）"),
        );
        assert_eq!(company_role_identity_key("", "Engineer"), None);
        assert_eq!(company_role_identity_key("Acme", "!!!"), None);

        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
            "https://jobs.test/history\t2026-12-13\tgreenhouse\tSenior Platform Engineer (Remote)\tAcme, Inc.\tadded\t\t\t\t\t\t\tREQ-1\tde\n",
        );
        let dedup = ExploreDedup::load_documents_with_settings(
            Some(history),
            None,
            None,
            None,
            "2026-12-13",
            None,
            true,
        );
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Senior Platform Engineer [Remote]",
            "",
            Some("REQ-1"),
            Some("de-DE"),
            "https://jobs.test/new?lang=de",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Senior Platform Engineer [Remote]",
            "",
            Some("REQ-1"),
            Some("en"),
            "https://jobs.test/new?lang=en",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Senior Platform Engineer [Remote]",
            "",
            Some("REQ-2"),
            None,
            "https://jobs.test/new-two",
        ));
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Senior Platform Engineer [Remote]",
            "",
            None,
            None,
            "https://jobs.test/new-unknown",
        ));

        let aged = history.replace("2026-12-13\tgreenhouse", "2026-12-01\tgreenhouse");
        let aged_dedup = ExploreDedup::load_documents_with_recheck_after_days(
            Some(&aged),
            None,
            None,
            None,
            "2026-12-13",
            Some(5),
        );
        assert!(!aged_dedup.has_seen_company_role(
            "Acme",
            "Senior Platform Engineer [Remote]",
            "",
            Some("REQ-1"),
            Some("de"),
            "https://jobs.test/new?lang=de",
        ));
    }

    #[test]
    fn ac_383_location_identity_setting_and_location_set_match_legacy() {
        let include_location = |source: &str| {
            let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(source).unwrap();
            ExploreDedup::parse_dedup_include_location(config.as_mapping().unwrap())
        };
        assert!(!include_location("scan_history: {}\n"));
        assert!(include_location(
            "scan_history:\n  dedup_include_location: true\n"
        ));
        assert!(!include_location(
            "scan_history:\n  dedup_include_location: false\nlocation_filter:\n  workplace_policy: {}\n"
        ));
        assert!(include_location(
            "location_filter:\n  workplace_policy: {}\n"
        ));
        assert!(!include_location(
            "location_filter:\n  workplace_policy: []\n"
        ));
        assert!(include_location(
            "scan_history:\n  dedup_include_location: 'true'\nlocation_filter:\n  workplace_policy: {}\n"
        ));

        assert_eq!(
            normalize_location_for_dedup(
                "London, UK · Dublin, IE / London, UK; Remote or Berlin, DE"
            ),
            normalize_location_for_dedup("Berlin, DE | Remote | Dublin, IE | London, UK"),
        );
        assert_ne!(
            normalize_location_for_dedup("Austin, TX"),
            normalize_location_for_dedup("Austin, CA"),
        );

        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
            "https://jobs.test/history\t2026-12-14\tgreenhouse\tEngineer\tAcme\tadded\tLondon, UK · Dublin, IE\t\t\t\t\t\tREQ-1\tde\n",
        );
        let located = ExploreDedup::load_documents_with_location_settings(
            Some(history),
            None,
            None,
            None,
            "2026-12-14",
            ScanHistorySettings {
                dedup_include_language: true,
                dedup_include_location: true,
                ..ScanHistorySettings::default()
            },
        );
        assert!(located.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE / London, UK / Dublin, IE",
            Some("REQ-1"),
            Some("de-DE"),
            "https://jobs.test/same-set?lang=de",
        ));
        assert!(!located.has_seen_company_role(
            "Acme",
            "Engineer",
            "Paris, FR",
            Some("REQ-1"),
            Some("de"),
            "https://jobs.test/other-city?lang=de",
        ));
        assert!(!located.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE | London, UK",
            Some("REQ-2"),
            Some("de"),
            "https://jobs.test/other-req?lang=de",
        ));
        assert!(!located.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE | London, UK",
            Some("REQ-1"),
            Some("en"),
            "https://jobs.test/other-language?lang=en",
        ));
        assert!(located.has_seen_company_role(
            "Acme",
            "Engineer",
            "",
            Some("REQ-1"),
            Some("de"),
            "https://jobs.test/no-city?lang=de",
        ));

        let legacy_identity = ExploreDedup::load_documents_with_location_settings(
            Some(history),
            None,
            None,
            None,
            "2026-12-14",
            ScanHistorySettings::default(),
        );
        assert!(legacy_identity.has_seen_company_role(
            "Acme",
            "Engineer",
            "Paris, FR",
            Some("REQ-1"),
            None,
            "https://jobs.test/location-disabled",
        ));

        let wildcard_history = history.replace("London, UK · Dublin, IE", "");
        let wildcard = ExploreDedup::load_documents_with_location_settings(
            Some(&wildcard_history),
            None,
            None,
            None,
            "2026-12-14",
            ScanHistorySettings {
                dedup_include_location: true,
                ..ScanHistorySettings::default()
            },
        );
        assert!(wildcard.has_seen_company_role(
            "Acme",
            "Engineer",
            "Paris, FR",
            Some("REQ-1"),
            None,
            "https://jobs.test/wildcard",
        ));
    }

    #[test]
    fn ac_384_company_alias_canonicalizer_matches_legacy() {
        let aliases: serde_yaml_ng::Value =
            serde_yaml_ng::from_str("Acme: [Acme Holdings]\nFin: []\n").unwrap();
        let canonicalizer = CompanyCanonicalizer::from_yaml(Some(&aliases));
        assert_eq!(canonicalizer.canonicalize("Acme"), "acme");
        assert_eq!(canonicalizer.canonicalize("Acme Holdings"), "acme");
        assert_eq!(canonicalizer.canonicalize("Acme Holdings Inc."), "acme");
        assert_eq!(
            canonicalizer.canonicalize("Unknown Company, Inc."),
            "unknown company, inc."
        );
        assert_eq!(
            company_role_identity_key_with_canonicalizer(
                "Acme Holdings Inc.",
                "Engineer",
                &canonicalizer,
            ),
            company_role_identity_key("Acme", "Engineer"),
        );

        let explicit_aliases: serde_yaml_ng::Value =
            serde_yaml_ng::from_str("Alpha: [Acme Inc]\nBeta: [Acme]\n").unwrap();
        let explicit = CompanyCanonicalizer::from_yaml(Some(&explicit_aliases));
        assert_eq!(explicit.canonicalize("Acme"), "beta");
        assert_eq!(explicit.canonicalize("Acme Inc."), "alpha");

        let ambiguous_aliases: serde_yaml_ng::Value =
            serde_yaml_ng::from_str("Alpha: [Acme Inc.]\nBeta: [Acme Inc]\n").unwrap();
        let ambiguous = CompanyCanonicalizer::from_yaml(Some(&ambiguous_aliases));
        assert_eq!(ambiguous.canonicalize("Acme Inc."), "acme inc");
        assert_eq!(ambiguous.canonicalize("Acme Inc"), "acme inc");
        assert_ne!(ambiguous.canonicalize("Acme Inc"), "alpha");
        assert_ne!(ambiguous.canonicalize("Acme Inc"), "beta");

        let named_collision: serde_yaml_ng::Value =
            serde_yaml_ng::from_str("Acme Inc.: []\nAlpha: [Acme Inc]\nBeta: [Acme Inc]\n")
                .unwrap();
        let named = CompanyCanonicalizer::from_yaml(Some(&named_collision));
        assert_eq!(named.canonicalize("Acme Inc."), "acme inc.");
        assert_eq!(named.canonicalize("Acme Inc"), "acme inc");
    }

    #[test]
    fn ac_385_tracker_company_role_rows_seed_location_and_attributes() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-tracker-role-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let portals = data_root.join("portals.yml");
        fs::write(
            &portals,
            "scan_history:\n  dedup_include_location: true\n  dedup_include_language: true\n",
        )
        .unwrap();
        fs::write(
            data_dir.join("scan-history.tsv"),
            concat!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
                "https://jobs.test/applied\t2026-12-14\tgreenhouse\tOld title\tOld Co\tskipped_title\t\t\t\t\t\t\tREQ-1\tde\n",
            ),
        )
        .unwrap();
        fs::write(
            data_dir.join("applications.md"),
            concat!(
                "| # | Date | Company | Role | Location | Score | Status | PDF | Report | Notes | URL |\n",
                "|---|---|---|---|---|---|---|---|---|---|---|\n",
                "| 1 | 2026-12-14 | Acme | Engineer | Dublin, IE | 4/5 | Applied | - | - | - | https://jobs.test/applied |\n",
                "| 2 | 2026-12-14 | Acme | Analyst | Remote | 4/5 | Applied | - | - | JR25919 | - |\n",
            ),
        )
        .unwrap();
        let read_only_inputs = [
            portals.clone(),
            data_dir.join("scan-history.tsv"),
            data_dir.join("applications.md"),
        ]
        .into_iter()
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect::<Vec<_>>();
        let dedup =
            ExploreDedup::load_with_portals_settings(&data_root, &code_root, &portals).unwrap();

        assert!(dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE",
            Some("REQ-1"),
            Some("de"),
            "https://jobs.test/new-engineer?lang=de",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "London, UK",
            Some("REQ-1"),
            Some("de"),
            "https://jobs.test/other-city?lang=de",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE",
            Some("REQ-2"),
            Some("de"),
            "https://jobs.test/other-req?lang=de",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE",
            Some("REQ-1"),
            Some("en"),
            "https://jobs.test/other-language?lang=en",
        ));
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Analyst",
            "Remote",
            Some("JR25919"),
            None,
            "https://jobs.test/analyst",
        ));
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_386_pipeline_role_rows_seed_location_and_skip_nonactive_roles() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-pipeline-role-dedup-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let portals = data_root.join("portals.yml");
        fs::write(
            &portals,
            "company_aliases:\n  Acme: [Acme Holdings]\nscan_history:\n  dedup_include_location: true\n",
        )
        .unwrap();
        let pipeline = concat!(
            "## Pending\n",
            "- [ ] https://jobs.test/engineer | Acme Holdings | Engineer | Dublin, IE | $100k\n",
            "- [ ] https://jobs.test/designer | Acme | Designer | note: source detail | $100k\n",
            "- [ ] https://jobs.test/header | Company | Engineer | Dublin, IE\n",
            "- [ ] ~~https://jobs.test/expired | Acme | Architect | Dublin, IE~~\n",
            "- [ ] #-- | https://jobs.test/discard | Acme | Analyst\n",
            "## Processed\n",
            "- [x] #143 | https://jobs.test/processed | Acme | Recruiter | 4.5/5 | PDF ✅\n",
        );
        let pipeline_path = data_dir.join("pipeline.md");
        fs::write(&pipeline_path, pipeline).unwrap();
        let original_pipeline = fs::read(&pipeline_path).unwrap();

        let dedup =
            ExploreDedup::load_with_portals_settings(&data_root, &code_root, &portals).unwrap();
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE",
            Some("REQ-1"),
            None,
            "https://jobs.test/new-engineer",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "London, UK",
            None,
            None,
            "https://jobs.test/other-city",
        ));
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Designer",
            "Berlin, DE",
            None,
            None,
            "https://jobs.test/new-designer",
        ));
        assert!(!dedup.has_seen_company_role(
            "Company",
            "Engineer",
            "Dublin, IE",
            None,
            None,
            "https://jobs.test/new-header",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Architect",
            "Dublin, IE",
            None,
            None,
            "https://jobs.test/new-architect",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Analyst",
            "Dublin, IE",
            None,
            None,
            "https://jobs.test/new-analyst",
        ));
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Recruiter",
            "Sydney, AU",
            None,
            None,
            "https://jobs.test/new-recruiter",
        ));
        assert_eq!(fs::read(&pipeline_path).unwrap(), original_pipeline);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ac_389_history_listing_keys_pin_only_active_strong_rows_and_pipeline_keeps_recheck_identity()
    {
        let key = |digit: char| format!("listing_v1_{}", digit.to_string().repeat(64));
        let row = |url: &str, date: &str, status: &str, listing_key: &str| {
            format!(
                "{url}\t{date}\tgreenhouse\tEngineer\tAcme\t{status}\t\t\t\t\t\t\t\t\t{listing_key}"
            )
        };
        let history = [
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\tlisting_key",
            &row("https://jobs.test/active", "2026-12-13", "added", &key('a')),
            &row("https://jobs.test/cooldown", "2026-12-13", "cooldown:global", &key('b')),
            &row("https://jobs.test/stale", "2026-10-01", "added", &key('c')),
            &row("https://jobs.test/processed", "2026-10-01", "added", &key('d')),
            &row("https://jobs.test/observational", "2026-12-13", "skipped_title", &key('e')),
            &row("https://jobs.test/expired", "2026-12-13", "skipped_expired", &key('f')),
            &row("https://jobs.test/malformed", "2026-12-13", "added", "listing_v1_bad"),
        ]
        .join("\n");
        let pipeline = "## Pending\n- [ ] https://jobs.test/stale\n## Processed\n- [ ] https://jobs.test/processed\n";
        let dedup = ExploreDedup::load_documents_with_recheck_after_days(
            Some(&history),
            Some(pipeline),
            None,
            None,
            "2026-12-14",
            Some(14),
        );

        assert!(dedup.has_seen_listing_key(&key('a')));
        assert!(dedup.has_seen_listing_key(&key('b')));
        assert!(dedup.has_seen_listing_key(&key('c')));
        assert!(!dedup.has_seen_listing_key(&key('d')));
        assert!(!dedup.has_seen_listing_key(&key('e')));
        assert!(!dedup.has_seen_listing_key(&key('f')));
        assert!(!dedup.has_seen_listing_key("listing_v1_bad"));
    }

    #[test]
    fn ac_390_scan_history_collects_fingerprint_rows_across_statuses() {
        let history = concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
            "https://jobs.test/visible\t2026-12-13\tgreenhouse\tEngineer\tAcme\tadded\t\t507bad4abb9c4eaa\n",
            "https://jobs.test/observed\t2026-12-13\tgreenhouse\tOther\tBeta\tskipped_title\t\t507bad4abb9c4eaa\n",
        );
        let dedup = ExploreDedup::load_documents(Some(history), None, None, None, "2026-12-14");
        assert_eq!(dedup.fingerprint_history().len(), 2);
        assert_eq!(dedup.fingerprint_history()[1].title, "Other");
    }

    #[test]
    fn ac_386_pipeline_rows_inherit_history_requisition_and_language() {
        static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "career-ops-pipeline-attributes-{}-{id}",
            std::process::id()
        ));
        let data_root = root.join("data-root");
        let code_root = root.join("code-root");
        let data_dir = data_root.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(data_root.join("jds")).unwrap();
        fs::create_dir_all(&code_root).unwrap();
        let portals = data_root.join("portals.yml");
        fs::write(
            &portals,
            "scan_history:\n  dedup_include_location: true\n  dedup_include_language: true\n",
        )
        .unwrap();
        let history_path = data_dir.join("scan-history.tsv");
        fs::write(
            &history_path,
            concat!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\n",
                "https://jobs.test/cached?lang=de\t2026-12-14\tgreenhouse\tOld title\tOld Co\tskipped_title\t\t\t\t\t\t\tREQ-CACHE\tde\n",
            ),
        )
        .unwrap();
        let cached_path = data_root.join("jds/cached.md");
        fs::write(
            &cached_path,
            "---\nurl: https://jobs.test/cached?lang=de\n---\nCached job description.\n",
        )
        .unwrap();
        let pipeline_path = data_dir.join("pipeline.md");
        fs::write(
            &pipeline_path,
            concat!(
                "## Pending\n",
                "- [ ] local:jds/cached.md | Acme | Engineer | Dublin, IE\n",
                "- [ ] https://acme.myworkdayjobs.com/en-US/acme/job/Architect_JR25919 | Acme | Architect\n",
                "- [ ] https://www.google.com/about/careers/applications/jobs/results/123456789-software-engineer | Acme | Product Manager\n",
            ),
        )
        .unwrap();
        let read_only_inputs = [
            portals.clone(),
            history_path.clone(),
            cached_path.clone(),
            pipeline_path.clone(),
        ]
        .into_iter()
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect::<Vec<_>>();

        let dedup =
            ExploreDedup::load_with_portals_settings(&data_root, &code_root, &portals).unwrap();
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE",
            Some("REQ-CACHE"),
            Some("de"),
            "https://jobs.test/changed-engineer?lang=de",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE",
            Some("REQ-OTHER"),
            Some("de"),
            "https://jobs.test/other-engineer?lang=de",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Engineer",
            "Dublin, IE",
            Some("REQ-CACHE"),
            Some("en"),
            "https://jobs.test/english-engineer?lang=en",
        ));
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Architect",
            "",
            Some("JR25919"),
            None,
            "https://jobs.test/workday-same",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Architect",
            "",
            Some("JR25920"),
            None,
            "https://jobs.test/workday-other",
        ));
        assert!(dedup.has_seen_company_role(
            "Acme",
            "Product Manager",
            "",
            Some("123456789"),
            None,
            "https://jobs.test/google-same",
        ));
        assert!(!dedup.has_seen_company_role(
            "Acme",
            "Product Manager",
            "",
            Some("987654321"),
            None,
            "https://jobs.test/google-other",
        ));
        for (path, original) in read_only_inputs {
            assert_eq!(fs::read(path).unwrap(), original);
        }
        fs::remove_dir_all(root).unwrap();
    }
}
