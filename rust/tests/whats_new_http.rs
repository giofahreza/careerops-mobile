use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{Router, body::to_bytes, http::Request};
use career_ops_server::{app_with_roots, data_root::DataRoots, origin_guard::AccessPolicy};
use chrono::{Duration, Utc};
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
            "career-ops-whats-new-http-{}-{id}",
            std::process::id()
        ));
        let data = base.join("data-root");
        let code = base.join("code-root");
        fs::create_dir_all(&code).unwrap();
        Self { base, data, code }
    }

    fn create_data(&self) {
        fs::create_dir_all(&self.data).unwrap();
    }

    fn app(&self) -> Router {
        app_with_roots(
            AccessPolicy::default(),
            Ok(DataRoots {
                data_root: self.data.clone(),
                code_root: self.code.clone(),
            }),
        )
    }

    fn write_history(&self, rows: &[String]) {
        fs::create_dir_all(self.data.join("data")).unwrap();
        fs::write(
            self.data.join("data/scan-history.tsv"),
            format!(
                "url\tfirst_seen\tportal\ttitle\tcompany\tstatus\tlocation\n{}\n",
                rows.join("\n")
            ),
        )
        .unwrap();
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn get(root: &Root, uri: &str) -> (u16, Value) {
    let response = root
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
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({})),
    )
}

fn day_ago(days: i64) -> String {
    (Utc::now().date_naive() - Duration::days(days))
        .format("%Y-%m-%d")
        .to_string()
}

fn scan_row(
    url: &str,
    days: i64,
    portal: &str,
    title: &str,
    company: &str,
    status: &str,
    location: &str,
) -> String {
    format!(
        "{url}\t{}\t{portal}\t{title}\t{company}\t{status}\t{location}",
        day_ago(days)
    )
}

fn write_tracker(root: &Root, rows: &[String]) {
    fs::create_dir_all(root.data.join("data")).unwrap();
    fs::write(
        root.data.join("data/applications.md"),
        format!(
            "| # | Date | Company | Role | Score | Status | PDF | Report | Notes | URL |\n|---|---|---|---|---|---|---|---|---|---|\n{}\n",
            rows.join("\n")
        ),
    )
    .unwrap();
}

fn app_row(number: u8, company: &str, role: &str, report: &str, url: &str) -> String {
    format!(
        "| {number} | 2026-10-01 | {company} | {role} | 4.1/5 | Evaluated | | {report} | | {url} |"
    )
}

#[tokio::test]
async fn ac_186_filters_lookback_and_resolves_limit() {
    let root = Root::new();
    root.create_data();
    let mut rows = vec![
        scan_row(
            "https://example.test/old",
            12,
            "test",
            "Engineer",
            "Old Co",
            "added",
            "Remote",
        ),
        scan_row(
            "https://example.test/current",
            1,
            "greenhouse-full",
            "Engineer",
            "Current Co",
            "added",
            "Remote",
        ),
        scan_row(
            "https://example.test/newest",
            0,
            "",
            "Designer",
            "Newest Co",
            "added",
            "Austin",
        ),
    ];
    rows.extend((0..28).map(|index| {
        scan_row(
            &format!("https://example.test/within-window/{index}"),
            10,
            "test",
            "Engineer",
            &format!("Window Co {index}"),
            "added",
            "Remote",
        )
    }));
    root.write_history(&rows);

    let (status, body) = get(&root, "/api/whats-new?days=31&limit=0").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 31, "days caps at 30; 12-day rows remain");
    assert_eq!(
        body["offers"].as_array().unwrap().len(),
        1,
        "limit clamps to 1"
    );
    let offer = &body["offers"][0];
    assert_eq!(offer["url"], "https://example.test/newest");
    assert_eq!(offer["postedAt"], day_ago(0));
    assert_eq!(offer["ats"], "other");
    assert_eq!(offer["source"], "whats-new");
    assert_eq!(offer["company"], "Newest Co");
    assert!(offer.get("fit").is_none());

    let (status, body) = get(&root, "/api/whats-new?days=31&limit=24junk").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 31);
    assert_eq!(
        body["offers"].as_array().unwrap().len(),
        24,
        "invalid limit uses the bounded default"
    );

    let (status, body) = get(&root, "/api/whats-new?days=1&limit=24").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 1);
    assert_eq!(body["offers"][0]["url"], "https://example.test/newest");
}

