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
use career_ops_server::{
    app_with_roots_and_jd_pdf_worker, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
const BOUNDARY: &str = "jd-extract-test-boundary";
const MAX_FILE_BYTES: usize = 10_000_000;
const MAX_BODY_BYTES: usize = MAX_FILE_BYTES + 64 * 1024;
const POSTING: &str = "Senior Platform Engineer at Fixture Labs\n\nOwn the fictional deploy pipeline and its build cache.";

struct Roots {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base =
            std::env::temp_dir().join(format!("career-ops-jd-extract-{}-{id}", std::process::id()));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> Router {
        app_with_roots_and_jd_pdf_worker(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            PathBuf::from(env!("CARGO_BIN_EXE_career-ops-server")),
        )
    }
}

impl Drop for Roots {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn multipart_field(name: &str, filename: Option<&str>, bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"").as_bytes(),
    );
    if let Some(filename) = filename {
        body.extend_from_slice(format!("; filename=\"{filename}\"").as_bytes());
    }
    body.extend_from_slice(b"\r\nContent-Type: application/octet-stream\r\n\r\n");
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n");
    body
}

fn multipart(fields: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, filename, bytes) in fields {
        body.extend(multipart_field(name, *filename, bytes));
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn request(
    app: Router,
    content_type: Option<&str>,
    content_length: Option<usize>,
    body: Vec<u8>,
) -> (u16, HeaderMap, Value) {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/api/jd/extract")
        .header("host", "127.0.0.1:3000");
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    if let Some(content_length) = content_length {
        request = request.header("content-length", content_length);
    }
    let response = app
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, headers, body)
}

async fn upload(app: Router, filename: &str, bytes: &[u8]) -> (u16, HeaderMap, Value) {
    request(
        app,
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        None,
        multipart(&[("file", Some(filename), bytes)]),
    )
    .await
}

fn docx_stored(xml: &str) -> Vec<u8> {
    let name = b"word/document.xml";
    let content = xml.as_bytes();
    let crc = crc32fast::hash(content);
    let mut local = Vec::new();
    local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    local.extend_from_slice(&20u16.to_le_bytes());
    local.extend_from_slice(&0u16.to_le_bytes());
    local.extend_from_slice(&0u16.to_le_bytes());
    local.extend_from_slice(&[0; 4]);
    local.extend_from_slice(&crc.to_le_bytes());
    local.extend_from_slice(&(content.len() as u32).to_le_bytes());
    local.extend_from_slice(&(content.len() as u32).to_le_bytes());
    local.extend_from_slice(&(name.len() as u16).to_le_bytes());
    local.extend_from_slice(&0u16.to_le_bytes());
    local.extend_from_slice(name);
    local.extend_from_slice(content);

    let mut central = Vec::new();
    central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    central.extend_from_slice(&20u16.to_le_bytes());
    central.extend_from_slice(&20u16.to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes());
    central.extend_from_slice(&[0; 4]);
    central.extend_from_slice(&crc.to_le_bytes());
    central.extend_from_slice(&(content.len() as u32).to_le_bytes());
    central.extend_from_slice(&(content.len() as u32).to_le_bytes());
    central.extend_from_slice(&(name.len() as u16).to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes());
    central.extend_from_slice(&0u32.to_le_bytes());
    central.extend_from_slice(&0u32.to_le_bytes());
    central.extend_from_slice(name);

    let mut archive = local;
    let central_offset = archive.len() as u32;
    archive.extend_from_slice(&central);
    archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    archive.extend_from_slice(&[0; 4]);
    archive.extend_from_slice(&1u16.to_le_bytes());
    archive.extend_from_slice(&1u16.to_le_bytes());
    archive.extend_from_slice(&(central.len() as u32).to_le_bytes());
    archive.extend_from_slice(&central_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive
}

fn one_page_pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 10 Tf 40 760 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
    }
    let xref = pdf.len();
    pdf.push_str("xref\n0 6\n0000000000 65535 f \n");
    for offset in offsets {
        pdf.push_str(&format!("{offset:010} 00000 n \n"));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    ));
    pdf.into_bytes()
}

#[tokio::test]
async fn ac_087_requires_one_multipart_file() {
    let roots = Roots::new();
    let (status, _, body) = request(
        roots.app(),
        Some("application/json"),
        None,
        br#"{"text":"ignored"}"#.to_vec(),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        body,
        json!({"error":"That upload could not be read. Choose the file again, or paste the posting text."})
    );

    let (status, _, body) = request(
        roots.app(),
        Some("multipart/form-data"),
        None,
        b"not multipart".to_vec(),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That upload could not be read. Choose the file again, or paste the posting text."
    );

    for body in [
        multipart(&[]),
        multipart(&[("other", Some("posting.txt"), POSTING.as_bytes())]),
        multipart(&[("file", None, POSTING.as_bytes())]),
        multipart(&[
            ("file", Some("a.txt"), POSTING.as_bytes()),
            ("file", Some("b.txt"), POSTING.as_bytes()),
        ]),
    ] {
        let (status, _, body) = request(
            roots.app(),
            Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
            None,
            body,
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(body["error"], "Choose one file.");
    }

    let body = multipart(&[
        ("note", None, b"ignored"),
        ("file", Some("posting.txt"), POSTING.as_bytes()),
    ]);
    let (status, _, body) = request(
        roots.app(),
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        None,
        body,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"ok":true,"text":POSTING}));
}

