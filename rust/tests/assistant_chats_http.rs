use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::process::Command;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request},
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "career-ops-assistant-chats-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn app(&self) -> Router {
        app_with_data_root(AccessPolicy::default(), self.0.clone())
    }

    fn chats(&self) -> PathBuf {
        self.0.join(".career-ops-web/chats")
    }

    fn chat(&self, id: &str) -> PathBuf {
        self.chats().join(format!("{id}.json"))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(app: Router, method: Method, uri: &str, body: Option<String>) -> (u16, Vec<u8>) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, Body::from))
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

async fn get(root: &Root, uri: &str) -> (u16, Vec<u8>) {
    request(root.app(), Method::GET, uri, None).await
}

async fn put(root: &Root, body: Value) -> (u16, Vec<u8>) {
    request(
        root.app(),
        Method::PUT,
        "/api/assistant/chats",
        Some(body.to_string()),
    )
    .await
}

async fn put_raw(root: &Root, body: String) -> (u16, Vec<u8>) {
    request(root.app(), Method::PUT, "/api/assistant/chats", Some(body)).await
}

async fn delete(root: &Root, uri: &str) -> (u16, Vec<u8>) {
    request(root.app(), Method::DELETE, uri, None).await
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn write_chat(root: &Root, id: &str, chat: Value) {
    fs::create_dir_all(root.chats()).unwrap();
    fs::write(root.chat(id), chat.to_string()).unwrap();
}

fn lock_path(chat: &Path) -> PathBuf {
    let mut path = chat.as_os_str().to_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

#[tokio::test]
async fn ac_158_get_lists_summaries_and_reads_cleaned_chats() {
    const FIRST: &str = "12345678-1234-1234-1234-1234567890ab";
    const SECOND: &str = "22345678-1234-1234-1234-1234567890ab";
    const BROKEN: &str = "32345678-1234-1234-1234-1234567890ab";
    let root = Root::new();

    assert_eq!(
        json_body(&get(&root, "/api/assistant/chats").await.1),
        json!({"chats":[],"errors":[]})
    );

    let first = json!({
        "version":1,"id":FIRST,"revision":1,"title":"First","updatedAt":"2026-01-01T00:00:00.000Z",
        "messages":[
            {"role":"user","content":"Hello"},
            {"role":"assistant","parts":[
                {"type":"text","text":"Welcome"},
                {"type":"confirm","state":"pending","summary":"Do not revive"},
                {"type":"confirm","state":"saving","summary":"Profile update"},
                {"type":"card","jobId":"job-1","ignored":true}
            ]}
        ]
    });
    write_chat(&root, FIRST, first.clone());
    write_chat(
        &root,
        SECOND,
        json!({"version":1,"id":SECOND,"revision":2,"title":"Second","updatedAt":"2026-02-01T00:00:00.000Z","messages":[{"role":"user","content":"Hi"}]}),
    );
    fs::write(root.chat(BROKEN), "{broken").unwrap();
    fs::write(root.chats().join("notes.json"), "not a conversation").unwrap();

    let (status, body) = get(&root, "/api/assistant/chats").await;
    assert_eq!(status, 200);
    let listing = json_body(&body);
    assert_eq!(listing["chats"].as_array().unwrap().len(), 2);
    assert_eq!(listing["chats"][0]["id"], SECOND);
    assert!(listing["chats"][0].get("messages").is_none());
    assert_eq!(listing["errors"].as_array().unwrap().len(), 1);
    assert_eq!(listing["errors"][0]["id"], BROKEN);
    assert!(
        listing["errors"][0]["error"]
            .as_str()
            .unwrap()
            .contains("damaged")
    );

    let (status, body) = get(&root, &format!("/api/assistant/chats?id={FIRST}")).await;
    assert_eq!(status, 200);
    let chat = json_body(&body);
    assert_eq!(chat["messages"][0]["parts"][0]["text"], "Hello");
    assert_eq!(chat["messages"][1]["parts"].as_array().unwrap().len(), 3);
    assert_eq!(chat["messages"][1]["parts"][1]["type"], "note");
    assert_eq!(
        chat["messages"][1]["parts"][2],
        json!({"type":"card","jobId":"job-1"})
    );
    assert_eq!(
        fs::read_to_string(root.chat(FIRST)).unwrap(),
        first.to_string()
    );

    for (uri, expected, message) in [
        (
            "/api/assistant/chats?id=bad",
            400,
            "Invalid conversation id",
        ),
        (
            "/api/assistant/chats?id=42345678-1234-1234-1234-1234567890ab",
            404,
            "Conversation not found",
        ),
        (
            "/api/assistant/chats?id=32345678-1234-1234-1234-1234567890ab",
            409,
            "damaged",
        ),
    ] {
        let (status, body) = get(&root, uri).await;
        assert_eq!(status, expected);
        assert!(
            json_body(&body)["error"]
                .as_str()
                .unwrap()
                .contains(message)
        );
    }
}

#[tokio::test]
async fn ac_159_put_cleans_and_saves_conversations() {
    const ID: &str = "42345678-1234-1234-1234-1234567890ab";
    let root = Root::new();
    let messages = json!([
        {"role":"user","content":"  Hello there  "},
        {"role":"assistant","parts":[
            {"type":"text","text":"Reply"},
            {"type":"confirm","state":"pending","summary":"Pending action"},
            {"type":"confirm","state":"done","summary":"Completed action"},
            {"type":"confirm","state":"saving","summary":"Unfinished action"},
            {"type":"confirm","state":"done","summary":"Saved status","statusChange":{"n":"11","status":"Rejected"}},
            {"type":"confirm","state":"failed","summary":"Failed status","statusChange":{"n":"12","status":"Closed"},"message":"Tracker busy.  "},
            {"type":"confirm","state":"saving","summary":"In-flight status","statusChange":{"n":"13","status":"Interview"}},
            {"type":"card","jobId":"job-2","extra":"discard"},
            {"type":"batch","batchId":"batch-1","jobIds":["job-2"]}
        ]}
    ]);
    let body = json!({"id":ID,"revision":0,"messages":messages});

    let (status, response) = put(&root, body.clone()).await;
    assert_eq!(status, 200);
    let saved = json_body(&response);
    assert_eq!(saved["version"], 1);
    assert_eq!(saved["id"], ID);
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["title"], "Hello there");
    assert_eq!(saved["messages"][1]["parts"].as_array().unwrap().len(), 8);
    assert_eq!(
        saved["messages"][1]["parts"][1]["text"],
        "Completed action (done)"
    );
    assert_eq!(
        saved["messages"][1]["parts"][2]["text"],
        "Unfinished action (unconfirmed: the write had not finished)"
    );
    assert_eq!(
        saved["messages"][1]["parts"][3]["text"],
        "Saved status (saved) [application #11 → Rejected]"
    );
    assert_eq!(
        saved["messages"][1]["parts"][4]["text"],
        "Failed status (failed: Tracker busy; check current tracker status before a new request) [application #12 → Closed]"
    );
    assert_eq!(
        saved["messages"][1]["parts"][5]["text"],
        "In-flight status (unconfirmed; check current tracker status before a new request) [application #13 → Interview]"
    );
    assert_eq!(
        saved["messages"][1]["parts"][6],
        json!({"type":"card","jobId":"job-2"})
    );
    assert_eq!(
        saved["messages"][1]["parts"][7],
        json!({"type":"batch","batchId":"batch-1","jobIds":["job-2"]})
    );

    let (status, repeated) = put(&root, body).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&repeated),
        saved,
        "revision-zero migration retry is idempotent"
    );
    assert_eq!(
        fs::read_to_string(root.chat(ID)).unwrap(),
        saved.to_string()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(root.chat(ID)).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(fs::read_dir(root.chats()).unwrap().count(), 1);
}

