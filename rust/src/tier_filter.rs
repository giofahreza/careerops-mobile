use regex::{Regex, RegexBuilder};
use std::sync::LazyLock;

#[derive(Clone, Copy)]
enum MatchKind {
    Ordinary,
    Lead,
    Senior,
    Graduate,
}

struct TierMatcher {
    pattern: Regex,
    tier: &'static str,
    weight: u8,
    kind: MatchKind,
}

fn compile(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .expect("valid static tier matcher")
}

static MATCHERS: LazyLock<Vec<TierMatcher>> = LazyLock::new(|| {
    let b = r"(?-u:\b)";
    let e = r"(?-u:\b)";
    let mut result = Vec::new();
    let mut add = |pattern: String, tier, weight, kind| {
        result.push(TierMatcher {
            pattern: compile(&pattern),
            tier,
            weight,
            kind,
        });
    };

    for pattern in [
        format!(r"{b}chief{e}"),
        format!(r"{b}vp{e}"),
        format!(r"{b}vice\s+president{e}"),
        format!(r"{b}director{e}"),
        format!(r"{b}principal{e}"),
        format!(r"{b}staff{e}"),
    ] {
        add(pattern, "senior", 4, MatchKind::Ordinary);
    }
    add(format!(r"{b}lead{e}"), "senior", 4, MatchKind::Lead);
    add(format!(r"{b}senior{e}"), "senior", 4, MatchKind::Senior);
    for pattern in [
        format!(r"{b}sr{e}"),
        format!(r"{b}sr\."),
        format!(r"{b}head\s+of{e}"),
        format!(r"{b}[a-z]{{2,}}[\s-](iii|iv|v){e}"),
    ] {
        add(pattern, "senior", 4, MatchKind::Ordinary);
    }

    for pattern in [
        format!(r"{b}mid-level{e}"),
        format!(r"{b}mid{e}"),
        format!(r"{b}[a-z]{{2,}}[\s-](ii){e}"),
        format!(r"{b}(l4|l5){e}"),
    ] {
        add(pattern, "mid", 3, MatchKind::Ordinary);
    }

    for pattern in [
        format!(r"{b}entry-level{e}"),
        format!(r"{b}entry{e}"),
        format!(r"{b}associate{e}"),
        format!(r"{b}junior{e}"),
        format!(r"{b}[a-z]{{2,}}[\s-](i){e}"),
        format!(r"{b}(l1|l2){e}"),
    ] {
        add(pattern, "entry", 2, MatchKind::Ordinary);
    }

    for pattern in [
        format!(r"{b}internship{e}"),
        format!(r"{b}intern{e}"),
        format!(r"{b}trainee{e}"),
        format!(r"{b}co-op{e}"),
    ] {
        add(pattern, "intern", 1, MatchKind::Ordinary);
    }
    add(format!(r"{b}graduate{e}"), "intern", 1, MatchKind::Graduate);
    result
});

static LEAD_GENERATION: LazyLock<Regex> = LazyLock::new(|| compile(r"^[\s-]+generation(?-u:\b)"));
static LEAD_GEN: LazyLock<Regex> = LazyLock::new(|| compile(r"^[\s-]+gen(?-u:\b)"));
static LEAD_AI: LazyLock<Regex> = LazyLock::new(|| compile(r"^[\s-]*ai(?-u:\b)"));
static SENIOR_LIVING: LazyLock<Regex> = LazyLock::new(|| compile(r"^[\s-]+living(?-u:\b)"));
static PROGRAM_OR_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?-u:\b)(program|scheme)(?-u:\b)"));
static ASSOCIATE: LazyLock<Regex> = LazyLock::new(|| compile(r"(?-u:\b)associate(?-u:\b)"));
static JUNIOR_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    compile(r"(?-u:\b)(intern(ship)?|trainee|co-op|graduate|junior|entry(-level)?)(?-u:\b)")
});
static ASSOCIATE_SENIOR_NOUN: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^\s+(?:[a-z]+\s+){0,2}(director|vice\s+president|vp|principal|partner|chief|head\s+of|professor|dean|provost|chancellor|superintendent|general\s+counsel)(?-u:\b)",
    )
});
static PROGRAM_BRIDGE: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?-u:\b)(intern(ship)?|trainee|co-op|graduate|junior|entry(-level)?)\s+(program|scheme|talent|cohort)(?-u:\b)",
    )
});
static SENIOR_AFTER_BRIDGE: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?-u:\b)(chief|vp|vice\s+president|director|principal|staff|lead|senior|sr\.?|head\s+of|partner)(?-u:\b)",
    )
});

