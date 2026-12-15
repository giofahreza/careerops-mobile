use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::{os::unix::fs::PermissionsExt, time::Duration};

use axum::{body::Body, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
#[cfg(unix)]
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct Root {
    parent: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let parent = std::env::temp_dir().join(format!(
            "career-ops-run-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        let data = parent.join("data");
        let code = parent.join("code");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { parent, data, code }
    }

    fn roots(&self) -> Result<DataRoots, career_ops_server::data_root::UnsafeDataRootError> {
        Ok(DataRoots {
            code_root: self.code.clone(),
            data_root: self.data.clone(),
        })
    }

    fn install_cli(&self, id: &str, script: &str) -> PathBuf {
        let bin = self.parent.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let path = bin.join(id);
        fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).unwrap();
        }
        bin
    }

    async fn post(&self, body: &str) -> axum::response::Response {
        app_with_roots(AccessPolicy::default(), self.roots())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/run")
                    .header("host", "127.0.0.1:3000")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn post_json(&self, body: Value) -> axum::response::Response {
        self.post(&body.to_string()).await
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.parent);
    }
}

struct EnvRestore {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvRestore {
    fn set(key: &'static str, value: &OsString) -> Self {
        let previous = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        unsafe {
            if let Some(value) = &self.previous {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

fn set_cli_environment(bin: &Path) -> Vec<EnvRestore> {
    vec![
        EnvRestore::set("PATH", &bin.as_os_str().to_owned()),
        EnvRestore::set("CAREER_OPS_CLI", &OsString::from("claude")),
    ]
}

#[cfg(unix)]
fn claude_text_script(text: &str) -> String {
    let event = json!({
        "type": "stream_event",
        "event": {
            "type": "content_block_delta",
            "delta": {"text": text}
        }
    });
    let result_event = json!({
        "type": "result",
        "usage": {"input_tokens": 9, "output_tokens": 7},
        "total_cost_usd": 0.05
    });
    format!(
        "#!/bin/sh\n/bin/cat <<'EOF'\n{}\n{}\nEOF\n",
        event, result_event
    )
}

#[tokio::test]
async fn ac_197_validates_requests_and_worker_prerequisites() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();

    for raw in ["not-json", "[]"] {
        let response = root.post(raw).await;
        assert_eq!(response.status(), 400);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["error"],
            "bad json"
        );
    }

    let response = root
        .post_json(json!({"kind":"evaluate","evaluationSections":["invalid"]}))
        .await;
    assert_eq!(response.status(), 400);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "Choose valid evaluation sections before scoring."
    );

    let response = root
        .post_json(json!({"input":"https://example.test/role"}))
        .await;
    assert_eq!(response.status(), 400);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "input and cliId required"
    );

    let bin = root.install_cli("claude", "#!/bin/sh\nexit 0\n");
    let _env = set_cli_environment(&bin);
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::write(root.code.join("modes/oferta.md"), "# Official mode\n").unwrap();
    let response = root
        .post_json(json!({"kind":"evaluate","input":"https://example.test/role","cliId":"claude"}))
        .await;
    assert_eq!(response.status(), 400);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "Add your CV first so I can score this against you — drop it on the home page."
    );

    fs::write(root.data.join("cv.md"), "Candidate CV\n").unwrap();
    fs::write(root.code.join("verify-portals.mjs"), "// fixture\n").unwrap();
    let response = root
        .post_json(json!({"kind":"fix-portal","input":"Acme; touch /tmp/pwned","cliId":"claude"}))
        .await;
    assert_eq!(response.status(), 400);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "That company name has characters I can't safely pass to the portal checker — rename it in portals.yml first."
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_198_streams_cli_events_with_split_utf8_and_cancels_the_process_tree() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    let marker = root.parent.join("cancelled.txt");
    let script = "#!/bin/sh\nprintf '%s\\n' 'Authentication successful' >&2\nprintf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\"}'\nprintf '%s' '{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"text\":\"'\nprintf '\\342'\n/bin/sleep 0.02\nprintf '\\202\\254'\nprintf '%s\\n' '\"}}}'\nprintf '%s\\n' '{\"type\":\"result\",\"usage\":{\"input_tokens\":2,\"output_tokens\":3},\"total_cost_usd\":0.1}'\n".to_owned();
    let bin = root.install_cli("claude", &script);
    let _env = set_cli_environment(&bin);

