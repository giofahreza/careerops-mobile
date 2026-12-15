use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{
    app_with_roots_and_profile_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
static REQUEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const TRACKER_HEADER: &str = "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|------|---------|------|-------|--------|-----|--------|-------|\n";

#[cfg(unix)]
fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(not(any(unix, windows)))]
fn create_file_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "file symlinks are unavailable",
    ))
}

struct EnvRestore {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvRestore {
    fn clear(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        // HTTP calls in this test binary are serialized while process-wide
        // tracker overrides are cleared for fixture isolation.
        unsafe { std::env::remove_var(key) };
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
            std::env::temp_dir().join(format!("career-ops-upskill-{}-{id}", std::process::id()));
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

    fn app(&self) -> axum::Router {
        app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
            None,
        )
    }

    async fn get(&self) -> (u16, Value) {
        self.get_uri("/api/upskill").await
    }

    async fn get_uri(&self, uri: &str) -> (u16, Value) {
        let response = self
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

    async fn post(&self, input: Value) -> (u16, Value) {
        let response = self
            .app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/upskill")
                    .header("host", "127.0.0.1:3000")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&input).unwrap()))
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

    async fn create_report(&self) -> (u16, Value) {
        let response = self
            .app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/upskill/report")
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
            format!("{TRACKER_HEADER}{}\n", rows.join("\n")),
        )
    }

    fn add_report(&self, number: usize, requirement_lines: &str) -> String {
        let name = format!("reports/{number:03}-co{number}-2026-01-0{number}.md");
        let body = format!(
            "# Report {number}\n\n## Machine Summary\n\n```yaml\nscore: 2.0\nhard_stops:\n  - Kubernetes experience missing\n  - Python delivery gap\n  - Snowflake platform knowledge\n  - Power BI analysis\n  - Go language experience\n  - Rust development\n  - TypeScript delivery\n  - SQL analysis\n  - Terraform automation\nsoft_gaps:\n  - Spark experience\nrequirement_importance:\n{requirement_lines}```\n"
        );
        self.write(&name, body);
        format!("[report](../{name})")
    }

    fn write_full_fixture(&self) -> bool {
        self.write(
            "cv.md",
            "## Skills\n- Kubernetes\n- Python\n<!-- Rust and TypeScript are not claimed -->\n",
        );
        self.write(
            "config/profile.yml",
            "skills:\n  k8s: expert\n  Python: advanced\n# Go and TypeScript are not claimed\n",
        );
        self.write(
            "outside.md",
            "## Machine Summary\n\n```yaml\nscore: 1.0\nhard_stops: [Java]\n```\n",
        );
        let mut rows = Vec::new();
        for number in 1..=5 {
            let requirements = match number {
                1 => {
                    "  - requirement: Kubernetes evidence\n    importance: critical\n    match: partial\n  - requirement: Kubernetes evidence\n    importance: high\n    match: missing\n"
                }
                2 => {
                    "  - requirement: K8s experience\n    importance: high\n    match: partial\n  - requirement: People management\n    importance: high\n    match: partial\n"
                }
                5 => {
                    "  - requirement: Team manages distributed engineers\n    importance: high\n    match: missing\n"
                }
                _ => {
                    "  - requirement: Go requirements\n    importance: medium\n    match: missing\n"
                }
            };
            let report = self.add_report(number, requirements);
            let company = match number {
                3 => "Power   BI".to_owned(),
                4 => "Python".to_owned(),
                5 => "  SNOWFLAKE   ".to_owned(),
                _ => format!("Co{number}"),
            };
            let status = match number {
                1 => "SKIP",
                2 => "Discarded",
                5 => "SKIP",
                _ => "Evaluated",
            };
            let score = if number == 1 {
                "3.5/5"
            } else if number == 2 {
                "N/A"
            } else if number == 4 {
                "4.2/5"
            } else {
                "2.5/5"
            };
            rows.push(format!("| {number} | 2026-01-0{number} | {company} | Engineer | {score} | {status} | - | {report} | fixture |"));
        }

        rows.push("| 6 | 2026-01-06 | Missing | Engineer | 3/5 | Evaluated | - | [report](../reports/not-created.md) | fixture |".to_owned());
        rows.push("| 7 | 2026-01-07 | Traversal | Engineer | 3/5 | Evaluated | - | [report](../outside.md) | fixture |".to_owned());
        let escape = self.data.join("reports/escape.md");
        let outside = self.data.join("outside.md");
        if create_file_symlink(&outside, &escape).is_ok() {
            rows.push("| 8 | 2026-01-08 | Symlink | Engineer | 3/5 | Evaluated | - | [report](../reports/escape.md) | fixture |".to_owned());
        }
        rows.push("| 9 | 2026-01-09 | Co1 | Engineer | N/A | Evaluated | - | [report](/reports/001-co1-2026-01-01.md) | fixture |".to_owned());
        self.write_tracker(&rows);
        rows.len() == 9
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn legacy_upskill(root: &Path) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../career-ops-1.41.0/upskill.mjs");
    let output = Command::new("node")
        .arg(script)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
        .env_clear()
        .env("CAREER_OPS_ROOT", root)
        .output()
        .expect("Node is available for the legacy parity oracle");
    assert!(
        output.status.success(),
        "legacy upskill failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "legacy upskill returned invalid JSON: {error}: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn legacy_upskill_min_reports(root: &Path, min_reports: &str) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../career-ops-1.41.0/upskill.mjs");
    let output = Command::new("node")
        .arg(script)
        .arg("--min-reports")
        .arg(min_reports)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
        .env_clear()
        .env("CAREER_OPS_ROOT", root)
        .output()
        .expect("Node is available for the legacy min-reports parity oracle");
    assert!(
        output.status.success(),
        "legacy upskill --min-reports failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "legacy min-reports upskill returned invalid JSON: {error}: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn legacy_targeted_upskill(root: &Path, jd_text: &str) -> Value {
    let input = root.join("targeted-jd.txt");
    fs::write(&input, jd_text).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../career-ops-1.41.0/upskill.mjs");
    let output = Command::new("node")
        .arg(script)
        .arg("--url-text")
        .arg(&input)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
        .env_clear()
        .env("CAREER_OPS_ROOT", root)
        .output()
        .expect("Node is available for the legacy targeted-upskill parity oracle");
    assert!(
        output.status.success(),
        "legacy targeted upskill failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "legacy targeted upskill returned invalid JSON: {error}: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[tokio::test]
async fn ac_277_returns_legacy_envelope_and_handles_missing_or_insufficient_data() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    let (status, missing) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(missing["available"], true);
    assert_eq!(missing["reason"], Value::Null);
    assert_eq!(
        missing["data"]["error"],
        "No applications tracker found. Run some evaluations first."
    );

    root.write_tracker(&[
        "| 1 | 2026-01-01 | Acme | Engineer | 3/5 | Evaluated | - | - | fixture |".to_owned(),
    ]);
    let tracker_before = fs::read(root.data.join("data/applications.md")).unwrap();
    let (status, insufficient) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(insufficient["available"], true);
    assert_eq!(insufficient["data"]["current"], 0);
    assert_eq!(insufficient["data"]["threshold"], 5);
    assert_eq!(
        tracker_before,
        fs::read(root.data.join("data/applications.md")).unwrap()
    );

    let unreadable = Root::new();
    fs::create_dir_all(unreadable.data.join("data/applications.md")).unwrap();
    let (status, failed) = unreadable.get().await;
    assert_eq!(status, 200);
    assert_eq!(failed["available"], false);
    assert_eq!(failed["reason"], "unparseable");
    assert_eq!(failed["data"], Value::Null);
}

#[tokio::test]
async fn ac_278_matches_legacy_report_aggregation_and_confines_report_links() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    let had_symlink = root.write_full_fixture();
    let (status, native) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(native["available"], true);
    let legacy = legacy_upskill(&root.data);
    assert_eq!(native["data"], legacy);
    assert_eq!(
        native["data"]["metadata"]["reportsLinked"],
        if had_symlink { 9 } else { 8 }
    );
    assert_eq!(native["data"]["metadata"]["reportsRead"], 6);
    assert_eq!(native["data"]["metadata"]["reportsScored"], 6);
    assert!(
        native["data"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["skill"] == "SQL")
    );
    assert!(
        !native["data"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["skill"] == "Snowflake")
    );
}

#[tokio::test]
async fn ac_279_suppresses_known_skills_and_reports_company_exclusions() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    root.write_full_fixture();
    let (status, value) = root.get().await;
    assert_eq!(status, 200);
    let data = &value["data"];
    let known = data["excludedAsKnown"].as_array().unwrap();
    assert!(known.iter().any(|entry| entry["skill"] == "Kubernetes"));
    assert!(known.iter().any(|entry| entry["skill"] == "Python"));
    let companies = data["excludedAsCompanyName"].as_array().unwrap();
    assert!(companies.iter().any(|entry| entry["skill"] == "Snowflake"));
    assert!(companies.iter().any(|entry| entry["skill"] == "Power BI"));
    assert!(!companies.iter().any(|entry| entry["skill"] == "Python"));
    let gaps = data["gaps"].as_array().unwrap();
    assert!(gaps.iter().any(|gap| gap["skill"] == "Rust"));
    assert!(gaps.iter().any(|gap| gap["skill"] == "TypeScript"));
    assert!(
        !data["knownSkills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|skill| skill == "Rust" || skill == "TypeScript")
    );
}

#[tokio::test]
async fn ac_280_ranks_recent_skip_blockers_with_legacy_grouping_and_nudges() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    root.write_full_fixture();
    let (status, value) = root.get().await;
    assert_eq!(status, 200);
    let blockers = value["data"]["skipBlockers"]["blockers"]
        .as_array()
        .unwrap();
    let kubernetes = blockers
        .iter()
        .find(|blocker| blocker["label"] == "Kubernetes")
        .unwrap();
    assert_eq!(kubernetes["skips"], 2);
    assert_eq!(kubernetes["missing"], 1);
    assert_eq!(kubernetes["partial"], 1);
    assert_eq!(kubernetes["nudge"], "evidence");
    assert_eq!(kubernetes["reports"], serde_json::json!([2, 1]));
    let people = blockers
        .iter()
        .find(|blocker| blocker["label"] == "People management")
        .unwrap();
    assert_eq!(people["kind"], "theme");
}

#[tokio::test]
async fn ac_281_analyzes_pasted_jd_with_legacy_skill_suppression() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    root.write("cv.md", "## Skills\n- Python\n- Go\n");
    root.write("config/profile.yml", "skills:\n  rust: expert\n");
    let jd_text =
        "We need a backend engineer with Python, Go, Rust, Kubernetes, and TypeScript experience.";
    let (status, native) = root.post(serde_json::json!({"jdText": jd_text})).await;
    assert_eq!(status, 200);
    assert_eq!(native["available"], true);
    assert_eq!(native["reason"], Value::Null);
    assert_eq!(native["data"]["mode"], "targeted");
    assert_eq!(native["data"]["source"], "pasted-text");

    let legacy = legacy_targeted_upskill(&root.data, jd_text);
    for key in ["mode", "gaps", "excludedAsKnown", "knownSkills"] {
        assert_eq!(native["data"][key], legacy[key], "field {key}");
    }
    assert_eq!(
        native["data"]["excludedAsKnown"],
        serde_json::json!([
            {"skill":"Python"},
            {"skill":"Rust"},
            {"skill":"Go"}
        ])
    );
    assert!(
        native["data"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["skill"] == "Kubernetes")
    );
    assert!(
        native["data"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["skill"] == "TypeScript")
    );
    assert_eq!(
        fs::read(root.data.join("cv.md")).unwrap(),
        b"## Skills\n- Python\n- Go\n"
    );
}

#[tokio::test]
async fn ac_282_rejects_bad_targeted_inputs_and_unsafe_url_fetches() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    let (status, missing) = root.post(serde_json::json!({})).await;
    assert_eq!(status, 400);
    assert_eq!(missing["available"], false);
    assert_eq!(missing["reason"], "invalid-input");
    assert_eq!(missing["data"], Value::Null);

    let (status, ambiguous) = root
        .post(serde_json::json!({"url":"https://jobs.example.test/1","jdText":"JD"}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(ambiguous["reason"], "invalid-input");

    let (status, empty) = root.post(serde_json::json!({"jdText":" \n "})).await;
    assert_eq!(status, 400);
    assert_eq!(empty["reason"], "invalid-input");

    let (status, local_file_url) = root
        .post(serde_json::json!({"url":"file:///etc/passwd"}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(local_file_url["reason"], "invalid-input");

    let (status, oversized) = root
        .post(serde_json::json!({"jdText":"x".repeat(1024 * 1024)}))
        .await;
    assert_eq!(status, 413);
    assert_eq!(oversized["reason"], "invalid-input");

    let (status, private_url) = root
        .post(serde_json::json!({"url":"http://127.0.0.1:9/job/1"}))
        .await;
    assert_eq!(status, 502);
    assert_eq!(private_url["reason"], "fetch-failed");

    let (status, server_path) = root
        .post(serde_json::json!({"filePath":"/etc/passwd"}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(server_path["reason"], "invalid-input");
}

#[tokio::test]
async fn ac_283_generates_and_persists_the_deterministic_report() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    root.write_full_fixture();
    let (status, aggregate) = root.get().await;
    assert_eq!(status, 200);

    let (status, response) = root.create_report().await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["ok"], true);
    let date = response["date"].as_str().expect("report date");
    assert_eq!(response["path"], format!("data/upskill/report-{date}.md"));
    let report = response["report"].as_str().expect("report Markdown");
    for heading in [
        "# Skill-Gap Analysis -- ",
        "## Gap Heatmap",
        "## Already Covered",
        "## Suggested Order",
        "## Learning Plan",
    ] {
        assert!(report.contains(heading), "missing {heading:?}");
    }
    assert!(!report.contains("## Diff vs Previous Report"));
    assert!(report.contains("Synthesis:** skipped"));
    assert!(report.contains("Learning Plan skipped — no live web-search results available this run; the gap heatmap and Suggested Order above stand on their own."));

    let expected_summary = format!(
        "{} reports, {} distinct gaps",
        aggregate["data"]["metadata"]["reportsScored"]
            .as_u64()
            .unwrap(),
        aggregate["data"]["gaps"].as_array().unwrap().len()
    );
    assert!(
        response["summary"]["oneLine"]
            .as_str()
            .unwrap()
            .starts_with(&expected_summary)
    );
    let top_gaps = response["summary"]["topGaps"].as_array().unwrap();
    assert!(top_gaps.len() <= 3);
    assert!(
        top_gaps
            .iter()
            .all(|gap| gap["evidence"].as_str().unwrap().starts_with("named in "))
    );

    let path = root.data.join(response["path"].as_str().unwrap());
    assert_eq!(fs::read_to_string(path).unwrap(), report);
}

#[tokio::test]
async fn ac_284_compares_latest_prior_report_by_schema() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    root.write_full_fixture();
    root.write(
        "data/upskill/report-2026-10-01.md",
        "# Older\n\n**Schema:** v99\n\n## Gap Heatmap\n\n| Tier | Skill | Evidence | Source |\n| --- | --- | --- | --- |\n| High | OlderOnly | — | tracker |\n",
    );
    root.write(
        "data/upskill/report-2026-11-01.md",
        "# Previous\n\n**Schema:** v2\n\n## Gap Heatmap\n\n| Tier | Skill | Evidence | Source |\n| --- | --- | --- | --- |\n| High | Kubernetes | named in 3/5 low-fit reports | tracker |\n| High | Rust | named in 3/5 low-fit reports | tracker |\n| Medium | Airflow | named in 2/5 low-fit reports | tracker |\n",
    );

    let (status, response) = root.create_report().await;
    assert_eq!(status, 200, "{response}");
    let diff = &response["summary"]["diff"];
    assert_eq!(diff["previousDate"], "2026-11-01");
    assert_eq!(diff["comparable"], true);
    assert!(
        diff["closed"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("Kubernetes"))
    );
    assert!(
        diff["closed"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("Airflow"))
    );
    assert!(
        diff["stillOpen"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("Rust"))
    );
    assert!(
        diff["new"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("SQL"))
    );
    assert!(
        response["report"]
            .as_str()
            .unwrap()
            .contains("Since 2026-11-01:")
    );

    root.write(
        "data/upskill/report-2026-11-01.md",
        "# Previous\n\n**Schema:** v1\n\n## Gap Heatmap\n\n| Tier | Skill | Evidence | Source |\n| --- | --- | --- | --- |\n| High | OldSchemaSkill | — | tracker |\n",
    );
    let (status, mismatched) = root.create_report().await;
    assert_eq!(status, 200, "{mismatched}");
    assert_eq!(mismatched["summary"]["diff"]["comparable"], false);
    assert_eq!(mismatched["summary"]["diff"]["previousSchema"], "1");
    assert!(
        mismatched["report"]
            .as_str()
            .unwrap()
            .contains("previous report used schema v1 — not comparable")
    );
}

#[tokio::test]
async fn ac_285_refuses_incomplete_data_and_symlink_targets() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    let (status, missing) = root.create_report().await;
    assert_eq!(status, 422);
    assert_eq!(missing["ok"], false);
    assert!(!root.data.join("data/upskill").exists());

    root.write_tracker(&[
        "| 1 | 2026-01-01 | Acme | Engineer | 3/5 | Evaluated | - | - | fixture |".to_owned(),
    ]);
    let (status, insufficient) = root.create_report().await;
    assert_eq!(status, 422);
    assert_eq!(insufficient["reason"], "insufficient-data");
    assert!(!root.data.join("data/upskill").exists());

    root.write_full_fixture();
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let report_dir = root.data.join("data/upskill");
    fs::create_dir_all(&report_dir).unwrap();
    let outside = root.base.join("outside-report.md");
    fs::write(&outside, "outside bytes").unwrap();
    let report_path = report_dir.join(format!("report-{date}.md"));
    if create_file_symlink(&outside, &report_path).is_ok() {
        let (status, refused) = root.create_report().await;
        assert_eq!(status, 500);
        assert_eq!(refused["ok"], false);
        assert_eq!(fs::read(&outside).unwrap(), b"outside bytes");
        assert!(
            fs::symlink_metadata(report_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}

#[tokio::test]
async fn ac_286_exposes_the_min_reports_threshold_over_http() {
    let _lock = REQUEST_LOCK.lock().await;
    let _tracker = EnvRestore::clear("CAREER_OPS_TRACKER");
    let root = Root::new();
    root.write_full_fixture();

    let (status, lower) = root.get_uri("/api/upskill?minReports=1").await;
    assert_eq!(status, 200);
    assert_eq!(lower["data"], legacy_upskill_min_reports(&root.data, "1"));

    let (status, higher) = root.get_uri("/api/upskill?minReports=7").await;
    assert_eq!(status, 200);
    assert_eq!(higher["data"]["current"], 6);
    assert_eq!(higher["data"]["threshold"], 7);

    for query in [
        "minReports=0",
        "minReports=-1",
        "minReports=2.5",
        "minReports=18446744073709551616",
        "other=1",
        "minReports=2&minReports=3",
    ] {
        let (status, response) = root.get_uri(&format!("/api/upskill?{query}")).await;
        assert_eq!(status, 400, "query {query}: {response}");
        assert_eq!(response["available"], false);
        assert_eq!(response["reason"], "invalid-input");
        assert_eq!(response["data"], Value::Null);
    }
}
