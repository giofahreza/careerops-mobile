use std::{path::Path, sync::LazyLock};

use regex::Regex;
use serde_json::Value;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::{followups_log, storage::decode_utf8_lossy};

static H2_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ {0,3}##\s+(.+?)\s*$").unwrap());
static H3_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ {0,3}###\s+(.+?)\s*$").unwrap());
static PANDOC_SPAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^]\n]*)\]\{[^}\n]*\}").unwrap());
static DOUBLE_UNDERSCORE_SPAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"__(.+?)__").unwrap());
static DOUBLE_ASTERISK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*").unwrap());
static INLINE_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\[([^]\n]*)\]\((?:[^()\s]|\([^()\s]*\))*(?:\s+"[^"]*")?\)"#).unwrap()
});
static COMPANY_SEPARATOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+[-–—]{1,2}\s+").unwrap());
static DATE_WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{L}+\.?").unwrap());
static DATE_DURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(\S)\s*\(\s*\d{1,2}\s*\p{L}+\.?(?:[\s,]+(?:\p{L}+\s+)?\d{1,2}\s*\p{L}+\.?)*\s*\)\s*$",
    )
    .unwrap()
});
static DATE_MONTH_CONNECTOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(m\d{2})\s+(?:de|del)\s+(\d)").unwrap());
static DATE_DASH_SPACE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*-+\s*").unwrap());
static WHITESPACE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

const EXPERIENCE_HEADINGS: &[&str] = &[
    "職務経歴",
    "職歴",
    "経歴",
    "職務経験",
    "경력",
    "경력 사항",
    "경력사항",
    "업무 경력",
    "experience",
    "work experience",
    "professional experience",
    "employment history",
    "work history",
    "berufserfahrung",
    "berufliche erfahrung",
    "beruflicher werdegang",
    "werdegang",
    "berufspraxis",
    "doświadczenie",
    "doświadczenie zawodowe",
    "przebieg kariery",
    "expérience professionnelle",
    "expériences professionnelles",
    "expériences",
    "parcours professionnel",
    "अनुभव",
    "कार्य अनुभव",
    "पेशेवर अनुभव",
    "व्यावसायिक अनुभव",
    "करियर इतिहास",
    "experiencia",
    "experiencia profesional",
    "experiencia laboral",
    "trayectoria profesional",
    "iş deneyimi",
    "iş deneyimleri",
    "deneyim",
    "profesyonel deneyim",
    "kinh nghiệm làm việc",
    "kinh nghiệm",
    "lịch sử nghề nghiệp",
    "quá trình làm việc",
    "esperienza",
    "esperienza professionale",
    "esperienze professionali",
    "esperienza lavorativa",
    "esperienze lavorative",
    "percorso professionale",
    "erhvervserfaring",
    "karriereforløb",
    "arbejdserfaring",
    "arbeidserfaring",
    "yrkeserfaring",
    "erfaring",
    "pengalaman kerja",
    "pengalaman",
    "pengalaman profesional",
    "riwayat karier",
    "riwayat pekerjaan",
    "工作經歷",
    "工作经历",
    "工作經驗",
    "工作经验",
    "專業經歷",
    "专业经历",
    "الخبرات المهنية",
    "الخبرة المهنية",
    "الخبرة العملية",
    "الخبرات العملية",
    "التاريخ المهني",
    "الخبرة",
    "werkervaring",
    "professionele ervaring",
    "ervaring",
    "loopbaan",
    "experiência profissional",
    "experiências profissionais",
    "histórico profissional",
    "опыт работы",
    "опыт",
    "профессиональный опыт",
    "досвід роботи",
    "досвід",
    "професійний досвід",
];

