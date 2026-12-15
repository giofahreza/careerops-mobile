use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use career_ops_server::{
    app_with_roots_and_followups_override, app_with_roots_and_profile_override,
    data_root::DataRoots, origin_guard::AccessPolicy,
};
use chrono::{Days, Local};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

const TRACKER_HEADER: &str = "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n";
const LOG_HEADER: &str = "# Follow-ups\n\n| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n";
const STATES: &str = include_str!("../../career-ops-1.41.0/templates/states.yml");

struct Roots {
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-followups-analysis-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(data.join("data")).unwrap();
        fs::create_dir_all(code.join("templates")).unwrap();
        fs::write(code.join("templates/states.yml"), STATES).unwrap();
        Self { data, code }
    }

    fn app(&self) -> Router {
        app_with_roots_and_followups_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            None,
        )
    }

    fn profile_app(&self, profile: Option<PathBuf>) -> Router {
        app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            profile,
        )
    }

    fn followups_app(&self, followups: Option<PathBuf>) -> Router {
        app_with_roots_and_followups_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            followups,
        )
    }

    fn tracker(&self) -> PathBuf {
        self.data.join("data/applications.md")
    }

    fn log(&self) -> PathBuf {
        self.data.join("data/follow-ups.md")
    }

    fn profile(&self) -> PathBuf {
        self.data.join("config/profile.yml")
    }

    fn write_tracker(&self, rows: &[String]) {
        fs::create_dir_all(self.tracker().parent().unwrap()).unwrap();
        let mut text = TRACKER_HEADER.to_owned();
        for row in rows {
            text.push_str(row);
            text.push('\n');
        }
        fs::write(self.tracker(), text).unwrap();
    }

    fn write_log(&self, text: &str) {
        fs::create_dir_all(self.log().parent().unwrap()).unwrap();
        fs::write(self.log(), text).unwrap();
    }

    fn write_profile(&self, path: &PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        if let Some(base) = self.data.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }
}

fn day_offset(days_ago: i64) -> String {
    let today = Local::now().date_naive();
    let date = if days_ago >= 0 {
        today - Days::new(days_ago as u64)
    } else {
        today + Days::new(days_ago.unsigned_abs())
    };
    date.format("%Y-%m-%d").to_string()
}

fn app_row(num: u64, date: &str, status: &str, notes: &str) -> String {
    format!("| {num} | {date} | Company {num} | Engineer | 4/5 | {status} | | | {notes} |")
}

fn app_row_with_report(num: u64, date: &str, status: &str, report: &str, notes: &str) -> String {
    format!("| {num} | {date} | Company {num} | Engineer | 4/5 | {status} | | {report} | {notes} |")
}

fn log_row(num: u64, app_num: u64, date: &str) -> String {
    format!("| {num} | {app_num} | {date} | Company {app_num} | | Email | | |")
}

async fn get(app: Router, full: bool) -> (u16, Value) {
    let uri = if full {
        "/api/followups?full=1"
    } else {
        "/api/followups"
    };
    let response = app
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
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&body)
        .unwrap_or_else(|_| json!({"_body": String::from_utf8_lossy(&body).into_owned()}));
    (status, body)
}

#[tokio::test]
async fn ac_068_full_mode_returns_analysis_and_upcoming_entries() {
    let roots = Roots::new();
    fs::create_dir_all(roots.data.join("reports")).unwrap();
    fs::write(roots.data.join("reports/001-company.md"), "# Report\n").unwrap();
    roots.write_tracker(&[
        app_row_with_report(
            1,
            &day_offset(30),
            "Applied",
            "[Report](../reports/001-company.md)",
            &format!("Applied {}; contacted Jane Doe on LinkedIn", day_offset(12)),
        ),
        app_row(2, &day_offset(2), "Applied", ""),
    ]);
    roots.write_log(&format!("{LOG_HEADER}{}\n", log_row(1, 1, &day_offset(5))));
    roots.write_profile(
        &roots.profile(),
        "followup_cadence:\n  applied_first_days: 7\n",
    );

    let (status, body) = get(roots.app(), true).await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["followupsEnabled"], true);
    assert_eq!(body["metadata"]["totalTracked"], 2);
    assert_eq!(body["metadata"]["actionable"], 2);
    assert_eq!(body["cadenceConfig"]["applied_first"], 7);
    assert_eq!(body["entries"].as_array().unwrap().len(), 2);
    assert_eq!(body["upcoming"].as_array().unwrap().len(), 2);
    assert_eq!(body["entries"][0]["num"], 1);
    assert_eq!(body["entries"][0]["appliedDate"], day_offset(12));
    assert_eq!(body["entries"][0]["appDateSource"], "notes");
    assert_eq!(body["entries"][0]["followupCount"], 1);
    assert_eq!(body["entries"][0]["reportPath"], "reports/001-company.md");
    assert_eq!(body["entries"][0]["contacts"][0]["name"], "Jane Doe");
    assert_eq!(body["upcoming"][0]["num"], 1);
    assert_eq!(body["upcoming"][0]["nextFollowupDate"], day_offset(-2));
}

