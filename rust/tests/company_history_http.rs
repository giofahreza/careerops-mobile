use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{
    app_with_roots_and_file_overrides, data_root::DataRoots, origin_guard::AccessPolicy,
};
use chrono::{Days, Local};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

const STATES: &str = include_str!("../../career-ops-1.41.0/templates/states.yml");
const TRACKER_HEADER: &str = "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n";

struct Roots {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-company-history-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(data.join("data")).unwrap();
        fs::create_dir_all(code.join("templates")).unwrap();
        fs::write(code.join("templates/states.yml"), STATES).unwrap();
        fs::write(
            code.join("templates/benchmarks.yml"),
            "days_first_response:\n  range_days: [5, 10]\n",
        )
        .unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> axum::Router {
        app_with_roots_and_file_overrides(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            None,
            Some(self.data.join("portals.yml")),
        )
    }

    fn write_tracker(&self, rows: &[String]) {
        let mut text = TRACKER_HEADER.to_owned();
        for row in rows {
            text.push_str(row);
            text.push('\n');
        }
        fs::write(self.data.join("data/applications.md"), text).unwrap();
    }

    fn write_tracker_with_via(&self, rows: &[String]) {
        let mut text = "| # | Date | Company | Via | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|---|\n".to_owned();
        for row in rows {
            text.push_str(row);
            text.push('\n');
        }
        fs::write(self.data.join("data/applications.md"), text).unwrap();
    }

    fn write_followups(&self, text: &str) {
        fs::write(self.data.join("data/follow-ups.md"), text).unwrap();
    }

    fn write_scan_history(&self, text: &str) {
        fs::write(self.data.join("data/scan-history.tsv"), text).unwrap();
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn tracker_row(num: u64, date: &str, company: &str, status: &str, notes: &str) -> String {
    format!("| {num} | {date} | {company} | Engineer | 4/5 | {status} | — | — | {notes} |")
}

fn tracker_row_with_via(num: u64, date: &str, company: &str, via: &str, status: &str) -> String {
    format!("| {num} | {date} | {company} | {via} | Engineer | 4/5 | {status} | — | — | |")
}

async fn get(roots: &Roots, uri: &str) -> (u16, Value) {
    let response = roots
        .app()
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
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn ac_139_requires_and_sanitizes_the_company_query() {
    let roots = Roots::new();
    let (status, empty) = get(&roots, "/api/company-history").await;
    assert_eq!(status, 200);
    assert_eq!(
        empty,
        serde_json::json!({"available": false, "reason": "no-company", "card": null})
    );

    let (status, body) = get(&roots, "/api/company-history?company=%20A%0D%0A%00cme%20").await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["card"]["company"], "Acme");
    assert_eq!(body["card"]["responsiveness"]["label"], "no-history");
    assert_eq!(body["card"]["postingChurn"]["label"], "no-scan-data");
    assert_eq!(
        body["card"]["metadata"]["sources"],
        serde_json::json!({"tracker": false, "followups": false, "scanHistory": false, "statusLog": false})
    );

    let long_uri = format!(
        "/api/company-history?company={}{}",
        "A".repeat(119),
        "%F0%9F%9A%80"
    );
    let (_, truncated) = get(&roots, &long_uri).await;
    let truncated_name = truncated["card"]["company"].as_str().unwrap();
    assert_eq!(truncated_name.encode_utf16().count(), 120);
    assert!(truncated_name.ends_with('\u{fffd}'));
}

#[tokio::test]
async fn ac_140_joins_tracker_followups_and_applied_date_evidence() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let applied = today - Days::new(20);
    let tracker = today - Days::new(25);
    roots.write_tracker(&[
        tracker_row(
            7,
            &tracker.format("%Y-%m-%d").to_string(),
            "Acme",
            "Applied",
            &format!("Applied {}", applied.format("%Y-%m-%d")),
        ),
        tracker_row(
            8,
            &tracker.format("%Y-%m-%d").to_string(),
            "Other Co",
            "Rejected",
            "",
        ),
    ]);
    roots.write_followups(
        "| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n| 1 | 7 | 2026-01-02 | Acme | Engineer | Email | x@y.test | follow-up |\n",
    );

    let (status, body) = get(&roots, "/api/company-history?company=Acme").await;
    assert_eq!(status, 200);
    let card = &body["card"];
    assert_eq!(card["responsiveness"]["label"], "silent-on-you");
    let fact = &card["responsiveness"]["facts"][0];
    assert_eq!(fact["num"], 7);
    assert_eq!(fact["appliedDate"], applied.format("%Y-%m-%d").to_string());
    assert_eq!(fact["dateBasis"], "notes");
    assert_eq!(fact["silentDays"], 20);
    assert_eq!(fact["followupsSent"], 1);
    assert_eq!(fact["confidence"], "confirmed-by-followups");
    assert_eq!(fact["stale"], false);
    assert_eq!(fact["via"], Value::Null);
    assert!(fact["clearInstruction"].as_str().unwrap().contains("--on"));
    assert_eq!(card["responsiveness"]["medianResponseDays"], Value::Null);
    assert_eq!(
        card["metadata"]["sources"],
        serde_json::json!({"tracker": true, "followups": true, "scanHistory": false, "statusLog": false})
    );
}

#[tokio::test]
async fn ac_141_applied_silence_uses_benchmark_window_boundary_and_response_statuses() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let at_window = today - Days::new(20);
    let before_window = today - Days::new(19);
    let recent_rejection = today - Days::new(100);
    roots.write_tracker(&[
        tracker_row(
            1,
            &at_window.format("%Y-%m-%d").to_string(),
            "Window Co",
            "Applied",
            "",
        ),
        tracker_row(
            2,
            &before_window.format("%Y-%m-%d").to_string(),
            "Window Co",
            "Applied",
            "",
        ),
        tracker_row(
            3,
            &recent_rejection.format("%Y-%m-%d").to_string(),
            "Window Co",
            "Rejected",
            "",
        ),
    ]);
    let (status, body) = get(&roots, "/api/company-history?company=Window%20Co").await;
    assert_eq!(status, 200);
    let card = &body["card"];
    assert_eq!(card["responsiveness"]["label"], "mixed");
    let facts = card["responsiveness"]["facts"].as_array().unwrap();
    assert_eq!(facts.len(), 2);
    assert_eq!(facts[0]["num"], 1);
    assert_eq!(facts[0]["silentDays"], 20);
    assert_eq!(facts[0]["dateBasis"], "evaluation-date");
    assert_eq!(facts[1]["num"], 3);
    assert_eq!(facts[1]["outcome"], "Rejected");
    assert_eq!(facts[1]["note"], "a rejection is an answer");
}

