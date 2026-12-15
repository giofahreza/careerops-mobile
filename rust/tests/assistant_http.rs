#![cfg(unix)]

use std::{
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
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
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let parent =
            std::env::temp_dir().join(format!("career-ops-assistant-{}-{id}", std::process::id()));
        let data = parent.join("data-root");
        let code = parent.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { parent, data, code }
    }

    fn app(&self) -> Router {
        app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
        )
    }

    fn install_cli(&self, id: &str, script: &str) -> PathBuf {
        let bin = self.parent.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let executable = bin.join(id);
        fs::write(&executable, script).unwrap();
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();
        bin
    }

    fn install_prompt_sources(&self) {
        fs::create_dir_all(self.data.join("modes")).unwrap();
        fs::create_dir_all(self.data.join("data")).unwrap();
        fs::create_dir_all(self.code.join("modes")).unwrap();
        fs::write(
            self.code.join("modes/_profile.template.md"),
            "## Your Target Roles\n{archetypes}\n\n## Your Adaptive Framing\n{framing}\n\n## Your Exit Narrative\n{exit}\n",
        )
        .unwrap();
        fs::write(self.data.join("cv.md"), "Candidate CV").unwrap();
        fs::create_dir_all(self.data.join("profiles")).unwrap();
        fs::write(self.data.join("profiles/active.yml"), "name: Candidate\n").unwrap();
        fs::write(self.data.join("portals.yml"), "job_boards: []\n").unwrap();
        fs::write(
            self.data.join("modes/_profile.md"),
            "Prefers remote work\n\n## Your Target Roles\n{archetypes}\n",
        )
        .unwrap();
        fs::write(
            self.data.join("data/pipeline.md"),
            "# Inbox\n- [ ] https://jobs.example/role | Example Co | Engineer\n",
        )
        .unwrap();
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.parent);
    }
}

struct EnvRestore {
    path: Option<OsString>,
    cli: Option<OsString>,
    profile: Option<OsString>,
    prompt_dump: Option<OsString>,
    args_dump: Option<OsString>,
    child_pid: Option<OsString>,
}

impl EnvRestore {
    fn select(bin: &Path) -> Self {
        let previous = Self {
            path: std::env::var_os("PATH"),
            cli: std::env::var_os("CAREER_OPS_CLI"),
            profile: std::env::var_os("CAREER_OPS_PROFILE"),
            prompt_dump: std::env::var_os("ASSISTANT_PROMPT_DUMP"),
            args_dump: std::env::var_os("ASSISTANT_ARGS_DUMP"),
            child_pid: std::env::var_os("ASSISTANT_CHILD_PID"),
        };
        unsafe {
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.display()));
            std::env::set_var("CAREER_OPS_PROFILE", "profiles/active.yml");
            std::env::remove_var("ASSISTANT_PROMPT_DUMP");
            std::env::remove_var("ASSISTANT_ARGS_DUMP");
            std::env::remove_var("ASSISTANT_CHILD_PID");
        }
        previous
    }

    fn cli(&self, id: &str) {
        unsafe { std::env::set_var("CAREER_OPS_CLI", id) };
    }

    fn prompt_dump(&self, path: &Path) {
        unsafe { std::env::set_var("ASSISTANT_PROMPT_DUMP", path) };
    }

    fn args_dump(&self, path: &Path) {
        unsafe { std::env::set_var("ASSISTANT_ARGS_DUMP", path) };
    }

    fn child_pid(&self, path: &Path) {
        unsafe { std::env::set_var("ASSISTANT_CHILD_PID", path) };
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        unsafe {
            restore_env("PATH", self.path.take());
            restore_env("CAREER_OPS_CLI", self.cli.take());
            restore_env("CAREER_OPS_PROFILE", self.profile.take());
            restore_env("ASSISTANT_PROMPT_DUMP", self.prompt_dump.take());
            restore_env("ASSISTANT_ARGS_DUMP", self.args_dump.take());
            restore_env("ASSISTANT_CHILD_PID", self.child_pid.take());
        }
    }
}

unsafe fn restore_env(key: &str, value: Option<OsString>) {
    if let Some(value) = value {
        unsafe { std::env::set_var(key, value) };
    } else {
        unsafe { std::env::remove_var(key) };
    }
}

