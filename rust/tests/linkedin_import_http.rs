use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{Router, body::to_bytes, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-linkedin-import-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> Router {
        app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
        )
    }

    fn data_file(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.data.join(relative)
    }

    fn write(&self, relative: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.data_file(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    async fn post(&self, body: Value) -> (u16, Value) {
        post_on(&self.app(), serde_json::to_vec(&body).unwrap()).await
    }

    async fn post_raw(&self, body: impl AsRef<[u8]>) -> (u16, Value) {
        post_on(&self.app(), body.as_ref().to_vec()).await
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn post_on(app: &Router, body: Vec<u8>) -> (u16, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/linkedin-import")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body))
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

#[tokio::test]
async fn ac_259_parses_and_deduplicates_linkedin_alerts() {
    let root = Root::new();
    root.write(
        "data/pipeline.md",
        "# Pipeline\n\n## Pending\n- [ ] https://www.linkedin.com/jobs/view/1000000002 | Existing | Role\n\n## Processed\n",
    );
    root.write(
        "applications.md",
        "| 1 | Northwind | Existing role | 8 | Applied | https://www.linkedin.com/comm/jobs/view/1000000003 |\n",
    );
    let text = concat!(
        "Staff Platform Engineer\nAcme Inc\nRemote US\n",
        "https://www.linkedin.com/jobs/view/1000000001?trk=alert\n",
        "https://uk.linkedin.com/comm/jobs/view/1000000004?trk=alert\n",
        "https://redirect.example.test/?url=https%3A%2F%2Fwww.linkedin.com%2Fjobs%2Fsearch%2F%3FcurrentJobId%3D1000000005\n",
        "linkedin.com/jobs/view/1000000006\n",
        "https://www.linkedin.com/jobs/search/?currentJobId=3D1000000007=\r\n&trk=alert\n",
        "HTTPS://www.linkedin.com/jobs/view/1000000008\n",
        "https://www.linkedin.com/jobs/view/1000000002\n",
        "https://www.linkedin.com/jobs/view/1000000003\n",
        "https://linkedin.com.evil.example/jobs/view/1000000009\n",
        "https://example.test/linkedin.com/jobs/view/1000000010\n",
        "https://example.test/jobs/view/1000000011\n",
        "https://www.linkedin.com/jobs/view/1000000001\n",
    );

    let (status, body) = root.post(json!({"text": text})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["added"], 6);
    assert_eq!(body["already"], 2);
    assert_eq!(body["found"], 8);
    assert_eq!(
        body["message"],
        "6 LinkedIn jobs added. Open Pipeline to review them. 2 were already in your list."
    );

    let pipeline = fs::read_to_string(root.data_file("data/pipeline.md")).unwrap();
    let positions = [
        "1000000001",
        "1000000004",
        "1000000005",
        "1000000006",
        "1000000007",
        "1000000008",
    ]
    .map(|id| pipeline.find(&format!("/jobs/view/{id}")).unwrap());
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(pipeline.contains("| Acme Inc | Staff Platform Engineer | Remote US"));
    assert_eq!(pipeline.matches("linkedin.com/jobs/view/").count(), 7);

    let history = fs::read_to_string(root.data_file("data/scan-history.tsv")).unwrap();
    let rows = history.lines().skip(1).collect::<Vec<_>>();
    assert_eq!(rows.len(), 6);
    assert!(
        rows.iter()
            .all(|row| row.split('\t').nth(2) == Some("linkedin-import"))
    );
    assert!(
        rows.iter()
            .all(|row| row.split('\t').nth(5) == Some("added"))
    );

    let (status, body) = root.post_raw(b"[]").await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = root.post_raw(b"not json").await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = root.post(json!({"dryRun": true})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["found"], 0);
}

#[tokio::test]
async fn ac_260_enforces_utf16_limit_and_dry_run_is_read_only() {
    let root = Root::new();
    let text = "https://www.linkedin.com/jobs/view/1000000001";
    let (status, body) = root.post(json!({"text": text, "dryRun": true})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["added"], 1);
    assert_eq!(body["found"], 1);
    assert_eq!(body["message"], "1 LinkedIn job found. Nothing was saved.");
    assert!(!root.data_file("data/pipeline.md").exists());
    assert!(!root.data_file("data/scan-history.tsv").exists());

    let exact_limit = format!(
        "{{\"text\":\"{}\",\"dryRun\":true}}",
        "\\u0000".repeat(2_000_000)
    );
    assert!(exact_limit.len() <= 12 * 1024 * 1024 + 128 * 1024);
    let (status, body) = post_on(&root.app(), exact_limit.into_bytes()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["found"], 0);
    assert_eq!(body["error"], Value::Null);

    let oversized = format!("{{\"text\":\"{}\"}}", "\\u0000".repeat(2_000_001));
    let (status, body) = post_on(&root.app(), oversized.into_bytes()).await;
    assert_eq!(status, 413, "{body}");
    assert_eq!(body["error"], "too-large");
    assert_eq!(body["found"], 0);
    assert!(!root.data_file("data/pipeline.md").exists());
    assert!(!root.data_file("data/scan-history.tsv").exists());
}

#[tokio::test]
async fn ac_261_persists_pipeline_and_history_with_partial_history_error() {
    let root = Root::new();
    let app = root.app();
    let request = json!({
        "text": "Senior Engineer\nExample Co\nRemote, US\nhttps://www.linkedin.com/jobs/view/1000000001"
    });
    let bytes = serde_json::to_vec(&request).unwrap();
    let (left, right) = tokio::join!(post_on(&app, bytes.clone()), post_on(&app, bytes.clone()));
    assert_eq!(left.0, 200, "{}", left.1);
    assert_eq!(right.0, 200, "{}", right.1);

    let pipeline_path = root.data_file("data/pipeline.md");
    let pipeline = fs::read_to_string(&pipeline_path).unwrap();
    assert!(pipeline.starts_with("# Pipeline — Pending URLs\n"));
    assert_eq!(pipeline.matches("/jobs/view/1000000001").count(), 1);
    assert!(pipeline.contains("| Example Co | Senior Engineer | Remote, US"));
    let history = fs::read_to_string(root.data_file("data/scan-history.tsv")).unwrap();
    assert_eq!(history.lines().count(), 2);
    assert_eq!(history.matches("/jobs/view/1000000001").count(), 1);

    let unreadable_pipeline = Root::new();
    fs::create_dir_all(unreadable_pipeline.data_file("data/pipeline.md")).unwrap();
    let (status, body) = unreadable_pipeline
        .post(json!({"text": "https://www.linkedin.com/jobs/view/1000000002"}))
        .await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["added"], 0);
    assert!(body["error"].as_str().unwrap().contains("pipeline.md"));
    assert!(body.get("uncertain").is_none());
    assert!(
        !unreadable_pipeline
            .data_file("data/scan-history.tsv")
            .exists()
    );

    let unreadable_tracker = Root::new();
    fs::create_dir_all(unreadable_tracker.data_file("applications.md")).unwrap();
    let (status, body) = unreadable_tracker
        .post(json!({"text": "https://www.linkedin.com/jobs/view/1000000003"}))
        .await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["added"], 0);
    assert!(body["error"].as_str().unwrap().contains("applications.md"));
    assert!(!unreadable_tracker.data_file("data/pipeline.md").exists());

    let history_failure = Root::new();
    fs::create_dir_all(history_failure.data_file("data/scan-history.tsv")).unwrap();
    let (status, body) = history_failure
        .post(json!({"text": "https://www.linkedin.com/jobs/view/1000000004"}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["added"], 1);
    assert!(
        body["historyError"]
            .as_str()
            .is_some_and(|error| !error.is_empty())
    );
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("The scan history could not be updated.")
    );
    assert!(
        fs::read_to_string(history_failure.data_file("data/pipeline.md"))
            .unwrap()
            .contains("/jobs/view/1000000004")
    );
}