#[tokio::test]
async fn ac_159_round_trips_lone_surrogates_and_utf16_title_slices() {
    const TITLE_ID: &str = "a2345678-1234-1234-1234-1234567890ab";
    const MESSAGE_ID: &str = "b2345678-1234-1234-1234-1234567890ab";
    let root = Root::new();
    let body = json!({
        "id":TITLE_ID,
        "revision":0,
        "messages":[{"role":"user","content":format!("{}😀", "x".repeat(79))}]
    });
    let (status, response) = put(&root, body.clone()).await;
    assert_eq!(status, 200);
    let saved_response = String::from_utf8(response).unwrap();
    assert!(saved_response.contains(&format!("\"title\":\"{}\\ud83d\"", "x".repeat(79))));
    let stored = fs::read_to_string(root.chat(TITLE_ID)).unwrap();
    assert!(stored.contains(&format!("\"title\":\"{}\\ud83d\"", "x".repeat(79))));
    let (status, response) = get(&root, &format!("/api/assistant/chats?id={TITLE_ID}")).await;
    assert_eq!(status, 200);
    assert!(
        String::from_utf8(response)
            .unwrap()
            .contains(&format!("\"title\":\"{}\\ud83d\"", "x".repeat(79)))
    );
    let (status, repeated) = put(&root, body).await;
    assert_eq!(status, 200);
    assert_eq!(String::from_utf8(repeated).unwrap(), saved_response);

    let raw = format!(
        r#"{{"id":"{MESSAGE_ID}","revision":0,"messages":[{{"role":"user","content":"\ud800"}}]}}"#
    );
    let (status, response) = put_raw(&root, raw).await;
    assert_eq!(status, 200);
    assert!(String::from_utf8(response).unwrap().contains("\\ud800"));
    let (status, response) = get(&root, &format!("/api/assistant/chats?id={MESSAGE_ID}")).await;
    assert_eq!(status, 200);
    assert!(String::from_utf8(response).unwrap().contains("\\ud800"));
}

