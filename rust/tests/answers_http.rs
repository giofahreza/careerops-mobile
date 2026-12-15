use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use career_ops_server::{
    app_with_data_root, app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-answers-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn report(&self, name: &str, content: &str) -> PathBuf {
        let path = self.0.join("reports").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn tracker_row(&self, application: &str, report_link: &str) {
        let path = self.0.join("data/applications.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let row = format!(
            "| {application} | 2026-01-01 | Acme | Engineer | - | Applied | - | [report]({report_link}) | - |\n"
        );
        if path.exists() {
            use std::io::Write;
            fs::OpenOptions::new()
                .append(true)
                .open(path)
                .unwrap()
                .write_all(row.as_bytes())
                .unwrap();
        } else {
            fs::write(
                path,
                format!(
                    "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n{row}"
                ),
            )
            .unwrap();
        }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn get(root: &TempRoot, uri: &str) -> (u16, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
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
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn post_raw(root: &TempRoot, uri: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn post(root: &TempRoot, uri: &str, value: &Value) -> (u16, Vec<u8>) {
    post_raw(root, uri, value.to_string().as_bytes()).await
}

async fn get_with_code_root(root: &TempRoot, code_root: &Path, uri: &str) -> (u16, Vec<u8>) {
    let response = app_with_roots(
        AccessPolicy::default(),
        Ok(DataRoots {
            data_root: root.0.clone(),
            code_root: code_root.to_path_buf(),
        }),
    )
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
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

fn json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn ac_094_requires_number_and_resolves_report() {
    let root = TempRoot::new();
    root.tracker_row("7", "../reports/99-linked.md");
    root.report(
        "99-linked.md",
        "## Application Answers\n\n**Date:** 2026-01-02\n**State:** submitted\n\n### Free-text answers\n\n1. **Why this role?**\n\n> Linked report answer\n",
    );
    root.report(
        "7-fallback.md",
        "## Application Answers\n\n**Date:** 2026-01-03\n**State:** filled\n\n### Free-text answers\n\n1. **Why this role?**\n\n> Fallback answer\n",
    );
    root.tracker_row("8", "../reports/8-RESERVED.md");
    root.report("8-RESERVED.md", "reserved placeholder");
    root.report(
        "8-fallback.md",
        "## Application Answers\n\n**Date:** 2026-01-04\n**State:** filled\n\n### Free-text answers\n\n1. **Fallback?**\n\n> Numbered fallback answer\n",
    );

    let (missing_status, missing_body) = get(&root, "/api/answers").await;
    assert_eq!(missing_status, 400);
    assert_eq!(json(&missing_body)["error"], "a report number is required");

    let (status, body) = get(&root, "/api/answers?n=7").await;
    assert_eq!(status, 200);
    let value = json(&body);
    assert_eq!(value["date"], "2026-01-02");
    assert_eq!(value["freeText"][0]["answer"], "Linked report answer");

    let (fallback_status, fallback_body) = get(&root, "/api/answers?n=8").await;
    assert_eq!(fallback_status, 200);
    assert_eq!(
        json(&fallback_body)["freeText"][0]["answer"],
        "Numbered fallback answer"
    );

    let (invalid_status, invalid_body) = get(&root, "/api/answers?n=abc").await;
    assert_eq!(invalid_status, 404);
    assert_eq!(json(&invalid_body)["error"], "no report found for #abc");

    let (missing_report_status, missing_report_body) = get(&root, "/api/answers?n=999").await;
    assert_eq!(missing_report_status, 404);
    assert_eq!(
        json(&missing_report_body)["error"],
        "no report found for #999"
    );
}

#[tokio::test]
async fn ac_095_returns_saved_answer_snapshot() {
    let root = TempRoot::new();
    root.tracker_row("12", "../reports/12-acme.md");
    root.report(
        "12-acme.md",
        concat!(
            "# Report\r\n\r\n",
            "## Application Answers\r\n\r\n",
            "**Date:** 2026-06-30\r\n",
            "**State:** submitted\r\n\r\n",
            "### Free-text answers\r\n\r\n",
            "1. **Describe your impact in under 150 words.**\r\n\r\n",
            "> Improved the release path.\r\n",
            "> Reduced manual review.\r\n\r\n",
            "2. **What did you learn?**\r\n\r\n",
            "> To make the safe path easy.\r\n\r\n",
            "### Selections made\r\n\r\n",
            "1. **Work authorization:** Yes\r\n",
        ),
    );

    let (status, body) = get(&root, "/api/answers?n=12").await;
    let value = json(&body);
    assert_eq!(status, 200);
    assert_eq!(value["present"], true);
    assert_eq!(value["date"], "2026-06-30");
    assert_eq!(value["state"], "submitted");
    assert_eq!(value["source"], "saved");
    assert_eq!(
        value["freeText"][0]["question"],
        "Describe your impact in under 150 words."
    );
    assert_eq!(
        value["freeText"][0]["answer"],
        "Improved the release path.\nReduced manual review."
    );
    assert_eq!(value["freeText"][0]["maxWords"], 150);
    assert_eq!(value["freeText"][1]["question"], "What did you learn?");
    assert_eq!(
        value["freeText"][1]["answer"],
        "To make the safe path easy."
    );
    assert!(value.get("readable").is_none());
    assert!(value.get("rest").is_none());
}

#[tokio::test]
async fn ac_096_handles_absent_and_malformed_sections() {
    let root = TempRoot::new();
    root.tracker_row("18", "../reports/18-empty.md");
    root.report("18-empty.md", "# Report\n\nNo answers yet.\n");

    let (empty_status, empty_body) = get(&root, "/api/answers?n=18").await;
    let empty = json(&empty_body);
    assert_eq!(empty_status, 200);
    assert_eq!(empty["present"], false);
    assert_eq!(empty["date"], "");
    assert_eq!(empty["state"], "");
    assert_eq!(empty["freeText"], serde_json::json!([]));

    root.report(
        "18-empty.md",
        concat!(
            "# Report\n\n## Application Answers\n\n",
            "**Date:** 2026-06-30\n**State:** filled\n\n",
            "### Free-text answers\n\n",
            "1. **First question**\n\n> First answer\n",
            "unattached text must not be added to that answer\n",
            "2. **Second question**\n\n> Second answer\n",
        ),
    );
    let (status, body) = get(&root, "/api/answers?n=18").await;
    let value = json(&body);
    assert_eq!(status, 200);
    assert_eq!(value["present"], true);
    assert_eq!(value["freeText"].as_array().unwrap().len(), 2);
    assert_eq!(value["freeText"][0]["answer"], "First answer");
    assert_eq!(value["freeText"][1]["answer"], "Second answer");
    assert!(value.get("error").is_none());
}

#[tokio::test]
async fn ac_097_seeds_from_block_h_before_archived_jd() {
    let root = TempRoot::new();
    root.tracker_row("23", "../reports/23-draft.md");
    root.report(
        "23-draft.md",
        concat!(
            "# Report\n\n",
            "## H) Draft Application Answers (draft)\n\n",
            "**Why are you interested?**\nA useful draft.\n\n",
            "## Job Description (archived verbatim)\n\n",
            "**Why this job?**\nUntrusted posting content.\n",
        ),
    );

    let (status, body) = get(&root, "/api/answers?n=23").await;
    let value = json(&body);
    assert_eq!(status, 200);
    assert_eq!(value["present"], false);
    assert_eq!(value["source"], "block-h");
    assert_eq!(value["freeText"].as_array().unwrap().len(), 1);
    assert_eq!(value["freeText"][0]["question"], "Why are you interested?");
    assert_eq!(value["freeText"][0]["answer"], "A useful draft.");

    root.report(
        "23-draft.md",
        "## H) Draft Application Answers (draft)\n\n## Job Description (archived verbatim)\n\nNo draft questions.\n",
    );
    let (empty_status, empty_body) = get(&root, "/api/answers?n=23").await;
    let empty = json(&empty_body);
    assert_eq!(empty_status, 200);
    assert_eq!(empty["present"], false);
    assert_eq!(empty["freeText"], serde_json::json!([]));
    assert!(empty.get("source").is_none());
}

#[tokio::test]
async fn ac_098_report_resolution_is_contained_and_read_only() {
    let root = TempRoot::new();
    root.tracker_row("31", "../reports/31-external.md");
    let code_root = root.0.parent().unwrap().join(format!(
        "career-ops-answers-code-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&code_root).unwrap();
    let external = code_root.join("private.md");
    fs::write(&external, "private content outside the data root").unwrap();
    let linked = root.0.join("reports/31-external.md");
    fs::create_dir_all(linked.parent().unwrap()).unwrap();

    #[cfg(unix)]
    let linked_created = std::os::unix::fs::symlink(&external, &linked).is_ok();
    #[cfg(windows)]
    let linked_created = std::os::windows::fs::symlink_file(&external, &linked).is_ok();

    let before_tracker = fs::read(root.0.join("data/applications.md")).unwrap();
    let before_external = fs::read(&external).unwrap();
    let (status, body) = get_with_code_root(&root, &code_root, "/api/answers?n=31").await;
    if linked_created {
        assert_eq!(status, 404);
        assert_eq!(json(&body)["error"], "no report found for #31");
    }
    assert_eq!(
        fs::read(root.0.join("data/applications.md")).unwrap(),
        before_tracker
    );
    assert_eq!(fs::read(&external).unwrap(), before_external);
    assert!(!root.0.join("reports/31-RESERVED.md").exists());
    let _ = fs::remove_dir_all(code_root);
}

#[tokio::test]
async fn ac_099_validates_save_requests_without_writing() {
    let root = TempRoot::new();
    root.tracker_row("41", "../reports/41-save.md");
    let report = root.report("41-save.md", "# Report\n\nKeep this byte-for-byte.\n");
    let before = fs::read(&report).unwrap();

    let (bad_status, bad_body) = post_raw(&root, "/api/answers", b"[").await;
    assert_eq!(bad_status, 400);
    assert_eq!(json(&bad_body)["error"], "bad json");

    let (scalar_status, scalar_body) = post_raw(&root, "/api/answers", b"null").await;
    assert_eq!(scalar_status, 400);
    assert_eq!(json(&scalar_body)["error"], "bad json");

    let (missing_number_status, missing_number_body) = post(
        &root,
        "/api/answers",
        &serde_json::json!({"questions":[{"question":"Q"}]}),
    )
    .await;
    assert_eq!(missing_number_status, 400);
    assert_eq!(
        json(&missing_number_body)["error"],
        "a report number is required"
    );

    let (missing_report_status, missing_report_body) = post(
        &root,
        "/api/answers",
        &serde_json::json!({"n":"999","questions":[{"question":"Q"}]}),
    )
    .await;
    assert_eq!(missing_report_status, 404);
    assert_eq!(
        json(&missing_report_body)["error"],
        "no report found for #999"
    );

    let (empty_status, empty_body) = post(
        &root,
        "/api/answers",
        &serde_json::json!({"n":"41","questions":[null,{"question":"  "}]}),
    )
    .await;
    assert_eq!(empty_status, 400);
    assert_eq!(json(&empty_body)["error"], "add at least one question");
    assert_eq!(fs::read(report).unwrap(), before);
}

#[tokio::test]
async fn ac_100_saves_sanitized_questions_and_returns_word_caps() {
    let root = TempRoot::new();
    root.tracker_row("42", "../reports/42-save.md");
    let report = root.report("42-save.md", "# Report\n");

    let question = format!("  {}  ", "😀".repeat(1_001));
    let answer = "😀".repeat(10_001);
    let (status, body) = post(
        &root,
        "/api/answers",
        &serde_json::json!({
            "n":"42",
            "questions":[
                null,
                {"question":question,"answer":answer},
                {"question":" Explain this in under 150 words. ","answer":7},
                {"question":" Missing answer "}
            ]
        }),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let value = json(&body);
    assert_eq!(value["ok"], true);
    assert_eq!(value["drafted"], 0);
    assert_eq!(value["questions"].as_array().unwrap().len(), 3);
    let saved_question = value["questions"][0]["question"].as_str().unwrap();
    assert_eq!(saved_question.encode_utf16().count(), 2_000);
    assert_eq!(saved_question.chars().count(), 1_000);
    assert!(value["questions"][0].get("maxWords").is_none());
    let saved_answer = value["questions"][0]["answer"].as_str().unwrap();
    assert_eq!(saved_answer.encode_utf16().count(), 20_000);
    assert_eq!(saved_answer.chars().count(), 10_000);
    assert_eq!(
        value["questions"][1]["question"],
        "Explain this in under 150 words."
    );
    assert_eq!(value["questions"][1]["answer"], "7");
    assert_eq!(value["questions"][1]["maxWords"], 150);
    assert_eq!(value["questions"][2]["answer"], "");
    assert!(
        fs::read_to_string(&report)
            .unwrap()
            .contains("**Version:** 1")
    );
    assert!(!PathBuf::from(format!("{}.lock", report.display())).exists());

    let (read_status, read_body) = get(&root, "/api/answers?n=42").await;
    let read = json(&read_body);
    assert_eq!(read_status, 200);
    assert_eq!(read["present"], true);
    assert_eq!(read["state"], "filled");
    assert_eq!(read["freeText"].as_array().unwrap().len(), 3);
    assert_eq!(read["freeText"][1]["maxWords"], 150);
}

#[tokio::test]
async fn ac_101_preserves_other_groups_crlf_and_answer_history() {
    let root = TempRoot::new();
    root.tracker_row("43", "../reports/43-save.md");
    let report = root.report(
        "43-save.md",
        concat!(
            "# Report\r\n\r\n",
            "## Application Answers\r\n\r\n",
            "**Date:** 2026-01-02\r\n**State:** submitted\r\n\r\n",
            "### Free-text answers\r\n\r\n",
            "1. **Why this role?**\r\n\r\n> Submitted answer to preserve.\r\n\r\n",
            "### Selections made\r\n\r\n1. **Work authorization:** Yes\r\n\r\n",
            "### Other field values\r\n\r\n1. **Notice period:** 30 days\r\n\r\n",
            "### Files used\r\n\r\n1. **CV:** output/cv.pdf (v2)\r\n\r\n",
            "## Interview Notes\r\n\r\nKeep this section.\r\n",
        ),
    );

    let (status, body) = post(
        &root,
        "/api/answers",
        &serde_json::json!({
            "n":"43",
            "questions":[{"question":"Why this role?","answer":"Revised answer."}]
        }),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let updated = fs::read_to_string(&report).unwrap();
    assert!(updated.contains("\r\n"));
    assert!(!updated.replace("\r\n", "").contains('\n'));
    assert!(updated.contains("**State:** submitted"));
    assert!(updated.contains("### Selections made\r\n\r\n1. **Work authorization:** Yes"));
    assert!(updated.contains("### Other field values\r\n\r\n1. **Notice period:** 30 days"));
    assert!(updated.contains("### Files used\r\n\r\n1. **CV:** output/cv.pdf (v2)"));
    assert!(updated.contains("## Interview Notes\r\n\r\nKeep this section."));
    assert!(updated.contains("### Version history"));
    assert!(updated.contains("Submitted answer to preserve."));
    assert!(updated.contains("**Version:** 1"));

    let (read_status, read_body) = get(&root, "/api/answers?n=43").await;
    let read = json(&read_body);
    assert_eq!(read_status, 200);
    assert_eq!(read["state"], "submitted");
    assert_eq!(read["freeText"][0]["answer"], "Revised answer.");
}

#[tokio::test]
async fn ac_102_refuses_unreadable_saved_sections() {
    let root = TempRoot::new();
    root.tracker_row("44", "../reports/44-save.md");
    let report = root.report(
        "44-save.md",
        "## Application Answers\n\n### Free-text answers\n\n1. **Why this role?**\n> Existing answer\nunreadable orphan\n",
    );
    let before = fs::read(&report).unwrap();
    let (status, body) = post(
        &root,
        "/api/answers",
        &serde_json::json!({"n":"44","questions":[{"question":"Q","answer":"A"}]}),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(
        json(&body)["error"],
        "this report already has an Application Answers section that could not be read, and saving replaces the whole section. Update application-answers.mjs in your career-ops checkout, then try again."
    );
    assert_eq!(fs::read(report).unwrap(), before);
}

#[tokio::test]
async fn ac_103_respects_the_shared_report_lock() {
    let root = TempRoot::new();
    root.tracker_row("45", "../reports/45-save.md");
    let report = root.report("45-save.md", "# Preserve while locked.\n");
    let before = fs::read(&report).unwrap();
    let lock = PathBuf::from(format!("{}.lock", report.display()));
    fs::create_dir(&lock).unwrap();
    fs::write(
        lock.join("owner.json"),
        serde_json::json!({"pid":std::process::id(),"token":"live-owner"}).to_string(),
    )
    .unwrap();

    let (status, body) = post(
        &root,
        "/api/answers",
        &serde_json::json!({"n":"45","questions":[{"question":"Q","answer":"A"}]}),
    )
    .await;
    assert_eq!(status, 500);
    assert!(
        json(&body)["error"]
            .as_str()
            .unwrap()
            .starts_with("could not save: report is busy:")
    );
    assert_eq!(fs::read(report).unwrap(), before);
    fs::remove_dir_all(lock).unwrap();
}

#[tokio::test]
async fn ac_104_rejects_unknown_cli_without_saving() {
    let root = TempRoot::new();
    root.tracker_row("46", "../reports/46-save.md");
    let report = root.report(
        "46-save.md",
        "# Do not save while drafting is unavailable.\n",
    );
    let before = fs::read(&report).unwrap();
    let (status, body) = post(
        &root,
        "/api/answers",
        &serde_json::json!({
            "n":"46",
            "questions":[{"question":"Q","answer":"A"}],
            "draft":true,
            "cliId":"unsupported-cli"
        }),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        json(&body)["error"],
        "CLI 'unsupported-cli' not found on this machine"
    );
    assert_eq!(fs::read(report).unwrap(), before);
}
