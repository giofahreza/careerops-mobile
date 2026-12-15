pub mod capture;
pub mod config;
pub mod data_root;
pub mod origin_guard;
pub mod usage;

mod answer_planner;
mod answers;
mod appearance;
mod application_kit;
mod apply_browser;
mod apply_drive;
mod apply_fill;
mod apply_greenhouse;
mod apply_prefill;
mod apply_safety;
mod assistant;
mod assistant_chats;
mod browser_egress;
mod clis;
mod company_history;
mod cryptocurrencyjobs;
mod cv;
mod cv_checks;
mod cv_ingest;
mod cv_pdf;
mod cv_render;
mod cv_structure;
mod cv_studio;
mod doctor;
mod doctor_mcp;
mod documents;
mod experience_filter;
mod explore;
mod explore_add;
mod explore_ai;
mod explore_dedup;
mod fingerprint_core;
mod followup_cadence;
mod followups;
mod followups_log;
mod followups_override;
mod followups_seed;
mod hn_scan;
mod inbox_rank;
mod inbox_skip;
mod jd_archive;
mod jd_archive_audit;
mod jd_extract;
mod jd_fetch;
mod keyword_match;
mod larajobs;
mod linkedin_import;
mod listing_fingerprint;
mod liveness;
mod location_filter;
mod location_normalize;
mod logo;
mod memory;
mod nodesk;
mod output;
mod page_format;
mod patterns;
mod pdf_ready;
mod personalization;
mod pipeline;
mod portal_fix;
mod portals;
mod portals_verify;
mod posting_urls;
mod prep_progress;
mod privacy_guard;
mod profile;
mod quiet_companies;
mod report_shape;
mod role_change_radar;
mod run;
mod run_persist;
mod runs_save;
mod scan_feeds;
mod scan_run;
mod scan_run_log;
mod scheduled_jobs;
mod scheduler;
mod stats;
mod status;
mod storage;
mod table_freshness;
mod template_catalog;
mod template_edit;
mod template_preview;
mod tier_filter;
mod tracker;
mod tracker_delete;
mod tracker_write_registry;
mod trust_filter;
mod upskill;
mod version;
mod visa_filter;
mod whats_new;
mod workplace_policy;
mod zoho_recruit;

pub use apply_browser::ApplySessionManager;

use std::path::PathBuf;

use axum::{
    Router, middleware,
    routing::{get, patch, post},
};

#[derive(Clone)]
pub struct AppState {
    pub data_root: Option<PathBuf>,
    pub code_root: Option<PathBuf>,
    pub data_root_refusal: Option<String>,
    pub profile_override: Option<PathBuf>,
    pub portals_override: Option<PathBuf>,
    pub followups_override: Option<PathBuf>,
    pub scheduled_jobs_override: Option<PathBuf>,
    pub jd_pdf_worker_executable: Option<PathBuf>,
    pub usage: usage::UsageService,
    pub apply_sessions: ApplySessionManager,
}

pub fn app(policy: origin_guard::AccessPolicy) -> Router {
    app_with_data_root(policy, PathBuf::from("."))
}

pub fn app_with_data_root(policy: origin_guard::AccessPolicy, data_root: PathBuf) -> Router {
    app_with_roots(
        policy,
        Ok(data_root::DataRoots {
            code_root: data_root.clone(),
            data_root,
        }),
    )
}

pub fn app_with_data_root_and_apply_sessions(
    policy: origin_guard::AccessPolicy,
    data_root: PathBuf,
    apply_sessions: ApplySessionManager,
) -> Router {
    app_with_roots_and_apply_sessions(
        policy,
        Ok(data_root::DataRoots {
            code_root: data_root.clone(),
            data_root,
        }),
        apply_sessions,
    )
}

pub fn app_with_roots_and_apply_sessions(
    policy: origin_guard::AccessPolicy,
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
    apply_sessions: ApplySessionManager,
) -> Router {
    let mut state = state_from_roots(roots);
    state.profile_override = profile_override_from_env();
    state.portals_override = portals_override_from_env();
    state.followups_override = followups_override_from_env();
    state.apply_sessions = apply_sessions;
    build_app(state, policy)
}

