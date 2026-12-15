use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::{cv_checks, followups_log};

static COMPANY_HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?)\s+(?:—|–|-{1,3})\s+(.+)$").unwrap());
static DESCRIPTOR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"·\s*(.+)$").unwrap());

#[derive(Clone, Debug)]
struct CvEntry {
    company: String,
    location: String,
    text: String,
}

#[derive(Clone, Debug)]
struct PayloadEntry {
    company: String,
    location: String,
    dates: Option<String>,
}

pub(crate) fn experience_shape(markdown: &str) -> (bool, usize) {
    let lines = markdown
        .replace("\r\n", "\n")
        .lines()
        .map(cv_checks::normalize_pandoc_line)
        .collect::<Vec<_>>();
    let mut in_experience = false;
    let mut found_experience = false;
    let mut entries = 0;
    for line in &lines {
        if let Some(heading) = cv_checks::heading_text(line, 2) {
            in_experience = cv_checks::is_experience_heading(&heading);
            found_experience |= in_experience;
            continue;
        }
        if in_experience
            && let Some(heading) = cv_checks::heading_text(line, 3)
            && COMPANY_HEADING_RE.is_match(&heading)
        {
            entries += 1;
        }
    }
    (found_experience, entries)
}

trait HasCompany {
    fn company(&self) -> &str;
}

impl HasCompany for CvEntry {
    fn company(&self) -> &str {
        &self.company
    }
}

impl HasCompany for PayloadEntry {
    fn company(&self) -> &str {
        &self.company
    }
}

pub(crate) fn structure_warnings_from_cv(cv_markdown: &str, payload: &Value) -> Vec<String> {
    let cv_entries = parse_cv_entries(cv_markdown);
    if cv_entries.is_empty() {
        return vec![
            "Structure check did not run. cv.md experience could not be compared.".to_owned(),
        ];
    }
    let Some(payload_entries) = parse_payload_entries(payload) else {
        return vec![
            "Structure check did not run. cv.md experience could not be compared.".to_owned(),
        ];
    };
    let compared = payload_entries
        .iter()
        .any(|entry| find_company_index(&cv_entries, &entry.company, &payload_entries).is_some())
        || cv_entries.iter().any(|entry| {
            find_company_index(&payload_entries, &entry.company, &cv_entries).is_some()
        });
    if !compared {
        return vec!["Structure check did not run. No experience entry matched cv.md.".to_owned()];
    }

    let pairing = pair_experience(&payload_entries, &cv_entries);
    let mut warnings = check_experience_order(&payload_entries, &cv_entries, &pairing);
    warnings.extend(check_location_descriptors(
        &payload_entries,
        &cv_entries,
        &pairing,
    ));
    warnings
}

fn parse_cv_entries(cv_markdown: &str) -> Vec<CvEntry> {
    let lines = cv_markdown
        .replace("\r\n", "\n")
        .lines()
        .map(cv_checks::normalize_pandoc_line)
        .collect::<Vec<_>>();
    let mut in_experience = false;
    let mut current = None;
    let mut entries: Vec<CvEntry> = Vec::new();

    for line in &lines {
        if let Some(heading) = cv_checks::heading_text(line, 2) {
            in_experience = cv_checks::is_experience_heading(&heading);
            current = None;
            continue;
        }
        if !in_experience {
            continue;
        }
        if let Some(heading) = cv_checks::heading_text(line, 3) {
            current = COMPANY_HEADING_RE.captures(&heading).map(|captures| {
                let company = captures.get(1).unwrap().as_str().trim().to_owned();
                let location = captures.get(2).unwrap().as_str().trim().to_owned();
                entries.push(CvEntry {
                    company,
                    location,
                    text: String::new(),
                });
                entries.len() - 1
            });
            continue;
        }
        if let Some(index) = current {
            entries[index].text.push_str(line);
            entries[index].text.push('\n');
        }
    }
    entries
}

fn parse_payload_entries(payload: &Value) -> Option<Vec<PayloadEntry>> {
    let object = payload.as_object()?;
    let Some(experience) = object.get("experience") else {
        return Some(Vec::new());
    };
    let experience = experience.as_array()?;
    experience
        .iter()
        .map(|entry| {
            let entry = entry.as_object()?;
            let company_value = entry.get("company");
            let location_value = entry.get("location");
            let dates =
                js_or_string(entry.get("dates")).or_else(|| js_or_string(entry.get("period")));
            Some(PayloadEntry {
                company: js_or_empty_string(company_value),
                location: js_or_empty_string(location_value),
                dates,
            })
        })
        .collect()
}

