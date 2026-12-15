use std::{
    fs,
    net::{IpAddr, SocketAddr},
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use url::Url;

use crate::{AppState, profile};

const URL_REQUIRED: &str = "A valid application URL (https://…) is required";
const URL_BLOCKED: &str = "This application URL is not allowed";

pub async fn close(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false }))).into_response(),
    };
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&bytes) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false }))).into_response();
    };
    if let Some(id) = body.get("sessionId").and_then(Value::as_str)
        && !id.is_empty()
    {
        state.apply_sessions.close(id).await;
    }
    Json(json!({ "ok": true })).into_response()
}

pub async fn session(State(state): State<AppState>, request: Request<Body>) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::BAD_REQUEST, "bad json"),
    };
    let body = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(body)) => body,
        _ => return error(StatusCode::BAD_REQUEST, "bad json"),
    };

    let raw_url = match body.get("url") {
        None | Some(Value::Null) => "",
        Some(Value::String(value)) => value.as_str(),
        Some(_) => return error(StatusCode::BAD_REQUEST, URL_REQUIRED),
    };
    let raw_url = raw_url.trim();
    if !(raw_url
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || raw_url
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://")))
    {
        return error(StatusCode::BAD_REQUEST, URL_REQUIRED);
    }
    let Some(url) = parse_allowed_url(raw_url) else {
        return error(StatusCode::BAD_REQUEST, URL_BLOCKED);
    };

    let handoff_hosts = match read_handoff_hosts(&state) {
        Ok(hosts) => hosts,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    };
    if let Some((vendor, label)) = unsupported_ats(&url) {
        return unsupported_response(&url, &body, vendor, label, None);
    }
    if let Some(host) = matching_handoff_host(&url, &handoff_hosts) {
        return unsupported_response(&url, &body, "handoff", &host, Some(&host));
    }

    if !resolved_url_is_safe(&url).await {
        return error(StatusCode::BAD_REQUEST, URL_BLOCKED);
    }

    match state
        .apply_sessions
        .open(raw_url, &body, &handoff_hosts)
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err((status, message)) => error(status, &message),
    }
}

