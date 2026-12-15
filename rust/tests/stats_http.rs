use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::to_bytes, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use chrono::{Duration, SecondsFormat, Utc};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("career-ops-stats-{}-{id}", std::process::id()));
        let data = path.join("data-root");
        let code = path.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { data, code }
    }

    fn write(&self, relative: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.data.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    async fn get(&self, uri: &str) -> (u16, Value) {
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
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        if let Some(parent) = self.data.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }
}

fn tracker_header() -> &'static str {
    "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|------|---------|------|-------|--------|-----|--------|-------|\n"
}

#[tokio::test]
async fn ac_178_reports_source_presence_and_missing_sections() {
    let root = Root::new();
    let (status, body) = root.get("/api/stats").await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["stats"]["tracker"], Value::Null);
    assert_eq!(body["stats"]["funnel"], Value::Null);
    assert_eq!(body["stats"]["scan"], Value::Null);
    assert_eq!(body["stats"]["portals"], Value::Null);
    assert_eq!(body["stats"]["followups"], Value::Null);
    assert_eq!(body["stats"]["runs"], Value::Null);
    assert_eq!(
        body["stats"]["metadata"]["sources"],
        json!({
            "tracker": false,
            "scanHistory": false,
            "followups": false,
            "portals": false,
            "scanRuns": false,
            "portalHealth": false,
            "statusLog": false
        })
    );
    assert!(
        body["stats"]["metadata"]["generatedAt"]
            .as_str()
            .unwrap()
            .starts_with("20")
    );

    let (status, pruned) = root.get("/api/stats?prune=1").await;
    assert_eq!(status, 200);
    assert_eq!(pruned["stats"]["portalRecommendations"], Value::Null);
    assert!(
        pruned["stats"]
            .as_object()
            .unwrap()
            .contains_key("portalRecommendations")
    );

    root.write("data/applications.md", "");
    root.write("data/scan-history.tsv", "");
    let (status, body) = root.get("/api/stats").await;
    assert_eq!(status, 200);
    assert_eq!(body["stats"]["metadata"]["sources"]["tracker"], false);
    assert_eq!(body["stats"]["metadata"]["sources"]["scanHistory"], false);
    assert_eq!(body["stats"]["tracker"], Value::Null);
    assert_eq!(body["stats"]["scan"], Value::Null);
}

#[tokio::test]
async fn ac_179_rolls_up_tracker_and_ledger_history() {
    let root = Root::new();
    root.write(
        "data/applications.md",
        format!(
            "{}| 1 | 2026-12-01 | Acme | Engineer | **4.5/5** | Rejected | ✅ | [1](reports/001.md) | Applied: 2026-12-01 |\r\n| 2 | 2026-12-01 | Beta | Analyst | 4/5 | Applied | ✅ | — | note |\r\n| 3 | 2026-12-01 | Skip Co | Designer | 4/5 | SKIP | ❌ | — | note |\r\n| 4 | 2026-12-01 | Gamma | PM | 3/5 | Hired | ❌ | — | note |\r\n",
            tracker_header()
        ),
    );
    root.write(
        "data/status-log.tsv",
        "1\t2026-12-02\tApplied\tInterview\tset-status\t\n1\t2026-12-03\tInterview\tRejected\tset-status\t\n3\t2026-12-02\tInterview\tSKIP\tset-status\t\nmalformed\n",
    );
    root.write(
        "data/follow-ups.md",
        "| # | App | Date | Company | Role | Channel | Contact | Notes |\n|---|-----|------|---------|------|---------|---------|-------|\n| 1 | 2 | 2026-12-02 | Beta | Analyst | Email | jane | first |\n| 2 | 2 | 2026-12-04 | Beta | Analyst | Email | jane | second |\n",
    );

    let (status, body) = root.get("/api/stats").await;

    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    let stats = &body["stats"];
    assert_eq!(stats["tracker"]["total"], 4);
    assert_eq!(stats["tracker"]["byStatus"]["Rejected"], 1);
    assert_eq!(stats["tracker"]["byStatus"]["Applied"], 1);
    assert_eq!(stats["tracker"]["byStatus"]["SKIP"], 1);
    assert_eq!(stats["tracker"]["byStatus"]["Hired"], 1);
    assert_eq!(stats["tracker"]["avgScore"], 3.9);
    assert_eq!(stats["tracker"]["avgScoreApplied"], 3.8);
    assert_eq!(stats["tracker"]["topScore"], 4.5);
    assert_eq!(stats["tracker"]["pdfPct"], 50.0);
    assert_eq!(stats["tracker"]["reportPct"], 25.0);
    assert_eq!(stats["tracker"]["activeApps"], 1);
    assert_eq!(stats["tracker"]["activeAppsLive"], 0);
    assert_eq!(stats["tracker"]["activeAppsCold"], 1);
    assert_eq!(stats["funnel"]["everApplied"], 3);
    assert_eq!(stats["funnel"]["everResponded"], 2);
    assert_eq!(stats["funnel"]["everInterview"], 2);
    assert_eq!(stats["funnel"]["everOffer"], 1);
    assert_eq!(stats["funnel"]["basis"], "ledger");
    assert_eq!(stats["followups"]["totalFollowups"], 2);
    assert_eq!(stats["followups"]["appsWithFollowups"], 1);
    assert_eq!(stats["followups"]["appliedWithoutFollowup"], 0);
    assert_eq!(stats["followups"]["avgPerApp"], 2.0);

    root.write(
        "data/applications.md",
        "| Status | Company | # | Score | Role | PDF | Report | Date | Notes |\n|---|---|---|---|---|---|---|---|---|\n| Applied | Acme | 9 | 4/5 | Engineer | ✅ | [9](reports/9.md) | 2026-12-01 | note |\n",
    );
    let (status, body) = root.get("/api/stats").await;
    assert_eq!(status, 200);
    assert_eq!(body["stats"]["tracker"]["total"], 1);
    assert_eq!(body["stats"]["tracker"]["byStatus"]["Applied"], 1);
    assert_eq!(body["stats"]["tracker"]["pdfPct"], 100.0);
    assert_eq!(body["stats"]["tracker"]["reportPct"], 100.0);
}