#[tokio::test]
async fn ac_069_default_view_separates_and_caps_due_and_upcoming() {
    let roots = Roots::new();
    let mut rows = vec![app_row(1, &day_offset(0), "Responded", "")];
    for num in 2..=10 {
        rows.push(app_row(num, &day_offset(10), "Applied", ""));
    }
    for num in 11..=20 {
        rows.push(app_row(
            num,
            &day_offset((num - 10) as i64),
            "Interview",
            "",
        ));
    }
    roots.write_tracker(&rows);
    roots.write_profile(
        &roots.profile(),
        "followup_cadence:\n  interview_thankyou_days: 30\n",
    );

    let app = roots.app();
    let (status, body) = get(app.clone(), false).await;
    assert_eq!(status, 200);
    assert_eq!(body["entries"].as_array().unwrap().len(), 8);
    assert_eq!(body["entries"][0]["num"], 1);
    assert_eq!(body["entries"][0]["urgency"], "urgent");
    assert_eq!(body["entries"][1]["urgency"], "overdue");
    assert_eq!(body["upcoming"].as_array().unwrap().len(), 8);
    assert_eq!(body["nextUpcoming"], Value::Null);

    roots.write_tracker(
        &(1..=10)
            .map(|num| app_row(num, &day_offset(num as i64), "Interview", ""))
            .collect::<Vec<_>>(),
    );
    let (status, body) = get(app, false).await;
    assert_eq!(status, 200);
    assert!(body["entries"].as_array().unwrap().is_empty());
    assert_eq!(body["upcoming"].as_array().unwrap().len(), 8);
    assert_eq!(body["nextUpcoming"]["num"], body["upcoming"][0]["num"]);
}