fn clean_title(title: &str) -> String {
    let mut cleaned = title.to_owned();
    for (pattern, replacement) in [
        (r"(?-u:\b)A\.I\.(?-u:\b)?", "AI"),
        (r"(?-u:\b)A\.I(?-u:\b)", "AI"),
        (r"(?-u:\b)A\.\s+I(?-u:\b)", "AI"),
        (r"(?-u:\b)I\.T\.(?-u:\b)?", "IT"),
        (r"(?-u:\b)I\.T(?-u:\b)", "IT"),
        (r"(?-u:\b)I\.\s+T(?-u:\b)", "IT"),
        (r"(?-u:\b)i/o(?-u:\b)", "IO"),
    ] {
        cleaned = compile(pattern)
            .replace_all(&cleaned, replacement)
            .into_owned();
    }
    cleaned
}

fn first_unblocked_match(matcher: &TierMatcher, title: &str) -> Option<usize> {
    if matches!(matcher.kind, MatchKind::Graduate) && !PROGRAM_OR_SCHEME.is_match(title) {
        return None;
    }
    for found in matcher.pattern.find_iter(title) {
        let suffix = &title[found.end()..];
        match matcher.kind {
            MatchKind::Lead => {
                if LEAD_GENERATION.is_match(suffix) {
                    continue;
                }
                if let Some(gen_match) = LEAD_GEN.find(suffix)
                    && !LEAD_AI.is_match(&suffix[gen_match.end()..])
                {
                    continue;
                }
            }
            MatchKind::Senior if SENIOR_LIVING.is_match(suffix) => continue,
            MatchKind::Ordinary | MatchKind::Senior | MatchKind::Graduate => {}
        }
        return Some(found.start());
    }
    None
}

fn is_senior_noun_after_bridge(text: &str) -> bool {
    SENIOR_AFTER_BRIDGE.find_iter(text).any(|found| {
        let noun = found.as_str().to_lowercase();
        let suffix = &text[found.end()..];
        if noun == "lead" {
            !LEAD_GENERATION.is_match(suffix)
                && LEAD_GEN
                    .find(suffix)
                    .is_none_or(|gen_match| LEAD_AI.is_match(&suffix[gen_match.end()..]))
        } else if noun == "senior" {
            !SENIOR_LIVING.is_match(suffix)
        } else {
            true
        }
    })
}

pub(crate) fn classify_tier(title: &str) -> &'static str {
    let title = clean_title(title);

    if let Some(associate) = ASSOCIATE.find(&title) {
        let junior_at = JUNIOR_MARKER.find(&title).map(|found| found.start());
        if junior_at.is_none_or(|junior| junior > associate.start()) {
            let after_associate = &title[associate.end()..];
            if ASSOCIATE_SENIOR_NOUN.is_match(after_associate) {
                return "senior";
            }
        }
    }

    if let Some(bridge) = PROGRAM_BRIDGE.find(&title) {
        let after_bridge = format!("{} {}", &title[..bridge.start()], &title[bridge.end()..]);
        if is_senior_noun_after_bridge(after_bridge.trim()) {
            return "senior";
        }
    }

    let mut best: Option<(usize, u8, &'static str)> = None;
    for matcher in MATCHERS.iter() {
        let Some(index) = first_unblocked_match(matcher, &title) else {
            continue;
        };
        if best.is_none_or(|(best_index, best_weight, _)| {
            index < best_index || (index == best_index && matcher.weight > best_weight)
        }) {
            best = Some((index, matcher.weight, matcher.tier));
        }
    }
    best.map_or("mid", |(_, _, tier)| tier)
}

#[cfg(test)]
mod tests {
    use super::classify_tier;

