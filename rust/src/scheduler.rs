use std::{
    env, fs,
    path::Path,
    process::Output,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    http::header::CACHE_CONTROL,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use tokio::{process::Command, time::timeout};

use crate::{AppState, followups_log::directory_lock_is_live, scheduled_jobs};

const CRON_MARKER: &str = "# career-ops recurring scan";
const EXTERNAL_TICK_FRESH_MS: i64 = 35 * 60 * 1_000;
const RUNNER_LOCK_STALE: Duration = Duration::from_secs(25 * 60 * 3 + 60);
#[cfg(not(windows))]
const LAUNCHD_LABEL: &str = "io.career-ops.scheduled-scan";

pub async fn get(State(state): State<AppState>) -> Response {
    let store_path = match scheduled_jobs::store_path(&state) {
        Ok(path) => path,
        Err(response) => return response,
    };
    let tick_path = append_suffix(&store_path, ".tick");
    let tick = fs::metadata(&tick_path)
        .and_then(|metadata| metadata.modified())
        .ok();
    let now = SystemTime::now();
    let platform = platform_label();
    let task = read_task_status(platform, tick, now).await;
    let runner_path = append_suffix(&store_path, ".runner");
    let runner_lock = append_suffix(&runner_path, ".lock");
    let running = directory_lock_is_live(&runner_lock, RUNNER_LOCK_STALE);
    // A native pass currently runs only a subset of the queue, so the status
    // stays unavailable until the worker can execute the full legacy queue.
    let available = false;
    let external = env::var("CAREER_OPS_SCHEDULER")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("external");

    let mut response = Json(json!({
        "platform": platform,
        "available": available,
        "running": running,
        "external": external,
        "task": task,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, "no-store".parse().expect("valid header"));
    response
}

pub async fn post(State(state): State<AppState>) -> Response {
    tokio::spawn(async move {
        scheduled_jobs::run_due_once(state).await;
    });
    (StatusCode::ACCEPTED, Json(json!({"accepted": true}))).into_response()
}

fn append_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    value.into()
}

fn platform_label() -> &'static str {
    match env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        value => value,
    }
}

async fn read_task_status(platform: &str, tick: Option<SystemTime>, now: SystemTime) -> Value {
    if scheduler_is_external() {
        return external_schedule_status(tick, now);
    }
    match platform {
        "linux" => {
            let crontab = run_output("crontab", &["-l"], Duration::from_secs(5))
                .await
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default();
            os_schedule_status(platform, &crontab, None, tick, now)
        }
        "darwin" => {
            #[cfg(unix)]
            {
                // SAFETY: getuid has no preconditions or side effects.
                let uid = unsafe { libc::getuid() };
                let label = format!("gui/{uid}/{LAUNCHD_LABEL}");
                let loaded = run_output("launchctl", &["print", &label], Duration::from_secs(5))
                    .await
                    .is_some_and(|output| output.status.success());
                os_schedule_status(platform, "", Some(loaded), tick, now)
            }
            #[cfg(not(unix))]
            {
                empty_task()
            }
        }
        "win32" => read_windows_task().await,
        _ => empty_task(),
    }
}

async fn run_output(program: &str, args: &[&str], limit: Duration) -> Option<Output> {
    let mut command = Command::new(program);
    command.args(args).kill_on_drop(true);
    #[cfg(windows)]
    {
        command.creation_flags(0x0800_0000);
    }
    match timeout(limit, command.output()).await {
        Ok(Ok(output)) => Some(output),
        Ok(Err(_)) | Err(_) => None,
    }
}

fn scheduler_is_external() -> bool {
    env::var("CAREER_OPS_SCHEDULER")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("external")
}

fn empty_task() -> Value {
    json!({
        "exists": false,
        "enabled": false,
        "status": null,
        "nextRun": null,
        "lastRun": null,
    })
}

fn parse_crontab(text: &str) -> Option<bool> {
    text.lines()
        .map(str::trim_end)
        .find(|line| line.ends_with(CRON_MARKER))
        .map(|line| !line.trim_start().starts_with('#'))
}

fn parse_launchctl_print(exit_success: Option<bool>) -> Option<bool> {
    exit_success.filter(|success| *success)
}

fn os_schedule_status(
    platform: &str,
    crontab_text: &str,
    launchctl_loaded: Option<bool>,
    tick: Option<SystemTime>,
    now: SystemTime,
) -> Value {
    let enabled = match platform {
        "linux" => parse_crontab(crontab_text),
        "darwin" => parse_launchctl_print(launchctl_loaded),
        _ => None,
    };
    let Some(enabled) = enabled else {
        return empty_task();
    };
    let last_run = tick.and_then(format_system_time);
    if !enabled {
        return json!({
            "exists": true,
            "enabled": false,
            "status": "Disabled",
            "nextRun": null,
            "lastRun": last_run,
        });
    }
    json!({
        "exists": true,
        "enabled": true,
        "status": "Ready",
        "nextRun": next_quarter_hour(now).and_then(format_system_time),
        "lastRun": last_run,
    })
}

fn external_schedule_status(tick: Option<SystemTime>, now: SystemTime) -> Value {
    let last_run = tick.and_then(format_system_time);
    let fresh = tick.is_some_and(|tick| {
        unix_millis(now).saturating_sub(unix_millis(tick)) <= EXTERNAL_TICK_FRESH_MS
    });
    if !fresh {
        return json!({
            "exists": true,
            "enabled": false,
            "status": "No recent check",
            "nextRun": null,
            "lastRun": last_run,
        });
    }
    json!({
        "exists": true,
        "enabled": true,
        "status": "Ready",
        "nextRun": null,
        "lastRun": last_run,
    })
}

