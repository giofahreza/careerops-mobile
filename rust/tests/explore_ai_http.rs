#![cfg(unix)]

use std::{
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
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
            std::env::temp_dir().join(format!("career-ops-explore-ai-{}-{id}", std::process::id()));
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

    fn install_claude(&self, script: &str) -> PathBuf {
        let bin = self.parent.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let executable = bin.join("claude");
        fs::write(&executable, script).unwrap();
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();
        bin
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
}

impl EnvRestore {
    fn select(bin: &Path) -> Self {
        let previous = Self {
            path: std::env::var_os("PATH"),
            cli: std::env::var_os("CAREER_OPS_CLI"),
        };
        unsafe {
            std::env::set_var("PATH", bin);
            std::env::set_var("CAREER_OPS_CLI", "claude");
        }
        previous
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        unsafe {
            if let Some(value) = self.path.take() {
                std::env::set_var("PATH", value);
            } else {
                std::env::remove_var("PATH");
            }
            if let Some(value) = self.cli.take() {
                std::env::set_var("CAREER_OPS_CLI", value);
            } else {
                std::env::remove_var("CAREER_OPS_CLI");
            }
        }
    }
}

fn claude_event(text: &str) -> String {
    json!({
        "type": "stream_event",
        "event": {"type": "content_block_delta", "delta": {"text": text}}
    })
    .to_string()
}

fn offer(url: &str, title: &str) -> String {
    format!(
        "<<offer:{}>>",
        json!({"url":url,"company":"Acme","title":title,"verification":"unconfirmed"})
    )
}

fn codex_help_lines(exec_help: &str) -> String {
    let global = [
        "--ask-for-approval <POLICY>  Approval policy",
        "--search  Enable web search",
        "--config <KEY=VALUE>  Override configuration",
    ];
    let mut script = String::new();
    script.push_str("if [ \"$1\" = \"--help\" ]; then\n");
    for line in global {
        script.push_str(&format!("printf '%s\\n' '{line}'\n"));
    }
    script.push_str("exit 0\nfi\nif [ \"$1\" = \"exec\" ] && [ \"$2\" = \"--help\" ]; then\n");
    for line in exec_help.lines() {
        script.push_str(&format!("printf '%s\\n' '{line}'\n"));
    }
    script.push_str("exit 0\nfi\n");
    script
}

const CODEX_EXEC_HELP: &str = "--config <KEY=VALUE>  Override configuration\n--sandbox <SANDBOX_MODE>  Select sandbox\n[possible values: read-only, workspace-write]\n--strict-config  Reject unknown config\n--ignore-user-config  Ignore user config\n--ephemeral  Do not persist a session\n--skip-git-repo-check  Skip repository check\n--output-last-message <FILE>  Write final response";

async fn request(
    app: Router,
    body: impl Into<Body>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/explore/ai")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(body.into())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, bytes.to_vec())
}

fn response_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

#[tokio::test]
async fn ac_320_rejects_invalid_requests_and_missing_mode() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    let (status, _, body) = request(root.app(), "not json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(response_json(&body), json!({"error":"bad json"}));

    let (status, _, body) = request(root.app(), json!({"query":"engineer"}).to_string()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(&body),
        json!({"error":"query and cliId required"})
    );

    let bin = root.install_claude("#!/bin/sh\nexit 0\n");
    let _env = EnvRestore::select(&bin);
    let (status, _, body) = request(
        root.app(),
        json!({"query":"senior engineer","cliId":"claude"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(&body),
        json!({
            "code":"MODE_MISSING",
            "error":"AI search needs a newer career-ops — update to enable it."
        })
    );
}

#[tokio::test]
async fn ac_320_streams_proposals_and_filters_known_urls() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::create_dir_all(root.data.join("modes")).unwrap();
    fs::create_dir_all(root.data.join("data")).unwrap();
    fs::write(
        root.code.join("modes/discover.md"),
        "CANONICAL DISCOVER MODE",
    )
    .unwrap();
    fs::write(root.data.join("modes/discover.md"), "DATA ROOT DECOY").unwrap();
    fs::write(root.data.join("modes/_profile.md"), "Prefers remote roles").unwrap();

    let known_url = "https://boards.greenhouse.io/acme/jobs/apply?gh_jid=4471829005";
    fs::write(
        root.data.join("data/scan-history.tsv"),
        format!("url\tdate\n{known_url}&utm_source=mail\t2026-12-01\n"),
    )
    .unwrap();
    let pipeline = "- [ ] https://pipeline.example/role | PipelineCo | Sales Lead\n";
    fs::write(root.data.join("data/pipeline.md"), pipeline).unwrap();

    let old_offer = offer(known_url, "Already tracked");
    let new_offer = offer(
        "https://boards.greenhouse.io/acme/jobs/apply?gh_jid=9999999999",
        "New role",
    );
    let first = format!("Searching for openings…\n{}", &old_offer[..9]);
    let second = format!("{}\n{}", &old_offer[9..], new_offer);
    let prompt_log = root.parent.join("prompt.txt");
    let script = format!(
        "#!/bin/sh\nprintf '%s' \"$2\" > '{}'\n/bin/cat <<'EOF'\n{}\n{}\nEOF\n",
        prompt_log.display(),
        claude_event(&first),
        claude_event(&second)
    );
    let bin = root.install_claude(&script);
    let _env = EnvRestore::select(&bin);

    let (status, headers, body) = request(
        root.app(),
        json!({"query":"remote senior engineering roles","cliId":"claude"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(headers["cache-control"], "no-cache, no-transform");
    assert_eq!(headers["x-accel-buffering"], "no");
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains("Searching for openings…"),
        "stream body: {body:?}"
    );
    assert!(body.contains(&new_offer));
    assert!(!body.contains("Already tracked"));

    let prompt = fs::read_to_string(prompt_log).unwrap();
    assert!(prompt.contains("CANONICAL DISCOVER MODE"));
    assert!(!prompt.contains("DATA ROOT DECOY"));
    assert!(prompt.contains("remote senior engineering roles"));
    assert!(prompt.contains("Prefers remote roles"));
    assert!(prompt.contains("PipelineCo"));
    assert!(prompt.contains("2 posting URLs are already known"));
    assert_eq!(
        fs::read_to_string(root.data.join("data/pipeline.md")).unwrap(),
        pipeline
    );

    let (fallback_status, _, fallback_body) = request(
        root.app(),
        json!({"query":"remote engineering roles","cliId":"stale-cli"}).to_string(),
    )
    .await;
    assert_eq!(fallback_status, StatusCode::OK);
    assert!(String::from_utf8(fallback_body).unwrap().starts_with(
        "⚠️ Saved CLI 'stale-cli' is not installed — using Claude Code instead. Pick one in Config to make this permanent.\n\n"
    ));
}

#[tokio::test]
async fn ac_320_codex_is_read_only_isolated_and_streams_only_its_final_file() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::write(
        root.code.join("modes/discover.md"),
        "CANONICAL DISCOVER MODE",
    )
    .unwrap();
    let workspace_log = root.parent.join("codex-workspace.txt");
    let args_log = root.parent.join("codex-args.txt");
    let final_response = "AI proposal from final-response file";
    let script = format!(
        "#!/bin/sh\n{}printf '%s' \"$PWD\" > '{}'\nprintf '%s\\n' \"$@\" > '{}'\nresult=''\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--output-last-message\" ]; then shift; result=\"$1\"; fi\n  shift\ndone\nprintf '%s' 'CONSOLE TRANSCRIPT MUST NOT LEAK'\nprintf '%s' '{}' > \"$result\"\n",
        codex_help_lines(CODEX_EXEC_HELP),
        workspace_log.display(),
        args_log.display(),
        final_response
    );
    let bin = root.install_claude(&script);
    fs::rename(bin.join("claude"), bin.join("codex")).unwrap();
    let _env = EnvRestore::select(&bin);
    unsafe { std::env::set_var("CAREER_OPS_CLI", "codex") };

    let (status, _, body) = request(
        root.app(),
        json!({"query":"senior platform roles","cliId":"codex"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains(final_response));
    assert!(!body.contains("CONSOLE TRANSCRIPT MUST NOT LEAK"));

    let workspace = fs::read_to_string(workspace_log).unwrap();
    assert!(workspace.contains("career-ops-codex-"));
    assert!(!workspace.contains(root.data.to_string_lossy().as_ref()));
    assert!(!Path::new(&workspace).exists());
    let args = fs::read_to_string(args_log).unwrap();
    assert!(args.contains("sandbox_mode=read-only"));
    assert!(args.contains("--strict-config"));
    assert!(args.contains("--ignore-user-config"));
    assert!(args.contains("--ephemeral"));
    assert!(args.contains("--skip-git-repo-check"));
    assert!(!args.contains("sandbox_mode=workspace-write"));
}

#[tokio::test]
async fn ac_320_codex_rejects_builds_missing_route_isolation_flags() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::write(
        root.code.join("modes/discover.md"),
        "CANONICAL DISCOVER MODE",
    )
    .unwrap();
    let unsupported_help =
        CODEX_EXEC_HELP.replace("--ignore-user-config  Ignore user config\n", "");
    let script = format!("#!/bin/sh\n{}exit 0\n", codex_help_lines(&unsupported_help));
    let bin = root.install_claude(&script);
    fs::rename(bin.join("claude"), bin.join("codex")).unwrap();
    let _env = EnvRestore::select(&bin);
    unsafe { std::env::set_var("CAREER_OPS_CLI", "codex") };

    let (status, _, body) = request(
        root.app(),
        json!({"query":"senior platform roles","cliId":"codex"}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(&body),
        json!({
            "code":"CODEX_UNSUPPORTED",
            "error":"Codex CLI does not support the required read-only execution flags. Update Codex and try again."
        })
    );
}

#[tokio::test]
async fn ac_320_cancellation_kills_the_cli_and_removes_spilled_prompt() {
    let _guard = ENV_LOCK.lock().await;
    let root = Root::new();
    fs::create_dir_all(root.code.join("modes")).unwrap();
    fs::write(
        root.code.join("modes/discover.md"),
        "CANONICAL DISCOVER MODE",
    )
    .unwrap();
    let marker = root.parent.join("after-cancel.txt");
    let prompt_log = root.parent.join("prompt-reference.txt");
    let event = claude_event("Searching for roles");
    let script = format!(
        "#!/bin/sh\nprintf '%s' \"$2\" > '{}'\nprintf '%s\\n' '{}'\n/bin/sleep 1\necho stopped > '{}'\n",
        prompt_log.display(),
        event,
        marker.display()
    );
    let bin = root.install_claude(&script);
    let _env = EnvRestore::select(&bin);
    let body = json!({
        "query":"x".repeat(130_000),
        "cliId":"claude"
    })
    .to_string();
    let response = root
        .app()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/explore/ai")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut response_body = response.into_body();
    let first = response_body
        .frame()
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("Searching for roles"));
    drop(response_body);

    tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
    assert!(
        !marker.exists(),
        "dropping the HTTP body should stop the CLI"
    );
    assert!(
        fs::read_to_string(prompt_log)
            .unwrap()
            .contains("instructions.md")
    );
    let spill_dir = root.data.join(".career-ops-web");
    assert!(
        fs::read_dir(spill_dir).unwrap().next().is_none(),
        "cancellation should remove the temporary spilled prompt"
    );
}
