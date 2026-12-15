use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{Router, body::to_bytes, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-pipeline-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn create_data(&self) {
        fs::create_dir_all(&self.data).unwrap();
    }

    fn app(&self) -> Router {
        app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
        )
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn get(root: &Root) -> (u16, Value) {
    let response = root
        .app()
        .oneshot(
            Request::builder()
                .uri("/api/pipeline")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn scan_row(url: &str, first_seen: &str, status: &str, closes_at: &str) -> String {
    let mut fields = vec![String::new(); 16];
    fields[0] = url.to_owned();
    fields[1] = first_seen.to_owned();
    fields[5] = status.to_owned();
    fields[15] = closes_at.to_owned();
    fields.join("\t")
}

fn tracker_row(number: u8, url: &str) -> String {
    format!(
        "| {number} | 2026-01-02 | Acme | Engineer | 4/5 | Applied | ✅ | [{number}]({number}-report.md) | note | {url} |"
    )
}

fn write_tracker(root: &Root, rows: &[String]) {
    fs::create_dir_all(root.data.join("data")).unwrap();
    fs::write(
        root.data.join("data/applications.md"),
        format!(
            "| # | Date | Company | Role | Score | Status | PDF | Report | Notes | URL |\n{}\n",
            rows.join("\n")
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn ac_122_pipeline_get_returns_empty_views_without_writes() {
    let root = Root::new();

    let (status, body) = get(&root).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["inbox"], serde_json::json!([]));
    assert_eq!(body["applications"], serde_json::json!([]));
    assert_eq!(body["root"], root.data.display().to_string());
    assert_eq!(body["rootExists"], false);
    assert!(!root.data.exists());
}

#[tokio::test]
async fn ac_123_pipeline_get_parses_crlf_and_first_seen_dates() {
    let root = Root::new();
    root.create_data();
    let explicit_url = "https://example.test/jobs/explicit";
    let discovered_url = "https://example.test/jobs/discovered";
    let query_variant = "https://example.test/jobs/query?utm_source=mail";
    let pipeline = format!(
        "# Pipeline\r\n\r\n## Pending\r\n\r\n- [ ] {explicit_url} | Acme | Engineer | posted: 2026-03-04\r\n- [ ] {discovered_url} | NewCo | Analyst\r\n- [ ] https://example.test/jobs/query | OtherCo | Designer\r\n"
    );
    fs::create_dir_all(root.data.join("data")).unwrap();
    fs::write(root.data.join("data/pipeline.md"), pipeline).unwrap();
    fs::write(
        root.data.join("data/scan-history.tsv"),
        format!(
            "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\tlisting_key\tcloses_at\r\n{}\r\n{}\r\n{}\r\n{}\r\n",
            scan_row(explicit_url, "2026-01-01", "added", ""),
            scan_row(discovered_url, "2026-02-02", "added", ""),
            scan_row(discovered_url, "2026-02-09", "added", ""),
            scan_row(query_variant, "2026-02-12", "added", "")
        ),
    )
    .unwrap();

    let (status, body) = get(&root).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["inbox"][0]["postedAt"], "2026-03-04");
    assert_eq!(body["inbox"][1]["postedAt"], "2026-02-02");
    assert!(body["inbox"][2].get("postedAt").is_none());
    for job in body["inbox"].as_array().unwrap() {
        assert!(
            job["company"]
                .as_str()
                .unwrap()
                .chars()
                .all(|ch| ch != '\r')
        );
        assert!(job["role"].as_str().unwrap().chars().all(|ch| ch != '\r'));
    }
}

#[tokio::test]
async fn ac_124_pipeline_get_reconciles_tracker_posting_identity() {
    let root = Root::new();
    root.create_data();
    let alias = "https://job-boards.greenhouse.io/acme/jobs/42?utm_source=email";
    write_tracker(
        &root,
        &[tracker_row(1, "https://boards.greenhouse.io/acme/jobs/42")],
    );
    fs::write(
        root.data.join("data/pipeline.md"),
        format!(
            "- [ ] {alias} | Acme | Engineer\n- [ ] https://boards.greenhouse.io/acme/jobs/43 | Acme | Sibling\n- [x] https://example.test/manual | OtherCo | Done\n"
        ),
    )
    .unwrap();

    let (status, body) = get(&root).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["inbox"][0]["done"], true);
    assert_eq!(body["inbox"][1]["done"], false);
    assert_eq!(body["inbox"][2]["done"], true);
}

#[tokio::test]
async fn ac_125_pipeline_get_joins_close_dates_by_posting_identity() {
    let root = Root::new();
    root.create_data();
    let one = "https://boards.greenhouse.io/acme/jobs/42?src=one&utm_source=email";
    let two = "https://boards.greenhouse.io/acme/jobs/42?src=two";
    let no_source = "https://boards.greenhouse.io/acme/jobs/42";
    write_tracker(
        &root,
        &[
            tracker_row(1, one),
            tracker_row(2, two),
            tracker_row(3, no_source),
        ],
    );
    let history = format!(
        "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\tlisting_key\tcloses_at\n{}\n{}\n{}\n",
        scan_row(
            "https://job-boards.greenhouse.io/acme/jobs/42?src=one",
            "2026-01-01",
            "added",
            "2026-11-15"
        ),
        scan_row(
            "https://job-boards.greenhouse.io/acme/jobs/42?src=one",
            "2026-01-02",
            "skipped_content",
            "2026-11-30"
        ),
        scan_row(
            "https://job-boards.greenhouse.io/acme/jobs/42?src=two",
            "2026-01-03",
            "added",
            "2026-12-01"
        )
    );
    fs::write(root.data.join("data/scan-history.tsv"), history).unwrap();

    let (status, body) = get(&root).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["applications"][0]["closesAt"], "2026-11-15");
    assert_eq!(body["applications"][1]["closesAt"], "2026-12-01");
    assert!(body["applications"][2].get("closesAt").is_none());
}

#[tokio::test]
async fn ac_126_pipeline_get_reports_read_failures() {
    for failure in ["pipeline", "tracker", "scan-history"] {
        let root = Root::new();
        root.create_data();
        let path = match failure {
            "pipeline" => root.data.join("data/pipeline.md"),
            "tracker" => root.data.join("data/applications.md"),
            "scan-history" => root.data.join("data/scan-history.tsv"),
            _ => unreachable!(),
        };
        fs::create_dir_all(&path).unwrap();

        let (status, body) = get(&root).await;
        assert_eq!(status, 500, "{failure}: {body}");
        assert_eq!(
            body["error"], "Could not read the user's pipeline data.",
            "{failure}"
        );
    }
}
