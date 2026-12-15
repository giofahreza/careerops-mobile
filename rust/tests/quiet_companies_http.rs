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

struct Roots {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-quiet-companies-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(data.join("data")).unwrap();
        fs::create_dir_all(code.join("templates")).unwrap();
        fs::write(code.join("templates/states.yml"), STATES).unwrap();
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
            None,
        )
    }

    fn write_tracker(&self, rows: &[String]) {
        let mut text = "| # | Date | Company | Via | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|---|\n".to_owned();
        for row in rows {
            text.push_str(row);
            text.push('\n');
        }
        fs::write(self.data.join("data/applications.md"), text).unwrap();
    }

    fn write_interviews(&self, rows: &[String]) {
        let mut text = "| Company | Role | Round | Date/Time | Interviewer | Status | Via | Notes |\n|---|---|---|---|---|---|---|---|\n".to_owned();
        for row in rows {
            text.push_str(row);
            text.push('\n');
        }
        fs::write(self.data.join("data/active-interviews.md"), text).unwrap();
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn tracker_row(num: u64, company: &str, via: &str, role: &str, status: &str) -> String {
    format!("| {num} | 2026-01-01 | {company} | {via} | {role} | 4/5 | {status} | — | — | |")
}

fn interview_row(company: &str, role: &str, date: &str) -> String {
    interview_row_with_via(company, role, date, "")
}

fn interview_row_with_via(company: &str, role: &str, date: &str, via: &str) -> String {
    format!("| {company} | {role} | Round 2 | {date} 14:00 | Panel | Done | {via} | |")
}

async fn get(roots: &Roots) -> (u16, Value) {
    let response = roots
        .app()
        .oneshot(
            Request::builder()
                .uri("/api/quiet-companies")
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
async fn ac_155_reports_only_overdue_interviews_that_match_live_tracker_roles() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let overdue = today - Days::new(31);
    let boundary = today - Days::new(30);
    roots.write_tracker(&[
        tracker_row(1, "Acme Corp.", "", "Sr Data Engineer", "Interview"),
        tracker_row(2, "Boundary Co", "", "Engineer", "Interview"),
        tracker_row(3, "Resolved Co", "", "Engineer", "Rejected"),
    ]);
    roots.write_interviews(&[
        interview_row(
            "Acme",
            "Senior Data Engineer",
            &overdue.format("%Y-%m-%d").to_string(),
        ),
        interview_row(
            "Boundary Co",
            "Engineer",
            &boundary.format("%Y-%m-%d").to_string(),
        ),
        interview_row(
            "Resolved Co",
            "Engineer",
            &overdue.format("%Y-%m-%d").to_string(),
        ),
    ]);
    fs::create_dir_all(roots.data.join("config")).unwrap();
    fs::write(
        roots.data.join("config/profile.yml"),
        "rejection_latency:\n  courtesy_days: 30\n",
    )
    .unwrap();

    let (status, body) = get(&roots).await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["reason"], Value::Null);
    let data = &body["data"];
    assert_eq!(data["metadata"]["courtesyDays"], 30);
    assert_eq!(data["metadata"]["interviewRows"], 3);
    assert_eq!(data["metadata"]["companiesChecked"], 3);
    assert_eq!(data["metadata"]["flagged"], 1);
    assert_eq!(
        data["metadata"]["disclaimer"],
        "Elapsed-time observation only — not legal advice or a claim that the employer did anything wrong."
    );
    let flag = &data["flags"][0];
    assert_eq!(flag["company"], "Acme");
    assert_eq!(flag["role"], "Senior Data Engineer");
    assert_eq!(flag["trackerNums"], serde_json::json!([1]));
    assert_eq!(
        flag["lastInterviewDate"],
        overdue.format("%Y-%m-%d").to_string()
    );
    assert_eq!(flag["daysSinceLastInterview"], 31);
    assert_eq!(flag["tier"], "courtesy");
    assert_eq!(flag["reasonCode"], "courtesy-threshold-exceeded");
    assert!(
        flag["blacklistSuggestion"]
            .as_str()
            .unwrap()
            .starts_with("| Acme |")
    );
    assert!(
        data["flags"]
            .as_array()
            .unwrap()
            .iter()
            .all(|candidate| candidate["company"] != "Boundary Co")
    );
}

#[tokio::test]
async fn ac_156_keeps_role_mismatches_and_placeholder_rows_visible_as_warnings() {
    let roots = Roots::new();
    let today = Local::now().date_naive();
    let overdue = today - Days::new(45);
    roots.write_tracker(&[
        tracker_row(1, "Mismatch Co", "", "Director, Product", "Interview"),
        tracker_row(2, "?", "", "Engineer", "Interview"),
        tracker_row(3, "?", "Hays", "Engineer", "Interview"),
    ]);
    roots.write_interviews(&[
        interview_row(
            "Mismatch Co",
            "Product Designer",
            &overdue.format("%Y-%m-%d").to_string(),
        ),
        interview_row_with_via(
            "?",
            "Engineer",
            &overdue.format("%Y-%m-%d").to_string(),
            "Hays",
        ),
        interview_row_with_via(
            "?",
            "Engineer",
            &(today - Days::new(34)).format("%Y-%m-%d").to_string(),
            "Hays",
        ),
        interview_row("—", "Engineer", &overdue.format("%Y-%m-%d").to_string()),
    ]);

    let (status, body) = get(&roots).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["data"]["metadata"]["placeholderApplicationsExcluded"],
        1
    );
    assert_eq!(body["data"]["metadata"]["flagged"], 1);
    let flags = body["data"]["flags"].as_array().unwrap();
    assert_eq!(flags[0]["company"], "? (via Hays)");
    assert_eq!(flags[0]["trackerNums"], serde_json::json!([3]));
    assert_eq!(
        flags[0]["lastInterviewDate"],
        (today - Days::new(34)).format("%Y-%m-%d").to_string()
    );
    assert_eq!(flags[0]["daysSinceLastInterview"], 34);
    let warnings = body["data"]["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|warning| {
        warning
            .as_str()
            .unwrap()
            .contains("none match the interviewed role")
    }));
    assert!(warnings.iter().any(|warning| {
        warning
            .as_str()
            .unwrap()
            .contains("could not be attributed")
    }));
    assert!(
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("#2")
                && warning.as_str().unwrap().contains("excluded"))
    );
}