pub(crate) fn parse_allowed_url(raw_url: &str) -> Option<Url> {
    let url = Url::parse(raw_url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = normalized_host(url.host_str()?);
    if private_use_name(&host)
        || host
            .parse::<IpAddr>()
            .is_ok_and(crate::portals_verify::is_blocked_ip)
    {
        return None;
    }
    Some(url)
}

fn normalized_host(host: &str) -> String {
    host.trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn private_use_name(host: &str) -> bool {
    host == "localhost"
        || host == "localhost.localdomain"
        || [".localhost", ".local", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

fn unsupported_ats(url: &Url) -> Option<(&'static str, &'static str)> {
    let host = normalized_host(url.host_str()?);
    if host_is(&host, "myworkdayjobs.com") || host_is(&host, "myworkdaysite.com") {
        Some(("workday", "Workday"))
    } else if host_is(&host, "icims.com") {
        Some(("icims", "iCIMS"))
    } else if host_is(&host, "ultipro.com") || host_is(&host, "ultipro.ca") {
        Some(("ultipro", "UKG"))
    } else {
        None
    }
}

fn host_is(host: &str, suffix: &str) -> bool {
    host == suffix || host.ends_with(&format!(".{suffix}"))
}

fn matching_handoff_host(url: &Url, hosts: &[String]) -> Option<String> {
    let host = normalized_host(url.host_str()?);
    hosts
        .iter()
        .find(|listed| host == **listed || host.ends_with(&format!(".{listed}")))
        .cloned()
}

fn read_handoff_hosts(state: &AppState) -> Result<Vec<String>, String> {
    let Some(data_root) = state.data_root.as_deref() else {
        return Ok(Vec::new());
    };
    let file = profile::profile_path(data_root, state.profile_override.as_deref());
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", file.display())),
    };
    let text = String::from_utf8_lossy(&bytes);
    if !has_yaml_content(&text) {
        return Ok(Vec::new());
    }
    let document = serde_yaml_ng::from_str::<YamlValue>(&text)
        .map_err(|error| format!("{}: {error}", file.display()))?;
    let Some(root) = document.as_mapping() else {
        return Ok(Vec::new());
    };
    let Some(apply) = root
        .get(YamlValue::String("apply".to_owned()))
        .and_then(YamlValue::as_mapping)
    else {
        return Ok(Vec::new());
    };
    let Some(entries) = apply
        .get(YamlValue::String("handoff_hosts".to_owned()))
        .and_then(YamlValue::as_sequence)
    else {
        return Ok(Vec::new());
    };

    Ok(entries
        .iter()
        .take(200)
        .filter_map(YamlValue::as_str)
        .filter_map(normalize_handoff_host)
        .collect())
}

fn has_yaml_content(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with('#')
    })
}

fn normalize_handoff_host(entry: &str) -> Option<String> {
    let mut host = entry.trim().to_ascii_lowercase();
    if let Some((scheme, rest)) = host.split_once("://")
        && !scheme.is_empty()
        && scheme.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        host = rest.to_owned();
    }
    if let Some((before_path, _)) = host.split_once('/') {
        host = before_path.to_owned();
    }
    host = host.trim_matches('.').to_owned();
    (host.contains('.')
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-')))
    .then_some(host)
}

async fn resolved_url_is_safe(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if let Ok(address) = host.parse::<IpAddr>() {
        return !crate::portals_verify::is_blocked_ip(address);
    }
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    let addresses = match tokio::net::lookup_host((host, port)).await {
        Ok(addresses) => addresses.collect::<Vec<SocketAddr>>(),
        Err(_) => return true,
    };
    resolved_addresses_are_safe(addresses.iter().map(SocketAddr::ip))
}

fn resolved_addresses_are_safe(addresses: impl IntoIterator<Item = IpAddr>) -> bool {
    addresses
        .into_iter()
        .all(|address| !crate::portals_verify::is_blocked_ip(address))
}

fn unsupported_response(
    url: &Url,
    body: &serde_json::Map<String, Value>,
    vendor: &str,
    label: &str,
    handoff_label: Option<&str>,
) -> Response {
    Json(unsupported_value(
        url,
        body,
        vendor,
        label,
        handoff_label,
        false,
    ))
    .into_response()
}

fn unsupported_value(
    url: &Url,
    body: &serde_json::Map<String, Value>,
    vendor: &str,
    label: &str,
    handoff_label: Option<&str>,
    opened: bool,
) -> Value {
    let message = if let Some(host) = handoff_label {
        if opened {
            format!(
                "This posting is on {host}, which you listed in apply.handoff_hosts (config/profile.yml) as a site you sign in to yourself. Career-ops does not drive it in the app. The window was closed."
            )
        } else {
            format!(
                "This posting is on {host}, which you listed in apply.handoff_hosts (config/profile.yml) as a site you sign in to yourself. Career-ops does not drive it in the app, so no browser was opened."
            )
        }
    } else if opened {
        format!(
            "This posting is on {label}. Career-ops cannot fill Workday, iCIMS, or UKG forms in the app. The window was closed."
        )
    } else {
        format!(
            "This posting is on {label}. Career-ops cannot fill Workday, iCIMS, or UKG forms in the app, so no browser was opened."
        )
    };
    let mut result = json!({
        "unsupported": true,
        "vendor": vendor,
        "label": label,
        "postingUrl": url.as_str(),
        "message": message,
    });
    if let Some(number) = body.get("n").and_then(javascript_number_string)
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
    {
        result["checklistHref"] = Value::String(format!("/pipeline/{number}/apply"));
    }
    result
}

pub(crate) fn unsupported_session_value(
    url: &Url,
    body: &serde_json::Map<String, Value>,
    handoff_hosts: &[String],
    opened: bool,
) -> Option<Value> {
    if let Some((vendor, label)) = unsupported_ats(url) {
        return Some(unsupported_value(url, body, vendor, label, None, opened));
    }
    let host = matching_handoff_host(url, handoff_hosts)?;
    Some(unsupported_value(
        url,
        body,
        "handoff",
        &host,
        Some(&host),
        opened,
    ))
}

fn javascript_number_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.trim().to_owned()),
        Value::Number(number) => {
            let numeric = number.as_f64()?;
            if numeric.is_finite() && numeric.fract() == 0.0 && numeric.abs() < 1e21 {
                Some(format!("{numeric:.0}"))
            } else {
                Some(number.to_string())
            }
        }
        _ => None,
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn ac_339_every_dns_answer_must_be_public() {
        let public = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let ula = IpAddr::V6("fd00::1".parse::<Ipv6Addr>().unwrap());
        assert!(resolved_addresses_are_safe([public]));
        assert!(!resolved_addresses_are_safe([public, loopback]));
        assert!(!resolved_addresses_are_safe([ula]));
    }

    #[test]
    fn ac_339_static_guard_normalizes_hosts_and_translated_ipv6() {
        for value in [
            "http://localhost./",
            "http://private.local/",
            "http://[::ffff:7f00:1]/",
            "http://[64:ff9b::a9fe:a9fe]/",
            "http://[2002:7f00:1::]/",
        ] {
            assert!(parse_allowed_url(value).is_none(), "{value}");
        }
        assert!(parse_allowed_url("https://boards.greenhouse.io/acme/jobs/1").is_some());
    }
}
