use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, UNIX_EPOCH},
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
            "career-ops-documents-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(root: &TempRoot, uri: &str) -> (u16, axum::http::HeaderMap, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .body(Body::empty())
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
    (status, headers, body)
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn encode_base64url(value: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes = value.as_bytes();
    let mut encoded = String::new();
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or_default();
        let third = chunk.get(2).copied().unwrap_or_default();
        encoded.push(TABLE[(first >> 2) as usize] as char);
        encoded.push(TABLE[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            encoded.push(TABLE[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            encoded.push(TABLE[(third & 0x3f) as usize] as char);
        }
    }
    encoded
}

fn symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

fn set_mtime(path: &Path, millis: u64) {
    let time = UNIX_EPOCH + Duration::from_millis(millis);
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(time))
        .unwrap();
}

#[tokio::test]
async fn ac_017_lists_manifest_enriched_pdfs() {
    let root = TempRoot::new();
    let output = root.0.join("output");
    fs::create_dir_all(&output).unwrap();
    let first = output.join("cv-one.pdf");
    let second = output.join("random.pdf");
    let newest = output.join("newest.pdf");
    fs::write(&first, b"first").unwrap();
    fs::write(&second, b"second").unwrap();
    fs::write(&newest, b"newest").unwrap();
    set_mtime(&first, 1_000);
    set_mtime(&second, 1_000);
    set_mtime(&newest, 2_000);
    fs::create_dir(output.join("folder.pdf")).unwrap();
    let external = root.0.join("external.pdf");
    fs::write(&external, b"external").unwrap();
    let external_link_created = symlink(&external, &output.join("linked.pdf"));
    fs::create_dir_all(root.0.join("data")).unwrap();
    fs::write(
        root.0.join("data/pdf-index.tsv"),
        concat!(
            "# report\tpdf\thtml\tformat\tdate\tkind\n",
            "41\toutput/cv-one.pdf\t\tletter\t2026-01-01\tcv\n",
            "42\tdata/random.pdf\t\ta4\t2026-01-02\tcover\n",
            "43\toutput/../output/random.pdf\t\ta4\t2026-01-03\tportfolio\n",
            "44\toutput/cv-one.pdf\t\tletter\t2026-02-01\tcover\n",
        ),
    )
    .unwrap();

    let (status, _, body) = request(&root, "/api/documents").await;
    let value = json_body(&body);
    let documents = value.as_array().unwrap();

    assert_eq!(status, 200);
    assert_eq!(documents.len(), 3);
    assert_eq!(documents[0]["filename"], "newest.pdf");
    assert_eq!(documents[0]["mtimeMs"], 2_000.0);
    assert_eq!(documents[1]["filename"], "cv-one.pdf");
    assert_eq!(documents[1]["kind"], "cover");
    assert_eq!(documents[1]["reportId"], "44");
    assert_eq!(documents[1]["format"], "letter");
    assert_eq!(documents[1]["date"], "2026-02-01");
    assert_eq!(documents[1]["mtimeMs"], 1_000.0);
    assert_eq!(documents[2]["filename"], "random.pdf");
    assert_eq!(documents[2]["kind"], "unknown");
    assert_eq!(documents[2]["reportId"], "43");
    assert_eq!(documents[2]["format"], "a4");
    assert!(documents.iter().all(|doc| doc["filename"] != "folder.pdf"));
    if external_link_created {
        assert!(documents.iter().all(|doc| doc["filename"] != "linked.pdf"));
    }

    let missing = TempRoot::new();
    let (status, _, body) = request(&missing, "/api/documents").await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!([]));

    let no_manifest = TempRoot::new();
    fs::create_dir_all(no_manifest.0.join("output")).unwrap();
    fs::write(no_manifest.0.join("output/cv-fallback.pdf"), b"fallback").unwrap();
    let (status, _, body) = request(&no_manifest, "/api/documents").await;
    let documents = json_body(&body);
    assert_eq!(status, 200);
    assert_eq!(documents[0]["kind"], "cv");
    assert_eq!(documents[0]["reportId"], Value::Null);

    let unreadable_manifest = TempRoot::new();
    fs::create_dir_all(unreadable_manifest.0.join("output")).unwrap();
    fs::create_dir_all(unreadable_manifest.0.join("data/pdf-index.tsv")).unwrap();
    let (status, _, body) = request(&unreadable_manifest, "/api/documents").await;
    assert_eq!(status, 500);
    assert_eq!(body, b"failed to discover documents");

    let invalid_output = TempRoot::new();
    fs::write(invalid_output.0.join("output"), b"not a folder").unwrap();
    let (status, _, body) = request(&invalid_output, "/api/documents").await;
    assert_eq!(status, 500);
    assert_eq!(body, b"failed to discover documents");
}

