use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::{Method, Request},
};
use career_ops_server::{
    app_with_roots_and_profile_override, data_root::DataRoots, origin_guard::AccessPolicy,
};
use serde_json::{Value, json};
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-personalization-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn modes(&self) -> PathBuf {
        self.0.join("modes")
    }

    fn profile(&self) -> PathBuf {
        self.modes().join("_profile.md")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn app_for(data_root: &TempRoot, code_root: &TempRoot) -> axum::Router {
    app_with_roots_and_profile_override(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: code_root.0.clone(),
            data_root: data_root.0.clone(),
        }),
        None,
    )
}

async fn request(
    data_root: &TempRoot,
    code_root: &TempRoot,
    method: Method,
    uri: &str,
    body: Option<&str>,
) -> (u16, Vec<u8>) {
    let response = app_for(data_root, code_root)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_owned())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn get(data_root: &TempRoot, code_root: &TempRoot) -> (u16, Vec<u8>) {
    request(
        data_root,
        code_root,
        Method::GET,
        "/api/personalization",
        None,
    )
    .await
}

async fn post(
    data_root: &TempRoot,
    code_root: &TempRoot,
    uri: &str,
    body: &Value,
) -> (u16, Vec<u8>) {
    request(
        data_root,
        code_root,
        Method::POST,
        uri,
        Some(&body.to_string()),
    )
    .await
}