#[tokio::test]
async fn ac_157_missing_sources_are_empty_but_unreadable_sources_are_unparseable() {
    let roots = Roots::new();
    fs::create_dir_all(roots.data.join("config")).unwrap();
    fs::write(
        roots.data.join("config/profile.yml"),
        "rejection_latency: [invalid\n",
    )
    .unwrap();
    let (status, empty) = get(&roots).await;
    assert_eq!(status, 200);
    assert_eq!(empty["available"], true);
    assert_eq!(empty["data"]["metadata"]["courtesyDays"], 30);
    assert_eq!(empty["data"]["metadata"]["interviewRows"], 0);
    assert_eq!(empty["data"]["metadata"]["flagged"], 0);
    assert_eq!(empty["data"]["flags"], serde_json::json!([]));

    let overdue = Local::now().date_naive() - Days::new(31);
    roots.write_tracker(&[tracker_row(
        1,
        "Legacy Layout Co",
        "",
        "Engineer",
        "Interview",
    )]);
    fs::write(
        roots.data.join("active-interviews.md"),
        format!(
            "| Company | Role | Round | Date/Time | Interviewer | Status | Via | Notes |\n|---|---|---|---|---|---|---|---|\n{}\n",
            interview_row(
                "Legacy Layout Co",
                "Engineer",
                &overdue.format("%Y-%m-%d").to_string()
            )
        ),
    )
    .unwrap();
    let (status, fallback) = get(&roots).await;
    assert_eq!(status, 200);
    assert_eq!(fallback["data"]["metadata"]["flagged"], 1);

    fs::create_dir(roots.data.join("data/active-interviews.md")).unwrap();
    let (status, unreadable) = get(&roots).await;
    assert_eq!(status, 200);
    assert_eq!(
        unreadable,
        serde_json::json!({"available": false, "reason": "unparseable", "data": null})
    );
}
