use std::{
    collections::HashMap,
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::Mutex,
    time::{sleep, timeout},
};
use url::Url;

use crate::{apply_safety, browser_egress::BrowserEgressProxy};

const SESSION_TTL: Duration = Duration::from_secs(15 * 60);
const DRIVER_START_TIMEOUT: Duration = Duration::from_secs(15);
const WEBDRIVER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_APPLY_FRAME_PATHS: usize = 64;
const MAX_APPLY_DRIVE_CONTROLS: usize = 280;
const NO_FORM_MESSAGE: &str = "Couldn't find a fillable form on this page. If it's a job description, open its “Apply” form and paste that URL.";
const LOGIN_WALL_MESSAGE: &str = "This page wants you to sign in or create an account first. Open it directly, log in, then paste the actual application-form URL here.";

#[derive(Clone)]
pub struct ApplySessionManager {
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<LiveSession>>>>>,
    enabled: bool,
}

impl Default for ApplySessionManager {
    fn default() -> Self {
        Self {
            sessions: Arc::default(),
            enabled: true,
        }
    }
}

struct LiveSession {
    created_at: Instant,
    original_url: String,
    browser: Option<WebDriverSession>,
    title: String,
    fields: Vec<Value>,
    handoff_hosts: Vec<String>,
    written: HashMap<String, String>,
    uploads: Vec<TemporaryUpload>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ApplyPrefillSnapshot {
    pub(crate) title: String,
    pub(crate) fields: Vec<Value>,
}

pub(crate) struct ApplyFillRequest<'a> {
    pub(crate) id: &'a str,
    pub(crate) body: &'a Map<String, Value>,
    pub(crate) answers: &'a Map<String, Value>,
    pub(crate) edited: &'a [String],
    pub(crate) profile: &'a serde_yaml_ng::Value,
    pub(crate) cv_attachment: Option<(&'a Path, &'a str)>,
    pub(crate) request_handoff: bool,
}

impl ApplySessionManager {
    pub fn without_browser() -> Self {
        Self {
            sessions: Arc::default(),
            enabled: false,
        }
    }

    pub async fn open(
        &self,
        raw_url: &str,
        body: &Map<String, Value>,
        handoff_hosts: &[String],
    ) -> Result<Value, (StatusCode, String)> {
        if !self.enabled {
            return Err((
                StatusCode::NOT_IMPLEMENTED,
                "application browser sessions are not available in this Rust build".to_owned(),
            ));
        }
        self.prune_expired().await;
        let browser = WebDriverSession::launch().await?;
        self.open_with_browser(browser, raw_url, body, handoff_hosts)
            .await
    }

    async fn open_with_browser(
        &self,
        browser: WebDriverSession,
        raw_url: &str,
        body: &Map<String, Value>,
        handoff_hosts: &[String],
    ) -> Result<Value, (StatusCode, String)> {
        let egress = browser.egress_refused_private_destination();
        if let Err(message) = browser.navigate(raw_url).await {
            let blocked = browser.egress_refused_private_destination();
            browser.close().await;
            return Err((
                if blocked {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                if blocked {
                    "This application URL is not allowed".to_owned()
                } else {
                    message
                },
            ));
        }
        if browser.egress_refused_private_destination() && !egress {
            browser.close().await;
            return Err((
                StatusCode::BAD_REQUEST,
                "This application URL is not allowed".to_owned(),
            ));
        }

        let mut landed_url = browser
            .current_url()
            .await
            .unwrap_or_else(|_| raw_url.to_owned());
        if let Ok(landed) = Url::parse(&landed_url)
            && let Some(value) =
                apply_safety::unsupported_session_value(&landed, body, handoff_hosts, true)
        {
            browser.close().await;
            return Ok(value);
        }
        if apply_safety::parse_allowed_url(&landed_url).is_none() {
            browser.close().await;
            return Err((
                StatusCode::BAD_REQUEST,
                "This application URL is not allowed".to_owned(),
            ));
        }
        if let Some(message) = browser.initial_navigation_failure(&landed_url).await {
            browser.close().await;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, message));
        }

        let consent_dismissed = browser.dismiss_consent().await;
        let mut extraction = browser
            .extract_form()
            .await
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        if !looks_like_application_form(&extraction.fields) {
            for step in 1..=3 {
                let _ = browser
                    .execute_value(&format!("window.scrollTo(0, {})", step * 1200))
                    .await;
                sleep(Duration::from_millis(250)).await;
            }
            let _ = browser.execute_value("window.scrollTo(0, 0)").await;
            sleep(Duration::from_millis(400)).await;
            extraction = browser
                .extract_form()
                .await
                .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        }
        if !looks_like_application_form(&extraction.fields) && !json_truthy(body.get("_noApplyBtn"))
        {
            let hrefs = browser.application_hrefs().await;
            if let Some(href) = hrefs.into_iter().find(|href| is_application_href(href))
                && let Some(target) = apply_safety::parse_allowed_url(&href)
            {
                if let Some(value) =
                    apply_safety::unsupported_session_value(&target, body, handoff_hosts, true)
                {
                    browser.close().await;
                    return Ok(value);
                }

                let before_url = landed_url.clone();
                let navigation = browser.navigate(&href).await;
                if browser.egress_refused_private_destination() {
                    browser.close().await;
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "This application URL is not allowed".to_owned(),
                    ));
                }
                let navigated_url = match browser.current_url().await {
                    Ok(url) => url,
                    Err(message) => {
                        browser.close().await;
                        return Err((StatusCode::INTERNAL_SERVER_ERROR, message));
                    }
                };
                if navigation.is_ok() || navigated_url != before_url {
                    landed_url = navigated_url;
                    if let Ok(landed) = Url::parse(&landed_url)
                        && let Some(value) = apply_safety::unsupported_session_value(
                            &landed,
                            body,
                            handoff_hosts,
                            true,
                        )
                    {
                        browser.close().await;
                        return Ok(value);
                    }
                    if apply_safety::parse_allowed_url(&landed_url).is_none() {
                        browser.close().await;
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "This application URL is not allowed".to_owned(),
                        ));
                    }
                    extraction = browser
                        .extract_form()
                        .await
                        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
                }
            }
        }
        if !looks_like_application_form(&extraction.fields) && !json_truthy(body.get("_noApplyBtn"))
        {
            let _ = browser.drop_new_tabs().await;
            let trigger_nonce = random_uuid()?;
            let trigger = browser
                .prepare_apply_trigger(&trigger_nonce)
                .await
                .unwrap_or(Value::Null);
            if trigger["action"] == "click" {
                let mut may_click = true;
                if let Some(href) = trigger.get("href").and_then(Value::as_str)
                    && !href.is_empty()
                    && let Ok(base) = Url::parse(&landed_url)
                    && let Ok(target) = base.join(href)
                    && matches!(target.scheme(), "http" | "https")
                {
                    if let Some(value) =
                        apply_safety::unsupported_session_value(&target, body, handoff_hosts, true)
                    {
                        let _ = browser.clear_apply_trigger(&trigger_nonce).await;
                        browser.close().await;
                        return Ok(value);
                    }
                    if apply_safety::parse_allowed_url(target.as_str()).is_none() {
                        may_click = false;
                    }
                }

                if may_click {
                    let _ = browser.click_apply_trigger(&trigger_nonce).await;
                    sleep(Duration::from_millis(800)).await;
                    if browser.egress_refused_private_destination() {
                        browser.close().await;
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "This application URL is not allowed".to_owned(),
                        ));
                    }
                    landed_url = match browser.current_url().await {
                        Ok(url) => url,
                        Err(message) => {
                            browser.close().await;
                            return Err((StatusCode::INTERNAL_SERVER_ERROR, message));
                        }
                    };
                    if let Ok(landed) = Url::parse(&landed_url)
                        && let Some(value) = apply_safety::unsupported_session_value(
                            &landed,
                            body,
                            handoff_hosts,
                            true,
                        )
                    {
                        browser.close().await;
                        return Ok(value);
                    }
                    if apply_safety::parse_allowed_url(&landed_url).is_none() {
                        browser.close().await;
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "This application URL is not allowed".to_owned(),
                        ));
                    }
                    extraction = browser
                        .extract_form()
                        .await
                        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
                } else {
                    let _ = browser.clear_apply_trigger(&trigger_nonce).await;
                }
            }
        }
        if !extraction.fields.is_empty() {
            let frame_path = field_frame_path(&extraction.fields[0]);
            let mut final_urls = browser.current_url().await.into_iter().collect::<Vec<_>>();
            if let Ok(frame_url) = browser.current_url_in_frame(&frame_path).await {
                final_urls.push(frame_url);
            }
            let refused = final_urls.into_iter().find_map(|current| {
                Url::parse(&current).ok().and_then(|url| {
                    apply_safety::unsupported_session_value(&url, body, handoff_hosts, true)
                })
            });
            if let Some(value) = refused {
                browser.close().await;
                return Ok(value);
            }
        }
        crate::apply_greenhouse::enrich_fields(raw_url, &mut extraction.fields).await;
        if !looks_like_application_form(&extraction.fields) {
            let signal = browser.page_signal().await.unwrap_or_default();
            let issue = classify_empty(&signal, &landed_url);
            if issue.code == "no-form"
                && body
                    .get("cliId")
                    .and_then(Value::as_str)
                    .is_some_and(|cli_id| !cli_id.is_empty())
            {
                let screenshot = browser.screenshot().await.ok();
                let title = if extraction.title.trim().is_empty() {
                    if signal.title.trim().is_empty() {
                        "Application".to_owned()
                    } else {
                        signal.title.clone()
                    }
                } else {
                    extraction.title.clone()
                };
                let id = format!("apply-{}", random_uuid()?);
                let session_id = id.clone();
                let session_title = title.clone();
                let response = json!({
                    "id": id,
                    "title": title,
                    "fields": [],
                    "shots": screenshot.map(|shot| vec![format!("data:image/png;base64,{shot}")]).unwrap_or_default(),
                    "issues": [],
                    "needsDrive": true,
                });
                self.sessions.lock().await.insert(
                    session_id,
                    Arc::new(Mutex::new(LiveSession {
                        created_at: Instant::now(),
                        original_url: raw_url.to_owned(),
                        browser: Some(browser),
                        title: session_title,
                        fields: Vec::new(),
                        handoff_hosts: handoff_hosts.to_vec(),
                        written: HashMap::new(),
                        uploads: Vec::new(),
                    })),
                );
                return Ok(response);
            }
            browser.close().await;
            return Err((StatusCode::INTERNAL_SERVER_ERROR, issue.message));
        }

        let screenshot = browser.screenshot().await.ok();
        let title = if extraction.title.trim().is_empty() {
            "Application".to_owned()
        } else {
            extraction.title
        };
        let mut issues = apply_issues(
            &extraction.fields,
            &browser.page_signal().await.unwrap_or_default(),
        );
        if consent_dismissed {
            issues.insert(
                0,
                json!({
                    "level": "info",
                    "code": "consent-dismissed",
                    "message": "Dismissed a cookie banner to reach the form."
                }),
            );
        }
        let id = format!("apply-{}", random_uuid()?);
        let mut response = json!({
            "id": id,
            "title": title.clone(),
            "fields": extraction.fields,
            "shots": screenshot.map(|shot| vec![format!("data:image/png;base64,{shot}")]).unwrap_or_default(),
            "issues": issues,
            "cvAttached": false,
        });
        if response["title"].as_str().is_none_or(str::is_empty) {
            response["title"] = Value::String("Application".to_owned());
        }
        let session_fields = extraction.fields.clone();
        self.sessions.lock().await.insert(
            id,
            Arc::new(Mutex::new(LiveSession {
                created_at: Instant::now(),
                original_url: raw_url.to_owned(),
                browser: Some(browser),
                title: title.clone(),
                fields: session_fields,
                handoff_hosts: handoff_hosts.to_vec(),
                written: HashMap::new(),
                uploads: Vec::new(),
            })),
        );
        Ok(response)
    }

    pub async fn close(&self, id: &str) {
        let session = self.sessions.lock().await.remove(id);
        if let Some(session) = session {
            let browser = session.lock().await.browser.take();
            if let Some(browser) = browser {
                browser.close().await;
            }
        }
    }

    pub(crate) async fn prefill_snapshot(&self, id: &str) -> Option<ApplyPrefillSnapshot> {
        self.prune_expired().await;
        let session = self.sessions.lock().await.get(id).cloned()?;
        let live = session.lock().await;
        Some(ApplyPrefillSnapshot {
            title: live.title.clone(),
            fields: live.fields.clone(),
        })
    }

    pub(crate) async fn drive_eval(
        &self,
        id: &str,
        script: &str,
        args: Vec<Value>,
    ) -> Result<Value, String> {
        self.prune_expired().await;
        let session = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let live = session.lock().await;
        let browser = live
            .browser
            .as_ref()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        browser.execute_with_args(script, args).await
    }

    pub(crate) async fn drive_snapshot(&self, id: &str, script: &str) -> Result<Value, String> {
        self.prune_expired().await;
        let session = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let live = session.lock().await;
        let browser = live
            .browser
            .as_ref()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let preferred_path = live.fields.first().map(field_frame_path);
        browser
            .drive_snapshot(script, preferred_path.as_deref())
            .await
    }

    pub(crate) async fn drive_eval_for_control(
        &self,
        id: &str,
        script: &str,
        args: Vec<Value>,
        control: &Value,
    ) -> Result<Value, String> {
        self.prune_expired().await;
        let session = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let live = session.lock().await;
        let browser = live
            .browser
            .as_ref()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        browser
            .execute_with_args_in_frame(script, args, &field_frame_path(control))
            .await
    }

    pub(crate) async fn drive_screenshot(&self, id: &str) -> Result<String, String> {
        self.prune_expired().await;
        let session = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let live = session.lock().await;
        let browser = live
            .browser
            .as_ref()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        browser.screenshot().await
    }

    pub(crate) async fn drive_form_ready(&self, id: &str) -> Result<bool, String> {
        self.prune_expired().await;
        let session = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let mut live = session.lock().await;
        let browser = live
            .browser
            .as_ref()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let extraction = browser.extract_form().await?;
        if looks_like_application_form(&extraction.fields) {
            live.title = extraction.title;
            live.fields = extraction.fields;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) async fn drive_finalize(&self, id: &str) -> Result<Option<Value>, String> {
        self.prune_expired().await;
        let session = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let mut live = session.lock().await;
        let browser = live
            .browser
            .as_ref()
            .ok_or_else(|| "apply session not found (it may have expired)".to_owned())?;
        let mut extraction = browser.extract_form().await?;
        crate::apply_greenhouse::enrich_fields(&live.original_url, &mut extraction.fields).await;
        if !looks_like_application_form(&extraction.fields) {
            return Ok(None);
        }
        let signal = browser.page_signal().await.unwrap_or_default();
        let title = if extraction.title.trim().is_empty() {
            "Application".to_owned()
        } else {
            extraction.title
        };
        let issues = apply_issues(&extraction.fields, &signal);
        live.title = title.clone();
        live.fields = extraction.fields.clone();
        Ok(Some(json!({
            "title": title,
            "fields": extraction.fields,
            "issues": issues
        })))
    }

    pub(crate) async fn drive_refusal(&self, id: &str, body: &Map<String, Value>) -> Option<Value> {
        self.prune_expired().await;
        let session = self.sessions.lock().await.get(id).cloned()?;
        let live = session.lock().await;
        let browser = live.browser.as_ref()?;
        let mut current_urls = browser.current_url().await.into_iter().collect::<Vec<_>>();
        if let Ok(extraction) = browser.extract_form().await
            && let Some(field) = extraction.fields.first()
        {
            let frame_path = field_frame_path(field);
            if !frame_path.is_empty()
                && let Ok(url) = browser.current_url_in_frame(&frame_path).await
            {
                current_urls.push(url);
            }
        }
        let refused = current_urls.into_iter().find_map(|current| {
            Url::parse(&current).ok().and_then(|url| {
                apply_safety::unsupported_session_value(&url, body, &live.handoff_hosts, true)
            })
        });
        drop(live);
        if refused.is_some() {
            self.close(id).await;
        }
        refused
    }

    #[cfg(test)]
    pub(crate) async fn insert_test_session(&self, id: &str, title: &str, fields: Vec<Value>) {
        self.sessions.lock().await.insert(
            id.to_owned(),
            Arc::new(Mutex::new(LiveSession {
                created_at: Instant::now(),
                original_url: String::new(),
                browser: None,
                title: title.to_owned(),
                fields,
                handoff_hosts: Vec::new(),
                written: HashMap::new(),
                uploads: Vec::new(),
            })),
        );
    }

    pub(crate) async fn fill(
        &self,
        request: ApplyFillRequest<'_>,
    ) -> Result<Value, (StatusCode, String)> {
        let ApplyFillRequest {
            id,
            body,
            answers,
            edited,
            profile,
            cv_attachment,
            request_handoff,
        } = request;
        let session = self.sessions.lock().await.get(id).cloned().ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "apply session not found (it may have expired)".to_owned(),
            )
        })?;
        if !self.enabled {
            return Err((
                StatusCode::NOT_IMPLEMENTED,
                "application browser sessions are not available in this Rust build".to_owned(),
            ));
        }

        let mut live = session.lock().await;
        let browser = live.browser.as_ref().ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "apply session not found (it may have expired)".to_owned(),
            )
        })?;
        let current_url = browser
            .current_url()
            .await
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        let Some(url) = apply_safety::parse_allowed_url(&current_url) else {
            drop(live);
            self.close(id).await;
            return Err((
                StatusCode::BAD_REQUEST,
                "This application URL is not allowed".to_owned(),
            ));
        };
        if let Some(value) =
            apply_safety::unsupported_session_value(&url, body, &live.handoff_hosts, true)
        {
            drop(live);
            self.close(id).await;
            return Ok(value);
        }

        let fields = live.fields.clone();
        let prepared = crate::apply_fill::prepare_answers(&fields, answers, edited, profile);
        let mut written = live.written.clone();
        if browser.password_present().await
            || fields.iter().any(|field| {
                field["type"] == "password"
                    || field["label"]
                        .as_str()
                        .is_some_and(|label| label.to_ascii_lowercase().contains("password"))
            })
        {
            return Ok(json!({
                "steps": [],
                "navigated": false,
                "issues": [{
                    "level": "block",
                    "code": "login-wall",
                    "message": "This page wants you to sign in or create an account first. Open it directly, log in, then paste the actual application-form URL here."
                }],
                "handedOff": false,
                "cvAttached": false
            }));
        }

        let start_path = url.path().to_owned();
        let mut steps = Vec::new();
        let resume_fields = fields
            .iter()
            .filter(|field| {
                field.get("type").and_then(Value::as_str) == Some("file")
                    && field
                        .get("label")
                        .and_then(Value::as_str)
                        .is_some_and(crate::apply_fill::is_resume_label)
            })
            .collect::<Vec<_>>();
        let temporary_upload = if resume_fields.is_empty() {
            None
        } else {
            cv_attachment.and_then(|(path, name)| make_temporary_upload(path, name).ok())
        };
        let mut upload_succeeded = false;
        if cv_attachment.is_some() {
            for field in resume_fields {
                let id = field.get("id").and_then(Value::as_str).unwrap_or_default();
                let label = field
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|label| !label.trim().is_empty())
                    .unwrap_or("Resume");
                let ok = if let Some(upload) = temporary_upload.as_ref() {
                    browser.upload_file(field, &upload.path).await
                } else {
                    false
                };
                upload_succeeded |= ok;
                let thumb = browser
                    .screenshot()
                    .await
                    .ok()
                    .map(|shot| format!("data:image/png;base64,{shot}"));
                let mut step = json!({
                    "fieldId": id,
                    "label": format!("{label} (CV attached)"),
                    "ok": ok
                });
                if let Some(thumb) = thumb {
                    step["thumb"] = Value::String(thumb);
                }
                steps.push(step);
            }
        }
        for field in &fields {
            let Some(field_id) = field.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(value) = prepared.get(field_id).filter(|value| !value.is_empty()) else {
                continue;
            };
            let kind = field.get("type").and_then(Value::as_str).unwrap_or("text");
            if kind == "file" {
                continue;
            }
            let label = field
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if kind == "checkbox" && is_consent_label(label) {
                steps.push(json!({
                    "fieldId": field_id,
                    "label": format!("{label} — you confirm"),
                    "ok": false
                }));
                continue;
            }
            let previous = written
                .get(field_id)
                .map(String::as_str)
                .unwrap_or_default();
            let ok = browser
                .fill_control(field, value, previous)
                .await
                .unwrap_or(false);
            if ok {
                written.insert(field_id.to_owned(), value.clone());
            }
            let thumb = browser
                .screenshot()
                .await
                .ok()
                .map(|shot| format!("data:image/png;base64,{shot}"));
            let mut step = json!({
                "fieldId": field_id,
                "label": label,
                "ok": ok
            });
            if let Some(thumb) = thumb {
                step["thumb"] = Value::String(thumb);
            }
            steps.push(step);
        }

        let readback = browser.readback(&fields, &prepared).await;
        let readback = match readback {
            Ok(value) => value,
            Err(_) => readback_failure(&fields),
        };
        let required_empty = string_list(readback.get("requiredEmpty"));
        let mut issues = readback_issues(&readback);
        let cv_resolved = cv_attachment.is_some();
        let gaps = handoff_gaps(&fields, &prepared, &steps, &required_empty, cv_resolved);
        for gap in &gaps {
            if !issues
                .iter()
                .any(|issue| issue["message"] == gap["message"])
            {
                issues.push(gap.clone());
            }
        }
        let handed_off = request_handoff && gaps.is_empty();
        if handed_off {
            let _ = browser.handoff().await;
        }
        let end_url = browser.current_url().await.unwrap_or(current_url);
        let end_path = Url::parse(&end_url)
            .map(|url| url.path().to_owned())
            .unwrap_or(end_url);
        if upload_succeeded && let Some(upload) = temporary_upload {
            live.uploads.push(upload);
        }
        live.written = written;
        Ok(json!({
            "steps": steps,
            "navigated": end_path != start_path,
            "issues": issues,
            "handedOff": handed_off,
            "cvAttached": cv_resolved
        }))
    }

    async fn prune_expired(&self) {
        let expired = {
            let mut sessions = self.sessions.lock().await;
            let expired = sessions
                .iter()
                .filter(|(_, session)| {
                    session
                        .try_lock()
                        .is_ok_and(|session| session.created_at.elapsed() >= SESSION_TTL)
                })
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            expired
                .iter()
                .filter_map(|id| sessions.remove(id))
                .collect::<Vec<_>>()
        };
        for session in expired {
            if let Some(browser) = session.lock().await.browser.take() {
                browser.close().await;
            }
        }
    }
}