#[tokio::test]
async fn ac_187_counts_full_pool_and_retires_expired_urls() {
    let root = Root::new();
    root.create_data();
    let mut rows = vec![
        scan_row(
            "https://example.test/dead",
            0,
            "test",
            "Engineer",
            "Dead Co",
            "added",
            "Remote",
        ),
        scan_row(
            "https://example.test/dead",
            0,
            "test",
            "Engineer",
            "Dead Co",
            "expired",
            "Remote",
        ),
        scan_row(
            "https://example.test/relisted",
            3,
            "test",
            "Engineer",
            "Relisted Co",
            "expired",
            "Remote",
        ),
        scan_row(
            "https://example.test/relisted",
            0,
            "test",
            "Engineer",
            "Relisted Co",
            "added",
            "Remote",
        ),
        scan_row(
            "https://example.test/skipped",
            0,
            "test",
            "Engineer",
            "Skipped Co",
            "added",
            "Remote",
        ),
        scan_row(
            "https://example.test/skipped",
            0,
            "test",
            "Engineer",
            "Skipped Co",
            "skipped_title",
            "Remote",
        ),
    ];
    rows.push(scan_row(
        "not-a-url",
        0,
        "test",
        "Engineer",
        "Bad URL Co",
        "added",
        "Remote",
    ));
    rows.extend((0..205).map(|index| {
        scan_row(
            &format!("https://example.test/pool/{index}"),
            index % 5,
            "test",
            "Analyst",
            &format!("Pool Co {index}"),
            "added",
            "Remote",
        )
    }));
    root.write_history(&rows);

    let (status, body) = get(&root, "/api/whats-new?limit=200").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["count"], 207,
        "retired and skipped URLs are excluded, later reposts survive"
    );
    let urls = body["offers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|offer| offer["url"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        urls.len(),
        200,
        "the rendered list caps at 200 while count stays complete"
    );

    let (status, body) = get(&root, "/api/whats-new?limit=1").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 207);
    assert_eq!(body["offers"].as_array().unwrap().len(), 1);

    root.write_history(&rows[..6]);
    let (status, body) = get(&root, "/api/whats-new?limit=200").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 2);
    let urls = body["offers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|offer| offer["url"].as_str())
        .collect::<Vec<_>>();
    assert!(!urls.contains(&"https://example.test/dead"));
    assert!(urls.contains(&"https://example.test/relisted"));
    assert!(urls.contains(&"https://example.test/skipped"));

    root.write_history(&[
        "https://example.test/undated-old\tnot-a-date\ttest\tOld\tOld Co\tadded\tRemote".into(),
        "https://example.test/undated-new\tunknown\ttest\tNew\tNew Co\tadded\tRemote".into(),
    ]);
    let (status, body) = get(&root, "/api/whats-new?limit=24").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 2);
    assert_eq!(body["offers"][0]["url"], "https://example.test/undated-new");
}