pub fn app_with_roots(
    policy: origin_guard::AccessPolicy,
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
) -> Router {
    let mut state = state_from_roots(roots);
    state.profile_override = profile_override_from_env();
    state.portals_override = portals_override_from_env();
    state.followups_override = followups_override_from_env();
    build_app(state, policy)
}

/// Build the server with an explicit usage scanner and plan CLI candidate list.
pub fn app_with_roots_and_usage(
    policy: origin_guard::AccessPolicy,
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
    usage: usage::UsageService,
) -> Router {
    let mut state = state_from_roots(roots);
    state.profile_override = profile_override_from_env();
    state.portals_override = portals_override_from_env();
    state.followups_override = followups_override_from_env();
    state.usage = usage;
    build_app(state, policy)
}

pub fn app_with_roots_and_profile_override(
    policy: origin_guard::AccessPolicy,
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
    profile_override: Option<PathBuf>,
) -> Router {
    let mut state = state_from_roots(roots);
    state.profile_override = profile_override;
    build_app(state, policy)
}

pub fn app_with_roots_and_followups_override(
    policy: origin_guard::AccessPolicy,
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
    followups_override: Option<PathBuf>,
) -> Router {
    let mut state = state_from_roots(roots);
    state.followups_override = followups_override;
    build_app(state, policy)
}

pub fn app_with_roots_and_file_overrides(
    policy: origin_guard::AccessPolicy,
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
    profile_override: Option<PathBuf>,
    portals_override: Option<PathBuf>,
) -> Router {
    let mut state = state_from_roots(roots);
    state.profile_override = profile_override;
    state.portals_override = portals_override;
    build_app(state, policy)
}

pub fn app_with_roots_and_jd_pdf_worker(
    policy: origin_guard::AccessPolicy,
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
    executable: PathBuf,
) -> Router {
    let mut state = state_from_roots(roots);
    state.jd_pdf_worker_executable = Some(executable);
    build_app(state, policy)
}

/// Build the server with an explicit scheduled-jobs JSON path.
pub fn app_with_roots_and_scheduled_jobs_override(
    policy: origin_guard::AccessPolicy,
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
    scheduled_jobs_override: Option<PathBuf>,
) -> Router {
    let mut state = state_from_roots(roots);
    state.scheduled_jobs_override = scheduled_jobs_override;
    build_app(state, policy)
}