struct WebDriverSession {
    client: reqwest::Client,
    base_url: String,
    session_id: String,
    driver: Option<Child>,
    egress: Option<BrowserEgressProxy>,
}

struct ExtractedForm {
    title: String,
    fields: Vec<Value>,
}

fn is_consent_label(label: &str) -> bool {
    static CONSENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(i (?:have )?read|i agree|i consent|i accept|consent to|privacy (?:notice|policy|statement)|terms|gdpr|data protection)\b").unwrap()
    });
    CONSENT.is_match(label)
}

fn normalize_apply_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn checkbox_selections(value: &str, options: &[String]) -> Vec<String> {
    let tidy = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let known = options
        .iter()
        .map(|option| tidy(option))
        .filter(|option| !option.is_empty())
        .collect::<Vec<_>>();
    let mut rest = tidy(value);
    if rest.is_empty() {
        return Vec::new();
    }
    let rest_key = normalize_apply_text(&rest);
    if let Some(exact) = known
        .iter()
        .find(|option| normalize_apply_text(option) == rest_key)
    {
        return vec![exact.clone()];
    }

    let mut longest_first = known.clone();
    longest_first.sort_by_key(|option| std::cmp::Reverse(option.encode_utf16().count()));
    let mut selected = Vec::new();
    while !rest.is_empty() {
        let rest_key = normalize_apply_text(&rest);
        let hit = longest_first.iter().find(|option| {
            let option_key = normalize_apply_text(option);
            rest_key == option_key || rest_key.starts_with(&format!("{option_key},"))
        });
        let Some(hit) = hit else {
            if let Some((piece, remainder)) = rest.split_once(',') {
                if !piece.trim().is_empty() {
                    selected.push(piece.trim().to_owned());
                }
                rest = tidy(remainder);
            } else {
                selected.push(rest);
                break;
            }
            continue;
        };

        selected.push(hit.clone());
        let option_key = normalize_apply_text(hit);
        if rest_key == option_key {
            break;
        }
        let Some(remainder) = rest_key
            .strip_prefix(&option_key)
            .and_then(|remainder| remainder.strip_prefix(','))
        else {
            selected.push(rest);
            break;
        };
        rest = tidy(remainder);
    }
    selected
}

fn pick_combobox_option(options: &[String], value: &str) -> Option<usize> {
    let wanted = normalize_apply_text(value);
    if wanted.is_empty() {
        return None;
    }
    let normalized = options
        .iter()
        .map(|option| normalize_apply_text(option))
        .collect::<Vec<_>>();
    if let Some(index) = normalized.iter().position(|option| option == &wanted) {
        return Some(index);
    }
    let pattern = format!(
        r"(?:^|[^\p{{L}}\p{{N}}]){}(?:$|[^\p{{L}}\p{{N}}])",
        regex::escape(&wanted)
    );
    let matcher = Regex::new(&pattern).ok()?;
    let mut matches = normalized
        .iter()
        .enumerate()
        .filter(|(_, option)| matcher.is_match(option))
        .map(|(index, _)| index);
    let only = matches.next()?;
    matches.next().is_none().then_some(only)
}

fn required_empty_message(labels: &[String]) -> String {
    format!(
        "Required and still empty — you'll need to fill {}: {}{}.",
        if labels.len() > 1 { "these" } else { "this" },
        labels
            .iter()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .join(", "),
        if labels.len() > 4 { "…" } else { "" }
    )
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && seen.insert((*value).to_owned()))
        .map(str::to_owned)
        .collect()
}

fn diagnostic_message(prefix: &str, labels: &[String]) -> String {
    format!(
        "{prefix}{}{}.",
        labels
            .iter()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .join(", "),
        if labels.len() > 4 { "…" } else { "" }
    )
}

fn readback_issues(readback: &Value) -> Vec<Value> {
    let mut issues = Vec::new();
    let mismatches = string_list(readback.get("mismatches"));
    if !mismatches.is_empty() {
        issues.push(json!({
            "level": "warn",
            "code": "fill-mismatch",
            "message": diagnostic_message(
                "These answers didn't seem to land on the real form — check them: ",
                &mismatches,
            )
        }));
    }
    let required_empty = string_list(readback.get("requiredEmpty"));
    if !required_empty.is_empty() {
        issues.push(json!({
            "level": "warn",
            "code": "required-empty",
            "labels": required_empty,
            "message": required_empty_message(&string_list(readback.get("requiredEmpty")))
        }));
    }
    let unverified = string_list(readback.get("unverified"));
    if !unverified.is_empty() {
        issues.push(json!({
            "level": "warn",
            "code": "fill-unverified",
            "message": diagnostic_message(
                "Couldn't read these back, so they are not counted as pre-filled: ",
                &unverified,
            )
        }));
    } else if readback.get("readFailed") == Some(&Value::Bool(true)) {
        issues.push(json!({
            "level": "warn",
            "code": "fill-unverified",
            "message": "Couldn't read the form back, so it is not counted as pre-filled."
        }));
    }
    for error in string_list(readback.get("validationErrors"))
        .into_iter()
        .take(5)
    {
        issues.push(json!({
            "level": "warn",
            "code": "validation",
            "message": format!("The form flagged: “{error}”.")
        }));
    }
    issues
}

fn readback_failure(fields: &[Value]) -> Value {
    let unverified = fields
        .iter()
        .map(|field| {
            field
                .get("label")
                .and_then(Value::as_str)
                .filter(|label| !label.trim().is_empty())
                .unwrap_or("this field")
        })
        .collect::<Vec<_>>();
    json!({
        "requiredEmpty": [],
        "unverified": unverified,
        "readFailed": true
    })
}

fn handoff_gaps(
    fields: &[Value],
    answers: &HashMap<String, String>,
    steps: &[Value],
    unmet_labels: &[String],
    cv_resolved: bool,
) -> Vec<Value> {
    let unmet = unmet_labels
        .iter()
        .map(String::as_str)
        .collect::<std::collections::HashSet<_>>();
    let mut gaps = Vec::new();
    for field in fields {
        let label = field
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("this field");
        let id = field.get("id").and_then(Value::as_str).unwrap_or_default();
        let required = field.get("required").and_then(Value::as_bool) == Some(true);
        if required
            && let Some(kind) = crate::apply_fill::screening_kind(label)
            && (answers
                .get(id)
                .is_none_or(|answer| answer.trim().is_empty())
                || unmet.contains(label))
        {
            let lead = match kind {
                "sponsorship" => "Required sponsorship question is still empty",
                "authorization" => "Required work authorization question is still empty",
                _ => "Required compensation question is still empty",
            };
            gaps.push(json!({
                "level": "warn",
                "code": "screening-empty",
                "field": label,
                "message": format!("{lead} ({label}). Fill it on this page before the employer form opens.")
            }));
        }
        if field.get("type").and_then(Value::as_str) == Some("file")
            && crate::apply_fill::is_resume_label(label)
        {
            let step_ok = steps
                .iter()
                .any(|step| step["fieldId"] == id && step["ok"] == true);
            let must_have_file = cv_resolved || required;
            if must_have_file && (!cv_resolved || !step_ok || unmet.contains(label)) {
                let message = if cv_resolved {
                    format!(
                        "The tailored CV did not attach to {label}. The employer form stays on this page until that file is on the form."
                    )
                } else {
                    format!(
                        "No tailored CV was resolved for {label}, so nothing will be attached. Open the report in another tab and choose Generate tailored CV, then retry filling here. The employer form stays on this page until a file is attached."
                    )
                };
                gaps.push(json!({
                    "level": "warn",
                    "code": "resume-missing",
                    "field": label,
                    "message": message
                }));
            }
        }
    }
    gaps
}