const MONTH_NAMES: &[&[&str]] = &[
    &[
        "january", "janeiro", "enero", "janvier", "januar", "gennaio", "januari", "styczen",
        "stycznia",
    ],
    &[
        "february",
        "fevereiro",
        "febrero",
        "fevrier",
        "februar",
        "febbraio",
        "februari",
        "luty",
        "lutego",
    ],
    &[
        "march", "marco", "marzo", "mars", "marz", "maart", "marzec", "marca",
    ],
    &["april", "abril", "avril", "aprile", "kwiecien", "kwietnia"],
    &["may", "maio", "mayo", "mai", "maggio", "mei", "maj", "maja"],
    &[
        "june", "junho", "junio", "juin", "juni", "giugno", "czerwiec", "czerwca",
    ],
    &[
        "july", "julho", "julio", "juillet", "juli", "luglio", "lipiec", "lipca",
    ],
    &[
        "august", "agosto", "aout", "augustus", "sierpien", "sierpnia",
    ],
    &[
        "september",
        "setembro",
        "septiembre",
        "septembre",
        "settembre",
        "wrzesien",
        "wrzesnia",
    ],
    &[
        "october",
        "outubro",
        "octubre",
        "octobre",
        "oktober",
        "ottobre",
        "pazdziernik",
        "pazdziernika",
    ],
    &[
        "november",
        "novembro",
        "noviembre",
        "novembre",
        "listopad",
        "listopada",
    ],
    &[
        "december",
        "dezembro",
        "diciembre",
        "decembre",
        "dezember",
        "dicembre",
        "grudzien",
        "grudnia",
    ],
];

const PRESENT_WORDS: &[&str] = &[
    "present",
    "current",
    "now",
    "today",
    "presente",
    "atual",
    "atualmente",
    "hoje",
    "actual",
    "actualidad",
    "actualmente",
    "hoy",
    "heute",
    "aktuell",
    "oggi",
    "attuale",
    "nu",
    "heden",
    "obecnie",
];

#[derive(Clone, Debug)]
struct TitleEntry {
    company: String,
    title: String,
    dates: String,
}

#[derive(Clone, Debug)]
struct TitleGroup {
    key: String,
    entries: Vec<TitleEntry>,
}

pub(crate) fn title_warnings_with_source(
    data_root: &Path,
    payload: &Value,
) -> Result<(String, Vec<String>), String> {
    let path = data_root.join("cv.md");
    let bytes = std::fs::read(&path).map_err(|error| {
        format!("cv.md could not be read, so the title check did not run: {error}")
    })?;
    let cv_markdown = decode_utf8_lossy(&bytes);
    let warnings = title_warnings_from_cv(&cv_markdown, payload)?;
    Ok((cv_markdown, warnings))
}

