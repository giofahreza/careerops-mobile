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
            "career-ops-cover-pdf-{}-{}",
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
async fn ac_132_company_lookup_serves_newest_contained_cover() {
    let root = TempRoot::new();
    root.prepare();
    let older = root.write("output/acme-vp-marketing-cover.pdf", b"older cover");
    set_mtime(&older, 1_000);
    let newer = root.write("output/acme-head-growth-cover.pdf", b"newer cover");
    set_mtime(&newer, 2_000);
    root.write("output/cv-jane-acme-cover-letter-writer.pdf", b"cv");
    root.write("output/acme-marketing-cover.ats.pdf", b"ats");
    root.write("output/acme-vp-marketing-cover.overflow-2.pdf", b"overflow");
    root.write("output/acmecorp-engineer-cover.pdf", b"other company");

    let internal = root.write("output/internal-source.pdf", b"internal cover");
    let internal_alias = root.0.join("output/acme-migration-cover.pdf");
    if symlink(&internal, &internal_alias) {
        set_mtime(&internal, 3_000);
    }

    let external = root.write("external/acme-cover.pdf", b"external cover");
    let external_alias = root.0.join("output/acme-external-cover.pdf");
    if symlink(&external, &external_alias) {
        set_mtime(&external, 4_000);
    }

    root.manifest("");
    let (status, headers, body) = request(&root, "/api/cover-pdf?company=Acme").await;
    assert_eq!(status, 200);
    if internal_alias.exists() {
        assert_eq!(body, b"internal cover");
        assert_eq!(
            headers["content-disposition"],
            "inline; filename=\"acme-migration-cover.pdf\"; filename*=UTF-8''acme-migration-cover.pdf"
        );
    } else {
        assert_eq!(body, b"newer cover");
    }
    assert_eq!(headers["content-type"], "application/pdf");
    assert_eq!(headers["cache-control"], "no-store");
}

#[tokio::test]
async fn ac_133_application_prefers_its_indexed_cover_and_rejects_bad_index() {
    let root = TempRoot::new();
    root.prepare();
    root.write(
        "data/applications.md",
        concat!(
            "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n",
            "|---|---|---|---|---|---|---|---|---|\n",
            "| 309 | 2026-01-01 | Acme | VP Marketing | 4/5 | Applied | - | [018](../reports/018-acme-2026-01-01.md) | - |\n",
        )
        .as_bytes(),
    );
    root.write("reports/018-acme-2026-01-01.md", b"report");
    root.write("output/indexed-cv.pdf", b"indexed cv");
    root.write("output/custom-cover-name.pdf", b"indexed cover");
    root.write("output/acme-vp-marketing-cover.pdf", b"filename fallback");
    root.manifest(concat!(
        "018\toutput/indexed-cv.pdf\t\tletter\t2026-01-01\tcv\n",
        "018\toutput/custom-cover-name.pdf\t\tletter\t2026-01-01\tcover\n",
    ));

    let (status, headers, body) =
        request(&root, "/api/cover-pdf?application=309&company=Wrong").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"indexed cover");
    assert_eq!(headers["cache-control"], "no-store");

    root.manifest("018\toutput/indexed-cv.pdf\t\tletter\t2026-01-01\tcv\n");
    let (status, _, body) = request(&root, "/api/cover-pdf?application=309").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"filename fallback");

    root.manifest("018\t../reports/018-acme-2026-01-01.md\t\tletter\t2026-01-01\tcover\n");
    let (status, _, body) = request(&root, "/api/cover-pdf?application=309").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"no tailored cover letter found for this offer");
}

#[tokio::test]
async fn ac_134_application_fallback_keeps_report_and_role_identity() {
    let root = TempRoot::new();
    root.prepare();
    root.write(
        "data/applications.md",
        concat!(
            "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n",
            "|---|---|---|---|---|---|---|---|---|\n",
            "| 12 | 2026-01-01 | Acme | Senior Director of Product Marketing | 4/5 | Applied | - | [012](../reports/012-acme-2026-01-01.md) | - |\n",
            "| 40 | 2026-01-02 | Acme | Head of Growth | 4/5 | Applied | - | [040](../reports/040-acme-2026-01-02.md) | - |\n",
        )
        .as_bytes(),
    );
    root.write("reports/012-acme-2026-01-01.md", b"report 12");
    root.write("reports/040-acme-2026-01-02.md", b"report 40");
    let own_role = root.write(
        "output/acme-senior-director-of-product-mar-cover.pdf",
        b"report 12 role cover",
    );
    set_mtime(&own_role, 1_000);
    let other_role = root.write("output/acme-head-of-growth-cover.pdf", b"report 40 cover");
    set_mtime(&other_role, 5_000);
    root.manifest("");

    let (status, _, body) = request(&root, "/api/cover-pdf?application=12").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"report 12 role cover");

    let standard = root.write(
        "output/012-acme-cover-avery-quinn-2026-01-03.pdf",
        b"standard report cover",
    );
    set_mtime(&standard, 6_000);
    let (status, _, body) = request(&root, "/api/cover-pdf?application=12").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"standard report cover");
}

#[tokio::test]
async fn ac_135_invalid_and_missing_cover_selections_match_legacy() {
    let root = TempRoot::new();
    root.prepare();
    root.write("output/acme-engineer-cover.pdf", b"cover");
    root.manifest("");

    let (status, _, body) = request(&root, "/api/cover-pdf").await;
    assert_eq!(status, 400);
    assert_eq!(body, b"company required");

    let (status, _, body) = request(&root, "/api/cover-pdf?company=%21%21%21").await;
    assert_eq!(status, 400);
    assert_eq!(body, b"company required");

    let (status, _, body) = request(&root, "/api/cover-pdf?company=Unknown").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"no tailored cover letter found for this offer");

    let (status, _, body) = request(&root, "/api/cover-pdf?application=99&company=Acme").await;
    assert_eq!(status, 404);
    assert_eq!(body, b"no tailored cover letter found for this offer");
}
