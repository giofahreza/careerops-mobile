use std::collections::HashSet;

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;
use url::Url;

#[derive(Clone, Debug, Default)]
pub struct AccessPolicy {
    allowed_hosts: HashSet<String>,
    allowed_origins: HashSet<String>,
}

impl AccessPolicy {
    pub fn new(allowed_hosts: HashSet<String>, allowed_origins: HashSet<String>) -> Self {
        Self {
            allowed_hosts,
            allowed_origins,
        }
    }

    pub fn allows_non_loopback_hosts(&self) -> bool {
        self.allowed_hosts
            .iter()
            .any(|host| !is_loopback_host(host))
    }
}

#[derive(Clone, Debug)]
pub struct RequestPolicy {
    access: AccessPolicy,
    data_root_refusal: Option<String>,
}

impl RequestPolicy {
    pub fn new(access: AccessPolicy, data_root_refusal: Option<String>) -> Self {
        Self {
            access,
            data_root_refusal,
        }
    }
}

pub async fn enforce(
    State(policy): State<RequestPolicy>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if let Err(reason) = check_request(request.headers(), request.uri(), &policy.access) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": reason }))).into_response();
    }
    let path = request.uri().path();
    if (path == "/api" || path.starts_with("/api/"))
        && path != "/api/doctor"
        && let Some(message) = &policy.data_root_refusal
    {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response();
    }
    next.run(request).await
}

fn check_request(headers: &HeaderMap, uri: &Uri, policy: &AccessPolicy) -> Result<(), String> {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .or_else(|| uri.authority().map(|authority| authority.as_str()));
    let normalized_host = normalize_host(host.unwrap_or_default());
    if normalized_host.is_empty() {
        return Err("missing Host header".into());
    }
    if !is_loopback_host(&normalized_host) && !policy.allowed_hosts.contains(&normalized_host) {
        return Err(
            "this host is not allowed; the dashboard serves loopback only unless CAREER_OPS_WEB_ALLOWED_HOSTS opts it in"
                .into(),
        );
    }

    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if let Some(origin) = origin.filter(|value| *value != "null")
        && policy.allowed_origins.contains(&normalize_origin(origin))
    {
        return Ok(());
    }

    let fetch_site = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty());
    if let Some(fetch_site) = fetch_site {
        return match fetch_site {
            "same-origin" | "none" => Ok(()),
            _ => Err(format!(
                "cross-origin request refused (Sec-Fetch-Site: {fetch_site})"
            )),
        };
    }

    let Some(origin) = origin else {
        return Ok(());
    };
    let origin_host = match Url::parse(origin) {
        Ok(url) => host_with_port(&url),
        Err(_) => return Err("invalid Origin header".into()),
    };
    let raw_host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if origin_host != raw_host {
        return Err("cross-origin request refused (Origin does not match Host)".into());
    }
    Ok(())
}

pub fn normalize_host(host: &str) -> String {
    let host = host.trim().to_lowercase();
    if let Some(bracketed) = host.strip_prefix('[') {
        return match bracketed.find(']') {
            Some(end) => bracketed[..end].to_owned(),
            None => bracketed.to_owned(),
        };
    }
    let Some(colon) = host.find(':') else {
        return host;
    };
    if host[colon + 1..].contains(':') {
        host
    } else {
        host[..colon].to_owned()
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    let host = normalize_host(host);
    if host == "localhost" || host == "::1" {
        return true;
    }
    let Some(rest) = host.strip_prefix("127.") else {
        return false;
    };
    let octets: Vec<&str> = rest.split('.').collect();
    octets.len() == 3
        && octets.iter().all(|part| {
            !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit())
        })
}

pub fn parse_allowed_origins(value: Option<&str>) -> HashSet<String> {
    value
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(normalize_origin)
        .filter(|origin| !origin.is_empty())
        .collect()
}

fn normalize_origin(origin: &str) -> String {
    let plain = origin.trim().trim_end_matches('/').to_lowercase();
    if plain.is_empty() {
        return plain;
    }
    match Url::parse(&plain) {
        Ok(url) => match url.host_str() {
            Some(host) => {
                let host = if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.to_owned()
                };
                let port = url
                    .port()
                    .map(|port| format!(":{port}"))
                    .unwrap_or_default();
                format!("{}://{host}{port}", url.scheme())
            }
            None => plain,
        },
        Err(_) => plain,
    }
}