fn title_warnings_from_cv(cv_markdown: &str, payload: &Value) -> Result<Vec<String>, String> {
    let tailored = parse_tailored_experience(payload)?;
    let cv_entries = parse_cv_experience(cv_markdown);
    let cv_groups = group_entries(&cv_entries);
    let tailored_groups = group_entries(&tailored);
    let mut matched = 0;
    let mut mismatches = Vec::new();
    let mut ambiguous = Vec::new();
    let mut unmatched_tailored = Vec::new();

    for tailored_group in &tailored_groups {
        let Some(cv_group) = cv_groups
            .iter()
            .find(|group| group.key == tailored_group.key)
        else {
            unmatched_tailored.extend(tailored_group.entries.iter().cloned());
            continue;
        };
        if cv_group.entries.len() > 1 || tailored_group.entries.len() > 1 {
            ambiguous.push((cv_group.entries[0].clone(), tailored_group.entries.clone()));
            continue;
        }
        let source = &cv_group.entries[0];
        let candidate = &tailored_group.entries[0];
        if normalize_title(&source.title) == normalize_title(&candidate.title) {
            matched += 1;
        } else {
            mismatches.push((source.clone(), candidate.clone()));
        }
    }

    let mut warnings = Vec::new();
    if !tailored.is_empty() && matched == 0 && mismatches.is_empty() && ambiguous.is_empty() {
        if cv_entries.is_empty() {
            warnings.push(format!(
                "cv.md entries could not be parsed — title check did not run. Expected a \"## {}\" section whose entries are \"### Company — Location\", then a bold **Title** line, then a dates line (see examples/cv-example.md).",
                [
                    "Experience",
                    "Work Experience",
                    "Professional Experience",
                    "Employment History",
                    "Work History",
                    "Experiencia",
                    "Experiencia Laboral",
                    "Experiencia Profesional",
                    "工作经历",
                    "工作经验",
                    "专业经历",
                    "工作經歷",
                    "工作經驗",
                    "專業經歷",
                    "Doświadczenie",
                    "Doświadczenie zawodowe",
                    "Przebieg kariery",
                    "Experiência",
                    "Experiência Profissional",
                    "Experiências Profissionais",
                    "Histórico Profissional",
                    "Esperienza",
                    "Esperienza professionale",
                    "Esperienze professionali",
                    "Esperienza lavorativa",
                    "Esperienze lavorative",
                    "Percorso professionale",
                ]
                .join("\" / \"## ")
            ));
        } else {
            warnings.push(format!(
                "cv.md has {} parsed entr{}, but no tailored entry matched one by {{company, dates}} — title check did not run. Compare the company names and date phrasing in the payload against cv.md.",
                cv_entries.len(),
                if cv_entries.len() == 1 { "y" } else { "ies" }
            ));
        }
    }
    for (source, candidate) in mismatches {
        warnings.push(format!(
            "Title mismatch for {} ({}): cv.md says \"{}\", tailored CV says \"{}\".",
            source.company, source.dates, source.title, candidate.title
        ));
    }
    for (source, _) in ambiguous {
        warnings.push(format!(
            "Title check could not pair {} ({}) because more than one title shares that company and those dates.",
            source.company, source.dates
        ));
    }
    for entry in unmatched_tailored {
        warnings.push(format!(
            "Unmatched entry: {} ({}) could not be paired to a cv.md entry, so its title was not checked.",
            entry.company, entry.dates
        ));
    }
    Ok(warnings)
}

fn parse_tailored_experience(payload: &Value) -> Result<Vec<TitleEntry>, String> {
    let Some(experience) = payload.get("experience").and_then(Value::as_array) else {
        return Err("tailored CV payload must contain an experience array".to_owned());
    };
    let mut entries = Vec::new();
    let mut incomplete = Vec::new();
    for (index, item) in experience.iter().enumerate() {
        let company = followups_log::js_string(item.get("company"))
            .trim()
            .to_owned();
        let title = followups_log::js_string(item.get("role")).trim().to_owned();
        let dates = followups_log::js_string(item.get("dates"))
            .trim()
            .to_owned();
        let mut missing = Vec::new();
        if company.is_empty() {
            missing.push("company");
        }
        if title.is_empty() {
            missing.push("role");
        }
        if dates.is_empty() {
            missing.push("dates");
        }
        if missing.is_empty() {
            entries.push(TitleEntry {
                company,
                title,
                dates,
            });
        } else {
            incomplete.push(format!(
                "experience[{index}] is missing {}",
                missing.join(", ")
            ));
        }
    }
    if !incomplete.is_empty() {
        return Err(format!(
            "tailored CV payload has {} incomplete experience entr{} — title check cannot run on a partial comparison set: {}",
            incomplete.len(),
            if incomplete.len() == 1 { "y" } else { "ies" },
            incomplete.join("; ")
        ));
    }
    Ok(entries)
}

