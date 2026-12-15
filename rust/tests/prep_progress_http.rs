use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-prep-progress-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn state_file(&self) -> PathBuf {
        self.0.join("data").join("prep-progress.json")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(root: &TempRoot, method: &str, body: Option<String>) -> (u16, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri("/api/prep-progress")
        .header("host", "127.0.0.1:3000");
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            body.into_bytes()
        }
        None => Vec::new(),
    };
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn request_raw(root: &TempRoot, method: &str, body: Vec<u8>) -> (u16, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri("/api/prep-progress")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body))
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

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn ac_001_get_missing_progress_returns_empty_maps() {
    let root = TempRoot::new();
    let (status, body) = request(&root, "GET", None).await;

    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({ "ticks": {}, "tasks": {} }));
}

#[tokio::test]
async fn ac_002_get_normalizes_persisted_progress() {
    let root = TempRoot::new();
    fs::create_dir_all(root.state_file().parent().unwrap()).unwrap();
    let long_id = "i".repeat(45);
    let long_text = "t".repeat(305);
    let mut ticks = serde_json::Map::new();
    for index in 0..4_999 {
        ticks.insert(format!("tick-{index}"), json!(true));
    }
    ticks.insert("__proto__".to_owned(), json!(true));
    ticks.insert("tick-5000".to_owned(), json!(true));
    let many_tasks = (0..205)
        .map(|index| json!({ "id": index.to_string(), "text": "task" }))
        .collect::<Vec<_>>();
    let mut tasks = serde_json::Map::new();
    tasks.insert(
        "acme".to_owned(),
        json!([
            { "id": long_id, "text": long_text, "done": true, "extra": 7 },
            { "id": "2", "text": "strict boolean", "done": 1 },
            { "text": "missing id" }
        ]),
    );
    tasks.insert("many".to_owned(), json!(many_tasks));
    tasks.insert(
        "__proto__".to_owned(),
        json!([{ "id": "x", "text": "excluded", "done": true }]),
    );
    tasks.insert("invalid".to_owned(), json!("not a list"));
    for index in 0..500 {
        tasks.insert(format!("company-{index}"), json!([]));
    }
    fs::write(
        root.state_file(),
        serde_json::to_vec(&json!({
            "ticks": ticks,
            "tasks": tasks,
            "extra": true
        }))
        .unwrap(),
    )
    .unwrap();

    let (status, body) = request(&root, "GET", None).await;
    let value = json_body(&body);

    assert_eq!(status, 200);
    assert_eq!(value["ticks"].as_object().unwrap().len(), 4_999);
    assert_eq!(value["ticks"]["tick-0"], true);
    assert!(value["ticks"].get("__proto__").is_none());
    assert_eq!(value["ticks"].get("tick-5000"), None);
    assert_eq!(value["tasks"]["acme"][0]["id"], "i".repeat(40));
    assert_eq!(value["tasks"]["acme"][0]["text"], "t".repeat(300));
    assert_eq!(value["tasks"]["acme"][0]["done"], true);
    assert_eq!(value["tasks"]["acme"][0].as_object().unwrap().len(), 3);
    assert_eq!(value["tasks"]["acme"][1]["done"], false);
    assert_eq!(value["tasks"]["acme"].as_array().unwrap().len(), 2);
    assert!(value["tasks"].get("__proto__").is_none());
    assert!(value["tasks"].get("invalid").is_none());
    assert_eq!(value["tasks"]["many"].as_array().unwrap().len(), 200);
    assert!(value["tasks"].get("company-495").is_some());
    assert!(value["tasks"].get("company-496").is_none());
    assert!(value.get("extra").is_none());

    fs::write(
        root.state_file(),
        b"{\"ticks\":{\"\xff\":true},\"tasks\":{}}",
    )
    .unwrap();
    let (status, body) = request(&root, "GET", None).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["ticks"]["�"], true);
}

#[tokio::test]
async fn ac_003_get_damaged_progress_reports_error_and_preserves_file() {
    let root = TempRoot::new();
    fs::create_dir_all(root.state_file().parent().unwrap()).unwrap();
    fs::write(root.state_file(), b"{broken json").unwrap();

    let (status, body) = request(&root, "GET", None).await;

    assert_eq!(status, 500);
    assert_eq!(
        json_body(&body),
        json!({ "error": "data/prep-progress.json could not be read. Fix or delete it, then reload." })
    );
    assert_eq!(fs::read(root.state_file()).unwrap(), b"{broken json");
}

