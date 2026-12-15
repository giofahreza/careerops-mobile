#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::to_bytes,
    http::{Method, Request},
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
#[cfg(unix)]
use tokio::sync::Mutex;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
#[cfg(unix)]
static CLI_ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "career-ops-application-kit-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn kits(&self) -> PathBuf {
        self.0.join("data/application-kits")
    }

    async fn get(&self) -> (u16, Value) {
        self.send(Method::GET, json!({})).await
    }

    async fn send(&self, method: Method, body: Value) -> (u16, Value) {
        let response = app_with_data_root(AccessPolicy::default(), self.0.clone())
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/api/application-kit")
                    .header("host", "127.0.0.1:3000")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = if body.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        (status, body)
    }
}

#[cfg(unix)]
struct PathRestore(Option<OsString>);

#[cfg(unix)]
impl Drop for PathRestore {
    fn drop(&mut self) {
        unsafe {
            if let Some(path) = self.0.take() {
                std::env::set_var("PATH", path);
            } else {
                std::env::remove_var("PATH");
            }
        }
    }
}

#[cfg(unix)]
struct ModelRestore(Option<OsString>);

#[cfg(unix)]
impl Drop for ModelRestore {
    fn drop(&mut self) {
        unsafe {
            if let Some(model) = self.0.take() {
                std::env::set_var("ANTHROPIC_MODEL", model);
            } else {
                std::env::remove_var("ANTHROPIC_MODEL");
            }
        }
    }
}

#[cfg(unix)]
fn install_fake_claude(root: &Root) -> PathRestore {
    let output = r#"{"company":"Acme","role":"Engineer","fitSummary":"Supported by CV","matchScore":8,"gaps":["Needs review"],"answers":[{"question":"Years?","answer":"5","needsConfirmation":false}],"coverLetter":"Truthful letter","tailoredCvMarkdown":"  ","outreach":{"linkedinRecruiterNote":"Hello"}}"#;
    let model_file = root.0.join("model-used");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' '{output}'\nprintf '%s' \"$ANTHROPIC_MODEL\" > '{}'\n",
        model_file.display()
    );
    install_cli_script(root, &script)
}

#[cfg(unix)]
fn install_cli_script(root: &Root, script: &str) -> PathRestore {
    let bin = root.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let executable = bin.join("claude");
    fs::write(&executable, script).unwrap();
    let mut permissions = fs::metadata(&executable).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&executable, permissions).unwrap();
    let old = std::env::var_os("PATH");
    let mut paths = vec![bin];
    if let Some(path) = old.as_deref() {
        paths.extend(std::env::split_paths(path));
    }
    unsafe { std::env::set_var("PATH", std::env::join_paths(paths).unwrap()) };
    PathRestore(old)
}

fn initial_kit() -> Value {
    json!({
        "id":"kit-1",
        "company":"Example Co",
        "role":"Engineer",
        "createdAt":"2026-11-18T00:00:00.000Z",
        "appliedAt":null,
        "fitSummary":"",
        "matchScore":null,
        "gaps":[],
        "answers":[],
        "coverLetter":"",
        "tailoredCvMarkdown":"# CV",
        "cvFile":"data/application-kits/kit-1-cv.md"
    })
}

fn tracker_header() -> &'static str {
    "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|------|---------|------|-------|--------|-----|--------|-------|\n"
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn ac_165_get_lists_kits_newest_first_and_empty_when_missing() {
    let root = Root::new();
    assert_eq!(root.get().await, (200, json!({"kits": []})));

    fs::create_dir_all(root.kits()).unwrap();
    let older = json!({"id":"older","company":"Example","createdAt":"2026-01-03T00:00:00.000Z"});
    let newer = json!({"id":"newer","company":"Acme","createdAt":"2026-11-18T00:00:00.000Z"});
    fs::write(root.kits().join("older.json"), older.to_string()).unwrap();
    fs::write(root.kits().join("newer.json"), newer.to_string()).unwrap();
    fs::write(root.kits().join("empty.json"), "null\n").unwrap();
    fs::write(root.kits().join("notes.txt"), "not JSON and ignored").unwrap();

    let (status, body) = root.get().await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"kits": [newer, older]}));
}

