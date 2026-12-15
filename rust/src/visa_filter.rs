use serde_yaml_ng::Value as YamlValue;

const DEFAULT_VISA_POSITIVE: &[&str] = &[
    "visa sponsorship",
    "sponsor a visa",
    "sponsor visas",
    "will sponsor",
    "sponsorship available",
    "sponsorship is available",
    "eligible for sponsorship",
    "provide sponsorship",
    "offer sponsorship",
    "immigration support",
    "h-1b",
    "h1b",
    "h-1b1",
    "h1b1",
    "o-1 visa",
    "employment pass",
    "s pass sponsorship",
    "s pass application",
    "s pass holder",
    "one pass scheme",
    "one pass application",
    "one pass holder",
    "work pass sponsorship",
    "work pass application",
    "eu blue card",
    "blue card",
    "skilled worker visa",
    "skilled worker sponsorship",
];

const DEFAULT_VISA_NEGATIVE_BASE: &[&str] = &[
    "no visa sponsorship",
    "no sponsorship",
    "without sponsorship",
    "unable to sponsor",
    "not able to sponsor",
    "cannot sponsor",
    "do not sponsor",
    "does not sponsor",
    "not offer sponsorship",
    "not provide sponsorship",
    "sponsorship is not available",
    "sponsorship not available",
    "not offer visa sponsorship",
    "citizens and permanent residents only",
    "permanent residents only",
];

pub(crate) struct VisaFilter {
    positive: Vec<String>,
    negative: Vec<String>,
    require_mention: bool,
}

impl VisaFilter {
    pub(crate) fn parse(value: Option<&YamlValue>) -> Option<Self> {
        let value = value.filter(|value| js_truthy(value))?;
        let config = value.as_mapping();
        if config
            .and_then(|config| config.get(key("enabled")))
            .is_some_and(|value| matches!(value, YamlValue::Bool(false)))
        {
            return None;
        }

        let keywords = |field: &str, defaults: Vec<String>| {
            config
                .and_then(|config| config.get(key(field)))
                .filter(|value| !matches!(value, YamlValue::Null))
                .map_or_else(|| defaults, normalize_keyword_list)
        };
        let require_mention = config
            .and_then(|config| config.get(key("require_mention")))
            .is_some_and(|value| matches!(value, YamlValue::Bool(true)));

        Some(Self {
            positive: keywords(
                "positive",
                DEFAULT_VISA_POSITIVE
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect(),
            ),
            negative: keywords("negative", default_visa_negative()),
            require_mention,
        })
    }

    pub(crate) fn keeps(&self, description: Option<&str>, visa_text: Option<&str>) -> bool {
        let mut text = String::new();
        for value in [description, visa_text]
            .into_iter()
            .flatten()
            .filter(|value| !value.trim().is_empty())
        {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(value);
        }
        if text.is_empty() {
            return !self.require_mention;
        }

        let text = fold_apostrophes(&text.to_lowercase());
        if self.negative.iter().any(|keyword| text.contains(keyword)) {
            return false;
        }
        if !self.require_mention || self.positive.is_empty() {
            return true;
        }
        self.positive.iter().any(|keyword| text.contains(keyword))
    }
}

fn key(value: &str) -> YamlValue {
    YamlValue::String(value.to_owned())
}

fn js_truthy(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null => false,
        YamlValue::Bool(value) => *value,
        YamlValue::Number(value) => value.as_f64().is_none_or(|value| value != 0.0),
        YamlValue::String(value) => !value.is_empty(),
        _ => true,
    }
}

fn normalize_keyword_list(value: &YamlValue) -> Vec<String> {
    let values = value
        .as_sequence()
        .map_or_else(|| vec![value], |values| values.iter().collect());
    values
        .into_iter()
        .filter_map(YamlValue::as_str)
        .map(|value| fold_apostrophes(&value.trim().to_lowercase()))
        .filter(|value| !value.is_empty())
        .collect()
}

fn fold_apostrophes(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '\u{2018}' | '\u{2019}' | '\u{02bc}' => '\'',
            other => other,
        })
        .collect()
}

