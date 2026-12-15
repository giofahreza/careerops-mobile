use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::body::Body;
use base64::Engine;
use http_body_util::BodyExt;
use hyper::{
    Request, Response, StatusCode, body::Incoming, server::conn::http1, service::service_fn,
    upgrade,
};
use hyper_util::rt::TokioIo;
use reqwest::{Client, Proxy};
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::{Mutex, watch},
    task::JoinHandle,
    time::timeout,
};
use tokio_rustls::TlsConnector;
use url::Url;

const DNS_CACHE_TTL: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_HEADER_LIMIT: usize = 16 * 1024;

type BoxedStream = Box<dyn ProxyStream + Send + Unpin>;

trait ProxyStream: AsyncRead + AsyncWrite {}

impl<T> ProxyStream for T where T: AsyncRead + AsyncWrite {}

struct ProxyState {
    dns_cache: Mutex<HashMap<String, (Instant, Vec<IpAddr>)>>,
    env: HashMap<String, String>,
    refused_private_destination: Arc<AtomicBool>,
}

pub struct BrowserEgressProxy {
    address: SocketAddr,
    refused_private_destination: Arc<AtomicBool>,
    shutdown: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl BrowserEgressProxy {
    pub async fn start() -> std::io::Result<Self> {
        let env = std::env::vars().collect::<HashMap<_, _>>();
        Self::start_with_env(env).await
    }

    async fn start_with_env(env: HashMap<String, String>) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let refused_private_destination = Arc::new(AtomicBool::new(false));
        let state = Arc::new(ProxyState {
            dns_cache: Mutex::new(HashMap::new()),
            env,
            refused_private_destination: Arc::clone(&refused_private_destination),
        });
        let (shutdown, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(serve(listener, state, shutdown_rx));
        Ok(Self {
            address,
            refused_private_destination,
            shutdown,
            task: Some(task),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn refused_private_destination(&self) -> bool {
        self.refused_private_destination.load(Ordering::Relaxed)
    }

    pub async fn close(mut self) {
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for BrowserEgressProxy {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn serve(listener: TcpListener, state: Arc<ProxyState>, mut shutdown: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let state = Arc::clone(&state);
                let connection_shutdown = shutdown.clone();
                let service_shutdown = connection_shutdown.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        handle_request(request, Arc::clone(&state), service_shutdown.clone())
                    });
                    let connection = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades();
                    let mut shutdown_wait = connection_shutdown.clone();
                    tokio::select! {
                        _ = shutdown_wait.changed() => {},
                        _ = connection => {},
                    }
                });
            }
        }
    }
}

async fn handle_request(
    mut request: Request<Incoming>,
    state: Arc<ProxyState>,
    shutdown: watch::Receiver<bool>,
) -> Result<Response<Body>, std::convert::Infallible> {
    if request.method() == hyper::Method::CONNECT {
        return Ok(handle_connect(&mut request, state, shutdown).await);
    }
    Ok(handle_http(request, state).await)
}

async fn handle_connect(
    request: &mut Request<Incoming>,
    state: Arc<ProxyState>,
    shutdown: watch::Receiver<bool>,
) -> Response<Body> {
    let Some(authority) = request.uri().authority() else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let host = normalize_host(authority.host());
    let Some(port) = authority.port_u16() else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let upstream = match select_upstream(&state.env, "https", &host, port) {
        Ok(upstream) => upstream,
        Err(_) => return empty_response(StatusCode::BAD_GATEWAY),
    };
    let addresses = match vetted_addresses(&state, &host, port, upstream.is_some()).await {
        Ok(addresses) => addresses,
        Err(_) => return empty_response(StatusCode::FORBIDDEN),
    };
    let (mut remote, pending) = match open_tunnel(&host, port, &addresses, upstream.as_ref()).await
    {
        Ok(remote) => remote,
        Err(_) => return empty_response(StatusCode::BAD_GATEWAY),
    };
    let on_upgrade = upgrade::on(request);
    tokio::spawn(async move {
        let mut shutdown = shutdown;
        let upgraded = tokio::select! {
            _ = shutdown.changed() => return,
            result = on_upgrade => result,
        };
        let Ok(upgraded) = upgraded else { return };
        let mut client = TokioIo::new(upgraded);
        if !pending.is_empty() && client.write_all(&pending).await.is_err() {
            return;
        }
        tokio::select! {
            _ = shutdown.changed() => {},
            _ = copy_bidirectional(&mut client, &mut remote) => {},
        }
    });
    empty_response(StatusCode::OK)
}

