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
            "career-ops-followups-override-{}-{id}",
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
                .uri("/api/followups/override")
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

const HEADER: &str = "# Follow-ups\n\n| num | appNum | date | company | role | channel | contact | notes |\n|---|---|---|---|---|---|---|---|\n";

#[tokio::test]
async fn ac_063_validates_pin_requests() {
    let roots = Roots::new();
    let app = roots.app(None);
    for (body, expected) in [
        (
            json!({"date":"2030-01-15"}),
            "appNum (application #) required",
        ),
        (
            json!({"appNum":"01","date":"2030-01-15"}),
            "appNum (application #) required",
        ),
        (
            json!({"appNum":1,"date":""}),
            "date must be a real calendar date (YYYY-MM-DD)",
        ),
        (
            json!({"appNum":1,"date":"2030-02-29"}),
            "date must be a real calendar date (YYYY-MM-DD)",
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
                    .uri("/api/followups/override")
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
    assert!(!roots.default_log().exists());

    let (status, response) = post(app, json!({"appNum":" 42 ","date":" 2030-01-15 "})).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&response),
        json!({"ok":true,"appNum":42,"date":"2030-01-15"})
    );
}

#[tokio::test]
async fn ac_064_replaces_pins_and_preserves_markdown() {
    let roots = Roots::new();
    let log = roots.default_log();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();

    let (status, response) = post(roots.app(None), json!({"appNum":5,"date":"2030-01-15"})).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&response),
        json!({"ok":true,"appNum":5,"date":"2030-01-15"})
    );
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        format!("{HEADER}- next #5 2030-01-15 (set {today})\n")
    );

    let source = "# Custom history\r\n- next #5 2029-01-01 (set 2028-01-01)\r\n| 1 | 5 | 2027-01-01 | Acme | | Email | | |\r\n- next #50 2030-01-20 (set 2030-01-01)\r\n- next #5 invalid legacy directive\r\n";
    fs::write(&log, source).unwrap();
    let app = roots.app(None);
    let (status, _) = post(app.clone(), json!({"appNum":5,"date":"2030-01-16"})).await;
    assert_eq!(status, 200);
    let expected = "# Custom history\r\n| 1 | 5 | 2027-01-01 | Acme | | Email | | |\r\n- next #50 2030-01-20 (set 2030-01-01)\r\n- next #5 2030-01-16 (set TODAY)\r\n".replace("TODAY", &today);
    assert_eq!(fs::read_to_string(&log).unwrap(), expected);

    let before = fs::read(&log).unwrap();
    let (status, response) = post(app, json!({"appNum":5,"date":"2030-01-16"})).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&response),
        json!({"ok":true,"appNum":5,"date":"2030-01-16"})
    );
    assert_eq!(
        fs::read(&log).unwrap(),
        before,
        "identical pins should be a no-op"
    );
}

#[tokio::test]
async fn ac_065_clears_only_the_requested_pin() {
    let roots = Roots::new();
    let log = roots.default_log();
    let (status, response) = delete(roots.app(None), json!({"appNum":5})).await;
    assert_eq!(status, 404);
    assert_eq!(json_body(&response), json!({"error":"no follow-up log"}));

    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let source = "# Custom history\r\n- next #5 2029-01-01 (set 2028-01-01)\r\n- next #50 2030-01-20 (set 2030-01-01)\r\n- next #5 malformed\r\n| 1 | 5 | 2027-01-01 | Acme | | Email | | |\r\n\r\n";
    fs::write(&log, source).unwrap();
    let (status, response) = delete(roots.app(None), json!({"appNum":"5"})).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response), json!({"ok":true,"appNum":5}));
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "# Custom history\r\n- next #50 2030-01-20 (set 2030-01-01)\r\n| 1 | 5 | 2027-01-01 | Acme | | Email | | |\r\n\r\n"
    );

    let (status, response) = delete(roots.app(None), json!({"appNum":5})).await;
    assert_eq!(status, 404);
    assert_eq!(
        json_body(&response),
        json!({"error":"no pinned next-date for application #5"})
    );
}

#[tokio::test]
async fn ac_066_honors_followups_path_override() {
    for absolute in [true, false] {
        let roots = Roots::new();
        let relative = PathBuf::from("selected/follow-ups.md");
        let override_path = if absolute {
            roots.data.parent().unwrap().join("selected-absolute.md")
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
            "# Selected\n- next #8 2029-01-01 (set 2029-01-01)\n",
        )
        .unwrap();
        fs::create_dir_all(roots.default_log().parent().unwrap()).unwrap();
        let original = format!("{HEADER}- next #9 2029-01-01 (set 2029-01-01)\n");
        fs::write(roots.default_log(), &original).unwrap();

        let app = roots.app(Some(override_path));
        let (status, _) = post(app.clone(), json!({"appNum":8,"date":"2030-01-01"})).await;
        assert_eq!(status, 200);
        let (status, _) = delete(app, json!({"appNum":9})).await;
        assert_eq!(status, 404);
        assert_eq!(fs::read_to_string(roots.default_log()).unwrap(), original);
        assert!(
            fs::read_to_string(selected)
                .unwrap()
                .contains("- next #8 2030-01-01")
        );
    }
}

#[tokio::test]
async fn ac_067_serializes_and_reports_lock_contention() {
    let roots = Roots::new();
    let app = roots.app(None);
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let app = app.clone();
        tasks.spawn(async move { post(app, json!({"appNum":5,"date":"2030-01-15"})).await });
    }
    while let Some(result) = tasks.join_next().await {
        let (status, response) = result.unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&response));
    }
    let content = fs::read_to_string(roots.default_log()).unwrap();
    assert_eq!(content.matches("- next #5 2030-01-15").count(), 1);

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
    fs::create_dir_all(&lock).unwrap();
    fs::write(
        lock.join("owner.json"),
        serde_json::to_vec(&json!({
            "pid":std::process::id(),
            "token":"core-compatible-live-owner",
            "started_at":"2030-01-01T00:00:00.000Z",
            "followups":canonical_file,
        }))
        .unwrap(),
    )
    .unwrap();
    let before = fs::read(roots.default_log()).unwrap();
    let (status, response, headers) = request(
        roots.app(None),
        Method::POST,
        Some(json!({"appNum":6,"date":"2030-01-16"})),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(headers.get("retry-after").unwrap(), "1");
    assert_eq!(
        json_body(&response),
        json!({"error":"follow-ups file is busy — try again in a moment"})
    );
    assert_eq!(fs::read(roots.default_log()).unwrap(), before);
    fs::remove_dir_all(lock).unwrap();
}
