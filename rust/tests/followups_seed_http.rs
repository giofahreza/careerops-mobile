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
use career_ops_server::{
    app_with_roots, app_with_roots_and_followups_override, app_with_roots_and_profile_override,
    data_root::DataRoots, origin_guard::AccessPolicy,
};
use chrono::{Days, Local};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

const TRACKER_HEADER: &str = "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n";
const FOLLOWUPS_HEADER: &str = "# Follow-ups\n\n| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n";
const STATES: &str = include_str!("../../career-ops-1.41.0/templates/states.yml");

struct Roots {
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-followups-seed-{}-{id}",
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
        app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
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

    fn write_tracker(&self, rows: &[String]) {
        fs::create_dir_all(self.tracker().parent().unwrap()).unwrap();
        let mut contents = TRACKER_HEADER.to_owned();
        for row in rows {
            contents.push_str(row);
            contents.push('\n');
        }
        fs::write(self.tracker(), contents).unwrap();
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        if let Some(base) = self.data.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }
}

fn app_row(num: u64, date: &str, status: &str, notes: &str) -> String {
    format!("| {num} | {date} | Company {num} | Engineer | 4/5 | {status} | | | {notes} |")
}

async fn request(app: Router, body: Option<&str>) -> (u16, Vec<u8>) {
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/followups/seed")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec())
}

async fn post(app: Router, body: Value) -> (u16, Value) {
    let (status, body) = request(app, Some(&body.to_string())).await;
    (status, serde_json::from_slice(&body).unwrap())
}

fn local_today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

fn add_days(day: &str, days: u64) -> String {
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .unwrap()
        .checked_add_days(Days::new(days))
        .unwrap()
        .format("%Y-%m-%d")
        .to_string()
}

#[tokio::test]
async fn ac_075_validates_json_and_row_number() {
    let roots = Roots::new();
    for raw in ["", "[]", "null", "not json"] {
        let (status, body) = request(roots.app(), (!raw.is_empty()).then_some(raw)).await;
        assert_eq!(status, 400);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error":"bad json"})
        );
    }

    for body in [
        json!({}),
        json!({"n":null}),
        json!({"n":[]}),
        json!({"n":{}}),
        json!({"n":"abc"}),
        json!({"n":"-1"}),
        json!({"n":1.5}),
    ] {
        let (status, response) = post(roots.app(), body).await;
        assert_eq!(status, 400);
        assert_eq!(response["error"], "n must be a tracker row number");
    }

    for (body, raw) in [(json!({"n":0}), "0"), (json!({"n":"0007"}), "0007")] {
        let (status, response) = post(roots.app(), body).await;
        assert_eq!(status, 400);
        assert_eq!(response["error"], format!("Invalid appNum: {raw}"));
        assert_eq!(response["code"], "USAGE");
    }
    assert!(!roots.log().exists());
}

#[tokio::test]
async fn ac_076_seeds_from_notes_and_fallback_dates() {
    let roots = Roots::new();
    roots.write_tracker(&[
        app_row(
            1,
            "2026-03-01",
            "Applied",
            "Applied 2026-03-05 via Greenhouse",
        ),
        app_row(2, "2026-04-04", "Applied", "No measured date in notes"),
        app_row(3, "", "Applied", "No dates"),
    ]);
    fs::create_dir_all(roots.data.join("config")).unwrap();
    fs::write(
        roots.data.join("config/profile.yml"),
        "followup_cadence:\n  applied_first_days: 9\n",
    )
    .unwrap();

    let (status, one) = post(roots.app(), json!({"n":1})).await;
    assert_eq!(status, 200);
    assert_eq!(one["seeded"], true);
    assert_eq!(one["appNum"], 1);
    assert_eq!(one["appliedDate"], "2026-03-05");
    assert_eq!(one["appDateSource"], "notes");
    assert_eq!(one["nextDate"], "2026-03-14");
    assert_eq!(one["setDate"], local_today());
    assert_eq!(
        one["pin"],
        format!("- next #1 2026-03-14 (set {})", local_today())
    );

    let (status, two) = post(roots.app(), json!({"n":"2"})).await;
    assert_eq!(status, 200);
    assert_eq!(two["appDateSource"], "evaluation-date");
    assert_eq!(two["appliedDate"], "2026-04-04");
    assert_eq!(two["nextDate"], "2026-04-13");

    let today = local_today();
    let (status, three) = post(roots.app(), json!({"n":3})).await;
    assert_eq!(status, 200);
    assert_eq!(three["appDateSource"], "today");
    assert_eq!(three["appliedDate"], today);
    assert_eq!(three["nextDate"], add_days(&today, 9));

    let log = fs::read_to_string(roots.log()).unwrap();
    assert!(log.starts_with(FOLLOWUPS_HEADER));
    assert!(log.contains(&one["pin"].as_str().unwrap().to_owned()));
    assert!(log.contains(&two["pin"].as_str().unwrap().to_owned()));
    assert!(log.contains(&three["pin"].as_str().unwrap().to_owned()));
    assert!(
        !log.contains("| 1 | 1 |"),
        "seeding must not record a sent follow-up"
    );
}

