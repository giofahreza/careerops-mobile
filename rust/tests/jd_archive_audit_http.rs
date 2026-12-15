#![cfg(unix)]

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::to_bytes,
    http::{Method, Request, StatusCode},
};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    parent: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let parent = std::env::temp_dir().join(format!(
            "career-ops-jd-archive-http-{}-{id}",
            std::process::id()
        ));
        let data = parent.join("data-root");
        let code = parent.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { parent, data, code }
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

    fn report(&self, name: &str, body: &str) {
        let reports = self.data.join("reports");
        fs::create_dir_all(&reports).unwrap();
        fs::write(reports.join(name), body).unwrap();
    }

    fn tracker(&self, rows: &str) {
        fs::write(
            self.data.join("applications.md"),
            format!(
                "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n{rows}"
            ),
        )
        .unwrap();
    }

    fn states(&self) {
        let templates = self.code.join("templates");
        fs::create_dir_all(&templates).unwrap();
        fs::write(
            templates.join("states.yml"),
            "states:\n  - id: applied\n    label: Applied\n  - id: interview\n    label: Interview\n  - id: rejected\n    label: Rejected\n  - id: hired\n    label: Hired\n  - id: skip\n    label: SKIP\n",
        )
        .unwrap();
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.parent);
    }
}

async fn get(app: Router) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/jd-archive")
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn ac_323_returns_hard_findings_without_a_tracker_and_skips_valid_archives() {
    let root = Root::new();
    root.report("001-acme-2026-01-15.md", "# Acme\nNo embedded archive.\n");
    root.report(
        "002-globex-2026-01-15.md",
        &format!(
            "## Job Description (archived verbatim)\n\n{}\n\n## Machine Summary\nSummary.",
            "We are looking for a Senior Widget Engineer to join our growing platform team."
        ),
    );
    root.report("003-RESERVED.md", "reserved placeholder\n");
    root.report(
        "004-umbrella-2026-01-15.md",
        "## Job Description\n(the posting's full text, pasted verbatim — see requirement below)\n",
    );
    fs::create_dir_all(root.data.join("reports/005-broken-2026-01-15.md")).unwrap();

    let (status, body) = get(root.app()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["reportsScanned"], 4);
    assert_eq!(body["exitCode"], 1);
    assert_eq!(body["findings"].as_array().unwrap().len(), 2);
    assert_eq!(body["findings"][0]["type"], "missing-jd-archive");
    assert_eq!(body["findings"][0]["file"], "001-acme-2026-01-15.md");
    assert_eq!(body["findings"][1]["file"], "004-umbrella-2026-01-15.md");
    assert_eq!(body["warnings"][0]["file"], "005-broken-2026-01-15.md");
    assert!(body["generatedAt"].as_str().is_some());
}

#[tokio::test]
async fn ac_323_classifies_live_and_terminal_rows_and_reports_unarchived_submissions() {
    let root = Root::new();
    root.states();
    root.report("042-acme-2026-01-15.md", "No embedded JD.\n");
    root.report("043-globex-2026-01-15.md", "No embedded JD.\n");
    root.report("046-acme-2026-01-15.md", "No embedded JD.\n");
    root.report("047-acme-2026-01-15.md", "No embedded JD.\n");
    fs::create_dir_all(root.data.join("jds")).unwrap();
    fs::write(root.data.join("jds/046-acme-engineer.pdf"), b"capture").unwrap();
    fs::write(root.data.join("jds/free-name.pdf"), b"capture").unwrap();
    root.tracker(
        "| 42 | 2026-01-01 | Acme | Engineer | 4/5 | Applied | - | [42](reports/042-acme-2026-01-15.md) | - |\n\
         | 45 | 2026-01-02 | Acme | Designer | 4/5 | Interview | - | jds/free-name.pdf | - |\n\
         | 46 | 2026-01-03 | Acme | Engineer | 4/5 | Applied | - | [46](reports/046-acme-2026-01-15.md) | - |\n\
         | 47 | 2026-01-04 | Acme | Engineer | 4/5 | Hired | - | [47](reports/047-acme-2026-01-15.md) | - |\n\
         | 48 | 2026-01-05 | Acme | Analyst | 4/5 | Interview | - | - | - |\n\
         | 49 | 2026-01-05 | Acme | Monitor | 4/5 | SKIP | - | - | - |\n",
    );

    let (status, body) = get(root.app()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["exitCode"], 0);
    let findings = body["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 2);
    assert!(findings.iter().any(|finding| {
        finding["type"] == "jd-archive-review-due"
            && finding["report"] == 42
            && finding["file"] == "042-acme-2026-01-15.md"
    }));
    assert!(findings.iter().any(|finding| {
        finding["type"] == "jd-archive-review-due"
            && finding["report"] == 43
            && finding["file"] == "043-globex-2026-01-15.md"
    }));
    assert_eq!(body["unarchivedApplications"].as_array().unwrap().len(), 1);
    assert_eq!(body["unarchivedApplications"][0]["row"], 48);
    assert_eq!(body["unarchivedApplications"][0]["status"], "Interview");
}

#[cfg(unix)]
#[tokio::test]
async fn ac_323_rejects_tracker_capture_symlinks_that_escape_the_data_root() {
    let root = Root::new();
    root.states();
    root.report("052-acme-2026-01-15.md", "No embedded JD.\n");
    fs::create_dir_all(root.data.join("jds")).unwrap();
    let outside = root.parent.join("outside.pdf");
    fs::write(&outside, b"external capture").unwrap();
    std::os::unix::fs::symlink(&outside, root.data.join("jds/free-name.pdf")).unwrap();
    root.tracker(
        "| 52 | 2026-01-01 | Acme | Engineer | 4/5 | Applied | - | [52](reports/052-acme-2026-01-15.md) | See jds/free-name.pdf for the full archive |\n",
    );

    let (status, body) = get(root.app()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["findings"].as_array().unwrap().len(), 1);
    assert_eq!(body["findings"][0]["type"], "jd-archive-review-due");
    assert_eq!(body["exitCode"], 0);
}