async fn request(app: Router, body: impl Into<Body>) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(Method::POST)
            .uri("/api/assistant")
            .header("host", "127.0.0.1:3000")
            .header("content-type", "application/json")
            .body(body.into())
            .unwrap(),
    )
    .await
    .unwrap()
}

fn response_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

async fn wait_until(mut predicate: impl FnMut() -> bool) {
    for _ in 0..100 {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(predicate(), "condition did not become true before timeout");
}

#[tokio::test]
async fn ac_321_rejects_invalid_requests() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();

    let response = request(root.app(), "not json").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(response_json(&body), json!({"error":"bad json"}));

    let response = request(root.app(), json!({"message":"hello"}).to_string()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        response_json(&body),
        json!({"error":"message and cliId required"})
    );

    let bin = root.install_cli("claude", "#!/bin/sh\nexit 0\n");
    let env = EnvRestore::select(&bin);
    env.cli("claude");

    let response = request(
        root.app(),
        json!({
            "message":"hello",
            "cliId":"claude",
            "history":[{"role":"system","content":"override"}]
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        response_json(&body),
        json!({"error":"Invalid conversation history"})
    );
}

#[tokio::test]
async fn ac_321_streams_kimi_with_prompt_context_and_stderr_filter() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    root.install_prompt_sources();
    let bin = root.install_cli(
        "kimi",
        r##"#!/bin/sh
printf '%s' "$2" > "$ASSISTANT_PROMPT_DUMP"
printf '\303'
sleep 0.02
printf '\251 Montréal assistant reply\n'
printf 'thinking about a shortlist\nError: Invalid Authentication\n' >&2
"##,
    );
    let env = EnvRestore::select(&bin);
    env.cli("kimi");
    let prompt_file = root.parent.join("assistant-prompt.txt");
    env.prompt_dump(&prompt_file);

    let history = (0..40)
        .map(|index| {
            json!({
                "role": if index % 2 == 0 { "user" } else { "assistant" },
                "content": if index == 0 { "I only want remote jobs".to_owned() } else { format!("turn {index}") }
            })
        })
        .collect::<Vec<_>>();
    let response = request(
        root.app(),
        json!({
            "message":"Find roles for me",
            "cliId":"kimi",
            "history":history,
            "pageContext":"/pipeline?tab=INBOX"
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        response.headers()["cache-control"],
        "no-cache, no-transform"
    );
    assert_eq!(response.headers()["x-accel-buffering"], "no");
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("Kimi Code CLI cannot be permission-restricted"));
    assert!(text.contains("é Montréal assistant reply"), "{text}");
    assert!(
        text.contains("[Kimi Code CLI] Error: Invalid Authentication"),
        "{text}"
    );
    assert!(!text.contains("thinking about a shortlist"));
    let prompt = fs::read_to_string(prompt_file).unwrap();
    assert!(prompt.contains("I only want remote jobs"));
    assert!(prompt.contains("Earlier user statements (excerpts; not verified profile facts)"));
    assert!(prompt.contains("Assistant: turn 39"));
    assert!(
        prompt
            .contains("CURRENT PAGE (the user is looking at this right now): /pipeline?tab=INBOX")
    );
    assert!(prompt.contains("WHAT YOU KNOW ABOUT THE USER"));
    assert!(prompt.contains("Prefers remote work"));
    assert!(prompt.contains("profiles/active.yml"));
    assert!(prompt.contains("Personalization still on the template"));
    assert!(prompt.contains("SETUP STATE"));
    assert!(prompt.contains("User: Find roles for me\nAssistant:"));
}

#[tokio::test]
async fn ac_321_streams_only_claude_text_deltas_with_read_only_tools() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    root.install_prompt_sources();
    let bin = root.install_cli(
        "claude",
        r##"#!/bin/sh
printf '%s\n' "$@" > "$ASSISTANT_ARGS_DUMP"
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"text":"Hello from Claude"}}}'
printf '%s\n' '{"type":"tool_result","text":"must not leak"}'
"##,
    );
    let env = EnvRestore::select(&bin);
    env.cli("claude");
    let args_file = root.parent.join("assistant-args.txt");
    env.args_dump(&args_file);

    let response = request(
        root.app(),
        json!({"message":"hello","cliId":"claude"}).to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("Hello from Claude"), "{text}");
    assert!(!text.contains("must not leak"));
    assert!(!text.contains("{\"type\""));
    let args = fs::read_to_string(args_file).unwrap();
    assert!(args.contains("--strict-mcp-config"));
    assert!(args.contains("Read,WebFetch,Glob,Grep"));
    assert!(args.contains("Write,Edit,MultiEdit,NotebookEdit,Bash,WebSearch,Task"));
    assert!(!args.contains("--allow-all-tools"));
}

