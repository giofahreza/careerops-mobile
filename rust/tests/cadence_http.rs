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
use serde_yaml_ng::Value as YamlValue;
use tower::ServiceExt;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "career-ops-cadence-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn profile(&self) -> PathBuf {
        self.0.join("config/profile.yml")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(
    data: &TempRoot,
    code: &TempRoot,
    override_path: Option<&Path>,
    method: Method,
    body: Option<&str>,
) -> (u16, Vec<u8>) {
    let response = app_with_roots_and_profile_override(
        AccessPolicy::default(),
        Ok(DataRoots {
            code_root: code.0.clone(),
            data_root: data.0.clone(),
        }),
        override_path.map(Path::to_owned),
    )
    .oneshot(
        Request::builder()
            .method(method)
            .uri("/api/followups/cadence")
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

async fn get(data: &TempRoot, code: &TempRoot) -> (u16, Vec<u8>) {
    request(data, code, None, Method::GET, None).await
}

async fn post(data: &TempRoot, code: &TempRoot, body: &Value) -> (u16, Vec<u8>) {
    request(data, code, None, Method::POST, Some(&body.to_string())).await
}

fn json_body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

fn yaml_file(file: &Path) -> YamlValue {
    serde_yaml_ng::from_slice(&fs::read(file).unwrap()).unwrap()
}

#[tokio::test]
async fn ac_049_get_returns_core_defaults_and_valid_overrides() {
    let data = TempRoot::new();
    let code = TempRoot::new();

    // The Rust route must not need the legacy followup-cadence.mjs executable.
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    let absent = json_body(&body);
    assert_eq!(
        absent["defaults"],
        json!({
            "applied_first_days": 7,
            "applied_subsequent_days": 7,
            "applied_max_followups": 2,
            "responded_initial_days": 1,
            "responded_subsequent_days": 3,
            "interview_thankyou_days": 1,
        })
    );
    assert_eq!(absent["defaultsAvailable"], true);
    assert_eq!(absent["overrides"], json!({}));
    assert_eq!(absent["effective"], absent["defaults"]);
    assert_eq!(absent["enabled"], true);
    assert_eq!(absent["revision"], "absent");
    assert!(!data.profile().exists());

    fs::create_dir_all(data.profile().parent().unwrap()).unwrap();
    fs::write(
        data.profile(),
        "followup_cadence:\n  applied_first_days: \" +12 \"\n  applied_max_followups: 0\n  responded_initial_days: 2.5\n  responded_subsequent_days: \"10 days\"\nfollow_ups:\n  enabled: false\n",
    )
    .unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    let loaded = json_body(&body);
    assert_eq!(loaded["defaultsAvailable"], true);
    assert_eq!(
        loaded["overrides"],
        json!({
            "applied_first_days": 12,
            "applied_max_followups": 0,
        })
    );
    assert_eq!(loaded["effective"]["applied_first_days"], 12);
    assert_eq!(loaded["effective"]["responded_initial_days"], 1);
    assert_eq!(loaded["effective"]["responded_subsequent_days"], 3);
    assert_eq!(loaded["enabled"], false);
    assert_eq!(loaded["revision"].as_str().unwrap().len(), 16);
}

#[tokio::test]
async fn ac_050_get_preserves_profile_read_errors() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.profile()).unwrap();
    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 500);
    assert_eq!(
        json_body(&body),
        json!({"error":"config/profile.yml could not be read."})
    );

    fs::remove_dir_all(data.profile()).unwrap();
    fs::create_dir_all(data.profile().parent().unwrap()).unwrap();
    for (source, expected_status, expected_error) in [
        (
            "followup_cadence: [\n",
            500,
            "config/profile.yml could not be read as YAML.",
        ),
        (
            "- not a mapping\n",
            409,
            "config/profile.yml must contain named settings, not a list or single value.",
        ),
    ] {
        fs::write(data.profile(), source).unwrap();
        let (status, body) = get(&data, &code).await;
        assert_eq!(status, expected_status, "{source:?}");
        assert_eq!(json_body(&body), json!({"error":expected_error}));
    }
}

