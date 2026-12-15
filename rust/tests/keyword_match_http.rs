use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::to_bytes, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    base: PathBuf,
    data: PathBuf,
    code: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-keyword-match-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> axum::Router {
        app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
        )
    }

    fn write(&self, relative: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.data.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn report(&self, id: u64, content: &str) {
        self.write(format!("reports/{id}-role.md"), content);
    }

    async fn get(&self, uri: &str) -> (u16, Value) {
        let response = self
            .app()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "127.0.0.1:3000")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, body: Value) -> (u16, Value) {
        self.post_raw(body.to_string().into_bytes()).await
    }

    async fn post_raw(&self, body: impl AsRef<[u8]>) -> (u16, Value) {
        let response = self
            .app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/keyword-match")
                    .header("host", "127.0.0.1:3000")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.as_ref().to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[tokio::test]
async fn ac_253_scores_report_keywords_and_returns_review_terms() {
    let root = Root::new();
    root.report(
        7,
        "## Keywords extracted\n- JavaScript, PostgreSQL, Java\n\n## Notes\nNo more keywords here.\n",
    );
    root.write(
        "cv.md",
        "# Skills\n- JavaScript, PostgreSQL, AWS\n\n# Experience\nBuilt web applications.\n",
    );

    let (status, body) = root.get("/api/keyword-match?report=7").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["available"], true);
    assert_eq!(body["reason"], Value::Null);
    assert_eq!(body["result"]["keywordSource"], "report");
    assert_eq!(body["result"]["total"], 3);
    assert_eq!(body["result"]["presentCount"], 2);
    assert_eq!(body["result"]["coveragePct"], 67);
    assert_eq!(
        body["result"]["present"],
        json!(["JavaScript", "PostgreSQL"])
    );
    assert_eq!(body["result"]["missing"], json!(["Java"]));
    assert_eq!(body["result"]["cvTermsNotInJd"], json!(["AWS"]));
}

#[tokio::test]
async fn ac_254_reads_localized_keyword_headings_and_lists() {
    let root = Root::new();
    root.report(
        8,
        "## Kata kunci terekstraksi (3)\n1、SQL · Node.js, `Kubernetes`.\n\n## Notes\n- Java must not leak into this section.\n",
    );
    root.write("cv.md", "SQL, Node.js, Kubernetes, JavaScript");

    let (status, body) = root.get("/api/keyword-match?report=8").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["available"], true);
    assert_eq!(body["result"]["keywordSource"], "report");
    assert_eq!(body["result"]["total"], 3);
    assert_eq!(body["result"]["presentCount"], 3);
    assert_eq!(body["result"]["missing"], json!([]));
}

#[tokio::test]
async fn ac_254_falls_back_to_archived_jd_and_reports_no_keywords() {
    let root = Root::new();
    root.report(
        9,
        "# Report\n\n## Job Description (archived verbatim)\n## Requirements\nPython, Docker and JavaScript are required.\n\n## Decision\nHire.\n",
    );
    root.write("cv.md", "Python and Docker.");

    let (status, body) = root.get("/api/keyword-match?report=9").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["available"], true);
    assert_eq!(body["result"]["keywordSource"], "archived-jd");
    assert_eq!(body["result"]["present"], json!(["Docker", "Python"]));
    assert_eq!(body["result"]["missing"], json!(["JavaScript"]));

    root.report(
        10,
        "# Report\n\n## Job Description (archived verbatim)\nA pleasant and collaborative team.\n\n## Decision\nNo skills.\n",
    );
    let (status, no_keywords) = root.get("/api/keyword-match?report=10").await;
    assert_eq!(status, 200, "{no_keywords}");
    assert_eq!(no_keywords["available"], false);
    assert_eq!(no_keywords["reason"], "no-keywords");
    assert_eq!(no_keywords["result"], Value::Null);
}

#[tokio::test]
async fn ac_255_prefers_contained_tailored_html_and_falls_back_to_base_cv() {
    let root = Root::new();
    root.report(11, "## Keywords extracted\n- Python\n");
    root.write("cv.md", "Python is present in the base CV.");
    root.write("data/applications.md", "# Applications\n");
    root.write(
        "data/pdf-index.tsv",
        "# report\tpdf\thtml\tformat\tdate\n11\toutput/tailored.pdf\toutput/ignored-index.html\tletter\t2026-01-01\n",
    );
    root.write("output/tailored.pdf", b"not a real PDF");
    root.write(
        "output/tailored.html",
        "<html><body><h1>Skills</h1><p>JavaScript, HTML</p><script>Python</script></body></html>",
    );

    let (status, tailored) = root.get("/api/keyword-match?report=11").await;
    assert_eq!(status, 200, "{tailored}");
    assert_eq!(tailored["result"]["present"], json!([]));
    assert_eq!(tailored["result"]["missing"], json!(["Python"]));
    assert_eq!(
        tailored["result"]["cvTermsNotInJd"],
        json!(["JavaScript", "HTML"])
    );

    root.write(
        "data/pdf-index.tsv",
        "# report\tpdf\thtml\tformat\tdate\n11\t../../outside.pdf\toutput/ignored-index.html\tletter\t2026-01-01\n",
    );
    let (status, fallback) = root.get("/api/keyword-match?report=11").await;
    assert_eq!(status, 200, "{fallback}");
    assert_eq!(fallback["result"]["present"], json!(["Python"]));
    assert_eq!(fallback["result"]["coveragePct"], 100);
}

