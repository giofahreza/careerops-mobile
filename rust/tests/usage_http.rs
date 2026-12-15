#[cfg(unix)]
use std::path::Path;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{body::to_bytes, http::Request};
use career_ops_server::{
    app_with_roots_and_usage, data_root::DataRoots, origin_guard::AccessPolicy, usage::UsageService,
};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "career-ops-rust-usage-http-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn projects(&self) -> PathBuf {
        self.0.join(".claude/projects")
    }

    fn app(&self, candidates: Vec<PathBuf>) -> axum::Router {
        app_with_roots_and_usage(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.0.clone(),
                data_root: self.0.clone(),
            }),
            UsageService::with_plan_candidates(self.projects(), self.0.clone(), candidates),
        )
    }

    async fn get(&self, candidates: Vec<PathBuf>) -> (u16, Value) {
        let response = self
            .app(candidates)
            .oneshot(
                Request::builder()
                    .uri("/api/usage")
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn transcript_line(hours_ago: i64, usage: Value) -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - hours_ago * 60 * 60 * 1000;
    let timestamp = chrono::DateTime::from_timestamp_millis(timestamp)
        .unwrap()
        .to_rfc3339();
    json!({
        "timestamp": timestamp,
        "message": { "usage": usage }
    })
    .to_string()
}

#[tokio::test]
async fn ac_167_get_returns_rolling_usage_and_plan_shape() {
    let root = Root::new();
    let project = root.projects().join("project");
    fs::create_dir_all(&project).unwrap();
    let first = transcript_line(
        1,
        json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_creation_input_tokens": 2,
            "cache_read_input_tokens": 3
        }),
    );
    let second = transcript_line(6, json!({"input_tokens": 20}));
    fs::write(
        project.join("session.jsonl"),
        format!("{first}\n{second}\n"),
    )
    .unwrap();

    let (status, body) = root.get(Vec::new()).await;
    assert_eq!(status, 200);
    assert_eq!(body["window5h"], json!({"tokens": 20, "messages": 1}));
    assert_eq!(body["window7d"], json!({"tokens": 40, "messages": 2}));
    assert!(body["computedAt"].as_i64().is_some());
    assert!(body["plan"].is_null());
    assert_eq!(body.as_object().unwrap().len(), 4);
}

#[tokio::test]
async fn ac_170_missing_cli_returns_estimate_with_null_plan() {
    let root = Root::new();
    fs::create_dir_all(root.projects()).unwrap();

    let (status, body) = root.get(Vec::new()).await;
    assert_eq!(status, 200);
    assert_eq!(body["window5h"], json!({"tokens": 0, "messages": 0}));
    assert_eq!(body["window7d"], json!({"tokens": 0, "messages": 0}));
    assert!(body["computedAt"].is_number());
    assert_eq!(body["plan"], Value::Null);
}

#[cfg(unix)]
#[tokio::test]
async fn ac_169_plan_lookup_uses_candidate_order_and_returns_parsed_rows() {
    let root = Root::new();
    let first = root.0.join("first-claude");
    let second = root.0.join("second-claude");
    let cwd_marker = root.0.join("cli-cwd");
    write_executable(
        &first,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" > '{}'\nprintf '%s' '{{\"result\":\"unrecognized\"}}'\n",
            cwd_marker.display()
        ),
    );
    write_executable(
        &second,
        r#"#!/bin/sh
test "$1" = "-p" || exit 21
test "$2" = "/usage" || exit 22
test "$3" = "--output-format" || exit 23
test "$4" = "json" || exit 24
test "$5" = "--setting-sources" || exit 25
test "$6" = "user" || exit 26
test "$7" = "--settings" || exit 27
test "$8" = '{"disableAllHooks":true}' || exit 28
printf '%s' '{"result":"Current session: 31% used · resets tomorrow\nCurrent week (all models): 12.5% used"}'
"#,
    );

    let (status, body) = root.get(vec![first, second]).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["plan"],
        json!({
            "rows": [
                {"label": "Current session", "percent": 31.0, "resets": "tomorrow"},
                {"label": "Current week (all models)", "percent": 12.5, "resets": null}
            ]
        })
    );
    let cwd = fs::read_to_string(cwd_marker).unwrap();
    let cwd = Path::new(cwd.trim());
    assert!(
        cwd.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("career-ops-usage-")
    );
    assert!(
        !cwd.exists(),
        "the private working directory is removed after lookup"
    );
}

#[cfg(unix)]
fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, contents).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(path, permissions).unwrap();
}