fn parse_cv_experience(markdown: &str) -> Vec<TitleEntry> {
    let lines = markdown
        .replace("\r\n", "\n")
        .lines()
        .map(normalize_pandoc_line)
        .collect::<Vec<_>>();
    let mut in_experience = false;
    let mut entries = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if let Some(heading) = heading_text(line, 2) {
            in_experience = is_experience_heading(&heading);
            continue;
        }
        if !in_experience {
            continue;
        }
        let Some(heading) = heading_text(line, 3) else {
            continue;
        };
        let company_part = COMPANY_SEPARATOR_RE
            .split(&heading)
            .next()
            .unwrap_or_default();
        let company = plain_text(&INLINE_LINK_RE.replace_all(company_part, "$1"));
        if company.is_empty() {
            continue;
        }
        let mut title = None;
        let mut dates = None;
        for next in lines.iter().skip(index + 1) {
            if heading_text(next, 2).is_some() || heading_text(next, 3).is_some() {
                break;
            }
            if next.trim().is_empty() {
                continue;
            }
            if title.is_none() {
                if let Some((found_title, inline_dates)) = bold_title_line(next) {
                    title = Some(plain_text(&found_title));
                    dates = inline_dates.map(|value| plain_text(&value));
                    if dates.is_some() {
                        break;
                    }
                    continue;
                }
                break;
            }
            dates = Some(plain_text(next));
            break;
        }
        if let (Some(title), Some(dates)) = (title, dates)
            && !title.trim().is_empty()
            && !dates.trim().is_empty()
        {
            entries.push(TitleEntry {
                company,
                title,
                dates,
            });
        }
    }
    entries
}

pub(crate) fn normalize_pandoc_line(line: &str) -> String {
    let mut normalized = line.trim_end_matches('\r').to_owned();
    let non_whitespace_end = normalized.trim_end_matches(char::is_whitespace).len();
    if normalized[..non_whitespace_end].ends_with('\\') {
        let slash_count = normalized[..non_whitespace_end]
            .chars()
            .rev()
            .take_while(|ch| *ch == '\\')
            .count();
        if slash_count % 2 == 1 {
            normalized.truncate(non_whitespace_end - 1);
        }
    }
    normalized = PANDOC_SPAN_RE.replace_all(&normalized, "$1").into_owned();
    let trimmed = normalized.trim();
    if !trimmed.starts_with('|') && !is_thematic_break(&normalized) {
        normalized = normalize_smart_dashes(&normalized);
    }
    normalized
}

fn is_thematic_break(line: &str) -> bool {
    let mut marks = line.chars().filter(|character| !character.is_whitespace());
    let Some(mark @ ('-' | '*' | '_')) = marks.next() else {
        return false;
    };
    let mut count = 1;
    for character in marks {
        if character != mark {
            return false;
        }
        count += 1;
    }
    count >= 3
}

fn normalize_smart_dashes(line: &str) -> String {
    let mut normalized = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '-' {
            normalized.push(character);
            continue;
        }
        let mut count = 1;
        while chars.peek() == Some(&'-') {
            chars.next();
            count += 1;
        }
        match count {
            2 => normalized.push('–'),
            3 => normalized.push('—'),
            _ => normalized.extend(std::iter::repeat_n('-', count)),
        }
    }
    normalized
}

pub(crate) fn heading_text(line: &str, level: usize) -> Option<String> {
    let captures = match level {
        2 => H2_RE.captures(line),
        3 => H3_RE.captures(line),
        _ => None,
    }?;
    let mut value = captures.get(1)?.as_str().to_owned();
    value = Regex::new(r"\s*\{[^}]*\}\s*$")
        .unwrap()
        .replace(&value, "")
        .into_owned();
    value = Regex::new(r"\s+#+\s*$")
        .unwrap()
        .replace(&value, "")
        .into_owned();
    Some(plain_text(&value))
}

pub(crate) fn is_experience_heading(heading: &str) -> bool {
    let stripped = heading
        .chars()
        .filter(|character| !matches!(character, '*' | '_' | '`' | '~'))
        .collect::<String>();
    let folded = fold_accents(&stripped.to_lowercase());
    let normalized = WHITESPACE_RE.replace_all(folded.trim(), " ");
    EXPERIENCE_HEADINGS
        .iter()
        .any(|candidate| fold_accents(&candidate.to_lowercase()) == normalized)
}