#[tokio::test]
async fn ac_159_put_validation_preserves_existing_data() {
    const ID: &str = "52345678-1234-1234-1234-1234567890ab";
    let root = Root::new();
    let (status, initial) = put(
        &root,
        json!({"id":ID,"revision":0,"messages":[{"role":"user","content":"Original"}]}),
    )
    .await;
    assert_eq!(status, 200);
    let saved_before = fs::read_to_string(root.chat(ID)).unwrap();

    let mut invalid = vec![
        (
            json!({"id":ID,"messages":[{"role":"user","content":"x"}]}),
            400,
            "Conversation revision required",
        ),
        (
            json!({"id":"../outside","revision":1,"messages":[{"role":"user","content":"x"}]}),
            400,
            "Invalid conversation id",
        ),
        (
            json!({"id":ID,"revision":1,"messages":[]}),
            400,
            "Empty conversations are not saved",
        ),
        (
            json!({"id":ID,"revision":1,"messages":[{"role":"system","content":"x"}]}),
            400,
            "Invalid message role",
        ),
        (
            json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"x"}],"title":"   "}),
            400,
            "Title must contain 1–100 characters",
        ),
        (
            json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"x"}],"title":"x".repeat(101)}),
            400,
            "Title must contain 1–100 characters",
        ),
        (
            json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"x"}],"writer":"../page","seq":1}),
            400,
            "Invalid writer",
        ),
        (
            json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"x"}],"writer":"page-a"}),
            400,
            "Save sequence required with writer",
        ),
        (
            json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"x"}],"writer":"page-a","seq":0}),
            400,
            "Invalid save sequence",
        ),
        (
            json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"x".repeat(1_000_000)}]}),
            413,
            "Conversation is too large to save",
        ),
        (
            json!({"id":ID,"revision":1,"messages":vec![json!({"role":"user","content":"x"}); 2001]}),
            400,
            "Invalid conversation messages",
        ),
    ];
    for (body, expected_status, expected_error) in invalid.drain(..) {
        let (status, response) = put(&root, body).await;
        assert_eq!(status, expected_status, "{expected_error}");
        assert_eq!(json_body(&response)["error"], expected_error);
        assert_eq!(fs::read_to_string(root.chat(ID)).unwrap(), saved_before);
    }

    let (status, response) = put_raw(&root, "not json".to_owned()).await;
    assert_eq!(status, 400);
    assert_eq!(json_body(&response), json!({"error":"Invalid JSON"}));
    let (status, response) = put_raw(&root, " ".repeat(1_001_001)).await;
    assert_eq!(status, 413);
    assert_eq!(
        json_body(&response),
        json!({"error":"Conversation is too large to save"})
    );
    assert_eq!(fs::read_to_string(root.chat(ID)).unwrap(), saved_before);
    assert_eq!(json_body(&initial)["revision"], 1);
}