fn host_with_port(url: &Url) -> String {
    let host = match url.host_str() {
        Some(host) if host.contains(':') => format!("[{host}]"),
        Some(host) => host.to_lowercase(),
        None => return String::new(),
    };
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    format!("{host}{port}")
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use axum::http::{HeaderMap, HeaderValue, Uri, header};

    use super::{
        AccessPolicy, check_request, is_loopback_host, normalize_host, normalize_origin,
        parse_allowed_origins,
    };

    #[test]
    fn host_normalization_drops_ports_and_unwraps_ipv6() {
        assert_eq!(normalize_host(" EXAMPLE.COM:3000 "), "example.com");
        assert_eq!(normalize_host("[2001:db8::1]:3000"), "2001:db8::1");
        assert_eq!(normalize_host("2001:db8::1"), "2001:db8::1");
        assert!(is_loopback_host("127.30.5.1:3000"));
        assert!(is_loopback_host("127.999.999.999"));
        assert!(!is_loopback_host("127.1000.0.1"));
        assert!(!is_loopback_host("127.30.5.1.example"));
    }

    #[test]
    fn origin_allowlist_normalizes_default_ports_and_extension_origins() {
        let origins = parse_allowed_origins(Some(
            "http://localhost:80/ chrome-extension://ABC123/ https://example.com:444/path",
        ));
        assert!(origins.contains("http://localhost"));
        assert!(origins.contains("chrome-extension://abc123"));
        assert!(origins.contains("https://example.com:444"));
    }

    #[test]
    fn allowed_origins_are_stored_separately_from_allowed_hosts() {
        let policy = AccessPolicy::new(
            HashSet::from(["nas.local".to_owned()]),
            parse_allowed_origins(Some("chrome-extension://abc123")),
        );
        assert!(policy.allowed_hosts.contains("nas.local"));
        assert!(policy.allowed_origins.contains("chrome-extension://abc123"));
    }

    fn decide(
        host: Option<&str>,
        origin: Option<&str>,
        fetch_site: Option<&str>,
        allowed_hosts: Option<&str>,
        allowed_origins: Option<&str>,
    ) -> Result<(), String> {
        let mut headers = HeaderMap::new();
        if let Some(host) = host {
            headers.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        }
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        }
        if let Some(fetch_site) = fetch_site {
            headers.insert("sec-fetch-site", HeaderValue::from_str(fetch_site).unwrap());
        }
        let policy = AccessPolicy::new(
            allowed_hosts
                .unwrap_or_default()
                .split(|c: char| c.is_whitespace() || c == ',')
                .map(normalize_host)
                .filter(|host| !host.is_empty())
                .collect(),
            parse_allowed_origins(allowed_origins),
        );
        check_request(&headers, &Uri::from_static("/api/test"), &policy)
    }

    #[test]
    fn fetch_metadata_allows_same_origin_and_direct_navigation() {
        assert!(
            decide(
                Some("localhost:3000"),
                Some("http://localhost:3000"),
                Some("same-origin"),
                None,
                None
            )
            .is_ok()
        );
        assert!(decide(Some("localhost:3000"), None, Some("none"), None, None).is_ok());
    }

    #[test]
    fn non_browser_requests_without_origin_are_allowed_on_loopback() {
        assert!(decide(Some("127.0.0.1:3000"), None, None, None, None).is_ok());
    }

    #[test]
    fn fetch_metadata_blocks_cross_site_and_same_site_requests() {
        assert!(
            decide(
                Some("localhost:3000"),
                Some("https://evil.example.com"),
                Some("cross-site"),
                None,
                None
            )
            .is_err()
        );
        assert!(
            decide(
                Some("localhost:3000"),
                Some("http://other.localhost:3000"),
                Some("same-site"),
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn origin_fallback_requires_the_same_host_and_rejects_opaque_origins() {
        assert!(
            decide(
                Some("localhost:3000"),
                Some("https://evil.example.com"),
                None,
                None,
                None
            )
            .is_err()
        );
        assert!(
            decide(
                Some("localhost:3000"),
                Some("http://localhost:3000"),
                None,
                None,
                None
            )
            .is_ok()
        );
        assert!(decide(Some("localhost:3000"), Some("null"), None, None, None).is_err());
    }

    #[test]
    fn host_filter_runs_before_origin_policy() {
        assert!(
            decide(
                Some("192.168.1.50:3000"),
                Some("http://192.168.1.50:3000"),
                Some("same-origin"),
                None,
                None
            )
            .is_err()
        );
        assert!(
            decide(
                Some("192.168.1.50:3000"),
                Some("http://192.168.1.50:3000"),
                Some("same-origin"),
                Some("192.168.1.50"),
                None
            )
            .is_ok()
        );
        assert!(decide(None, None, Some("same-origin"), None, None).is_err());
        assert!(
            decide(
                Some("192.168.1.50:3000"),
                Some("https://evil.example.com"),
                Some("cross-site"),
                Some("192.168.1.50"),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn origin_allowlist_normalizes_defaults_and_only_overrides_the_origin_layer() {
        assert_eq!(
            normalize_origin("Chrome-Extension://ABCDEF/"),
            "chrome-extension://abcdef"
        );
        assert_eq!(normalize_origin("http://localhost:80"), "http://localhost");
        assert_eq!(
            normalize_origin("https://dash.example:443"),
            "https://dash.example"
        );
        assert_eq!(
            normalize_origin("http://localhost:3000"),
            "http://localhost:3000"
        );
        assert_eq!(normalize_origin("not an origin"), "not an origin");
        assert!(
            decide(
                Some("localhost:3000"),
                Some("http://dash.example"),
                Some("cross-site"),
                None,
                Some("http://dash.example:80")
            )
            .is_ok()
        );
        assert!(
            decide(
                Some("localhost:3000"),
                Some("chrome-extension://abcdef"),
                Some("cross-site"),
                None,
                Some("chrome-extension://abcdef")
            )
            .is_ok()
        );
        assert!(
            decide(
                Some("localhost:3000"),
                Some("https://evil.example.com"),
                Some("cross-site"),
                None,
                Some("chrome-extension://abcdef")
            )
            .is_err()
        );
        assert!(
            decide(
                Some("localhost:3000"),
                Some("null"),
                Some("cross-site"),
                None,
                Some("null, chrome-extension://abcdef")
            )
            .is_err()
        );
        assert!(
            decide(
                Some("192.168.1.50:3000"),
                Some("chrome-extension://abcdef"),
                Some("cross-site"),
                None,
                Some("chrome-extension://abcdef")
            )
            .is_err()
        );
    }
}
