use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request},
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("career-ops-radar-http-{}-{id}", std::process::id()));
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("reports")).unwrap();
        let report = "reports/007-fictional-labs-2026-01-01.md";
        fs::write(
            root.join("data/applications.md"),
            format!(
                "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n| 7 | 2026-01-01 | Fictional Labs | Engineer | 4/5 | Applied | — | [7](../{report}) | |\n"
            ),
        )
        .unwrap();
        fs::write(
            root.join(report),
            format!(
                "# Fictional Labs\n\n## Job Description (archived verbatim)\n\n{}\n\n## Machine Summary\nScore: 4/5\n",
                baseline_text()
            ),
        )
        .unwrap();
        Self(root)
    }

    fn app(&self) -> Router {
        app_with_data_root(AccessPolicy::default(), self.0.clone())
    }

    fn store(&self) -> PathBuf {
        self.0.join("data/role-change-radar")
    }

    fn remove_report_archive(&self) {
        fs::write(
            self.0.join("reports/007-fictional-labs-2026-01-01.md"),
            "# Fictional Labs\n\nEvaluation report without an archived description.\n",
        )
        .unwrap();
    }

    fn link_report_outside_root(&self) -> PathBuf {
        let filename = format!(
            "{}-outside-report.md",
            self.0.file_name().unwrap().to_string_lossy()
        );
        let outside = self.0.parent().unwrap().join(&filename);
        fs::write(
            &outside,
            "An outside report containing data that must not be read.",
        )
        .unwrap();
        let tracker = self.0.join("data/applications.md");
        let original = fs::read_to_string(&tracker).unwrap();
        let updated = original.replace(
            "../reports/007-fictional-labs-2026-01-01.md",
            &format!("../../{filename}"),
        );
        fs::write(tracker, updated).unwrap();
        outside
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn baseline_text() -> &'static str {
    "Title: Engineer\nCompany: Fictional Labs\nWork arrangement: Remote\nResponsibilities\nBuild reliable systems and maintain service documentation.\nQualifications\nKnowledge of SQL and automated testing."
}

async fn post(app: Router, body: Value) -> (u16, Value) {
    post_raw(app, body.to_string().into_bytes()).await
}

async fn post_raw(app: Router, body: Vec<u8>) -> (u16, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/role-change-radar")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap();
    (status, value)
}

#[tokio::test]
async fn ac_249_loads_archived_baseline_and_compares_pasted_description() {
    let root = Root::new();
    let (status, loaded) = post(root.app(), json!({"id":"7","action":"load"})).await;
    assert_eq!(status, 200, "{loaded}");
    assert_eq!(loaded["baseline"]["text"], baseline_text());
    assert_eq!(loaded["baseline"]["capturedAt"], Value::Null);
    assert_eq!(loaded["baseline"]["basis"], "Earliest saved description");
    assert_eq!(loaded["lastCheck"], Value::Null);

    let changed = baseline_text().replace("Remote", "Hybrid");
    let (status, checked) = post(
        root.app(),
        json!({"id":"7","action":"check","source":"paste","text":changed}),
    )
    .await;
    assert_eq!(status, 200, "{checked}");
    assert_eq!(checked["lastCheck"]["status"], "success");
    assert_eq!(checked["baseline"]["text"], baseline_text());
    assert!(
        checked["comparisons"][0]["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|change| change["categories"]
                .as_array()
                .unwrap()
                .iter()
                .any(|category| category == "Work arrangement"))
    );
    assert_eq!(fs::read_dir(root.store()).unwrap().count(), 1);
}

#[tokio::test]
async fn ac_249_rejects_report_links_that_resolve_outside_the_selected_data_root() {
    let root = Root::new();
    let outside = root.link_report_outside_root();
    let (status, response) = post(root.app(), json!({"id":"7","action":"load"})).await;
    assert_eq!(status, 400, "{response}");
    assert_eq!(
        response["error"],
        "Unsafe report path outside the data root"
    );
    assert!(!root.store().exists());
    fs::remove_file(outside).unwrap();
}