#[tokio::test]
async fn ac_077_recognizes_existing_and_redirected_activity() {
    let roots = Roots::new();
    roots.write_tracker(&[
        app_row(1, "2026-03-01", "Applied", ""),
        app_row(2, "2026-03-02", "Applied", ""),
        app_row(3, "2026-03-03", "Applied", ""),
    ]);
    let existing = format!(
        "{FOLLOWUPS_HEADER}- next #1 2026-04-01 (set 2026-03-01)\n| 1 | 2 | 2026-03-02 | Company 2 | Engineer | Email | | |\n- moved #30 → #3 (2026-03-04)\n- next #30 2026-04-02 (set 2026-03-04)\n"
    );
    fs::write(roots.log(), &existing).unwrap();

    for app_num in [1, 2, 3] {
        let (status, body) = post(roots.app(), json!({"n":app_num})).await;
        assert_eq!(status, 200);
        assert_eq!(body["seeded"], false);
        assert_eq!(body["reason"], "already-seeded");
        assert_eq!(body["pin"], Value::Null);
    }
    assert_eq!(fs::read_to_string(roots.log()).unwrap(), existing);
}

#[tokio::test]
async fn ac_078_honors_disabled_profile_and_selected_paths() {
    let roots = Roots::new();
    let selected_profile = PathBuf::from("profiles/selected.yml");
    fs::create_dir_all(roots.data.join("profiles")).unwrap();
    fs::write(
        roots.data.join(&selected_profile),
        "follow_ups:\n  enabled: false\n",
    )
    .unwrap();
    let (status, disabled) = post(roots.profile_app(Some(selected_profile)), json!({"n":1})).await;
    assert_eq!(status, 200);
    assert_eq!(disabled["seeded"], false);
    assert_eq!(disabled["reason"], "disabled");
    assert_eq!(disabled["pin"], Value::Null);
    assert!(
        !roots.tracker().exists(),
        "disabled mode must not read the tracker"
    );
    assert!(!roots.log().exists());

    roots.write_tracker(&[app_row(7, "2026-01-02", "Applied", "")]);
    let relative_log = PathBuf::from("selected/follow-ups.md");
    let selected_path = roots.code.join(&relative_log);
    let (status, seeded) = post(roots.followups_app(Some(relative_log)), json!({"n":7})).await;
    assert_eq!(status, 200);
    assert_eq!(seeded["seeded"], true);
    assert!(
        fs::read_to_string(selected_path)
            .unwrap()
            .contains("- next #7 ")
    );
    assert!(!roots.log().exists(), "the default log must stay untouched");
}

#[tokio::test]
async fn ac_079_preserves_seed_error_status_and_codes() {
    let roots = Roots::new();
    let (status, missing_tracker) = post(roots.app(), json!({"n":9})).await;
    assert_eq!(status, 404);
    assert_eq!(missing_tracker["code"], "ROW_NOT_FOUND");
    assert!(
        missing_tracker["error"]
            .as_str()
            .unwrap()
            .contains("Tracker not found")
    );

    roots.write_tracker(&[
        app_row(1, "2026-03-01", "Evaluated", ""),
        app_row(2, "2026-03-02", "Applied", "Applied 2026-02-31"),
        app_row(4, "2026-03-04", "Applied", ""),
    ]);
    for (body, expected_status, expected_code, message_fragment) in [
        (json!({"n":9}), 404, "ROW_NOT_FOUND", "not found"),
        (json!({"n":1}), 400, "NOT_APPLIED", "is not Applied"),
        (json!({"n":2}), 400, "INVALID_DATE", "impossible"),
    ] {
        let (status, response) = post(roots.app(), body).await;
        assert_eq!(status, expected_status);
        assert_eq!(response["code"], expected_code);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains(message_fragment)
        );
    }
    assert!(!roots.log().exists());

    #[cfg(unix)]
    {
        fs::create_dir(roots.log()).unwrap();
        let (status, response) = post(roots.app(), json!({"n":4})).await;
        assert_eq!(status, 500);
        assert_eq!(response["code"], "EISDIR");
    }
}