#[tokio::test]
async fn ac_180_aggregates_scan_history_and_run_trends() {
    let root = Root::new();
    root.write(
        "data/scan-history.tsv",
        concat!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\r\n",
            "https://a.example/1\t2026-12-01\tgreenhouse\tEngineer\tAcme\tadded\tRemote\r\n",
            "https://a.example/2\t2026-12-02\tgreenhouse\tAnalyst\tAcme\tskipped_title\tRemote\r\n",
            "https://b.example/1\t2026-12-07\tashby\tPM\tBeta\tadded\tNY\tfingerprint\r\n",
            "https://c.example/1\t2026-12-08\n",
            "https://d.example/1\t2026-12-09\tgreenhouse\t'=Special\t'=Acme\t'=added\t'-Remote\n"
        ),
    );
    root.write(
        "data/scan-runs.tsv",
        concat!(
            "timestamp\tstatus\tfound\tfiltered_title\tfiltered_experience\tnew_added\r\n",
            "2026-12-01T10:00:00Z\tcompleted\t10\t2\t1\t3\r\n",
            "2026-12-02T10:00:00Z\tfailed\t99\t10\t10\t0\r\n",
            "2026-12-03T10:00:00Z\tcompleted\t4\t0\t0\t1\textra\r\n",
            "2026-12-04T10:00:00Z\tcompleted\t5\t1\n",
            "2026-12-0🦋T10:00:00Z\tcompleted\t100\t0\t0\t10\n"
        ),
    );

    let (status, body) = root.get("/api/stats").await;

    assert_eq!(status, 200);
    let stats = &body["stats"];
    assert_eq!(stats["scan"]["totalRecorded"], 5);
    assert_eq!(stats["scan"]["added"], 3);
    assert_eq!(stats["scan"]["byPortal"]["greenhouse"], 3);
    assert_eq!(stats["scan"]["byStatus"]["skipped_title"], 1);
    assert_eq!(stats["scan"]["distinctCompanies"], 3);
    assert_eq!(stats["scan"]["firstSeen"], "2026-12-01");
    assert_eq!(stats["scan"]["lastSeen"], "2026-12-09");
    assert_eq!(stats["scan"]["byStatus"]["=added"], 1);
    assert_eq!(
        stats["scan"]["addedPerWeek"][0],
        json!({"week":"2026-W49","count":1})
    );
    assert_eq!(
        stats["scan"]["addedPerWeek"][1],
        json!({"week":"2026-W50","count":2})
    );
    assert_eq!(stats["runs"]["totalRuns"], 2);
    assert_eq!(stats["runs"]["driftedRows"], 1);
    assert_eq!(stats["runs"]["failedRuns"], 1);
    assert_eq!(stats["runs"]["lastRunDate"], "2026-12-02");
    assert_eq!(stats["runs"]["avgFoundPerRun"], 10.0);
    assert_eq!(stats["runs"]["avgNewPerRun"], 3.0);
    assert_eq!(stats["runs"]["filterRemovalPct"], 30.0);
}