#[tokio::test]
async fn ac_051_validates_whole_numbers_and_enabled() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.profile().parent().unwrap()).unwrap();
    let original = "followup_cadence:\n  applied_first_days: 7\n";
    fs::write(data.profile(), original).unwrap();

    for raw in ["[]", "null", "not json"] {
        let (status, body) = request(&data, &code, None, Method::POST, Some(raw)).await;
        assert_eq!(status, 400, "payload: {raw}");
        assert_eq!(json_body(&body), json!({"error":"bad json"}));
        assert_eq!(fs::read_to_string(data.profile()).unwrap(), original);
    }

    let invalid = [
        json!({}),
        json!({"applied_first_days":null}),
        json!({"applied_first_days":"10.5"}),
        json!({"applied_first_days":"10 days"}),
        json!({"applied_first_days":"0x10"}),
        json!({"applied_first_days":10.5}),
        json!({"applied_first_days":9007199254740992_u64}),
        json!({"enabled":null}),
        json!({"enabled":"false"}),
    ];
    for payload in invalid {
        let (status, body) = post(&data, &code, &payload).await;
        if payload.as_object().is_some_and(|object| object.is_empty())
            || payload == json!({"applied_first_days":null})
        {
            assert_eq!(status, 400);
            assert_eq!(json_body(&body), json!({"error":"nothing to write"}));
        } else {
            assert_eq!(status, 400, "payload: {payload}");
            assert!(json_body(&body)["error"].is_string());
        }
        assert_eq!(fs::read_to_string(data.profile()).unwrap(), original);
    }

    let (status, body) = post(
        &data,
        &code,
        &json!({"applied_first_days":" +12 ","applied_max_followups":0,"enabled":false}),
    )
    .await;
    assert_eq!(status, 200);
    let result = json_body(&body);
    assert_eq!(result["ok"], true);
    assert_eq!(result["followup_cadence"]["applied_first_days"], 12);
    assert_eq!(result["followup_cadence"]["applied_max_followups"], 0);
    assert_eq!(result["follow_ups"]["enabled"], false);
    let parsed = yaml_file(&data.profile());
    assert_eq!(
        parsed["followup_cadence"]["applied_first_days"].as_i64(),
        Some(12)
    );
    assert_eq!(parsed["follow_ups"]["enabled"].as_bool(), Some(false));

    let (status, body) = post(
        &data,
        &code,
        &json!({"applied_first_days":null,"enabled":true}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["follow_ups"]["enabled"], true);
}

#[tokio::test]
async fn ac_052_rejects_stale_existing_and_absent_revisions() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.profile().parent().unwrap()).unwrap();
    fs::write(data.profile(), "candidate:\n  full_name: Fixture\n").unwrap();

    let (status, body) = get(&data, &code).await;
    assert_eq!(status, 200);
    let first_revision = json_body(&body)["revision"].as_str().unwrap().to_owned();
    let (status, body) = post(
        &data,
        &code,
        &json!({"applied_first_days":16,"revision":first_revision}),
    )
    .await;
    assert_eq!(status, 200);
    let saved = json_body(&body);
    let saved_revision = saved["revision"].as_str().unwrap().to_owned();
    assert_ne!(saved_revision, first_revision);

    let saved_bytes = fs::read(data.profile()).unwrap();
    let (status, body) = post(
        &data,
        &code,
        &json!({"applied_first_days":9,"revision":first_revision}),
    )
    .await;
    assert_eq!(status, 409);
    let conflict = json_body(&body);
    assert_eq!(conflict["revision"], saved_revision);
    assert!(conflict["error"].as_str().unwrap().contains("another tab"));
    assert_eq!(fs::read(data.profile()).unwrap(), saved_bytes);

    let fresh_data = TempRoot::new();
    let (status, body) = get(&fresh_data, &code).await;
    assert_eq!(status, 200);
    let absent_revision = json_body(&body)["revision"].as_str().unwrap().to_owned();
    assert_eq!(absent_revision, "absent");
    assert_eq!(
        post(
            &fresh_data,
            &code,
            &json!({"applied_first_days":11,"revision":absent_revision}),
        )
        .await
        .0,
        200
    );
    let created = fs::read(fresh_data.profile()).unwrap();
    let (status, body) = post(
        &fresh_data,
        &code,
        &json!({"applied_first_days":10,"revision":"absent"}),
    )
    .await;
    assert_eq!(status, 409);
    assert!(json_body(&body)["revision"].as_str().unwrap() != "absent");
    assert_eq!(fs::read(fresh_data.profile()).unwrap(), created);
}