#[tokio::test]
async fn ac_160_revisions_writer_sequences_and_delete_are_conflict_safe() {
    const ID: &str = "62345678-1234-1234-1234-1234567890ab";
    let root = Root::new();
    let first_messages = json!([{"role":"user","content":"First"}]);
    let next_messages = json!([
        {"role":"user","content":"First"},
        {"role":"assistant","content":"Reply"}
    ]);

    let (status, _) = put(
        &root,
        json!({"id":ID,"revision":0,"writer":"page-a","seq":1,"messages":first_messages}),
    )
    .await;
    assert_eq!(status, 200);
    let (status, response) = put(
        &root,
        json!({"id":ID,"revision":0,"writer":"page-a","seq":2,"messages":next_messages}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response)["revision"], 2);

    for body in [
        json!({"id":ID,"revision":0,"writer":"page-a","seq":1,"messages":[{"role":"user","content":"First"}]}),
        json!({"id":ID,"revision":1,"writer":"page-b","seq":1,"messages":[{"role":"user","content":"Other tab"}]}),
        json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"Stale tab"}]}),
    ] {
        let (status, response) = put(&root, body).await;
        assert_eq!(status, 409);
        assert!(
            json_body(&response)["error"]
                .as_str()
                .unwrap()
                .contains("another tab")
        );
    }

    let (status, response) =
        delete(&root, &format!("/api/assistant/chats?id={ID}&revision=1")).await;
    assert_eq!(status, 409);
    assert!(
        json_body(&response)["error"]
            .as_str()
            .unwrap()
            .contains("another tab")
    );
    let (status, response) =
        delete(&root, &format!("/api/assistant/chats?id={ID}&revision=2")).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response), json!({"ok":true}));
    assert!(!root.chat(ID).exists());

    let (status, response) = delete(
        &root,
        "/api/assistant/chats?id=72345678-1234-1234-1234-1234567890ab",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response), json!({"ok":true}));
}

#[tokio::test]
async fn ac_161_mutations_report_live_locks_and_reclaim_dead_owners() {
    const ID: &str = "82345678-1234-1234-1234-1234567890ab";
    let root = Root::new();
    let (status, _) = put(
        &root,
        json!({"id":ID,"revision":0,"messages":[{"role":"user","content":"First"}]}),
    )
    .await;
    assert_eq!(status, 200);
    let chat = root.chat(ID);
    let lock = lock_path(&chat);
    fs::create_dir(&lock).unwrap();
    fs::write(
        lock.join("owner.json"),
        json!({"pid":std::process::id(),"token":"live-owner","started_at":"2026-12-10T00:00:00.000Z"}).to_string(),
    )
    .unwrap();

    let (status, response) = put(
        &root,
        json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"Next"}]}),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(
        json_body(&response),
        json!({"error":"Conversation is busy; retry saving"})
    );
    let (status, response) =
        delete(&root, &format!("/api/assistant/chats?id={ID}&revision=1")).await;
    assert_eq!(status, 409);
    assert_eq!(
        json_body(&response),
        json!({"error":"Conversation is busy; retry saving"})
    );
    assert_eq!(
        json_body(&get(&root, &format!("/api/assistant/chats?id={ID}")).await.1)["revision"],
        1
    );

    fs::write(
        lock.join("owner.json"),
        json!({"pid":u32::MAX,"token":"dead-owner","started_at":"2026-12-10T00:00:00.000Z"})
            .to_string(),
    )
    .unwrap();
    let (status, response) = put(
        &root,
        json!({"id":ID,"revision":1,"messages":[{"role":"user","content":"Recovered"}]}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response)["revision"], 2);
    assert!(!lock.exists());

    #[cfg(unix)]
    {
        fs::write(&lock, "").unwrap();
        let (status, response) = put(
            &root,
            json!({
                "id":ID,
                "revision":2,
                "messages":[{"role":"user","content":"Legacy lock file"}]
            }),
        )
        .await;
        assert_eq!(status, 409);
        assert!(
            json_body(&response)["error"]
                .as_str()
                .unwrap()
                .contains("busy")
        );
        assert!(
            Command::new("touch")
                .args(["-t", "200001010000"])
                .arg(&lock)
                .status()
                .unwrap()
                .success()
        );
        let (status, response) = put(
            &root,
            json!({
                "id":ID,
                "revision":2,
                "messages":[{"role":"user","content":"Recovered old lock"}]
            }),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(json_body(&response)["revision"], 3);
        assert!(!lock.exists());
    }
    assert_eq!(fs::read_dir(root.chats()).unwrap().count(), 1);
}

#[tokio::test]
async fn ac_162_filesystem_failures_are_not_mistaken_for_empty_history() {
    const ID: &str = "92345678-1234-1234-1234-1234567890ab";
    let root = Root::new();
    fs::create_dir_all(root.chats().parent().unwrap()).unwrap();
    fs::write(root.chats(), "not a directory").unwrap();

    let (status, response) = get(&root, "/api/assistant/chats").await;
    assert_eq!(status, 500);
    assert_eq!(
        json_body(&response),
        json!({"error":"Could not access conversation history"})
    );
    let (status, response) = put(
        &root,
        json!({"id":ID,"revision":0,"messages":[{"role":"user","content":"x"}]}),
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(
        json_body(&response),
        json!({"error":"Could not access conversation history"})
    );
    assert_eq!(fs::read_to_string(root.chats()).unwrap(), "not a directory");
}