    let response = root
        .post_json(
            json!({"kind":"research","input":"https://example.test/portfolio","cliId":"stale-cli"}),
        )
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        response.headers()["cache-control"],
        "no-cache, no-transform"
    );
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "status" && event["label"] == "Agent ready")
    );
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "text" && event["text"].as_str().unwrap().contains('€')),
        "unexpected stream events: {events:?}"
    );
    assert!(events.iter().any(|event| {
        event["type"] == "status"
            && event["label"]
                .as_str()
                .unwrap()
                .contains("using Claude Code instead")
    }));
    assert!(
        events.iter().any(|event| event["type"] == "done"
            && event["tokens"] == 5
            && event["costUsd"] == 0.1)
    );

    let failed_script = "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"text\":\"partial\"}}}'\nexit 7\n";
    let bin = root.install_cli("claude", failed_script);
    let _failed_env = set_cli_environment(&bin);
    let response = root
        .post_json(
            json!({"kind":"research","input":"https://example.test/portfolio","cliId":"claude"}),
        )
        .await;
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(events.iter().any(|event| event["type"] == "error"));
    assert!(!events.iter().any(|event| event["type"] == "done"));

    let structured_error_script = "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"result\",\"is_error\":true,\"subtype\":\"error_during_execution\",\"error\":\"provider refused\"}'\nexit 0\n";
    let bin = root.install_cli("claude", structured_error_script);
    let _structured_error_env = set_cli_environment(&bin);
    let response = root
        .post_json(
            json!({"kind":"research","input":"https://example.test/portfolio","cliId":"claude"}),
        )
        .await;
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "error" && event["msg"] == "provider refused")
    );
    assert!(!events.iter().any(|event| event["type"] == "done"));

    let cancelling_script = format!(
        "#!/bin/sh\nprintf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\"}}'\n/bin/sleep 1\necho stopped > '{}'\n",
        marker.display()
    );
    let bin = root.install_cli("claude", &cancelling_script);
    let _env = set_cli_environment(&bin);
    let response = root
        .post_json(
            json!({"kind":"research","input":"https://example.test/portfolio","cliId":"claude"}),
        )
        .await;
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("Agent ready"));
    drop(body);
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(
        !marker.exists(),
        "dropping the response should stop the CLI process group"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_201_handles_read_only_and_portal_workers() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    let prompt_file = root.parent.join("prompt.txt");
    fs::write(root.data.join("cv.md"), "Candidate CV\n").unwrap();
    fs::create_dir_all(root.data.join("reports")).unwrap();
    fs::write(
        root.data.join("reports/001-acme-2026-01-01.md"),
        "# Acme report\n",
    )
    .unwrap();
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::write(root.code.join("modes/cover.md"), "# Cover mode\n").unwrap();
    fs::write(root.code.join("modes/_writing.md"), "# Writing rules\n").unwrap();
    let script = format!(
        "#!/bin/sh\nprintf '%s' \"$*\" > '{}'\nprintf '%s\\n' '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\"delta\":{{\"text\":\"Drafted cover letter\"}}}}}}'\n",
        prompt_file.display()
    );
    let bin = root.install_cli("claude", &script);
    let _env = set_cli_environment(&bin);

    let response = root
        .post_json(json!({
            "kind":"cover",
            "input":"1",
            "cliId":"claude",
            "brief":{
                "why":"I care about this role.",
                "problem":"The team needs reliable systems.",
                "approach":"I would start with the operational bottlenecks.",
                "tone":"direct"
            }
        }))
        .await;
    assert_eq!(response.status(), 200);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "text" && event["text"] == "Drafted cover letter")
    );
    assert!(events.iter().any(|event| event["type"] == "done"));
    let prompt = fs::read_to_string(prompt_file).unwrap();
    assert!(prompt.contains("I care about this role."));
    assert!(prompt.contains("The team needs reliable systems."));
    assert!(prompt.contains("application #1"));
    assert!(prompt.contains("Do not save or edit any file"));
    assert!(prompt.contains("Never submit, send, or attach it anywhere"));

    let research_prompt = root.parent.join("research-prompt.txt");
    fs::write(
        bin.join("claude"),
        format!(
            "#!/bin/sh\nprintf '%s' \"$*\" > '{}'\nprintf '%s\\n' '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\"delta\":{{\"text\":\"Research memo\"}}}}}}'\n",
            research_prompt.display()
        ),
    )
    .unwrap();
    let response = root
        .post_json(json!({
            "kind":"research",
            "input":"https://example.test/portfolio",
            "cliId":"claude"
        }))
        .await;
    assert_eq!(response.status(), 200);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .any(|event| { event["type"] == "text" && event["text"] == "Research memo" })
    );
    let args = fs::read_to_string(research_prompt).unwrap();
    assert!(args.contains("OWN work / portfolio"));
    assert!(args.contains("never submit, send, or click Apply"));
    assert!(args.contains("--disallowedTools Write,Edit,MultiEdit,NotebookEdit,Bash,Task"));
}