impl WebDriverSession {
    async fn launch() -> Result<Self, (StatusCode, String)> {
        let driver_path = find_executable(
            "CAREER_OPS_CHROMEDRIVER",
            &["chromedriver", "chromedriver.exe"],
            &[],
        )
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The apply feature needs ChromeDriver. Install a matching ChromeDriver and set CAREER_OPS_CHROMEDRIVER or add chromedriver to PATH.".to_owned(),
            )
        })?;
        let chrome_path = find_chrome().ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The apply feature needs Google Chrome. Install Chrome and try again.".to_owned(),
            )
        })?;
        let temp_dir = writable_temp_dir().map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not find a writable temporary directory for Chrome: {error}"),
            )
        })?;
        let egress = BrowserEgressProxy::start().await.map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not start the browser egress filter: {error}"),
            )
        })?;
        let mut driver = Command::new(driver_path)
            .arg("--port=0")
            .arg("--allowed-ips=127.0.0.1")
            .env("TMPDIR", &temp_dir)
            .env("TEMP", &temp_dir)
            .env("TMP", &temp_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("could not start ChromeDriver: {error}"),
                )
            })?;
        let stdout = driver.stdout.take().ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "ChromeDriver did not provide startup output".to_owned(),
            )
        })?;
        let mut lines = BufReader::new(stdout).lines();
        let port = timeout(DRIVER_START_TIMEOUT, async {
            while let Some(line) = lines.next_line().await? {
                if let Some(port) = parse_started_port(&line) {
                    return Ok::<u16, std::io::Error>(port);
                }
            }
            Err(std::io::Error::other("ChromeDriver exited before startup"))
        })
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "ChromeDriver did not become ready within 15 seconds".to_owned(),
            )
        })?
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not start ChromeDriver: {error}"),
            )
        })?;
        tokio::spawn(
            async move { while lines.next_line().await.is_ok_and(|line| line.is_some()) {} },
        );

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(WEBDRIVER_TIMEOUT)
            .build()
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("could not initialize the browser controller: {error}"),
                )
            })?;
        let base_url = format!("http://127.0.0.1:{port}");
        let mut args = vec![
            "--proxy-bypass-list=<-loopback>".to_owned(),
            "--window-position=-3200,-3200".to_owned(),
            "--window-size=1280,940".to_owned(),
            "--no-default-browser-check".to_owned(),
        ];
        if cfg!(target_os = "linux")
            && env::var_os("DISPLAY").is_none()
            && env::var_os("WAYLAND_DISPLAY").is_none()
        {
            args.push("--headless=new".to_owned());
        }
        let proxy_address = egress.address();
        let capabilities = json!({
            "capabilities": {
                "alwaysMatch": {
                    "browserName": "chrome",
                    "pageLoadStrategy": "eager",
                    "proxy": {
                        "proxyType": "manual",
                        "httpProxy": proxy_address.to_string(),
                        "sslProxy": proxy_address.to_string(),
                    },
                    "goog:chromeOptions": {
                        "binary": chrome_path,
                        "args": args,
                    },
                    "goog:loggingPrefs": {"performance": "ALL"}
                }
            }
        });
        let response = webdriver_request(
            &client,
            &base_url,
            reqwest::Method::POST,
            "/session",
            Some(capabilities),
        )
        .await
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        let session_id = response
            .get("sessionId")
            .or_else(|| {
                response
                    .get("value")
                    .and_then(|value| value.get("sessionId"))
            })
            .and_then(Value::as_str)
            .ok_or_else(|| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "ChromeDriver did not return a browser session".to_owned(),
                )
            })?
            .to_owned();
        let session = Self {
            client,
            base_url,
            session_id,
            driver: Some(driver),
            egress: Some(egress),
        };
        let _ = session
            .command(
                reqwest::Method::POST,
                "/timeouts",
                Some(json!({ "implicit": 0, "pageLoad": 30_000, "script": 8_000 })),
            )
            .await;
        Ok(session)
    }

    async fn navigate(&self, url: &str) -> Result<(), String> {
        self.command(reqwest::Method::POST, "/url", Some(json!({ "url": url })))
            .await?;
        sleep(Duration::from_millis(1200)).await;
        let _ = self
            .execute_value("document.querySelectorAll('a[target],form[target]').forEach(e=>e.removeAttribute('target'))")
            .await;
        Ok(())
    }

    async fn initial_navigation_failure(&self, landed_url: &str) -> Option<String> {
        let logs = self
            .command(
                reqwest::Method::POST,
                "/log",
                Some(json!({ "type": "performance" })),
            )
            .await
            .ok()
            .and_then(|response| response.get("value").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        if let Some(response) = navigation_response_from_performance_log(&logs, landed_url) {
            return navigation_block_message(response.status, &response.headers);
        }

        self.execute_value(NAVIGATION_STATUS_SCRIPT)
            .await
            .ok()
            .and_then(|value| value.as_u64())
            .and_then(|status| u16::try_from(status).ok())
            .and_then(|status| navigation_block_message(status, &HashMap::new()))
    }

    async fn dismiss_consent(&self) -> bool {
        self.execute_with_args_in_frame(DISMISS_CONSENT_SCRIPT, Vec::new(), &[])
            .await
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    async fn application_hrefs(&self) -> Vec<String> {
        self.execute_with_args_in_frame(APPLICATION_LINKS_SCRIPT, Vec::new(), &[])
            .await
            .ok()
            .and_then(|value| value.as_array().cloned())
            .into_iter()
            .flatten()
            .take(20)
            .filter_map(|href| href.as_str().map(str::to_owned))
            .collect()
    }

    async fn drop_new_tabs(&self) -> Result<(), String> {
        self.execute_with_args_in_frame(DROP_NEW_TABS_SCRIPT, Vec::new(), &[])
            .await
            .map(|_| ())
    }

    async fn prepare_apply_trigger(&self, nonce: &str) -> Result<Value, String> {
        self.execute_with_args_in_frame(
            APPLY_TRIGGER_SCRIPT,
            vec![Value::String(nonce.to_owned())],
            &[],
        )
        .await
    }

    async fn click_apply_trigger(&self, nonce: &str) -> Result<bool, String> {
        let response = self
            .command(
                reqwest::Method::POST,
                "/element",
                Some(json!({
                    "using": "css selector",
                    "value": format!("[data-co-apply-trigger=\"{nonce}\"]")
                })),
            )
            .await?;
        let Some(element) = response
            .get("value")
            .and_then(webdriver_element_id)
            .map(str::to_owned)
        else {
            let _ = self.clear_apply_trigger(nonce).await;
            return Ok(false);
        };
        let result = self
            .command(
                reqwest::Method::POST,
                &format!("/element/{element}/click"),
                Some(json!({})),
            )
            .await
            .map(|_| true);
        let _ = self.clear_apply_trigger(nonce).await;
        result
    }

    async fn clear_apply_trigger(&self, nonce: &str) -> Result<(), String> {
        self.execute_with_args_in_frame(
            CLEAR_APPLY_TRIGGER_SCRIPT,
            vec![Value::String(nonce.to_owned())],
            &[],
        )
        .await
        .map(|_| ())
    }

    async fn current_url(&self) -> Result<String, String> {
        self.command(reqwest::Method::GET, "/url", None)
            .await?
            .get("value")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "could not read the opened application URL".to_owned())
    }

    async fn current_url_in_frame(&self, frame_path: &[usize]) -> Result<String, String> {
        self.execute_value_in_frame("return location.href", frame_path)
            .await?
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "could not read the application form frame URL".to_owned())
    }

    async fn drive_snapshot(
        &self,
        script: &str,
        preferred_path: Option<&[usize]>,
    ) -> Result<Value, String> {
        let mut paths = self.frame_paths().await?;
        if let Some(preferred_path) = preferred_path
            && !preferred_path.is_empty()
            && let Some(index) = paths.iter().position(|path| path == preferred_path)
        {
            let preferred = paths.remove(index);
            paths.insert(1, preferred);
        }

        let nonce = random_uuid().map_err(|(_, message)| message)?;
        let mut title = String::new();
        let mut url = String::new();
        let mut controls = Vec::new();
        for path in paths {
            if controls.len() >= MAX_APPLY_DRIVE_CONTROLS {
                break;
            }
            let value = match self
                .execute_with_args_in_frame(
                    script,
                    vec![json!(nonce), json!(frame_ref_key(&path))],
                    &path,
                )
                .await
            {
                Ok(value) => value,
                Err(error) if path.is_empty() => return Err(error),
                Err(_) => continue,
            };
            if path.is_empty() {
                title = value
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                url = value
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
            }
            let remaining = MAX_APPLY_DRIVE_CONTROLS.saturating_sub(controls.len());
            for mut control in value
                .get("controls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .take(remaining)
                .cloned()
            {
                if let Some(object) = control.as_object_mut() {
                    object.insert("framePath".to_owned(), json!(path));
                }
                controls.push(control);
            }
        }
        self.switch_to_default_frame().await?;
        Ok(json!({"title":title,"url":url,"controls":controls}))
    }

    async fn execute_value(&self, script: &str) -> Result<Value, String> {
        self.execute_with_args(script, Vec::new()).await
    }

    async fn execute_with_args(&self, script: &str, args: Vec<Value>) -> Result<Value, String> {
        let response = self
            .command(
                reqwest::Method::POST,
                "/execute/sync",
                Some(json!({ "script": script, "args": args })),
            )
            .await?;
        Ok(response.get("value").cloned().unwrap_or(Value::Null))
    }

    async fn switch_to_default_frame(&self) -> Result<(), String> {
        self.command(reqwest::Method::POST, "/frame", Some(json!({ "id": null })))
            .await?;
        Ok(())
    }

    async fn switch_to_frame_path(&self, path: &[usize]) -> Result<(), String> {
        self.switch_to_default_frame().await?;
        for index in path {
            let response = self
                .command(
                    reqwest::Method::POST,
                    "/elements",
                    Some(json!({ "using": "css selector", "value": "iframe,frame" })),
                )
                .await?;
            let frame = response
                .get("value")
                .and_then(Value::as_array)
                .and_then(|frames| frames.get(*index))
                .and_then(webdriver_element_id)
                .ok_or_else(|| "the application form frame is no longer available".to_owned())?;
            self.command(
                reqwest::Method::POST,
                "/frame",
                Some(json!({
                    "id": { "element-6066-11e4-a52e-4f735466cecf": frame }
                })),
            )
            .await?;
        }
        Ok(())
    }

    async fn execute_with_args_in_frame(
        &self,
        script: &str,
        args: Vec<Value>,
        frame_path: &[usize],
    ) -> Result<Value, String> {
        if let Err(error) = self.switch_to_frame_path(frame_path).await {
            let _ = self.switch_to_default_frame().await;
            return Err(error);
        }
        let result = self.execute_with_args(script, args).await;
        let reset = self.switch_to_default_frame().await;
        match (result, reset) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    async fn execute_value_in_frame(
        &self,
        script: &str,
        frame_path: &[usize],
    ) -> Result<Value, String> {
        self.execute_with_args_in_frame(script, Vec::new(), frame_path)
            .await
    }

    async fn frame_paths(&self) -> Result<Vec<Vec<usize>>, String> {
        let mut paths = vec![Vec::new()];
        let mut cursor = 0;
        while cursor < paths.len() && paths.len() < MAX_APPLY_FRAME_PATHS {
            let path = paths[cursor].clone();
            cursor += 1;
            if self.switch_to_frame_path(&path).await.is_err() {
                continue;
            }
            let frames = self
                .command(
                    reqwest::Method::POST,
                    "/elements",
                    Some(json!({ "using": "css selector", "value": "iframe,frame" })),
                )
                .await
                .ok()
                .and_then(|response| response.get("value").cloned())
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default();
            let _ = self.switch_to_default_frame().await;
            let remaining = MAX_APPLY_FRAME_PATHS.saturating_sub(paths.len());
            for index in 0..frames.len().min(remaining) {
                let mut child = path.clone();
                child.push(index);
                paths.push(child);
            }
        }
        self.switch_to_default_frame().await?;
        Ok(paths)
    }

    async fn fill_control(
        &self,
        field: &Value,
        value: &str,
        previous: &str,
    ) -> Result<bool, String> {
        let id = field.get("id").and_then(Value::as_str).unwrap_or_default();
        let kind = field.get("type").and_then(Value::as_str).unwrap_or("text");
        let frame_path = field_frame_path(field);
        if kind != "select" && field.get("combobox").and_then(Value::as_bool) == Some(true) {
            return self.fill_combobox(id, value, &frame_path).await;
        }
        let options = field
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let grouped_checkbox = kind == "checkbox" && !options.is_empty();
        let fill_value = if grouped_checkbox {
            json!(checkbox_selections(value, &options))
        } else {
            json!(value)
        };
        let result = self
            .execute_with_args_in_frame(
                FILL_CONTROL_SCRIPT,
                vec![
                    Value::String(id.to_owned()),
                    fill_value,
                    Value::String(previous.to_owned()),
                    Value::String(kind.to_owned()),
                    json!(options),
                ],
                &frame_path,
            )
            .await?;
        Ok(result.as_bool() == Some(true))
    }

    async fn fill_combobox(
        &self,
        field_id: &str,
        value: &str,
        frame_path: &[usize],
    ) -> Result<bool, String> {
        let opened = self
            .execute_with_args_in_frame(COMBOBOX_OPEN_SCRIPT, vec![json!(field_id)], frame_path)
            .await?;
        if opened.as_bool() != Some(true) {
            return Ok(false);
        }
        sleep(Duration::from_millis(150)).await;

        // Keep this path free of keyboard key codes: the legacy user-visible
        // behavior types a single line and clicks a menu item, never Enter.
        let typed = value
            .chars()
            .map(|character| match character {
                '\r' | '\n' => ' ',
                character => character,
            })
            .collect::<String>();
        let typed_result = self
            .execute_with_args_in_frame(
                COMBOBOX_TYPE_SCRIPT,
                vec![json!(field_id), json!(typed)],
                frame_path,
            )
            .await;
        if !typed_result.is_ok_and(|value| value.as_bool() == Some(true)) {
            let _ = self.escape_combobox(field_id, frame_path).await;
            return Ok(false);
        }
        sleep(Duration::from_millis(300)).await;

        let options = match self
            .execute_value_in_frame(COMBOBOX_OPTIONS_SCRIPT, frame_path)
            .await
        {
            Ok(Value::Array(options)) => options
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        let Some(index) = pick_combobox_option(&options, value) else {
            let _ = self.escape_combobox(field_id, frame_path).await;
            return Ok(false);
        };
        let selected = self
            .execute_with_args_in_frame(
                COMBOBOX_SELECT_SCRIPT,
                vec![json!(field_id), json!(index), json!(options[index])],
                frame_path,
            )
            .await;
        if selected.is_ok_and(|value| value.as_bool() == Some(true)) {
            Ok(true)
        } else {
            let _ = self.escape_combobox(field_id, frame_path).await;
            Ok(false)
        }
    }

    async fn escape_combobox(&self, field_id: &str, frame_path: &[usize]) -> Result<(), String> {
        if !is_apply_field_id(field_id) {
            return Err("the retained combobox reference is invalid".to_owned());
        }
        let selector = format!("[data-co-field=\"{field_id}\"]");
        let result = async {
            self.switch_to_frame_path(frame_path).await?;
            let element = self
                .command(
                    reqwest::Method::POST,
                    "/element",
                    Some(json!({"using":"css selector","value":selector})),
                )
                .await?;
            let remote_id = element
                .get("value")
                .and_then(webdriver_element_id)
                .ok_or_else(|| "the retained combobox is no longer available".to_owned())?;
            let escape = String::from('\u{e00c}');
            self.command(
                reqwest::Method::POST,
                &format!("/element/{remote_id}/value"),
                Some(json!({"text":escape,"value":[escape]})),
            )
            .await?;
            Ok::<(), String>(())
        }
        .await;
        let reset = self.switch_to_default_frame().await;
        match (result, reset) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(error),
        }
    }

    async fn upload_file(&self, field: &Value, path: &Path) -> bool {
        let field_id = field.get("id").and_then(Value::as_str).unwrap_or_default();
        if !is_apply_field_id(field_id) {
            return false;
        }
        let selector = format!("input[data-co-field=\"{field_id}\"]");
        let frame_path = field_frame_path(field);
        let result = async {
            self.switch_to_frame_path(&frame_path).await?;
            let element = self
                .command(
                    reqwest::Method::POST,
                    "/element",
                    Some(json!({"using":"css selector","value":selector})),
                )
                .await?;
            let remote_id = element
                .get("value")
                .and_then(webdriver_element_id)
                .ok_or_else(|| "the retained resume control is no longer available".to_owned())?;
            let Some(text) = path.to_str().map(str::to_owned) else {
                return Err("the tailored CV path is not valid UTF-8".to_owned());
            };
            let value = text
                .chars()
                .map(|character| Value::String(character.to_string()))
                .collect::<Vec<_>>();
            self.command(
                reqwest::Method::POST,
                &format!("/element/{remote_id}/value"),
                Some(json!({"text":text,"value":value})),
            )
            .await?;
            Ok::<(), String>(())
        }
        .await;
        let reset = self.switch_to_default_frame().await;
        result.is_ok() && reset.is_ok()
    }

    async fn readback(
        &self,
        fields: &[Value],
        answers: &HashMap<String, String>,
    ) -> Result<Value, String> {
        let mut grouped = std::collections::BTreeMap::<Vec<usize>, Vec<Value>>::new();
        for field in fields {
            grouped
                .entry(field_frame_path(field))
                .or_default()
                .push(field.clone());
        }
        let mut aggregate = json!({
            "mismatches": [],
            "requiredEmpty": [],
            "unverified": [],
            "validationErrors": []
        });
        for (frame_path, frame_fields) in grouped {
            let result = self
                .execute_with_args_in_frame(
                    READBACK_SCRIPT,
                    vec![json!(frame_fields), json!(answers)],
                    &frame_path,
                )
                .await?;
            if !result.is_object() {
                return Err("could not read back the form".to_owned());
            }
            for key in [
                "mismatches",
                "requiredEmpty",
                "unverified",
                "validationErrors",
            ] {
                let existing = aggregate[key].as_array().cloned().unwrap_or_default();
                let mut values = existing;
                values.extend(
                    result
                        .get(key)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
                aggregate[key] = json!(values);
            }
        }
        Ok(aggregate)
    }

    async fn handoff(&self) -> Result<(), String> {
        self.command(
            reqwest::Method::POST,
            "/window/rect",
            Some(json!({ "x": 80, "y": 60, "width": 1280, "height": 920 })),
        )
        .await?;
        Ok(())
    }

    async fn extract_form(&self) -> Result<ExtractedForm, String> {
        let paths = self.frame_paths().await?;
        let mut next_id = 0;
        let mut top_title = String::new();
        let mut best = ExtractedForm {
            title: String::new(),
            fields: Vec::new(),
        };
        for path in paths {
            let mut extracted = match self.extract_form_in_frame(&path, next_id).await {
                Ok(extracted) => extracted,
                Err(error) if path.is_empty() => return Err(error),
                Err(_) => continue,
            };
            next_id += extracted.fields.len() as u64;
            if path.is_empty() {
                top_title.clone_from(&extracted.title);
            }
            if extracted.fields.len() > best.fields.len() {
                if extracted.title.is_empty() {
                    extracted.title.clone_from(&top_title);
                }
                best = extracted;
            }
        }
        if best.title.is_empty() {
            best.title = top_title;
        }
        Ok(best)
    }

    async fn extract_form_in_frame(
        &self,
        frame_path: &[usize],
        next_id: u64,
    ) -> Result<ExtractedForm, String> {
        let value = self
            .execute_with_args_in_frame(EXTRACT_FORM_SCRIPT, vec![json!(next_id)], frame_path)
            .await?;
        let title = value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut fields = value
            .get("fields")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for field in &mut fields {
            if let Some(object) = field.as_object_mut() {
                object.insert("framePath".to_owned(), json!(frame_path));
            }
        }
        Ok(ExtractedForm { title, fields })
    }

    async fn page_signal(&self) -> Result<PageSignal, String> {
        let value = self.execute_value(PAGE_SIGNAL_SCRIPT).await?;
        let mut signal: PageSignal = serde_json::from_value(value).unwrap_or_default();
        if !signal.password && self.password_in_child_frame().await {
            signal.password = true;
        }
        Ok(signal)
    }

    async fn password_present(&self) -> bool {
        self.execute_value(PASSWORD_FRAME_SCRIPT)
            .await
            .is_ok_and(|value| value.as_bool() == Some(true))
            || self.password_in_child_frame().await
    }

    async fn password_in_child_frame(&self) -> bool {
        let Ok(paths) = self.frame_paths().await else {
            return false;
        };
        for path in paths.into_iter().skip(1) {
            if self
                .execute_value_in_frame(PASSWORD_FRAME_SCRIPT, &path)
                .await
                .is_ok_and(|value| value.as_bool() == Some(true))
            {
                return true;
            }
        }
        false
    }

    async fn screenshot(&self) -> Result<String, String> {
        self.command(reqwest::Method::GET, "/screenshot", None)
            .await?
            .get("value")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "could not capture the application form".to_owned())
    }

    fn egress_refused_private_destination(&self) -> bool {
        self.egress
            .as_ref()
            .is_some_and(BrowserEgressProxy::refused_private_destination)
    }

    async fn command(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        webdriver_request(
            &self.client,
            &self.base_url,
            method,
            &format!("/session/{}{path}", self.session_id),
            body,
        )
        .await
    }

    async fn close(mut self) {
        let _ = self.command(reqwest::Method::DELETE, "", None).await;
        if let Some(mut driver) = self.driver.take() {
            let _ = driver.kill().await;
            let _ = driver.wait().await;
        }
        if let Some(egress) = self.egress.take() {
            egress.close().await;
        }
    }
}

async fn webdriver_request(
    client: &reqwest::Client,
    base_url: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    let mut request = client
        .request(method, format!("{base_url}{path}"))
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|_| "could not communicate with ChromeDriver".to_owned())?;
    let status = response.status();
    let value = response
        .json::<Value>()
        .await
        .map_err(|_| "ChromeDriver returned an invalid response".to_owned())?;
    if !status.is_success() {
        let message = value
            .get("value")
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .unwrap_or("ChromeDriver could not complete the browser operation");
        return Err(message.chars().take(200).collect());
    }
    Ok(value)
}

fn find_chrome() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for key in ["CAREER_OPS_CHROME", "CHROME_PATH"] {
        if let Some(path) = env::var_os(key).filter(|path| !path.is_empty()) {
            candidates.push(PathBuf::from(path));
        }
    }
    #[cfg(target_os = "linux")]
    candidates.extend([
        PathBuf::from("/opt/google/chrome/chrome"),
        PathBuf::from("/usr/bin/google-chrome"),
        PathBuf::from("/usr/bin/chromium"),
        PathBuf::from("/usr/bin/chromium-browser"),
    ]);
    #[cfg(target_os = "macos")]
    candidates.push(PathBuf::from(
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ));
    #[cfg(target_os = "windows")]
    for key in ["PROGRAMFILES", "PROGRAMFILES(X86)"] {
        if let Some(root) = env::var_os(key) {
            candidates.push(PathBuf::from(root).join("Google/Chrome/Application/chrome.exe"));
        }
    }
    find_executable_path(
        candidates,
        &[
            "google-chrome",
            "chromium",
            "chromium-browser",
            "chrome",
            "chrome.exe",
        ],
    )
}

fn find_executable(env_name: &str, names: &[&str], candidates: &[PathBuf]) -> Option<PathBuf> {
    let explicit = env::var_os(env_name)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    find_executable_path(
        explicit.into_iter().chain(candidates.iter().cloned()),
        names,
    )
}