async fn handle_http(request: Request<Incoming>, state: Arc<ProxyState>) -> Response<Body> {
    let raw_url = request.uri().to_string();
    let url = match Url::parse(&raw_url) {
        Ok(url) => url,
        Err(_) => {
            let Some(host) = request
                .headers()
                .get(hyper::header::HOST)
                .and_then(|v| v.to_str().ok())
            else {
                return empty_response(StatusCode::BAD_REQUEST);
            };
            match Url::parse(&format!("http://{host}{raw_url}")) {
                Ok(url) => url,
                Err(_) => return empty_response(StatusCode::BAD_REQUEST),
            }
        }
    };
    if url.scheme() != "http" {
        return empty_response(StatusCode::BAD_REQUEST);
    }
    let Some(raw_host) = url.host_str() else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let host = normalize_host(raw_host);
    let port = url.port_or_known_default().unwrap_or(80);
    let upstream = match select_upstream(&state.env, "http", &host, port) {
        Ok(upstream) => upstream,
        Err(_) => return empty_response(StatusCode::BAD_GATEWAY),
    };
    let addresses = match vetted_addresses(&state, &host, port, upstream.is_some()).await {
        Ok(addresses) => addresses,
        Err(_) => return empty_response(StatusCode::FORBIDDEN),
    };

    let mut builder = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT);
    if let Some(upstream) = upstream.as_ref() {
        let proxy_url = upstream.url.as_str();
        let proxy = match Proxy::http(proxy_url) {
            Ok(proxy) => proxy,
            Err(_) => return empty_response(StatusCode::BAD_GATEWAY),
        };
        let proxy = proxy_credentials(proxy, upstream);
        builder = builder.proxy(proxy);
    } else if let Ok(ip) = host.parse::<IpAddr>() {
        if crate::portals_verify::is_blocked_ip(ip) {
            return empty_response(StatusCode::FORBIDDEN);
        }
    } else {
        let socket_addresses = addresses
            .iter()
            .copied()
            .map(|ip| SocketAddr::new(ip, port))
            .collect::<Vec<_>>();
        builder = builder.resolve_to_addrs(&host, &socket_addresses);
    }
    let client = match builder.build() {
        Ok(client) => client,
        Err(_) => return empty_response(StatusCode::BAD_GATEWAY),
    };

    let (parts, body) = request.into_parts();
    let headers = end_to_end_headers(parts.headers);
    let method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(method) => method,
        Err(_) => return empty_response(StatusCode::BAD_REQUEST),
    };
    let stream = body.into_data_stream();
    let response = client
        .request(method, url.as_str())
        .headers(headers)
        .body(reqwest::Body::wrap_stream(stream))
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(_) => return empty_response(StatusCode::BAD_GATEWAY),
    };
    let (status, headers) = (
        response.status(),
        end_to_end_headers(response.headers().clone()),
    );
    let mut output = Response::new(Body::from_stream(response.bytes_stream()));
    *output.status_mut() = status;
    *output.headers_mut() = headers;
    output
}

fn empty_response(status: StatusCode) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::empty())
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn end_to_end_headers(headers: hyper::HeaderMap) -> hyper::HeaderMap {
    let mut hop_by_hop = [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authorization",
        "proxy-authenticate",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ]
    .into_iter()
    .map(hyper::header::HeaderName::from_static)
    .collect::<std::collections::HashSet<_>>();
    for value in headers.get_all(hyper::header::CONNECTION) {
        let Ok(value) = value.to_str() else { continue };
        for token in value
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            if let Ok(name) = hyper::header::HeaderName::from_bytes(token.as_bytes()) {
                hop_by_hop.insert(name);
            }
        }
    }
    let mut output = hyper::HeaderMap::new();
    for (name, value) in headers {
        if let Some(name) = name
            && !hop_by_hop.contains(&name)
        {
            output.append(name, value);
        }
    }
    output
}