#[cfg(unix)]
#[tokio::test]
async fn ac_201_fix_portal_refuses_unmatched_scope_without_launching_a_cli() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    let marker = root.parent.join("cli-launched.txt");
    let source = "# Keep all other companies\ntracked_companies:\n  - name: Other\n    careers_url: https://jobs.lever.co/other\n";
    fs::write(root.data.join("portals.yml"), source).unwrap();
    let bin = root.install_cli(
        "claude",
        &format!("#!/bin/sh\necho launched > '{}'\n", marker.display()),
    );
    let _env = set_cli_environment(&bin);

    let response = root
        .post_json(json!({"kind":"fix-portal","input":"Acme","cliId":"claude"}))
        .await;
    assert_eq!(response.status(), 200);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(events.iter().any(|event| event["type"] == "status"));
    assert!(events.iter().any(|event| {
        event["type"] == "error"
            && event["msg"]
                .as_str()
                .is_some_and(|message| message.contains("is not a tracked_companies entry"))
    }));
    assert!(!events.iter().any(|event| event["type"] == "done"));
    assert!(
        !marker.exists(),
        "portal repair must not launch a model CLI"
    );
    assert_eq!(
        fs::read_to_string(root.data.join("portals.yml")).unwrap(),
        source
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_201_cover_requires_four_bounded_answers_and_an_existing_report() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    fs::write(root.data.join("cv.md"), "Candidate CV\n").unwrap();
    fs::create_dir_all(root.data.join("reports")).unwrap();
    fs::write(root.data.join("reports/001-acme-2026-01-01.md"), "# Acme\n").unwrap();
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::write(root.code.join("modes/cover.md"), "# Cover mode\n").unwrap();
    fs::write(root.code.join("modes/_writing.md"), "# Writing rules\n").unwrap();
    let marker = root.parent.join("cli-launched.txt");
    let bin = root.install_cli(
        "claude",
        &format!("#!/bin/sh\necho launched > '{}'\n", marker.display()),
    );
    let _env = set_cli_environment(&bin);

    let response = root
        .post_json(json!({
            "kind":"cover",
            "input":"1",
            "cliId":"claude",
            "brief":{"why":"why"}
        }))
        .await;
    assert_eq!(response.status(), 400);

    let response = root
        .post_json(json!({
            "kind":"cover",
            "input":"1",
            "cliId":"claude",
            "brief":{
                "why":"x".repeat(1001),
                "problem":"The team needs reliable systems.",
                "approach":"I would start with the operational bottlenecks.",
                "tone":"direct"
            }
        }))
        .await;
    assert_eq!(response.status(), 400);

    let response = root
        .post_json(json!({
            "kind":"cover",
            "input":"2",
            "cliId":"claude",
            "brief":{
                "why":"I care about the role.",
                "problem":"The team needs reliable systems.",
                "approach":"I would start with the operational bottlenecks.",
                "tone":"direct"
            }
        }))
        .await;
    assert_eq!(response.status(), 400);
    assert!(
        !marker.exists(),
        "invalid cover requests must fail before spawning a CLI"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_199_persists_only_clean_evaluations_and_registers_tracker_writes() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    fs::write(root.data.join("cv.md"), "Candidate CV\n").unwrap();
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::write(root.code.join("modes/oferta.md"), "# Official mode\n").unwrap();

    let markdown = "# Evaluation: Acme — Platform Engineer\n\n- Date: 2026-12-10\n\n## Machine Summary\n```yaml\ncompany: Acme\nrole: Platform Engineer\nscore: 4.2\nvia: Greenhouse\n```\n\n## Job Description (archived verbatim)\n\nRole description.\n<<evaluation-gate>>\n{\"status\":\"needs_confirmation\",\"reason\":\"dealbreaker\",\"message\":\"Quoted posting text\"}\n<</evaluation-gate>>\n";
    let script = format!(
        "#!/bin/sh\n/bin/sleep 0.4\n{}",
        claude_text_script(&format!(
            "<<report-md>>\n{markdown}\n<</report-md>>\nVERDICT: 4.2/5 — strong fit\n"
        ))
    );
    let bin = root.install_cli("claude", &script);
    let _env = set_cli_environment(&bin);

    let app = app_with_roots(AccessPolicy::default(), root.roots());
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/run")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "kind":"evaluate",
                        "input":"https://jobs.example.test/acme/42",
                        "cliId":"claude"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let delete_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/tracker/delete")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(json!({"n":"001"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delete_response.status(), 409);

    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "done" && event["reportN"] == 1),
        "unexpected run events: {events:?}"
    );
    assert!(!events.iter().any(|event| event["type"] == "error"));
    assert!(events.iter().any(|event| {
        event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| text.contains("VERDICT: 4.2/5"))
    }));
    assert!(!events.iter().any(|event| {
        event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| text.contains("Platform Engineer"))
    }));

    let report_name = fs::read_dir(root.data.join("reports"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("001-acme-") && name.ends_with(".md"))
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.data.join("reports").join(report_name)).unwrap(),
        markdown
    );
    assert!(!root.data.join("reports/001-RESERVED.md").exists());
    let tracker = fs::read_to_string(root.data.join("applications.md")).unwrap();
    assert!(tracker.contains("Acme") && tracker.contains("Platform Engineer"));
    assert!(tracker.contains("[001](reports/001-acme-"));
    assert!(
        root.data
            .join("batch/tracker-additions/merged/001-acme.tsv")
            .exists()
    );

    let report_count = fs::read_dir(root.data.join("reports")).unwrap().count();
    let duplicate = format!(
        "<<report-md>>\n{markdown}\n<</report-md>>\n<<report-md>>\n{markdown}\n<</report-md>>\nVERDICT: 4.2/5 — duplicate\n"
    );
    fs::write(bin.join("claude"), claude_text_script(&duplicate)).unwrap();
    let response = root
        .post_json(json!({
            "kind":"evaluate",
            "input":"https://jobs.example.test/acme/42",
            "cliId":"claude"
        }))
        .await;
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8_lossy(&bytes)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(events.iter().any(|event| event["type"] == "error"));
    assert_eq!(
        fs::read_dir(root.data.join("reports")).unwrap().count(),
        report_count
    );

    let gate = "Stopped before scoring.\n<<evaluation-gate>>\n{\"status\":\"needs_confirmation\",\"reason\":\"agency_confirmation\",\"message\":\"Confirm the hiring entity.\"}\n<</evaluation-gate>>\nVERDICT: N/A/5 — confirmation required\n";
    fs::write(bin.join("claude"), claude_text_script(gate)).unwrap();
    let response = root
        .post_json(json!({
            "kind":"evaluate",
            "input":"https://jobs.example.test/acme/43",
            "cliId":"claude"
        }))
        .await;
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8_lossy(&bytes)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(events.iter().any(|event| {
        event["type"] == "gated"
            && event["reason"] == "agency_confirmation"
            && event["confirmationRequired"] == true
    }));
    assert!(!events.iter().any(|event| event["type"] == "done"));
    assert_eq!(
        fs::read_dir(root.data.join("reports")).unwrap().count(),
        report_count
    );

    let contradictory = format!(
        "<<report-md>>\n{markdown}\n<</report-md>>\n<<evaluation-gate>>\n{{\"status\":\"needs_confirmation\",\"reason\":\"dealbreaker\",\"message\":\"Review this rule.\"}}\n<</evaluation-gate>>\nVERDICT: N/A/5 — stopped\n"
    );
    fs::write(bin.join("claude"), claude_text_script(&contradictory)).unwrap();
    let response = root
        .post_json(json!({
            "kind":"evaluate",
            "input":"https://jobs.example.test/acme/44",
            "cliId":"claude"
        }))
        .await;
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8_lossy(&bytes)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(events.iter().any(|event| {
        event["type"] == "error"
            && event["msg"]
                .as_str()
                .is_some_and(|message| message.contains("both a report and a confirmation stop"))
    }));
    assert_eq!(
        fs::read_dir(root.data.join("reports")).unwrap().count(),
        report_count
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_200_ac_202_ac_203_ac_204_builds_renders_and_reports_cv_check_warnings_without_blocking()
{
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.data.join("reports")).unwrap();
    fs::create_dir_all(root.data.join("config")).unwrap();
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::write(
        root.data.join("cv.md"),
        "## Experience\n\n### Globex -- Remote\n\n**Senior Platform Engineer**\n2018 - 2021\n\n### Acme -- Remote\n\n**Senior Engineer**\n2022 - Present\n",
    )
    .unwrap();
    fs::write(root.code.join("modes/pdf.md"), "PDF mode content rules\n").unwrap();
    fs::write(
        root.data.join("config/profile.yml"),
        "page_format: a4\ncandidate:\n  full_name: Jane Smith\ncv:\n  upload_copy: true\n",
    )
    .unwrap();
    fs::write(
        root.data.join("reports/001-acme-2026-12-10.md"),
        "# Evaluation: Acme\n\n## Job Description\nBackend role.\n",
    )
    .unwrap();
    fs::write(
        root.data.join("applications.md"),
        "# Applications Tracker\n\n| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n|---|---|---|---|---|---|---|---|---|\n| 1 | 2026-12-10 | Acme | Backend Engineer | 4.5 | To apply |  | [1](reports/001-acme-2026-12-10.md) |  |\n",
    )
    .unwrap();
    let payload = json!({
        "lang":"en",
        "candidate":{"name":"Jane Smith","title":"Backend Engineer","email":"jane@example.test"},
        "summary":"Builds reliable systems.",
        "competencies":["Rust services","Distributed systems"],
        "experience":[
            {"company":"Globex","role":"Platform Engineer","location":"Remote","dates":"2018 - 2021","bullets":["Built deployment systems"]},
            {"company":"Acme","role":"Engineer","location":"Remote","dates":"2022–Present","bullets":["Built reliable services for customers"]}
        ],
        "skills":[{"category":"Languages","items":["Rust","Go"]}]
    });
    let output = format!(
        "Tailoring complete.\n<<cv-json format=\"letter\">>\n{}\n<</cv-json>>\nVERDICT: 5/5 — tailored CV ready",
        payload
    );
    let bin = root.install_cli("claude", &claude_text_script(&output));
    let _env = set_cli_environment(&bin);

    let response = root
        .post_json(json!({"kind":"pdf","input":"1","cliId":"claude","ats":true}))
        .await;
    assert_eq!(response.status(), 200);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        events.iter().any(|event| event["type"] == "done"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| text.contains("Tailoring complete"))),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| text.contains("Built reliable services"))),
        "the JSON body leaked into the run log: {events:?}"
    );
    assert!(
        events.iter().any(|event| event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| text.contains("page_format in your profile is a4"))),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event["type"] == "text"
            && event["text"].as_str().is_some_and(|text| {
                text.contains("Upload copy:") && text.contains("Jane-Smith-Backend-Engineer-CV.pdf")
            })),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| { text.contains("put back into newest-first order") })),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event["type"] == "text"
            && event["text"].as_str().is_some_and(|text| {
                text.contains("Title mismatch for Acme")
                    && text.contains("Senior Engineer")
                    && text.contains("Engineer")
            })),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| event["type"] == "text"
            && event["text"].as_str().is_some_and(|text| {
                text.contains("Title mismatch for Globex")
                    && text.contains("Senior Platform Engineer")
                    && text.contains("Platform Engineer")
            })),
        "{events:?}"
    );
    let chronology_warning = events.iter().position(|event| {
        event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| text.contains("put back into newest-first order"))
    });
    let structure_warning = events.iter().position(|event| {
        event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| text.contains("is rendered before") && text.contains("cv.md"))
    });
    assert!(
        chronology_warning
            .zip(structure_warning)
            .is_some_and(|(chronology, structure)| chronology < structure),
        "chronology warning should precede the warning about the source's section order: {events:?}"
    );
    assert!(
        !events.iter().any(|event| event["type"] == "error"),
        "{events:?}"
    );

    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let cv_stem = format!("cv-jane-smith-001-acme-{today}");
    let pdf = root.data.join(format!("output/{cv_stem}.pdf"));
    let ats = root.data.join(format!("output/{cv_stem}.ats.pdf"));
    let html = root.data.join(format!("output/{cv_stem}.html"));
    let upload_copy = root.data.join(format!(
        "output/upload/{cv_stem}/Jane-Smith-Backend-Engineer-CV.pdf"
    ));
    assert!(pdf.is_file());
    assert!(ats.is_file());
    assert!(upload_copy.is_file());
    assert_eq!(fs::read(&upload_copy).unwrap(), fs::read(&pdf).unwrap());
    let html_text = fs::read_to_string(html).unwrap();
    let ats_html_text =
        fs::read_to_string(root.data.join(format!("output/{cv_stem}-ats.html"))).unwrap();
    assert!(html_text.contains("Built reliable services for customers"));
    assert!(
        html_text.find("Acme").unwrap() < html_text.find("Globex").unwrap(),
        "the HTML CV should restore newest-first role order: {html_text}"
    );
    assert!(
        html_text
            .find("Built reliable services for customers")
            .unwrap()
            < html_text.find("Globex").unwrap()
    );
    assert!(
        html_text.find("Built deployment systems").unwrap() > html_text.find("Globex").unwrap()
    );
    assert!(
        ats_html_text.find("Acme").unwrap() < ats_html_text.find("Globex").unwrap(),
        "the ATS HTML CV should restore newest-first role order: {ats_html_text}"
    );
    let extracted = pdf_extract::extract_text(&pdf).unwrap();
    assert!(extracted.contains("Jane Smith"), "{extracted}");
    assert!(
        extracted.contains("Built reliable services for customers"),
        "{extracted}"
    );
    assert!(
        extracted.find("Acme").unwrap() < extracted.find("Globex").unwrap(),
        "the PDF should restore newest-first role order: {extracted}"
    );
    assert!(
        extracted
            .find("Built reliable services for customers")
            .unwrap()
            < extracted.find("Globex").unwrap()
    );
    assert!(
        extracted.find("Built deployment systems").unwrap() > extracted.find("Globex").unwrap()
    );
    let ats_extracted = pdf_extract::extract_text(&ats).unwrap();
    assert!(
        ats_extracted.find("Acme").unwrap() < ats_extracted.find("Globex").unwrap(),
        "the ATS PDF should restore newest-first role order: {ats_extracted}"
    );
    let index = fs::read_to_string(root.data.join("pdf-index.tsv")).unwrap();
    assert!(index.contains(&format!("output/{cv_stem}.pdf")));
    assert!(index.contains("\ta4\t2026-"));
    let tracker = fs::read_to_string(root.data.join("applications.md")).unwrap();
    assert!(tracker.contains("| ✅ |"), "{tracker}");

    let existing_pdf = fs::read(&pdf).unwrap();
    fs::write(
        root.data.join("config/profile.yml"),
        "page_format: a4\ncandidate:\n  full_name: Jane Smith\ncv:\n  max_pages: 0\n",
    )
    .unwrap();
    let response = root
        .post_json(json!({"kind":"pdf","input":"1","cliId":"claude","ats":true}))
        .await;
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let failed_events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(failed_events.iter().any(|event| {
        event["type"] == "text"
            && event["text"]
                .as_str()
                .is_some_and(|text| text.contains("put back into newest-first order"))
    }));
    assert!(failed_events.iter().any(|event| {
        event["type"] == "error"
            && event["msg"]
                .as_str()
                .is_some_and(|text| text.contains("cv.max_pages"))
    }));
    assert!(!failed_events.iter().any(|event| event["type"] == "done"));
    assert_eq!(fs::read(&pdf).unwrap(), existing_pdf);

    fs::remove_file(root.data.join("cv.md")).unwrap();
    fs::create_dir(root.data.join("cv.md")).unwrap();
    let response = root
        .post_json(json!({"kind":"pdf","input":"1","cliId":"claude","ats":true}))
        .await;
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let unreadable_cv_events = String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(unreadable_cv_events.iter().any(|event| {
        event["type"] == "error"
            && event["msg"]
                .as_str()
                .is_some_and(|text| text.contains("cv.md could not be read"))
    }));
    assert!(
        !unreadable_cv_events
            .iter()
            .any(|event| event["type"] == "done")
    );
    assert_eq!(fs::read(&pdf).unwrap(), existing_pdf);
}
