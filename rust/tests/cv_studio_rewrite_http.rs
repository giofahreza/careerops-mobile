#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    ffi::OsString,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::Body,
    http::{Method, Request},
};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
static CLI_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let parent = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path = parent.join(format!(
            "career-ops-cv-studio-rewrite-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        for directory in ["reports", "output", "data", "bin"] {
            fs::create_dir_all(path.join(directory)).unwrap();
        }
        fs::write(
            path.join("reports/042-northwind-traders-analyst-2026-03-01.md"),
            "# Evaluation: Northwind Traders -- Analyst\n\n## Keywords extracted\n- Rust\n\n## Result\nReport body.\n",
        )
        .unwrap();
        fs::write(
            path.join("output/cv-northwind-traders.html"),
            concat!(
                "<div class=\"section\"><div class=\"section-title\">Experience</div>",
                "<div class=\"job\"><span class=\"job-company\">Northwind Traders</span>",
                "<ul><li>Built the ledger with Rust</li></ul></div></div>"
            ),
        )
        .unwrap();
        fs::write(
            path.join("data/pdf-index.tsv"),
            concat!(
                "# report\tpdf\thtml\tformat\tdate\tkind\n",
                "42\toutput/cv-northwind-traders.pdf\toutput/cv-northwind-traders.html\tletter\t2026-03-01\tcv\n"
            ),
        )
        .unwrap();
        fs::write(
            path.join("cv.md"),
            "## Work Experience\n\n### Northwind Traders -- Remote\n\n- Built the ledger with Rust\n",
        )
        .unwrap();
        Self(path)
    }

    fn install_claude(&self, reply: &str) {
        self.install_cli("claude", reply);
    }

    fn install_cli(&self, id: &str, reply: &str) {
        let args_file = self.0.join("args.txt");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' '{}'\n",
            args_file.display(),
            reply.replace('\'', "'\\''")
        );
        let executable = self.0.join("bin").join(id);
        fs::write(&executable, script).unwrap();
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&executable, permissions).unwrap();
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct PathRestore(Option<OsString>);

impl PathRestore {
    fn prepend(directory: PathBuf) -> Self {
        let previous = std::env::var_os("PATH");
        let mut paths = vec![directory];
        if let Some(path) = previous.as_deref() {
            paths.extend(std::env::split_paths(path));
        }
        unsafe { std::env::set_var("PATH", std::env::join_paths(paths).unwrap()) };
        Self(previous)
    }
}

impl Drop for PathRestore {
    fn drop(&mut self) {
        unsafe {
            if let Some(path) = self.0.take() {
                std::env::set_var("PATH", path);
            } else {
                std::env::remove_var("PATH");
            }
        }
    }
}

async fn rewrite(root: &TempRoot, body: Value) -> (u16, Value) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/cv-studio/42/rewrite")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[cfg(unix)]
#[tokio::test]
async fn ac_344_cv_studio_rewrite_runs_fenced_claude_and_rejects_new_metrics() {
    let _environment = CLI_ENV_LOCK.lock().await;
    let root = TempRoot::new();
    let _path = PathRestore::prepend(root.0.join("bin"));
    root.install_claude(
        "prompt echo\n{\"bullet\":\"<the rewritten bullet>\"}\n{\"bullet\":\"Build the ledger with Rust\"}",
    );

    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Make it shorter",
            "cliId": "claude"
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        value,
        json!({
            "text": "Build the ledger with Rust",
            "keywords": ["Rust"],
            "warning": null
        })
    );
    let args = fs::read_to_string(root.0.join("args.txt")).unwrap();
    assert!(args.contains("--strict-mcp-config"));
    assert!(args.contains("--allowedTools\nRead"));
    assert!(args.contains(
        "--disallowedTools\nWrite,Edit,MultiEdit,NotebookEdit,Bash,WebFetch,WebSearch,Task"
    ));

    root.install_claude(r#"{"bullet":"Cut cost by 37% with Rust"}"#);
    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Add a metric",
            "cliId": "claude"
        }),
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(value["claims"], json!(["37%"]));

    fs::write(
        root.0.join("cv.md"),
        "## Work Experience\n\n### Northwind Traders -- Remote\n\n- Built the ledger with Rust\n- Followed the team best practices and cut cloud spend by 37%\n",
    )
    .unwrap();
    root.install_claude(
        r#"{"bullet":"Followed the team best practices and cut cloud spend by 37%"}"#,
    );
    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Use this wording",
            "cliId": "claude"
        }),
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(value["claims"], json!(["37%"]));
}

#[cfg(unix)]
#[tokio::test]
async fn ac_344_cv_studio_rewrite_validates_request_and_reports_dash_warning() {
    let _environment = CLI_ENV_LOCK.lock().await;
    let root = TempRoot::new();
    let _path = PathRestore::prepend(root.0.join("bin"));
    root.install_claude(r#"{"bullet":"Built the ledger — with Rust"}"#);

    let (status, value) =
        rewrite(&root, json!({ "instruction": "short", "cliId": "claude" })).await;
    assert_eq!(status, 400);
    assert_eq!(
        value,
        json!({ "error": "bulletId, instruction and cliId required" })
    );

    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Shorten",
            "cliId": "claude"
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        value["warning"],
        "Voice check warning: an em dash. The build continues. PDF generation normalizes long dashes for ATS. LaTeX and CV Studio leave the dash in the text."
    );

    root.install_cli("grok", r#"{"bullet":"Built the ledger with Rust"}"#);
    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Shorten",
            "cliId": "grok"
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        value["warning"],
        "Grok Build CLI cannot be permission-restricted — this agent runs with its default access"
    );

    root.install_cli("gemini", r#"{"bullet":"Built the ledger with Rust"}"#);
    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Shorten",
            "cliId": "gemini"
        }),
    )
    .await;
    assert_eq!(status, 502);
    assert_eq!(
        value["error"],
        "This AI CLI cannot be limited to read-only access, so the rewrite did not run. Choose Claude, Codex or Grok in Config, or edit the wording by hand."
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_345_cv_studio_rewrite_rejects_an_unsupported_action_verb() {
    let _environment = CLI_ENV_LOCK.lock().await;
    let root = TempRoot::new();
    let _path = PathRestore::prepend(root.0.join("bin"));
    root.install_claude(r#"{"bullet":"Led the ledger with Rust"}"#);

    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Make the wording stronger",
            "cliId": "claude"
        }),
    )
    .await;

    assert_eq!(status, 422);
    assert_eq!(value["claims"], json!(["led the ledger with rust"]));

    root.install_claude(r#"{"bullet":"Led a data warehouse migration for Northwind"}"#);
    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Rewrite it",
            "cliId": "claude"
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        value["text"],
        "Led a data warehouse migration for Northwind"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_346_cv_studio_rewrite_rejects_an_unsupported_tool_name() {
    let _environment = CLI_ENV_LOCK.lock().await;
    let root = TempRoot::new();
    let _path = PathRestore::prepend(root.0.join("bin"));
    root.install_claude(r#"{"bullet":"Built with Terraform"}"#);

    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Name the tool",
            "cliId": "claude"
        }),
    )
    .await;

    assert_eq!(status, 422);
    assert_eq!(value["claims"], json!(["terraform"]));

    root.install_claude(r#"{"bullet":"Built with Rust"}"#);
    let (status, value) = rewrite(
        &root,
        json!({
            "bulletId": "s0i0b0",
            "instruction": "Keep the supported tool",
            "cliId": "claude"
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(value["text"], "Built with Rust");
}
