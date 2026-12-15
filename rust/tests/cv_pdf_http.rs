use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, UNIX_EPOCH},
};

use axum::{body::Body, http::Request};
use career_ops_server::{app_with_data_root, origin_guard::AccessPolicy};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-cv-pdf-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn prepare(&self) {
        fs::create_dir_all(self.0.join("output")).unwrap();
        fs::create_dir_all(self.0.join("data")).unwrap();
    }

    fn write(&self, relative: &str, body: &[u8]) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    fn manifest(&self, text: &str) {
        self.write("data/pdf-index.tsv", text.as_bytes());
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
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, body)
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

#[tokio::test]
async fn ac_128_serves_indexed_cv_and_cover_before_filename_fallback() {
    let root = TempRoot::new();
    root.prepare();
    root.write("output/indexed-cv.pdf", b"indexed cv");
    root.write("output/indexed-cover.pdf", b"indexed cover");
    root.write("output/cv-jane-doe-acme-engineer.pdf", b"fallback");
    root.manifest(concat!(
        "# report\tpdf\thtml\tformat\tdate\tkind\n",
        "42\toutput/indexed-cv.pdf\t\tletter\t2026-01-02\tcv\n",
        "42\toutput/indexed-cover.pdf\t\tletter\t2026-01-02\tcover\n",
    ));

    let (status, headers, body) = request(&root, "/api/cv-pdf?n=42&company=Acme").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"indexed cv");
    assert_eq!(headers["content-type"], "application/pdf");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(
        headers["content-disposition"],
        "inline; filename=\"indexed-cv.pdf\"; filename*=UTF-8''indexed-cv.pdf"
    );

    let (status, _, body) = request(&root, "/api/cv-pdf?n=42&kind=cover").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"indexed cover");

    let (status, _, body) = request(&root, "/api/cv-pdf?kind=cover&company=Acme").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"indexed cover letter is unavailable");
}

#[tokio::test]
async fn ac_129_company_and_application_fallbacks_keep_report_identity() {
    let root = TempRoot::new();
    root.prepare();
    root.write(
        "data/applications.md",
        concat!(
            "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n",
            "|---|---|---|---|---|---|---|---|---|\n",
            "| 309 | 2026-01-01 | Acme | Engineer | 4/5 | Applied | - | [018](../reports/018-acme-2026-01-01.md) | - |\n",
        )
        .as_bytes(),
    );
    root.write("reports/018-acme-2026-01-01.md", b"report");
    root.write("output/application-cv.pdf", b"application indexed");
    root.manifest("018\toutput/application-cv.pdf\t\tletter\t2026-01-01\tcv\n");

    let (status, _, body) = request(&root, "/api/cv-pdf?application=309").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"application indexed");

    root.write("output/080-acme-cv-jane-2026-01-01.pdf", b"other report");
    root.write(
        "output/081-acme-cv-jane-2026-01-02.pdf",
        b"requested report",
    );
    root.manifest("");
    let (status, _, body) = request(&root, "/api/cv-pdf?n=81&company=Acme").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"requested report");

    root.write(
        "output/082-acme-cv-jane-2026-01-03.pdf",
        b"must not fall back",
    );
    root.manifest("82\t../reports/not-a-pdf.md\t\tletter\t2026-01-03\tcv\n");
    let (status, _, body) = request(&root, "/api/cv-pdf?n=82&company=Acme").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"indexed tailored CV is unavailable");
}

#[tokio::test]
async fn ac_130_fallback_filters_wrong_kind_ats_overflow_and_symlinks() {
    let root = TempRoot::new();
    root.prepare();
    let styled = root.write(
        "output/cv-jane-doe-acme-engineer-2026-01-01.pdf",
        b"styled cv",
    );
    set_mtime(&styled, 1_000);
    let ats = root.write(
        "output/cv-jane-doe-acme-engineer-2026-01-01.ats.pdf",
        b"ats cv",
    );
    set_mtime(&ats, 5_000);
    let overflow = root.write(
        "output/cv-jane-acme-engineer.overflow-2.pdf",
        b"overflow draft",
    );
    set_mtime(&overflow, 6_000);
    let wrong_company = root.write(
        "output/001-acme-bank-cv-jane-2026-01-02.pdf",
        b"another company",
    );
    set_mtime(&wrong_company, 7_000);
    let outside = root.write("external.pdf", b"outside output");
    let link = root.0.join("output/cv-jane-doe-acme-external.pdf");
    if symlink(&outside, &link) {
        set_mtime(&link, 8_000);
    }
    root.manifest("");

    let (status, _, body) = request(&root, "/api/cv-pdf?company=Acme").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"styled cv");

    let internal = root.write("output/internal-source.pdf", b"internal target");
    let alias = root.0.join("output/cv-jane-internal.pdf");
    if symlink(&internal, &alias) {
        let (status, headers, body) = request(&root, "/api/cv-pdf?company=Internal").await;
        assert_eq!(status, 200);
        assert_eq!(body, b"internal target");
        assert_eq!(
            headers["content-disposition"],
            "inline; filename=\"cv-jane-internal.pdf\"; filename*=UTF-8''cv-jane-internal.pdf"
        );
    }

    let accent = TempRoot::new();
    accent.prepare();
    accent.write("output/cv-jane-zo-caf.pdf", b"legacy accent slug");
    let (status, _, body) = request(&accent, "/api/cv-pdf?company=Zo%C3%AB%20Caf%C3%A9").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"legacy accent slug");
}

#[tokio::test]
async fn ac_131_errors_and_content_disposition_match_legacy() {
    let root = TempRoot::new();
    root.prepare();
    root.write("output/cv-Łukasz-zoe-cafe.pdf", b"download bytes");

    let (status, _, body) = request(&root, "/api/cv-pdf?n=abc&company=Acme").await;
    assert_eq!(status, 400);
    assert_eq!(body, b"invalid report number");

    let (status, _, body) = request(&root, "/api/cv-pdf").await;
    assert_eq!(status, 400);
    assert_eq!(body, b"company required");

    let (status, headers, body) =
        request(&root, "/api/cv-pdf?company=Zo%C3%AB%20Caf%C3%A9&download=1").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"download bytes");
    assert_eq!(
        headers["content-disposition"],
        "attachment; filename=\"cv-?ukasz-zoe-cafe.pdf\"; filename*=UTF-8''cv-%C5%81ukasz-zoe-cafe.pdf"
    );

    let (status, _, body) = request(&root, "/api/cv-pdf?company=Acme").await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        b"No tailored CV file for this offer. On the report, choose Generate tailored CV."
    );
}