#[tokio::test]
async fn ac_256_preserves_unavailable_and_failure_shapes() {
    let root = Root::new();
    let (status, missing_id) = root.get("/api/keyword-match").await;
    assert_eq!(status, 200, "{missing_id}");
    assert_eq!(
        missing_id,
        json!({"available":false,"reason":"no-report","result":null})
    );

    root.report(12, "## Keywords extracted\n- SQL\n");
    let (status, missing_cv) = root.get("/api/keyword-match?report=12").await;
    assert_eq!(status, 200, "{missing_cv}");
    assert_eq!(missing_cv["available"], false);
    assert_eq!(missing_cv["reason"], "failed");
    assert_eq!(missing_cv["result"], Value::Null);

    let (status, invalid) = root.get("/api/keyword-match?report=not-a-number").await;
    assert_eq!(status, 200, "{invalid}");
    assert_eq!(invalid["reason"], "no-report");
}

#[tokio::test]
async fn ac_257_scores_pasted_jd_text_with_optional_cv_override() {
    let root = Root::new();
    let jd_text = format!(
        "Experience with Python, Kubernetes, and PostgreSQL. {}",
        "This role partners across teams to plan work and deliver reliable outcomes. ".repeat(5)
    );

    let (status, body) = root
        .post(json!({
            "jdText": jd_text,
            "cv": {
                "format": "html",
                "text": "<h1>Skills</h1><p>Python, AWS</p>"
            }
        }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["available"], true);
    assert_eq!(body["reason"], Value::Null);
    assert_eq!(body["result"]["keywordSource"], "jd-text");
    assert_eq!(body["result"]["total"], 3);
    assert_eq!(body["result"]["present"], json!(["Python"]));
    assert_eq!(
        body["result"]["missing"],
        json!(["Kubernetes", "PostgreSQL"])
    );
    assert_eq!(body["result"]["cvTermsNotInJd"], json!(["AWS"]));
    assert!(!root.data.join("cv.md").exists());
}

#[tokio::test]
async fn ac_257_rejects_missing_mixed_and_insufficient_sources() {
    let root = Root::new();

    let (status, malformed) = root.post_raw(b"not-json").await;
    assert_eq!(status, 400, "{malformed}");
    assert_eq!(malformed["reason"], "invalid-input");

    let (status, missing) = root.post(json!({})).await;
    assert_eq!(status, 400, "{missing}");
    assert_eq!(missing["reason"], "invalid-input");

    let (status, mixed) = root
        .post(json!({
            "url": "https://boards.greenhouse.io/acme/jobs/123",
            "jdText": "A pasted job description."
        }))
        .await;
    assert_eq!(status, 400, "{mixed}");
    assert_eq!(mixed["reason"], "invalid-input");

    let (status, thin) = root.post(json!({"jdText": "Python and SQL"})).await;
    assert_eq!(status, 200, "{thin}");
    assert_eq!(thin["available"], false);
    assert_eq!(thin["reason"], "insufficient");
    assert_eq!(thin["result"], Value::Null);

    let (status, closed) = root
        .post(json!({"jdText": "This job is no longer available."}))
        .await;
    assert_eq!(status, 200, "{closed}");
    assert_eq!(closed["available"], false);
    assert_eq!(closed["reason"], "unavailable");

    let (status, live_copy) = root
        .post(json!({"jdText": "This role is closed-loop control of the platform."}))
        .await;
    assert_eq!(status, 200, "{live_copy}");
    assert_eq!(live_copy["available"], false);
    assert_eq!(live_copy["reason"], "insufficient");

    for (text, expected) in [
        ("Cette offre n’est plus disponible.", "unavailable"),
        ("Applications closed? Find another opening.", "insufficient"),
        (
            "The job application form has been filled out.",
            "insufficient",
        ),
    ] {
        let (status, body) = root.post(json!({"jdText": text})).await;
        assert_eq!(status, 200, "{text}: {body}");
        assert_eq!(body["reason"], expected, "{text}: {body}");
    }

    let (status, bad_cv) = root
        .post(json!({
            "jdText": "Python and SQL",
            "cv": {"format": "pdf", "text": "Python"}
        }))
        .await;
    assert_eq!(status, 400, "{bad_cv}");
    assert_eq!(bad_cv["reason"], "invalid-input");

    let no_skills = format!(
        "A supportive, collaborative team with a flexible working environment. {}",
        "The role focuses on planning, communication, and shared outcomes. ".repeat(5)
    );
    let (status, no_keywords) = root.post(json!({"jdText": no_skills})).await;
    assert_eq!(status, 200, "{no_keywords}");
    assert_eq!(no_keywords["reason"], "no-keywords");

    let oversized = format!("{{\"jdText\":\"{}\"}}", "x".repeat(1024 * 1024));
    let (status, too_large) = root.post_raw(oversized).await;
    assert_eq!(status, 413, "{too_large}");
    assert_eq!(too_large["reason"], "invalid-input");
}

#[tokio::test]
async fn ac_258_refuses_unsupported_and_private_urls_without_fetching() {
    let root = Root::new();
    for url in [
        "https://example.com/jobs/123",
        "https://127.0.0.1/jobs/123",
        "https://boards.greenhouse.io.evil.example/acme/jobs/123",
    ] {
        let (status, body) = root.post(json!({"url": url})).await;
        assert_eq!(status, 200, "{url}: {body}");
        assert_eq!(body["available"], false, "{url}: {body}");
        assert_eq!(body["reason"], "fetch-miss", "{url}: {body}");
        assert_eq!(body["result"], Value::Null, "{url}: {body}");
    }
}