#[tokio::test]
async fn ac_053_merges_profile_sections_and_backs_up_original_bytes() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.profile().parent().unwrap()).unwrap();
    let source = "# profile\r\ncandidate:\r\n  full_name: Fixture # candidate note\r\nfollowup_cadence:\r\n  applied_first_days: 7 # first cadence\r\n  applied_subsequent_days: 4\r\n  other: keep # cadence note\r\nfollow_ups:\r\n  enabled: true # setting note\r\n  contact: email\r\nlanguage:\r\n  output: en\r\n";
    fs::write(data.profile(), source).unwrap();

    let (status, body) = post(
        &data,
        &code,
        &json!({"applied_first_days":9,"enabled":false}),
    )
    .await;
    assert_eq!(status, 200);
    let response = json_body(&body);
    assert_eq!(response["followup_cadence"]["applied_first_days"], 9);
    assert_eq!(response["followup_cadence"]["applied_subsequent_days"], 4);
    assert_eq!(response["follow_ups"]["enabled"], false);
    let saved = fs::read_to_string(data.profile()).unwrap();
    assert!(saved.contains("\r\n"), "saved profile was: {saved:?}");
    assert!(saved.contains("# first cadence"));
    assert!(saved.contains("# cadence note"));
    assert!(saved.contains("# setting note"));
    assert_eq!(
        yaml_file(&data.profile())["language"]["output"].as_str(),
        Some("en")
    );
    let backups = fs::read_dir(data.profile().parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("profile.yml.bak-")
        })
        .collect::<Vec<_>>();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read(backups[0].path()).unwrap(), source.as_bytes());

    // A flow section cannot be edited safely as lines and must use the merged YAML fallback.
    let flow = "candidate: { full_name: Fixture }\nfollowup_cadence: { applied_first_days: 7, keep: yes }\n";
    fs::write(data.profile(), flow).unwrap();
    let (status, body) = post(&data, &code, &json!({"applied_first_days":13})).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&body)["followup_cadence"]["applied_first_days"],
        13
    );
    let parsed = yaml_file(&data.profile());
    assert_eq!(
        parsed["followup_cadence"]["applied_first_days"].as_i64(),
        Some(13)
    );
    assert_eq!(parsed["followup_cadence"]["keep"].as_str(), Some("yes"));

    fs::write(data.profile(), "candidate:\n  full_name: Fixture\n").unwrap();
    let (status, body) = post(&data, &code, &json!({"enabled":false})).await;
    assert_eq!(status, 200);
    assert!(json_body(&body).get("followup_cadence").is_none());
    assert_eq!(json_body(&body)["follow_ups"]["enabled"], false);
}

#[tokio::test]
async fn ac_054_seeds_first_profile_from_code_root() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(code.0.join("config")).unwrap();
    fs::write(
        code.0.join("config/profile.example.yml"),
        "# template comment\ncandidate:\n  full_name: Example Person\n  email: example@example.invalid\ntarget_roles:\n  primary:\n    - Example Role\nlanguage:\n  output: fr\n",
    )
    .unwrap();

    let (status, body) = post(&data, &code, &json!({"applied_first_days":9})).await;
    assert_eq!(status, 200);
    let response = json_body(&body);
    assert_eq!(response["followup_cadence"]["applied_first_days"], 9);
    assert!(response.get("follow_ups").is_none());
    let saved = fs::read_to_string(data.profile()).unwrap();
    assert!(
        saved.contains("# template comment"),
        "seeded profile was: {saved:?}"
    );
    assert!(!saved.contains("Example Person"));
    assert!(!saved.contains("example@example.invalid"));
    assert!(!saved.contains("Example Role"));
    let parsed = yaml_file(&data.profile());
    assert_eq!(parsed["candidate"]["full_name"].as_str(), Some(""));
    assert_eq!(parsed["candidate"]["email"].as_str(), Some(""));
    assert_eq!(
        parsed["target_roles"]["primary"]
            .as_sequence()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(parsed["language"]["output"].as_str(), Some("fr"));
    let backups = fs::read_dir(data.profile().parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("profile.yml.bak-")
        })
        .count();
    assert_eq!(backups, 0);

    let comment_data = TempRoot::new();
    fs::write(
        code.0.join("config/profile.example.yml"),
        "# comment-only seed\n",
    )
    .unwrap();
    let (status, _) = post(&comment_data, &code, &json!({"enabled":false})).await;
    assert_eq!(status, 200);
    assert!(
        fs::read_to_string(comment_data.profile())
            .unwrap()
            .contains("# comment-only seed")
    );
}