#[tokio::test]
async fn ac_166_get_reports_corrupt_saved_kit() {
    let root = Root::new();
    fs::create_dir_all(root.kits()).unwrap();
    fs::write(root.kits().join("corrupt.json"), "{\n").unwrap();

    let (status, body) = root.get().await;
    assert_eq!(status, 500);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("Failed to read or parse saved kit corrupt.json:")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_171_post_generates_normalizes_and_persists_kit() {
    let _env_lock = CLI_ENV_LOCK.lock().await;
    let root = Root::new();
    fs::write(
        root.0.join("cv.md"),
        "# Candidate CV\nTruthful experience\n",
    )
    .unwrap();
    fs::create_dir_all(root.0.join("config")).unwrap();
    fs::write(
        root.0.join("config/profile.yml"),
        "name: Candidate\nspend_tier: economy\n",
    )
    .unwrap();
    let old_model = std::env::var_os("ANTHROPIC_MODEL");
    unsafe { std::env::remove_var("ANTHROPIC_MODEL") };
    let _model = ModelRestore(old_model);
    let _path = install_fake_claude(&root);

    let (status, body) = root
        .send(
            Method::POST,
            json!({"jobDescription":"Engineer role","formQuestions":"Years?","cliId":"claude"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let kit = &body["kit"];
    assert_eq!(kit["company"], "Acme");
    assert_eq!(kit["matchScore"], 5.0);
    assert_eq!(kit["answers"][0]["needsConfirmation"], false);
    assert_eq!(
        kit["tailoredCvMarkdown"],
        "# Candidate CV\nTruthful experience\n"
    );
    assert_eq!(kit["outreach"]["linkedinRecruiterNote"], "Hello");
    assert_eq!(kit["outreach"]["postApplicationEmail"], "");
    let id = kit["id"].as_str().unwrap();
    let saved = fs::read_to_string(root.kits().join(format!("{id}.json"))).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), *kit);
    let cv_file = kit["cvFile"].as_str().unwrap();
    assert_eq!(
        fs::read_to_string(root.0.join(cv_file)).unwrap(),
        kit["tailoredCvMarkdown"]
    );
    assert_eq!(
        fs::read_to_string(root.0.join("model-used")).unwrap(),
        "claude-haiku-5-5"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_171_post_rejects_missing_sources_and_invalid_input() {
    let _env_lock = CLI_ENV_LOCK.lock().await;
    let root = Root::new();
    let _path = install_fake_claude(&root);

    let (status, body) = root
        .send(
            Method::POST,
            json!({"jobDescription":"  ","cliId":"claude"}),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "Paste the job description first.");

    let (status, body) = root
        .send(
            Method::POST,
            json!({"jobDescription":"Engineer role","cliId":"claude"}),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "Create cv.md first.");
}

#[tokio::test]
async fn ac_171_post_enforces_input_limit_before_cli_resolution() {
    let root = Root::new();
    let (status, body) = root
        .send(
            Method::POST,
            json!({
                "jobDescription": "x".repeat(100_001),
                "cliId": "not-installed"
            }),
        )
        .await;

    assert_eq!(status, 413);
    assert_eq!(body["error"], "The pasted content is too large.");
    assert!(!root.kits().exists());
}

#[cfg(unix)]
#[tokio::test]
async fn ac_171_post_reports_cli_failure_without_persisting_a_kit() {
    let _env_lock = CLI_ENV_LOCK.lock().await;
    let root = Root::new();
    fs::write(root.0.join("cv.md"), "# Candidate CV\n").unwrap();
    fs::create_dir_all(root.0.join("config")).unwrap();
    fs::write(root.0.join("config/profile.yml"), "name: Candidate\n").unwrap();
    let _path = install_cli_script(
        &root,
        "#!/bin/sh\nprintf 'controlled cli failure' >&2\nexit 7\n",
    );

    let (status, body) = root
        .send(
            Method::POST,
            json!({"jobDescription":"Engineer role","cliId":"claude"}),
        )
        .await;

    assert_eq!(status, 500);
    assert_eq!(body["error"], "controlled cli failure");
    assert!(!root.kits().exists());
}

#[cfg(unix)]
#[tokio::test]
async fn ac_171_post_rejects_generated_content_over_limit_without_persisting() {
    let _env_lock = CLI_ENV_LOCK.lock().await;
    let root = Root::new();
    fs::write(root.0.join("cv.md"), "# Candidate CV\n").unwrap();
    fs::create_dir_all(root.0.join("config")).unwrap();
    fs::write(root.0.join("config/profile.yml"), "name: Candidate\n").unwrap();
    let model_output = json!({
        "company": "Acme",
        "role": "Engineer",
        "coverLetter": "x".repeat(40_001)
    })
    .to_string();
    let script = format!("#!/bin/sh\nprintf '%s\\n' '{model_output}'\n");
    let _path = install_cli_script(&root, &script);

    let (status, body) = root
        .send(
            Method::POST,
            json!({"jobDescription":"Engineer role","cliId":"claude"}),
        )
        .await;

    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "Generated application kit failed validation: coverLetter is too large."
    );
    assert!(!root.kits().exists());
}

#[tokio::test]
async fn ac_172_patch_rejects_invalid_values_without_changing_files() {
    let root = Root::new();
    fs::create_dir_all(root.kits()).unwrap();
    let kit_path = root.kits().join("kit-1.json");
    fs::write(&kit_path, initial_kit().to_string()).unwrap();
    let before = fs::read(&kit_path).unwrap();

    let (status, body) = root
        .send(Method::PATCH, json!({"id":"kit-1","extra":true}))
        .await;
    assert_eq!(status, 400);
    assert!(body["error"].as_str().is_some());
    assert_eq!(fs::read(kit_path).unwrap(), before);
}

#[tokio::test]
async fn ac_172_patch_enforces_payload_and_field_limits_before_writing() {
    let root = Root::new();
    fs::create_dir_all(root.kits()).unwrap();
    let kit_path = root.kits().join("kit-1.json");
    fs::write(&kit_path, initial_kit().to_string()).unwrap();
    let before = fs::read(&kit_path).unwrap();

    let (status, body) = root
        .send(
            Method::PATCH,
            json!({"id":"kit-1","coverLetter":"x".repeat(120_001)}),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "Request body is too large.");

    let (status, body) = root
        .send(
            Method::PATCH,
            json!({"id":"kit-1","coverLetter":"x".repeat(40_001)}),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "coverLetter is too large.");

    let (status, body) = root
        .send(
            Method::PATCH,
            json!({
                "id":"kit-1",
                "answers": (0..=100)
                    .map(|_| json!({"question":"Q","answer":"A"}))
                    .collect::<Vec<_>>()
            }),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "answers contains too many entries.");
    assert_eq!(fs::read(kit_path).unwrap(), before);
}

#[tokio::test]
async fn ac_172_patch_maps_missing_and_corrupt_kit_errors() {
    let root = Root::new();
    fs::create_dir_all(root.kits()).unwrap();

    let (status, body) = root.send(Method::PATCH, json!({"id":"missing-kit"})).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"], "Application kit not found.");

    fs::write(root.kits().join("corrupt-kit.json"), "{").unwrap();
    let (status, body) = root.send(Method::PATCH, json!({"id":"corrupt-kit"})).await;
    assert_eq!(status, 500);
    assert_eq!(body["error"], "Application kit is invalid or unreadable.");
}

#[tokio::test]
async fn ac_173_patch_tracker_ambiguity_fails_without_mutating_kit_or_tracker() {
    let root = Root::new();
    fs::create_dir_all(root.kits()).unwrap();
    let kit_path = root.kits().join("kit-1.json");
    fs::write(&kit_path, initial_kit().to_string()).unwrap();
    fs::create_dir_all(root.0.join("data")).unwrap();
    let tracker_path = root.0.join("data/applications.md");
    fs::write(
        &tracker_path,
        format!(
            "{}| 1 | 2026-11-18 | Example Co | Engineer |  | Evaluated | ❌ | reports/001-example.md | First row |\n| 2 | 2026-11-19 | Example Co | Engineer |  | Evaluated | ❌ | reports/002-example.md | Second row |\n",
            tracker_header()
        ),
    )
    .unwrap();
    let kit_before = fs::read(&kit_path).unwrap();
    let tracker_before = fs::read(&tracker_path).unwrap();

    let (status, body) = root
        .send(Method::PATCH, json!({"id":"kit-1","coverLetter":"Edited"}))
        .await;

    assert_eq!(status, 500);
    assert_eq!(
        body["error"],
        "The tracker update failed. Check data/applications.md before you retry."
    );
    assert_eq!(fs::read(kit_path).unwrap(), kit_before);
    assert_eq!(fs::read(tracker_path).unwrap(), tracker_before);
}

#[tokio::test]
async fn ac_173_patch_updates_existing_tracker_row_and_persists_edits() {
    let root = Root::new();
    fs::create_dir_all(root.kits()).unwrap();
    fs::write(root.kits().join("kit-1.json"), initial_kit().to_string()).unwrap();
    fs::create_dir_all(root.0.join("data")).unwrap();
    fs::write(
        root.0.join("data/applications.md"),
        format!(
            "{}| 2 | 2026-11-18 | Example Co | Engineer |  | Evaluated | ❌ | reports/002-example.md | Existing row |\n",
            tracker_header()
        ),
    )
    .unwrap();

    let (status, body) = root
        .send(
            Method::PATCH,
            json!({"id":"kit-1","coverLetter":"A truthful letter.","answers":[{"question":"Why?","answer":"Because","needsConfirmation":false}]}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["kit"]["coverLetter"], "A truthful letter.");
    assert_eq!(body["kit"]["coverLetterUsed"], "A truthful letter.");
    assert_eq!(body["kit"]["trackerNum"], 2);
    assert_eq!(body["trackerInfo"]["rowNum"], 2);
    assert!(body["kit"]["appliedAt"].as_str().is_some());
    let tracker = fs::read_to_string(root.0.join("data/applications.md")).unwrap();
    assert!(tracker.contains("| Applied |"));
    assert!(tracker.contains("Application kit: kit-1"));
    let status_log = fs::read_to_string(root.0.join("data/status-log.tsv")).unwrap();
    assert!(status_log.contains("\tApplied\tweb\t"));
}

#[tokio::test]
async fn ac_173_patch_creates_report_and_tracker_row_when_no_match_exists() {
    let root = Root::new();
    fs::create_dir_all(root.kits()).unwrap();
    let mut kit = initial_kit();
    kit["company"] = json!("New Co");
    kit["role"] = json!("Designer");
    fs::write(root.kits().join("kit-1.json"), kit.to_string()).unwrap();
    fs::create_dir_all(root.0.join("data")).unwrap();
    fs::write(root.0.join("data/applications.md"), tracker_header()).unwrap();

    let (status, body) = root
        .send(Method::PATCH, json!({"id":"kit-1","coverLetter":"Letter"}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["kit"]["trackerNum"], 1);
    let report_link = body["kit"]["reportLink"].as_str().unwrap();
    assert!(root.0.join(report_link).is_file());
    let tracker = fs::read_to_string(root.0.join("data/applications.md")).unwrap();
    assert!(tracker.contains("New Co"));
    assert!(tracker.contains("Designer"));
    assert!(tracker.contains("| Applied |"));
    assert!(tracker.contains("Application kit: kit-1"));
}
