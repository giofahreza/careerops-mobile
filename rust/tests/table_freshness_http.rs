#![cfg(unix)]

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::to_bytes,
    http::{Method, Request, StatusCode},
};
use career_ops_server::{
    app_with_roots_and_profile_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    parent: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let parent = std::env::temp_dir().join(format!(
            "career-ops-table-freshness-{}-{id}",
            std::process::id()
        ));
        let data = parent.join("data-root");
        let code = parent.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { parent, data, code }
    }

    fn app(&self) -> Router {
        self.app_with_profile_override(None)
    }

    fn app_with_profile_override(&self, profile_override: Option<PathBuf>) -> Router {
        app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            profile_override,
        )
    }

    fn table(&self, name: &str, body: &str) {
        let templates = self.code.join("templates");
        fs::create_dir_all(&templates).unwrap();
        fs::write(templates.join(name), body).unwrap();
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.parent);
    }
}

async fn get(app: Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn ac_322_discovers_code_root_tables_and_reports_expired_and_review_due() {
    let root = Root::new();
    root.table(
        "wages.yml",
        r#"covenants:
  - jurisdiction: XX-OLD
    as_of: "2025-01-31"
    next_effective: "2025-02-01"
    sources: ["https://example.test/xx-old"]
  - jurisdiction: XX-DUE
    as_of: "2024-01-01"
    sources: "https://example.test/xx-due"
  - jurisdiction: XX-MISSING
    rule: no verification date
keyed:
  XX-MAP:
    as_of: "2025-12-31"
  XX-MAP-MISSING:
    rule: no verification date
"#,
    );
    fs::create_dir_all(root.data.join("templates")).unwrap();
    fs::write(
        root.data.join("templates/ignored.yml"),
        "rows: [{jurisdiction: DATA-ONLY, as_of: '2020-01-01'}]\n",
    )
    .unwrap();

    let (status, body) = get(
        root.app(),
        "/api/table-freshness?today=2026-03-31&maxAgeMonths=12",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["today"], "2026-03-31");
    assert_eq!(body["maxAgeMonths"], 12);
    assert_eq!(body["tablesScanned"], 1);
    assert_eq!(body["rowsChecked"], 3);
    assert_eq!(body["exitCode"], 1);
    assert_eq!(body["findings"].as_array().unwrap().len(), 3);
    assert!(body["findings"].as_array().unwrap().iter().any(|finding| {
        finding["type"] == "expired"
            && finding["jurisdiction"] == "XX-OLD"
            && finding["sources"][0] == "https://example.test/xx-old"
    }));
    assert!(
        body["warnings"].as_array().unwrap().iter().any(|warning| {
            warning["jurisdiction"] == "XX-MISSING" && warning["field"] == "as_of"
        })
    );
}

#[tokio::test]
async fn ac_322_uses_selected_profile_threshold_and_warns_on_invalid_config() {
    let root = Root::new();
    root.table(
        "rates.yaml",
        "rows:\n  - jurisdiction: XX-RATE\n    as_of: '2025-08-01'\n",
    );
    let profile = root.data.join("profiles/active.yml");
    fs::create_dir_all(profile.parent().unwrap()).unwrap();
    fs::write(&profile, "table_freshness:\n  max_age_months: 2\n").unwrap();

    let (status, body) = get(
        root.app_with_profile_override(Some(profile.clone())),
        "/api/table-freshness?today=2025-10-15",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["maxAgeMonths"], 2);
    assert_eq!(body["findings"][0]["type"], "review-due");

    fs::write(&profile, "table_freshness:\n  max_age_months: 2.5\n").unwrap();
    let (status, body) = get(
        root.app_with_profile_override(Some(profile)),
        "/api/table-freshness?today=2025-10-15",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["maxAgeMonths"], 12);
    assert_eq!(body["findings"].as_array().unwrap().len(), 0);
    assert!(body["warnings"].as_array().unwrap().iter().any(|warning| {
        warning["file"] == "config/profile.yml"
            && warning["field"] == "table_freshness.max_age_months"
    }));
}

#[tokio::test]
async fn ac_322_rejects_invalid_query_values_and_skips_bad_yaml() {
    let root = Root::new();
    root.table("broken.yml", "rows: [\n");
    root.table("ignored.txt", "not yaml");

    let (status, body) = get(root.app(), "/api/table-freshness?today=2026-02-30").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "Invalid today value — expected YYYY-MM-DD");

    let (status, body) = get(root.app(), "/api/table-freshness?maxAgeMonths=6.5").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"],
        "Invalid maxAgeMonths value — expected a safe positive integer"
    );

    let (status, body) = get(root.app(), "/api/table-freshness?today=2026-02-28").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tablesScanned"], 0);
    assert!(body["warnings"].as_array().unwrap().iter().any(|warning| {
        warning["file"] == "broken.yml"
            && warning["detail"]
                .as_str()
                .unwrap()
                .starts_with("YAML parse error")
    }));
}

#[tokio::test]
async fn ac_322_malformed_dates_warn_and_skip_rows() {
    let root = Root::new();
    root.table(
        "bad-dates.yml",
        "rows:\n  - jurisdiction: XX-AS-OF\n    as_of: '2026-02-30'\n  - jurisdiction: XX-NEXT\n    as_of: '2026-01-01'\n    next_effective: 'tomorrow'\n",
    );

    let (status, body) = get(root.app(), "/api/table-freshness?today=2026-02-28").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tablesScanned"], 1);
    assert_eq!(body["rowsChecked"], 0);
    assert_eq!(body["findings"], json!([]));
    assert!(
        body["warnings"].as_array().unwrap().iter().any(|warning| {
            warning["jurisdiction"] == "XX-AS-OF" && warning["field"] == "as_of"
        })
    );
    assert!(body["warnings"].as_array().unwrap().iter().any(|warning| {
        warning["jurisdiction"] == "XX-NEXT" && warning["field"] == "next_effective"
    }));
}

#[tokio::test]
async fn ac_322_missing_templates_returns_empty_without_writes() {
    let root = Root::new();
    fs::create_dir_all(root.data.join("templates")).unwrap();
    fs::write(
        root.data.join("templates/data-only.yml"),
        "rows: [{jurisdiction: DATA, as_of: '2020-01-01'}]\n",
    )
    .unwrap();

    let (status, body) = get(root.app(), "/api/table-freshness?today=2026-02-28").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tablesScanned"], 0);
    assert_eq!(body["rowsChecked"], 0);
    assert_eq!(body["findings"], json!([]));
    assert_eq!(body["warnings"], json!([]));
    assert!(!root.data.join(".career-ops-web").exists());
}
