use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use url::Url;

use serde_yaml_ng::Value as YamlValue;

const DEFAULT_SUSPICIOUS_DOMAINS: [&str; 8] = [
    "bit.ly",
    "tinyurl.com",
    "t.co",
    "forms.gle",
    "goo.gl",
    "shorturl.at",
    "rebrand.ly",
    "cutt.ly",
];

const DEFAULT_ATS_ALLOWLIST: [&str; 26] = [
    "greenhouse.io",
    "ashbyhq.com",
    "lever.co",
    "workday.com",
    "smartrecruiters.com",
    "jobvite.com",
    "myworkdayjobs.com",
    "myworkdaysite.com",
    "recruitee.com",
    "workable.com",
    "icims.com",
    "taleo.net",
    "applytojob.com",
    "breezy.hr",
    "jazz.co",
    "bamboohr.com",
    "teamtailor.com",
    "paycomonline.net",
    "paylocity.com",
    "careers.hibob.com",
    "join.com",
    "hirehive.com",
    "recruitmentplatform.com",
    "taleez.com",
    "kula.ai",
    "wellfound.com",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TrustResult {
    pub(crate) score: u8,
    pub(crate) flags: Vec<String>,
    pub(crate) level: &'static str,
}

#[derive(Clone, Debug)]
pub(crate) struct TrustFilter {
    rules_enabled: bool,
    summary_enabled: bool,
    suspicious_domains: Vec<String>,
    ats_allowlist: Vec<String>,
}

impl TrustFilter {
    pub(crate) fn parse(value: Option<&YamlValue>) -> Self {
        let truthy = value.is_some_and(yaml_truthy);
        let disabled = value
            .and_then(YamlValue::as_mapping)
            .and_then(|config| config.get(YamlValue::String("enabled".to_owned())))
            == Some(&YamlValue::Bool(false));
        let object_config = value.is_some_and(|value| {
            matches!(
                value,
                YamlValue::Mapping(_) | YamlValue::Sequence(_) | YamlValue::Tagged(_)
            )
        });
        let config = value.and_then(YamlValue::as_mapping);
        let suspicious_domains = config
            .and_then(|config| config.get(YamlValue::String("suspicious_domains".to_owned())))
            .and_then(YamlValue::as_sequence)
            .map(|values| normalize_domain_values(values))
            .unwrap_or_else(|| normalize_domains(DEFAULT_SUSPICIOUS_DOMAINS));
        let ats_allowlist = config
            .and_then(|config| config.get(YamlValue::String("ats_allowlist".to_owned())))
            .and_then(YamlValue::as_sequence)
            .map(|values| normalize_domain_values(values))
            .unwrap_or_else(|| normalize_domains(DEFAULT_ATS_ALLOWLIST));
        Self {
            rules_enabled: object_config && !disabled,
            summary_enabled: truthy && !disabled,
            suspicious_domains,
            ats_allowlist,
        }
    }

    pub(crate) fn summary_enabled(&self) -> bool {
        self.summary_enabled
    }

    pub(crate) fn evaluate(&self, url: &str, company: &str) -> TrustResult {
        if !self.rules_enabled {
            return trust_result(100, Vec::new());
        }
        let url = url.trim();
        if url.is_empty() {
            return trust_result(60, vec!["missing_apply_url".to_owned()]);
        }
        let Some(parsed) = validate_url(url) else {
            return trust_result(50, vec!["invalid_url".to_owned()]);
        };
        let hostname = normalize_hostname(parsed.host_str().unwrap_or_default());
        let mut flags = Vec::new();
        let mut score = 100i16;
        if matches_domain_list(&hostname, &self.suspicious_domains) {
            flags.push("suspicious_domain".to_owned());
            score -= 25;
        }
        let company = company.trim();
        if !company.is_empty()
            && !matches_domain_list(&hostname, &self.ats_allowlist)
            && !company_matches_hostname(company, &hostname)
        {
            flags.push("company_domain_mismatch".to_owned());
            score -= 15;
        }
        trust_result(score.clamp(0, 100) as u8, flags)
    }
}

fn validate_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some_and(|password| !password.is_empty())
    {
        return None;
    }
    Some(url)
}