#[tokio::test]
async fn ac_018_lists_document_presentation_and_cache_policy() {
    let root = TempRoot::new();
    fs::create_dir_all(root.0.join("output")).unwrap();
    fs::create_dir_all(root.0.join("data")).unwrap();
    fs::write(root.0.join("output/resume.pdf"), b"resume").unwrap();
    fs::write(root.0.join("output/legacy.pdf"), b"legacy").unwrap();
    fs::write(
        root.0.join("data/pdf-index.tsv"),
        concat!(
            "# report\tpdf\thtml\tformat\tdate\tkind\n",
            "42\toutput/resume.pdf\t\tletter\t2026-03-04\tcv\n",
            "900\toutput/legacy.pdf\t\ta4\t2026-03-05\t\n",
        ),
    )
    .unwrap();
    fs::write(
        root.0.join("data/applications.md"),
        concat!(
            "| Num | Date | Company | Via | Role | Location | Score | Status | PDF | Report | Notes | URL | Apply Link | Follow-up |\n",
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
            "| 77 | 2026-01-01 | Acme Labs | Direct | Platform Engineer | Remote | 4/5 | Applied | - | [7](../reports/00042-acme.md) | - | - | - | - |\n",
            "| 900 | 2026-01-02 | Legacy Co | Direct | Analyst | Remote | 3/5 | Applied | - | - | - | - | - | - |\n",
        ),
    )
    .unwrap();

    let (status, headers, body) = request(&root, "/api/documents").await;
    let documents = json_body(&body);
    let resume = documents
        .as_array()
        .unwrap()
        .iter()
        .find(|doc| doc["filename"] == "resume.pdf")
        .unwrap();
    let legacy = documents
        .as_array()
        .unwrap()
        .iter()
        .find(|doc| doc["filename"] == "legacy.pdf")
        .unwrap();

    assert_eq!(status, 200);
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(resume["id"], encode_base64url("resume.pdf"));
    assert_eq!(resume["company"], "Acme Labs");
    assert_eq!(resume["role"], "Platform Engineer");
    assert_eq!(
        resume["title"],
        "Tailored CV — Acme Labs, Platform Engineer"
    );
    assert_eq!(legacy["kind"], "cv");
    assert_eq!(legacy["company"], "Legacy Co");
    assert_eq!(legacy["role"], "Analyst");

    let broken_tracker = TempRoot::new();
    fs::create_dir_all(broken_tracker.0.join("output")).unwrap();
    fs::create_dir_all(broken_tracker.0.join("data")).unwrap();
    fs::write(broken_tracker.0.join("output/plain.pdf"), b"plain").unwrap();
    fs::create_dir(broken_tracker.0.join("data/applications.md")).unwrap();
    let (status, _, body) = request(&broken_tracker, "/api/documents").await;
    let listed = json_body(&body);
    assert_eq!(status, 200);
    assert_eq!(listed[0]["company"], "");
    assert_eq!(listed[0]["role"], "");
}

#[tokio::test]
async fn ac_019_serves_confined_pdf_and_rejects_bad_ids() {
    let root = TempRoot::new();
    let output = root.0.join("output");
    fs::create_dir_all(&output).unwrap();
    fs::write(output.join("cv-łukasz (senior).pdf"), b"%PDF bytes").unwrap();
    let external = root.0.join("external.pdf");
    fs::write(&external, b"outside").unwrap();
    let external_link_created = symlink(&external, &output.join("linked.pdf"));
    let id = encode_base64url("cv-łukasz (senior).pdf");

    let (status, headers, body) = request(&root, "/api/documents?id=").await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body).as_array().unwrap().len(), 1);
    assert_eq!(headers["cache-control"], "no-store");

    let uri = format!("/api/documents?id={id}");
    let (status, headers, body) = request(&root, &uri).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"%PDF bytes");
    assert_eq!(headers["content-type"], "application/pdf");
    assert_eq!(headers["cache-control"], "no-store");
    let disposition = headers["content-disposition"].to_str().unwrap();
    assert!(
        disposition.starts_with("inline; filename=\"cv-?ukasz (senior).pdf\"; filename*=UTF-8''")
    );
    assert!(disposition.contains("%C5%82ukasz%20%28senior%29.pdf"));

    let (status, _, body) = request(&root, "/api/documents?id=%21").await;
    assert_eq!(status, 400);
    assert_eq!(body, b"invalid identifier");
    let (status, _, body) = request(&root, "/api/documents?id=Li4uLw").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"document not found");
    let missing = encode_base64url("missing.pdf");
    let (status, _, body) = request(&root, &format!("/api/documents?id={missing}")).await;
    assert_eq!(status, 404);
    assert_eq!(body, b"document not found");

    if external_link_created {
        let linked = encode_base64url("linked.pdf");
        let (status, _, body) = request(&root, &format!("/api/documents?id={linked}")).await;
        assert_eq!(status, 404);
        assert_eq!(body, b"document not found");
    }
}