fn next_quarter_hour(now: SystemTime) -> Option<SystemTime> {
    let now_ms = unix_millis(now);
    let quarter_ms = 15 * 60 * 1_000;
    let next_ms = (now_ms.div_euclid(quarter_ms) + 1).checked_mul(quarter_ms)?;
    system_time_from_millis(next_ms)
}

fn format_system_time(time: SystemTime) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(unix_millis(time))
        .map(|date| date.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn unix_millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
        Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

fn system_time_from_millis(millis: i64) -> Option<SystemTime> {
    if millis >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_millis(millis as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_millis(millis.unsigned_abs()))
    }
}

#[cfg(windows)]
async fn read_windows_task() -> Value {
    const SCRIPT: &str = r#"
$task = Get-ScheduledTask -TaskName 'career-ops recurring scan' -ErrorAction SilentlyContinue
if (-not $task) { Write-Output '{"exists":false}'; exit 0 }
$info = Get-ScheduledTaskInfo -TaskName 'career-ops recurring scan'
$result = [PSCustomObject]@{
  exists = $true
  enabled = ($task.State -ne 'Disabled')
  status = [string]$task.State
  nextRun = if ($info.NextRunTime -gt [DateTime]::MinValue) { $info.NextRunTime.ToString('o') } else { $null }
  lastRun = if ($info.LastRunTime -gt [DateTime]::MinValue) { $info.LastRunTime.ToString('o') } else { $null }
}
$result | ConvertTo-Json -Compress
"#;
    let Some(output) = run_output(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", SCRIPT],
        Duration::from_secs(15),
    )
    .await
    else {
        return unknown_windows_task();
    };
    if !output.status.success() {
        return unknown_windows_task();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_windows_task_status(stdout.trim()).unwrap_or_else(unknown_windows_task)
}

#[cfg(any(windows, test))]
fn parse_windows_task_status(stdout: &str) -> Option<Value> {
    let value = serde_json::from_str::<Value>(stdout).ok()?;
    Some(json!({
        "exists": value.get("exists").and_then(Value::as_bool),
        "enabled": value.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "status": value.get("status").and_then(Value::as_str),
        "nextRun": value.get("nextRun").and_then(Value::as_str),
        "lastRun": value.get("lastRun").and_then(Value::as_str),
    }))
}

#[cfg(not(windows))]
async fn read_windows_task() -> Value {
    empty_task()
}

#[cfg(windows)]
fn unknown_windows_task() -> Value {
    json!({
        "exists": null,
        "enabled": false,
        "status": null,
        "nextRun": null,
        "lastRun": null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_290_preserves_cron_and_external_status_rules() {
        let at = |value: &str| {
            let millis = DateTime::parse_from_rfc3339(value)
                .unwrap()
                .timestamp_millis();
            system_time_from_millis(millis).unwrap()
        };
        let now = at("2027-01-03T02:07:00Z");
        let tick = Some(at("2027-01-03T01:00:00Z"));
        let marker =
            "*/15 * * * * cd '/r' && touch 'data/x.tick' && run # career-ops recurring scan";
        let enabled = os_schedule_status("linux", marker, None, tick, now);
        assert_eq!(enabled["exists"], true);
        assert_eq!(enabled["enabled"], true);
        assert_eq!(enabled["status"], "Ready");
        assert_eq!(enabled["nextRun"], "2027-01-03T02:15:00.000Z");
        assert_eq!(enabled["lastRun"], "2027-01-03T01:00:00.000Z");

        let disabled = os_schedule_status("linux", &format!("#{marker}"), None, tick, now);
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["status"], "Disabled");
        assert_eq!(disabled["nextRun"], Value::Null);
        assert_eq!(disabled["lastRun"], enabled["lastRun"]);
        assert_eq!(parse_crontab("0 8 * * * echo hi"), None);
        assert_eq!(parse_launchctl_print(Some(true)), Some(true));
        assert_eq!(parse_launchctl_print(Some(false)), None);

        let fresh_tick = Some(now - Duration::from_secs(5 * 60));
        let fresh = external_schedule_status(fresh_tick, now);
        assert_eq!(fresh["status"], "Ready");
        assert_eq!(fresh["nextRun"], Value::Null);
        let stale_tick = Some(now - Duration::from_millis(EXTERNAL_TICK_FRESH_MS as u64 + 1));
        let stale = external_schedule_status(stale_tick, now);
        assert_eq!(stale["enabled"], false);
        assert_eq!(stale["status"], "No recent check");
        assert_eq!(
            external_schedule_status(None, now)["status"],
            "No recent check"
        );
    }

    #[test]
    fn ac_290_normalizes_windows_task_status_output() {
        let output = parse_windows_task_status(
            r#"{"exists":true,"enabled":false,"status":"Disabled","nextRun":null,"lastRun":"2026-12-11T08:30:00.0000000+07:00"}"#,
        )
        .unwrap();
        assert_eq!(
            output,
            json!({
                "exists": true,
                "enabled": false,
                "status": "Disabled",
                "nextRun": null,
                "lastRun": "2026-12-11T08:30:00.0000000+07:00",
            })
        );
        assert_eq!(
            parse_windows_task_status(r#"{"exists":false}"#).unwrap(),
            json!({
                "exists": false,
                "enabled": false,
                "status": null,
                "nextRun": null,
                "lastRun": null,
            })
        );
        assert!(parse_windows_task_status("PowerShell failed").is_none());
    }
}
