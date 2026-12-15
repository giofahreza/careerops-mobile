use std::{
    fs,
    path::{Path, PathBuf},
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
    code: PathBuf,
    data: PathBuf,
    profile: PathBuf,
}

impl Root {
    fn new() -> Self {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "career-ops-template-catalog-{}-{id}",
            std::process::id()
        ));
        let code = base.join("code-root");
        let data = base.join("data-root");
        let profile = data.join("config/profile.yml");
        fs::create_dir_all(code.join("templates")).unwrap();
        fs::create_dir_all(data.join("data/templates")).unwrap();
        fs::create_dir_all(profile.parent().unwrap()).unwrap();
        Self {
            base,
            code,
            data,
            profile,
        }
    }

    fn write(&self, path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.code.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn write_user_template(&self, name: &str, display_name: &str) -> PathBuf {
        let path = self
            .data
            .join("data/templates")
            .join(format!("cv-template.{name}.html"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!("<!-- career-ops-template\nname: {display_name}\n-->\n"),
        )
        .unwrap();
        path
    }

    fn write_profile(&self, content: &str) {
        fs::write(&self.profile, content).unwrap();
    }

    async fn get(&self, uri: &str, profile: Option<PathBuf>) -> (u16, Value) {
        let app = app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                code_root: self.code.clone(),
                data_root: self.data.clone(),
            }),
            profile,
        );
        let response = app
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
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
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
async fn ac_270_lists_system_and_user_templates_with_profile_defaults() {
    let root = Root::new();
    root.write("templates/cv-template.html", "<html>standard</html>");
    root.write(
        "templates/cv-template.modern.html",
        "<!-- career-ops-template\nname: Shipped Modern\n-->\n",
    );
    root.write(
        "templates/cv-template.i-stanbul.html",
        "<html>localized</html>",
    );
    root.write(
        "templates/ats/cv-template.ats.html",
        "<!-- career-ops-template\nname: ATS Pack\n-->\n",
    );
    root.write("templates/cover-letter-template.html", "<html>cover</html>");
    let user_override = root.write_user_template("modern", "User Modern");
    root.write_user_template("my-one", "My One");
    root.write_profile("cv:\n  template: modern\ncover_letter:\n  template: standard\n");
    let original_profile = fs::read(&root.profile).unwrap();

    let (status, cv) = root.get("/api/templates", Some(root.profile.clone())).await;
    assert_eq!(status, 200);
    assert_eq!(cv["defaultName"], "modern");
    let templates = cv["templates"].as_array().unwrap();
    let names = templates
        .iter()
        .map(|template| template["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["ats", "i-stanbul", "modern", "my-one", "standard"]);
    let modern = templates
        .iter()
        .find(|template| template["name"] == "modern")
        .unwrap();
    assert_eq!(modern["displayName"], "User Modern");
    assert_eq!(modern["layer"], "user");
    assert_eq!(modern["isDefault"], true);
    assert_eq!(
        templates
            .iter()
            .filter(|template| template["name"] == "modern")
            .count(),
        1
    );
    assert_eq!(fs::read(&root.profile).unwrap(), original_profile);
    assert!(user_override.exists());

    root.write_profile("cv:\n  template: İstanbul\n");
    let (status, unicode_default) = root
        .get("/api/templates?kind=cv", Some(root.profile.clone()))
        .await;
    assert_eq!(status, 200);
    assert_eq!(unicode_default["defaultName"], "i-stanbul");

    let (status, cover) = root
        .get("/api/templates?kind=cover", Some(root.profile.clone()))
        .await;
    assert_eq!(status, 200);
    assert_eq!(cover["defaultName"], "standard");
    assert_eq!(cover["templates"].as_array().unwrap().len(), 1);
    assert_eq!(cover["templates"][0]["layer"], "system");

    for profile_text in ["cv:\n  template: missing\n", "cv: [unterminated"] {
        root.write_profile(profile_text);
        let (status, result) = root
            .get("/api/templates?kind=cv", Some(root.profile.clone()))
            .await;
        assert_eq!(status, 200);
        assert_eq!(result["defaultName"], "standard");
        assert_eq!(
            result["templates"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|template| template["isDefault"] == true)
                .count(),
            1
        );
    }

    let missing_profile = root.base.join("missing-profile.yml");
    let (status, no_profile) = root
        .get("/api/templates?kind=cv", Some(missing_profile))
        .await;
    assert_eq!(status, 200);
    assert_eq!(no_profile["defaultName"], "standard");
}

#[tokio::test]
async fn ac_270_rejects_unknown_kind_and_reports_ambiguous_names() {
    let root = Root::new();
    root.write("templates/cv-template.html", "<html>standard</html>");

    let (status, invalid) = root.get("/api/templates?kind=resume", None).await;
    assert_eq!(status, 400);
    assert_eq!(invalid["error"], "kind must be cv or cover");

    root.write("templates/cv-template.conflict.html", "<html>flat</html>");
    root.write(
        "templates/pack/cv-template.conflict.html",
        "<html>pack</html>",
    );
    let (status, conflict) = root.get("/api/templates?kind=cv", None).await;
    assert_eq!(status, 500);
    assert!(
        conflict["error"]
            .as_str()
            .unwrap()
            .contains("claimed by two files")
    );
}
