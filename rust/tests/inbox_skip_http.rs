use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request},
};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::{Value, json};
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
            std::env::temp_dir().join(format!("career-ops-inbox-skip-{}-{id}", std::process::id()));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(data.join("data")).unwrap();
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

async fn request(app: Router, body: Option<&str>) -> (u16, HeaderMap, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/inbox/skip")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, headers, body)
}

async fn post(app: Router, body: Value) -> (u16, HeaderMap, Value) {
    request(app, Some(&body.to_string())).await
}

const BETA: &str = "https://jobs.lever.co/beta/2";

#[tokio::test]
async fn ac_081_validates_body_and_done() {
    let roots = Roots::new();
    fs::write(
        roots.pipeline(),
        format!("## Pending\n\n- [ ] {BETA} | Beta | Engineer\n"),
    )
    .unwrap();

    for raw in [Some("not json"), Some("[]"), Some("null"), None] {
        let (status, _, body) = request(roots.app(), raw).await;
        assert_eq!(status, 400);
        assert_eq!(body, json!({"error":"bad json"}));
    }
    let (status, _, body) = post(roots.app(), json!({"url": BETA, "done": "yes"})).await;
    assert_eq!(status, 400);
    assert_eq!(body, json!({"error":"done must be a boolean"}));
    assert!(
        fs::read_to_string(roots.pipeline())
            .unwrap()
            .contains("- [ ]")
    );

    let (status, _, body) = post(roots.app(), json!({"url": BETA})).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"ok":true,"done":true,"matched":1,"changed":1}));
    assert!(
        fs::read_to_string(roots.pipeline())
            .unwrap()
            .contains("- [x]")
    );
}

#[tokio::test]
async fn ac_082_validates_urls_and_local_jd_references() {
    let roots = Roots::new();
    let ref_name = "local:jds/東京-工程師.md";
    let contents = format!(
        "## Pending\n- [ ] {ref_name} | Acme | Engineer\n- [ ] https://evil.example/https://jobs.lever.co/beta/2 | Evil | Trap\n"
    );
    fs::write(roots.pipeline(), &contents).unwrap();

    let invalid = [
        "../data/pipeline.md".to_owned(),
        "file:///etc/passwd".to_owned(),
        "https://user:pass@example.com/job".to_owned(),
        "https://example.com/job\n- [x] https://evil.example".to_owned(),
        format!("https://example.com/{}", "a".repeat(2_050)),
        "local:jds/../cv.md".to_owned(),
        "local:jds/a/b.md".to_owned(),
        "local:jds/.env.md".to_owned(),
        "local:jds/a.pdf".to_owned(),
        "local:jds/a b.md".to_owned(),
        "local:jds/LOCAL.md/extra".to_owned(),
    ];
    for target in invalid {
        let (status, _, body) = post(roots.app(), json!({"url": target})).await;
        assert_eq!(status, 400, "{target:?}: {body}");
        assert_eq!(
            body,
            json!({"error":"url must be an http(s) posting URL","code":"invalid-url"})
        );
    }

    let (status, _, body) = post(roots.app(), json!({"url": ref_name})).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"ok":true,"done":true,"matched":1,"changed":1}));
    let updated = fs::read_to_string(roots.pipeline()).unwrap();
    assert!(updated.contains(&format!("- [x] {ref_name}")));
    assert!(updated.contains("- [ ] https://evil.example/https://jobs.lever.co/beta/2"));
}