    #[test]
    fn ac_230_classify_tier_matches_legacy_vectors() {
        let cases = [
            ("Software Engineer Intern", "intern"),
            ("Junior Software Engineer", "entry"),
            ("Software Engineer I", "entry"),
            ("Software Engineer II", "mid"),
            ("Senior Software Engineer", "senior"),
            ("Staff Engineer", "senior"),
            ("Principal Engineer", "senior"),
            ("VP of Engineering", "senior"),
            ("Engineering Intern Program", "intern"),
            ("Software Engineer", "mid"),
            ("Senior Intern Coordinator", "senior"),
            ("Graduate Engineer", "mid"),
            ("Graduate Engineer Program", "intern"),
            ("A.I. Researcher", "mid"),
            ("I.T. Specialist II", "mid"),
            ("Intern - Office of the Chief Technology Officer", "intern"),
            (
                "Software Engineering Intern, Lead Generation Platform",
                "intern",
            ),
            ("Marketing Intern - Senior Living Community", "intern"),
            ("Summer Intern, Director of Product", "intern"),
            ("Graduate Trainee - Head of Retail Division", "intern"),
            ("Junior Developer - Team Lead Support", "entry"),
            ("Junior Staff Accountant", "entry"),
            ("Lead Software Engineer", "senior"),
            ("Director of Engineering, Junior Talent", "senior"),
            ("Senior Software Engineer III", "senior"),
            ("Engineer II - Senior Platform Group", "mid"),
            ("Associate Director, Data Science", "senior"),
            ("Associate Creative Director", "senior"),
            ("Associate Vice President, Technology", "senior"),
            ("Associate Principal Scientist", "senior"),
            ("Associate Chief Nursing Officer", "senior"),
            ("Associate Head of Product", "senior"),
            ("Associate Director", "senior"),
            ("Associate Software Engineer", "entry"),
            ("Associate Developer", "entry"),
            ("Intern Program Director", "senior"),
            ("Internship Program Director", "senior"),
            ("Graduate Program Director", "senior"),
            ("Graduate Scheme Lead", "senior"),
            ("Trainee Program Director", "senior"),
            ("Junior Talent Director", "senior"),
            ("Junior Talent Lead", "senior"),
            ("Entry-Level Program Director", "senior"),
            ("Intern Program Coordinator", "intern"),
            ("Graduate Scheme Analyst", "intern"),
            ("Trainee Program Engineer", "intern"),
            ("Associate Professor", "senior"),
            ("Associate Research Professor", "senior"),
            ("Associate Dean", "senior"),
            ("Associate Dean of Students", "senior"),
            ("Associate Provost", "senior"),
            ("Associate Chancellor", "senior"),
            ("Associate Vice Chancellor", "senior"),
            ("Associate Superintendent", "senior"),
            ("Associate General Counsel", "senior"),
            ("Associate Partner", "senior"),
            ("Associate Counsel", "entry"),
            ("Associate Attorney", "entry"),
            ("Associate Editor", "entry"),
            ("Associate Producer", "entry"),
            ("Associate Manager", "entry"),
            ("Associate Consultant", "entry"),
            ("Associate Rector", "entry"),
            ("Associate Registrar", "entry"),
            ("Intern, Associate Dean of Student Life", "intern"),
            ("Student Intern, Office of the Associate Provost", "intern"),
            (
                "Summer Intern, Associate Professor Research Group",
                "intern",
            ),
            ("Graduate Trainee, Office of the Associate Dean", "intern"),
            ("Entry-Level Associate, Dean of Admissions Office", "entry"),
            ("Junior Associate Professor Support Specialist", "entry"),
            ("Administrative Associate, Office of the Dean", "entry"),
            ("Program Associate, Office of the Provost", "entry"),
            ("Research Associate - Professor Smith Laboratory", "entry"),
            (
                "Postdoctoral Research Associate, Lab of Professor Jane Doe",
                "entry",
            ),
            ("Associate Consultant - Dean & Company", "entry"),
            ("Associate Attorney - Provost Umphrey Law Firm", "entry"),
            ("Associate Manager, Dean Foods", "entry"),
            ("Junior Associate, Dean Witter", "entry"),
            ("Associate Counsel, Office of the General Counsel", "entry"),
            ("Associate Counsel - Office of General Counsel", "entry"),
            ("Lead Generation Specialist", "mid"),
            ("Lead Gen Representative", "mid"),
            ("Lead-Generation Executive", "mid"),
            ("Senior Living Sales Counselor", "mid"),
            ("Intern Program, Lead Generation", "intern"),
            ("Senior Lead Generation Specialist", "senior"),
            ("Lead Generation Team Lead", "senior"),
            ("Senior Living Community Director", "senior"),
            ("Lead Generation Intern", "intern"),
            ("Lead Generalist", "senior"),
            ("Lead Gene Therapy Scientist", "senior"),
            ("Lead Gen AI Engineer", "senior"),
            ("Lead Gen-AI Engineer", "senior"),
            ("null", "mid"),
        ];
        for (title, expected) in cases {
            assert_eq!(classify_tier(title), expected, "title: {title}");
        }
    }
}
