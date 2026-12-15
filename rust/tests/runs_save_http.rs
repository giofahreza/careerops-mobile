use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::to_bytes, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("career-ops-runs-save-{}-{id}", std::process::id()));
        let data = path.join("data-root");
        let code = path.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { data, code }
    }

    async fn post_raw(&self, body: &str) -> (u16, Value) {
        let response = app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
        )
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runs/save")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, body: Value) -> (u16, Value) {
        self.post_raw(&body.to_string()).await
    }

    fn run_file(&self, id: &str) -> PathBuf {
        self.data
            .join(".career-ops-web/runs")
            .join(format!("{id}.md"))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        if let Some(parent) = self.data.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }
}

#[tokio::test]
async fn ac_183_validates_requests_and_sanitizes_run_ids() {
    let root = Root::new();

    for body in ["not-json", "[]"] {
        let (status, response) = root.post_raw(body).await;
        assert_eq!(status, 400);
        assert_eq!(response["error"], "bad json");
    }
    let (status, response) = root.post(json!({})).await;
    assert_eq!(status, 400);
    assert_eq!(response["error"], "id required");
    let (status, response) = root.post(json!({"id":".../.."})).await;
    assert_eq!(status, 400);
    assert_eq!(response["error"], "id required");
    let (status, response) = root
        .post(json!({"id":"bad-status", "status":"running"}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(response["error"], "invalid status");
    assert!(!root.data.join(".career-ops-web").exists());

    let (status, response) = root
        .post(json!({"id":"../A 1", "title":"Example", "status":"done"}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(response, json!({"ok":true}));
    assert!(root.run_file("A1").is_file());
    let markdown = fs::read_to_string(root.run_file("A1")).unwrap();
    assert!(markdown.contains("- id: ../A 1\n"));
    assert!(markdown.contains("- status: done\n"));
}

#[tokio::test]
async fn ac_184_persists_done_and_gated_run_logs() {
    let root = Root::new();
    let (status, response) = root
        .post(json!({
            "id":"fictional-gate",
            "title":"Fictional evaluation",
            "input":"https://example.invalid/role",
            "status":"gated",
            "gate":{
                "reason":"agency_confirmation",
                "message":"  Confirm the intermediary before continuing.  ",
                "confirmationRequired":true
            },
            "output":"Stopped before scoring."
        }))
        .await;
    assert_eq!(status, 200);
    assert_eq!(response, json!({"ok":true}));
    let gated = fs::read_to_string(root.run_file("fictional-gate")).unwrap();
    assert!(gated.contains("- status: gated\n"));
    assert!(gated.contains("- verdict: —\n"));
    assert!(gated.contains("- reason: agency_confirmation\n"));
    assert!(gated.contains("- confirmation required: yes\n"));
    assert!(gated.contains("Confirm the intermediary before continuing."));
    assert!(gated.contains("## Output\nStopped before scoring."));
    assert!(!gated.contains("/5"));

    let (status, response) = root
        .post(json!({
            "id":"completed",
            "title":"Example role",
            "page":"explore",
            "input":"Fictional Labs",
            "result":{"score":4.2,"summary":"Strong match."},
            "steps":[
                {"kind":"tool","label":"Search"},
                {"kind":"status","label":"Finished"}
            ],
            "output":"Completed evaluation."
        }))
        .await;
    assert_eq!(status, 200);
    assert_eq!(response, json!({"ok":true}));
    let completed = fs::read_to_string(root.run_file("completed")).unwrap();
    assert!(completed.contains("- page: explore\n"));
    assert!(completed.contains("- verdict: 4.2/5 — Strong match.\n"));
    assert!(completed.contains("- 🔧 Search\nFinished\n"));
    assert!(completed.contains("## Output\nCompleted evaluation."));

    let directory = root.data.join(".career-ops-web/runs");
    let invalid = [
        json!({"reason":"unknown", "message":"Review this.", "confirmationRequired":true}),
        json!({"reason":"dealbreaker", "message":"  ", "confirmationRequired":true}),
        json!({"reason":"dealbreaker", "message":"x".repeat(1201), "confirmationRequired":true}),
        json!({"reason":"dealbreaker", "message":"🦋".repeat(601), "confirmationRequired":true}),
        json!({"reason":"dealbreaker", "message":"Review this.", "confirmationRequired":"yes"}),
    ];
    for gate in invalid {
        let (status, response) = root
            .post(json!({"id":"invalid-gate", "status":"gated", "gate":gate}))
            .await;
        assert_eq!(status, 400);
        assert_eq!(response["error"], "invalid evaluation stop");
        assert!(!root.run_file("invalid-gate").exists());
    }
    let (status, response) = root
        .post(json!({
            "id":"scored-gate",
            "status":"gated",
            "gate":{"reason":"dealbreaker","message":"Review this.","confirmationRequired":false},
            "result":{"score":4.2}
        }))
        .await;
    assert_eq!(status, 400);
    assert_eq!(response["error"], "invalid evaluation stop");
    assert_eq!(fs::read_dir(directory).unwrap().count(), 2);
}

#[tokio::test]
async fn ac_185_maps_managed_log_write_failures() {
    let root = Root::new();
    fs::write(root.data.join(".career-ops-web"), "not a directory").unwrap();
    let (status, response) = root.post(json!({"id":"mkdir-fail"})).await;
    assert_eq!(status, 500);
    assert_eq!(response["error"], "mkdir failed");

    let second = Root::new();
    fs::create_dir_all(second.data.join(".career-ops-web/runs/write-fail.md")).unwrap();
    let (status, response) = second.post(json!({"id":"write-fail"})).await;
    assert_eq!(status, 500);
    assert_eq!(response["error"], "write failed");
}