#[tokio::test]
async fn ac_145_stale_facts_remain_visible_without_driving_the_label() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let old = today - Days::new(500);
    roots.write_tracker(&[tracker_row(
        1,
        &old.format("%Y-%m-%d").to_string(),
        "Old Co",
        "Applied",
        "",
    )]);
    let (status, body) = get(&roots, "/api/company-history?company=Old%20Co").await;
    assert_eq!(status, 200);
    let card = &body["card"];
    assert_eq!(card["responsiveness"]["label"], "no-history");
    assert_eq!(card["responsiveness"]["facts"][0]["stale"], true);
    assert_eq!(card["explanations"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn ac_142_detects_reposts_by_title_identity_source_and_distinct_urls() {
    let roots = Roots::new();
    roots.write_scan_history(&[
        "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation",
        "https://careers.acme.test/jobs/1\t2026-01-01\tats\tSenior Engineer Platform\tAcme\tadded\tRemote",
        "https://careers.acme.test/jobs/2\t2026-03-02\tats\tPlatform, Senior Engineer\tAcme\tadded\tRemote",
        "https://jobs.other.test/acme\t2026-03-03\tboard\tSenior Engineer Platform\tAcme\tadded\tRemote",
        "https://careers.acme.test/jobs/3\t2026-03-04\tats\tSenior Engineer Platform Berlin\tAcme\tadded\tBerlin",
        "https://careers.acme.test/jobs/2\t2026-03-10\tats\tSenior Engineer Platform\tAcme\tadded\tRemote",
    ]
    .join("\n"));
    let (status, body) = get(&roots, "/api/company-history?company=Acme").await;
    assert_eq!(status, 200);
    let churn = &body["card"]["postingChurn"];
    assert_eq!(churn["label"], "reposts-detected");
    let clusters = churn["clusters"].as_array().unwrap();
    assert_eq!(clusters.len(), 1);
    assert_eq!(clusters[0]["repostCount"], 2);
    assert_eq!(clusters[0]["daysSpan"], 60);
    assert_eq!(clusters[0]["lastSeen"], "2026-03-02");
    assert_eq!(clusters[0]["role"], "Platform, Senior Engineer");
}

#[tokio::test]
async fn ac_143_resolves_unique_corporate_variant_and_aggregator_configuration() {
    let roots = Roots::new();
    roots.write_tracker(&[tracker_row(1, "2020-01-01", "Acme Inc.", "Rejected", "")]);
    fs::write(
        roots.data.join("portals.yml"),
        "job_boards:\n  - name: Jobs Board\n    aggregator: true\n",
    )
    .unwrap();
    roots.write_scan_history(
        "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\nhttps://board.test/1\t2026-01-01\tboard\tEngineer\tJobs Board\tadded\tRemote\nhttps://board.test/2\t2026-02-01\tboard\tEngineer\tJobs Board\tadded\tRemote\n",
    );

    let (status, variant) = get(&roots, "/api/company-history?company=Acme").await;
    assert_eq!(status, 200);
    assert_eq!(variant["card"]["company"], "Acme Inc.");
    assert_eq!(
        variant["card"]["responsiveness"]["facts"][0]["outcome"],
        "Rejected"
    );

    let (status, aggregator) = get(&roots, "/api/company-history?company=Jobs%20Board").await;
    assert_eq!(status, 200);
    assert_eq!(
        aggregator["card"]["postingChurn"]["label"],
        "aggregator-not-evaluated"
    );
    assert!(
        aggregator["card"]["explanations"][0]
            .as_str()
            .unwrap()
            .contains("posting churn was not evaluated")
    );
}

#[tokio::test]
async fn ac_144_read_failures_use_legacy_unparseable_wrapper() {
    let roots = Roots::new();
    fs::create_dir(roots.data.join("data/scan-history.tsv")).unwrap();
    let (status, body) = get(&roots, "/api/company-history?company=Acme").await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        serde_json::json!({"available": false, "reason": "unparseable", "card": null})
    );
}

#[tokio::test]
async fn ac_146_cards_endpoint_returns_the_full_structured_report() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let old = today - Days::new(500);
    roots.write_tracker(&[
        tracker_row(
            1,
            &old.format("%Y-%m-%d").to_string(),
            "Old Co",
            "Applied",
            "",
        ),
        tracker_row(2, "2026-01-01", "!!!", "Rejected", ""),
    ]);
    roots.write_followups(
        "| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n| 1 | 1 | 2026-01-01 |  | Engineer | Email | x@y.test | no company |\n",
    );
    fs::write(
        roots.data.join("portals.yml"),
        "job_boards:\n  - name: Jobs Board\n    aggregator: true\n",
    )
    .unwrap();
    roots.write_scan_history(
        "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\nhttps://careers.scan.test/1\t2026-01-01\tats\tEngineer\tScan Co\tadded\tRemote\nhttps://careers.scan.test/2\t2026-02-01\tats\tEngineer\tScan Co\tadded\tRemote\nhttps://careers.invalid.test/1\t2026-01-01\tats\tEngineer\t!!!\tadded\tRemote\nhttps://careers.invalid.test/2\t2026-02-01\tats\tEngineer\t!!!\tadded\tRemote\n",
    );

    let (status, body) = get(&roots, "/api/company-history/cards").await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["reason"], Value::Null);
    let report = &body["report"];
    assert_eq!(report["metadata"]["companies"], 3);
    assert_eq!(report["metadata"]["aggregatorCompanies"], 1);
    assert_eq!(report["metadata"]["silenceWindowDays"], 20.0);
    assert_eq!(report["metadata"]["sources"]["tracker"], true);
    assert_eq!(report["metadata"]["sources"]["followups"], true);
    assert_eq!(report["metadata"]["sources"]["scanHistory"], true);
    assert_eq!(report["dataQuality"]["unjoinable"], 3);
    let cards = report["companies"].as_array().unwrap();
    assert_eq!(cards.len(), 3);
    assert_eq!(cards[0]["company"], "Jobs Board");
    assert_eq!(
        cards[0]["postingChurn"]["label"],
        "aggregator-not-evaluated"
    );
    assert_eq!(cards[1]["company"], "Old Co");
    assert_eq!(cards[1]["responsiveness"]["label"], "no-history");
    assert!(cards[1].get("metadata").is_none());
    assert_eq!(cards[2]["company"], "Scan Co");
    assert_eq!(cards[2]["postingChurn"]["label"], "reposts-detected");
    assert_eq!(report["hygiene"]["agedApplied"][0]["company"], "Old Co");
}