fn js_or_empty_string(value: Option<&Value>) -> String {
    if js_truthy(value) {
        followups_log::js_string(value)
    } else {
        String::new()
    }
}

fn js_or_string(value: Option<&Value>) -> Option<String> {
    js_truthy(value).then(|| followups_log::js_string(value))
}

fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn pair_experience(payload: &[PayloadEntry], cv: &[CvEntry]) -> Vec<Option<usize>> {
    let mut taken = Vec::new();
    let mut pairing = vec![None; payload.len()];
    let mut undated = Vec::new();

    for (payload_index, entry) in payload.iter().enumerate() {
        let headings = company_headings(cv, &entry.company, payload);
        if headings.len() < 2 {
            pairing[payload_index] = find_company_index(cv, &entry.company, payload);
        } else {
            let key = entry.dates.as_deref().map(dates_key).unwrap_or_default();
            let dated = if key.is_empty() {
                Vec::new()
            } else {
                headings
                    .iter()
                    .copied()
                    .filter(|index| dates_key(&cv[*index].text).contains(&key))
                    .collect::<Vec<_>>()
            };
            if dated.len() != 1 {
                undated.push((payload_index, headings));
                continue;
            }
            pairing[payload_index] = dated.first().copied();
        }
        if let Some(index) = pairing[payload_index] {
            taken.push(index);
        }
    }

    for (payload_index, headings) in undated {
        let index = headings
            .iter()
            .copied()
            .find(|heading| !taken.contains(heading))
            .or_else(|| headings.last().copied());
        pairing[payload_index] = index;
        if let Some(index) = index {
            taken.push(index);
        }
    }
    pairing
}

fn company_headings(cv: &[CvEntry], company: &str, payload: &[PayloadEntry]) -> Vec<usize> {
    let target = normalized_company(company);
    let exact = cv
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            (normalized_company(&entry.company) == target).then_some(index)
        })
        .collect::<Vec<_>>();
    if !exact.is_empty() {
        return exact;
    }
    let Some(index) = find_company_index(cv, company, payload) else {
        return Vec::new();
    };
    same_company_headings(cv, &cv[index].company)
}

fn same_company_headings(cv: &[CvEntry], company: &str) -> Vec<usize> {
    let target = normalized_company(company);
    cv.iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            (normalized_company(&entry.company) == target).then_some(index)
        })
        .collect()
}

fn find_company_index<T: HasCompany, U: HasCompany>(
    entries: &[T],
    company: &str,
    source_entries: &[U],
) -> Option<usize> {
    let target = normalized_company(company);
    if let Some(index) = entries
        .iter()
        .position(|entry| normalized_company(entry.company()) == target)
    {
        return Some(index);
    }
    let source_exact = source_entries
        .iter()
        .map(|entry| normalized_company(entry.company()))
        .collect::<Vec<_>>();
    entries.iter().position(|entry| {
        let candidate = normalized_company(entry.company());
        companies_match(&target, &candidate) && !source_exact.iter().any(|name| name == &candidate)
    })
}

fn normalized_company(company: &str) -> String {
    company.to_lowercase().trim().to_owned()
}

fn companies_match(payload: &str, source: &str) -> bool {
    !payload.is_empty()
        && !source.is_empty()
        && (payload == source
            || payload.starts_with(source)
            || source.starts_with(payload)
            || payload.contains(source)
            || source.contains(payload))
}

fn dates_key(text: &str) -> String {
    let mut normalized = String::new();
    let lowercase = text.to_lowercase();
    let mut chars = lowercase.chars().peekable();
    while let Some(character) = chars.next() {
        if matches!(character, '\u{2010}'..='\u{2015}' | '\u{2212}') {
            normalized.push('-');
        } else if character == '-' {
            let mut count = 1usize;
            while chars.peek() == Some(&'-') {
                chars.next();
                count += 1;
            }
            normalized.extend(std::iter::repeat_n('-', count.div_ceil(3)));
        } else {
            normalized.push(character);
        }
    }
    normalized
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect()
}

fn entry_label(entry: &PayloadEntry, cv: &[CvEntry], payload: &[PayloadEntry]) -> String {
    let is_repeated = company_headings(cv, &entry.company, payload).len() > 1;
    if is_repeated && let Some(dates) = &entry.dates {
        return format!("{} ({dates})", entry.company);
    }
    entry.company.clone()
}