fn json_body(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

fn shipped_code_root() -> TempRoot {
    let root = TempRoot::new();
    let shipped_template = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../career-ops-1.41.0/modes/_profile.template.md");
    let target_template = root.0.join("modes/_profile.template.md");
    fs::create_dir_all(target_template.parent().unwrap()).unwrap();
    fs::copy(shipped_template, target_template).unwrap();
    root
}

#[tokio::test]
async fn ac_038_reports_section_state_from_the_code_template() {
    let data = TempRoot::new();
    let code = shipped_code_root();

    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    let report = json_body(&body);
    assert_eq!(report["exists"], false);
    let sections = report["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 9);
    assert!(sections.iter().all(|section| section["state"] == "missing"));

    fs::create_dir_all(data.modes()).unwrap();
    let template = fs::read(code.0.join("modes/_profile.template.md")).unwrap();
    fs::write(data.profile(), &template).unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    let report = json_body(&body);
    assert_eq!(report["exists"], true);
    assert!(
        report["sections"]
            .as_array()
            .unwrap()
            .iter()
            .all(|section| section["state"] == "template")
    );

    fs::write(
        data.profile(),
        String::from_utf8(template).unwrap().replace(
            "Use the candidate's exit story from `config/profile.yml` to frame ALL content:",
            "A user-authored exit story.",
        ),
    )
    .unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    let state = json_body(&body)["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|section| section["id"] == "exitNarrative")
        .unwrap()["state"]
        .clone();
    assert_eq!(state, "filled");

    let bad_bytes = b"## Your Exit Narrative\n\ncaf\xe9\n";
    fs::write(data.profile(), bad_bytes).unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 409);
    assert_eq!(json_body(&body)["code"], "PROFILE_PARSE_UNSURE");
    assert_eq!(fs::read(data.profile()).unwrap(), bad_bytes);
}

#[tokio::test]
async fn ac_039_coerces_supported_fields_and_rejects_empty_patches() {
    let data = TempRoot::new();
    let code = shipped_code_root();
    fs::create_dir_all(data.modes()).unwrap();

    for raw in ["{", "null", "[]", "42", "\"text\""] {
        let (status, body) = request(
            &data,
            &code,
            Method::POST,
            "/api/personalization",
            Some(raw),
        )
        .await;
        assert_eq!(status, 400, "{raw}");
        assert_eq!(json_body(&body), json!({"error":"bad json"}));
        assert!(!data.profile().exists());
    }

    for body in [
        json!({}),
        json!({"unknown":"ignored"}),
        json!({"exitNarrative":"  "}),
        json!({"portfolio":{"url":"javascript:bad"}}),
    ] {
        let (status, response) = post(&data, &code, "/api/personalization", &body).await;
        assert_eq!(status, 400);
        assert_eq!(json_body(&response), json!({"error":"nothing to write"}));
        assert!(!data.profile().exists());
    }

    let patch = json!({
        "targetRoles": [
            {"archetype":"  AI | Platform\nEngineer ", "axes":" training ", "buys":" ships | outcomes "},
            {"axes":"dropped because there is no archetype"},
            "junk"
        ],
        "adaptiveFraming": [{"role":"Staff Engineer", "emphasize":"systems", "proof":"cv.md"}],
        "naturalLevel": [{"stage":"Seed / Series A", "title":"Founding Lead", "why":"built 0 to 1"}],
        "exitNarrative":"  From research to product.  ",
        "crossCuttingAdvantage":"  Builder with evidence. ",
        "portfolio":{"url":"https://example.invalid/demo", "description":"Demo", "whenToShare":"When asked"},
        "compTargets":"  120k base  ",
        "negotiationScripts":[" \"I would need 140k.\" ", 3, "equity matters"],
        "locationPolicy":["  Remote-first  ", "EU time zones"],
        "dryRun":true,
        "ignored":"field"
    });
    let (status, response) = post(&data, &code, "/api/personalization", &patch).await;
    assert_eq!(status, 200);
    let reply = json_body(&response);
    assert_eq!(reply["dryRun"], true);
    assert_eq!(reply["ok"], true);
    assert_eq!(
        reply["sections"],
        json!([
            "targetRoles",
            "adaptiveFraming",
            "naturalLevel",
            "exitNarrative",
            "crossCuttingAdvantage",
            "portfolio",
            "compTargets",
            "negotiationScripts",
            "locationPolicy"
        ])
    );
    let preview = reply["preview"].as_str().unwrap();
    assert!(preview.contains("| **AI / Platform Engineer** | training | ships / outcomes |"));
    assert!(preview.contains("| Staff Engineer | systems | cv.md |"));
    assert!(preview.contains("| Seed / Series A | Founding Lead | built 0 to 1 |"));
    assert!(preview.contains("From research to product."));
    assert!(preview.contains("- url: https://example.invalid/demo"));
    assert!(preview.contains("> \"I would need 140k.\""));
    assert!(preview.contains("- Remote-first"));
    assert!(!data.profile().exists(), "dry run must not create the file");

    let oversized = json!({
        "targetRoles": (0..10).map(|i| json!({"archetype":format!("role-{i}")})).collect::<Vec<_>>(),
        "adaptiveFraming": (0..10).map(|i| json!({"role":format!("frame-{i}"),"emphasize":"proof"})).collect::<Vec<_>>(),
        "naturalLevel": (0..8).map(|i| json!({"stage":format!("stage-{i}"),"title":"title"})).collect::<Vec<_>>(),
        "exitNarrative": "x".repeat(1201),
        "crossCuttingAdvantage": "y".repeat(601),
        "compTargets": "z".repeat(801),
        "negotiationScripts": (0..8).map(|i| format!("script-{i}")).collect::<Vec<_>>(),
        "locationPolicy": (0..10).map(|i| format!("place-{i}")).collect::<Vec<_>>(),
        "dryRun": true
    });
    let (status, response) = post(&data, &code, "/api/personalization", &oversized).await;
    assert_eq!(status, 200);
    let preview = json_body(&response)["preview"].as_str().unwrap().to_owned();
    assert_eq!(preview.matches("| **role-").count(), 8);
    assert_eq!(preview.matches("| frame-").count(), 8);
    assert_eq!(preview.matches("| stage-").count(), 6);
    assert!(preview.contains(&"x".repeat(1200)));
    assert!(!preview.contains(&"x".repeat(1201)));
    assert!(preview.contains(&"y".repeat(600)));
    assert!(!preview.contains(&"y".repeat(601)));
    assert!(preview.contains(&"z".repeat(800)));
    assert!(!preview.contains(&"z".repeat(801)));
    assert_eq!(preview.matches("> \"script-").count(), 6);
    assert_eq!(preview.matches("- place-").count(), 8);
}

#[tokio::test]
async fn ac_040_merges_sections_dry_runs_and_backs_up() {
    let data = TempRoot::new();
    let code = shipped_code_root();
    fs::create_dir_all(data.modes()).unwrap();
    let source = concat!(
        "# User profile\r\n\r\n",
        "intro with hand spacing   \r\n\r\n",
        "## Your Exit Narrative\r\n\r\nold story\r\nsecond line\r\n\r\n",
        "## Hand Written\r\n\r\nKeep this section.\r\n\r\n",
        "## Notes from the web assistant\r\n<!-- co-web-notes:start -->\r\n- prefers remote\r\n<!-- co-web-notes:end -->\r\n"
    );
    fs::write(data.profile(), source).unwrap();
    let patch =
        json!({"exitNarrative":"A new story.", "locationPolicy":["Remote-first", "NL only"]});

    let (status, response) = post(&data, &code, "/api/personalization?dryRun=1", &patch).await;
    assert_eq!(status, 200);
    let preview = json_body(&response);
    assert_eq!(preview["dryRun"], true);
    assert!(
        preview["preview"]
            .as_str()
            .unwrap()
            .contains("A new story.")
    );
    assert!(
        preview["preview"]
            .as_str()
            .unwrap()
            .contains("## Your Location Policy")
    );
    assert!(
        preview["preview"]
            .as_str()
            .unwrap()
            .find("## Your Location Policy")
            .unwrap()
            < preview["preview"]
                .as_str()
                .unwrap()
                .find("## Notes from the web assistant")
                .unwrap()
    );
    assert_eq!(fs::read(data.profile()).unwrap(), source.as_bytes());
    assert_eq!(fs::read_dir(data.modes()).unwrap().count(), 1);

    let (status, response) = post(&data, &code, "/api/personalization", &patch).await;
    assert_eq!(status, 200);
    let reply = json_body(&response);
    assert_eq!(
        reply["sections"],
        json!(["exitNarrative", "locationPolicy"])
    );
    assert_eq!(
        reply["labels"],
        json!(["Exit Narrative", "Location Policy"])
    );
    let saved = fs::read_to_string(data.profile()).unwrap();
    assert!(saved.starts_with("# User profile\r\n\r\nintro with hand spacing   \r\n\r\n"));
    assert!(saved.contains("## Your Exit Narrative\r\n\r\nA new story.\r\n\r\n"));
    assert!(saved.contains("## Hand Written\r\n\r\nKeep this section.\r\n\r\n"));
    assert!(saved.contains("## Notes from the web assistant\r\n<!-- co-web-notes:start -->\r\n- prefers remote\r\n<!-- co-web-notes:end -->\r\n"));
    assert!(!saved.contains("second line"));
    let backups = fs::read_dir(data.modes())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("_profile.md.bak-")
        })
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read(backups[0].path()).unwrap(), source.as_bytes());

    let no_final_newline = TempRoot::new();
    fs::create_dir_all(no_final_newline.modes()).unwrap();
    let original = b"## Your Location Policy\n\n- old";
    fs::write(no_final_newline.profile(), original).unwrap();
    let (status, response) = post(
        &no_final_newline,
        &code,
        "/api/personalization",
        &json!({"locationPolicy":["new"]}),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&response));
    assert_eq!(
        fs::read(no_final_newline.profile()).unwrap(),
        b"## Your Location Policy\n\n- new"
    );

    let empty_final_section = TempRoot::new();
    fs::create_dir_all(empty_final_section.modes()).unwrap();
    fs::write(empty_final_section.profile(), "## Your Exit Narrative").unwrap();
    let (status, response) = post(
        &empty_final_section,
        &code,
        "/api/personalization",
        &json!({"exitNarrative":"story", "locationPolicy":["Remote"]}),
    )
    .await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&response));
    let saved = fs::read_to_string(empty_final_section.profile()).unwrap();
    assert!(saved.contains("## Your Exit Narrative\n\nstory\n\n## Your Location Policy"));
    assert!(saved.ends_with("## Your Location Policy\n\n- Remote\n"));
}