#[tokio::test]
async fn ac_147_report_options_override_silence_window_and_stale_labels() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let fifteen_days_ago = today - Days::new(15);
    let old = today - Days::new(500);
    roots.write_tracker(&[
        tracker_row(
            1,
            &fifteen_days_ago.format("%Y-%m-%d").to_string(),
            "Window Co",
            "Applied",
            "",
        ),
        tracker_row(
            2,
            &old.format("%Y-%m-%d").to_string(),
            "Old Co",
            "Applied",
            "",
        ),
    ]);

    let (status, default_window) = get(&roots, "/api/company-history?company=Window%20Co").await;
    assert_eq!(status, 200);
    assert_eq!(
        default_window["card"]["responsiveness"]["label"],
        "no-history"
    );
    let (status, short_window) = get(
        &roots,
        "/api/company-history?company=Window%20Co&silenceWindowDays=10",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        short_window["card"]["responsiveness"]["label"],
        "silent-on-you"
    );

    let (status, default_stale) = get(&roots, "/api/company-history?company=Old%20Co").await;
    assert_eq!(status, 200);
    assert_eq!(
        default_stale["card"]["responsiveness"]["label"],
        "no-history"
    );
    let (status, include_stale) = get(
        &roots,
        "/api/company-history?company=Old%20Co&includeStale=true",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        include_stale["card"]["responsiveness"]["label"],
        "silent-on-you"
    );

    let (status, invalid) = get(&roots, "/api/company-history/cards?silenceWindowDays=0").await;
    assert_eq!(status, 400);
    assert_eq!(
        invalid["error"],
        "silenceWindowDays must be a positive integer"
    );
}

