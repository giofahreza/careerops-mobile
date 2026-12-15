use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{Router, body::to_bytes, http::Request};
use career_ops_server::{
    app_with_roots_and_file_overrides, app_with_roots_and_profile_override, data_root::DataRoots,
    origin_guard::AccessPolicy,
};
use serde_json::Value;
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
            "career-ops-scan-feeds-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn app(&self) -> Router {
        app_with_roots_and_file_overrides(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            None,
            None,
        )
    }

    fn app_with_profile(&self, profile_override: PathBuf) -> Router {
        app_with_roots_and_profile_override(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
            Some(profile_override),
        )
    }

    fn portals(&self) -> PathBuf {
        self.data.join("portals.yml")
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn post(root: &Root, body: &[u8]) -> (u16, Value) {
    post_to(root.app(), body).await
}

async fn post_to(app: Router, body: &[u8]) -> (u16, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/scan/feeds")
                .header("host", "127.0.0.1:3000")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_vec()))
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

#[tokio::test]
async fn ac_216_scan_feed_contract_is_read_only_and_respects_disabled_rows() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "job_boards:\n  - name: Disabled RemoteOK\n    provider: remoteok\n    enabled: false\n  - name: Unknown\n    provider: unsupported\n",
    )
    .unwrap();

    let (status, result) = post(&root, br#"{}"#).await;
    assert_eq!(status, 200);
    assert_eq!(result["version"], "careerops.scan.feeds@1");
    assert_eq!(result["persisted"], false);
    assert_eq!(result["results"], serde_json::json!([]));
    assert_eq!(result["errors"], serde_json::json!([]));
    assert!(!root.data.join("data/pipeline.md").exists());
    assert!(!root.data.join("data/scan-history.tsv").exists());
    assert!(!root.data.join("data/scan-runs.jsonl").exists());
    assert!(!root.data.join("data/portal-health.tsv").exists());

    fs::write(
        root.portals(),
        "job_boards:\n  - name: Remotive\n    provider: remotive\n",
    )
    .unwrap();
    let (status, unselected) = post(&root, br#"{"providers":[]}"#).await;
    assert_eq!(status, 200);
    assert_eq!(unselected["results"], serde_json::json!([]));
    assert_eq!(unselected["errors"], serde_json::json!([]));
}

#[tokio::test]
async fn ac_216_scan_feed_contract_rejects_bad_requests_and_reports_config_errors() {
    let root = Root::new();
    let (status, invalid_json) = post(&root, b"not json").await;
    assert_eq!(status, 400);
    assert_eq!(invalid_json["error"], "bad json");

    let (status, unsupported) = post(&root, br#"{"providers":["unknown"]}"#).await;
    assert_eq!(status, 400);
    assert!(
        unsupported["error"]
            .as_str()
            .unwrap()
            .contains("unsupported feed provider")
    );

    fs::create_dir_all(&root.data).unwrap();
    fs::write(root.portals(), "job_boards: [\n").unwrap();
    let (status, malformed) = post(&root, br#"{"providers":[]}"#).await;
    assert_eq!(status, 400);
    assert!(
        malformed["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse portals.yml")
    );

    fs::remove_file(root.portals()).unwrap();
    let (status, missing) = post(&root, br#"{"providers":[]}"#).await;
    assert_eq!(status, 400);
    assert_eq!(
        missing["error"],
        "portals.yml not found. Run onboarding first."
    );
}

#[tokio::test]
async fn ac_217_invalid_filter_fails_before_network_requests() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "job_boards:\n  - name: Remotive\n    provider: remotive\nemployment_type_filter:\n  allow: [contractor]\n",
    )
    .unwrap();

    // Selecting no providers makes this deterministic: the endpoint still
    // validates shared scanner configuration before deciding there is no work.
    let (status, result) = post(&root, br#"{"providers":[]}"#).await;
    assert_eq!(status, 400);
    assert!(result["error"].as_str().unwrap().contains(
        "employment_type_filter.allow has unknown value(s) \"contractor\" (did you mean \"contract\"?)"
    ));
}

#[tokio::test]
async fn ac_219_salary_filter_warnings_are_returned_without_fetching() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "job_boards: []\nsalary_filter:\n  min_by_currency: [60000, 70000]\n",
    )
    .unwrap();

    let (status, result) = post(&root, br#"{"providers":[]}"#).await;
    assert_eq!(status, 200);
    assert_eq!(
        result["warnings"],
        serde_json::json!([
            "Warning: salary_filter.min_by_currency must be a map of currency -> floor, ignored"
        ])
    );
    assert_eq!(result["results"], serde_json::json!([]));
}

#[tokio::test]
async fn ac_221_invalid_staffing_agency_filter_fails_before_network_requests() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "job_boards:\n  - name: Remotive\n    provider: remotive\nstaffing_agency_filter:\n  mode: drop\n  agencies: [Michael Page]\n",
    )
    .unwrap();

    let (status, result) = post(&root, br#"{"providers":[]}"#).await;
    assert_eq!(status, 400);
    assert_eq!(
        result["error"],
        "staffing_agency_filter.mode must be one of flag, skip, got \"drop\""
    );
}

#[tokio::test]
async fn ac_223_invalid_content_filter_fails_before_network_requests() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    for (content_filter, expected) in [
        (
            "positive: [rust]\n  min_match: 2",
            "content_filter.min_match must be an integer from 1 to 1",
        ),
        (
            "positive: [rust]\n  rescue_title_misses: 'yes'",
            "content_filter.rescue_title_misses must be true or false",
        ),
    ] {
        fs::write(
            root.portals(),
            format!("job_boards: []\ncontent_filter:\n  {content_filter}\n"),
        )
        .unwrap();

        let (status, result) = post(&root, br#"{"providers":[]}"#).await;
        assert_eq!(status, 400);
        assert!(result["error"].as_str().unwrap().contains(expected));
    }
}

#[tokio::test]
async fn ac_224_invalid_entry_title_filter_is_rejected_before_feed_requests() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    for (entry_filter, expected) in [
        (
            "    title_filter: [engineer]\n",
            "title_filter must be an object with positive and/or negative keyword lists",
        ),
        (
            "    title_filter:\n      required: [engineer]\n",
            "title_filter.required is not a recognized key",
        ),
    ] {
        fs::write(
            root.portals(),
            format!("job_boards:\n  - name: Remotive\n    provider: remotive\n{entry_filter}"),
        )
        .unwrap();

        let (status, result) = post(&root, br#"{"providers":[]}"#).await;
        assert_eq!(status, 400);
        assert!(result["error"].as_str().unwrap().contains(expected));
    }
}

#[tokio::test]
async fn ac_225_invalid_location_filter_fails_before_network_requests() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    for (location_filter, expected) in [
        ("location_filter: []\n", "location_filter must be an object"),
        (
            "location_filter:\n  strict: 'yes'\n",
            "location_filter.strict must be a boolean when set",
        ),
        (
            "location_filter:\n  allow: [42]\n",
            "location_filter.allow[0] keyword must be a string",
        ),
        (
            "location_filter:\n  workplace_policy:\n    onsite_locations: [Barcelona, 42]\n    remote_countries: [Spain]\n",
            "location_filter.workplace_policy.onsite_locations[1] keyword must be a string",
        ),
    ] {
        fs::write(root.portals(), format!("job_boards: []\n{location_filter}")).unwrap();

        let (status, result) = post(&root, br#"{"providers":[]}"#).await;
        assert_eq!(status, 400);
        assert!(
            result["error"].as_str().unwrap().contains(expected),
            "{}",
            result["error"]
        );
    }
}

#[tokio::test]
async fn ac_226_visa_filter_config_keeps_legacy_coercion() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    for visa_filter in [
        "visa_filter: false\n",
        "visa_filter: []\n",
        "visa_filter:\n  enabled: 'false'\n  require_mention: 'true'\n  positive: [42, '']\n  negative: [false, null]\n",
    ] {
        fs::write(root.portals(), format!("job_boards: []\n{visa_filter}")).unwrap();

        let (status, result) = post(&root, br#"{"providers":[]}"#).await;
        assert_eq!(status, 200);
        assert_eq!(result["results"], serde_json::json!([]));
        assert_eq!(result["errors"], serde_json::json!([]));
        assert_eq!(result["warnings"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn ac_227_invalid_field_filters_fail_before_network_requests() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    for (fields, expected) in [
        (
            "field_filters: []\n",
            "field_filters must be an object keyed by field name",
        ),
        (
            "field_filters:\n  title:\n    positive: [Engineer]\n",
            "field_filters.title is never read",
        ),
        (
            "field_filters:\n  noc: [stem:22]\n",
            "field_filters.noc must be an object",
        ),
        (
            "field_filters:\n  noc:\n    positive: stem:22\n",
            "field_filters.noc.positive must be a list of strings",
        ),
        (
            "field_filters:\n  noc:\n    unknown: [x]\n",
            "field_filters.noc.unknown is not a recognized key",
        ),
        (
            "field_filters:\n  noc:\n    positive: ['  ']\n",
            "field_filters.noc.positive entries must be non-empty strings",
        ),
        (
            "field_filters:\n  noc: {}\n",
            "field_filters.noc has no usable keyword",
        ),
        (
            "job_boards:\n  - name: Remotive\n    provider: remotive\n    filter_on: []\n",
            "Remotive: filter_on must not be an empty list",
        ),
        (
            "job_boards:\n  - name: Remotive\n    provider: remotive\n    filter_on: [description]\n",
            "Remotive: filter_on \"description\" has no field_filters.description block",
        ),
        (
            "field_filters:\n  description:\n    positive: [python]\njob_boards:\n  - name: Remotive\n    provider: remotive\n    filter_on: [description, ' ']\n",
            "Remotive: filter_on must be a non-empty string or a list of them",
        ),
    ] {
        let config = if fields.contains("job_boards:") {
            fields.to_owned()
        } else {
            format!("job_boards: []\n{fields}")
        };
        fs::write(root.portals(), config).unwrap();

        let (status, result) = post(&root, br#"{"providers":[]}"#).await;
        assert_eq!(status, 400, "{fields}: {result}");
        assert!(
            result["error"].as_str().unwrap().contains(expected),
            "expected {expected:?} for {fields:?}, got {}",
            result["error"]
        );
    }

    for fields in [
        "field_filters:\n  description:\n    positive: ['word:python']\n  noc:\n    positive: ['stem:22']\njob_boards:\n  - name: Remotive\n    provider: remotive\n    filter_on: [description, noc, ' description ']\n",
        "field_filters:\n  noc:\n    positive: []\n    negative: ['stem:65']\njob_boards:\n  - name: Remotive\n    provider: remotive\n    filter_on: noc\n",
    ] {
        fs::write(root.portals(), fields).unwrap();
        let (status, result) = post(&root, br#"{"providers":[]}"#).await;
        assert_eq!(status, 200, "{fields}: {result}");
        assert_eq!(result["results"], serde_json::json!([]));
        assert_eq!(result["errors"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn ac_230_invalid_entry_skip_tiers_fail_before_network_requests() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "job_boards:\n  - name: Remotive\n    provider: remotive\n    skip_tiers: [lead]\n",
    )
    .unwrap();

    let (status, invalid) = post(&root, br#"{"providers":["remotive"]}"#).await;
    assert_eq!(status, 400);
    assert!(
        invalid["error"]
            .as_str()
            .unwrap()
            .contains("skip_tiers must be a list of intern, entry, mid, senior")
    );

    fs::write(
        root.portals(),
        "skip_tiers: [intern, entry]\njob_boards:\n  - name: Remotive\n    provider: remotive\n    skip_tiers: []\n",
    )
    .unwrap();
    let (status, valid) = post(&root, br#"{"providers":[]}"#).await;
    assert_eq!(status, 200);
    assert_eq!(valid["results"], serde_json::json!([]));
}

#[tokio::test]
async fn ac_299_jobicy_route_reports_invalid_filters_without_fetching() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.portals(),
        "job_boards:\n  - name: Jobicy LATAM\n    provider: jobicy\n    geo: ../etc\n",
    )
    .unwrap();

    let (status, response) = post(&root, br#"{}"#).await;
    assert_eq!(status, 502);
    assert_eq!(response["persisted"], false);
    assert_eq!(response["results"], serde_json::json!([]));
    assert_eq!(response["errors"][0]["provider"], "jobicy");
    assert!(
        response["errors"][0]["error"]
            .as_str()
            .unwrap()
            .contains("geo \"../etc\"")
    );
}

#[tokio::test]
async fn ac_231_experience_filter_uses_selected_profile() {
    let root = Root::new();
    fs::create_dir_all(root.data.join("config")).unwrap();
    fs::create_dir_all(root.data.join("profiles")).unwrap();
    fs::write(
        root.portals(),
        "job_boards: []\nexperience_filter:\n  enabled: true\n",
    )
    .unwrap();
    fs::write(
        root.data.join("config/profile.yml"),
        "candidate:\n  years_of_experience: 'unset here'\n",
    )
    .unwrap();
    fs::write(
        root.data.join("profiles/active.yml"),
        "candidate:\n  years_of_experience: 6.5\n",
    )
    .unwrap();

    let (status, response) = post_to(
        root.app_with_profile(PathBuf::from("profiles/active.yml")),
        br#"{"providers":[]}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(response["warnings"], serde_json::json!([]));
    assert_eq!(response["results"], serde_json::json!([]));
    assert_eq!(response["persisted"], false);
    assert!(!root.data.join("data/pipeline.md").exists());
}

#[tokio::test]
async fn ac_378_dedup_source_read_errors_return_500_before_any_provider_scan() {
    for source in [
        "data/scan-history.tsv",
        "data/pipeline.md",
        "data/applications.md",
        "data/blacklist.md",
    ] {
        let root = Root::new();
        fs::create_dir_all(&root.data).unwrap();
        fs::write(root.portals(), "job_boards: []\n").unwrap();
        fs::create_dir_all(root.data.join(source)).unwrap();

        let (status, response) = post(&root, br#"{"providers":[]}"#).await;
        assert_eq!(status, 500, "{source}: {response}");
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("Could not read Explore dedup data"),
            "{source}: {response}"
        );
    }
}