fn state_from_roots(
    roots: Result<data_root::DataRoots, data_root::UnsafeDataRootError>,
) -> AppState {
    let (data_root, code_root, data_root_refusal) = match roots {
        Ok(roots) => (Some(roots.data_root), Some(roots.code_root), None),
        Err(error) => (None, None, Some(error.message)),
    };
    AppState {
        data_root,
        code_root,
        data_root_refusal,
        profile_override: None,
        portals_override: None,
        followups_override: None,
        scheduled_jobs_override: None,
        jd_pdf_worker_executable: None,
        usage: usage::UsageService::default(),
        apply_sessions: apply_browser::ApplySessionManager::default(),
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn profile_override_from_env() -> Option<PathBuf> {
    env_path("CAREER_OPS_PROFILE")
}

fn portals_override_from_env() -> Option<PathBuf> {
    env_path("CAREER_OPS_PORTALS")
}

fn followups_override_from_env() -> Option<PathBuf> {
    env_path("CAREER_OPS_FOLLOWUPS")
}

fn build_app(state: AppState, policy: origin_guard::AccessPolicy) -> Router {
    let request_policy = origin_guard::RequestPolicy::new(policy, state.data_root_refusal.clone());
    Router::new()
        .route("/api/answers", get(answers::get).post(answers::post))
        .route("/api/apply/close", post(apply_safety::close))
        .route("/api/apply/drive", post(apply_drive::post))
        .route("/api/apply/fill", post(apply_fill::post))
        .route("/api/apply/prefill", post(apply_prefill::post))
        .route("/api/apply/session", post(apply_safety::session))
        .route(
            "/api/application-kit",
            get(application_kit::get)
                .post(application_kit::post)
                .patch(application_kit::patch),
        )
        .route(
            "/api/assistant/chats",
            get(assistant_chats::get)
                .put(assistant_chats::put)
                .delete(assistant_chats::delete),
        )
        .route("/api/assistant", post(assistant::post))
        .route("/api/appearance", get(appearance::get).put(appearance::put))
        .route("/api/clis", get(clis::get))
        .route("/api/company-history", get(company_history::get))
        .route(
            "/api/company-history/cards",
            get(company_history::get_cards),
        )
        .route(
            "/api/company-history/signals",
            get(company_history::get_signals),
        )
        .route(
            "/api/reposts",
            get(company_history::get_reposts).post(company_history::post_reposts),
        )
        .route("/api/cover-pdf", get(cv_pdf::get_cover))
        .route("/api/cv/ingest", post(cv_ingest::post))
        .route("/api/cv", get(cv::get).post(cv::post))
        .route(
            "/api/cv-studio/{n}",
            get(cv_studio::get)
                .put(cv_studio::put)
                .post(cv_studio::post),
        )
        .route("/api/cv-studio/{n}/rewrite", post(cv_studio::rewrite))
        .route("/api/cv-pdf", get(cv_pdf::get))
        .route("/api/cv-reveal", post(cv_pdf::post_reveal))
        .route("/api/doctor", get(doctor::get))
        .route("/api/documents", get(documents::get))
        .route("/api/explore/add", post(explore_add::post))
        .route("/api/explore/ai", post(explore_ai::post))
        .route("/api/explore", post(explore::post))
        .route("/api/followups", get(followups::get))
        .route(
            "/api/followups/cadence",
            get(followup_cadence::get).post(followup_cadence::post),
        )
        .route(
            "/api/followups/log",
            post(followups_log::post).delete(followups_log::delete),
        )
        .route(
            "/api/followups/override",
            post(followups_override::post).delete(followups_override::delete),
        )
        .route("/api/followups/seed", post(followups_seed::post))
        .route("/api/inbox/skip", post(inbox_skip::post))
        .route("/api/jd/extract", post(jd_extract::post))
        .route("/api/jd-archive", get(jd_archive_audit::get))
        .route("/api/liveness/check", post(liveness::post))
        .route(
            "/api/keyword-match",
            get(keyword_match::get).post(keyword_match::post),
        )
        .route("/api/linkedin-import", post(linkedin_import::post))
        .route("/api/logo", get(logo::get))
        .route("/api/memory", get(memory::get).post(memory::post))
        .route("/api/output", get(output::get))
        .route(
            "/api/page-format",
            get(page_format::get).post(page_format::post),
        )
        .route("/api/patterns", get(patterns::get))
        .route("/api/pdf-ready", post(pdf_ready::post))
        .route(
            "/api/personalization",
            get(personalization::get).post(personalization::post),
        )
        .route("/api/pipeline", get(pipeline::get))
        .route(
            "/api/pipeline/capture",
            get(capture::get_capture).post(capture::post_pipeline),
        )
        .route("/api/portals", post(portals::post))
        .route("/api/portals/verify", get(portals_verify::get))
        .route(
            "/api/prep-progress",
            get(prep_progress::get).put(prep_progress::put),
        )
        .route("/api/profile", post(profile::post))
        .route("/api/quiet-companies", get(quiet_companies::get))
        .route("/api/report/shape", get(report_shape::get))
        .route("/api/role-change-radar", post(role_change_radar::post))
        .route("/api/run", post(run::post))
        .route("/api/runs/save", post(runs_save::post))
        .route("/api/scheduler", get(scheduler::get).post(scheduler::post))
        .route(
            "/api/scheduled-jobs",
            get(scheduled_jobs::get).post(scheduled_jobs::post),
        )
        .route(
            "/api/scheduled-jobs/{id}",
            patch(scheduled_jobs::patch).delete(scheduled_jobs::delete),
        )
        .route("/api/scheduled-jobs/{id}/run", post(scheduled_jobs::run))
        .route("/api/scan/hn", post(hn_scan::post))
        .route("/api/scan/feeds", post(scan_feeds::post))
        .route("/api/scan/run", post(scan_run::post))
        .route("/api/templates", get(template_catalog::get))
        .route(
            "/api/templates/file",
            get(template_edit::get).put(template_edit::put),
        )
        .route(
            "/api/templates/default",
            post(template_catalog::set_default),
        )
        .route("/api/templates/duplicate", post(template_edit::duplicate))
        .route("/api/templates/delete", post(template_edit::delete))
        .route("/api/templates/rename", post(template_edit::rename))
        .route("/api/templates/preview", get(template_preview::get))
        .route("/api/stats", get(stats::get))
        .route("/api/table-freshness", get(table_freshness::get))
        .route("/api/status", post(status::post))
        .route("/api/tracker/delete", post(tracker_delete::post))
        .route("/api/usage", get(usage::get))
        .route("/api/upskill/report", post(upskill::post_report))
        .route("/api/upskill", get(upskill::get).post(upskill::post))
        .route("/api/version", get(version::get_version))
        .route("/api/whats-new", get(whats_new::get))
        .with_state(state)
        .layer(middleware::from_fn_with_state(
            request_policy,
            origin_guard::enforce,
        ))
}

pub fn run_jd_pdf_worker() -> Result<(), Box<dyn std::error::Error>> {
    jd_extract::run_pdf_worker()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("career-ops-server-lib-{}-{id}", std::process::id()));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        fn app(&self, policy: origin_guard::AccessPolicy) -> Router {
            app_with_data_root(policy, self.0.clone())
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn request(
        app: Router,
        method: Method,
        uri: &str,
        host: &str,
        origin: Option<&str>,
        fetch_site: Option<&str>,
        body: &[u8],
        content_length: Option<usize>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", host)
            .header("content-type", "application/json");
        if let Some(origin) = origin {
            builder = builder.header("origin", origin);
        }
        if let Some(fetch_site) = fetch_site {
            builder = builder.header("sec-fetch-site", fetch_site);
        }
        if let Some(content_length) = content_length {
            builder = builder.header("content-length", content_length);
        }
        let response = app
            .oneshot(builder.body(Body::from(body.to_vec())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn unsafe_roots(message: &str) -> data_root::UnsafeDataRootError {
        data_root::UnsafeDataRootError {
            root: PathBuf::from("/tmp/career-ops-unsafe-root"),
            source: "CAREER_OPS_ROOT".to_owned(),
            message: message.to_owned(),
        }
    }

    #[tokio::test]
    async fn appearance_get_returns_null_until_settings_are_saved() {
        let root = TempRoot::new();
        let (status, value) = request(
            root.app(origin_guard::AccessPolicy::default()),
            Method::GET,
            "/api/appearance",
            "127.0.0.1:3000",
            None,
            None,
            b"",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(value.is_null());
    }

    #[tokio::test]
    async fn appearance_put_normalizes_and_atomically_persists_settings() {
        let root = TempRoot::new();
        let body = json!({
            "uiSize": 145.4,
            "previewSize": 79,
            "width": "full",
            "fonts": {
                "ui": {"kind": "system", "family": "Inter"},
                "code": {"kind": "system", "family": "<bad>"}
            }
        })
        .to_string();
        let (status, response) = request(
            root.app(origin_guard::AccessPolicy::default()),
            Method::PUT,
            "/api/appearance",
            "127.0.0.1:3000",
            None,
            None,
            body.as_bytes(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response, json!({"ok": true}));
        let saved: Value =
            serde_json::from_slice(&fs::read(root.0.join("config/ui-appearance.json")).unwrap())
                .unwrap();
        assert_eq!(saved["uiSize"], 140);
        assert_eq!(saved["previewSize"], 80);
        assert_eq!(saved["width"], "full");
        assert_eq!(saved["fonts"]["ui"]["family"], "Inter");
        assert!(saved["fonts"].get("code").is_none());
    }

    #[tokio::test]
    async fn appearance_put_rejects_non_objects_and_oversized_content_lengths() {
        let root = TempRoot::new();
        let app = root.app(origin_guard::AccessPolicy::default());
        let (status, response) = request(
            app.clone(),
            Method::PUT,
            "/api/appearance",
            "127.0.0.1:3000",
            None,
            None,
            b"[]",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(response["error"].as_str().unwrap().contains("JSON object"));

        let (status, response) = request(
            app,
            Method::PUT,
            "/api/appearance",
            "127.0.0.1:3000",
            None,
            None,
            b"{}",
            Some(appearance::MAX_APPEARANCE_BYTES + 1),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(response["error"], "Appearance settings are too large.");
    }

    #[tokio::test]
    async fn appearance_does_not_replace_a_damaged_user_file() {
        let root = TempRoot::new();
        let file = root.0.join("config/ui-appearance.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"{damaged").unwrap();
        let (status, response) = request(
            root.app(origin_guard::AccessPolicy::default()),
            Method::PUT,
            "/api/appearance",
            "127.0.0.1:3000",
            None,
            None,
            br#"{"width":"full"}"#,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("could not be read")
        );
        assert_eq!(fs::read(file).unwrap(), b"{damaged");
    }

    #[test]
    fn default_listener_stays_on_loopback_and_allowlists_narrowly_widen_it() {
        let local = config::ServerConfig::from_values(None, None, None).unwrap();
        assert_eq!(local.addr.to_string(), "127.0.0.1:3000");
        assert!(!local.policy.allows_non_loopback_hosts());

        let pinned =
            config::ServerConfig::from_values(Some("192.0.2.10"), None, Some("4100")).unwrap();
        assert_eq!(pinned.addr.to_string(), "192.0.2.10:4100");
        assert!(pinned.policy.allows_non_loopback_hosts());

        let named =
            config::ServerConfig::from_values(Some("dashboard.example"), None, None).unwrap();
        assert_eq!(named.addr.to_string(), "0.0.0.0:3000");
        assert!(named.policy.allows_non_loopback_hosts());
    }

    #[test]
    fn unsafe_or_malformed_host_allowlists_fail_closed() {
        for value in ["true", "0.0.0.0", "http://example.test", "bad..host"] {
            assert!(config::ServerConfig::from_values(Some(value), None, None).is_err());
        }
    }

    #[tokio::test]
    async fn origin_guard_runs_before_data_root_errors_and_doctor_can_report_the_refusal() {
        let app = app_with_roots(
            origin_guard::AccessPolicy::default(),
            Err(unsafe_roots("unsafe data root")),
        );
        let (status, response) = request(
            app.clone(),
            Method::GET,
            "/api/version",
            "127.0.0.1:3000",
            Some("https://attacker.example"),
            Some("cross-site"),
            b"",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(response["error"].as_str().unwrap().contains("cross-origin"));

        let (status, response) = request(
            app.clone(),
            Method::GET,
            "/api/version",
            "127.0.0.1:3000",
            None,
            None,
            b"",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(response["error"], "unsafe data root");

        let (status, _) = request(
            app,
            Method::GET,
            "/api/doctor",
            "127.0.0.1:3000",
            None,
            None,
            b"",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn unsafe_data_root_is_a_guarded_http_error_instead_of_a_server_start_failure() {
        let app = app_with_roots(
            origin_guard::AccessPolicy::default(),
            Err(unsafe_roots("unsafe data root")),
        );
        let (status, response) = request(
            app,
            Method::GET,
            "/api/answers",
            "127.0.0.1:3000",
            None,
            None,
            b"",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(response["error"], "unsafe data root");
    }

    #[tokio::test]
    async fn version_route_rejects_cross_site_requests() {
        let root = TempRoot::new();
        let (status, response) = request(
            root.app(origin_guard::AccessPolicy::default()),
            Method::GET,
            "/api/version",
            "127.0.0.1:3000",
            Some("https://attacker.example"),
            Some("cross-site"),
            b"",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(response["error"].as_str().unwrap().contains("cross-origin"));
    }

    #[tokio::test]
    async fn version_route_rejects_non_loopback_hosts_by_default() {
        let root = TempRoot::new();
        let (status, response) = request(
            root.app(origin_guard::AccessPolicy::default()),
            Method::GET,
            "/api/version",
            "dashboard.example",
            None,
            None,
            b"",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("host is not allowed")
        );
    }

    #[tokio::test]
    async fn version_route_returns_the_legacy_json_fields() {
        let root = TempRoot::new();
        let (status, response) = request(
            root.app(origin_guard::AccessPolicy::default()),
            Method::GET,
            "/api/version",
            "127.0.0.1:3000",
            None,
            None,
            b"",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response["version"],
            format!("rust {}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(response["coreVersion"], env!("CARGO_PKG_VERSION"));
        assert!(response["channel"].is_string());
        assert!(response["sha"].is_string());
    }
}