fn bold_title_line(line: &str) -> Option<(String, Option<String>)> {
    for marker in ["**", "__"] {
        if let Some(inner) = line
            .strip_prefix(marker)
            .and_then(|rest| rest.split_once(marker))
        {
            let title = inner.0;
            let after = inner.1.trim();
            if after.is_empty() {
                return Some((title.to_owned(), None));
            }
            let dates = after
                .strip_prefix('(')
                .and_then(|value| value.strip_suffix(')'))
                .or_else(|| {
                    after
                        .strip_prefix('（')
                        .and_then(|value| value.strip_suffix('）'))
                })?;
            return Some((title.to_owned(), Some(dates.trim().to_owned())));
        }
    }
    None
}

pub(crate) fn plain_text(value: &str) -> String {
    let mut text = INLINE_LINK_RE.replace_all(value, "$1").into_owned();
    text = strip_double_underscore_emphasis(&text);
    text = strip_unescaped_double_asterisks(&text);
    text = text.replace('`', "").trim().to_owned();
    let mut unescaped = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek().is_some_and(|next| next.is_ascii_punctuation()) {
            continue;
        }
        unescaped.push(ch);
    }
    let unescaped = strip_italic_wrapper(&unescaped);
    WHITESPACE_RE
        .replace_all(unescaped.trim(), " ")
        .into_owned()
}

fn strip_double_underscore_emphasis(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut cursor = 0;
    for captures in DOUBLE_UNDERSCORE_SPAN_RE.captures_iter(text) {
        let matched = captures.get(0).expect("underscore span match");
        let inner = captures.get(1).expect("underscore span contents");
        let before = text[..matched.start()].chars().next_back();
        let first = inner.as_str().chars().next();
        let last = inner.as_str().chars().next_back();
        let after = text[matched.end()..].chars().next();
        let opening_is_emphasis = !before.is_some_and(|character| {
            character == '\\' || character == '_' || character.is_alphanumeric()
        }) && !first.is_some_and(char::is_whitespace);
        let closing_is_emphasis = !last
            .is_some_and(|character| character == '\\' || character.is_whitespace())
            && !after.is_some_and(|character| character == '_' || character.is_alphanumeric());

        stripped.push_str(&text[cursor..matched.start()]);
        if opening_is_emphasis && closing_is_emphasis {
            stripped.push_str(inner.as_str());
        } else {
            stripped.push_str(matched.as_str());
        }
        cursor = matched.end();
    }
    stripped.push_str(&text[cursor..]);
    stripped
}

fn strip_unescaped_double_asterisks(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut cursor = 0;
    for matched in DOUBLE_ASTERISK_RE.find_iter(text) {
        stripped.push_str(&text[cursor..matched.start()]);
        let before = text[..matched.start()].chars().next_back();
        if before == Some('\\') {
            stripped.push_str(matched.as_str());
        }
        cursor = matched.end();
    }
    stripped.push_str(&text[cursor..]);
    stripped
}

fn strip_italic_wrapper(text: &str) -> String {
    let mut chars = text.chars();
    let Some(marker @ ('*' | '_')) = chars.next() else {
        return text.to_owned();
    };
    let Some(last) = text.chars().next_back() else {
        return text.to_owned();
    };
    if marker != last {
        return text.to_owned();
    }
    let start = marker.len_utf8();
    let end = text.len() - marker.len_utf8();
    if start >= end {
        return text.to_owned();
    }
    let inner = &text[start..end];
    if inner.chars().next().is_some_and(char::is_whitespace)
        || inner
            .chars()
            .next_back()
            .is_some_and(|character| character.is_whitespace() || character == '\\')
        || inner
            .char_indices()
            .any(|(index, character)| character == marker && !inner[..index].ends_with('\\'))
    {
        return text.to_owned();
    }
    inner.to_owned()
}

fn group_entries(entries: &[TitleEntry]) -> Vec<TitleGroup> {
    let mut groups: Vec<TitleGroup> = Vec::new();
    for entry in entries {
        let key = format!(
            "{}||{}",
            normalize_company(&entry.company),
            normalize_dates(&entry.dates)
        );
        if let Some(group) = groups.iter_mut().find(|group| group.key == key) {
            group.entries.push(entry.clone());
        } else {
            groups.push(TitleGroup {
                key,
                entries: vec![entry.clone()],
            });
        }
    }
    groups
}