#[tokio::test]
async fn ac_055_refuses_damaged_profiles_and_honors_override() {
    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.profile().parent().unwrap()).unwrap();
    for source in ["followup_cadence: [\n", "- not a mapping\n"] {
        fs::write(data.profile(), source).unwrap();
        let (status, body) = post(&data, &code, &json!({"applied_first_days":9})).await;
        assert_eq!(status, 409);
        assert!(json_body(&body)["error"].is_string());
        assert_eq!(fs::read_to_string(data.profile()).unwrap(), source);
    }

    fs::write(
        data.profile(),
        "followup_cadence:\n  applied_first_days: 7\n",
    )
    .unwrap();
    let selected = data.0.join("profiles/active.yml");
    fs::create_dir_all(selected.parent().unwrap()).unwrap();
    fs::write(&selected, "followup_cadence:\n  applied_first_days: 10\n").unwrap();
    let (status, body) = request(
        &data,
        &code,
        Some(Path::new("profiles/active.yml")),
        Method::GET,
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json_body(&body)["effective"]["applied_first_days"], 10);
    let (status, body) = request(
        &data,
        &code,
        Some(Path::new("profiles/active.yml")),
        Method::POST,
        Some(&json!({"applied_first_days":14}).to_string()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&body)["followup_cadence"]["applied_first_days"],
        14
    );
    assert_eq!(
        yaml_file(&selected)["followup_cadence"]["applied_first_days"].as_i64(),
        Some(14)
    );
    assert_eq!(
        yaml_file(&data.profile())["followup_cadence"]["applied_first_days"].as_i64(),
        Some(7)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ac_056_writes_through_existing_and_dangling_symlinks() {
    use std::os::unix::fs::symlink;

    let data = TempRoot::new();
    let code = TempRoot::new();
    fs::create_dir_all(data.profile().parent().unwrap()).unwrap();
    let shared = data.0.join("shared");
    fs::create_dir_all(&shared).unwrap();
    let target = shared.join("profile.yml");
    let original = "candidate:\n  full_name: Fixture\n";
    fs::write(&target, original).unwrap();
    symlink(&target, data.profile()).unwrap();

    let (status, body) = post(&data, &code, &json!({"applied_first_days":12})).await;
    assert_eq!(status, 200);
    assert_eq!(
        json_body(&body)["followup_cadence"]["applied_first_days"],
        12
    );
    assert!(
        fs::symlink_metadata(data.profile())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        yaml_file(&target)["followup_cadence"]["applied_first_days"].as_i64(),
        Some(12)
    );
    let backup = fs::read_dir(&shared)
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("profile.yml.bak-")
        })
        .unwrap();
    assert_eq!(fs::read(backup.path()).unwrap(), original.as_bytes());

    let dangling_data = TempRoot::new();
    fs::create_dir_all(dangling_data.profile().parent().unwrap()).unwrap();
    let future = dangling_data.0.join("shared/profile.yml");
    symlink(&future, dangling_data.profile()).unwrap();
    fs::create_dir_all(code.0.join("config")).unwrap();
    fs::write(
        code.0.join("config/profile.example.yml"),
        "language:\n  output: en\n",
    )
    .unwrap();
    let (status, _body) = post(&dangling_data, &code, &json!({"enabled":false})).await;
    assert_eq!(status, 200);
    assert!(future.exists());
    assert!(
        fs::symlink_metadata(dangling_data.profile())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        yaml_file(&future)["follow_ups"]["enabled"].as_bool(),
        Some(false)
    );
}