#[tokio::test]
async fn ac_004_put_rejects_invalid_json_and_oversized_tasks() {
    let root = TempRoot::new();
    fs::create_dir_all(root.state_file().parent().unwrap()).unwrap();
    let original = br#"{"ticks":{"saved":true},"tasks":{}}"#;
    fs::write(root.state_file(), original).unwrap();

    for bad_body in ["not-json", "null", "[]", "true"] {
        let (status, body) = request(&root, "PUT", Some(bad_body.to_owned())).await;
        assert_eq!(status, 400);
        assert_eq!(
            json_body(&body),
            json!({ "error": "Expected a JSON object." })
        );
    }

    let oversized = json!({
        "tasks": { "acme": [{ "id": "1", "text": "🙂".repeat(151) }] }
    });
    let (status, body) = request(&root, "PUT", Some(oversized.to_string())).await;
    assert_eq!(status, 400);
    assert_eq!(
        json_body(&body),
        json!({ "error": "A task is longer than 300 characters. Shorten it." })
    );
    assert_eq!(fs::read(root.state_file()).unwrap(), original);

    let (status, body) = request_raw(
        &root,
        "PUT",
        b"{\"ticks\":{\"\xff\":true},\"tasks\":{}}".to_vec(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({ "ok": true }));
    let persisted: Value = serde_json::from_slice(&fs::read(root.state_file()).unwrap()).unwrap();
    assert_eq!(persisted["ticks"]["�"], true);
}

#[tokio::test]
async fn ac_005_put_normalizes_and_persists_progress() {
    let root = TempRoot::new();
    fs::create_dir_all(root.state_file().parent().unwrap()).unwrap();
    fs::write(root.state_file(), b"previous state").unwrap();
    let body = json!({
        "ticks": { "done": true, "notBoolean": 1, "__proto__": true },
        "tasks": {
            "acme": [
                { "id": "i".repeat(45), "text": "🙂".repeat(150), "done": true, "extra": "discard" },
                { "id": "bad", "text": "invalid", "done": 1 },
                { "id": 4, "text": "invalid" }
            ],
            "__proto__": [{ "id": "x", "text": "excluded" }]
        },
        "extra": true
    });
    let (status, response) = request(&root, "PUT", Some(body.to_string())).await;

    assert_eq!(status, 200);
    assert_eq!(json_body(&response), json!({ "ok": true }));
    let persisted: Value = serde_json::from_slice(&fs::read(root.state_file()).unwrap()).unwrap();
    assert_eq!(persisted["ticks"], json!({ "done": true }));
    assert_eq!(persisted["tasks"]["acme"].as_array().unwrap().len(), 2);
    assert_eq!(persisted["tasks"]["acme"][0]["id"], "i".repeat(40));
    assert_eq!(persisted["tasks"]["acme"][0]["text"], "🙂".repeat(150));
    assert_eq!(persisted["tasks"]["acme"][0]["done"], true);
    assert_eq!(persisted["tasks"]["acme"][1]["done"], false);
    assert!(persisted.get("extra").is_none());
    assert!(persisted["tasks"].get("__proto__").is_none());

    let (status, readback) = request(&root, "GET", None).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&readback), persisted);
}

#[tokio::test]
async fn ac_006_put_reports_write_failures_and_cleans_up_temporary_files() {
    let root = TempRoot::new();
    fs::create_dir_all(root.state_file()).unwrap();
    let body = json!({ "ticks": {}, "tasks": {} });

    let (status, response) = request(&root, "PUT", Some(body.to_string())).await;

    assert_eq!(status, 500);
    assert_eq!(
        json_body(&response),
        json!({ "error": "Could not write data/prep-progress.json." })
    );
    let entries = fs::read_dir(root.state_file().parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(entries, ["prep-progress.json"]);
}

#[tokio::test]
async fn ac_127_round_trips_lone_surrogates_and_counts_utf16_units() {
    let root = TempRoot::new();
    let id = format!("{}\\uD800", "i".repeat(39));
    let text = format!("{}\\uDFFF", "t".repeat(299));
    let private_use = '\u{e000}';
    let body = format!(
        r#"{{"tasks":{{"acme":[{{"id":"{}","text":"{}","done":true}},{{"id":"pair","text":"\uD83D\uDE42","done":false}},{{"id":"literal","text":"{}","done":false}}]}}}}"#,
        id, text, private_use,
    );

    let (status, response) = request(&root, "PUT", Some(body)).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&response));
    assert_eq!(json_body(&response), json!({"ok":true}));
    let persisted = fs::read_to_string(root.state_file()).unwrap();
    assert!(persisted.contains(&format!("{}\\ud800", "i".repeat(39))));
    assert!(persisted.contains(&format!("{}\\udfff", "t".repeat(299))));
    assert!(persisted.contains("🙂"));
    assert!(persisted.contains(private_use));
    assert!(!persisted.contains('\u{e001}'));

    let (status, readback) = request(&root, "GET", None).await;
    let readback = String::from_utf8(readback).unwrap();
    assert_eq!(status, 200);
    assert!(readback.contains(&format!("{}\\ud800", "i".repeat(39))));
    assert!(readback.contains(&format!("{}\\udfff", "t".repeat(299))));
    assert!(readback.contains("🙂"));
    assert!(readback.contains(private_use));

    let oversized = format!(
        r#"{{"tasks":{{"acme":[{{"id":"task","text":"{}\\uD800"}}]}}}}"#,
        "x".repeat(300)
    );
    let (status, response) = request(&root, "PUT", Some(oversized)).await;
    assert_eq!(status, 400);
    assert_eq!(
        json_body(&response),
        json!({"error":"A task is longer than 300 characters. Shorten it."})
    );
    assert_eq!(fs::read_to_string(root.state_file()).unwrap(), persisted);
}