#[tokio::test]
async fn ac_181_reports_portal_and_followup_metrics_and_prune_recommendations() {
    let root = Root::new();
    let now = Utc::now();
    let utc_day = now.format("%Y-%m-%d").to_string();
    let health_times = [
        (now - Duration::minutes(3)).to_rfc3339_opts(SecondsFormat::Secs, true),
        (now - Duration::minutes(2)).to_rfc3339_opts(SecondsFormat::Secs, true),
        (now - Duration::minutes(1)).to_rfc3339_opts(SecondsFormat::Secs, true),
    ];
    root.write(
        "data/applications.md",
        format!(
            "{}| 7 | 2026-12-01 | Acme | Engineer | 4/5 | Applied | ✅ | — | note |\n",
            tracker_header()
        ),
    );
    root.write(
        "data/follow-ups.md",
        "| # | App | Date | Company | Role | Channel | Contact | Notes |\n|---|-----|------|---------|------|---------|---------|-------|\n| 1 | 7 | 2026-12-02 | Acme | Engineer | Email | jane | first |\n",
    );
    root.write(
        "portals.yml",
        "portal_health_threshold: 3\nportal_health_stale_days: 14\nportal_prune_quiet_days: 30\ntracked_companies:\n  - name: Acme\n  - name: Beta\n    enabled: false\n  - name: acme\njob_boards:\n  - name: BigBoard\n",
    );
    root.write(
        "data/scan-history.tsv",
        format!("url\tfirst_seen\tportal\ttitle\tcompany\tstatus\nhttps://jobs.example/acme\t{utc_day}\tgreenhouse\tEngineer\tAcme\tadded\n"),
    );
    root.write(
        "data/portal-health.tsv",
        format!(
            "timestamp\tcompany\tstatus\n{}\tAcme\tnetwork\n{}\tAcme\tserver\n{}\tAcme\tauth\n",
            health_times[0], health_times[1], health_times[2]
        ),
    );

    let (status, body) = root.get("/api/stats?prune=1").await;

    assert_eq!(status, 200);
    let stats = &body["stats"];
    assert_eq!(stats["portals"]["configuredCompanies"], 3);
    assert_eq!(stats["portals"]["enabledCompanies"], 1);
    assert_eq!(stats["portals"]["configuredBoards"], 1);
    assert_eq!(stats["portals"]["activePortals"], 1);
    assert_eq!(stats["portals"]["producingCompanies"], 1);
    assert_eq!(stats["portals"]["producingPct"], 100.0);
    assert_eq!(stats["portals"]["persistentlyDead"], 1);
    assert_eq!(stats["followups"]["totalFollowups"], 1);
    assert_eq!(stats["followups"]["appsWithFollowups"], 1);
    assert_eq!(stats["followups"]["appliedWithoutFollowup"], 0);
    assert_eq!(
        stats["portalRecommendations"]["rotted"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    root.write(
        "data/portal-health.tsv",
        format!(
            "timestamp\tcompany\tstatus\n{}\tAcme\tnetwork\n{}\tAcme\tserver\n{}\tAcme\tauth\n{}\tOther\treachable\n",
            (now - Duration::days(60)).to_rfc3339_opts(SecondsFormat::Secs, true),
            (now - Duration::days(60) + Duration::minutes(1))
                .to_rfc3339_opts(SecondsFormat::Secs, true),
            (now - Duration::days(60) + Duration::minutes(2))
                .to_rfc3339_opts(SecondsFormat::Secs, true),
            (now - Duration::minutes(1)).to_rfc3339_opts(SecondsFormat::Secs, true),
        ),
    );
    let (status, body) = root.get("/api/stats?prune=1").await;
    assert_eq!(status, 200);
    assert_eq!(body["stats"]["portals"]["persistentlyDead"], 0);
    assert_eq!(
        body["stats"]["portalRecommendations"]["rotted"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn ac_182_read_failures_degrade_to_unavailable() {
    let root = Root::new();
    fs::create_dir_all(root.data.join("data/applications.md")).unwrap();

    let (status, body) = root.get("/api/stats").await;

    assert_eq!(status, 200);
    assert_eq!(body, json!({"available":false,"stats":null}));
    assert_eq!(
        fs::read_dir(root.data.join("data/applications.md"))
            .unwrap()
            .count(),
        0
    );
}