#[tokio::test]
async fn ac_188_suppresses_evaluated_postings_with_identity_rules() {
    let root = Root::new();
    root.create_data();
    fs::create_dir_all(root.data.join("reports")).unwrap();
    fs::write(
        root.data.join("reports/001-acme.md"),
        "# Acme\n\n**URL:** https://boards.greenhouse.io/acme/jobs/1001\n",
    )
    .unwrap();
    fs::write(
        root.data.join("reports/002-override.md"),
        "# Override Co\n\n**URL:** https://boards.greenhouse.io/override/jobs/1001\n",
    )
    .unwrap();
    write_tracker(
        &root,
        &[
            app_row(
                1,
                "Acme",
                "Staff Engineer",
                "[1](../reports/001-acme.md)",
                "",
            ),
            app_row(2, "日本電産", "ソフトウェアエンジニア", "", ""),
            app_row(3, "Škoda", "Konstrukteur", "", ""),
            app_row(
                4,
                "Hiring Co",
                "Staff Engineer",
                "",
                "https://uk.indeed.com/viewjob?jk=old",
            ),
            app_row(
                5,
                "Override Co",
                "Staff Engineer",
                "[5](../reports/002-override.md)",
                "https://boards.greenhouse.io/override/jobs/2002",
            ),
        ],
    );
    root.write_history(&[
        scan_row(
            "https://boards.greenhouse.io/acme/jobs/1001",
            0,
            "greenhouse",
            "Staff Engineer",
            "Acme",
            "added",
            "Remote",
        ),
        scan_row(
            "https://boards.greenhouse.io/acme/jobs/2002",
            0,
            "greenhouse",
            "Staff Engineer",
            "Acme",
            "added",
            "Remote",
        ),
        scan_row(
            "https://example.test/acme/data",
            0,
            "test",
            "Data Analyst",
            "Acme",
            "added",
            "Remote",
        ),
        scan_row(
            "https://example.test/jp",
            0,
            "test",
            "ソフトウェアエンジニア",
            "日本電産",
            "added",
            "Remote",
        ),
        scan_row(
            "https://example.test/koda",
            0,
            "test",
            "Konstrukteur",
            "Koda",
            "added",
            "Remote",
        ),
        scan_row(
            "https://www.indeed.com/viewjob?jk=new",
            0,
            "indeed",
            "Staff Engineer",
            "Hiring Co",
            "added",
            "Remote",
        ),
        scan_row(
            "https://boards.greenhouse.io/override/jobs/1001",
            0,
            "greenhouse",
            "Staff Engineer",
            "Override Co",
            "added",
            "Remote",
        ),
    ]);

    let (status, body) = get(&root, "/api/whats-new?limit=200").await;
    assert_eq!(status, 200, "{body}");
    let urls = body["offers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|offer| offer["url"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(body["count"], 5);
    assert!(!urls.contains(&"https://boards.greenhouse.io/acme/jobs/1001"));
    assert!(urls.contains(&"https://boards.greenhouse.io/acme/jobs/2002"));
    assert!(urls.contains(&"https://example.test/acme/data"));
    assert!(urls.contains(&"https://example.test/koda"));
    assert!(urls.contains(&"https://www.indeed.com/viewjob?jk=new"));
    assert!(urls.contains(&"https://boards.greenhouse.io/override/jobs/1001"));
    assert!(!urls.contains(&"https://example.test/jp"));
}

#[tokio::test]
async fn ac_189_ranks_full_pool_before_limiting_payload() {
    let root = Root::new();
    root.create_data();
    fs::create_dir_all(root.data.join("config")).unwrap();
    fs::write(
        root.data.join("config/profile.yml"),
        "target_roles:\n  primary:\n    - Senior Data Analyst\nlocation:\n  city: Austin\n  remote: true\n",
    )
    .unwrap();
    root.write_history(&[
        scan_row(
            "https://example.test/strong",
            5,
            "test",
            "Senior Data Analyst",
            "Strong Co",
            "added",
            "Remote - Austin",
        ),
        scan_row(
            "https://example.test/new",
            0,
            "test",
            "Office Manager",
            "New Co",
            "added",
            "Berlin",
        ),
        scan_row(
            "https://example.test/medium",
            1,
            "test",
            "Data Analyst",
            "Medium Co",
            "added",
            "Austin, TX",
        ),
    ]);

    let (status, body) = get(&root, "/api/whats-new?limit=2").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 3);
    let offers = body["offers"].as_array().unwrap();
    assert_eq!(offers.len(), 2);
    assert_eq!(offers[0]["url"], "https://example.test/strong");
    assert_eq!(offers[1]["url"], "https://example.test/medium");
    assert!(offers.iter().all(|offer| offer.get("fit").is_none()));

    fs::remove_file(root.data.join("config/profile.yml")).unwrap();
    let (status, body) = get(&root, "/api/whats-new?limit=1").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["offers"][0]["url"], "https://example.test/new");

    fs::write(root.data.join("config/profile.yml"), "target_roles: [\n").unwrap();
    let (status, body) = get(&root, "/api/whats-new").await;
    assert_eq!(status, 500);
    assert_eq!(body["offers"], serde_json::json!([]));
    assert_eq!(body["count"], 0);
}

