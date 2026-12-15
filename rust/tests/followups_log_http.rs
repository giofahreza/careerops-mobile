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
    app_with_roots_and_followups_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Roots {
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-followups-log-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { data, code }
    }

    fn default_log(&self) -> PathBuf {
        self.data.join("data/follow-ups.md")
    }

    fn app(&self, override_path: Option<PathBuf>) -> Router {
        app_with_roots_and_followups_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            override_path,
        )
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        if let Some(base) = self.data.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }
}

async fn request(
    app: Router,
    method: Method,
    body: Option<Value>,
) -> (u16, Vec<u8>, axum::http::HeaderMap) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri("/api/followups/log")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body, headers)
}

async fn post(app: Router, body: Value) -> (u16, Vec<u8>) {
    let (status, body, _) = request(app, Method::POST, Some(body)).await;
    (status, body)
}

async fn delete(app: Router, body: Value) -> (u16, Vec<u8>) {
    let (status, body, _) = request(app, Method::DELETE, Some(body)).await;
    (status, body)
}

fn json_body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

const TABLE_HEADER: &str = "| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n";

#[tokio::test]
async fn ac_057_validates_and_normalizes_log_payload() {
    let roots = Roots::new();
    let app = roots.app(None);

    for (body, expected) in [
        (json!({"company":"Acme"}), "appNum (application #) required"),
        (
            json!({"appNum":"01","company":"Acme"}),
            "appNum (application #) required",
        ),
        (json!({"appNum":1,"company":"  "}), "company required"),
        (
            json!({"appNum":1,"company":"Acme","date":20261124}),
            "date must be a string",
        ),
        (
            json!({"appNum":1,"company":"Acme","date":"2026-02-29"}),
            "date must be a real calendar date (YYYY-MM-DD)",
        ),
        (
            json!({"appNum":1,"company":"Acme","channel":false}),
            "channel must be a string",
        ),
        (
            json!({"appNum":1,"company":"Acme","channel":"sms"}),
            "channel must be one of: Email, LinkedIn, Phone, Other",
        ),
    ] {
        let (status, response) = post(app.clone(), body).await;
        assert_eq!(status, 400);
        assert_eq!(json_body(&response), json!({"error":expected}));
    }
    for body in ["[]", "null", "not json"] {
        let response = roots
            .app(None)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/followups/log")
                    .header("host", "127.0.0.1:3000")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400);
        assert_eq!(
            json_body(&to_bytes(response.into_body(), usize::MAX).await.unwrap()),
            json!({"error":"bad json"})
        );
    }
    assert!(
        !roots.default_log().exists(),
        "invalid payloads must not create the log"
    );

    let long_role = "R".repeat(90);
    let long_contact = "C".repeat(130);
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let (status, response) = post(
        app,
        json!({
            "num":"4",
            "company":"  Acme |\r\n Corp  ",
            "role":long_role,
            "contact":long_contact,
            "note":"line one\nline two | follow-up",
            "channel":"lInKeDiN",
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&response),
        json!({"ok":true,"num":1,"appNum":4,"date":today,"channel":"LinkedIn"})
    );
    let saved = fs::read_to_string(roots.default_log()).unwrap();
    assert!(saved.ends_with(&format!(
        "| 1 | 4 | {today} | Acme /  Corp | {} | LinkedIn | {} | line one line two / follow-up |\n",
        "R".repeat(80),
        "C".repeat(120),
    )));
}

#[tokio::test]
async fn ac_058_appends_numbered_rows_and_preserves_existing_content() {
    let roots = Roots::new();
    let log = roots.default_log();

    let (status, response) = post(
        roots.app(None),
        json!({"appNum":2,"date":"2026-11-20","company":"First"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response)["num"], 1);
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        format!("# Follow-ups\n\n{TABLE_HEADER}| 1 | 2 | 2026-11-20 | First |  | Other |  |  |\n")
    );

    let source = "# Follow-ups\n| # | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n- legacy follow-up # 999\n| 7old | 8 | 2026-11-19 | Existing | | Email | | |";
    fs::write(&log, source).unwrap();
    let (status, response) = post(
        roots.app(None),
        json!({"appNum":3,"date":"2026-11-21","company":"Next"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response)["num"], 8);
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        format!("{source}\n| 8 | 3 | 2026-11-21 | Next |  | Other |  |  |\n")
    );
}

#[tokio::test]
async fn ac_059_deletes_only_the_requested_table_row() {
    let roots = Roots::new();
    let log = roots.default_log();

    let (status, response) = delete(roots.app(None), json!({"num":1})).await;
    assert_eq!(status, 404);
    assert_eq!(json_body(&response), json!({"error":"no follow-up log"}));

    let source = "# Follow-ups\n\n- legacy follow-up #1\n| 1 | 5 | 2026-11-20 | First | | Email | | |\n| 1 | 6 | 2026-11-21 | Second | | Phone | | |\n\n";
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(&log, source).unwrap();
    let (status, response) = delete(roots.app(None), json!({"num":"1"})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response), json!({"ok":true,"num":1}));
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "# Follow-ups\n\n- legacy follow-up #1\n| 1 | 6 | 2026-11-21 | Second | | Phone | | |\n\n"
    );

    let (status, response) = delete(roots.app(None), json!({"num":9})).await;
    assert_eq!(status, 404);
    assert_eq!(
        json_body(&response),
        json!({"error":"follow-up #9 not found"})
    );
}

