use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request},
};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Roots {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("career-ops-capture-{}-{id}", std::process::id()));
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
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
        )
    }

    fn pipeline(&self) -> PathBuf {
        self.data.join("data/pipeline.md")
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn request(root: &Roots, body: &str) -> (u16, Value) {
    let response = root
        .app()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/pipeline/capture")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn post(root: &Roots, body: Value) -> (u16, Value) {
    request(root, &body.to_string()).await
}

async fn get_capture(root: &Roots, url: &str) -> (u16, Value) {
    let response = root
        .app()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/pipeline/capture?url={url}"))
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn jd(suffix: &str) -> String {
    format!(
        "Backend Engineer {suffix}\n\n{}",
        "Build reliable services and queues for customers. ".repeat(8)
    )
}

#[tokio::test]
async fn ac_116_url_capture_validates_persists_and_deduplicates() {
    let root = Roots::new();
    let url = "https://boards.greenhouse.io/acme/jobs/42?gh_src=extension";
    let (status, first) = post(
        &root,
        json!({
            "url": url,
            "text": "  Posting body.\n\nRequirements and responsibilities.  ",
            "company": "Acme",
            "role": "Backend Engineer",
            "commit": true,
            "push": true,
            "dataRoot": "/outside",
        }),
    )
    .await;

    assert_eq!(status, 200, "{first}");
    assert_eq!(first["ok"], true);
    assert_eq!(first["appended"], true);
    assert_eq!(first["duplicate"], false);
    assert_eq!(first["hasText"], true);
    assert_eq!(first["company"], "Acme");
    assert_eq!(first["role"], "Backend Engineer");
    assert!(first.get("capture").is_none());
    assert!(first.get("pipeline").is_none());
    let pipeline = fs::read_to_string(root.pipeline()).unwrap();
    assert!(pipeline.contains(&format!("- [ ] {url} | Acme | Backend Engineer")));
    let captures = fs::read_dir(root.data.join("jds"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(captures.len(), 1);
    assert!(
        captures[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".md")
    );
    assert!(
        fs::read_to_string(&captures[0])
            .unwrap()
            .contains("Posting body.\n\nRequirements")
    );

    let (status, duplicate) = post(
        &root,
        json!({"url":"https://boards.greenhouse.io/acme/jobs/42/", "text":"replacement"}),
    )
    .await;
    assert_eq!(status, 200, "{duplicate}");
    assert_eq!(duplicate["appended"], false);
    assert_eq!(duplicate["duplicate"], true);
    assert_eq!(fs::read_dir(root.data.join("jds")).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(root.pipeline())
            .unwrap()
            .matches("- [ ]")
            .count(),
        1
    );

    let (status, url_only) = post(&root, json!({"url":"https://example.test/jobs/8"})).await;
    assert_eq!(status, 200, "{url_only}");
    assert_eq!(url_only["hasText"], false);
    assert!(
        fs::read_to_string(root.pipeline())
            .unwrap()
            .contains("https://example.test/jobs/8 | Example |  | note: url only")
    );
}

#[tokio::test]
async fn ac_116_url_capture_preserves_crlf_and_localized_pending_sections() {
    let root = Roots::new();
    fs::create_dir_all(root.pipeline().parent().unwrap()).unwrap();
    fs::write(
        root.pipeline(),
        "# Pipeline\r\n\r\n## Menunggu\r\n\r\n## Diproses\r\n",
    )
    .unwrap();
    let (status, body) = post(&root, json!({"url":"https://example.test/jobs/9"})).await;
    assert_eq!(status, 200, "{body}");
    let pipeline = fs::read(root.pipeline()).unwrap();
    assert!(String::from_utf8_lossy(&pipeline).contains("## Menunggu\r\n\r\n- [ ]"));
    assert!(pipeline.windows(2).any(|window| window == b"\r\n"));
    assert!(!pipeline.windows(2).any(|window| window == b"\n\n"));
}

#[tokio::test]
async fn ac_116_url_capture_rejects_bad_requests_and_oversized_text() {
    let root = Roots::new();
    for (raw, expected) in [
        ("not json", "bad request"),
        ("[]", "bad request"),
        (
            r#"{"text":"missing url"}"#,
            "Paste a full job-posting URL (https://…).",
        ),
        (
            r#"{"url":"file:///etc/passwd"}"#,
            "url must be a valid absolute http(s) URL without internal whitespace, controls, backslashes, pipes, or malformed escapes",
        ),
        (
            r#"{"url":"https://user:pass@example.test/job"}"#,
            "url must be an absolute http(s) URL with a hostname and no credentials",
        ),
    ] {
        let (status, body) = request(&root, raw).await;
        assert_eq!(status, 400, "{raw}: {body}");
        assert_eq!(body["error"], expected, "{raw}");
    }

    let (status, body) = post(
        &root,
        json!({"url":"https://example.test/job", "text":"x".repeat(2 * 1024 * 1024 + 1)}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"],
        "The job description is too long (2 MiB max)."
    );
    assert!(!root.pipeline().exists());
    assert!(!root.data.join("data").exists());
}

#[tokio::test]
async fn ac_117_pasted_capture_archives_and_deduplicates() {
    let root = Roots::new();
    let text = jd("Pasted");
    let (status, first) = post(
        &root,
        json!({
            "source":"pasted",
            "text":format!("\r\n{text}\r\n"),
            "company":" Acme ",
            "role":" Backend Engineer ",
            "pipeline":true,
            "commit":true,
            "push":true,
            "dataRoot":"/outside",
        }),
    )
    .await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["appended"], true);
    assert_eq!(first["archived"], true);
    assert_eq!(first["hasText"], true);
    let reference = first["reference"].as_str().unwrap();
    assert!(reference.starts_with("local:jds/"), "{reference}");
    assert!(reference.ends_with(".md"));
    assert!(!reference.contains(".."));
    let name = reference.strip_prefix("local:jds/").unwrap();
    let archive = root.data.join("jds").join(name);
    assert!(
        fs::read_to_string(&archive)
            .unwrap()
            .contains(text.replace("\r\n", "\n").replace('\r', "\n").trim())
    );
    assert!(
        fs::read_to_string(root.pipeline())
            .unwrap()
            .contains(&format!("- [ ] {reference} | Acme | Backend Engineer"))
    );

    let (status, duplicate) = post(
        &root,
        json!({"source":"pasted", "text":text, "company":"Renamed"}),
    )
    .await;
    assert_eq!(status, 200, "{duplicate}");
    assert_eq!(duplicate["duplicate"], true);
    assert_eq!(duplicate["reference"], reference);
    assert_eq!(duplicate["archived"], false);
    assert_eq!(fs::read_dir(root.data.join("jds")).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(root.pipeline())
            .unwrap()
            .matches("- [ ]")
            .count(),
        1
    );

    let text_without_row = jd("Evaluate only");
    let (status, evaluated) = post(
        &root,
        json!({"source":"pasted", "text":text_without_row, "pipeline":false}),
    )
    .await;
    assert_eq!(status, 200, "{evaluated}");
    assert_eq!(evaluated["appended"], false);
    assert_eq!(evaluated["archived"], true);
    assert!(
        evaluated["reference"]
            .as_str()
            .unwrap()
            .starts_with("local:jds/")
    );
    assert_eq!(
        fs::read_to_string(root.pipeline())
            .unwrap()
            .matches("- [ ]")
            .count(),
        1
    );
}

#[tokio::test]
async fn ac_117_concurrent_pasted_capture_requests_deduplicate() {
    let root = Roots::new();
    let body = json!({"source":"pasted", "text":jd("Concurrent")});

    let (left, right) = tokio::join!(post(&root, body.clone()), post(&root, body));
    assert_eq!(left.0, 200, "{}", left.1);
    assert_eq!(right.0, 200, "{}", right.1);
    let responses = [&left.1, &right.1];
    assert_eq!(
        responses
            .iter()
            .filter(|response| response["duplicate"].as_bool() == Some(true))
            .count(),
        1
    );
    assert_eq!(
        responses
            .iter()
            .filter(|response| response["appended"].as_bool() == Some(true))
            .count(),
        1
    );
    assert_eq!(
        responses
            .iter()
            .filter(|response| response["archived"].as_bool() == Some(true))
            .count(),
        1
    );
    assert_eq!(left.1["reference"], right.1["reference"]);
    assert_eq!(fs::read_dir(root.data.join("jds")).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(root.pipeline())
            .unwrap()
            .matches("- [ ]")
            .count(),
        1
    );
}

#[tokio::test]
async fn ac_117_pasted_capture_rejects_invalid_text_and_url_combinations() {
    let root = Roots::new();
    for body in [
        json!({"source":"pasted", "text":"  "}),
        json!({"source":"pasted", "text":"Engineer at Acme"}),
        json!({"source":"pasted", "text":format!("x{}", "y".repeat(200_000))}),
        json!({"source":"pasted", "text":format!("{}\0", jd("nul"))}),
        json!({"source":"pasted", "text":jd("url"), "url":"https://example.test/job"}),
        json!({"source":"pasted", "text":jd("pipeline"), "pipeline":"false"}),
        json!({"source":"upload", "text":jd("unknown source")}),
    ] {
        let (status, response) = post(&root, body.clone()).await;
        assert_eq!(status, 400, "{body}: {response}");
        assert_eq!(response["ok"], false);
    }
    assert!(!root.pipeline().exists());
    assert!(!root.data.join("jds").exists());
}

#[tokio::test]
async fn ac_117_pasted_capture_refuses_symlink_archive() {
    let root = Roots::new();
    let text = jd("symlink");
    let (status, probe) = post(
        &root,
        json!({"source":"pasted", "text":text, "pipeline":false}),
    )
    .await;
    assert_eq!(status, 200, "{probe}");
    let name = probe["reference"]
        .as_str()
        .unwrap()
        .strip_prefix("local:jds/")
        .unwrap();
    let archive = root.data.join("jds").join(name);
    fs::remove_file(&archive).unwrap();
    let outside = root.base.join("outside.md");
    fs::write(&outside, "untouched").unwrap();
    if !file_symlink(&outside, &archive) {
        return;
    }
    let (status, body) = post(&root, json!({"source":"pasted", "text":text})).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
    assert!(!root.pipeline().exists());
}

#[tokio::test]
async fn ac_121_find_capture_uses_identity_preference_and_rejects_symlinks() {
    use std::time::{Duration, SystemTime};

    let root = Roots::new();
    let url = "https://example.test/jobs/archive-find";
    let hash = Sha256::digest(url.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let directory = root.data.join("jds");
    fs::create_dir_all(&directory).unwrap();
    let old_markdown = format!("2026-01-01_old_{hash}.md");
    let latest_markdown = format!("2026-01-02_new_{hash}-2.md");
    let text_file = format!("2026-01-03_text_{hash}.txt");
    let pdf_file = format!("2026-01-04_pdf_{hash}.pdf");
    let directory_candidate = format!("2026-01-05_dir_{hash}-3.md");
    let symlink_candidate = format!("2026-01-06_link_{hash}-4.md");
    let unsupported = format!("2026-01-07_unknown_{hash}.docx");
    for (name, body) in [
        (&old_markdown, "old markdown"),
        (&latest_markdown, "latest markdown"),
        (&text_file, "text"),
        (&pdf_file, "pdf"),
        (&unsupported, "not supported"),
    ] {
        fs::write(directory.join(name), body).unwrap();
    }
    fs::create_dir(directory.join(directory_candidate)).unwrap();
    let latest_path = directory.join(&latest_markdown);
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&latest_path)
        .unwrap();
    file.set_times(fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(60)))
        .unwrap();
    let outside = root.base.join("outside.md");
    fs::write(&outside, "outside").unwrap();
    if !file_symlink(&outside, &directory.join(&symlink_candidate)) {
        return;
    }

    let encoded = "https%3A%2F%2Fexample.test%2Fjobs%2Farchive-find";
    let (status, response) = get_capture(&root, encoded).await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["ok"], true);
    assert_eq!(response["capture"]["filename"], latest_markdown);
    assert_eq!(response["capture"]["ext"], ".md");
    assert_eq!(
        response["capture"]["candidates"],
        json!([latest_markdown, old_markdown, text_file, pdf_file])
    );
    assert!(
        response["capture"]["path"]
            .as_str()
            .unwrap()
            .ends_with(&latest_markdown)
    );

    let (status, missing) = get_capture(&root, "ftp%3A%2F%2Fexample.test%2Fjob").await;
    assert_eq!(status, 200);
    assert_eq!(missing, json!({"ok":true,"capture":null}));
    let (status, none) =
        get_capture(&root, "https%3A%2F%2Fexample.test%2Fjobs%2Fnot-captured").await;
    assert_eq!(status, 200);
    assert_eq!(none, json!({"ok":true,"capture":null}));
}

fn file_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}