#[tokio::test]
async fn ac_070_disabled_and_empty_states_keep_response_shape() {
    let empty = Roots::new();
    let (status, body) = get(empty.app(), true).await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["followupsEnabled"], true);
    assert_eq!(body["metadata"]["totalTracked"], 0);
    assert_eq!(body["metadata"]["actionable"], 0);
    assert!(body["entries"].as_array().unwrap().is_empty());
    assert_eq!(body["cadenceConfig"]["applied_first"], 7);

    let disabled = Roots::new();
    disabled.write_tracker(&[app_row(1, &day_offset(20), "Applied", "")]);
    disabled.write_profile(&disabled.profile(), "follow_ups:\n  enabled: false\n");
    let (status, body) = get(disabled.app(), true).await;
    assert_eq!(status, 200);
    assert_eq!(body["available"], true);
    assert_eq!(body["followupsEnabled"], false);
    assert_eq!(body["metadata"]["totalTracked"], 0);
    assert!(body["entries"].as_array().unwrap().is_empty());
    assert!(body["upcoming"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn ac_071_resolves_history_pins_retirement_and_redirects() {
    let roots = Roots::new();
    roots.write_tracker(&[
        app_row(1, &day_offset(20), "Applied", ""),
        app_row(2, &day_offset(20), "Applied", ""),
        app_row(3, &day_offset(20), "Applied", ""),
    ]);
    let pin_one = format!("- next #9 {} (set {})", day_offset(-4), day_offset(0));
    let pin_two = format!("- next #9 {} (set {})", day_offset(-5), day_offset(0));
    let retired_two = format!("- cleared #2 {} — no contact", day_offset(0));
    let retired_then_touched = format!("- cleared #3 {} — revived later", day_offset(1));
    let mut log = format!(
        "{LOG_HEADER}{}\n{}\n{}\n{}\n- moved #9 → #1 (2026-12-01)\n",
        log_row(1, 9, &day_offset(5)),
        log_row(2, 3, &day_offset(0)),
        pin_one,
        pin_two,
    );
    log.push_str(&retired_two);
    log.push('\n');
    log.push_str(&retired_then_touched);
    log.push('\n');
    roots.write_log(&log);

    let (status, body) = get(roots.app(), true).await;
    assert_eq!(status, 200);
    assert_eq!(body["metadata"]["totalTracked"], 3);
    assert_eq!(body["metadata"]["retired"], 1);
    assert_eq!(body["metadata"]["actionable"], 2);
    let entries = body["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let one = entries.iter().find(|entry| entry["num"] == 1).unwrap();
    assert_eq!(one["followupCount"], 1);
    assert_eq!(one["nextOverride"], day_offset(-5));
    assert_eq!(one["nextFollowupDate"], day_offset(-5));
    assert_eq!(one["urgency"], "waiting");
    let three = entries.iter().find(|entry| entry["num"] == 3).unwrap();
    assert_eq!(three["followupCount"], 1);
    assert_ne!(three["urgency"], "retired");
    assert!(entries.iter().all(|entry| entry["num"] != 2));
}

#[tokio::test]
async fn ac_072_honors_profile_and_followups_overrides() {
    let profile_roots = Roots::new();
    profile_roots.write_tracker(&[app_row(1, &day_offset(10), "Applied", "")]);
    profile_roots.write_profile(
        &profile_roots.profile(),
        "followup_cadence:\n  applied_first_days: 3\n",
    );
    let selected_profile = PathBuf::from("profiles/selected.yml");
    profile_roots.write_profile(
        &profile_roots.data.join(&selected_profile),
        "followup_cadence:\n  applied_first_days: 12\n",
    );
    let (status, body) = get(
        profile_roots.profile_app(Some(selected_profile.clone())),
        true,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["cadenceConfig"]["applied_first"], 12);
    assert_eq!(body["entries"][0]["urgency"], "waiting");
    assert_eq!(
        fs::read_to_string(profile_roots.profile()).unwrap(),
        "followup_cadence:\n  applied_first_days: 3\n"
    );

    let log_roots = Roots::new();
    log_roots.write_tracker(&[app_row(1, &day_offset(10), "Applied", "")]);
    log_roots.write_log(&format!(
        "{LOG_HEADER}{}\n{}\n",
        log_row(1, 1, &day_offset(5)),
        log_row(2, 1, &day_offset(4)),
    ));
    let selected_log = PathBuf::from("selected/follow-ups.md");
    let selected_path = log_roots.code.join(&selected_log);
    fs::create_dir_all(selected_path.parent().unwrap()).unwrap();
    fs::write(
        &selected_path,
        format!("{LOG_HEADER}{}\n", log_row(1, 1, &day_offset(5))),
    )
    .unwrap();
    let (status, body) = get(log_roots.followups_app(Some(selected_log)), true).await;
    assert_eq!(status, 200);
    assert_eq!(body["entries"][0]["followupCount"], 1);
    assert_eq!(body["entries"][0]["urgency"], "waiting");
}

#[tokio::test]
async fn ac_073_reports_tracker_read_failures() {
    let roots = Roots::new();
    fs::create_dir_all(roots.tracker()).unwrap();
    let (status, body) = get(roots.app(), true).await;
    assert_eq!(status, 500);
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );

    let no_rows = Roots::new();
    fs::create_dir_all(no_rows.log()).unwrap();
    let (status, body) = get(no_rows.app(), true).await;
    assert_eq!(status, 500);
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );

    let log_error = Roots::new();
    log_error.write_tracker(&[app_row(1, &day_offset(3), "Applied", "")]);
    fs::create_dir_all(log_error.log()).unwrap();
    let (status, body) = get(log_error.app(), true).await;
    assert_eq!(status, 500);
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );

    let status_log_error = Roots::new();
    status_log_error.write_tracker(&[app_row(1, &day_offset(3), "Applied", "")]);
    fs::create_dir_all(
        status_log_error
            .tracker()
            .parent()
            .unwrap()
            .join("status-log.tsv"),
    )
    .unwrap();
    let (status, body) = get(status_log_error.app(), true).await;
    assert_eq!(status, 500);
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );
}

#[tokio::test]
async fn ac_074_resolves_application_dates_from_notes_log_and_tracker() {
    let roots = Roots::new();
    roots.write_tracker(&[
        app_row(1, &day_offset(30), "Applied", ""),
        app_row(
            2,
            &day_offset(30),
            "Applied",
            &format!("Applied {}", day_offset(12)),
        ),
        app_row(3, &day_offset(12), "Applied", ""),
    ]);
    let status_log = format!(
        "1\t{}\tEvaluated\tApplied\tset-status\t\n1\t{}\tEvaluated\tApplied\tcorrection\tcorrected apply date\n2\t{}\tEvaluated\tApplied\tset-status\t\n3\t{}\tEvaluated\tApplied\tset-status\t\n3\t{}\tApplied\t-\tset-status\tretracted",
        day_offset(20),
        day_offset(5),
        day_offset(2),
        day_offset(20),
        day_offset(10),
    );
    fs::write(
        roots.tracker().parent().unwrap().join("status-log.tsv"),
        status_log,
    )
    .unwrap();

    let (status, body) = get(roots.app(), true).await;
    assert_eq!(status, 200);
    let entries = body["entries"].as_array().unwrap();
    let one = entries.iter().find(|entry| entry["num"] == 1).unwrap();
    assert_eq!(one["appliedDate"], day_offset(5));
    assert_eq!(one["appDateSource"], "status-log");
    let two = entries.iter().find(|entry| entry["num"] == 2).unwrap();
    assert_eq!(two["appliedDate"], day_offset(12));
    assert_eq!(two["appDateSource"], "notes");
    let three = entries.iter().find(|entry| entry["num"] == 3).unwrap();
    assert_eq!(three["appliedDate"], day_offset(12));
    assert_eq!(three["appDateSource"], "evaluation-date-fallback");
}