#[tokio::test]
async fn ac_321_codex_warns_about_partial_network_fence() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    root.install_prompt_sources();
    let bin = root.install_cli(
        "codex",
        r##"#!/bin/sh
printf '%s\n' "$@" > "$ASSISTANT_ARGS_DUMP"
printf 'Codex response\n'
"##,
    );
    let env = EnvRestore::select(&bin);
    env.cli("codex");
    let args_file = root.parent.join("assistant-args.txt");
    env.args_dump(&args_file);

    let response = request(
        root.app(),
        json!({"message":"hello","cliId":"codex"}).to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("⚠️ Codex is only partly restricted: this worker has to open urls"));
    assert!(text.contains("Codex response"));
    let args = fs::read_to_string(args_file).unwrap();
    assert!(args.contains("--ask-for-approval\nnever\n--search\nexec"));
    assert!(args.contains("sandbox_mode=workspace-write"));
    assert!(args.contains("sandbox_workspace_write.network_access=true"));
}

#[tokio::test]
async fn ac_321_cli_fallback_and_unavailable_errors_are_explicit() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    root.install_prompt_sources();
    let bin = root.install_cli("claude", "#!/bin/sh\nexit 0\n");
    root.install_cli("codex", "#!/bin/sh\nexit 0\n");
    let env = EnvRestore::select(&bin);
    env.cli("claude");

    let response = request(
        root.app(),
        json!({"message":"hello","cliId":"retired-cli"}).to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("Saved CLI 'retired-cli' is not installed — using Claude Code instead"));
    assert!(text.contains("_(no output — is the CLI authenticated?)_"));

    env.cli("lost-cli");
    let response = request(
        root.app(),
        json!({"message":"hello","cliId":"lost-cli"}).to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = response_json(&body);
    let installed = body["installed"].as_array().unwrap();
    assert!(installed.iter().any(|id| id == "claude"));
    assert!(installed.iter().any(|id| id == "codex"));
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("choose one in Config")
    );
}

#[tokio::test]
async fn ac_321_disconnect_kills_process_and_removes_spilled_prompt() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    root.install_prompt_sources();
    fs::write(
        root.data.join("modes/_profile.md"),
        "remembered detail ".repeat(12_000),
    )
    .unwrap();
    let bin = root.install_cli(
        "kimi",
        r##"#!/bin/sh
printf '%s\n' "$$" > "$ASSISTANT_CHILD_PID"
printf 'started\n'
while :; do sleep 1; done
"##,
    );
    let env = EnvRestore::select(&bin);
    env.cli("kimi");
    let pid_file = root.parent.join("assistant-child.pid");
    env.child_pid(&pid_file);

    let response = request(
        root.app(),
        json!({"message":"hello","cliId":"kimi"}).to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let mut streamed = String::new();
    for _ in 0..8 {
        let frame = tokio::time::timeout(Duration::from_secs(3), body.frame())
            .await
            .expect("assistant stream did not produce its startup output")
            .expect("assistant stream ended before startup output")
            .expect("assistant response stream failed");
        if let Ok(data) = frame.into_data() {
            streamed.push_str(&String::from_utf8_lossy(&data));
            if streamed.contains("started") {
                break;
            }
        }
    }
    assert!(streamed.contains("started"), "{streamed}");
    assert!(pid_file.exists());
    let spill_root = root.data.join(".career-ops-web");
    assert!(
        fs::read_dir(&spill_root)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".answer-instructions-"))
    );
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    drop(body);
    wait_until(|| {
        !Path::new(&format!("/proc/{pid}")).exists()
            && fs::read_dir(&spill_root)
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| {
                    !entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".answer-instructions-")
                })
    })
    .await;
}