#[tokio::test]
async fn ac_041_refuses_uncertain_profile_splices() {
    let code = shipped_code_root();
    let bad_sources = [
        "## Your Exit Narrative\n\nfirst\n\n## Your Exit Narrative\n\nsecond\n",
        "## Your Exit Narrative\n\nstory\n\n<!--\n## Your Comp Targets\n-- >\n",
        "## Your Exit Narrative\n\nstory <!-- never closes\n",
        "## Your Exit Narrative\n\n```\nnever closes\n",
        "## Your Exit Narrative\n\n<!-- co-web-notes:start -->\n- note\n<!-- co-web-notes:end -->\n",
    ];
    for source in bad_sources {
        let data = TempRoot::new();
        fs::create_dir_all(data.modes()).unwrap();
        fs::write(data.profile(), source).unwrap();
        let (status, response) = post(
            &data,
            &code,
            "/api/personalization",
            &json!({"exitNarrative":"replacement"}),
        )
        .await;
        assert_eq!(status, 409, "{source}");
        let reply = json_body(&response);
        assert_eq!(reply["code"], "PROFILE_PARSE_UNSURE");
        assert!(
            reply["error"]
                .as_str()
                .unwrap()
                .starts_with("modes/_profile.md was left untouched:")
        );
        assert_eq!(fs::read(data.profile()).unwrap(), source.as_bytes());
        assert_eq!(fs::read_dir(data.modes()).unwrap().count(), 1);
    }

    for body in [
        json!({"exitNarrative":"```"}),
        json!({"exitNarrative":"<!-- open"}),
    ] {
        let data = TempRoot::new();
        fs::create_dir_all(data.modes()).unwrap();
        let source = "## Your Exit Narrative\n\nold\n";
        fs::write(data.profile(), source).unwrap();
        let (status, response) = post(&data, &code, "/api/personalization", &body).await;
        assert_eq!(status, 409);
        assert_eq!(json_body(&response)["code"], "PROFILE_PARSE_UNSURE");
        assert_eq!(fs::read(data.profile()).unwrap(), source.as_bytes());
    }
}