fn classify_trust_level(score: u8) -> &'static str {
    if score >= 90 {
        "high"
    } else if score >= 60 {
        "medium"
    } else {
        "low"
    }
}

fn trust_result(score: u8, flags: Vec<String>) -> TrustResult {
    TrustResult {
        score,
        flags,
        level: classify_trust_level(score),
    }
}

fn normalize_hostname(value: &str) -> String {
    value.trim().to_lowercase().trim_end_matches('.').to_owned()
}

fn matches_domain_list(hostname: &str, domains: &[String]) -> bool {
    let host = normalize_hostname(hostname);
    if host.is_empty() {
        return false;
    }
    domains.iter().any(|entry| {
        let domain = normalize_hostname(entry);
        !domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}")))
    })
}

fn normalize_domain_values(values: &[YamlValue]) -> Vec<String> {
    values
        .iter()
        .filter_map(YamlValue::as_str)
        .map(normalize_hostname)
        .filter(|value| !value.is_empty())
        .collect()
}

fn normalize_domains<const N: usize>(values: [&str; N]) -> Vec<String> {
    values.into_iter().map(str::to_owned).collect()
}

fn company_matches_hostname(company: &str, hostname: &str) -> bool {
    if company.is_empty() || hostname.is_empty() {
        return true;
    }
    let normalized = ascii_fold_for_hostname(company);
    if normalized.is_empty() {
        return true;
    }
    let slug = normalized.replace(' ', "");
    if hostname.contains(&slug) {
        return true;
    }
    normalized
        .split(' ')
        .filter(|word| word.len() >= 3)
        .any(|word| hostname.contains(word))
}

