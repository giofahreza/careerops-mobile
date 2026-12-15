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

struct Roots {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("career-ops-reposts-{}-{id}", std::process::id()));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(data.join("data")).unwrap();
        fs::create_dir_all(&code).unwrap();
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

    fn history(&self) -> PathBuf {
        self.data.join("data/scan-history.tsv")
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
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
    decode(response).await
}

async fn post(roots: &Roots, body: &str) -> (u16, Value) {
    let response = roots
        .app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/reposts")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    decode(response).await
}

async fn decode(response: axum::response::Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn ac_150_get_returns_full_repost_clusters_and_legacy_window_controls() {
    let roots = Roots::new();
    fs::write(
        roots.data.join("portals.yml"),
        "job_boards:\n  - name: Jobs Board\n    aggregator: true\n",
    )
    .unwrap();
    fs::write(
        roots.history(),
        [
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation",
            "https://careers.acme.test/jobs/1\t2026-01-01\tats\tSenior Engineer Platform\tAcme Inc.\tadded\tRemote",
            "https://careers.acme.test/jobs/2\t2026-02-01\tats\tPlatform, Senior Engineer\tAcme\tadded\tRemote",
            "https://careers.acme.test/jobs/2\t2026-03-01\tats\tSenior Engineer Platform\tAcme\tadded\tRemote",
            "https://board.example.test/acme\t2026-02-02\tboard\tSenior Engineer Platform\tAcme\tadded\tRemote",
            "https://careers.acme.test/jobs/3\t2026-02-03\tats\tSenior Engineer Platform Berlin\tAcme\tadded\tBerlin",
            "https://jobs.board.test/1\t2026-01-01\tboard\tEngineer\tJobs Board\tadded\tRemote",
            "https://jobs.board.test/2\t2026-02-01\tboard\tEngineer\tJobs Board\tadded\tRemote",
        ]
        .join("\n"),
    )
    .unwrap();

    let (status, body) = get(&roots, "/api/reposts").await;
    assert_eq!(status, 200);
    let report = &body["report"];
    assert_eq!(report["metadata"]["windowDays"], 90);
    assert_eq!(report["metadata"]["minSpanDays"], 1);
    assert_eq!(report["metadata"]["totalRows"], 7);
    assert_eq!(report["metadata"]["aggregatorCompanies"], 1);
    assert_eq!(report["metadata"]["clusters"], 1);
    let cluster = &report["clusters"][0];
    assert_eq!(cluster["company"], "Acme Inc.");
    assert_eq!(cluster["role"], "Platform, Senior Engineer");
    assert_eq!(cluster["repostCount"], 2);
    assert_eq!(cluster["firstSeen"], "2026-01-01");
    assert_eq!(cluster["lastSeen"], "2026-02-01");
    assert_eq!(cluster["daysSpan"], 31);
    assert_eq!(cluster["appearances"].as_array().unwrap().len(), 2);

    let (status, narrow) = get(&roots, "/api/reposts?windowDays=10").await;
    assert_eq!(status, 200);
    assert_eq!(narrow["report"]["metadata"]["windowDays"], 10);
    assert_eq!(narrow["report"]["clusters"], serde_json::json!([]));
    let (_, fallback) = get(
        &roots,
        "/api/reposts?windowDays=bad&minSpanDays=9007199254740992",
    )
    .await;
    assert_eq!(fallback["report"]["metadata"]["windowDays"], 90);
    assert_eq!(fallback["report"]["metadata"]["minSpanDays"], 1);
}

#[tokio::test]
async fn ac_151_post_retention_previews_then_prunes_with_exact_backup_and_kept_bytes() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let old = today - Days::new(400);
    let recent = today - Days::new(100);
    let invalid_utf8_recent = today - Days::new(5);
    let mut original = format!(
        "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\nhttps://old.test/1\t{}\tats\tOld Role\tOld Co\tadded\tRemote\nhttps://recent.test/1\t{}\tats\tRecent Role\tRecent Co\tadded\tRemote\nhttps://invalid.test/1\t{}\tats\tInvalid\tInvalid Co\tskipped_invalid_url\tRemote\nhttps://cooldown.test/1\t{}\tats\tCooldown\tCooldown Co\tcooldown:2028-01-01\tRemote\nhttps://bad-date.test/1\tnot-a-date\tats\tBad Date\tDate Co\tadded\tRemote\nmalformed row\n",
        old.format("%Y-%m-%d"),
        recent.format("%Y-%m-%d"),
        old.format("%Y-%m-%d"),
        old.format("%Y-%m-%d"),
    )
    .into_bytes();
    original.extend_from_slice(
        format!(
            "https://utf8.test/1\t{}\tats\tKept ",
            invalid_utf8_recent.format("%Y-%m-%d")
        )
        .as_bytes(),
    );
    original.extend_from_slice(&[0xff]);
    original.extend_from_slice(b"\tUtf8 Co\tadded\tRemote\n");
    fs::write(roots.history(), &original).unwrap();

    let (status, preview) = post(&roots, r#"{"retainDays":180,"dryRun":true}"#).await;
    assert_eq!(status, 200);
    assert_eq!(preview["retention"]["totalRows"], 7);
    assert_eq!(preview["retention"]["keptRows"], 6);
    assert_eq!(preview["retention"]["pruned"].as_array().unwrap().len(), 1);
    assert_eq!(preview["retention"]["changed"], false);
    assert_eq!(fs::read(roots.history()).unwrap(), original);
    assert!(
        !roots
            .history()
            .with_file_name("scan-history.tsv.bak")
            .exists()
    );

    let (status, result) = post(&roots, r#"{"retainDays":180,"dryRun":false}"#).await;
    assert_eq!(status, 200);
    assert_eq!(result["retention"]["changed"], true);
    assert_eq!(
        result["retention"]["backupPath"],
        roots
            .history()
            .with_file_name("scan-history.tsv.bak")
            .to_string_lossy()
            .to_string()
    );
    assert_eq!(
        fs::read(roots.history().with_file_name("scan-history.tsv.bak")).unwrap(),
        original
    );
    let retained = fs::read(roots.history()).unwrap();
    assert!(!String::from_utf8_lossy(&retained).contains("https://old.test/1"));
    assert!(String::from_utf8_lossy(&retained).contains("skipped_invalid_url"));
    assert!(String::from_utf8_lossy(&retained).contains("cooldown:2028-01-01"));
    assert!(retained.windows(1).any(|window| window == [0xff]));
    assert!(retained.ends_with(b"\n"));
}

#[tokio::test]
async fn ac_152_retention_requires_valid_explicit_arguments_and_reports_read_errors() {
    let roots = Roots::new();
    let (status, missing) = post(&roots, r#"{"dryRun":true}"#).await;
    assert_eq!(status, 400);
    assert_eq!(
        missing["error"],
        "retainDays must be a positive whole number"
    );
    let (status, invalid) = post(&roots, r#"{"retainDays":2,"dryRun":"yes"}"#).await;
    assert_eq!(status, 400);
    assert_eq!(invalid["error"], "dryRun must be a boolean");

    fs::create_dir(roots.history()).unwrap();
    let (status, read_error) = get(&roots, "/api/reposts").await;
    assert_eq!(status, 500);
    assert_eq!(read_error["error"], "scan history read failed");
}