fn normalize_company(value: &str) -> String {
    value
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .chars()
        .filter(|character| {
            *character != '\u{0307}'
                && (character.is_alphanumeric() || is_combining_mark(*character))
        })
        .collect()
}

fn normalize_dates(value: &str) -> String {
    let folded = fold_accents(&value.to_lowercase())
        .replace("aujourd'hui", "present")
        .replace("aujourd’hui", "present");
    let folded = DATE_DURATION_RE.replace(&folded, "$1").into_owned();
    let folded = folded.replace(['–', '—'], "-");
    let mut normalized = String::new();
    let mut last = 0;
    for token in DATE_WORD_RE.find_iter(&folded) {
        normalized.push_str(&folded[last..token.start()]);
        let word = token.as_str().trim_end_matches('.');
        let mapped = if PRESENT_WORDS.contains(&word) {
            Some("present".to_owned())
        } else {
            month_number(word).map(|month| format!("m{month:02}"))
        };
        normalized.push_str(mapped.as_deref().unwrap_or(token.as_str()));
        last = token.end();
    }
    normalized.push_str(&folded[last..]);
    let normalized = DATE_MONTH_CONNECTOR_RE
        .replace_all(&normalized, "$1 $2")
        .into_owned();
    let normalized = DATE_DASH_SPACE_RE.replace_all(&normalized, "-");
    WHITESPACE_RE
        .replace_all(normalized.trim(), " ")
        .into_owned()
}

fn fold_accents(value: &str) -> String {
    value
        .nfd()
        .filter(|character| !is_combining_mark(*character))
        .map(|character| if character == 'ł' { 'l' } else { character })
        .collect()
}

fn month_number(value: &str) -> Option<u8> {
    let word = value.trim_end_matches('.');
    let mut prefix_match = None;
    for (month, names) in MONTH_NAMES.iter().enumerate() {
        for name in *names {
            if *name == word {
                return Some(month as u8 + 1);
            }
            if word == name.chars().take(3).collect::<String>() {
                match prefix_match {
                    None => prefix_match = Some(Some(month as u8 + 1)),
                    Some(Some(found)) if found == month as u8 + 1 => {}
                    Some(_) => prefix_match = Some(None),
                }
            }
        }
    }
    if word == "sept" {
        return Some(9);
    }
    prefix_match.flatten()
}