#[tokio::test]
async fn ac_060_honors_followups_path_override() {
    for absolute in [true, false] {
        let roots = Roots::new();
        let relative = PathBuf::from("selected/follow-ups.md");
        let override_path = if absolute {
            roots.data.parent().unwrap().join("absolute-selected.md")
        } else {
            relative
        };
        let selected = if override_path.is_absolute() {
            override_path.clone()
        } else {
            roots.code.join(&override_path)
        };
        fs::create_dir_all(selected.parent().unwrap()).unwrap();
        fs::write(
            &selected,
            format!("{TABLE_HEADER}| 1 | 8 | 2026-11-20 | Selected | | Other | | |\n"),
        )
        .unwrap();
        fs::create_dir_all(roots.default_log().parent().unwrap()).unwrap();
        let default_original =
            format!("{TABLE_HEADER}| 1 | 9 | 2026-11-20 | Default | | Other | | |\n");
        fs::write(roots.default_log(), &default_original).unwrap();

        let app = roots.app(Some(override_path));
        let (status, response) = post(
            app.clone(),
            json!({"appNum":10,"date":"2026-11-21","company":"Selected append"}),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(json_body(&response)["num"], 2);
        let (status, _) = delete(app, json!({"num":1})).await;
        assert_eq!(status, 200);
        assert_eq!(
            fs::read_to_string(roots.default_log()).unwrap(),
            default_original
        );
        let selected_text = fs::read_to_string(selected).unwrap();
        assert!(!selected_text.contains("| 1 | 8 |"));
        assert!(selected_text.contains("| 2 | 10 | 2026-11-21 | Selected append |"));
    }
}

#[tokio::test]
async fn ac_061_serializes_concurrent_writes_and_shares_lock_identity() {
    let roots = Roots::new();
    let app = roots.app(None);
    let mut tasks = tokio::task::JoinSet::new();
    for app_num in 1..=16 {
        let app = app.clone();
        tasks.spawn(async move {
            post(
                app,
                json!({"appNum":app_num,"date":"2026-11-20","company":format!("Company {app_num}")}),
            )
            .await
        });
    }
    let mut nums = Vec::new();
    while let Some(result) = tasks.join_next().await {
        let (status, response) = result.unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&response));
        nums.push(json_body(&response)["num"].as_u64().unwrap());
    }
    nums.sort_unstable();
    assert_eq!(nums, (1..=16).collect::<Vec<_>>());
    let content = fs::read_to_string(roots.default_log()).unwrap();
    assert_eq!(
        content
            .lines()
            .filter(|line| line.starts_with("| ")
                && line.as_bytes().get(2).is_some_and(u8::is_ascii_digit))
            .count(),
        16
    );

    // The core derives the same shared lock from the canonicalized file path.
    let canonical_parent = roots
        .default_log()
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let canonical_file = canonical_parent.join(roots.default_log().file_name().unwrap());
    let digest = Sha256::digest(canonical_file.to_string_lossy().as_bytes());
    let key = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let lock = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("career-ops-followups-{key}.lock"));
    assert!(
        !lock.exists(),
        "successful writes must release the shared lock"
    );
}

#[tokio::test]
async fn ac_062_reports_busy_lock_without_writing() {
    let roots = Roots::new();
    let log = roots.default_log();
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let original = format!("{TABLE_HEADER}| 1 | 2 | 2026-11-20 | Original | | Other | | |\n");
    fs::write(&log, &original).unwrap();

    let canonical_parent = log.parent().unwrap().canonicalize().unwrap();
    let canonical_file = canonical_parent.join(log.file_name().unwrap());
    let digest = Sha256::digest(canonical_file.to_string_lossy().as_bytes());
    let key = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let lock = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("career-ops-followups-{key}.lock"));
    fs::create_dir_all(&lock).unwrap();
    fs::write(
        lock.join("owner.json"),
        serde_json::to_vec(&json!({
            "pid":std::process::id(),
            "token":"legacy-core-owner",
            "started_at":"2026-11-20T00:00:00.000Z",
            "followups":canonical_file,
        }))
        .unwrap(),
    )
    .unwrap();

    let (status, response, headers) = request(
        roots.app(None),
        Method::POST,
        Some(json!({"appNum":3,"date":"2026-11-21","company":"Must not append"})),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(headers.get("retry-after").unwrap(), "1");
    assert_eq!(
        json_body(&response),
        json!({"error":"follow-ups file is busy — try again in a moment"})
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), original);
    fs::remove_dir_all(lock).unwrap();

    let failure_roots = Roots::new();
    let directory_log = failure_roots.data.join("data/follow-ups.md");
    fs::create_dir_all(&directory_log).unwrap();
    let (status, response, _) = request(
        failure_roots.app(Some(directory_log.clone())),
        Method::POST,
        Some(json!({"appNum":3,"date":"2026-11-21","company":"Must fail"})),
    )
    .await;
    assert_eq!(status, 500);
    assert!(json_body(&response)["error"].is_string());
}