fn find_executable_path(
    candidates: impl IntoIterator<Item = PathBuf>,
    names: &[&str],
) -> Option<PathBuf> {
    for candidate in candidates {
        if candidate.components().count() > 1 || candidate.is_absolute() {
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        } else if let Some(path) = env::var_os("PATH") {
            for directory in env::split_paths(&path) {
                let file = directory.join(&candidate);
                if is_executable_file(&file) {
                    return Some(file);
                }
            }
        }
    }
    let path = env::var_os("PATH")?;
    for directory in env::split_paths(&path) {
        for name in names {
            let file = directory.join(name);
            if is_executable_file(&file) {
                return Some(file);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn writable_temp_dir() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    for key in ["CAREER_OPS_TMPDIR", "TMPDIR", "TEMP", "TMP"] {
        if let Some(path) = env::var_os(key).filter(|path| !path.is_empty()) {
            candidates.push(PathBuf::from(path));
        }
    }
    candidates.push(env::temp_dir());
    #[cfg(unix)]
    candidates.extend([PathBuf::from("/var/tmp"), PathBuf::from("/tmp")]);
    let mut tried = Vec::<PathBuf>::new();
    for directory in candidates {
        if tried.contains(&directory) || !directory.is_dir() {
            continue;
        }
        tried.push(directory.clone());
        let name = format!(
            ".career-ops-tmp-check-{}",
            random_uuid().map_err(|(_, message)| message)?
        );
        let path = directory.join(name);
        let file_result = OpenOptions::new().write(true).create_new(true).open(&path);
        let Ok(mut file) = file_result else {
            continue;
        };
        let writable = file.write_all(b"ok").is_ok();
        drop(file);
        let removed = std::fs::remove_file(&path).is_ok();
        if writable && removed {
            return Ok(directory);
        }
    }
    Err(format!(
        "no candidate directory was writable ({})",
        tried
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

struct TemporaryUpload {
    directory: PathBuf,
    path: PathBuf,
}

impl Drop for TemporaryUpload {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn make_temporary_upload(source: &Path, upload_name: &str) -> Result<TemporaryUpload, String> {
    let filename = Path::new(upload_name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            !name.is_empty()
                && *name == upload_name
                && name.to_ascii_lowercase().ends_with(".pdf")
                && name.len() <= 240
        })
        .ok_or_else(|| "invalid tailored CV upload name".to_owned())?;
    let source = fs::canonicalize(source).map_err(|error| error.to_string())?;
    if !source.is_file() {
        return Err("tailored CV is not a regular file".to_owned());
    }

    for _ in 0..4 {
        let uuid = random_uuid().map_err(|(_, message)| message)?;
        let directory = env::temp_dir().join(format!("career-ops-apply-upload-{uuid}"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
        let path = directory.join(filename);
        if let Err(error) = fs::copy(&source, &path) {
            let _ = fs::remove_dir_all(&directory);
            return Err(error.to_string());
        }
        return Ok(TemporaryUpload { directory, path });
    }
    Err("could not create a temporary tailored CV upload".to_owned())
}

fn is_apply_field_id(field_id: &str) -> bool {
    field_id.strip_prefix("co").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn webdriver_element_id(value: &Value) -> Option<&str> {
    value
        .get("element-6066-11e4-a52e-4f735466cecf")
        .or_else(|| value.get("ELEMENT"))
        .and_then(Value::as_str)
        .filter(|id| {
            !id.is_empty()
                && id
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "-_.:".contains(ch))
        })
}

fn field_frame_path(field: &Value) -> Vec<usize> {
    let Some(path) = field.get("framePath").and_then(Value::as_array) else {
        return Vec::new();
    };
    path.iter()
        .map(|index| index.as_u64().and_then(|index| usize::try_from(index).ok()))
        .collect::<Option<Vec<_>>>()
        .filter(|path| path.len() < MAX_APPLY_FRAME_PATHS)
        .unwrap_or_default()
}

fn frame_ref_key(path: &[usize]) -> String {
    if path.is_empty() {
        return "top".to_owned();
    }
    path.iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join("-")
}

fn parse_started_port(line: &str) -> Option<u16> {
    let port = line
        .rsplit_once("port ")?
        .1
        .trim()
        .trim_end_matches('.')
        .parse::<u16>()
        .ok()?;
    (port > 0).then_some(port)
}

fn random_uuid() -> Result<String, (StatusCode, String)> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not create an application session id: {error}"),
        )
    })?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

fn looks_like_application_form(fields: &[Value]) -> bool {
    if fields.is_empty()
        || fields.iter().any(|field| {
            field["type"] == "password"
                || field["label"]
                    .as_str()
                    .is_some_and(|label| label.to_ascii_lowercase().contains("password"))
        })
    {
        return false;
    }
    let label = |field: &Value| {
        field["label"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let has_file = fields.iter().any(|field| field["type"] == "file");
    let has_email = fields
        .iter()
        .any(|field| field["type"] == "email" || label(field).contains("email"));
    let application_words = [
        "first name",
        "last name",
        "full name",
        "resume",
        "résumé",
        " cv",
        "cover letter",
        "phone",
        "linkedin",
        "github",
        "portfolio",
        "sponsorship",
        "relocat",
    ];
    let has_application_field = fields.iter().any(|field| {
        let label = label(field);
        application_words.iter().any(|word| label.contains(word))
    });
    if has_file || has_email || has_application_field {
        return true;
    }
    let all_search = fields.iter().all(|field| {
        let label = label(field);
        [
            "search",
            "buscar",
            "filtr",
            "keyword",
            "department",
            "office",
            "location",
            "remote",
            "category",
        ]
        .iter()
        .any(|word| label.contains(word))
    });
    !all_search && (fields.len() > 3 || fields.iter().any(|field| field["required"] == true))
}

#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageSignal {
    title: String,
    body: String,
    password: bool,
    challenge_dom: bool,
    status: u16,
    captcha: bool,
    multi_step: bool,
}

struct EmptyPageClassification {
    code: &'static str,
    message: String,
}

struct NavigationResponse {
    status: u16,
    headers: HashMap<String, String>,
}

fn navigation_response_from_performance_log(
    logs: &[Value],
    landed_url: &str,
) -> Option<NavigationResponse> {
    let landed = Url::parse(landed_url).ok().map(|mut url| {
        url.set_fragment(None);
        url.to_string()
    })?;
    logs.iter().rev().find_map(|entry| {
        let payload = match entry.get("message")? {
            Value::String(message) => serde_json::from_str::<Value>(message).ok()?,
            value => value.clone(),
        };
        let event = payload.get("message").unwrap_or(&payload);
        if event.get("method")?.as_str()? != "Network.responseReceived" {
            return None;
        }
        let params = event.get("params")?;
        if params.get("type")?.as_str()? != "Document" {
            return None;
        }
        let response = params.get("response")?;
        let response_url = Url::parse(response.get("url")?.as_str()?)
            .ok()
            .map(|mut url| {
                url.set_fragment(None);
                url.to_string()
            })?;
        if response_url != landed {
            return None;
        }
        let status = u16::try_from(response.get("status")?.as_u64()?).ok()?;
        let headers = response
            .get("headers")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(name, value)| {
                value
                    .as_str()
                    .map(|value| (name.to_ascii_lowercase(), value.to_owned()))
            })
            .collect();
        Some(NavigationResponse { status, headers })
    })
}

fn navigation_block_message(status: u16, headers: &HashMap<String, String>) -> Option<String> {
    if status == 401 || status == 407 {
        Some("This page needs you to sign in first. Open it directly, log in, then paste the application-form URL here.".to_owned())
    } else if status == 451 {
        Some(
            "This page is blocked for legal/region reasons. We can't open the form here."
                .to_owned(),
        )
    } else if status == 403 {
        let behind_bot_check = ["cf-ray", "cf-mitigated", "cf-request-id"]
            .iter()
            .any(|header| headers.get(*header).is_some_and(|value| !value.is_empty()));
        Some(if behind_bot_check {
            "This page is behind a bot check. Open it directly in your browser, then paste the URL back here.".to_owned()
        } else {
            "This page returned “403 access denied”. Open it directly in your browser to check."
                .to_owned()
        })
    } else if status == 429 {
        Some("The site is rate-limiting requests right now. Wait a minute, then try again or open it directly.".to_owned())
    } else if status >= 500 {
        Some(format!(
            "The site returned an error (status {status}). Try again shortly, or open it directly."
        ))
    } else if status == 404 || status == 410 {
        Some("This posting is gone (404). It's likely closed, or the link is wrong.".to_owned())
    } else {
        None
    }
}

fn is_closed_posting_text(body: &str) -> bool {
    let direct_markers = [
        "no longer accepting",
        "position has been filled",
        "posting is closed",
        "no longer available",
        "job not found",
        "job listing not found",
    ];
    direct_markers.iter().any(|marker| body.contains(marker))
        || ["job", "position", "posting"].iter().any(|subject| {
            ["closed", "expired", "been filled"].iter().any(|state| {
                ["", "is ", "has "]
                    .iter()
                    .any(|auxiliary| body.contains(&format!("this {subject} {auxiliary}{state}")))
            })
        })
}

fn is_careers_listing_url(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    let path = url.path().to_ascii_lowercase();
    let exact_listing_path = ["/jobs", "/careers", "/search", "/positions"]
        .iter()
        .any(|base| path == *base || path == format!("{base}/"));
    exact_listing_path && !(url.fragment().is_some() && url.query().is_none())
}

fn classify_empty(signal: &PageSignal, url: &str) -> EmptyPageClassification {
    let title = signal.title.to_ascii_lowercase();
    let body = signal.body.to_ascii_lowercase();
    let url = url.to_ascii_lowercase();
    if signal.status == 404 || signal.status == 410 {
        return EmptyPageClassification {
            code: "not-found",
            message: "This posting is gone (404). It's likely closed, or the link is wrong."
                .to_owned(),
        };
    }
    if signal.status >= 500 {
        return EmptyPageClassification {
            code: "server-error",
            message: format!(
                "The site returned an error (status {}). Try again shortly, or open it directly.",
                signal.status
            ),
        };
    }
    let challenge_title = [
        "just a moment",
        "checking your browser",
        "one moment please",
        "verifying you",
        "attention required",
    ]
    .iter()
    .any(|marker| title.contains(marker));
    let challenge_url = [
        "__cf_chl",
        "challenges.cloudflare.com",
        "/cdn-cgi/",
        "datadome",
        "px-captcha",
    ]
    .iter()
    .any(|marker| url.contains(marker));
    let challenge_text = [
        "verify you",
        "verify that you",
        "are you human",
        "not a robot",
        "human verification",
        "checking your browser",
        "enable javascript and cookies",
    ]
    .iter()
    .any(|marker| body.contains(marker));
    if [
        challenge_title,
        challenge_url,
        signal.challenge_dom,
        challenge_text,
    ]
    .into_iter()
    .filter(|matched| *matched)
    .count()
        >= 2
    {
        return EmptyPageClassification {
            code: "bot-challenge",
            message: "This page is asking you to verify you're human before showing the form. Open it directly in your browser, complete the check, then paste the URL back here.".to_owned(),
        };
    }
    if signal.password
        || [
            "/login",
            "/sign-in",
            "/signin",
            "/register",
            "/sign-up",
            "/signup",
            "/auth",
            "/account",
            "/mfa",
            "/2fa",
        ]
        .iter()
        .any(|marker| url.contains(marker))
    {
        return EmptyPageClassification {
            code: "login-wall",
            message: LOGIN_WALL_MESSAGE.to_owned(),
        };
    }
    if is_closed_posting_text(&body)
        || ["not found", "no longer", "removed", "closed"]
            .iter()
            .any(|marker| title.contains(marker))
    {
        return EmptyPageClassification {
            code: "expired",
            message:
                "This job posting is closed or expired — it's no longer accepting applications."
                    .to_owned(),
        };
    }
    if [
        "jobs",
        "careers",
        "empleos",
        "empregos",
        "all jobs",
        "open positions",
        "open roles",
        "search jobs",
        "current openings",
    ]
    .iter()
    .any(|marker| title.starts_with(marker))
        || is_careers_listing_url(&url)
    {
        return EmptyPageClassification {
            code: "listing-page",
            message: "This looks like the careers listing, not a single application — the posting may have moved or closed. Open the specific job and paste its “Apply” URL.".to_owned(),
        };
    }
    EmptyPageClassification {
        code: "no-form",
        message: NO_FORM_MESSAGE.to_owned(),
    }
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn is_application_href(href: &str) -> bool {
    let lower_href = href.to_ascii_lowercase();
    if !(lower_href.starts_with("http://") || lower_href.starts_with("https://"))
        || lower_href.contains("submit")
    {
        return false;
    }
    let Ok(url) = Url::parse(href) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if [
        "ashbyhq.com",
        "greenhouse.io",
        "greenhouse.com",
        "lever.co",
        "smartrecruiters.com",
        "workable.com",
        "recruitee.com",
        "bamboohr.com",
        "jobvite.com",
        "teamtailor.com",
        "icims.com",
        "ultipro.com",
        "ultipro.ca",
        "workday.com",
    ]
    .contains(&host)
    {
        return false;
    }
    !url.path().trim_end_matches('/').is_empty()
}

fn apply_issues(fields: &[Value], signal: &PageSignal) -> Vec<Value> {
    let mut issues = Vec::new();
    if signal.captcha {
        issues.push(json!({
            "level": "warn",
            "code": "captcha-present",
            "message": "This form has a captcha you'll need to tick — do it yourself on the real form at the end."
        }));
    }
    if signal.multi_step {
        issues.push(json!({
            "level": "info",
            "code": "multi-step",
            "message": "This form has more than one step — after this page, you'll continue on the real form."
        }));
    }
    let unlabeled = fields
        .iter()
        .filter(|field| field["label"].as_str().is_none_or(str::is_empty))
        .count();
    if unlabeled > 0 {
        issues.push(json!({
            "level": "warn",
            "code": "unlabeled-fields",
            "message": format!("{unlabeled} field{} couldn't be labelled cleanly — double-check {} before submitting.", if unlabeled == 1 { "" } else { "s" }, if unlabeled == 1 { "it" } else { "them" })
        }));
    }
    issues
}

const DISMISS_CONSENT_SCRIPT: &str = r#"/* career-ops-consent-dismiss */
return (() => {
  const visible = element => {
    if (!element || !element.isConnected) return false;
    const style = window.getComputedStyle(element);
    if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse') return false;
    const rect = element.getBoundingClientRect();
    return element.getClientRects().length > 0 && rect.width > 0 && rect.height > 0;
  };
  const root = document.querySelector(
    '#onetrust-banner-sdk, #CybotCookiebotDialog, #truste-consent-track, .qc-cmp2-container, #usercentrics-root, [id*="cookie" i][class*="banner" i], [class*="cookie-consent" i], [aria-label*="cookie" i]'
  );
  if (!visible(root)) return false;

  const selectors = [
    '#onetrust-accept-btn-handler',
    '#onetrust-button-accept-all',
    '#CybotCookiebotDialogBodyLevelButtonLevelOptinAllowAll',
    '#CybotCookiebotDialogBodyButtonAccept',
    '.qc-cmp2-button[mode="primary"]',
    '#truste-consent-button'
  ];
  for (const selector of selectors) {
    const button = document.querySelector(selector);
    if (!visible(button)) continue;
    try { button.click(); } catch (_) {}
    return true;
  }

  const accessibleName = element => {
    const aria = element.getAttribute('aria-label');
    if (aria && aria.trim()) return aria.trim();
    const labelledBy = element.getAttribute('aria-labelledby');
    if (labelledBy) {
      const label = labelledBy.split(/\s+/).map(id => document.getElementById(id)?.innerText || document.getElementById(id)?.textContent || '').join(' ');
      if (label.trim()) return label.trim();
    }
    if (element.tagName === 'INPUT') return element.value || element.getAttribute('alt') || '';
    return element.innerText || element.textContent || element.getAttribute('alt') || element.getAttribute('title') || '';
  };
  const prefix = /^(accept|allow|agree|got it|i agree|accept all)/i;
  const buttons = document.querySelectorAll('button, [role="button"], input[type="button"], input[type="submit"], input[type="image"]');
  for (const button of buttons) {
    if (!visible(button) || !prefix.test(accessibleName(button).replace(/\s+/g, ' ').trim())) continue;
    try { button.click(); } catch (_) {}
    return true;
  }
  return false;
})()"#;

const APPLICATION_LINKS_SCRIPT: &str = r#"/* career-ops-application-links */
return Array.from(document.querySelectorAll('a[href]')).filter(anchor => {
  const href = anchor.getAttribute('href') || '';
  const lower = href.toLowerCase();
  return [
    'ashbyhq', 'greenhouse', 'lever.co', 'smartrecruiters', 'workable',
    'recruitee', 'bamboohr', 'jobvite', 'teamtailor', 'myworkdayjobs',
    'myworkdaysite', 'icims.com', 'ultipro.com', 'ultipro.ca', '/apply',
    '/application'
  ].some(marker => lower.includes(marker));
}).slice(0, 20).map(anchor => anchor.getAttribute('href'));"#;

const DROP_NEW_TABS_SCRIPT: &str = r#"/* career-ops-drop-new-tabs */
return (() => {
  document.querySelectorAll('a[target="_blank"], a[target="_new"], form[target]')
    .forEach(element => element.removeAttribute('target'));
  try {
    window.open = url => {
      if (url) location.href = url;
      return null;
    };
  } catch (_) {}
  return true;
})()"#;

const APPLY_TRIGGER_SCRIPT: &str = r#"/* career-ops-apply-trigger */
return (() => {
  const [nonce] = arguments;
  const clean = value => String(value || '').replace(/\s+/g, ' ').trim();
  const visible = element => {
    if (!element || !element.isConnected) return false;
    if (element.closest('[aria-hidden="true"]')) return false;
    const style = getComputedStyle(element);
    return element.getClientRects().length > 0
      && style.visibility !== 'hidden'
      && style.visibility !== 'collapse'
      && style.display !== 'none';
  };
  const accessibleName = element => {
    const aria = clean(element.getAttribute('aria-label'));
    if (aria) return aria;
    const labelledBy = clean(element.getAttribute('aria-labelledby'));
    if (labelledBy) {
      const text = labelledBy.split(/\s+/)
        .map(id => document.getElementById(id)?.textContent || '')
        .join(' ');
      if (clean(text)) return clean(text);
    }
    if (element.tagName === 'INPUT') return clean(element.value || element.getAttribute('alt'));
    return clean(element.innerText || element.textContent
      || element.querySelector('img[alt]')?.getAttribute('alt')
      || element.getAttribute('title'));
  };
  const buttonName = /apply|start application|begin application/i;
  const linkName = /apply/i;
  const candidates = document.querySelectorAll(
    'button, [role="button"], a, [role="link"], input[type="button"], input[type="submit"], input[type="reset"], input[type="image"]'
  );
  const element = Array.from(candidates).find(candidate => {
    if (!visible(candidate)) return false;
    const tag = candidate.tagName.toLowerCase();
    const type = clean(candidate.getAttribute('type')).toLowerCase();
    const role = clean(candidate.getAttribute('role')).toLowerCase()
      || (tag === 'a' ? 'link' : (tag === 'button' || tag === 'input' ? 'button' : tag));
    const name = accessibleName(candidate);
    return ((tag === 'button' || role === 'button' || (tag === 'input' && ['button','submit','reset','image'].includes(type)))
        && buttonName.test(name))
      || ((tag === 'a' || role === 'link') && linkName.test(name));
  });
  if (!element) return { action: 'none' };
  const text = clean(element.innerText || element.textContent);
  if (/submit|applied|withdraw/i.test(text)) return { action: 'skip' };

  const tag = element.tagName.toLowerCase();
  const type = clean(element.getAttribute('type')).toLowerCase();
  const role = clean(element.getAttribute('role')).toLowerCase()
    || (tag === 'a' ? 'link' : (tag === 'button' || tag === 'input' ? 'button' : tag));
  const inForm = !!(element.form || element.closest('form'));
  const aria = accessibleName(element);
  const placeholder = clean(element.getAttribute('placeholder'));
  const value = clean(element.value);
  const title = clean(element.getAttribute('title'));
  const alt = clean(element.getAttribute('alt'));
  const words = [aria, placeholder, text, value, title, alt].join(' ').toLowerCase();
  const clickable = tag === 'button' || tag === 'a' || role === 'button' || role === 'link'
    || (tag === 'input' && ['button','submit','reset','image'].includes(type));
  const declared = ['submit','reset','button'].includes(type);
  const submit = (tag === 'input' && ['submit','image'].includes(type))
    || (tag === 'button' && (type === 'submit' || (!declared && inForm)))
    || (clickable && /(^|[^\p{L}])(submit|send application|finish( application)?|complete application|apply (and|&) submit|enviar|finalizar|absenden|abschicken|bewerbung senden|senden|envoyer|soumettre|invia|submeter|verzenden|verstu(ur|ren)|wyślij|prześlij|отправить|откликнуться|надіслати|подати|إرسال|تقديم|kirim|जमा करें|सबमिट|indsend|send ansøgning|send søknad|send(e|a)? søknad(en)?|send(e|a)? inn|fullfør( søknad(en)?)?|gönder|başvur)([^\p{L}]|$)/iu.test(words))
    || (clickable && /提出|送信|提交|发送|發送|제출|보내기/u.test(words))
    || (clickable && inForm && /(^|[^\p{L}])(apply( now| for this job)?|postuler|candidati|candidatar(-se|-me)?|solliciteren|solliciteer|aplikuj|bewerben|postular(me|se)?|відгукнутися|lamar|आवेदन करें|ansøg|søk|send|nộp|ứng tuyển|gửi)([^\p{L}]|$)/iu.test(words))
    || (clickable && inForm && /応募|申请|申請|投递|投遞|지원/u.test(words))
    || (clickable && inForm && !words.trim());
  if (submit) return { action: 'skip', reason: 'submit-control' };

  const href = element.getAttribute('href');
  element.setAttribute('data-co-apply-trigger', nonce);
  return { action: 'click', href };
})()"#;

const CLEAR_APPLY_TRIGGER_SCRIPT: &str = r#"/* career-ops-clear-apply-trigger */
return (() => {
  const [nonce] = arguments;
  for (const element of document.querySelectorAll('[data-co-apply-trigger]')) {
    if (element.getAttribute('data-co-apply-trigger') === nonce) {
      element.removeAttribute('data-co-apply-trigger');
    }
  }
  return true;
})()"#;

const EXTRACT_FORM_SCRIPT: &str = r#"return (() => {
  const offset = Number(arguments[0]) || 0;
  const clean = value => String(value || '').replace(/\s+/g, ' ').trim().slice(0, 160);
  const visible = el => {
    const style = getComputedStyle(el);
    return el.getClientRects().length > 0 && style.visibility !== 'hidden' && style.display !== 'none';
  };
  const labelFor = el => {
    const aria = el.getAttribute('aria-label');
    if (aria && aria.trim()) return clean(aria);
    const labelled = el.getAttribute('aria-labelledby');
    if (labelled) {
      const text = labelled.split(/\s+/).map(id => document.getElementById(id)?.textContent || '').join(' ');
      if (text.trim()) return clean(text);
    }
    const labels = el.labels ? Array.from(el.labels).map(label => label.textContent || '').join(' ') : '';
    if (labels.trim()) return clean(labels);
    const parent = el.closest('label');
    if (parent && parent.textContent?.trim()) return clean(parent.textContent);
    const placeholder = el.getAttribute('placeholder');
    if (placeholder) return clean(placeholder);
    return clean(el.getAttribute('name') || el.id || '');
  };
  const controls = Array.from(document.querySelectorAll('input,textarea,select,[role=combobox]'));
  for (const stale of document.querySelectorAll('[data-co-field],[data-co-option],[data-co-consent]')) {
    stale.removeAttribute('data-co-field'); stale.removeAttribute('data-co-option'); stale.removeAttribute('data-co-consent');
  }
  const fields = [], seen = new Set();
  let next = 0;
  for (const el of controls) {
    if (seen.has(el) || !visible(el) || el.closest('[class*=autofill i]')) continue;
    const tag = el.tagName.toLowerCase();
    const inputType = (el.type || '').toLowerCase();
    if (tag === 'input' && ['hidden','submit','button','image','reset'].includes(inputType)) continue;
    const type = tag === 'textarea' ? 'textarea' : tag === 'select' ? 'select' :
      ['email','tel','url','number','date','checkbox','radio','file','password'].includes(inputType) ? inputType : 'text';
    const id = `co${offset + next++}`;
    const nativeId = el.id || undefined, nativeName = el.name || undefined;
    if ((type === 'radio' || type === 'checkbox') && nativeName) {
      const group = controls.filter(other => !seen.has(other) && other.tagName === 'INPUT' &&
        (other.type || '').toLowerCase() === type && other.name === nativeName && other.form === el.form && visible(other));
      if (group.length > 1) {
        group.forEach(item => seen.add(item));
        const options = group.map(item => {
          const option = clean(item.labels ? Array.from(item.labels).map(label => label.textContent || '').join(' ') : '') || clean(item.value);
          item.setAttribute('data-co-field', id); item.setAttribute('data-co-option', option);
          return option;
        });
        const fieldset = el.closest('fieldset,[role=radiogroup]');
        const question = fieldset?.querySelector('legend')?.textContent || fieldset?.getAttribute('aria-label') ||
          el.getAttribute('aria-label') || nativeName;
        fields.push({ id, type, label: clean(question), required: group.some(item => item.required || item.getAttribute('aria-required') === 'true'), options, nativeId, nativeName });
        continue;
      }
    }
    seen.add(el); el.setAttribute('data-co-field', id);
    const field = { id, type, label: labelFor(el), required: !!el.required || el.getAttribute('aria-required') === 'true', nativeId, nativeName };
    if (tag === 'select') {
      field.options = Array.from(el.options).map(option => clean(option.textContent)).filter(option => option && !/^(select|choose|--)/i.test(option));
    }
    if (inputType === 'checkbox' || inputType === 'radio') field.options = [clean(el.value) || 'Yes'];
    if (inputType === 'checkbox' || inputType === 'radio') el.setAttribute('data-co-option', field.options[0]);
    if (type === 'select' && el.getAttribute('role') === 'combobox') field.combobox = true;
    if (type === 'text' && el.getAttribute('role') === 'combobox') field.combobox = true;
    if (typeof el.maxLength === 'number' && el.maxLength > 0) field.maxLength = el.maxLength;
    if (el.value && type !== 'file' && type !== 'password' && type !== 'checkbox' && type !== 'radio') field.value = String(el.value);
    fields.push(field);
  }
  return { title: document.title || '', url: location.href, fields };
})()"#;

const PAGE_SIGNAL_SCRIPT: &str = r#"return (() => {
  const text = (document.body?.innerText || '').slice(0, 6000);
  const visible = el => !!el && el.offsetParent !== null;
  const buttons = Array.from(document.querySelectorAll('button,a,[role=button]')).filter(visible).map(el => (el.textContent || '').replace(/\s+/g,' ').trim());
  const hasNext = buttons.some(label => /^(next|continue|save (and|&) continue|next step|continue to)\b/i.test(label));
  const hasSubmit = buttons.some(label => /^(submit application|submit|send application|apply now)\b/i.test(label));
  const stepText = /\b(step|page|stage)\s*\d+\s*(of|\/)\s*\d+/.test(text.toLowerCase());
  const interactiveCaptcha = Array.from(document.querySelectorAll('iframe[src*="recaptcha/api2/anchor"],.g-recaptcha[data-size=normal],iframe[src*="hcaptcha.com"][src*="frame=checkbox"],.h-captcha iframe,.cf-turnstile')).some(el => {
    if (!el || el.offsetParent === null) return false;
    const rect = el.getBoundingClientRect();
    return rect.width > 40 && rect.height > 20;
  });
  const entry = performance.getEntriesByType('navigation')[0];
  return {
    title: document.title || '', body: text,
    password: !!document.querySelector('input[type=password]'),
    challengeDom: !!document.querySelector('#challenge-running,#challenge-form,.cf-browser-verification,iframe[src*="challenges.cloudflare.com"],.g-recaptcha,.h-captcha,#px-captcha,[class*="datadome" i],#cf-please-wait'),
    status: Number(entry?.responseStatus || 0),
    captcha: interactiveCaptcha,
    multiStep: (stepText || hasNext) && !hasSubmit
  };
})()"#;

const NAVIGATION_STATUS_SCRIPT: &str =
    r#"return Number(performance.getEntriesByType('navigation')[0]?.responseStatus || 0)"#;

const PASSWORD_FRAME_SCRIPT: &str = r#"return !!document.querySelector('input[type="password"]')"#;

const COMBOBOX_OPEN_SCRIPT: &str = r#"return (() => {
  const [id] = arguments;
  const node = Array.from(document.querySelectorAll('[data-co-field]')).find(el => el.getAttribute('data-co-field') === id);
  if (!node || node.getAttribute('role') !== 'combobox' || (node.tagName || '').toUpperCase() === 'SELECT') return false;
  node.scrollIntoView({ block: 'center', inline: 'nearest' });
  node.click();
  return true;
})()"#;