fn check_experience_order(
    payload: &[PayloadEntry],
    cv: &[CvEntry],
    pairing: &[Option<usize>],
) -> Vec<String> {
    let resolved = payload
        .iter()
        .enumerate()
        .filter_map(|(payload_index, entry)| {
            pairing[payload_index]
                .map(|cv_index| (payload_index, entry_label(entry, cv, payload), cv_index))
        })
        .collect::<Vec<_>>();
    let mut violations = Vec::new();
    for i in 0..resolved.len() {
        for j in i + 1..resolved.len() {
            let a = &resolved[i];
            let b = &resolved[j];
            if a.2 > b.2 {
                violations.push(format!(
                    "\"{}\" is rendered before \"{}\", but cv.md has them in the opposite order",
                    a.1, b.1
                ));
            }
        }
    }
    violations
}

fn check_location_descriptors(
    payload: &[PayloadEntry],
    cv: &[CvEntry],
    pairing: &[Option<usize>],
) -> Vec<String> {
    let mut violations = Vec::new();
    for (cv_index, cv_entry) in cv.iter().enumerate() {
        let Some(captures) = DESCRIPTOR_RE.captures(&cv_entry.location) else {
            continue;
        };
        let descriptor = captures.get(1).unwrap().as_str().trim();
        let payload_index = if same_company_headings(cv, &cv_entry.company).len() > 1 {
            pairing.iter().position(|index| *index == Some(cv_index))
        } else {
            find_company_index(payload, &cv_entry.company, cv)
        };
        let Some(payload_entry) = payload_index.and_then(|index| payload.get(index)) else {
            continue;
        };
        if !payload_entry.location.contains(descriptor) {
            violations.push(format!(
                "\"{}\" is missing its cv.md descriptor \"{}\" (payload location: \"{}\")",
                cv_entry.company,
                descriptor,
                if payload_entry.location.is_empty() {
                    "(empty)"
                } else {
                    &payload_entry.location
                }
            ));
        }
    }
    violations
}

#[cfg(test)]
mod tests {
    use super::structure_warnings_from_cv;
    use serde_json::{Value, json};

    const REPEATED_EMPLOYER_CV: &str = "## Experience\n\n### Acme — Remote · Series B fintech\n**Staff Engineer**\n2022 – Present\n\n### Globex — Berlin\n**Senior Engineer**\n2019 – 2022\n\n### Acme — Remote · Seed stage\n**Engineer**\n2015 – 2019\n";

    fn acme_payload(older_location: &str) -> Value {
        json!({
            "experience":[
                {"company":"Acme","location":"Remote · Series B fintech","role":"Staff Engineer","dates":"2022 – Present"},
                {"company":"Acme","location":older_location,"role":"Engineer","dates":"2015-2019"},
                {"company":"Globex","location":"Berlin","role":"Senior Engineer","dates":"2019 - 2022"}
            ]
        })
    }

    #[test]
    fn ac_204_reports_order_and_descriptor_warnings() {
        let warnings = structure_warnings_from_cv(REPEATED_EMPLOYER_CV, &acme_payload("Remote"));
        assert_eq!(
            warnings,
            [
                "\"Acme (2015-2019)\" is rendered before \"Globex\", but cv.md has them in the opposite order",
                "\"Acme\" is missing its cv.md descriptor \"Seed stage\" (payload location: \"Remote\")"
            ]
        );
    }

    #[test]
    fn ac_204_pairs_repeated_employers_by_dates_and_period() {
        let payload = json!({
            "experience":[
                {"company":"Acme Corp","location":"Remote · Series B fintech","role":"Staff Engineer","period":"2022 - Present"},
                {"company":"Globex","location":"Berlin","role":"Senior Engineer","period":"2019 - 2022"},
                {"company":"Acme Corp","location":"Remote · Seed stage","role":"Engineer","period":"2015 – 2019"}
            ]
        });
        assert!(structure_warnings_from_cv(REPEATED_EMPLOYER_CV, &payload).is_empty());
    }

    #[test]
    fn ac_204_reports_unverified_comparisons() {
        let payload = json!({
            "experience":[{"company":"Unknown","location":"Remote","role":"Engineer","dates":"2020"}]
        });
        assert_eq!(
            structure_warnings_from_cv("Candidate CV without an experience section", &payload),
            ["Structure check did not run. cv.md experience could not be compared."]
        );
        assert_eq!(
            structure_warnings_from_cv(
                "## Experience\n\n### Acme — Remote\n2020 - Present\n",
                &payload
            ),
            ["Structure check did not run. No experience entry matched cv.md."]
        );
    }
}
