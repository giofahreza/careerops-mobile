use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
static REQUEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvRestore {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvRestore {
    fn set(key: &'static str, value: &Path) -> Self {
        let previous = std::env::var_os(key);
        // The patterns test binary serializes all route calls while this
        // process-wide override is set.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        if let Some(value) = self.previous.as_ref() {
            unsafe { std::env::set_var(self.key, value) };
        } else {
            unsafe { std::env::remove_var(self.key) };
        }
    }
}

struct Root {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("career-ops-patterns-{}-{id}", std::process::id()));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn write(&self, relative: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.data.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    async fn get(&self) -> (u16, Value) {
        self.get_uri("/api/patterns").await
    }

    async fn get_uri(&self, uri: &str) -> (u16, Value) {
        let _lock = REQUEST_LOCK.lock().await;
        self.get_uri_unlocked(uri).await
    }

    async fn get_unlocked(&self) -> (u16, Value) {
        self.get_uri_unlocked("/api/patterns").await
    }

    async fn get_uri_unlocked(&self, uri: &str) -> (u16, Value) {
        let response = app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
        )
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    fn write_tracker(&self, rows: &[String]) -> PathBuf {
        self.write(
            "data/applications.md",
            format!(
                "# Applications Tracker\n\n| # | Date | Company | Via | Role | Location | Score | Status | PDF | Report | Notes | URL | Apply Link | Follow-up |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n{}\n",
                rows.join("\n")
            ),
        )
    }

    fn write_report(&self, number: usize, body: &str) -> String {
        let name = format!("reports/{number:03}-co{number}-2026-01-01.md");
        self.write(&name, body);
        format!("[report](../{name})")
    }

    fn row(
        number: usize,
        date: &str,
        family: &str,
        status: &str,
        via: &str,
        report: &str,
        notes: &str,
    ) -> String {
        format!(
            "| {number} | {date} | Co{number} | {via} | {family} | Remote | 4.0/5 | {status} | - | {report} | {notes} | - | - | - |"
        )
    }

    fn report_body(
        archetype: &str,
        team_size: &str,
        remote: &str,
        extra_machine: &str,
        gaps: &str,
    ) -> String {
        format!(
            "# Evaluation\n\n## Machine Summary\n\n```yaml\ncompany: Example\nrole: Data Engineer\nscore: 4.2\narchetype: {archetype:?}\nteam_size: {team_size:?}\n{extra_machine}```\n\n## A) Role Summary\n\n| Dimension | Detail |\n|---|---|\n| Team size | {team_size} |\n| Remote | {remote} |\n\n## Gaps\n\n| Gap | Severity | Mitigation |\n|---|---|---|\n{gaps}\n"
        )
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[tokio::test]
async fn ac_263_returns_empty_and_under_threshold_results() {
    let root = Root::new();
    let (status, empty) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(empty["available"], true);
    assert_eq!(
        empty["patterns"],
        json!({
            "error": "No applications found in tracker.",
            "noData": true
        })
    );

    let rows = (1..=4)
        .map(|number| {
            Root::row(
                number,
                "2026-01-01",
                "Engineer",
                if number == 1 { "Applied" } else { "aplicado" },
                "—",
                "—",
                "",
            )
        })
        .chain(std::iter::once(Root::row(
            5,
            "2026-01-01",
            "Engineer",
            "SKIP",
            "—",
            "—",
            "",
        )))
        .collect::<Vec<_>>();
    root.write_tracker(&rows);
    let (status, body) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["patterns"]["current"], 4);
    assert_eq!(body["patterns"]["threshold"], 5);
    assert_eq!(
        body["patterns"]["error"],
        "Not enough data: 4/5 applications sent. Keep applying and come back later."
    );
}

#[tokio::test]
async fn ac_264_returns_full_default_analysis_contract() {
    let root = Root::new();
    let mut rows = Vec::new();
    for number in 1..=40 {
        let family = if number <= 20 {
            "Learning and development"
        } else {
            "Data and reporting"
        };
        let status = if number <= 10 { "Interview" } else { "Applied" };
        let remote = if number <= 8 { "Recruiter One" } else { "—" };
        let report = root.write_report(
            number,
            &Root::report_body(family, "30 people", "Worldwide remote", "", ""),
        );
        rows.push(Root::row(
            number,
            &format!("2026-02-{:02}", (number - 1) % 28 + 1),
            "Engineer",
            status,
            remote,
            &report,
            "",
        ));
    }
    root.write_tracker(&rows);

    let (status, envelope) = root.get().await;
    let patterns = &envelope["patterns"];
    assert_eq!(status, 200);
    assert_eq!(envelope["available"], true);
    assert_eq!(patterns["metadata"]["total"], 40);
    assert_eq!(patterns["metadata"]["byOutcome"]["positive"], 10);
    assert_eq!(patterns["metadata"]["byOutcome"]["awaiting"], 30);
    assert_eq!(patterns["metadata"]["outcomeRates"]["submitted"], 40);
    assert_eq!(patterns["metadata"]["outcomeRates"]["conversionRate"], 25);
    assert_eq!(patterns["roleFamilyInterviewRate"]["minFamilyN"], 20);
    assert_eq!(
        patterns["roleFamilyInterviewRate"]["overall"]["applied"],
        40
    );
    assert_eq!(
        patterns["roleFamilyInterviewRate"]["overall"]["interviews"],
        10
    );
    assert_eq!(
        patterns["roleFamilyInterviewRate"]["suggestions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(patterns["vendorAnalysis"]["minSampleForClaim"], 8);
    assert_eq!(patterns["vendorAnalysis"]["submitted"], 40);
    assert_eq!(patterns["viaChannelAnalysis"]["agencySubmitted"], 8);
    assert_eq!(patterns["companySizeBreakdown"][0]["size"], "startup");
    assert_eq!(patterns["remotePolicy"][0]["policy"], "global remote");
    for key in [
        "funnel",
        "scoreComparison",
        "archetypeBreakdown",
        "roleFamilyInterviewRate",
        "blockerAnalysis",
        "remotePolicy",
        "companySizeBreakdown",
        "vendorAnalysis",
        "viaChannelAnalysis",
        "scoreThreshold",
        "techStackGaps",
        "discardReasonStats",
        "predictedDiscardReasonStats",
        "predictedDiscardReasonOther",
        "predictedDiscardReasonBase",
        "discardReasonCoverage",
        "discardReasonBase",
        "blockerBase",
        "recommendations",
    ] {
        assert!(patterns.get(key).is_some(), "missing result field {key}");
    }
}

#[tokio::test]
async fn ac_265_enriches_confined_reports_and_status_history() {
    let root = Root::new();
    let outside = root.base.join("outside.md");
    fs::write(
        &outside,
        Root::report_body("Escaped", "9000", "US-only", "", ""),
    )
    .unwrap();
    fs::create_dir_all(root.data.join("reports")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, root.data.join("reports/escaped.md")).unwrap();

    let localized = Root::report_body(
        "Learning and development",
        "Not disclosed, small team",
        "全球远程",
        "",
        "",
    )
    .replace("| Remote |", "| 工作模式 |")
    .replace("| Team size |", "| 团队规模 |");
    let valid_report = root.write_report(1, &localized);
    let rows = (1..=5)
        .map(|number| {
            let report = if number == 1 {
                valid_report.clone()
            } else if number == 2 {
                "[escape](../reports/escaped.md)".to_owned()
            } else if number == 3 {
                "[traversal](../../outside.md)".to_owned()
            } else {
                "—".to_owned()
            };
            Root::row(
                number,
                "2026-01-01",
                "Engineer",
                if number == 1 { "Rejected" } else { "Applied" },
                "—",
                &report,
                "",
            )
        })
        .collect::<Vec<_>>();
    let tracker = root.write_tracker(&rows);
    let tracker_bytes = fs::read(&tracker).unwrap();
    let report_bytes = fs::read(root.data.join("reports/001-co1-2026-01-01.md")).unwrap();
    root.write(
        "data/status-log.tsv",
        "1\t2026-01-02\tApplied\tInterview\tfixture\n",
    );

    let (status, envelope) = root.get().await;
    let patterns = &envelope["patterns"];
    assert_eq!(status, 200);
    assert_eq!(envelope["available"], true);
    assert_eq!(patterns["metadata"]["total"], 5);
    assert_eq!(patterns["roleFamilyInterviewRate"]["basis"], "ledger");
    assert_eq!(
        patterns["roleFamilyInterviewRate"]["overall"]["interviews"],
        1
    );
    assert_eq!(
        patterns["remotePolicy"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["policy"] == "global remote")
            .unwrap()["total"],
        1
    );
    assert_eq!(
        patterns["companySizeBreakdown"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["size"] == "startup")
            .unwrap()["total"],
        1
    );
    assert_eq!(
        patterns["archetypeBreakdown"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["archetype"] == "Learning and development")
            .unwrap()["total"],
        1
    );
    assert_eq!(
        patterns["archetypeBreakdown"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["archetype"] == "Unknown")
            .unwrap()["total"],
        4
    );
    assert_eq!(fs::read(tracker).unwrap(), tracker_bytes);
    assert_eq!(
        fs::read(root.data.join("reports/001-co1-2026-01-01.md")).unwrap(),
        report_bytes
    );
}

#[tokio::test]
async fn ac_265_resolves_external_tracker_workspace_and_relative_report() {
    let root = Root::new();
    let workspace = root.base.join("external-workspace");
    fs::create_dir_all(workspace.join("data")).unwrap();
    fs::create_dir_all(workspace.join("reports")).unwrap();
    fs::write(
        workspace.join("reports/001-external.md"),
        Root::report_body("External workspace archetype", "30", "remote", "", ""),
    )
    .unwrap();
    let rows = (1..=5)
        .map(|number| {
            Root::row(
                number,
                "2026-01-01",
                "Engineer",
                "Applied",
                "—",
                if number == 1 {
                    "[external](../reports/001-external.md)"
                } else {
                    "—"
                },
                "",
            )
        })
        .collect::<Vec<_>>();
    fs::write(
        workspace.join("data/applications.md"),
        format!(
            "# Applications Tracker\n\n| # | Date | Company | Via | Role | Location | Score | Status | PDF | Report | Notes | URL | Apply Link | Follow-up |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n{}\n",
            rows.join("\n")
        ),
    )
    .unwrap();

    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::set(
        "CAREER_OPS_TRACKER",
        &workspace.join("data/applications.md"),
    );
    let (status, envelope) = root.get_unlocked().await;
    assert_eq!(status, 200);
    assert_eq!(envelope["available"], true);
    assert_eq!(envelope["patterns"]["metadata"]["total"], 5);
    assert!(
        envelope["patterns"]["archetypeBreakdown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["archetype"] == "External workspace archetype")
    );
}

#[tokio::test]
async fn ac_265_resolves_absolute_looking_report_links_like_tracker_relative_links() {
    let root = Root::new();
    root.write(
        "reports/absolute-report.md",
        Root::report_body("Absolute link archetype", "30", "remote", "", ""),
    );
    let rows = (1..=5)
        .map(|number| {
            Root::row(
                number,
                "2026-01-01",
                "Engineer",
                "Applied",
                "—",
                if number == 1 {
                    "[report](/reports/absolute-report.md)"
                } else {
                    "—"
                },
                "",
            )
        })
        .collect::<Vec<_>>();
    root.write_tracker(&rows);

    let (status, envelope) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(envelope["available"], true);
    assert_eq!(
        envelope["patterns"]["archetypeBreakdown"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["archetype"] == "Absolute link archetype")
            .unwrap()["total"],
        1
    );
}

#[tokio::test]
async fn ac_265_normalizes_tracker_numbers_for_role_family_history() {
    let root = Root::new();
    let mut rows = vec![
        Root::row(
            1,
            "2026-01-01",
            "Software Engineer",
            "Applied",
            "—",
            "—",
            "",
        )
        .replace("| 1 |", "| 0001 |"),
    ];
    rows.extend((1..=4).map(|number| {
        Root::row(
            number,
            "2026-01-01",
            "Software Engineer",
            "Applied",
            "—",
            "—",
            "",
        )
    }));
    root.write_tracker(&rows);

    let (status, envelope) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(envelope["patterns"]["metadata"]["total"], 5);
    assert_eq!(
        envelope["patterns"]["roleFamilyInterviewRate"]["overall"]["applied"],
        4
    );
}

#[tokio::test]
async fn ac_266_preserves_classifier_edge_cases() {
    let root = Root::new();
    let report_content = Root::report_body(
        "AI Platform / LLMOps",
        "~120 employees, Series B",
        "Fully remote, hiring worldwide",
        "hard_stops:\n  - Must spend the rest of the week on-site\n  - Requires Go-based microservices experience\n",
        "| Must spend the rest of the week on-site | hard stop | None |\n| Requires Go-based microservices experience | hard stop | None |",
    )
    .replace("# Evaluation\n", "# Evaluation\n\nURL: https://boards.greenhouse.io/acme/jobs/1\n");
    let report = root.write_report(1, &report_content);
    let mut rows = vec![Root::row(
        1,
        "2026-01-01",
        "Engineer",
        "Rejected",
        "Hays",
        &report,
        "DISCARD: geo_restriction, SKIP: salary too low",
    )];
    rows.extend(
        (2..=5)
            .map(|number| Root::row(number, "2026-01-01", "Engineer", "Applied", "Hays", "—", "")),
    );
    root.write_tracker(&rows);

    let (status, envelope) = root.get().await;
    let patterns = &envelope["patterns"];
    assert_eq!(status, 200);
    assert_eq!(envelope["available"], true);
    assert!(
        patterns["companySizeBreakdown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["size"] == "scaleup")
    );
    assert!(
        patterns["remotePolicy"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["policy"] == "global remote")
    );
    assert_eq!(
        patterns["blockerAnalysis"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["blocker"] == "onsite-requirement")
            .unwrap()["frequency"],
        1
    );
    assert_eq!(
        patterns["blockerAnalysis"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["blocker"] == "stack-mismatch")
            .unwrap()["frequency"],
        1
    );
    assert!(
        patterns["techStackGaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["skill"] == "Go")
    );
    assert!(
        patterns["discardReasonStats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["reason"] == "geo_restriction")
    );
    assert_eq!(patterns["vendorAnalysis"]["identified"], 1);
    assert_eq!(patterns["viaChannelAnalysis"]["agencySubmitted"], 5);
    assert_eq!(
        patterns["viaChannelAnalysis"]["directAdvanceRate"],
        Value::Null
    );
}

#[tokio::test]
async fn ac_267_reports_prediction_coverage_and_unknown_reasons() {
    let root = Root::new();
    let mut rows = Vec::new();
    for number in 1..=5 {
        let machine = match number {
            1 => {
                "discard_reasons:\n  - \"geo_restriction: relocation required\"\n  - geo_restriction\n"
            }
            2 => "discard_reasons: Visa\n",
            3 => "discard_reasons: []\n",
            _ => "",
        };
        let extra = if machine.is_empty() {
            String::new()
        } else {
            machine.to_owned()
        };
        let report = root.write_report(
            number,
            &Root::report_body("Engineer", "30", "Remote", &extra, ""),
        );
        rows.push(Root::row(
            number,
            "2026-01-01",
            "Engineer",
            if number <= 2 { "Rejected" } else { "Applied" },
            "—",
            &report,
            if number == 1 {
                "DISCARD: geo_restriction"
            } else {
                ""
            },
        ));
    }
    root.write_tracker(&rows);

    let (status, envelope) = root.get().await;
    let patterns = &envelope["patterns"];
    assert_eq!(status, 200);
    assert_eq!(patterns["predictedDiscardReasonBase"], 3);
    assert_eq!(
        patterns["predictedDiscardReasonStats"],
        json!([
            {"reason":"geo_restriction", "frequency":1, "percentage":33}
        ])
    );
    assert_eq!(patterns["predictedDiscardReasonOther"]["entries"], 1);
    assert_eq!(
        patterns["predictedDiscardReasonOther"]["reasons"],
        json!([
            {"reason":"visa", "frequency":1}
        ])
    );
    assert_eq!(
        patterns["discardReasonCoverage"]["entriesWithPredictionData"],
        3
    );
    assert_eq!(
        patterns["discardReasonCoverage"]["entriesWithBothSources"],
        1
    );
}

#[tokio::test]
async fn ac_268_fails_closed_and_keeps_inputs_read_only() {
    let root = Root::new();
    fs::create_dir_all(root.data.join("data/applications.md")).unwrap();
    let (status, envelope) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(envelope, json!({"available":false, "patterns":null}));
    assert!(root.data.join("data/applications.md").is_dir());

    let report_root = Root::new();
    fs::create_dir_all(report_root.data.join("reports/not-a-file.md")).unwrap();
    let rows = (1..=5)
        .map(|number| {
            Root::row(
                number,
                "2026-01-01",
                "Engineer",
                "Applied",
                "—",
                if number == 1 {
                    "[directory](../reports/not-a-file.md)"
                } else {
                    "—"
                },
                "",
            )
        })
        .collect::<Vec<_>>();
    let tracker = report_root.write_tracker(&rows);
    let original = fs::read(&tracker).unwrap();
    let (status, envelope) = report_root.get().await;
    assert_eq!(status, 200);
    assert_eq!(envelope, json!({"available":false, "patterns":null}));
    assert_eq!(fs::read(tracker).unwrap(), original);
}

#[tokio::test]
async fn ac_269_exposes_cli_threshold_options_over_http() {
    let root = Root::new();
    root.write_tracker(&[Root::row(
        1,
        "2026-01-01",
        "Software Engineer",
        "Applied",
        "Hays",
        "—",
        "",
    )]);

    let (status, defaults) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(defaults["patterns"]["current"], 1);
    assert_eq!(defaults["patterns"]["threshold"], 5);

    let (status, custom) = root
        .get_uri("/api/patterns?minThreshold=1&minVendorN=11&minFamilyN=2")
        .await;
    assert_eq!(status, 200);
    assert_eq!(custom["available"], true);
    assert!(custom["patterns"]["metadata"].is_object());
    assert_eq!(
        custom["patterns"]["vendorAnalysis"]["minSampleForClaim"],
        11
    );
    assert_eq!(
        custom["patterns"]["viaChannelAnalysis"]["minSampleForClaim"],
        11
    );
    assert!(
        !custom["patterns"]["viaChannelAnalysis"]["breakdown"][0]["sufficientSample"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(
        custom["patterns"]["roleFamilyInterviewRate"]["minFamilyN"],
        2
    );
    assert!(
        !custom["patterns"]["roleFamilyInterviewRate"]["families"][0]["sufficientSample"]
            .as_bool()
            .unwrap()
    );

    for query in [
        "minThreshold=nope",
        "minVendorN=0",
        "minFamilyN=9007199254740992",
        "minFamilyN=1&minFamilyN=2",
    ] {
        let (status, error) = root.get_uri(&format!("/api/patterns?{query}")).await;
        assert_eq!(status, 400, "query {query}");
        assert!(error["error"].as_str().is_some(), "query {query}");
    }

    let (status, zero_floor) = root
        .get_uri("/api/patterns?minThreshold=0&minVendorN=1&minFamilyN=1")
        .await;
    assert_eq!(status, 200);
    assert!(zero_floor["patterns"]["metadata"].is_object());
    assert!(
        zero_floor["patterns"]["viaChannelAnalysis"]["breakdown"][0]["sufficientSample"]
            .as_bool()
            .unwrap()
    );
    assert!(
        zero_floor["patterns"]["roleFamilyInterviewRate"]["families"][0]["sufficientSample"]
            .as_bool()
            .unwrap()
    );
}
