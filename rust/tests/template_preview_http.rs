use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{body::Body, http::Request};
use career_ops_server::{
    app_with_roots_and_profile_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::Value;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct Root {
    base: PathBuf,
    data: PathBuf,
    profile: PathBuf,
    user_templates: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-template-preview-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let profile = data.join("config/profile.yml");
        let user_templates = data.join("data/templates");
        fs::create_dir_all(&user_templates).unwrap();
        fs::create_dir_all(profile.parent().unwrap()).unwrap();
        fs::write(
            &profile,
            "candidate:\n  name: Real Candidate Secret\ncv:\n  template: modern\n",
        )
        .unwrap();
        Self {
            base,
            data,
            profile,
            user_templates,
        }
    }

    fn code_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("career-ops-1.41.0")
    }

    fn write_user_template(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.user_templates.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    async fn get(&self, uri: &str) -> (u16, String, String, String, String) {
        let app = app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: Self::code_root(),
                data_root: self.data.clone(),
            }),
            Some(self.profile.clone()),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .header("host", "127.0.0.1:3000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let cache_control = response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let csp = response
            .headers()
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            content_type,
            cache_control,
            csp,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[tokio::test]
async fn ac_276_renders_fictional_cv_and_cover_samples_with_sandbox_headers() {
    let root = Root::new();
    let (status, content_type, cache, csp, cv) =
        root.get("/api/templates/preview?name=modern").await;
    assert_eq!(status, 200);
    assert_eq!(content_type, "text/html; charset=utf-8");
    assert_eq!(cache, "no-store");
    assert_eq!(
        csp,
        "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:"
    );
    assert!(cv.contains("Jordan Rivera"));
    assert!(cv.contains("Harbor &amp; Pine Labs"));
    assert!(cv.contains("jordan.rivera@example.com"));
    assert!(!cv.contains("Real Candidate Secret"));
    assert!(cv.contains("http-equiv=\"Content-Security-Policy\""));
    assert!(!cv.contains("{{NAME}}"));
    assert!(!cv.contains("{{EXPERIENCE}}"));

    let (status, _, _, _, _) = root
        .get("/api/templates/preview?name=modern&name=missing&kind=cv&kind=resume")
        .await;
    assert_eq!(status, 200);

    let (status, content_type, cache, csp, cover) = root
        .get("/api/templates/preview?kind=cover&name=standard")
        .await;
    assert_eq!(status, 200);
    assert_eq!(content_type, "text/html; charset=utf-8");
    assert_eq!(cache, "no-store");
    assert_eq!(
        csp,
        "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:"
    );
    assert!(cover.contains("Jordan Rivera"));
    assert!(cover.contains("Head of Operations"));
    assert!(cover.contains("Northwind Example Co."));
    assert!(!cover.contains("Real Candidate Secret"));
    assert!(cover.contains("http-equiv=\"Content-Security-Policy\""));
}

#[tokio::test]
async fn ac_276_renders_every_listed_cv_template() {
    let root = Root::new();
    let (status, _, _, _, catalog) = root.get("/api/templates").await;
    assert_eq!(status, 200);
    let catalog: Value = serde_json::from_str(&catalog).unwrap();
    let templates = catalog["templates"].as_array().unwrap();
    assert!(templates.len() >= 7);

    for template in templates {
        let name = template["name"].as_str().unwrap();
        let uri = format!("/api/templates/preview?name={name}");
        let (status, _, _, _, html) = root.get(&uri).await;
        assert_eq!(status, 200, "template={name}; response={html}");
        assert!(html.contains("Jordan Rivera"), "template={name}");
        assert!(
            !html.contains("{{"),
            "template={name}; unresolved token in output"
        );
    }
}

#[tokio::test]
async fn ac_276_rejects_unknown_and_unselectable_templates() {
    let root = Root::new();
    let (status, _, _, _, body) = root
        .get("/api/templates/preview?kind=resume&name=standard")
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["error"],
        "kind must be cv or cover"
    );

    for uri in [
        "/api/templates/preview",
        "/api/templates/preview?name=does-not-exist",
    ] {
        let (status, _, _, _, body) = root.get(uri).await;
        assert_eq!(status, 404, "uri={uri}; body={body}");
        assert!(serde_json::from_str::<Value>(&body).unwrap()["error"].is_string());
    }

    root.write_user_template(
        "cv-template.broken.html",
        "<!doctype html><html><body>{{NAME}}</body></html>",
    );
    let (status, _, _, _, body) = root.get("/api/templates/preview?name=broken").await;
    assert_eq!(status, 404);
    assert!(
        serde_json::from_str::<Value>(&body).unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("missing required placeholders")
    );
}

#[tokio::test]
async fn ac_276_reports_render_failures() {
    let root = Root::new();
    root.write_user_template(
        "broken-pack/cv-template.broken-pack.html",
        "<!-- career-ops-template\nname: Broken Pack\nsections: experience\n-->\n<!doctype html><html><body>{{NAME}} {{EXPERIENCE}} {{EDUCATION}}</body></html>",
    );
    root.write_user_template(
        "broken-pack/sections/experience.html",
        "<div>{{COMPANY}}</div>",
    );

    let (status, _, _, _, body) = root.get("/api/templates/preview?name=broken-pack").await;
    assert_eq!(status, 500, "{body}");
    assert!(
        serde_json::from_str::<Value>(&body).unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("missing <!--ENTRY-->")
    );
}