async fn vetted_addresses(
    state: &ProxyState,
    host: &str,
    port: u16,
    allow_unresolved: bool,
) -> Result<Vec<IpAddr>, String> {
    let host = normalize_host(host);
    if host.is_empty() {
        return Err("no host".to_owned());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if crate::portals_verify::is_blocked_ip(ip) {
            state
                .refused_private_destination
                .store(true, Ordering::Relaxed);
            return Err("private address".to_owned());
        }
        return Ok(vec![ip]);
    }
    if is_private_use_name(&host) {
        state
            .refused_private_destination
            .store(true, Ordering::Relaxed);
        return Err("private-use host".to_owned());
    }
    let now = Instant::now();
    let cached = state
        .dns_cache
        .lock()
        .await
        .get(&host)
        .filter(|(until, _)| now < *until)
        .map(|(_, addresses)| addresses.clone());
    let addresses = match cached {
        Some(addresses) => addresses,
        None => {
            let lookup = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|error| error.to_string())?
                .map(|address| address.ip())
                .collect::<Vec<_>>();
            if lookup.is_empty() {
                if allow_unresolved {
                    return Ok(Vec::new());
                }
                return Err("host has no DNS addresses".to_owned());
            }
            if !all_addresses_are_public(&lookup) {
                state
                    .refused_private_destination
                    .store(true, Ordering::Relaxed);
                state.dns_cache.lock().await.remove(&host);
                return Err("host resolves to a private address".to_owned());
            }
            state
                .dns_cache
                .lock()
                .await
                .insert(host.clone(), (now + DNS_CACHE_TTL, lookup.clone()));
            lookup
        }
    };
    if addresses.is_empty() && !allow_unresolved {
        Err("host has no DNS addresses".to_owned())
    } else {
        Ok(addresses)
    }
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn is_private_use_name(host: &str) -> bool {
    host == "localhost"
        || host == "localhost.localdomain"
        || [".localhost", ".local", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

fn all_addresses_are_public(addresses: &[IpAddr]) -> bool {
    !addresses.is_empty()
        && addresses
            .iter()
            .all(|address| !crate::portals_verify::is_blocked_ip(*address))
}

#[derive(Clone)]
struct UpstreamProxy {
    url: Url,
}

fn select_upstream(
    env: &HashMap<String, String>,
    protocol: &str,
    host: &str,
    port: u16,
) -> Result<Option<UpstreamProxy>, String> {
    let no_proxy = pick_env(env, &["no_proxy", "NO_PROXY"]);
    if no_proxy_matches(host, port, no_proxy.as_deref()) {
        return Ok(None);
    }
    let names = if protocol == "https" {
        ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]
    } else {
        ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]
    };
    let Some(raw) = pick_env(env, &names) else {
        return Ok(None);
    };
    let raw = if raw.contains("://") {
        raw
    } else {
        format!("http://{raw}")
    };
    let Ok(url) = Url::parse(&raw) else {
        return Ok(None);
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Ok(None);
    }
    let has_credentials = !url.username().is_empty() || url.password().is_some();
    if has_credentials && url.scheme() != "https" && !proxy_is_loopback(&url) {
        return Err("proxy credentials require an HTTPS or loopback proxy".to_owned());
    }
    Ok(Some(UpstreamProxy { url }))
}

fn proxy_is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str().map(normalize_host) else {
        return false;
    };
    host == "localhost"
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback())
}

fn pick_env(env: &HashMap<String, String>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| env.get(*key))
        .find(|value| !value.trim().is_empty())
        .cloned()
}

fn no_proxy_matches(host: &str, port: u16, no_proxy: Option<&str>) -> bool {
    let Some(no_proxy) = no_proxy else {
        return false;
    };
    let host = normalize_host(host);
    for raw in no_proxy.split([',', ' ', '\t', '\r', '\n']) {
        let mut entry = raw.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let mut entry_port = None;
        if let Some((before, after)) = entry.rsplit_once(':')
            && !before.starts_with('[')
            && let Ok(parsed) = after.parse::<u16>()
        {
            entry = before.to_owned();
            entry_port = Some(parsed);
        }
        if entry_port.is_some_and(|entry_port| entry_port != port) {
            continue;
        }
        let entry = normalize_host(entry.trim_start_matches("*."));
        let entry = entry.trim_start_matches('.');
        if host == entry || host.ends_with(&format!(".{entry}")) {
            return true;
        }
    }
    false
}