#[tokio::test]
async fn ac_249_rejects_identity_mismatches_without_replacing_the_saved_store() {
    let root = Root::new();
    let (status, _) = post(root.app(), json!({"id":"7","action":"load"})).await;
    assert_eq!(status, 200);
    let file = fs::read_dir(root.store())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let invalid = br#"{"version":1,"identity":"another application","baseline":null,"captures":[],"comparisons":[],"lastCheck":null}"#;
    fs::write(&file, invalid).unwrap();

    let (status, response) = post(root.app(), json!({"id":"7","action":"load"})).await;
    assert_eq!(status, 400, "{response}");
    assert_eq!(
        response["error"],
        "Radar application identity does not match saved state"
    );
    assert_eq!(fs::read(&file).unwrap(), invalid);
}

#[tokio::test]
async fn ac_250_paste_baseline_review_and_revision_history() {
    let root = Root::new();
    root.remove_report_archive();
    let (status, saved) = post(
        root.app(),
        json!({"id":"7","action":"baseline","source":"paste","text":baseline_text()}),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["lastCheck"]["status"], "baseline-saved");

    let first_text = baseline_text().replace("Remote", "Hybrid");
    let (status, first) = post(
        root.app(),
        json!({"id":"7","action":"check","source":"paste","text":first_text}),
    )
    .await;
    assert_eq!(status, 200, "{first}");
    let comparison_id = first["comparisons"][0]["id"].as_str().unwrap().to_owned();

    let (status, reviewed) = post(
        root.app(),
        json!({"id":"7","action":"review","comparisonId":comparison_id}),
    )
    .await;
    assert_eq!(status, 200, "{reviewed}");
    assert!(reviewed["comparisons"][0]["reviewedAt"].is_string());

    let (status, duplicate) = post(
        root.app(),
        json!({"id":"7","action":"check","source":"paste","text":first_text}),
    )
    .await;
    assert_eq!(status, 200, "{duplicate}");
    assert_eq!(duplicate["comparisons"].as_array().unwrap().len(), 1);
    assert_eq!(duplicate["comparisons"][0]["id"], comparison_id);
    assert!(duplicate["comparisons"][0]["reviewedAt"].is_string());

    let third_text = baseline_text().replace("Remote", "On-site");
    let (status, returned) = post(
        root.app(),
        json!({"id":"7","action":"check","source":"paste","text":third_text}),
    )
    .await;
    assert_eq!(status, 200, "{returned}");
    assert_eq!(returned["comparisons"].as_array().unwrap().len(), 2);
    assert_eq!(returned["comparisons"][1]["reviewedAt"], Value::Null);
    assert_eq!(returned["baseline"]["basis"], "Saved for future checks");
}

#[tokio::test]
async fn ac_251_rejects_bad_requests_and_preserves_saved_baseline() {
    let root = Root::new();
    root.remove_report_archive();
    for (body, expected) in [
        (json!({}), 400),
        (json!({"id":"x","action":"load"}), 400),
        (json!({"id":"999","action":"load"}), 404),
    ] {
        let (status, value) = post(root.app(), body).await;
        assert_eq!(status, expected, "{value}");
    }
    let (status, invalid_json) = post_raw(root.app(), b"{broken".to_vec()).await;
    assert_eq!(status, 400, "{invalid_json}");
    let (status, oversized) = post_raw(root.app(), vec![b' '; 250_001]).await;
    assert_eq!(status, 413, "{oversized}");
    assert_eq!(oversized["error"], "Description too large");

    let (status, saved) = post(
        root.app(),
        json!({"id":"7","action":"baseline","source":"paste","text":baseline_text()}),
    )
    .await;
    assert_eq!(status, 200, "{saved}");
    let baseline = saved["baseline"].clone();

    let invalid = "short";
    let (status, failed) = post(
        root.app(),
        json!({"id":"7","action":"check","source":"paste","text":invalid}),
    )
    .await;
    assert_eq!(status, 200, "{failed}");
    assert_eq!(failed["lastCheck"]["status"], "failed");
    assert_eq!(failed["baseline"], baseline);
    assert!(failed["comparisons"].as_array().unwrap().is_empty());
}