#[tokio::test]
async fn ac_042_seeds_from_code_root_and_protects_bad_utf8() {
    let data = TempRoot::new();
    let code = shipped_code_root();
    fs::create_dir_all(data.modes()).unwrap();
    let template = fs::read(code.0.join("modes/_profile.template.md")).unwrap();
    let (status, response) = post(
        &data,
        &code,
        "/api/personalization",
        &json!({"exitNarrative":"A user-specific narrative."}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&response)["sections"], json!(["exitNarrative"]));
    let saved = fs::read(data.profile()).unwrap();
    let saved = String::from_utf8(saved).unwrap();
    let template = String::from_utf8(template).unwrap();
    assert!(saved.contains("A user-specific narrative."));
    assert!(saved.contains("## Your Target Roles"));
    assert!(saved.contains("## Your Location Policy"));
    assert!(template.contains("## Your Exit Narrative"));

    let no_template_data = TempRoot::new();
    let no_template_code = TempRoot::new();
    fs::create_dir_all(no_template_data.modes()).unwrap();
    let (status, response) = post(
        &no_template_data,
        &no_template_code,
        "/api/personalization",
        &json!({"exitNarrative":"x"}),
    )
    .await;
    assert_eq!(status, 500);
    assert!(
        json_body(&response)["error"]
            .as_str()
            .unwrap()
            .contains("_profile.template.md")
    );
    assert!(!no_template_data.profile().exists());

    let invalid_utf8 = TempRoot::new();
    fs::create_dir_all(invalid_utf8.modes()).unwrap();
    let bad_bytes = b"## Your Exit Narrative\n\ncaf\xe9\n";
    fs::write(invalid_utf8.profile(), bad_bytes).unwrap();
    let (status, response) = post(
        &invalid_utf8,
        &code,
        "/api/personalization",
        &json!({"exitNarrative":"replacement"}),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(json_body(&response)["code"], "PROFILE_PARSE_UNSURE");
    assert_eq!(fs::read(invalid_utf8.profile()).unwrap(), bad_bytes);

    let malformed_template_data = TempRoot::new();
    let malformed_template_code = TempRoot::new();
    fs::create_dir_all(malformed_template_code.modes()).unwrap();
    fs::write(
        malformed_template_code.modes().join("_profile.template.md"),
        "## Your Exit Narrative\n\nold\n\n## Your Exit Narrative\n\nduplicate\n",
    )
    .unwrap();
    let (status, response) = post(
        &malformed_template_data,
        &malformed_template_code,
        "/api/personalization",
        &json!({"exitNarrative":"replacement"}),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(json_body(&response)["code"], "PROFILE_PARSE_UNSURE");
    assert!(!malformed_template_data.profile().exists());
}

#[tokio::test]
async fn ac_043_preserves_error_shapes_and_read_only_get() {
    let data = TempRoot::new();
    let code = shipped_code_root();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["exists"], false);
    assert!(!data.modes().exists());

    let (status, body) = request(
        &data,
        &code,
        Method::POST,
        "/api/personalization",
        Some("{"),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(json_body(&body), json!({"error":"bad json"}));

    fs::remove_file(code.modes().join("_profile.template.md")).unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 500);
    assert!(
        json_body(&body)["error"]
            .as_str()
            .unwrap()
            .contains("_profile.template.md")
    );

    let (status, body) = request(
        &data,
        &code,
        Method::POST,
        "/api/personalization",
        Some(r#"{"exitNarrative":"filled"}"#),
    )
    .await;
    assert_eq!(status, 500);
    assert!(
        json_body(&body)["error"]
            .as_str()
            .unwrap()
            .contains("_profile.template.md")
    );
    assert!(!data.profile().exists());
    assert!(!data.modes().exists());
}