fn proxy_credentials(mut proxy: Proxy, upstream: &UpstreamProxy) -> Proxy {
    let username = percent_decode(upstream.url.username());
    let password = percent_decode(upstream.url.password().unwrap_or_default());
    if !username.is_empty() || !password.is_empty() {
        proxy = proxy.basic_auth(&username, &password);
    }
    proxy
}

fn proxy_auth_header(upstream: &UpstreamProxy) -> Option<String> {
    let username = percent_decode(upstream.url.username());
    let password = percent_decode(upstream.url.password().unwrap_or_default());
    if username.is_empty() && password.is_empty() {
        return None;
    }
    let credentials =
        base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    Some(format!("Basic {credentials}"))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            output.push((high << 4) | low);
            i += 3;
        } else {
            output.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

async fn open_tunnel(
    host: &str,
    port: u16,
    addresses: &[IpAddr],
    upstream: Option<&UpstreamProxy>,
) -> Result<(BoxedStream, Vec<u8>), String> {
    match upstream {
        Some(upstream) => open_upstream_tunnel(upstream, host, port).await,
        None => {
            for address in addresses {
                let socket = SocketAddr::new(*address, port);
                match timeout(CONNECT_TIMEOUT, TcpStream::connect(socket)).await {
                    Ok(Ok(stream)) => return Ok((Box::new(stream), Vec::new())),
                    Ok(Err(_)) | Err(_) => continue,
                }
            }
            Err("destination connection failed".to_owned())
        }
    }
}

async fn open_upstream_tunnel(
    upstream: &UpstreamProxy,
    host: &str,
    port: u16,
) -> Result<(BoxedStream, Vec<u8>), String> {
    if !matches!(upstream.url.scheme(), "http" | "https") {
        return Err("unsupported proxy protocol".to_owned());
    }
    let proxy_host = upstream
        .url
        .host_str()
        .ok_or_else(|| "proxy has no host".to_owned())?;
    let proxy_port = upstream
        .url
        .port_or_known_default()
        .ok_or_else(|| "proxy has no port".to_owned())?;
    let addresses = tokio::net::lookup_host((proxy_host, proxy_port))
        .await
        .map_err(|error| error.to_string())?
        .collect::<Vec<_>>();
    let mut socket = None;
    for address in addresses {
        if let Ok(Ok(stream)) = timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await {
            socket = Some(stream);
            break;
        }
    }
    let socket = socket.ok_or_else(|| "proxy connection failed".to_owned())?;
    let mut stream: BoxedStream = if upstream.url.scheme() == "https" {
        Box::new(connect_upstream_tls(&upstream.url, socket).await?)
    } else {
        Box::new(socket)
    };
    let authority = if host.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6()) {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let auth = proxy_auth_header(upstream)
        .map(|value| format!("Proxy-Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{auth}Connection: keep-alive\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    let (status, pending) = read_connect_response(&mut stream).await?;
    if status != 200 {
        return Err(format!("upstream proxy refused tunnel with {status}"));
    }
    Ok((stream, pending))
}

async fn connect_upstream_tls(
    proxy_url: &Url,
    stream: TcpStream,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(
            ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    });
    let host = proxy_url
        .host_str()
        .ok_or_else(|| "proxy has no host".to_owned())?;
    let server_name = if let Ok(ip) = host.parse::<IpAddr>() {
        ServerName::IpAddress(ip.into())
    } else {
        ServerName::try_from(host.to_owned()).map_err(|error| error.to_string())?
    };
    timeout(
        CONNECT_TIMEOUT,
        TlsConnector::from(Arc::clone(config)).connect(server_name, stream),
    )
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

async fn read_connect_response(stream: &mut BoxedStream) -> Result<(u16, Vec<u8>), String> {
    let mut response = Vec::new();
    let mut buffer = [0_u8; 2048];
    loop {
        let count = stream
            .read(&mut buffer)
            .await
            .map_err(|error| error.to_string())?;
        if count == 0 {
            return Err("proxy closed before CONNECT response".to_owned());
        }
        response.extend_from_slice(&buffer[..count]);
        if response.len() > CONNECT_HEADER_LIMIT {
            return Err("upstream proxy sent an oversized CONNECT response".to_owned());
        }
        if let Some(end) = response.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = end + 4;
            let first_line = std::str::from_utf8(&response[..end])
                .ok()
                .and_then(|headers| headers.lines().next())
                .unwrap_or_default();
            let status = first_line
                .split_ascii_whitespace()
                .nth(1)
                .and_then(|value| value.parse::<u16>().ok())
                .ok_or_else(|| "upstream proxy sent an invalid CONNECT response".to_owned())?;
            return Ok((status, response[header_end..].to_vec()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;

    #[test]
    fn normalizes_hosts_and_refuses_private_use_names() {
        assert_eq!(normalize_host(" [LOCALHOST.] "), "localhost");
        assert!(is_private_use_name("localhost"));
        assert!(is_private_use_name("dev.local"));
        assert!(is_private_use_name("service.internal"));
        assert!(is_private_use_name("router.home.arpa"));
        assert!(!is_private_use_name("localhost.example"));
    }

    #[test]
    fn parses_no_proxy_suffixes_ports_and_wildcards() {
        assert!(no_proxy_matches("a.example.com", 443, Some(".example.com")));
        assert!(no_proxy_matches(
            "example.com",
            443,
            Some("example.com:443")
        ));
        assert!(!no_proxy_matches(
            "example.com",
            80,
            Some("example.com:443")
        ));
        assert!(no_proxy_matches("other.example", 80, Some("*")));
        assert!(!no_proxy_matches("notexample.com", 80, Some("example.com")));
    }

    #[test]
    fn chooses_protocol_specific_upstream_and_decodes_credentials() {
        let env = HashMap::from([
            (
                "HTTPS_PROXY".to_owned(),
                "https://user:p%40ss@proxy.example:8080".to_owned(),
            ),
            (
                "HTTP_PROXY".to_owned(),
                "http://plain.example:3128".to_owned(),
            ),
        ]);
        let upstream = select_upstream(&env, "https", "public.example", 443)
            .unwrap()
            .unwrap();
        assert_eq!(upstream.url.host_str(), Some("proxy.example"));
        assert_eq!(
            proxy_auth_header(&upstream).as_deref(),
            Some("Basic dXNlcjpwQHNz")
        );
        let upstream = select_upstream(&env, "http", "public.example", 80)
            .unwrap()
            .unwrap();
        assert_eq!(upstream.url.host_str(), Some("plain.example"));
        let unsafe_env = HashMap::from([(
            "HTTPS_PROXY".to_owned(),
            "http://user:password@proxy.example:8080".to_owned(),
        )]);
        assert!(select_upstream(&unsafe_env, "https", "public.example", 443).is_err());
    }

    #[tokio::test]
    async fn vetting_refuses_literal_private_addresses_and_names() {
        let state = ProxyState {
            dns_cache: Mutex::new(HashMap::new()),
            env: HashMap::new(),
            refused_private_destination: Arc::new(AtomicBool::new(false)),
        };
        for target in [
            "127.0.0.1",
            "169.254.169.254",
            "[fd00::1]",
            "localhost",
            "router.local",
        ] {
            let result = vetted_addresses(&state, target, 443, false).await;
            assert!(result.is_err(), "{target} was not refused");
        }
    }

    #[tokio::test]
    async fn local_proxy_refuses_private_http_and_connect_destinations() {
        let proxy = BrowserEgressProxy::start_with_env(HashMap::new())
            .await
            .unwrap();
        for request in [
            "GET http://127.0.0.1:1/ HTTP/1.1\r\nHost: 127.0.0.1:1\r\nConnection: close\r\n\r\n",
            "CONNECT [::1]:443 HTTP/1.1\r\nHost: [::1]:443\r\n\r\n",
        ] {
            let mut socket = TcpStream::connect(proxy.address()).await.unwrap();
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            let mut response = String::new();
            socket.read_line(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        }
        assert!(proxy.refused_private_destination());
        proxy.close().await;
    }

    #[test]
    fn refuses_dns_sets_that_mix_public_and_private_answers() {
        let public = "93.184.216.34".parse::<IpAddr>().unwrap();
        let private = "10.1.2.3".parse::<IpAddr>().unwrap();
        assert!(all_addresses_are_public(&[public]));
        assert!(!all_addresses_are_public(&[public, private]));
        assert!(!all_addresses_are_public(&[]));
    }
}