const COMBOBOX_TYPE_SCRIPT: &str = r#"return (() => {
  const [id, value] = arguments;
  const node = Array.from(document.querySelectorAll('[data-co-field]')).find(el => el.getAttribute('data-co-field') === id);
  if (!node || node.getAttribute('role') !== 'combobox' || (node.type || '').toLowerCase() === 'password') return false;
  if (node.tagName === 'TEXTAREA' || node.tagName === 'INPUT') {
    const proto = node.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
    if (setter) setter.call(node, value); else node.value = value;
  } else if (node.isContentEditable) {
    node.textContent = value;
  } else {
    return false;
  }
  node.dispatchEvent(new Event('input', { bubbles: true }));
  node.dispatchEvent(new Event('change', { bubbles: true }));
  return String(node.value ?? node.textContent ?? '') === value;
})()"#;

const COMBOBOX_OPTIONS_SCRIPT: &str = r#"return (() => {
  const selector = '.select__menu .select__option, .select__menu-list [role="option"], [class*="menu" i] [role="option"]';
  const visible = el => el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden' && getComputedStyle(el).display !== 'none';
  return Array.from(document.querySelectorAll(selector)).filter(visible)
    .map(el => String(el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim());
})()"#;

const COMBOBOX_SELECT_SCRIPT: &str = r#"return (() => {
  const [id, index, expected] = arguments;
  const field = Array.from(document.querySelectorAll('[data-co-field]')).find(el => el.getAttribute('data-co-field') === id);
  if (!field || field.getAttribute('role') !== 'combobox') return false;
  const selector = '.select__menu .select__option, .select__menu-list [role="option"], [class*="menu" i] [role="option"]';
  const visible = el => el.getClientRects().length > 0 && getComputedStyle(el).visibility !== 'hidden' && getComputedStyle(el).display !== 'none';
  const options = Array.from(document.querySelectorAll(selector)).filter(visible);
  const option = options[Number(index)];
  const norm = text => String(text || '').replace(/\s+/g, ' ').trim().toLowerCase();
  if (!option || norm(option.innerText || option.textContent) !== norm(expected)) return false;
  const tag = (option.tagName || '').toLowerCase();
  const type = (option.getAttribute('type') || '').toLowerCase();
  if ((tag === 'button' && (!type || type === 'submit')) || (tag === 'input' && ['submit','image','reset','button'].includes(type))) return false;
  option.click();
  return true;
})()"#;

const FILL_CONTROL_SCRIPT: &str = r#"return (() => {
  const [id, value, previous, kind, options] = arguments;
  const nodes = Array.from(document.querySelectorAll('[data-co-field]')).filter(node => node.getAttribute('data-co-field') === id);
  if (!nodes.length || nodes.some(node => (node.type || '').toLowerCase() === 'password')) return false;
  if (kind === 'file') return false;
  const fire = node => { node.dispatchEvent(new Event('input', { bubbles: true })); node.dispatchEvent(new Event('change', { bubbles: true })); };
  const consent = text => /\b(i (have )?read|i agree|i consent|i accept|consent to|privacy (notice|policy|statement)|terms|gdpr|data protection)\b/i.test(text || '');
  const norm = text => String(text || '').replace(/\s+/g, ' ').trim().toLowerCase();
  if (kind === 'checkbox') {
    const grouped = Array.isArray(options) && options.length > 0;
    const wanted = new Set(grouped && Array.isArray(value) ? value.map(norm).filter(Boolean) : []);
    const booleanValue = typeof value === 'string' && /^(true|1|yes|on|checked)$/i.test(value.trim());
    let checked = 0, missed = 0;
    for (const node of nodes) {
      const option = node.getAttribute('data-co-option') || node.value || '';
      if (consent(option) || node.getAttribute('data-co-consent') === '1') continue;
      const want = grouped ? wanted.has(norm(option)) : booleanValue;
      if (node.checked !== want) {
        const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'checked')?.set;
        if (setter) setter.call(node, want); else node.checked = want;
        fire(node);
      }
      if (node.checked !== want) missed++;
      else if (want) checked++;
    }
    const actionable = Array.from(wanted).filter(option => !consent(option));
    return missed === 0 && checked === actionable.length && actionable.length === wanted.size;
  }
  if (kind === 'radio') {
    const wanted = nodes.find(node => norm(node.getAttribute('data-co-option') || node.value) === norm(value));
    if (!wanted) return false;
    if (!wanted.checked) { wanted.checked = true; fire(wanted); }
    return wanted.checked === true;
  }
  const node = nodes[0];
  if (kind === 'select' || node.tagName === 'SELECT') {
    const option = Array.from(node.options).find(item => norm(item.textContent) === norm(value) || norm(item.value) === norm(value));
    if (!option) return false;
    node.value = option.value;
    fire(node);
    return node.value === option.value;
  }
  if (node.getAttribute('role') === 'combobox') return false;
  const live = String(node.value || '').trim();
  if (live && live !== previous && live !== value.trim()) return true;
  if (live !== value.trim()) {
    const proto = node.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
    if (setter) setter.call(node, value); else node.value = value;
    fire(node);
  }
  return String(node.value || '').trim() === value.trim();
})()"#;

