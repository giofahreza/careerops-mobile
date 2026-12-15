use std::{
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

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-cv-studio-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("reports")).unwrap();
        fs::create_dir_all(path.join("output")).unwrap();
        fs::create_dir_all(path.join("data")).unwrap();
        Self(path)
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn seed_report(&self, report: &str, html: &str) {
        self.write(
            "reports/042-northwind-traders-analyst-2026-03-01.md",
            report,
        );
        self.write("output/cv-northwind-traders.html", html);
        self.write(
            "data/pdf-index.tsv",
            concat!(
                "# report\tpdf\thtml\tformat\tdate\tkind\n",
                "42\toutput/cv-northwind-traders.pdf\toutput/cv-northwind-traders.html\tletter\t2026-03-01\tcv\n"
            ),
        );
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(
    root: &TempRoot,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (u16, axum::http::HeaderMap, Vec<u8>) {
    let response = app_with_data_root(AccessPolicy::default(), root.0.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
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

async fn get(root: &TempRoot, uri: &str) -> (u16, axum::http::HeaderMap, Vec<u8>) {
    request(root, Method::GET, uri, None).await
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn ac_341_cv_studio_get_builds_the_indexed_report_view() {
    let root = TempRoot::new();
    let report = concat!(
        "# Evaluation: Northwind Traders -- Analyst\n\n",
        "## Keywords extracted\n- Rust\n- Kubernetes\n\n",
        "## Result\nReport body.\n"
    );
    let html = concat!(
        "<html><body><div class=\"section\">",
        "<div class=\"section-title\">Work Experience</div>",
        "<div class=\"job\"><div class=\"job-header\">",
        "<span class=\"job-company\">Northwind Traders</span></div>",
        "<ul><li>Built the ledger with Rust</li></ul></div>",
        "</div></body></html>"
    );
    root.seed_report(report, html);
    root.write(
        "cv.md",
        concat!(
            "## Professional Summary\n\n",
            "Experienced Rust engineer.\n\n",
            "## Work Experience\n\n",
            "### Northwind Traders -- Remote\n\n",
            "- Built a reliable ledger in Rust\n",
            "- Mentored the team with Kubernetes\n"
        ),
    );

    let (status, headers, body) = get(&root, "/api/cv-studio/42").await;
    assert_eq!(status, 200);
    assert_eq!(headers["cache-control"], "no-store");
    let value = json_body(&body);
    assert_eq!(value["reportNum"], "042");
    assert_eq!(value["company"], "Northwind Traders");
    assert_eq!(value["file"], "cv-northwind-traders.html");
    assert_eq!(value["tree"]["sections"][0]["kind"], "experience");
    assert_eq!(
        value["tree"]["sections"][0]["items"][0]["label"],
        "Northwind Traders"
    );
    assert_eq!(
        value["tree"]["sections"][0]["items"][0]["bullets"][0]["text"],
        "Built the ledger with Rust"
    );
    assert_eq!(value["doc"]["keywords"], json!(["Rust", "Kubernetes"]));
    let bullet = &value["doc"]["sections"][0]["items"][0]["bullets"][0];
    assert_eq!(bullet["base"], "Built a reliable ledger in Rust");
    assert_eq!(bullet["change"], "edited");
    assert_eq!(value["stale"], false);
    assert_eq!(value["edits"]["sourceHash"].as_str().unwrap().len(), 16);
}

#[tokio::test]
async fn ac_341_cv_studio_follows_tracker_report_links_and_drops_stale_edits() {
    let root = TempRoot::new();
    let html = concat!(
        "<div class=\"section\"><div class=\"section-title\">Experience</div>",
        "<div class=\"job\"><span class=\"job-company\">Northwind Traders</span>",
        "<ul><li>Built the ledger</li></ul></div></div>"
    );
    root.seed_report("# Evaluation: Northwind Traders -- Analyst\n", html);
    root.write(
        "data/applications.md",
        concat!(
            "# Applications Tracker\n\n",
            "| # | Date | Company | Role | Score | Status | PDF | Report | Notes |\n",
            "|---|---|---|---|---|---|---|---|---|\n",
            "| 7 | 2026-03-01 | Northwind Traders | Analyst | - | Applied | - | [42](../reports/042-northwind-traders-analyst-2026-03-01.md) | - |\n"
        ),
    );
    root.write(
        ".career-ops-web/cv-studio/042.json",
        &json!({
            "v": 1,
            "sourceHash": "old-source-hash",
            "pdfExport": { "ok": false, "error": "old render failed" },
            "hidden": ["s0i0"]
        })
        .to_string(),
    );

    let (status, _, body) = get(&root, "/api/cv-studio/7").await;
    assert_eq!(status, 200);
    let value = json_body(&body);
    assert_eq!(value["reportNum"], "042");
    assert_eq!(value["stale"], true);
    assert_eq!(value["edits"]["hidden"], json!([]));
    assert_eq!(value["pdfExport"], Value::Null);
}

#[tokio::test]
async fn ac_341_cv_studio_rejects_non_output_indexed_html_and_unreadable_layouts() {
    let root = TempRoot::new();
    root.write(
        "reports/042-northwind-traders-analyst-2026-03-01.md",
        "# Evaluation: Northwind Traders -- Analyst\n",
    );
    root.write("reports/stolen.html", "<div class=\"section\"></div>");
    root.write(
        "data/pdf-index.tsv",
        "# report\tpdf\thtml\tformat\tdate\tkind\n42\toutput/cv.pdf\treports/stolen.html\tletter\t2026-03-01\tcv\n",
    );
    let (status, _, body) = get(&root, "/api/cv-studio/42").await;
    assert_eq!(status, 404);
    assert_eq!(json_body(&body), json!({"error": "no-tailored-cv"}));

    root.write(
        "data/pdf-index.tsv",
        "# report\tpdf\thtml\tformat\tdate\tkind\n",
    );
    root.write(
        "output/cv-northwind-traders-analyst.html",
        "<html><body>No blocks</body></html>",
    );
    let (status, _, body) = get(&root, "/api/cv-studio/42").await;
    assert_eq!(status, 422);
    assert_eq!(json_body(&body), json!({"error": "unreadable-layout"}));
}

#[tokio::test]
async fn ac_342_cv_studio_keywords_and_autosave_keep_legacy_ordering_and_export_state() {
    let root = TempRoot::new();
    let report = concat!(
        "# Evaluation: Northwind Traders -- Analyst\n\n",
        "## Keywords extracted\n- Rust\n- Kubernetes\n"
    );
    let html = concat!(
        "<div class=\"section\"><div class=\"section-title\">Experience</div>",
        "<div class=\"job\"><span class=\"job-company\">Northwind Traders</span>",
        "<ul><li>Built the ledger with Rust</li></ul></div></div>"
    );
    root.seed_report(report, html);

    let (status, _, body) = request(
        &root,
        Method::POST,
        "/api/cv-studio/42",
        Some(json!({ "op": "keywords", "text": "Rust" })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({ "keywords": ["Rust"] }));

    let (status, _, body) = get(&root, "/api/cv-studio/42").await;
    assert_eq!(status, 200);
    let loaded = json_body(&body);
    let source_hash = loaded["doc"]["sourceHash"].as_str().unwrap();
    let stored = json!({
        "v": 1,
        "sourceHash": source_hash,
        "preset": { "length": "full", "tone": "tailored" },
        "use": {}, "hidden": [], "shown": [], "order": {}, "restored": {},
        "pdfExport": { "ok": false, "error": "older export failure" }
    });
    root.write(".career-ops-web/cv-studio/042.json", &stored.to_string());

    let mut edits = loaded["edits"].clone();
    edits["hidden"] = json!(["s0i0"]);
    let (status, _, body) = request(
        &root,
        Method::PUT,
        "/api/cv-studio/42",
        Some(json!({ "edits": edits, "tab": "studio-test-tab", "rev": 2 })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({ "ok": true }));
    let saved: Value = serde_json::from_slice(
        &fs::read(root.0.join(".career-ops-web/cv-studio/042.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["hidden"], json!(["s0i0"]));
    assert_eq!(saved["pdfExport"]["error"], "older export failure");

    let mut old_edits = saved.clone();
    old_edits["hidden"] = json!([]);
    let (status, _, body) = request(
        &root,
        Method::PUT,
        "/api/cv-studio/42",
        Some(json!({ "edits": old_edits, "tab": "studio-test-tab", "rev": 1 })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body), json!({ "ok": true, "superseded": true }));
    let saved_after_superseded: Value = serde_json::from_slice(
        &fs::read(root.0.join(".career-ops-web/cv-studio/042.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved_after_superseded["hidden"], json!(["s0i0"]));

    let (status, _, body) = request(
        &root,
        Method::PUT,
        "/api/cv-studio/42",
        Some(json!({ "edits": { "v": 1, "sourceHash": "stale" } })),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(json_body(&body), json!({ "error": "stale" }));
}

#[tokio::test]
async fn ac_343_cv_studio_restore_full_pdf_updates_only_the_edited_cv_manifest_row() {
    let root = TempRoot::new();
    let html = concat!(
        "<div class=\"section\"><div class=\"section-title\">Experience</div>",
        "<div class=\"job\"><span class=\"job-company\">Northwind Traders</span>",
        "<ul><li>Built the ledger</li></ul></div></div>"
    );
    root.seed_report("# Evaluation: Northwind Traders -- Analyst\n", html);
    root.write("output/cv-full.pdf", "%PDF full CV");
    root.write("output/cv-full.html", html);
    root.write("output/cv-full-edited.pdf", "%PDF edited CV");
    root.write("output/cv-full-edited.html", html);
    root.write(
        "data/pdf-index.tsv",
        concat!(
            "# report\tpdf\thtml\tformat\tdate\tkind\n",
            "042\toutput/cv-full-edited.pdf\toutput/cv-full-edited.html\tletter\t2026-03-01\tcv\n",
            "42\toutput/cover-edited.pdf\toutput/cover-edited.html\tletter\t2026-03-01\tcover\n"
        ),
    );

    let (status, _, body) = request(
        &root,
        Method::POST,
        "/api/cv-studio/42",
        Some(json!({ "op": "restore-full-pdf" })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&body),
        json!({ "restored": true, "pdfRel": "output/cv-full.pdf" })
    );
    assert_eq!(
        fs::read_to_string(root.0.join("data/pdf-index.tsv")).unwrap(),
        concat!(
            "# report\tpdf\thtml\tformat\tdate\tkind\n",
            "042\toutput/cv-full.pdf\toutput/cv-full.html\tletter\t2026-03-01\tcv\n",
            "42\toutput/cover-edited.pdf\toutput/cover-edited.html\tletter\t2026-03-01\tcover\n"
        )
    );
}