#[tokio::test]
async fn ac_190_applies_workplace_policy_and_rejects_invalid_policy() {
    let root = Root::new();
    root.create_data();
    fs::write(
        root.data.join("portals.yml"),
        "location_filter:\n  workplace_policy:\n    onsite_locations: [Austin]\n    onsite_countries: [US]\n    remote_countries: [US]\n    remote_regions: [North America]\n",
    )
    .unwrap();
    root.write_history(&[
        scan_row(
            "https://example.test/us",
            0,
            "test",
            "Engineer",
            "US Remote",
            "added",
            "Remote - United States",
        ),
        scan_row(
            "https://example.test/de",
            0,
            "test",
            "Engineer",
            "Germany Remote",
            "added",
            "Remote - Germany",
        ),
        scan_row(
            "https://example.test/austin",
            0,
            "test",
            "Engineer",
            "Austin Office",
            "added",
            "Austin, TX",
        ),
        scan_row(
            "https://example.test/berlin",
            0,
            "test",
            "Engineer",
            "Berlin Office",
            "added",
            "Berlin, Germany",
        ),
    ]);

    let (status, body) = get(&root, "/api/whats-new?limit=200").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 2);
    let urls = body["offers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|offer| offer["url"].as_str())
        .collect::<Vec<_>>();
    assert!(urls.contains(&"https://example.test/us"));
    assert!(urls.contains(&"https://example.test/austin"));

    fs::write(
        root.data.join("portals.yml"),
        "location_filter:\n  workplace_policy:\n    onsite_locations: [Austin]\n    onsite_countries: [SC]\n    remote_countries: [SC]\n",
    )
    .unwrap();
    root.write_history(&[scan_row(
        "https://example.test/state-code",
        0,
        "test",
        "Engineer",
        "State Code Co",
        "added",
        "Remote, SC, US",
    )]);
    let (status, body) = get(&root, "/api/whats-new?limit=200").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["count"], 0,
        "South Carolina must not count as Seychelles"
    );

    fs::write(
        root.data.join("portals.yml"),
        "location_filter:\n  workplace_policy:\n    onsite_locations: [Austin]\n    onsite_countries: [US]\n    remote_countries: [US]\n",
    )
    .unwrap();
    let (status, body) = get(&root, "/api/whats-new?limit=200").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 1, "South Carolina must count as a US state");

    fs::write(
        root.data.join("portals.yml"),
        "location_filter:\n  workplace_policy:\n    onsite_locations: [Austin]\n    remote_countries: [Atlantis]\n",
    )
    .unwrap();
    let (status, body) = get(&root, "/api/whats-new").await;
    assert_eq!(status, 500);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("workplace geography policy could not be read:")
    );
}

#[tokio::test]
async fn ac_191_reports_source_read_failures() {
    let root = Root::new();
    root.create_data();
    let (status, body) = get(&root, "/api/whats-new").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, serde_json::json!({"offers": [], "count": 0}));

    fs::create_dir_all(root.data.join("data/scan-history.tsv")).unwrap();
    let (status, body) = get(&root, "/api/whats-new").await;
    assert_eq!(status, 500);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("scan history could not be read")
    );
    assert_eq!(body["offers"], serde_json::json!([]));
    assert_eq!(body["count"], 0);

    fs::remove_dir_all(root.data.join("data/scan-history.tsv")).unwrap();
    fs::create_dir_all(root.data.join("data/applications.md")).unwrap();
    root.write_history(&[scan_row(
        "https://example.test/unmatched",
        0,
        "test",
        "Engineer",
        "Some Co",
        "added",
        "Remote",
    )]);
    let (status, body) = get(&root, "/api/whats-new").await;
    assert_eq!(status, 500, "{body}");
    assert!(body["error"].as_str().unwrap().contains("directory"));
    fs::remove_dir_all(root.data.join("data/applications.md")).unwrap();

    fs::create_dir_all(root.data.join("reports/001-acme.md")).unwrap();
    write_tracker(
        &root,
        &[app_row(
            1,
            "Acme",
            "Staff Engineer",
            "[1](../reports/001-acme.md)",
            "",
        )],
    );
    root.write_history(&[scan_row(
        "https://boards.greenhouse.io/acme/jobs/2002",
        0,
        "greenhouse",
        "Staff Engineer",
        "Acme",
        "added",
        "Remote",
    )]);
    let (status, body) = get(&root, "/api/whats-new").await;
    assert_eq!(status, 500, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("001-acme.md could not be read")
    );
    assert_eq!(body["offers"], serde_json::json!([]));
    assert_eq!(body["count"], 0);
}