fn normalize_title(value: &str) -> String {
    WHITESPACE_RE.replace_all(value.trim(), " ").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{EXPERIENCE_HEADINGS, normalize_dates, title_warnings_from_cv};
    use serde_json::json;

    #[test]
    fn ac_203_matches_localized_dates_and_warns_on_title_drift() {
        let cv_markdown = "## **[Professional Experience]{.smallcaps}**\n\n### **Acme Inc.** --- Remote\n\n**Senior Engineer**\\\n*September 2024 - Present*\n\n### Initech -- Remote\n\n**Associate**\n*July 2019 - March 2023 (3 years 9 months)*\n";
        let payload = json!({
            "experience":[
                {"company":"Acme, Inc.","role":"Engineering Lead","dates":"Setembro de 2024 – Presente"},
                {"company":"Initech","role":"  associate   ","dates":"Julho 2019 – Março 2023"}
            ]
        });
        let warnings = title_warnings_from_cv(cv_markdown, &payload).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("Title mismatch for Acme Inc."),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("cv.md says \"Senior Engineer\""),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("tailored CV says \"Engineering Lead\""),
            "{warnings:?}"
        );
        assert_eq!(
            normalize_dates("September 2024 - Present (3 years 3 months)"),
            normalize_dates("Setembro de 2024 - Presente")
        );
    }

    #[test]
    fn ac_203_reports_ambiguous_and_unmatched_roles_without_false_mismatches() {
        let cv_markdown = "## Experience\n\n### Acme -- Remote\n**Engineer**\n2020 - Present\n\n### Acme -- Hybrid\n**Senior Engineer**\n2020 - Present\n";
        let payload = json!({"experience":[
            {"company":"Acme","role":"Staff Engineer","dates":"2020 - Present"},
            {"company":"Unknown Co","role":"Founder","dates":"2022 - Present"}
        ]});
        let warnings = title_warnings_from_cv(cv_markdown, &payload).unwrap();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("more than one title")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("Unmatched entry: Unknown Co")),
            "{warnings:?}"
        );
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("Title mismatch")),
            "{warnings:?}"
        );

        let no_pair = title_warnings_from_cv(
            "## Experience\n\n### Acme -- Remote\n**Engineer**\n2020 - Present\n",
            &json!({"experience":[{"company":"Unknown Co","role":"Founder","dates":"2022 - Present"}]}),
        )
        .unwrap();
        assert!(no_pair[0].contains("no tailored entry matched one by {company, dates}"));
        assert!(no_pair[1].contains("Unmatched entry: Unknown Co"));
    }

    #[test]
    fn ac_203_refuses_incomplete_tailored_experience_and_warns_when_source_is_unparsed() {
        let incomplete = json!({"experience":[{"company":"Acme","role":"Engineer"}]});
        let error = title_warnings_from_cv("## Experience\n", &incomplete).unwrap_err();
        assert!(error.contains("experience[0] is missing dates"), "{error}");

        let valid = json!({"experience":[{"company":"Acme","role":"Engineer","dates":"2020"}]});
        let warnings =
            title_warnings_from_cv("Candidate CV without an experience section", &valid).unwrap();
        assert!(
            warnings
                .first()
                .is_some_and(|warning| warning.contains("cv.md entries could not be parsed")),
            "{warnings:?}"
        );
    }

    #[test]
    fn ac_203_fails_closed_when_cv_markdown_cannot_be_read() {
        use std::{
            fs,
            time::{SystemTime, UNIX_EPOCH},
        };

        use super::title_warnings_with_source;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("career-ops-cv-check-{unique}"));
        fs::create_dir_all(root.join("cv.md")).unwrap();
        let payload = json!({"experience":[{"company":"Acme","role":"Engineer","dates":"2020"}]});
        let error = title_warnings_with_source(&root, &payload).unwrap_err();
        fs::remove_dir_all(root).unwrap();
        assert!(error.starts_with("cv.md could not be read, so the title check did not run:"));
    }

    #[test]
    fn ac_203_preserves_legacy_pandoc_heading_and_literal_title_parsing() {
        let cv_markdown = concat!(
            "## ~~Experience~~\n\n",
            "### [Acme Labs](https://acme.example) –– Remote\n\n",
            "**Staff Project__Platform Engineer**\\   \n",
            "*2020 – Present*\n\n",
            "### Beta — Remote\n",
            "**Senior Engineer** (2020 — Present)\n",
        );
        let payload = json!({
            "experience":[
                {"company":"Acme Labs","role":"Staff Project__Platform Engineer","dates":"2020 - Present"},
                {"company":"Beta","role":"Senior Engineer","dates":"2020 - Present"}
            ]
        });
        assert_eq!(
            title_warnings_from_cv(cv_markdown, &payload).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn ac_203_recognizes_legacy_localized_experience_headings() {
        let payload = json!({
            "experience":[{"company":"Acme","role":"Engineer","dates":"2020 - Present"}]
        });
        for heading in EXPERIENCE_HEADINGS {
            let cv_markdown =
                format!("## {heading}\n\n### Acme -- Remote\n**Engineer**\n2020 - Present\n");
            assert!(
                title_warnings_from_cv(&cv_markdown, &payload)
                    .unwrap()
                    .is_empty(),
                "failed to match experience section heading {heading:?}"
            );
        }
    }
}