#[tokio::test]
async fn ac_088_caps_declared_file_and_streamed_body_sizes() {
    let roots = Roots::new();
    let too_large =
        "That file is larger than 10 MB. Choose the job description itself, or paste the text.";
    let (status, _, body) = request(
        roots.app(),
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        Some(MAX_BODY_BYTES + 1),
        Vec::new(),
    )
    .await;
    assert_eq!(status, 413);
    assert_eq!(body["error"], too_large);

    let (status, _, body) = upload(roots.app(), "large.txt", &vec![b'a'; MAX_FILE_BYTES + 1]).await;
    assert_eq!(status, 413);
    assert_eq!(body["error"], too_large);

    let over_body = multipart(&[("file", Some("large.txt"), &vec![b'a'; MAX_BODY_BYTES])]);
    assert!(over_body.len() > MAX_BODY_BYTES);
    let (status, _, body) = request(
        roots.app(),
        Some(&format!("multipart/form-data; boundary={BOUNDARY}")),
        None,
        over_body,
    )
    .await;
    assert_eq!(status, 413);
    assert_eq!(body["error"], too_large);

    let (status, _, body) = upload(roots.app(), "at-limit.txt", &vec![b'a'; MAX_FILE_BYTES]).await;
    assert_eq!(
        status, 400,
        "the text reader's own cap follows the upload cap: {body}"
    );
    assert_eq!(
        body["error"],
        "That text file is larger than 800 KB, more than this reader takes for one job description. Paste the posting text instead."
    );
}

#[tokio::test]
async fn ac_089_validates_upload_name_and_size() {
    let roots = Roots::new();
    let cases = [
        (
            "posting.doc",
            "Old Word .doc files can't be read reliably. Save it as .docx or PDF, or paste the text.",
        ),
        (
            "posting.rtf",
            "RTF isn't supported. Save it as .docx or PDF, or paste the text.",
        ),
        (
            "posting.odt",
            "OpenDocument .odt isn't supported. Save it as .docx or PDF, or paste the text.",
        ),
        (
            "posting.pages",
            "Apple Pages files aren't supported. Export to PDF or Word, or paste the text.",
        ),
        (
            "posting.exe",
            "Choose a PDF, Word (.docx), Markdown or text file, or paste the text.",
        ),
    ];
    for (filename, message) in cases {
        let (status, _, body) = upload(roots.app(), filename, POSTING.as_bytes()).await;
        assert_eq!(status, 400, "{filename}: {body}");
        assert_eq!(body["error"], message, "{filename}");
    }

    let (status, _, body) = upload(roots.app(), "empty.md", b"").await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That file is empty. Choose the job description itself."
    );

    let (status, _, body) = upload(roots.app(), "posting.TXT", POSTING.as_bytes()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["text"], POSTING);
}

#[tokio::test]
async fn ac_090_extracts_strict_bounded_text() {
    let roots = Roots::new();
    let normalized = "Senior Engineer\nRemote work\n\nOwn the deploy pipeline.";
    let mut source =
        b"\xef\xbb\xbfSenior Engineer\r\nRemote work\x01\r\n\r\n\r\nOwn the deploy pipeline.\x7f"
            .to_vec();
    let (status, _, body) = upload(roots.app(), "posting.md", &source).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["text"], normalized);

    source = vec![0x63, 0x61, 0x66, 0xe9];
    let (status, _, body) = upload(roots.app(), "posting.txt", &source).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That file isn't UTF-8 text. Save it as UTF-8, or paste the posting text instead."
    );

    let (status, _, body) = upload(roots.app(), "nul.txt", b"hello\0world").await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That file looks like binary data, not text. Paste the posting text instead."
    );

    let (status, _, body) = upload(roots.app(), "controls.txt", &[1; 100]).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That file looks like binary data, not text. Paste the posting text instead."
    );

    let (status, _, body) = upload(roots.app(), "blank.txt", b" \r\n\t ").await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That file is empty. Paste the posting text instead."
    );

    let (status, _, body) = upload(roots.app(), "too-long.txt", &vec![b'a'; 200_001]).await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That file holds more than 200,000 characters of text, too long to store as one job description. Paste just the posting."
    );
}

#[tokio::test]
async fn ac_091_extracts_docx_without_writing_files() {
    let roots = Roots::new();
    let xml = "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>Senior Engineer</w:t></w:r></w:p><w:p><w:r><w:t>Remote &amp; flexible</w:t></w:r></w:p></w:body></w:document>";
    let (status, _, body) = upload(roots.app(), "posting.docx", &docx_stored(xml)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["text"], "Senior Engineer\nRemote & flexible");

    let (status, _, body) = upload(roots.app(), "damaged.docx", b"not a zip archive").await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That .docx could not be opened. Re-save it from Word, or paste the posting text instead."
    );
    assert_eq!(fs::read_dir(&roots.data).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&roots.code).unwrap().count(), 0);
}

#[tokio::test]
async fn ac_092_extracts_pdf_in_a_bounded_child() {
    let roots = Roots::new();
    let pdf_bytes = one_page_pdf("Senior Platform Engineer");
    let (status, _, body) = upload(roots.app(), "posting.pdf", &pdf_bytes).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["text"]
            .as_str()
            .unwrap()
            .contains("Senior Platform Engineer")
    );

    let (status, _, body) = upload(roots.app(), "broken.pdf", b"not a PDF").await;
    assert_eq!(status, 400);
    assert_eq!(
        body["error"],
        "That PDF could not be read. Paste the posting text instead."
    );
}

#[tokio::test]
async fn ac_093_parser_errors_are_closed_and_read_only() {
    let roots = Roots::new();
    let (status, _, body) = upload(roots.app(), "bad.txt", &[0xff, 0xfe, 0xfd]).await;
    assert_eq!(status, 400);
    assert!(body.get("error").is_some());
    assert!(body.get("internal").is_none());
    assert_eq!(fs::read_dir(&roots.data).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&roots.code).unwrap().count(), 0);
}