#[tokio::test]
async fn ac_083_updates_only_pending_rows_and_preserves_markdown() {
    let roots = Roots::new();
    let original = format!(
        "# Pipeline\r\n\r\n## Menunggu\r\n- [ ] {BETA} | Beta | First\r\n- [X] {BETA} | Beta | Already done\r\n## Diproses\r\n- [ ] {BETA} | Beta | Processed duplicate"
    );
    fs::write(roots.pipeline(), &original).unwrap();

    let (status, _, body) = post(roots.app(), json!({"url": BETA})).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"ok":true,"done":true,"matched":2,"changed":1}));
    let expected = format!(
        "# Pipeline\r\n\r\n## Menunggu\r\n- [x] {BETA} | Beta | First\r\n- [X] {BETA} | Beta | Already done\r\n## Diproses\r\n- [ ] {BETA} | Beta | Processed duplicate"
    );
    assert_eq!(fs::read_to_string(roots.pipeline()).unwrap(), expected);
    let modified = fs::metadata(roots.pipeline()).unwrap().modified().unwrap();

    let (status, _, body) = post(roots.app(), json!({"url": BETA, "done": true})).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"ok":true,"done":true,"matched":2,"changed":0}));
    assert_eq!(
        fs::metadata(roots.pipeline()).unwrap().modified().unwrap(),
        modified
    );

    let plain = format!(
        "- [ ] {BETA} | Inbox\n## Processed\n- [ ] {BETA} | Done\n## Other\n- [ ] {BETA} | Still eligible"
    );
    fs::write(roots.pipeline(), &plain).unwrap();
    let (status, _, body) = post(roots.app(), json!({"url": BETA})).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"ok":true,"done":true,"matched":2,"changed":2}));
    assert_eq!(
        fs::read_to_string(roots.pipeline()).unwrap(),
        format!(
            "- [x] {BETA} | Inbox\n## Processed\n- [ ] {BETA} | Done\n## Other\n- [x] {BETA} | Still eligible"
        )
    );

    let pairs = [
        ("Pending", "Processed"),
        ("Pendientes", "Procesadas"),
        ("Pendentes", "Processadas"),
        ("Offen", "Verarbeitet"),
        ("En attente", "Traitées"),
        ("In attesa", "Elaborati"),
        ("In afwachting", "Verwerkt"),
        ("Afventer", "Behandlede"),
        ("Venter", "Behandlet"),
        ("Oczekujące", "Przetworzone"),
        ("Bekleyenler", "İşlenenler"),
        ("Menunggu", "Diproses"),
        ("Ожидающие", "Обработанные"),
        ("Очікуючі", "Оброблені"),
        ("लंबित", "संसाधित"),
        ("대기", "처리 완료"),
    ];
    for (pending, processed) in pairs {
        let markdown = format!(
            "## {pending}\n- [ ] {BETA} | Pending row\n## {processed}\n- [ ] {BETA} | Processed row"
        );
        fs::write(roots.pipeline(), &markdown).unwrap();
        let (status, _, body) = post(roots.app(), json!({"url": BETA})).await;
        assert_eq!(status, 200, "{pending} / {processed}: {body}");
        assert_eq!(body, json!({"ok":true,"done":true,"matched":1,"changed":1}));
        assert_eq!(
            fs::read_to_string(roots.pipeline()).unwrap(),
            format!(
                "## {pending}\n- [x] {BETA} | Pending row\n## {processed}\n- [ ] {BETA} | Processed row"
            ),
            "{pending} / {processed}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ac_084_writes_through_symlink_and_preserves_mode() {
    use std::os::unix::{fs::PermissionsExt, fs::symlink};

    let roots = Roots::new();
    let target_dir = roots.base.join("pipeline-target");
    fs::create_dir_all(&target_dir).unwrap();
    let target = target_dir.join("real-pipeline.md");
    fs::write(
        &target,
        format!("## Pending\n- [ ] {BETA} | Beta | Engineer\n"),
    )
    .unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&target, roots.pipeline()).unwrap();

    let (status, _, body) = post(roots.app(), json!({"url": BETA})).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"ok":true,"done":true,"matched":1,"changed":1}));
    assert!(
        fs::symlink_metadata(roots.pipeline())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(fs::read_to_string(&target).unwrap().contains("- [x]"));
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o640
    );
    let names = fs::read_dir(&target_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(names, ["real-pipeline.md"]);
}

#[tokio::test]
async fn ac_085_maps_file_and_match_errors() {
    let roots = Roots::new();
    let (status, _, body) = post(roots.app(), json!({"url": BETA})).await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        json!({"error":"pipeline.md not found","code":"not-found"})
    );

    fs::write(
        roots.pipeline(),
        format!("## Pending\n- [ ] {BETA} | Beta | Engineer\n"),
    )
    .unwrap();
    let (status, _, body) = post(roots.app(), json!({"url":"https://nobody.example/jobs/9"})).await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        json!({"error":"no pipeline row for that URL","code":"unmatched"})
    );
    assert!(
        fs::read_to_string(roots.pipeline())
            .unwrap()
            .contains("- [ ]")
    );

    fs::remove_file(roots.pipeline()).unwrap();
    fs::create_dir(roots.pipeline()).unwrap();
    let (status, _, body) = post(roots.app(), json!({"url": BETA})).await;
    assert_eq!(status, 500);
    assert_eq!(body, json!({"error":"write failed"}));
}

#[cfg(unix)]
#[tokio::test]
async fn ac_086_shares_pipeline_lock_and_reports_contention() {
    use std::os::unix::fs::symlink;

    let roots = Roots::new();
    let target_dir = roots.base.join("locked-target");
    fs::create_dir_all(&target_dir).unwrap();
    let target = target_dir.join("real-pipeline.md");
    let original = format!("## Pending\n- [ ] {BETA} | Beta | Engineer\n");
    fs::write(&target, &original).unwrap();
    symlink(&target, roots.pipeline()).unwrap();
    let lock = PathBuf::from(format!("{}.lock", target.display()));
    fs::create_dir(&lock).unwrap();
    fs::write(
        lock.join("owner.json"),
        json!({
            "pid": std::process::id(),
            "token": "legacy-pipeline-lock-test",
            "started_at": "2026-12-09T00:00:00.000Z",
            "pipeline": target.to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();

    let (status, headers, body) = post(roots.app(), json!({"url": BETA})).await;
    assert_eq!(status, 409);
    assert_eq!(headers.get("retry-after").unwrap(), "5");
    assert_eq!(
        body,
        json!({"error":"The pipeline is being written right now (CLI or another tab). Try again.","code":"busy"})
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), original);
    assert!(lock.exists());
}