#[tokio::test]
async fn ac_148_signal_endpoint_emits_privacy_limited_schema_v1_records() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let first = today - Days::new(40);
    let latest = today - Days::new(35);
    roots.write_tracker_with_via(&[
        tracker_row_with_via(
            1,
            &first.format("%Y-%m-%d").to_string(),
            "Signal Co",
            "Agency",
            "Applied",
        ),
        tracker_row_with_via(
            2,
            &latest.format("%Y-%m-%d").to_string(),
            "Signal Co",
            "—",
            "Applied",
        ),
    ]);
    fs::create_dir_all(roots.data.join("config")).unwrap();
    fs::write(
        roots.data.join("config/profile.yml"),
        "location:\n  country: Canada\n",
    )
    .unwrap();

    let (status, body) = get(&roots, "/api/company-history/signals").await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["warnings"], serde_json::json!([]));
    let records = body["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["schemaVersion"], 1);
    assert_eq!(record["companyKey"], "signal co");
    assert_eq!(record["region"], "north-america/canada");
    assert_eq!(record["signalType"], "no-response-friction");
    assert_eq!(record["detail"], Value::Null);
    assert_eq!(record["severity"], "pattern");
    assert_eq!(record["sourceDetector"], "company-history");
    assert_eq!(record["observedAt"], latest.format("%Y-%m").to_string());
    assert_eq!(
        record["emittedBy"],
        format!("career-ops v{}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(record["postingChannel"], "direct-employer");
    assert!(
        record["sourceHash"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(record.get("candidate").is_none());
    assert!(record.get("notes").is_none());
}

#[tokio::test]
async fn ac_149_signal_endpoint_omits_records_when_region_is_unavailable() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let applied = today - Days::new(40);
    roots.write_tracker(&[tracker_row(
        1,
        &applied.format("%Y-%m-%d").to_string(),
        "Signal Co",
        "Applied",
        "",
    )]);

    let (status, body) = get(&roots, "/api/company-history/signals").await;
    assert_eq!(status, 200);
    assert_eq!(body["records"], serde_json::json!([]));
    assert_eq!(body["warnings"].as_array().unwrap().len(), 1);
    assert!(body["warnings"][0].as_str().unwrap().contains("signal co"));
}

#[tokio::test]
async fn ac_153_company_history_accepts_source_overrides_confined_to_data_root() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let applied = today - Days::new(30);
    roots.write_tracker(&[tracker_row(
        9,
        &applied.format("%Y-%m-%d").to_string(),
        "Override Co",
        "Applied",
        "",
    )]);
    fs::write(
        roots.data.join("data/follow-ups-alt.md"),
        "| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n| 1 | 9 | 2026-01-02 | Override Co | Engineer | Email | x@y.test | follow-up |\n",
    )
    .unwrap();
    fs::write(
        roots.data.join("data/scan-history-alt.tsv"),
        "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\nhttps://careers.override.test/1\t2026-01-01\tats\tSenior Engineer Platform\tOverride Co\tadded\tRemote\nhttps://careers.override.test/2\t2026-02-01\tats\tPlatform, Senior Engineer\tOverride Co\tadded\tRemote\n",
    )
    .unwrap();
    let followups_path = url::form_urlencoded::byte_serialize(
        roots
            .data
            .join("data/follow-ups-alt.md")
            .to_string_lossy()
            .as_bytes(),
    )
    .collect::<String>();

    let (status, body) = get(
        &roots,
        &format!("/api/company-history?company=Override%20Co&followupsPath={followups_path}&scanHistoryPath=data%2Fscan-history-alt.tsv"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["card"]["metadata"]["sources"]["followups"], true);
    assert_eq!(body["card"]["metadata"]["sources"]["scanHistory"], true);
    assert_eq!(
        body["card"]["responsiveness"]["facts"][0]["followupsSent"],
        1
    );
    assert_eq!(body["card"]["postingChurn"]["label"], "reposts-detected");

    let (status, cards) = get(
        &roots,
        "/api/company-history/cards?followupsPath=data%2Ffollow-ups-alt.md&scanHistoryPath=data%2Fscan-history-alt.tsv",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(cards["report"]["metadata"]["sources"]["followups"], true);
    assert_eq!(cards["report"]["metadata"]["sources"]["scanHistory"], true);

    let (status, signals) = get(
        &roots,
        "/api/company-history/signals?followupsPath=data%2Ffollow-ups-alt.md&scanHistoryPath=data%2Fscan-history-alt.tsv",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(signals["available"], true);
}

#[tokio::test]
async fn ac_154_company_history_source_overrides_reject_missing_and_outside_files() {
    let roots = Roots::new();
    let outside = roots.base.join("outside.tsv");
    fs::write(&outside, "outside the selected data root").unwrap();
    let outside_encoded =
        url::form_urlencoded::byte_serialize(outside.to_string_lossy().as_bytes())
            .collect::<String>();

    let requests = [
        (
            "/api/company-history?company=Acme&scanHistoryPath=data%2Fmissing.tsv".to_owned(),
            "scanHistoryPath",
        ),
        (
            "/api/company-history?company=Acme&scanHistoryPath=data".to_owned(),
            "scanHistoryPath",
        ),
        (
            "/api/company-history/cards?followupsPath=..%2Foutside.tsv".to_owned(),
            "followupsPath",
        ),
        (
            format!("/api/company-history/signals?scanHistoryPath={outside_encoded}"),
            "scanHistoryPath",
        ),
    ];
    for (uri, field) in requests {
        let (status, body) = get(&roots, &uri).await;
        assert_eq!(status, 400, "{uri}");
        assert!(body["error"].as_str().unwrap().contains(field), "{uri}");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        symlink(&outside, roots.data.join("data/outside-link.tsv")).unwrap();
        let (status, body) = get(
            &roots,
            "/api/company-history?company=Acme&scanHistoryPath=data%2Foutside-link.tsv",
        )
        .await;
        assert_eq!(status, 400);
        assert!(body["error"].as_str().unwrap().contains("scanHistoryPath"));
    }
}