const READBACK_SCRIPT: &str = r#"return (() => {
  const [fields, answers] = arguments;
  const norm = value => String(value || '').replace(/\s+/g, ' ').trim().toLowerCase();
  const unique = values => Array.from(new Set(values));
  const mismatches = [], requiredEmpty = [], unverified = [], validationErrors = [];
  const checkedWord = value => /^(true|yes|1|on|checked)$/.test(norm(value));
  const add = (list, label) => { if (!list.includes(label)) list.push(label); };
  const checkboxSelections = (value, options) => {
    const tidy = text => String(text || '').replace(/\s+/g, ' ').trim();
    const key = text => tidy(text).toLowerCase();
    const known = (Array.isArray(options) ? options : []).map(tidy).filter(Boolean);
    const trimmed = tidy(value);
    if (!trimmed) return [];
    const exact = known.find(option => key(option) === key(trimmed));
    if (exact) return [exact];
    const sorted = [...known].sort((a, b) => b.length - a.length);
    const wanted = [];
    let rest = trimmed;
    while (rest) {
      const remaining = key(rest);
      const hit = sorted.find(option => remaining === key(option) || remaining.startsWith(`${key(option)},`));
      if (!hit) {
        const comma = rest.indexOf(',');
        if (comma < 0) { wanted.push(rest); break; }
        const piece = rest.slice(0, comma).trim();
        if (piece) wanted.push(piece);
        rest = rest.slice(comma + 1).trim();
        continue;
      }
      wanted.push(hit);
      if (key(rest) === key(hit)) break;
      rest = rest.slice(hit.length).replace(/^\s*,\s*/, '').trim();
    }
    return wanted.map(key);
  };
  const comboMatches = (actual, intended) => {
    const want = norm(intended), shown = norm(actual);
    if (!want) return false;
    if (shown === want) return true;
    const escape = want.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    return new RegExp(`(^|[^\\p{L}\\p{N}])${escape}($|[^\\p{L}\\p{N}])`, 'u').test(shown);
  };
  for (const field of fields || []) {
    const label = String(field.label || '').trim() || 'this field';
    const intended = typeof answers?.[field.id] === 'string' ? answers[field.id] : '';
    const nodes = Array.from(document.querySelectorAll('[data-co-field]')).filter(node => node.getAttribute('data-co-field') === field.id);
    const required = field.required === true;
    if (!nodes.length) {
      if (required) { add(unverified, label); if (field.type !== 'file') add(requiredEmpty, label); }
      else if (field.type !== 'file' && intended.trim()) add(unverified, label);
      continue;
    }
    if (field.type === 'file') {
      if (required && !(nodes[0].files && nodes[0].files.length)) add(requiredEmpty, label);
      continue;
    }
    if (field.type === 'checkbox' && Array.isArray(field.options) && field.options.length) {
      const selected = nodes.filter(node => node.checked).map(node => norm(node.getAttribute('data-co-option') || node.value || ''));
      const wanted = checkboxSelections(intended, field.options);
      if (wanted.length && (selected.length !== wanted.length || wanted.some(option => !selected.includes(option)))) add(mismatches, label);
      if (required && selected.length === 0) add(requiredEmpty, label);
      continue;
    }
    if (field.type === 'checkbox') {
      const on = nodes[0].checked === true;
      if (intended.trim() && checkedWord(intended) !== on) add(mismatches, label);
      if (required && !on) add(requiredEmpty, label);
      continue;
    }
    if (field.type === 'radio') {
      const chosen = nodes.find(node => node.checked);
      const actual = chosen ? (chosen.getAttribute('data-co-option') || chosen.value || '') : '';
      if (intended.trim()) {
        if (!chosen || (norm(actual) !== norm(intended) && norm(chosen.value) !== norm(intended))) add(mismatches, label);
      } else if (chosen) add(mismatches, label);
      if (required && !chosen) add(requiredEmpty, label);
      continue;
    }
    if (field.combobox) {
      const el = nodes[0];
      const shell = el.closest('[class*="select-shell" i], [class*="select__container" i], [class*="select__control" i], [class*="value-container" i]') || el.parentElement?.parentElement || el.parentElement;
      const selected = shell?.querySelector('.select__single-value, [class*="single-value" i], [class*="singleValue" i], [class*="multi-value" i]');
      const placeholder = shell?.querySelector('.select__placeholder, [class*="placeholder" i]');
      const actual = String(selected?.textContent || '').trim();
      const placeholderVisible = !!placeholder && placeholder.offsetParent !== null;
      if (actual) {
        if (intended.trim() && !comboMatches(actual, intended)) add(mismatches, label);
      } else if (placeholderVisible) {
        if (intended.trim()) add(mismatches, label);
        if (required) add(requiredEmpty, label);
      } else if (required || intended.trim()) add(unverified, label);
      continue;
    }
    if ((nodes[0].tagName || '').toUpperCase() === 'SELECT' || field.type === 'select') {
      const selected = nodes[0].selectedOptions?.[0];
      const blankish = part => !part || /^(?:please\s+select|select|choose)(?:\.\.\.|…)?$|^--$/i.test(part);
      const texts = [nodes[0].value, selected?.textContent, selected?.value]
        .map(part => String(part || '').replace(/\s+/g, ' ').trim()).filter(part => !blankish(part));
      if (intended.trim()) {
        if (!texts.some(part => norm(part) === norm(intended))) add(mismatches, label);
      }
      if (required && texts.length === 0) add(requiredEmpty, label);
      continue;
    }
    const actual = String(nodes[0].value || '').replace(/\s+/g, ' ').trim();
    if (intended.trim() && norm(actual) !== norm(intended)) add(mismatches, label);
    if (required && !actual) add(requiredEmpty, label);
  }
  const errorSelector = '[aria-invalid="true"], [role="alert"], [class*="error" i]:not([class*="clear" i]):not([class*="error-free" i])';
  for (const node of Array.from(document.querySelectorAll(errorSelector))) {
    const text = String(node.textContent || '').replace(/\s+/g, ' ').trim();
    if (text.length > 2 && text.length < 160 && node.offsetParent !== null) validationErrors.push(text);
  }
  return {
    mismatches: unique(mismatches),
    requiredEmpty: unique(requiredEmpty),
    unverified: unique(unverified),
    validationErrors: unique(validationErrors).slice(0, 5)
  };
})()"#;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, extract::State, response::Json as JsonResponse};
    use std::{
        sync::{
            Mutex as StdMutex,
            atomic::{AtomicU64, Ordering},
        },
        time::Instant,
    };
    use tokio::net::TcpListener;

    const DRIVE_FRAME_SNAPSHOT_MOCK: &str = "drive-frame-snapshot-mock";
    const DRIVE_FRAME_ACTION_MOCK: &str = "drive-frame-action-mock";
    const CONSENT_DISMISS_SCRIPT_MARKER: &str = "career-ops-consent-dismiss";
    const APPLY_LINKS_SCRIPT_MARKER: &str = "career-ops-application-links";
    const APPLY_TRIGGER_SCRIPT_MARKER: &str = "career-ops-apply-trigger";

    #[derive(Default)]
    struct FrameMockState {
        commands: StdMutex<Vec<Value>>,
        frame_path: StdMutex<Vec<usize>>,
        password_frame: StdMutex<Option<Vec<usize>>>,
        combo_options: StdMutex<Vec<String>>,
        consent_result: StdMutex<Option<bool>>,
        current_url: StdMutex<String>,
        form_frame_url: StdMutex<Option<String>>,
        form_frame_url_unavailable: StdMutex<bool>,
        application_links: StdMutex<Vec<String>>,
        application_form_url: StdMutex<Option<String>>,
        url_navigations: AtomicU64,
        redirect_to: StdMutex<Option<String>>,
        apply_trigger_result: StdMutex<Option<Value>>,
        apply_trigger_target: StdMutex<Option<String>>,
        apply_trigger_clicks: AtomicU64,
        performance_logs: StdMutex<Vec<Value>>,
        navigation_status: StdMutex<u16>,
    }

    async fn webdriver_mock(
        State(commands): State<Arc<StdMutex<Vec<Value>>>>,
        request: axum::http::Request<Body>,
    ) -> JsonResponse<Value> {
        let method = request.method().to_string();
        let path = request.uri().path().to_owned();
        let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let mut logged = json!({
            "method": method,
            "path": path,
            "body": body
        });
        if path.ends_with("/element/mock-file/value") {
            let upload_path = logged["body"]["text"].as_str().map(PathBuf::from);
            logged["uploadedBytes"] = upload_path
                .and_then(|path| std::fs::read(path).ok())
                .map_or(Value::Null, |bytes| json!(bytes));
        }
        commands.lock().unwrap().push(logged.clone());
        if path.ends_with("/url") && method == "GET" {
            return JsonResponse(json!({ "value": "https://example.test/apply" }));
        }
        if path.ends_with("/element") && method == "POST" {
            let selector = body
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if selector.contains("co99") {
                return JsonResponse(json!({ "value": null }));
            }
            return JsonResponse(json!({
                "value": {"element-6066-11e4-a52e-4f735466cecf":"mock-file"}
            }));
        }
        if path.ends_with("/element/mock-file/value") && method == "POST" {
            return JsonResponse(json!({ "value": null }));
        }
        if path.ends_with("/screenshot") {
            return JsonResponse(json!({ "value": "c2hvdA==" }));
        }
        if path.ends_with("/execute/sync") {
            let value = match body.get("script").and_then(Value::as_str) {
                Some(script) if script == PAGE_SIGNAL_SCRIPT => json!({ "password": false }),
                Some(script) if script == FILL_CONTROL_SCRIPT => json!(true),
                Some(script) if script == READBACK_SCRIPT => json!({
                    "mismatches": [],
                    "requiredEmpty": [],
                    "unverified": [],
                    "validationErrors": []
                }),
                _ => Value::Null,
            };
            return JsonResponse(json!({ "value": value }));
        }
        JsonResponse(json!({ "value": null }))
    }

    async fn frame_webdriver_mock(
        State(state): State<Arc<FrameMockState>>,
        request: axum::http::Request<Body>,
    ) -> JsonResponse<Value> {
        let method = request.method().to_string();
        let path = request.uri().path().to_owned();
        let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let current_frame = state.frame_path.lock().unwrap().clone();
        let mut logged = json!({
            "method": method,
            "path": path,
            "body": body,
            "framePath": current_frame
        });
        if path.ends_with("/element/resume-input/value") {
            let upload_path = logged["body"]["text"].as_str().map(PathBuf::from);
            logged["uploadedBytes"] = upload_path
                .and_then(|path| std::fs::read(path).ok())
                .map_or(Value::Null, |bytes| json!(bytes));
        }
        state.commands.lock().unwrap().push(logged);

        if path.ends_with("/log") && method == "POST" {
            return JsonResponse(json!({
                "value": state.performance_logs.lock().unwrap().clone()
            }));
        }

        if path.ends_with("/url") && method == "POST" {
            if let Some(url) = body.get("url").and_then(Value::as_str) {
                let navigation = state.url_navigations.fetch_add(1, Ordering::Relaxed);
                let redirect = if navigation > 0 {
                    state.redirect_to.lock().unwrap().clone()
                } else {
                    None
                };
                *state.current_url.lock().unwrap() = redirect.unwrap_or_else(|| url.to_owned());
            }
            return JsonResponse(json!({ "value": null }));
        }
        if path.ends_with("/url") && method == "GET" {
            let url = state.current_url.lock().unwrap();
            return JsonResponse(json!({
                "value": if url.is_empty() { "https://example.test/apply" } else { url.as_str() }
            }));
        }
        if path.ends_with("/frame") && method == "POST" {
            let next = match body.get("id") {
                Some(Value::Null) => Some(Vec::new()),
                Some(value)
                    if value["element-6066-11e4-a52e-4f735466cecf"] == "frame-0"
                        && current_frame.is_empty() =>
                {
                    Some(vec![0])
                }
                Some(value)
                    if value["element-6066-11e4-a52e-4f735466cecf"] == "frame-1"
                        && current_frame == [0] =>
                {
                    Some(vec![0, 0])
                }
                _ => None,
            };
            if let Some(next) = next {
                *state.frame_path.lock().unwrap() = next;
                return JsonResponse(json!({ "value": null }));
            }
            return JsonResponse(json!({
                "value": {"error":"no such frame","message":"unknown frame"}
            }));
        }
        if path.ends_with("/elements") && method == "POST" {
            let selector = body
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if selector == "iframe,frame" && current_frame.is_empty() {
                return JsonResponse(json!({
                    "value": [{"element-6066-11e4-a52e-4f735466cecf":"frame-0"}]
                }));
            }
            if selector == "iframe,frame" && current_frame == [0] {
                return JsonResponse(json!({
                    "value": [{"element-6066-11e4-a52e-4f735466cecf":"frame-1"}]
                }));
            }
            return JsonResponse(json!({ "value": [] }));
        }
        if path.ends_with("/element") && method == "POST" {
            let selector = body
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if selector.contains("data-co-apply-trigger") {
                return JsonResponse(json!({
                    "value": {"element-6066-11e4-a52e-4f735466cecf":"apply-trigger"}
                }));
            }
            if current_frame == [0, 0] && (selector.contains("co2") || selector.contains("co3")) {
                let element_id = if selector.contains("co3") {
                    "combobox-co3"
                } else {
                    "combobox-co2"
                };
                return JsonResponse(json!({
                    "value": {"element-6066-11e4-a52e-4f735466cecf":element_id}
                }));
            }
            return JsonResponse(json!({ "value": null }));
        }
        if path.ends_with("/element/apply-trigger/click") && method == "POST" {
            state.apply_trigger_clicks.fetch_add(1, Ordering::Relaxed);
            if let Some(target) = state.apply_trigger_target.lock().unwrap().clone() {
                *state.current_url.lock().unwrap() = target;
            }
            return JsonResponse(json!({ "value": null }));
        }
        if path.ends_with("/element/combobox-co3/value") && method == "POST" {
            return JsonResponse(json!({ "value": null }));
        }
        if path.ends_with("/element/resume-input/value") && method == "POST" {
            return JsonResponse(json!({ "value": null }));
        }
        if path.ends_with("/screenshot") {
            return JsonResponse(json!({ "value": "c2hvdA==" }));
        }
        if path.ends_with("/window/rect") {
            return JsonResponse(json!({ "value": null }));
        }
        if path.ends_with("/execute/sync") {
            let current_url = state.current_url.lock().unwrap().clone();
            let application_ready = state
                .application_form_url
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|expected| expected == &current_url);
            let value = match body.get("script").and_then(Value::as_str) {
                Some(script) if script.contains(APPLY_LINKS_SCRIPT_MARKER) => {
                    json!(state.application_links.lock().unwrap().clone())
                }
                Some(script) if script.contains(APPLY_TRIGGER_SCRIPT_MARKER) => state
                    .apply_trigger_result
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| json!({"action":"none"})),
                Some(script) if script == EXTRACT_FORM_SCRIPT && !application_ready => {
                    json!({
                        "title": if current_frame.is_empty() { "Employer — Engineer" } else { "" },
                        "fields": []
                    })
                }
                Some(script) if script == EXTRACT_FORM_SCRIPT && current_frame.is_empty() => {
                    json!({ "title":"Employer — Engineer", "fields":[] })
                }
                Some(script) if script == EXTRACT_FORM_SCRIPT && current_frame == [0] => {
                    let offset = body["args"][0].as_u64().unwrap_or_default();
                    json!({
                        "title":"",
                        "fields":[
                            {"id":format!("co{offset}"),"type":"text","label":"Search jobs","required":false}
                        ]
                    })
                }
                Some(script) if script == EXTRACT_FORM_SCRIPT && current_frame == [0, 0] => {
                    let offset = body["args"][0].as_u64().unwrap_or_default();
                    json!({
                        "title":"",
                        "fields":[
                            {"id":format!("co{offset}"),"type":"text","label":"Full name","required":false},
                            {"id":format!("co{}", offset + 1),"type":"file","label":"Resume/CV","required":true},
                            {"id":format!("co{}", offset + 2),"type":"file","label":"Cover letter","required":false}
                        ]
                    })
                }
                Some("return location.href")
                    if current_frame == [0, 0]
                        && *state.form_frame_url_unavailable.lock().unwrap() =>
                {
                    Value::Null
                }
                Some("return location.href") => {
                    if current_frame == [0, 0] {
                        json!(
                            state
                                .form_frame_url
                                .lock()
                                .unwrap()
                                .as_deref()
                                .unwrap_or("https://frame.example/apply")
                        )
                    } else {
                        json!("https://example.test/apply")
                    }
                }
                Some(script) if script == NAVIGATION_STATUS_SCRIPT => {
                    json!(*state.navigation_status.lock().unwrap())
                }
                Some(script) if script.contains(CONSENT_DISMISS_SCRIPT_MARKER) => {
                    json!(state.consent_result.lock().unwrap().unwrap_or(false))
                }
                Some(script) if script == DRIVE_FRAME_SNAPSHOT_MOCK => {
                    let nonce = body["args"][0].as_str().unwrap_or_default();
                    let frame_key = body["args"][1].as_str().unwrap_or_default();
                    json!({
                        "title": if current_frame.is_empty() { "Employer — Engineer" } else { "" },
                        "url": if current_frame.is_empty() { "https://example.test/apply" } else { "https://frame.example/apply" },
                        "controls":[{
                            "ref":format!("d{nonce}-{frame_key}-0"),
                            "kind":"text",
                            "label":format!("Question in frame {frame_key}"),
                            "identity":format!("Question in frame {frame_key}")
                        }]
                    })
                }
                Some(script) if script == DRIVE_FRAME_ACTION_MOCK => {
                    json!({"framePath":current_frame})
                }
                Some(script) if script == PAGE_SIGNAL_SCRIPT => json!({ "password": false }),
                Some(script) if script == PASSWORD_FRAME_SCRIPT => {
                    json!(state.password_frame.lock().unwrap().as_ref() == Some(&current_frame))
                }
                Some(script)
                    if script == COMBOBOX_OPEN_SCRIPT
                        || script == COMBOBOX_TYPE_SCRIPT
                        || script == COMBOBOX_SELECT_SCRIPT =>
                {
                    json!(true)
                }
                Some(script) if script == COMBOBOX_OPTIONS_SCRIPT => {
                    json!(state.combo_options.lock().unwrap().clone())
                }
                Some(script) if script == FILL_CONTROL_SCRIPT => json!(true),
                Some(script) if script == READBACK_SCRIPT => json!({
                    "mismatches": [],
                    "requiredEmpty": [],
                    "unverified": [],
                    "validationErrors": []
                }),
                _ => Value::Null,
            };
            return JsonResponse(json!({ "value": value }));
        }
        JsonResponse(json!({ "value": null }))
    }

    async fn start_frame_mock(
        state: Arc<FrameMockState>,
    ) -> (WebDriverSession, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_app = Router::new()
            .fallback(frame_webdriver_mock)
            .with_state(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, server_app).await.unwrap();
        });
        let browser = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url,
            session_id: "mock".to_owned(),
            driver: None,
            egress: None,
        };
        (browser, server)
    }

    fn performance_response_log(url: &str, status: u16, headers: Value) -> Value {
        json!({
            "message": json!({
                "message": {
                    "method": "Network.responseReceived",
                    "params": {
                        "type": "Document",
                        "response": {"url": url, "status": status, "headers": headers}
                    }
                }
            }).to_string()
        })
    }

    #[test]
    fn ac_358_navigation_response_status_matches_legacy_hard_block_classification() {
        let expected = [
            (
                401,
                HashMap::new(),
                "This page needs you to sign in first. Open it directly, log in, then paste the application-form URL here.",
            ),
            (
                407,
                HashMap::new(),
                "This page needs you to sign in first. Open it directly, log in, then paste the application-form URL here.",
            ),
            (
                451,
                HashMap::new(),
                "This page is blocked for legal/region reasons. We can't open the form here.",
            ),
            (
                403,
                HashMap::new(),
                "This page returned “403 access denied”. Open it directly in your browser to check.",
            ),
            (
                429,
                HashMap::new(),
                "The site is rate-limiting requests right now. Wait a minute, then try again or open it directly.",
            ),
            (
                503,
                HashMap::new(),
                "The site returned an error (status 503). Try again shortly, or open it directly.",
            ),
            (
                404,
                HashMap::new(),
                "This posting is gone (404). It's likely closed, or the link is wrong.",
            ),
            (
                410,
                HashMap::new(),
                "This posting is gone (404). It's likely closed, or the link is wrong.",
            ),
        ];
        for (status, headers, message) in expected {
            assert_eq!(
                navigation_block_message(status, &headers).as_deref(),
                Some(message)
            );
        }
        let mut cloudflare_headers = HashMap::new();
        cloudflare_headers.insert("cf-mitigated".to_owned(), "challenge".to_owned());
        assert_eq!(
            navigation_block_message(403, &cloudflare_headers).as_deref(),
            Some(
                "This page is behind a bot check. Open it directly in your browser, then paste the URL back here."
            )
        );
        assert_eq!(navigation_block_message(200, &HashMap::new()), None);
        assert_eq!(navigation_block_message(302, &HashMap::new()), None);

        let logs = vec![
            performance_response_log("https://example.test/job", 302, json!({})),
            performance_response_log(
                "https://example.test/apply#form",
                403,
                json!({"Cf-Ray": "abc123"}),
            ),
        ];
        let response =
            navigation_response_from_performance_log(&logs, "https://example.test/apply")
                .expect("the final landed document response should be selected");
        assert_eq!(response.status, 403);
        assert_eq!(
            response.headers.get("cf-ray").map(String::as_str),
            Some("abc123")
        );
    }

    #[tokio::test]
    async fn ac_358_session_blocks_navigation_response_before_consent_or_extraction() {
        let state = Arc::new(FrameMockState::default());
        *state.performance_logs.lock().unwrap() = vec![performance_response_log(
            "https://example.test/apply",
            403,
            json!({"Cf-Ray": "abc123"}),
        )];
        let (browser, server) = start_frame_mock(state.clone()).await;
        let result = ApplySessionManager::default()
            .open_with_browser(browser, "https://example.test/apply", &Map::new(), &[])
            .await;

        assert_eq!(
            result.unwrap_err(),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "This page is behind a bot check. Open it directly in your browser, then paste the URL back here.".to_owned()
            )
        );
        let commands = state.commands.lock().unwrap();
        assert!(!commands.iter().any(|command| {
            command["body"]["script"] == EXTRACT_FORM_SCRIPT
                || command["body"]["script"]
                    .as_str()
                    .is_some_and(|script| script.contains(CONSENT_DISMISS_SCRIPT_MARKER))
        }));
        server.abort();
    }

    #[tokio::test]
    async fn ac_358_navigation_status_fallback_blocks_when_performance_logs_are_unavailable() {
        let state = Arc::new(FrameMockState::default());
        *state.navigation_status.lock().unwrap() = 404;
        let (browser, server) = start_frame_mock(state.clone()).await;
        let result = ApplySessionManager::default()
            .open_with_browser(browser, "https://example.test/apply", &Map::new(), &[])
            .await;

        assert_eq!(
            result.unwrap_err(),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "This posting is gone (404). It's likely closed, or the link is wrong.".to_owned()
            )
        );
        let commands = state.commands.lock().unwrap();
        assert!(!commands.iter().any(|command| {
            command["body"]["script"] == EXTRACT_FORM_SCRIPT
                || command["body"]["script"]
                    .as_str()
                    .is_some_and(|script| script.contains(CONSENT_DISMISS_SCRIPT_MARKER))
        }));
        server.abort();
    }

    #[tokio::test]
    async fn ac_355_session_dismisses_consent_banner_and_preserves_info_issue() {
        let state = Arc::new(FrameMockState::default());
        *state.consent_result.lock().unwrap() = Some(true);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_app = Router::new()
            .fallback(frame_webdriver_mock)
            .with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, server_app).await.unwrap();
        });
        let browser = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url,
            session_id: "mock".to_owned(),
            driver: None,
            egress: None,
        };
        let manager = ApplySessionManager::default();
        let response = manager
            .open_with_browser(browser, "https://example.test/apply", &Map::new(), &[])
            .await
            .unwrap();

        assert_eq!(
            response["issues"],
            json!([{
                "level":"info",
                "code":"consent-dismissed",
                "message":"Dismissed a cookie banner to reach the form."
            }])
        );
        {
            let commands = state.commands.lock().unwrap();
            let consent = commands
                .iter()
                .position(|command| {
                    command["body"]["script"]
                        .as_str()
                        .is_some_and(|script| script.contains(CONSENT_DISMISS_SCRIPT_MARKER))
                })
                .unwrap();
            let extraction = commands
                .iter()
                .position(|command| command["body"]["script"] == EXTRACT_FORM_SCRIPT)
                .unwrap();
            assert!(consent < extraction);
            assert_eq!(commands[consent]["framePath"], json!([]));
            let script = commands[consent]["body"]["script"].as_str().unwrap();
            let selectors = [
                "#onetrust-accept-btn-handler",
                "#onetrust-button-accept-all",
                "#CybotCookiebotDialogBodyLevelButtonLevelOptinAllowAll",
                "#CybotCookiebotDialogBodyButtonAccept",
                r#".qc-cmp2-button[mode="primary"]"#,
                "#truste-consent-button",
            ];
            let positions = selectors
                .iter()
                .map(|selector| script.find(selector).unwrap())
                .collect::<Vec<_>>();
            assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
            for phrase in ["accept", "allow", "agree", "got it", "i agree"] {
                assert!(
                    script.contains(phrase),
                    "missing generic button phrase: {phrase}"
                );
            }
        }
        manager.close(response["id"].as_str().unwrap()).await;
        server.abort();
    }

    #[tokio::test]
    async fn ac_355_missing_banner_and_webdriver_errors_are_nonfatal() {
        let state = Arc::new(FrameMockState::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_app = Router::new()
            .fallback(frame_webdriver_mock)
            .with_state(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, server_app).await.unwrap();
        });
        let browser = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url,
            session_id: "mock".to_owned(),
            driver: None,
            egress: None,
        };
        let manager = ApplySessionManager::default();
        let response = manager
            .open_with_browser(browser, "https://example.test/apply", &Map::new(), &[])
            .await
            .unwrap();
        assert!(
            response["fields"]
                .as_array()
                .is_some_and(|fields| !fields.is_empty())
        );
        assert!(
            response["issues"]
                .as_array()
                .unwrap()
                .iter()
                .all(|issue| issue["code"] != "consent-dismissed")
        );
        manager.close(response["id"].as_str().unwrap()).await;
        server.abort();

        let unavailable = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: "http://127.0.0.1:1".to_owned(),
            session_id: "unavailable".to_owned(),
            driver: None,
            egress: None,
        };
        assert!(!unavailable.dismiss_consent().await);
    }

    #[tokio::test]
    async fn ac_362_retains_ambiguous_no_form_for_selected_cli() {
        let state = Arc::new(FrameMockState::default());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/application-form".to_owned());
        let (browser, server) = start_frame_mock(state.clone()).await;
        let manager = ApplySessionManager::default();
        let body = json!({"cliId":"claude"}).as_object().unwrap().clone();

        let response = manager
            .open_with_browser(browser, "https://example.test/jobs/123", &body, &[])
            .await
            .unwrap();

        assert_eq!(response["needsDrive"], true);
        assert_eq!(response["fields"], json!([]));
        assert_eq!(response["issues"], json!([]));
        assert_eq!(response["shots"], json!(["data:image/png;base64,c2hvdA=="]));
        let id = response["id"].as_str().unwrap();
        let snapshot = manager.prefill_snapshot(id).await.unwrap();
        assert_eq!(snapshot.title, "Employer — Engineer");
        assert!(snapshot.fields.is_empty());

        let drive = manager
            .drive_snapshot(id, DRIVE_FRAME_SNAPSHOT_MOCK)
            .await
            .unwrap();
        assert_eq!(drive["title"], "Employer — Engineer");
        assert!(
            drive["controls"]
                .as_array()
                .is_some_and(|controls| !controls.is_empty())
        );
        let session = manager.sessions.lock().await.get(id).cloned().unwrap();
        assert_eq!(
            session.lock().await.original_url,
            "https://example.test/jobs/123"
        );
        manager.close(id).await;
        server.abort();
    }

    #[tokio::test]
    async fn ac_362_keeps_unclassified_no_form_errors_and_blockers_closed() {
        let state = Arc::new(FrameMockState::default());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/application-form".to_owned());
        let (browser, server) = start_frame_mock(state).await;
        let manager = ApplySessionManager::default();
        let result = manager
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await;
        assert_eq!(
            result.unwrap_err(),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                NO_FORM_MESSAGE.to_owned()
            )
        );
        assert!(manager.sessions.lock().await.is_empty());
        server.abort();

        let state = Arc::new(FrameMockState::default());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/application-form".to_owned());
        let (browser, server) = start_frame_mock(state).await;
        let manager = ApplySessionManager::default();
        let body = json!({"cliId":""}).as_object().unwrap().clone();
        let result = manager
            .open_with_browser(browser, "https://example.test/jobs/123", &body, &[])
            .await;
        assert_eq!(
            result.unwrap_err(),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                NO_FORM_MESSAGE.to_owned()
            )
        );
        assert!(manager.sessions.lock().await.is_empty());
        server.abort();

        let state = Arc::new(FrameMockState::default());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/application-form".to_owned());
        let (browser, server) = start_frame_mock(state).await;
        let manager = ApplySessionManager::default();
        let body = json!({"cliId":"claude"}).as_object().unwrap().clone();
        let result = manager
            .open_with_browser(browser, "https://example.test/careers", &body, &[])
            .await;
        let (_, message) = result.unwrap_err();
        assert!(message.contains("careers listing"));
        assert!(manager.sessions.lock().await.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn ac_363_refuses_unsupported_nested_application_frame_on_open() {
        let state = Arc::new(FrameMockState::default());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/jobs/123".to_owned());
        *state.form_frame_url.lock().unwrap() =
            Some("https://tenant.myworkdayjobs.com/External/job/123".to_owned());
        let (browser, server) = start_frame_mock(state.clone()).await;
        let manager = ApplySessionManager::default();

        let response = manager
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await
            .unwrap();

        assert_eq!(response["unsupported"], true);
        assert_eq!(response["vendor"], "workday");
        assert!(manager.sessions.lock().await.is_empty());
        assert!(state.commands.lock().unwrap().iter().any(|command| {
            command["body"]["script"] == "return location.href"
                && command["framePath"] == json!([0, 0])
        }));
        assert!(state.commands.lock().unwrap().iter().any(|command| {
            command["method"] == "DELETE"
                && command["path"].as_str().unwrap().ends_with("/session/mock")
        }));
        server.abort();
    }

    #[tokio::test]
    async fn ac_363_refuses_configured_handoff_frame_on_open() {
        let state = Arc::new(FrameMockState::default());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/jobs/123".to_owned());
        *state.form_frame_url.lock().unwrap() = Some("https://private.example/careers".to_owned());
        let (browser, server) = start_frame_mock(state.clone()).await;
        let manager = ApplySessionManager::default();

        let response = manager
            .open_with_browser(
                browser,
                "https://example.test/jobs/123",
                &Map::new(),
                &["private.example".to_owned()],
            )
            .await
            .unwrap();

        assert_eq!(response["unsupported"], true);
        assert_eq!(response["vendor"], "handoff");
        assert_eq!(response["label"], "private.example");
        assert!(manager.sessions.lock().await.is_empty());
        assert!(state.commands.lock().unwrap().iter().any(|command| {
            command["method"] == "DELETE"
                && command["path"].as_str().unwrap().ends_with("/session/mock")
        }));
        server.abort();
    }

    #[tokio::test]
    async fn ac_363_keeps_supported_form_frame_usable() {
        let state = Arc::new(FrameMockState::default());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/jobs/123".to_owned());
        *state.form_frame_url.lock().unwrap() =
            Some("https://forms.example.test/application".to_owned());
        let (browser, server) = start_frame_mock(state).await;
        let manager = ApplySessionManager::default();

        let response = manager
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await
            .unwrap();

        assert_eq!(response["fields"].as_array().unwrap().len(), 3);
        assert!(response["unsupported"].is_null());
        assert_eq!(manager.sessions.lock().await.len(), 1);
        manager.close(response["id"].as_str().unwrap()).await;
        server.abort();
    }

    #[tokio::test]
    async fn ac_363_keeps_session_when_form_frame_url_is_inaccessible() {
        let state = Arc::new(FrameMockState::default());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/jobs/123".to_owned());
        *state.form_frame_url_unavailable.lock().unwrap() = true;
        let (browser, server) = start_frame_mock(state).await;
        let manager = ApplySessionManager::default();

        let response = manager
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await
            .unwrap();

        assert_eq!(response["fields"].as_array().unwrap().len(), 3);
        assert!(response["unsupported"].is_null());
        assert_eq!(manager.sessions.lock().await.len(), 1);
        manager.close(response["id"].as_str().unwrap()).await;
        server.abort();
    }

    #[tokio::test]
    async fn ac_356_follows_safe_application_href_and_reextracts() {
        let state = Arc::new(FrameMockState::default());
        let target = "https://jobs.lever.co/acme/role/application";
        *state.application_links.lock().unwrap() = vec![
            "https://www.greenhouse.io/careers".to_owned(),
            "https://jobs.lever.co/acme/submit-application".to_owned(),
            target.to_owned(),
            "https://jobs.ashbyhq.com/acme/other-role".to_owned(),
        ];
        *state.application_form_url.lock().unwrap() = Some(target.to_owned());
        let (browser, server) = start_frame_mock(state.clone()).await;
        let manager = ApplySessionManager::default();
        let response = manager
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await
            .unwrap();

        assert_eq!(response["fields"].as_array().unwrap().len(), 3);
        assert_eq!(state.current_url.lock().unwrap().as_str(), target);
        {
            let commands = state.commands.lock().unwrap();
            let navigations = commands
                .iter()
                .filter(|command| {
                    command["path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("/url"))
                        && command["method"] == "POST"
                })
                .map(|command| command["body"]["url"].as_str().unwrap_or_default())
                .collect::<Vec<_>>();
            assert_eq!(navigations, ["https://example.test/jobs/123", target]);
            let link_check = commands
                .iter()
                .position(|command| {
                    command["body"]["script"]
                        .as_str()
                        .is_some_and(|script| script.contains(APPLY_LINKS_SCRIPT_MARKER))
                })
                .unwrap();
            let follow = commands
                .iter()
                .rposition(|command| {
                    command["path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("/url"))
                        && command["method"] == "POST"
                })
                .unwrap();
            assert!(link_check < follow);
            let script = commands[link_check]["body"]["script"].as_str().unwrap();
            assert!(script.contains(".slice(0, 20)"));
            for marker in [
                "ashbyhq",
                "greenhouse",
                "lever.co",
                "smartrecruiters",
                "workable",
                "recruitee",
                "bamboohr",
                "jobvite",
                "teamtailor",
                "myworkdayjobs",
                "myworkdaysite",
                "icims.com",
                "ultipro.com",
                "ultipro.ca",
                "'/apply'",
                "'/application'",
            ] {
                assert!(
                    script.contains(marker),
                    "missing application selector: {marker}"
                );
            }
        }
        manager.close(response["id"].as_str().unwrap()).await;
        server.abort();
    }

    #[tokio::test]
    async fn ac_356_refuses_unsafe_or_unsupported_application_hrefs() {
        assert!(is_application_href(
            "HTTP://jobs.lever.co/acme/role/application"
        ));
        assert!(!is_application_href("/jobs/acme/apply"));
        assert!(!is_application_href("https://jobs.lever.co/acme/submit"));
        assert!(!is_application_href("https://www.greenhouse.io/careers"));
        assert!(!is_application_href("https://example.test/"));

        let private_state = Arc::new(FrameMockState::default());
        *private_state.application_links.lock().unwrap() =
            vec!["http://127.0.0.1/apply".to_owned()];
        *private_state.application_form_url.lock().unwrap() =
            Some("https://jobs.lever.co/acme/application".to_owned());
        let (browser, private_server) = start_frame_mock(private_state.clone()).await;
        let manager = ApplySessionManager::default();
        assert!(
            manager
                .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[],)
                .await
                .is_err()
        );
        {
            let commands = private_state.commands.lock().unwrap();
            assert_eq!(
                commands
                    .iter()
                    .filter(|command| {
                        command["path"]
                            .as_str()
                            .is_some_and(|path| path.ends_with("/url"))
                            && command["method"] == "POST"
                    })
                    .count(),
                1
            );
        }
        private_server.abort();

        let unsupported_state = Arc::new(FrameMockState::default());
        *unsupported_state.application_links.lock().unwrap() =
            vec!["https://tenant.myworkdayjobs.com/External/job/123".to_owned()];
        *unsupported_state.application_form_url.lock().unwrap() =
            Some("https://jobs.lever.co/acme/application".to_owned());
        let (browser, unsupported_server) = start_frame_mock(unsupported_state.clone()).await;
        let response = ApplySessionManager::default()
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await
            .unwrap();
        assert_eq!(response["unsupported"], true);
        assert_eq!(response["vendor"], "workday");
        assert_eq!(
            response["postingUrl"],
            "https://tenant.myworkdayjobs.com/External/job/123"
        );
        assert_eq!(
            unsupported_state
                .commands
                .lock()
                .unwrap()
                .iter()
                .filter(|command| {
                    command["path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("/url"))
                        && command["method"] == "POST"
                })
                .count(),
            1
        );
        unsupported_server.abort();
    }

    #[tokio::test]
    async fn ac_356_rechecks_redirect_before_extraction() {
        let state = Arc::new(FrameMockState::default());
        *state.application_links.lock().unwrap() =
            vec!["https://jobs.lever.co/acme/role/application".to_owned()];
        *state.application_form_url.lock().unwrap() =
            Some("https://jobs.lever.co/acme/role/application".to_owned());
        *state.redirect_to.lock().unwrap() =
            Some("https://tenant.myworkdayjobs.com/External/job/123".to_owned());
        let (browser, server) = start_frame_mock(state.clone()).await;
        let response = ApplySessionManager::default()
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await
            .unwrap();

        assert_eq!(response["unsupported"], true);
        assert_eq!(response["vendor"], "workday");
        assert_eq!(
            response["postingUrl"],
            "https://tenant.myworkdayjobs.com/External/job/123"
        );
        assert_eq!(state.url_navigations.load(Ordering::Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn ac_356_honors_no_apply_button_override() {
        let state = Arc::new(FrameMockState::default());
        *state.application_links.lock().unwrap() =
            vec!["https://jobs.lever.co/acme/role/application".to_owned()];
        *state.application_form_url.lock().unwrap() =
            Some("https://jobs.lever.co/acme/role/application".to_owned());
        let (browser, server) = start_frame_mock(state.clone()).await;
        let body: Map<String, Value> = serde_json::from_value(json!({"_noApplyBtn":true})).unwrap();
        assert!(
            ApplySessionManager::default()
                .open_with_browser(browser, "https://example.test/jobs/123", &body, &[],)
                .await
                .is_err()
        );
        let commands = state.commands.lock().unwrap();
        assert!(commands.iter().all(|command| {
            !command["body"]["script"]
                .as_str()
                .is_some_and(|script| script.contains(APPLY_LINKS_SCRIPT_MARKER))
                && !command["body"]["script"]
                    .as_str()
                    .is_some_and(|script| script.contains(APPLY_TRIGGER_SCRIPT_MARKER))
        }));
        assert_eq!(
            commands
                .iter()
                .filter(|command| {
                    command["path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("/url"))
                        && command["method"] == "POST"
                })
                .count(),
            1
        );
        drop(commands);
        server.abort();
    }

    #[tokio::test]
    async fn ac_357_clicks_visible_safe_apply_trigger_after_links_fail() {
        let state = Arc::new(FrameMockState::default());
        let target = "https://example.test/jobs/123";
        *state.apply_trigger_result.lock().unwrap() = Some(json!({"action":"click","href":null}));
        *state.apply_trigger_target.lock().unwrap() =
            Some("https://example.test/application".to_owned());
        *state.application_form_url.lock().unwrap() =
            Some("https://example.test/application".to_owned());
        let (browser, server) = start_frame_mock(state.clone()).await;
        let manager = ApplySessionManager::default();
        let response = manager
            .open_with_browser(browser, target, &Map::new(), &[])
            .await
            .unwrap();

        assert_eq!(response["fields"].as_array().unwrap().len(), 3);
        assert_eq!(state.apply_trigger_clicks.load(Ordering::Relaxed), 1);
        {
            let commands = state.commands.lock().unwrap();
            let trigger = commands
                .iter()
                .position(|command| {
                    command["body"]["script"]
                        .as_str()
                        .is_some_and(|script| script.contains(APPLY_TRIGGER_SCRIPT_MARKER))
                })
                .unwrap();
            let click = commands
                .iter()
                .position(|command| {
                    command["path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("/element/apply-trigger/click"))
                })
                .unwrap();
            let reextract = commands
                .iter()
                .rposition(|command| command["body"]["script"] == EXTRACT_FORM_SCRIPT)
                .unwrap();
            assert!(trigger < click && click < reextract);
            let script = commands[trigger]["body"]["script"].as_str().unwrap();
            for selector in [
                "button",
                "[role=\"button\"]",
                "a",
                "[role=\"link\"]",
                "start application",
                "begin application",
                "submit",
                "withdraw",
            ] {
                assert!(
                    script.contains(selector),
                    "missing trigger guard: {selector}"
                );
            }
        }
        manager.close(response["id"].as_str().unwrap()).await;
        server.abort();
    }

    #[tokio::test]
    async fn ac_357_refuses_submit_controls_and_unsupported_trigger_hrefs() {
        let submit_state = Arc::new(FrameMockState::default());
        *submit_state.application_form_url.lock().unwrap() =
            Some("https://example.test/application".to_owned());
        *submit_state.apply_trigger_result.lock().unwrap() =
            Some(json!({"action":"skip","reason":"submit"}));
        let (browser, submit_server) = start_frame_mock(submit_state.clone()).await;
        assert!(
            ApplySessionManager::default()
                .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[],)
                .await
                .is_err()
        );
        assert_eq!(submit_state.apply_trigger_clicks.load(Ordering::Relaxed), 0);
        submit_server.abort();

        let blocked_state = Arc::new(FrameMockState::default());
        *blocked_state.application_form_url.lock().unwrap() =
            Some("https://example.test/application".to_owned());
        *blocked_state.apply_trigger_result.lock().unwrap() = Some(json!({
            "action":"click",
            "href":"https://tenant.myworkdayjobs.com/External/job/123"
        }));
        let (browser, blocked_server) = start_frame_mock(blocked_state.clone()).await;
        let response = ApplySessionManager::default()
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await
            .unwrap();
        assert_eq!(response["unsupported"], true);
        assert_eq!(response["vendor"], "workday");
        assert_eq!(
            blocked_state.apply_trigger_clicks.load(Ordering::Relaxed),
            0
        );
        blocked_server.abort();

        let redirect_state = Arc::new(FrameMockState::default());
        *redirect_state.application_form_url.lock().unwrap() =
            Some("https://example.test/application".to_owned());
        *redirect_state.apply_trigger_result.lock().unwrap() =
            Some(json!({"action":"click","href":null}));
        *redirect_state.apply_trigger_target.lock().unwrap() =
            Some("https://tenant.myworkdayjobs.com/External/job/123".to_owned());
        let (browser, redirect_server) = start_frame_mock(redirect_state.clone()).await;
        let response = ApplySessionManager::default()
            .open_with_browser(browser, "https://example.test/jobs/123", &Map::new(), &[])
            .await
            .unwrap();
        assert_eq!(response["unsupported"], true);
        assert_eq!(response["vendor"], "workday");
        assert_eq!(
            redirect_state.apply_trigger_clicks.load(Ordering::Relaxed),
            1
        );
        redirect_server.abort();
    }

    #[tokio::test]
    async fn ac_352_extracts_richest_child_frame_and_fills_text_and_resume_there() {
        static NEXT_UPLOAD: AtomicU64 = AtomicU64::new(0);
        let source = env::temp_dir().join(format!(
            "career-ops-ac352-source-{}-{}.pdf",
            std::process::id(),
            NEXT_UPLOAD.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&source, b"%PDF-1.4 child frame resume").unwrap();

        let state = Arc::new(FrameMockState::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_app = Router::new()
            .fallback(frame_webdriver_mock)
            .with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, server_app).await.unwrap();
        });
        let browser = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: base_url.clone(),
            session_id: "mock".to_owned(),
            driver: None,
            egress: None,
        };
        let extracted = browser.extract_form().await.unwrap();
        assert_eq!(extracted.title, "Employer — Engineer");
        assert_eq!(extracted.fields.len(), 3);
        assert_eq!(extracted.fields[0]["id"], "co1");
        assert_eq!(extracted.fields[0]["framePath"], json!([0, 0]));
        assert_eq!(extracted.fields[1]["id"], "co2");
        assert_eq!(extracted.fields[1]["framePath"], json!([0, 0]));
        assert_ne!(extracted.fields[0]["id"], "co0");

        let live = LiveSession {
            created_at: Instant::now(),
            original_url: String::new(),
            browser: Some(browser),
            title: extracted.title,
            fields: extracted.fields,
            handoff_hosts: Vec::new(),
            written: HashMap::new(),
            uploads: Vec::new(),
        };
        let manager = ApplySessionManager {
            sessions: Arc::new(Mutex::new(HashMap::from([(
                "apply-child-frame".to_owned(),
                Arc::new(Mutex::new(live)),
            )]))),
            enabled: true,
        };
        let body = serde_json::from_value::<Map<String, Value>>(
            json!({"sessionId":"apply-child-frame","handoff":true}),
        )
        .unwrap();
        let answers =
            serde_json::from_value::<Map<String, Value>>(json!({"co1":"Candidate"})).unwrap();
        let profile = serde_yaml_ng::Value::Mapping(Default::default());
        let result = manager
            .fill(ApplyFillRequest {
                id: "apply-child-frame",
                body: &body,
                answers: &answers,
                edited: &[],
                profile: &profile,
                cv_attachment: Some((&source, "Candidate-Engineer-CV.pdf")),
                request_handoff: true,
            })
            .await
            .unwrap();
        assert_eq!(result["cvAttached"], true);
        assert_eq!(result["handedOff"], true);
        assert_eq!(result["navigated"], false);
        assert_eq!(result["steps"].as_array().unwrap().len(), 2);

        {
            let commands = state.commands.lock().unwrap();
            let child_fill = commands.iter().find(|command| {
                command["path"].as_str() == Some("/session/mock/execute/sync")
                    && command["body"]["script"] == FILL_CONTROL_SCRIPT
            });
            assert!(child_fill.is_some_and(|command| {
                command["framePath"] == json!([0, 0]) && command["body"]["args"][0] == "co1"
            }));
            let child_readback = commands.iter().find(|command| {
                command["path"].as_str() == Some("/session/mock/execute/sync")
                    && command["body"]["script"] == READBACK_SCRIPT
            });
            assert!(child_readback.is_some_and(|command| command["framePath"] == json!([0, 0])));
            let child_upload = commands.iter().find(|command| {
                command["path"].as_str() == Some("/session/mock/element")
                    && command["body"]["value"]
                        .as_str()
                        .is_some_and(|value| value.contains("co2"))
            });
            assert!(child_upload.is_some_and(|command| command["framePath"] == json!([0, 0])));
            assert_eq!(
                commands
                    .iter()
                    .filter(|command| command["path"].as_str() == Some("/session/mock/element"))
                    .count(),
                1,
                "the cover-letter input must not be targeted"
            );
            assert!(commands.iter().any(|command| command["path"].as_str()
                == Some("/session/mock/window/rect")
                && command["framePath"] == json!([])));
        }
        manager.close("apply-child-frame").await;

        *state.password_frame.lock().unwrap() = Some(vec![0]);
        let password_browser = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url,
            session_id: "mock".to_owned(),
            driver: None,
            egress: None,
        };
        let password_manager = ApplySessionManager {
            sessions: Arc::new(Mutex::new(HashMap::from([(
                "apply-password-frame".to_owned(),
                Arc::new(Mutex::new(LiveSession {
                    created_at: Instant::now(),
                    original_url: String::new(),
                    browser: Some(password_browser),
                    title: "Employer — Engineer".to_owned(),
                    fields: vec![
                        json!({"id":"co1","framePath":[0,0],"type":"text","label":"Full name"}),
                    ],
                    handoff_hosts: Vec::new(),
                    written: HashMap::new(),
                    uploads: Vec::new(),
                })),
            )]))),
            enabled: true,
        };
        let password_body = serde_json::from_value::<Map<String, Value>>(
            json!({"sessionId":"apply-password-frame","handoff":true}),
        )
        .unwrap();
        let password_result = password_manager
            .fill(ApplyFillRequest {
                id: "apply-password-frame",
                body: &password_body,
                answers: &answers,
                edited: &[],
                profile: &profile,
                cv_attachment: Some((&source, "Candidate-Engineer-CV.pdf")),
                request_handoff: true,
            })
            .await
            .unwrap();
        assert_eq!(password_result["handedOff"], false);
        assert_eq!(password_result["steps"], json!([]));
        assert!(
            password_result["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| issue["code"] == "login-wall")
        );
        password_manager.close("apply-password-frame").await;
        std::fs::remove_file(source).unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn ac_354_drive_snapshots_and_actions_keep_server_owned_frame_paths() {
        let state = Arc::new(FrameMockState::default());
        *state.form_frame_url.lock().unwrap() = Some("https://handoff.example/apply".to_owned());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_app = Router::new()
            .fallback(frame_webdriver_mock)
            .with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, server_app).await.unwrap();
        });
        let browser = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url,
            session_id: "mock".to_owned(),
            driver: None,
            egress: None,
        };
        let manager = ApplySessionManager {
            sessions: Arc::new(Mutex::new(HashMap::from([(
                "apply-drive-frames".to_owned(),
                Arc::new(Mutex::new(LiveSession {
                    created_at: Instant::now(),
                    original_url: String::new(),
                    browser: Some(browser),
                    title: "Employer — Engineer".to_owned(),
                    fields: vec![json!({"id":"co1","framePath":[0,0]})],
                    handoff_hosts: vec!["handoff.example".to_owned()],
                    written: HashMap::new(),
                    uploads: Vec::new(),
                })),
            )]))),
            enabled: true,
        };

        let first = manager
            .drive_snapshot("apply-drive-frames", DRIVE_FRAME_SNAPSHOT_MOCK)
            .await
            .unwrap();
        let second = manager
            .drive_snapshot("apply-drive-frames", DRIVE_FRAME_SNAPSHOT_MOCK)
            .await
            .unwrap();
        assert_eq!(second["title"], "Employer — Engineer");
        assert_eq!(second["url"], "https://example.test/apply");
        let first_refs = first["controls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|control| control["ref"].as_str().unwrap().to_owned())
            .collect::<std::collections::HashSet<_>>();
        let controls = second["controls"].as_array().unwrap();
        let refs = controls
            .iter()
            .map(|control| control["ref"].as_str().unwrap().to_owned())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(controls.len(), 3);
        assert_eq!(refs.len(), controls.len());
        assert!(first_refs.is_disjoint(&refs));
        assert!(
            controls
                .iter()
                .any(|control| control["framePath"] == json!([]))
        );
        assert!(
            controls
                .iter()
                .any(|control| control["framePath"] == json!([0]))
        );
        let child = controls
            .iter()
            .find(|control| control["framePath"] == json!([0, 0]))
            .unwrap();
        let action = manager
            .drive_eval_for_control(
                "apply-drive-frames",
                DRIVE_FRAME_ACTION_MOCK,
                vec![child["ref"].clone()],
                child,
            )
            .await
            .unwrap();
        assert_eq!(action["framePath"], json!([0, 0]));
        assert!(state.frame_path.lock().unwrap().is_empty());

        let refusal = manager
            .drive_refusal("apply-drive-frames", &Map::new())
            .await
            .unwrap();
        assert_eq!(refusal["vendor"], "handoff");
        assert_eq!(refusal["postingUrl"], "https://handoff.example/apply");
        {
            let commands = state.commands.lock().unwrap();
            assert!(commands.iter().any(|command| {
                command["body"]["script"] == DRIVE_FRAME_ACTION_MOCK
                    && command["framePath"] == json!([0, 0])
            }));
            assert!(commands.iter().any(|command| {
                command["body"]["script"] == "return location.href"
                    && command["framePath"] == json!([0, 0])
            }));
        }
        server.abort();
    }

    #[tokio::test]
    async fn ac_347_live_fill_uses_retained_fields_and_only_moves_the_window_after_gates() {
        let captured = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_app = Router::new()
            .fallback(webdriver_mock)
            .with_state(captured.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, server_app).await.unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let fields = vec![
            json!({ "id": "co0", "type": "text", "label": "Full name", "required": true }),
            json!({ "id": "co1", "type": "select", "label": "Department", "options": ["Engineering"] }),
            json!({ "id": "co2", "type": "checkbox", "label": "I agree to the privacy policy", "options": ["Yes"] }),
        ];
        let live = LiveSession {
            created_at: Instant::now(),
            original_url: String::new(),
            browser: Some(WebDriverSession {
                client,
                base_url,
                session_id: "mock".to_owned(),
                driver: None,
                egress: None,
            }),
            title: "Acme — Engineer".to_owned(),
            fields,
            handoff_hosts: Vec::new(),
            written: HashMap::new(),
            uploads: Vec::new(),
        };
        let mut sessions = HashMap::new();
        sessions.insert("apply-test".to_owned(), Arc::new(Mutex::new(live)));
        let manager = ApplySessionManager {
            sessions: Arc::new(Mutex::new(sessions)),
            enabled: true,
        };
        let body = serde_json::from_value::<Map<String, Value>>(
            json!({"sessionId":"apply-test","handoff":true}),
        )
        .unwrap();
        let answers = serde_json::from_value::<Map<String, Value>>(
            json!({"co0":"Candidate","co1":"Engineering","co2":"yes"}),
        )
        .unwrap();
        let profile = serde_yaml_ng::Value::Mapping(Default::default());
        let result = manager
            .fill(ApplyFillRequest {
                id: "apply-test",
                body: &body,
                answers: &answers,
                edited: &[],
                profile: &profile,
                cv_attachment: None,
                request_handoff: true,
            })
            .await
            .unwrap();

        assert_eq!(result["handedOff"], true);
        assert_eq!(result["cvAttached"], false);
        assert_eq!(result["steps"].as_array().unwrap().len(), 3);
        assert_eq!(result["steps"][0]["ok"], true);
        assert_eq!(result["steps"][2]["ok"], false);
        assert_eq!(result["issues"], json!([]));

        let commands = captured.lock().unwrap().clone();
        let scripts = commands
            .iter()
            .filter_map(|command| command["body"]["script"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            scripts
                .iter()
                .filter(|script| **script == FILL_CONTROL_SCRIPT)
                .count(),
            2
        );
        assert_eq!(
            scripts
                .iter()
                .filter(|script| **script == READBACK_SCRIPT)
                .count(),
            1
        );
        assert!(
            scripts
                .iter()
                .all(|script| !script.to_ascii_lowercase().contains("submit"))
        );
        assert!(commands.iter().any(|command| {
            command["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("/window/rect"))
        }));
        manager.close("apply-test").await;
        server.abort();
    }

    fn mocked_apply_manager(
        id: &str,
        title: &str,
        fields: Vec<Value>,
        base_url: &str,
    ) -> ApplySessionManager {
        let browser = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: base_url.to_owned(),
            session_id: "mock".to_owned(),
            driver: None,
            egress: None,
        };
        let live = LiveSession {
            created_at: Instant::now(),
            original_url: String::new(),
            browser: Some(browser),
            title: title.to_owned(),
            fields,
            handoff_hosts: Vec::new(),
            written: HashMap::new(),
            uploads: Vec::new(),
        };
        ApplySessionManager {
            sessions: Arc::new(Mutex::new(HashMap::from([(
                id.to_owned(),
                Arc::new(Mutex::new(live)),
            )]))),
            enabled: true,
        }
    }

    #[tokio::test]
    async fn ac_351_uploads_only_resume_file_fields_with_review_name_and_keeps_failed_upload_on_page()
     {
        static NEXT_UPLOAD: AtomicU64 = AtomicU64::new(0);
        let source = env::temp_dir().join(format!(
            "career-ops-apply-cv-source-{}-{}.pdf",
            std::process::id(),
            NEXT_UPLOAD.fetch_add(1, Ordering::Relaxed)
        ));
        let bytes = b"%PDF-1.4 tailored resume";
        std::fs::write(&source, bytes).unwrap();

        let captured = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_app = Router::new()
            .fallback(webdriver_mock)
            .with_state(captured.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, server_app).await.unwrap();
        });
        let body = serde_json::from_value::<Map<String, Value>>(
            json!({"sessionId":"apply-attach","handoff":true}),
        )
        .unwrap();
        let empty_answers = Map::new();
        let profile = serde_yaml_ng::Value::Mapping(Default::default());
        let fields = vec![
            json!({"id":"co0","type":"file","label":"Resume/CV","required":true}),
            json!({"id":"co1","type":"file","label":"Cover letter","required":false}),
            json!({"id":"co2","type":"file","label":"Portfolio","required":false}),
        ];
        let manager = mocked_apply_manager("apply-attach", "Acme — Engineer", fields, &base_url);
        let result = manager
            .fill(ApplyFillRequest {
                id: "apply-attach",
                body: &body,
                answers: &empty_answers,
                edited: &[],
                profile: &profile,
                cv_attachment: Some((&source, "Jane-Doe-Engineer-CV.pdf")),
                request_handoff: true,
            })
            .await
            .unwrap();

        assert_eq!(result["cvAttached"], true);
        assert_eq!(result["handedOff"], true);
        assert_eq!(result["steps"].as_array().unwrap().len(), 1);
        assert_eq!(result["steps"][0]["fieldId"], "co0");
        assert_eq!(result["steps"][0]["ok"], true);
        let commands = captured.lock().unwrap().clone();
        let element_lookups = commands
            .iter()
            .filter(|command| command["path"].as_str() == Some("/session/mock/element"))
            .collect::<Vec<_>>();
        assert_eq!(element_lookups.len(), 1);
        assert!(
            element_lookups[0]["body"]["value"]
                .as_str()
                .unwrap()
                .contains("co0")
        );
        assert!(
            !element_lookups[0]["body"]["value"]
                .as_str()
                .unwrap()
                .contains("co1")
        );
        let upload = commands
            .iter()
            .find(|command| {
                command["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("/element/mock-file/value"))
            })
            .unwrap();
        let uploaded_path = PathBuf::from(upload["body"]["text"].as_str().unwrap());
        assert_eq!(
            uploaded_path.file_name().unwrap(),
            "Jane-Doe-Engineer-CV.pdf"
        );
        assert_eq!(upload["uploadedBytes"], json!(bytes));
        assert!(
            uploaded_path.exists(),
            "temporary upload copy must stay available until the application is closed"
        );
        manager.close("apply-attach").await;
        assert!(
            !uploaded_path.exists(),
            "temporary upload copy must be removed when its session closes"
        );

        let failed_manager = mocked_apply_manager(
            "apply-failed",
            "Acme — Engineer",
            vec![json!({"id":"co99","type":"file","label":"Resume","required":true})],
            &base_url,
        );
        let failed = failed_manager
            .fill(ApplyFillRequest {
                id: "apply-failed",
                body: &body,
                answers: &empty_answers,
                edited: &[],
                profile: &profile,
                cv_attachment: Some((&source, "Jane-Doe-Engineer-CV.pdf")),
                request_handoff: true,
            })
            .await
            .unwrap();
        assert_eq!(failed["handedOff"], false);
        assert_eq!(failed["steps"][0]["ok"], false);
        assert!(
            failed["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| issue["code"] == "resume-missing")
        );
        failed_manager.close("apply-failed").await;

        let optional_manager = mocked_apply_manager(
            "apply-optional",
            "Acme — Engineer",
            vec![json!({"id":"co7","type":"file","label":"Resume","required":false})],
            &base_url,
        );
        let optional = optional_manager
            .fill(ApplyFillRequest {
                id: "apply-optional",
                body: &body,
                answers: &empty_answers,
                edited: &[],
                profile: &profile,
                cv_attachment: None,
                request_handoff: true,
            })
            .await
            .unwrap();
        assert_eq!(optional["cvAttached"], false);
        assert_eq!(optional["handedOff"], true);
        optional_manager.close("apply-optional").await;

        std::fs::remove_file(source).unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn ac_349_retains_form_title_and_fields_for_prefill() {
        let manager = ApplySessionManager::default();
        manager.sessions.lock().await.insert(
            "apply-prefill".to_owned(),
            Arc::new(Mutex::new(LiveSession {
                created_at: Instant::now(),
                original_url: String::new(),
                browser: None,
                title: "Acme — Principal Engineer".to_owned(),
                fields: vec![json!({"id":"f1","type":"textarea","label":"Why Acme?"})],
                handoff_hosts: Vec::new(),
                written: HashMap::new(),
                uploads: Vec::new(),
            })),
        );

        let snapshot = manager.prefill_snapshot("apply-prefill").await.unwrap();
        assert_eq!(snapshot.title, "Acme — Principal Engineer");
        assert_eq!(snapshot.fields[0]["id"], "f1");
        assert!(manager.prefill_snapshot("missing").await.is_none());
    }

    #[test]
    fn webdriver_output_port_parser_is_bounded_and_exact() {
        assert_eq!(
            parse_started_port("ChromeDriver was started successfully on port 43711."),
            Some(43711)
        );
        assert_eq!(parse_started_port("Starting ChromeDriver on port 0"), None);
        assert_eq!(parse_started_port("unrelated output"), None);
        assert_eq!(
            parse_started_port("ChromeDriver started on port 70000"),
            None
        );
    }

    #[test]
    fn ac_347_fill_script_only_targets_fields_and_never_submits() {
        assert!(FILL_CONTROL_SCRIPT.contains("[data-co-field]"));
        assert!(!FILL_CONTROL_SCRIPT.to_ascii_lowercase().contains("submit"));
        assert!(!FILL_CONTROL_SCRIPT.contains(".click("));
        assert!(!FILL_CONTROL_SCRIPT.contains("requestSubmit"));
        assert!(!FILL_CONTROL_SCRIPT.contains("form.submit"));
        assert!(FILL_CONTROL_SCRIPT.contains("kind === 'file'"));
        assert!(FILL_CONTROL_SCRIPT.contains("const consent"));
    }

    #[test]
    fn ac_348_readback_emits_mismatch_empty_unverified_and_validation_issues() {
        let issues = readback_issues(&json!({
            "mismatches": ["Name", "Name", "Department"],
            "requiredEmpty": ["Department"],
            "unverified": ["Work history"],
            "validationErrors": ["Enter a valid email address"]
        }));
        assert_eq!(issues.len(), 4);
        assert_eq!(issues[0]["code"], "fill-mismatch");
        assert_eq!(
            issues[0]["message"],
            "These answers didn't seem to land on the real form — check them: Name, Department."
        );
        assert_eq!(issues[1]["code"], "required-empty");
        assert_eq!(issues[1]["labels"], json!(["Department"]));
        assert_eq!(issues[2]["code"], "fill-unverified");
        assert_eq!(issues[3]["code"], "validation");
        assert_eq!(
            issues[3]["message"],
            "The form flagged: “Enter a valid email address”."
        );
    }

    #[test]
    fn ac_348_failed_readback_marks_every_retained_field_unverified() {
        let fields = vec![
            json!({"id":"co0","type":"text","label":"Full name","required":true}),
            json!({"id":"co1","type":"file","label":"Resume","required":false}),
        ];
        let failure = readback_failure(&fields);
        let issues = readback_issues(&failure);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0]["code"], "fill-unverified");
        assert_eq!(
            issues[0]["message"],
            "Couldn't read these back, so they are not counted as pre-filled: Full name, Resume."
        );
    }

    #[test]
    fn ac_353_checkbox_answers_preserve_known_comma_options() {
        let options = vec!["Sales, Marketing".to_owned(), "Engineering".to_owned()];
        assert_eq!(
            checkbox_selections("Sales, Marketing, Engineering", &options),
            vec!["Sales, Marketing", "Engineering"]
        );
        assert_eq!(
            checkbox_selections("Sales, Marketing", &options),
            vec!["Sales, Marketing"]
        );
        assert_eq!(
            checkbox_selections("Sales, Unknown", &options),
            vec!["Sales", "Unknown"]
        );
    }

    #[test]
    fn ac_353_combobox_option_matching_is_exact_or_unique_whole_word() {
        let options = vec![
            "Software Engineer".to_owned(),
            "Engineering Manager".to_owned(),
            "Product Manager".to_owned(),
        ];
        assert_eq!(pick_combobox_option(&options, "software engineer"), Some(0));
        assert_eq!(pick_combobox_option(&options, "Engineer"), Some(0));
        assert_eq!(pick_combobox_option(&options, "US"), None);

        let ambiguous = vec!["London Office".to_owned(), "Office London".to_owned()];
        assert_eq!(pick_combobox_option(&ambiguous, "London"), None);
        assert_eq!(pick_combobox_option(&ambiguous, ""), None);
        assert_eq!(
            pick_combobox_option(
                &[
                    "São Paulo, Brazil".to_owned(),
                    "São Paulo Office".to_owned()
                ],
                "São Paulo"
            ),
            None
        );
    }

    #[tokio::test]
    async fn ac_353_fill_uses_option_lists_and_never_enters_a_combobox() {
        let state = Arc::new(FrameMockState::default());
        *state.combo_options.lock().unwrap() = vec![
            "Software Engineer".to_owned(),
            "Engineering Manager".to_owned(),
        ];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_app = Router::new()
            .fallback(frame_webdriver_mock)
            .with_state(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, server_app).await.unwrap();
        });
        let fields = vec![
            json!({
                "id":"co1","framePath":[0,0],"type":"checkbox","label":"Departments",
                "options":["Sales, Marketing","Engineering"]
            }),
            json!({
                "id":"co2","framePath":[0,0],"type":"text","label":"Role",
                "combobox":true
            }),
        ];
        let browser = WebDriverSession {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url: base_url.clone(),
            session_id: "mock".to_owned(),
            driver: None,
            egress: None,
        };
        let manager = ApplySessionManager {
            sessions: Arc::new(Mutex::new(HashMap::from([(
                "apply-controls".to_owned(),
                Arc::new(Mutex::new(LiveSession {
                    created_at: Instant::now(),
                    original_url: String::new(),
                    browser: Some(browser),
                    title: "Employer — Engineer".to_owned(),
                    fields,
                    handoff_hosts: Vec::new(),
                    written: HashMap::new(),
                    uploads: Vec::new(),
                })),
            )]))),
            enabled: true,
        };
        let body = serde_json::from_value::<Map<String, Value>>(
            json!({"sessionId":"apply-controls","handoff":false}),
        )
        .unwrap();
        let answers = serde_json::from_value::<Map<String, Value>>(json!({
            "co1":"Sales, Marketing, Engineering",
            "co2":"Engineer"
        }))
        .unwrap();
        let profile = serde_yaml_ng::Value::Mapping(Default::default());
        let result = manager
            .fill(ApplyFillRequest {
                id: "apply-controls",
                body: &body,
                answers: &answers,
                edited: &[],
                profile: &profile,
                cv_attachment: None,
                request_handoff: false,
            })
            .await
            .unwrap();
        assert_eq!(result["steps"][0]["ok"], true);
        assert_eq!(result["steps"][1]["ok"], true);
        {
            let commands = state.commands.lock().unwrap();
            let checkbox = commands.iter().find(|command| {
                command["body"]["script"] == FILL_CONTROL_SCRIPT
                    && command["body"]["args"][0] == "co1"
            });
            assert!(checkbox.is_some_and(|command| {
                command["body"]["args"][1] == json!(["Sales, Marketing", "Engineering"])
                    && command["framePath"] == json!([0, 0])
            }));
            let scripts = commands
                .iter()
                .filter_map(|command| command["body"]["script"].as_str())
                .collect::<Vec<_>>();
            let open = scripts
                .iter()
                .position(|script| *script == COMBOBOX_OPEN_SCRIPT);
            let type_text = scripts
                .iter()
                .position(|script| *script == COMBOBOX_TYPE_SCRIPT);
            let options = scripts
                .iter()
                .position(|script| *script == COMBOBOX_OPTIONS_SCRIPT);
            let select = scripts
                .iter()
                .position(|script| *script == COMBOBOX_SELECT_SCRIPT);
            assert!(
                matches!((open, type_text, options, select), (Some(a), Some(b), Some(c), Some(d)) if a < b && b < c && c < d)
            );
            let select_call = commands
                .iter()
                .find(|command| command["body"]["script"] == COMBOBOX_SELECT_SCRIPT);
            assert!(select_call.is_some_and(|command| {
                command["body"]["args"][1] == 0
                    && command["body"]["args"][2] == "Software Engineer"
                    && command["framePath"] == json!([0, 0])
            }));
            assert!(scripts.iter().all(|script| {
                !script.contains("requestSubmit")
                    && !script.contains("form.submit")
                    && !script.contains("Enter")
            }));
        }
        manager.close("apply-controls").await;

        *state.combo_options.lock().unwrap() =
            vec!["London Office".to_owned(), "Office London".to_owned()];
        let ambiguous_manager = ApplySessionManager {
            sessions: Arc::new(Mutex::new(HashMap::from([(
                "apply-ambiguous".to_owned(),
                Arc::new(Mutex::new(LiveSession {
                    created_at: Instant::now(),
                    original_url: String::new(),
                    browser: Some(WebDriverSession {
                        client: reqwest::Client::builder().no_proxy().build().unwrap(),
                        base_url,
                        session_id: "mock".to_owned(),
                        driver: None,
                        egress: None,
                    }),
                    title: "Employer — Engineer".to_owned(),
                    fields: vec![json!({
                        "id":"co3","framePath":[0,0],"type":"text","label":"Office",
                        "combobox":true
                    })],
                    handoff_hosts: Vec::new(),
                    written: HashMap::new(),
                    uploads: Vec::new(),
                })),
            )]))),
            enabled: true,
        };
        let ambiguous_body = serde_json::from_value::<Map<String, Value>>(
            json!({"sessionId":"apply-ambiguous","handoff":false}),
        )
        .unwrap();
        let ambiguous_answers =
            serde_json::from_value::<Map<String, Value>>(json!({"co3":"London"})).unwrap();
        let ambiguous = ambiguous_manager
            .fill(ApplyFillRequest {
                id: "apply-ambiguous",
                body: &ambiguous_body,
                answers: &ambiguous_answers,
                edited: &[],
                profile: &profile,
                cv_attachment: None,
                request_handoff: false,
            })
            .await
            .unwrap();
        assert_eq!(ambiguous["steps"][0]["ok"], false);
        {
            let commands = state.commands.lock().unwrap();
            let escape = commands.iter().find(|command| {
                command["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("/element/combobox-co3/value"))
                    && command["method"] == "POST"
            });
            assert!(escape.is_some_and(|command| {
                command["body"]["text"] == "\u{e00c}"
                    && command["body"]["value"] == json!(["\u{e00c}"])
                    && command["framePath"] == json!([0, 0])
            }));
            assert!(!commands.iter().any(|command| {
                command["body"]["script"] == COMBOBOX_SELECT_SCRIPT
                    && command["body"]["args"][0] == "co3"
            }));
            assert!(!commands.iter().any(|command| {
                command["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("/element/combobox-co3/value"))
                    && command["body"]["text"] == "Enter"
            }));
        }
        ambiguous_manager.close("apply-ambiguous").await;
        server.abort();
    }

    #[test]
    fn chooses_a_temporary_directory_that_accepts_writes() {
        let directory = writable_temp_dir().unwrap();
        assert!(directory.is_dir());
    }

    #[test]
    fn application_form_filter_skips_password_search_and_sparse_optional_forms() {
        assert!(!looks_like_application_form(&[]));
        assert!(!looks_like_application_form(&[
            json!({"type":"password","label":"Account"})
        ]));
        assert!(!looks_like_application_form(&[
            json!({"type":"text","label":"Location","required":false}),
            json!({"type":"text","label":"Keyword","required":false}),
        ]));
        assert!(looks_like_application_form(&[
            json!({"type":"text","label":"Name","required":true}),
            json!({"type":"email","label":"Email","required":true}),
        ]));
    }

    #[test]
    fn classify_empty_matches_login_expiry_challenge_and_listing_boundaries() {
        let signal = |title: &str, body: &str, password: bool, challenge_dom: bool| PageSignal {
            title: title.to_owned(),
            body: body.to_owned(),
            password,
            challenge_dom,
            ..PageSignal::default()
        };
        assert_eq!(
            classify_empty(
                &signal("Login", "", true, false),
                "https://example.com/login"
            )
            .message,
            LOGIN_WALL_MESSAGE
        );
        assert!(
            classify_empty(
                &signal(
                    "Company",
                    "This job is no longer accepting applications",
                    false,
                    false
                ),
                "https://example.com/job"
            )
            .message
            .contains("closed or expired")
        );
        assert!(
            classify_empty(
                &signal("Just a moment", "Verify that you are human", false, true),
                "https://example.com/cdn-cgi/challenge"
            )
            .message
            .contains("verify you're human")
        );
        assert!(
            classify_empty(
                &signal("Careers", "", false, false),
                "https://example.com/careers"
            )
            .message
            .contains("careers listing")
        );
    }

    #[test]
    fn ac_359_empty_page_classification_matches_legacy_boundaries() {
        let closed_message =
            "This job posting is closed or expired — it's no longer accepting applications.";
        for body in [
            "This job has been filled",
            "This position has expired",
            "This posting has closed",
        ] {
            assert_eq!(
                classify_empty(
                    &PageSignal {
                        body: body.to_owned(),
                        ..PageSignal::default()
                    },
                    "https://example.com/job/123"
                )
                .message,
                closed_message,
                "the legacy closed-posting rule should match {body:?}"
            );
        }

        let listing_message = "This looks like the careers listing, not a single application — the posting may have moved or closed. Open the specific job and paste its “Apply” URL.";
        for url in [
            "https://example.com/jobs",
            "https://example.com/jobs/",
            "https://example.com/jobs?query=engineer",
            "https://example.com/careers/?team=engineering",
        ] {
            assert_eq!(
                classify_empty(&PageSignal::default(), url).message,
                listing_message,
                "legacy listing path should match {url:?}"
            );
        }
        for url in [
            "https://example.com/jobs/123",
            "https://example.com/careers/software-engineer",
            "https://example.com/positions/123",
        ] {
            assert_eq!(
                classify_empty(&PageSignal::default(), url).message,
                NO_FORM_MESSAGE,
                "a deeper posting path is not a listing route: {url:?}"
            );
        }
    }

    #[test]
    fn ac_360_warning_signals_match_legacy_dom_rules_and_issue_shapes() {
        for marker in [
            "offsetParent !== null",
            "rect.width > 40",
            "rect.height > 20",
            "const hasSubmit = buttons.some",
            "(stepText || hasNext) && !hasSubmit",
        ] {
            assert!(
                PAGE_SIGNAL_SCRIPT.contains(marker),
                "page signal script is missing the legacy DOM rule {marker:?}"
            );
        }

        let issues = apply_issues(
            &[],
            &PageSignal {
                captcha: true,
                multi_step: true,
                ..PageSignal::default()
            },
        );
        assert_eq!(
            Value::Array(issues),
            json!([
                {
                    "level":"warn",
                    "code":"captcha-present",
                    "message":"This form has a captcha you'll need to tick — do it yourself on the real form at the end."
                },
                {
                    "level":"info",
                    "code":"multi-step",
                    "message":"This form has more than one step — after this page, you'll continue on the real form."
                }
            ])
        );
        assert!(apply_issues(&[], &PageSignal::default()).is_empty());
    }
}