fn ascii_fold_for_hostname(value: &str) -> String {
    let mut folded = String::new();
    for character in value.to_lowercase().nfkd() {
        if is_combining_mark(character) {
            continue;
        }
        let replacement = match character {
            'ø' => "o",
            'æ' => "ae",
            'œ' => "oe",
            'ß' => "ss",
            'đ' => "d",
            'ł' => "l",
            'þ' => "th",
            'ð' => "d",
            'ħ' => "h",
            'ı' => "i",
            'ŋ' => "ng",
            'ŧ' => "t",
            'ĸ' => "k",
            'ſ' => "s",
            _ => {
                if character.is_ascii_alphanumeric() || character == ' ' {
                    folded.push(character);
                }
                continue;
            }
        };
        folded.push_str(replacement);
    }
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn yaml_truthy(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null => false,
        YamlValue::Bool(value) => *value,
        YamlValue::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        YamlValue::String(value) => !value.is_empty(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{TrustFilter, TrustResult, classify_trust_level};
    use crate::profile;

    fn config(source: &str) -> serde_yaml_ng::Value {
        profile::parse_yaml(source).unwrap()
    }

    #[test]
    fn ac_228_trust_validator_matches_legacy_examples() {
        let enabled = config("enabled: true\n");
        let filter = TrustFilter::parse(Some(&enabled));
        assert_eq!(
            filter.evaluate("", "Test"),
            TrustResult {
                score: 60,
                flags: vec!["missing_apply_url".to_owned()],
                level: "medium",
            }
        );
        assert_eq!(
            filter.evaluate("not-a-url", "Test"),
            TrustResult {
                score: 50,
                flags: vec!["invalid_url".to_owned()],
                level: "low",
            }
        );
        assert_eq!(
            filter.evaluate("https://user:pass@example.com/job", "Example"),
            TrustResult {
                score: 50,
                flags: vec!["invalid_url".to_owned()],
                level: "low",
            }
        );

        let suspicious = filter.evaluate("https://abc.bit.ly/job", "OpenAI");
        assert_eq!(suspicious.score, 60);
        assert_eq!(
            suspicious.flags,
            ["suspicious_domain", "company_domain_mismatch"]
        );
        assert_eq!(
            filter.evaluate("https://boards.greenhouse.io/openai/jobs/1", "OpenAI"),
            TrustResult {
                score: 100,
                flags: Vec::new(),
                level: "high",
            }
        );
        assert_eq!(
            filter
                .evaluate(
                    "https://careers.societegenerale.com/jobs",
                    "Société Générale"
                )
                .score,
            100
        );
        assert_eq!(
            filter
                .evaluate("https://random-careers.xyz/job", "Сбербанк")
                .score,
            100
        );
        assert_eq!(
            filter
                .evaluate("https://random-careers.xyz/job", "OpenAI")
                .score,
            85
        );
        assert_eq!(
            filter.evaluate("https://openai.com/jobs", "OpenAI").score,
            100
        );
        for (company, domain) in [
            ("Telefónica", "telefonica.com"),
            ("Ørsted", "orsted.com"),
            ("Æon", "aeon.com"),
            ("Œuvre", "oeuvre.com"),
            ("Straße", "strasse.com"),
            ("Đồng", "dong.com"),
            ("Łódź", "lodz.com"),
            ("Þór", "thor.com"),
            ("Ðing", "ding.com"),
            ("Ħamrun", "hamrun.com"),
            ("Işık", "isik.com"),
            ("Ŋaro", "ngaro.com"),
            ("Ŧorne", "torne.com"),
            ("ĸala", "kala.com"),
            ("ſmith", "smith.com"),
        ] {
            assert_eq!(
                filter
                    .evaluate(&format!("https://{domain}/jobs"), company)
                    .score,
                100,
                "{company:?} should fold to {domain:?}"
            );
        }
        assert_eq!(classify_trust_level(90), "high");
        assert_eq!(classify_trust_level(89), "medium");
        assert_eq!(classify_trust_level(60), "medium");
        assert_eq!(classify_trust_level(59), "low");
    }

    #[test]
    fn ac_228_trust_config_matches_legacy_coercion() {
        let no_op = TrustFilter::parse(None);
        assert_eq!(no_op.evaluate("not-a-url", "OpenAI").score, 100);
        assert!(!no_op.summary_enabled());

        for disabled in ["false\n", "enabled: false\n"] {
            let value = config(disabled);
            let filter = TrustFilter::parse(Some(&value));
            assert_eq!(filter.evaluate("not-a-url", "OpenAI").score, 100);
            assert!(!filter.summary_enabled());
        }

        let empty = config("enabled: true\nsuspicious_domains: []\nats_allowlist: []\n");
        let filter = TrustFilter::parse(Some(&empty));
        assert_eq!(
            filter.evaluate("https://bit.ly/job", "Acme").flags,
            ["company_domain_mismatch"]
        );

        let custom = config(
            "enabled: true\nsuspicious_domains: [' EVIL.COM. ', 42]\nats_allowlist: [' custom-ats.io. ']\n",
        );
        let filter = TrustFilter::parse(Some(&custom));
        assert_eq!(
            filter.evaluate("https://sub.evil.com/job", "OpenAI").flags,
            ["suspicious_domain", "company_domain_mismatch"]
        );
        assert_eq!(
            filter.evaluate("https://custom-ats.io/job", "OpenAI").score,
            100
        );
        assert!(
            !filter
                .evaluate("https://bit.ly/job", "OpenAI")
                .flags
                .contains(&"suspicious_domain".to_owned())
        );

        let config_without_enabled = config("{}\n");
        let filter = TrustFilter::parse(Some(&config_without_enabled));
        assert_eq!(filter.evaluate("not-a-url", "OpenAI").score, 50);
        assert!(filter.summary_enabled());

        let truthy_scalar = config("true\n");
        let filter = TrustFilter::parse(Some(&truthy_scalar));
        assert_eq!(filter.evaluate("not-a-url", "OpenAI").score, 100);
        assert!(filter.summary_enabled());

        let array_config = config("[]\n");
        let filter = TrustFilter::parse(Some(&array_config));
        assert_eq!(filter.evaluate("https://bit.ly/job", "OpenAI").score, 60);
        assert!(filter.summary_enabled());
    }
}