fn default_visa_negative() -> Vec<String> {
    let mut phrases = DEFAULT_VISA_NEGATIVE_BASE
        .iter()
        .map(|phrase| (*phrase).to_owned())
        .collect::<Vec<_>>();
    let sponsorship = ["sponsorship", "visa sponsorship", "work visa sponsorship"];
    let any_sponsorship = [
        "sponsorship",
        "visa sponsorship",
        "work visa sponsorship",
        "company sponsorship",
        "employer sponsorship",
    ];
    let negators = [
        "not",
        "n't",
        "unable to",
        "not able to",
        "not currently able to",
        "not in a position to",
    ];
    for negator in negators {
        for verb in ["offer", "provide", "support"] {
            for object in sponsorship {
                phrases.push(format!("{negator} {verb} {object}"));
            }
        }
    }
    for negator in negators {
        for object in ["visa sponsorship", "work visa sponsorship"] {
            phrases.push(format!("{negator} include {object}"));
        }
    }
    for prefix in [
        "authorization that does not require",
        "authorization that doesn't require",
        "authorisation that does not require",
        "authorisation that doesn't require",
        "must not require",
        "must not now or in the future require",
    ] {
        for object in any_sponsorship {
            phrases.push(format!("{prefix} {object}"));
        }
    }
    for prefix in [
        "without requiring",
        "without needing",
        "without the need for",
    ] {
        for object in any_sponsorship {
            phrases.push(format!("{prefix} {object}"));
        }
    }
    phrases.extend(
        [
            "authorized in the united states without the need for new visa sponsorship",
            "without visa sponsorship",
            "not eligible for sponsorship",
            "not eligible for visa sponsorship",
            "ineligible for sponsorship",
            "ineligible for visa sponsorship",
            "sponsorship is not offered",
            "sponsorship not offered",
            "sponsorship is not provided",
            "sponsorship not provided",
            "sponsorship will not be offered",
            "sponsorship will not be provided",
            "sponsorship cannot be offered",
            "sponsorship cannot be provided",
            "sponsorship is not offer",
            "sponsorship and relocation support are not available",
            "sponsorship and relocation are not available",
            "n't sponsor",
            "will not sponsor",
            "not currently sponsor",
            "not currently able to sponsor",
            "not in a position to sponsor",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    let mut unique = Vec::with_capacity(phrases.len());
    for phrase in phrases {
        if !unique.contains(&phrase) {
            unique.push(phrase);
        }
    }
    unique
}

#[cfg(test)]
mod tests {
    use super::VisaFilter;
    use crate::profile;
    use serde_yaml_ng::Value as YamlValue;

    fn filter(source: &str) -> Option<VisaFilter> {
        let config = profile::parse_yaml(source).unwrap();
        let value = config
            .as_mapping()
            .unwrap()
            .get(YamlValue::String("visa_filter".to_owned()));
        VisaFilter::parse(value)
    }

    #[test]
    fn ac_226_visa_filter_matches_legacy_refusals() {
        let lenient = filter("visa_filter:\n  enabled: true\n").unwrap();
        let strict = filter("visa_filter:\n  enabled: true\n  require_mention: true\n").unwrap();

        let refusals = [
            "Visa sponsorship is not offered for this role.",
            "Visa sponsorship not offered for this role.",
            "Visa sponsorship is not provided for this role.",
            "Visa sponsorship will not be provided.",
            "We are unable to offer visa sponsorship for this role in any of the listed locations.",
            "You'll need the independent right to work in the UK, as we're unfortunately unable to provide sponsorship at this time.",
            "We are unable to provide work visa sponsorship for this position.",
            "We are unable to support visa sponsorship or transfers at this time.",
            "We are not able to offer visa sponsorship at this time.",
            "We are not in a position to offer visa sponsorship.",
            "We do not provide visa sponsorship.",
            "This role does not support visa sponsorship and candidates must have the right to work in the UK.",
            "We can't offer visa sponsorship.",
            "We can’t offer visa sponsorship.",
            "We don't sponsor visas.",
            "We won’t sponsor visas for this role.",
            "We will not sponsor visas for this role.",
            "Visa sponsorship: we are not currently able to sponsor visas for fellows.",
            "This position is not eligible for visa sponsorship.",
            "This role is not eligible for sponsorship.",
            "Applicants must have work authorization that does not require sponsorship from the company now or in the future.",
            "Work authorization that does not require company sponsorship now or in the future.",
            "You must hold work authorisation that doesn’t require sponsorship.",
            "Applicants must not require visa sponsorship now or in the future.",
            "Candidates must not now or in the future require sponsorship for employment.",
            "Applicants must be legally authorized to work in the United States without requiring visa sponsorship now or in the future.",
            "Applicants must be authorized to work without the need for visa sponsorship by the start date.",
            "Must be legally eligible to work in Canada without requiring company sponsorship.",
            "This position does not include visa sponsorship.",
            "You must be work authorized in the United States without the need for new visa sponsorship.",
            "As a result, visa sponsorship and relocation support are not available for this position.",
            "Visa Sponsorship is not offer for this position.",
        ];
        assert_eq!(refusals.len(), 32);
        for refusal in refusals {
            assert!(!lenient.keeps(Some(refusal), None), "lenient: {refusal}");
            assert!(!strict.keeps(Some(refusal), None), "strict: {refusal}");
        }

        let offers = [
            "We offer visa sponsorship for this role.",
            "We are happy to provide visa sponsorship and relocation support.",
            "Visa sponsorship is available for exceptional candidates.",
            "We will sponsor your visa.",
            "We offer visa sponsorship to candidates who need it and welcome those who do not require sponsorship.",
            "We sponsor Blue Card visas, and candidates who don't need sponsorship are just as welcome.",
            "This role is eligible for sponsorship.",
            "We can support visa sponsorship for candidates outside the EU, including the EU Blue Card.",
            "We sponsor H-1B transfers.",
            "Visa sponsorship: We do sponsor visas! However, we aren't able to successfully sponsor visas for every role and every candidate.",
            "We sponsor visas and welcome candidates who can work without needing new visa sponsorship.",
            "We sponsor visas and welcome candidates who can work without the need for new visa sponsorship.",
            "We offer visa sponsorship. The benefits package does not include sponsorship for conferences.",
            "Not sure whether you qualify? We provide visa sponsorship for every hire.",
        ];
        assert_eq!(offers.len(), 14);
        for offer in offers {
            assert!(lenient.keeps(Some(offer), None), "lenient: {offer}");
            assert!(strict.keeps(Some(offer), None), "strict: {offer}");
        }
        assert!(lenient.keeps(None, None));
        assert!(!strict.keeps(None, None));

        let negative = super::default_visa_negative();
        let unique = negative.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(negative.len(), unique.len());
        assert!(negative.iter().all(|keyword| {
            keyword == &keyword.to_lowercase()
                && keyword.trim() == keyword
                && !keyword.contains("  ")
                && !keyword.contains(['\u{2018}', '\u{2019}'])
        }));
        assert!(negative.iter().all(|negative| {
            !super::DEFAULT_VISA_POSITIVE
                .iter()
                .any(|positive| positive.contains(negative.as_str()))
        }));
    }

    #[test]
    fn ac_226_visa_filter_config_and_text_match_legacy() {
        assert!(filter("visa_filter: false\n").is_none());
        assert!(filter("visa_filter: 0\n").is_none());
        assert!(filter("visa_filter: ''\n").is_none());
        assert!(filter("visa_filter:\n  enabled: false\n").is_none());

        let custom = filter(
            "visa_filter:\n  enabled: 'false'\n  require_mention: true\n  positive: sponsor\n  negative: ['we don’t sponsor']\n",
        )
        .unwrap();
        assert!(custom.keeps(Some("We offer visa sponsorship."), None));
        assert!(custom.keeps(Some("General role."), Some("Sponsorship is available.")));
        assert!(!custom.keeps(Some("We don't sponsor visas."), None));
        assert!(!custom.keeps(Some("General role."), None));

        let empty_positive =
            filter("visa_filter:\n  require_mention: true\n  positive: []\n  negative: []\n")
                .unwrap();
        assert!(empty_positive.keeps(Some("Any nonempty text passes."), None));
        assert!(!empty_positive.keeps(Some("   "), None));

        let ignored_non_strings = filter(
            "visa_filter:\n  require_mention: true\n  positive: [42, null]\n  negative: [false]\n",
        )
        .unwrap();
        assert!(ignored_non_strings.keeps(Some("Any nonempty text passes."), None));
    }
}
