use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{Router, body::to_bytes, http::Request};
use career_ops_server::{
    app_with_roots_and_file_overrides, data_root::DataRoots, origin_guard::AccessPolicy,
};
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
            "career-ops-explore-add-http-{}-{id}",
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

    fn data_file(&self, relative: &str) -> PathBuf {
        self.data.join(relative)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn post(root: &Root, body: &[u8]) -> (u16, Value) {
    let response = root
        .app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/explore/add")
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

fn offer(url: &str) -> Value {
    json!({
        "url": url,
        "company": "Example Co",
        "title": "Staff Engineer",
        "location": "Remote Spain",
        "postedAt": "2026-09-01",
        "ats": "fixture",
        "source": "fixture-full",
        "note": "shortlist"
    })
}

#[tokio::test]
async fn ac_205_normalizes_the_offer_envelope_and_writes_valid_offers() {
    let root = Root::new();

    let (status, malformed) = post(&root, b"{").await;
    assert_eq!(status, 400);
    assert_eq!(malformed, json!({"added": 0, "error": "bad request"}));

    let (status, null_body) = post(&root, b"null").await;
    assert_eq!(status, 400);
    assert_eq!(null_body, json!({"added": 0, "error": "bad request"}));

    let (status, empty) = post(&root, br#"{"offers":"not-an-array"}"#).await;
    assert_eq!(status, 200, "{empty}");
    assert_eq!(empty, json!({"added": 0}));
    assert!(!root.data_file("data/pipeline.md").exists());

    let utf8_root = Root::new();
    let mut invalid_utf8 =
        br#"{"offers":[{"url":"https://jobs.example/jobs/utf8","company":"bad"#.to_vec();
    invalid_utf8.push(0xff);
    invalid_utf8.extend_from_slice(br#"","title":"Engineer","location":"Remote Spain"}]}"#);
    let (status, replaced) = post(&utf8_root, &invalid_utf8).await;
    assert_eq!(status, 200, "{replaced}");
    assert_eq!(replaced, json!({"added": 1}));
    let pipeline = fs::read_to_string(utf8_root.data_file("data/pipeline.md")).unwrap();
    assert!(pipeline.contains("bad�"));

    let mut safe = offer("https://jobs.example/jobs/1");
    safe["company"] = json!("Example | Co\nRemote");
    safe["title"] = json!("Staff [Engineer]");
    safe["note"] = json!("shortlist | priority");
    let mut invalid_date = offer("https://jobs.example/jobs/2");
    invalid_date["postedAt"] = json!("2026-02-30");
    let payload = json!({"offers": [safe, invalid_date, offer("file:///etc/passwd")]});
    let (status, saved) = post(&root, payload.to_string().as_bytes()).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved, json!({"added": 2}));

    let pipeline = fs::read_to_string(root.data_file("data/pipeline.md")).unwrap();
    assert!(pipeline.contains("- [ ] https://jobs.example/jobs/1 | Example / Co Remote | Staff \\[Engineer\\] | Remote Spain | posted: 2026-09-01 | note: shortlist / priority"));
    assert!(
        pipeline
            .contains("https://jobs.example/jobs/2 | Example Co | Staff Engineer | Remote Spain")
    );
    assert!(
        !pipeline
            .contains("jobs.example/jobs/2 | Example Co | Staff Engineer | Remote Spain | posted:")
    );
    let history = fs::read_to_string(root.data_file("data/scan-history.tsv")).unwrap();
    let row = history.lines().nth(1).unwrap();
    let columns = row.split('\t').collect::<Vec<_>>();
    assert_eq!(columns[0], "https://jobs.example/jobs/1");
    assert!(columns[1].len() == 10 && columns[1].as_bytes()[4] == b'-');
    assert_eq!(columns[2], "fixture-full");
    assert_eq!(columns[5], "added");
    assert_eq!(columns[8], "2026-09-01");
    let invalid_date_row = history
        .lines()
        .nth(2)
        .unwrap()
        .split('\t')
        .collect::<Vec<_>>();
    assert_eq!(invalid_date_row[8], "");
}

#[tokio::test]
async fn ac_206_applies_workplace_policy_to_the_whole_selection() {
    let root = Root::new();
    fs::create_dir_all(&root.data).unwrap();
    fs::write(
        root.data_file("portals.yml"),
        "location_filter:\n  workplace_policy:\n    onsite_locations: [Barcelona]\n    remote_countries: [Spain]\n    remote_regions: [Europe, EU, EMEA, Worldwide]\n",
    )
    .unwrap();

    let payload = json!({
        "offers": [
            offer("https://jobs.example/spain"),
            {"url":"https://jobs.example/australia","company":"Example Co","title":"Engineer","location":"Remote Australia","source":"fixture"},
            {"url":"https://jobs.example/uk","company":"Example Co","title":"Engineer","location":"Remote Europe","source":"fixture","geographyEvidence":{"description":"This role is restricted to UK residents."}}
        ]
    });
    let (status, rejected) = post(&root, payload.to_string().as_bytes()).await;
    assert_eq!(status, 200, "{rejected}");
    assert_eq!(rejected["added"], 0);
    assert!(
        rejected["error"]
            .as_str()
            .unwrap()
            .contains("Nothing was added")
    );
    assert!(!root.data_file("data/pipeline.md").exists());
    assert!(!root.data_file("data/scan-history.tsv").exists());

    let mut evidence_offer = offer("https://jobs.example/evidence");
    evidence_offer["location"] = json!("Remote");
    evidence_offer["geographyEvidence"] = json!({
        "workplaceType": "Remote",
        "eligibleCountries": ["Spain"]
    });
    let (status, accepted) = post(
        &root,
        json!({"offers":[evidence_offer]}).to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{accepted}");
    assert_eq!(accepted, json!({"added": 1}));
    let saved_pipeline = fs::read_to_string(root.data_file("data/pipeline.md")).unwrap();
    let saved_history = fs::read_to_string(root.data_file("data/scan-history.tsv")).unwrap();

    let malformed = "location_filter: []\n";
    fs::write(root.data_file("portals.yml"), malformed).unwrap();
    let (status, error) = post(
        &root,
        json!({"offers":[offer("https://jobs.example/error")]})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{error}");
    assert_eq!(error["added"], 0);
    assert!(error["error"].is_string());
    assert_eq!(
        fs::read_to_string(root.data_file("data/pipeline.md")).unwrap(),
        saved_pipeline
    );
    assert_eq!(
        fs::read_to_string(root.data_file("data/scan-history.tsv")).unwrap(),
        saved_history
    );
}

#[tokio::test]
async fn ac_207_persists_idempotently_under_concurrent_requests() {
    let root = Root::new();
    let payload = json!({"offers":[offer("https://jobs.example/jobs/1?utm_source=mail")]})
        .to_string()
        .into_bytes();
    let (first, second) = tokio::join!(post(&root, &payload), post(&root, &payload));
    assert_eq!(first.0, 200, "{}", first.1);
    assert_eq!(second.0, 200, "{}", second.1);
    assert_eq!(first.1, json!({"added": 1}));
    assert_eq!(second.1, json!({"added": 1}));

    let pipeline = fs::read_to_string(root.data_file("data/pipeline.md")).unwrap();
    assert_eq!(pipeline.matches("https://jobs.example/jobs/1").count(), 1);
    assert!(!pipeline.contains("utm_source"));
    let history = fs::read_to_string(root.data_file("data/scan-history.tsv")).unwrap();
    assert_eq!(history.lines().count(), 2);

    let alias = post(
        &root,
        json!({"offers":[offer("https://jobs.example/jobs/1")]})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(alias.0, 200, "{}", alias.1);
    let pipeline = fs::read_to_string(root.data_file("data/pipeline.md")).unwrap();
    assert_eq!(pipeline.matches("https://jobs.example/jobs/1").count(), 1);
    let history = fs::read_to_string(root.data_file("data/scan-history.tsv")).unwrap();
    assert_eq!(history.lines().count(), 2);

    let remote_root = Root::new();
    let mut remote = offer("https://jobs.example/jobs/remote");
    remote["location"] = json!("Remote Spain");
    let (status, result) = post(
        &remote_root,
        json!({"offers":[remote]}).to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    let history = fs::read_to_string(remote_root.data_file("data/scan-history.tsv")).unwrap();
    let columns = history
        .lines()
        .nth(1)
        .unwrap()
        .split('\t')
        .collect::<Vec<_>>();
    assert_eq!(columns[17], "Remote (Spain)");
    assert_eq!(columns[18], "remote");
    assert_eq!(columns[19], "");

    let metro_root = Root::new();
    let mut metro = offer("https://jobs.example/jobs/austin");
    metro["location"] = json!("Austin, Texas, United States");
    let (status, result) = post(
        &metro_root,
        json!({"offers":[metro]}).to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    let history = fs::read_to_string(metro_root.data_file("data/scan-history.tsv")).unwrap();
    let columns = history
        .lines()
        .nth(1)
        .unwrap()
        .split('\t')
        .collect::<Vec<_>>();
    assert_eq!(columns[17], "Austin, TX");
    assert_eq!(columns[18], "");
    assert_eq!(columns[19], "Austin, TX");

    let processed_root = Root::new();
    fs::create_dir_all(processed_root.data.join("data")).unwrap();
    fs::write(
        processed_root.data_file("portals.yml"),
        "scan_history:\n  recheck_after_days: 30\n",
    )
    .unwrap();
    let processed_url = "https://jobs.example/jobs/finished";
    fs::write(
        processed_root.data_file("data/pipeline.md"),
        format!("# Pipeline\n\n## Pending\n\n## Processed\n- [x] {processed_url} | Example Co | Staff Engineer\n"),
    )
    .unwrap();
    let mut old_duplicate = vec![String::new(); 20];
    old_duplicate[0] = processed_url.to_owned();
    old_duplicate[1] = "2020-01-01".to_owned();
    old_duplicate[5] = "skipped_dup".to_owned();
    fs::write(
        processed_root.data_file("data/scan-history.tsv"),
        format!(
            "{SCAN_HISTORY_HEADER}{old}\n",
            old = old_duplicate.join("\t")
        ),
    )
    .unwrap();
    let (status, result) = post(
        &processed_root,
        json!({"offers":[offer(processed_url)]})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    let pipeline = fs::read_to_string(processed_root.data_file("data/pipeline.md")).unwrap();
    assert_eq!(pipeline.matches(processed_url).count(), 1);

    let translated_root = Root::new();
    fs::create_dir_all(translated_root.data.join("data")).unwrap();
    fs::write(
        translated_root.data_file("portals.yml"),
        "scan_history:\n  recheck_after_days: 30\n",
    )
    .unwrap();
    let translated_url = "https://jobs.example/jobs/translated";
    fs::write(
        translated_root.data_file("data/pipeline.md"),
        format!(
            "# Pipeline\n\n## Procesadas\n- [ ] {translated_url} | Example Co | Staff Engineer\n"
        ),
    )
    .unwrap();
    let mut old_added = vec![String::new(); 20];
    old_added[0] = translated_url.to_owned();
    old_added[1] = "2020-01-01".to_owned();
    old_added[5] = "added".to_owned();
    fs::write(
        translated_root.data_file("data/scan-history.tsv"),
        format!("{SCAN_HISTORY_HEADER}{old}\n", old = old_added.join("\t")),
    )
    .unwrap();
    let (status, result) = post(
        &translated_root,
        json!({"offers":[offer(translated_url)]})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    let pipeline = fs::read_to_string(translated_root.data_file("data/pipeline.md")).unwrap();
    assert_eq!(pipeline.matches(translated_url).count(), 1);

    let struck_root = Root::new();
    fs::create_dir_all(struck_root.data.join("data")).unwrap();
    fs::write(
        struck_root.data_file("portals.yml"),
        "scan_history:\n  recheck_after_days: 30\n",
    )
    .unwrap();
    let struck_url = "https://jobs.example/jobs/struck";
    fs::write(
        struck_root.data_file("data/pipeline.md"),
        format!("# Pipeline\n\n## Pending\n- [ ] ~~{struck_url} | Example Co | Staff Engineer~~\n"),
    )
    .unwrap();
    let mut old_struck = vec![String::new(); 20];
    old_struck[0] = struck_url.to_owned();
    old_struck[1] = "2020-01-01".to_owned();
    old_struck[5] = "added".to_owned();
    fs::write(
        struck_root.data_file("data/scan-history.tsv"),
        format!("{SCAN_HISTORY_HEADER}{old}\n", old = old_struck.join("\t")),
    )
    .unwrap();
    let (status, result) = post(
        &struck_root,
        json!({"offers":[offer(struck_url)]}).to_string().as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    let pipeline = fs::read_to_string(struck_root.data_file("data/pipeline.md")).unwrap();
    assert_eq!(pipeline.matches(struck_url).count(), 1);

    let headings_root = Root::new();
    fs::create_dir_all(headings_root.data.join("data")).unwrap();
    fs::write(
        headings_root.data_file("data/pipeline.md"),
        "# Pipeline\n\n  ## Pending\n\n- [ ] https://jobs.example/jobs/other | Example Co | Other\n\n## Processed\n",
    )
    .unwrap();
    let (status, result) = post(
        &headings_root,
        json!({"offers":[offer("https://jobs.example/jobs/new")]})
            .to_string()
            .as_bytes(),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    let pipeline = fs::read_to_string(headings_root.data_file("data/pipeline.md")).unwrap();
    assert!(pipeline.contains("\n## Pending\n\n- [ ] https://jobs.example/jobs/new"));
}

const SCAN_HISTORY_HEADER: &str = "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\tfingerprint\tposted_at\ttrust_score\ttrust_flags\tnormalized_company\trequisition_id\tlanguage\tlisting_key\tcloses_at\temployment_type\tnormalized_location\twork_mode\tmetro\n";
