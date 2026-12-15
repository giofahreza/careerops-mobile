use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    sync::OnceLock,
    time::Duration,
};

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode, header},
    response::Response,
};
use regex::Regex;
use sha2::{Digest, Sha256};
use tokio::time::timeout;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use url::{Url, form_urlencoded};

use crate::AppState;

const CACHE_VERSION: &str = "v6";
const GOOGLE_FAVICON_URL: &str = "https://www.google.com";
const PLACEHOLDER_MAX_BYTES: usize = 220;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(3500);

static DOMAIN_OVERRIDES_JSON: &str = include_str!("../data/company-domains.json");
static DOMAIN_OVERRIDES: OnceLock<HashMap<String, String>> = OnceLock::new();
static LEGAL_SUFFIX_RE: OnceLock<Regex> = OnceLock::new();
static PAREN_ACRONYM_RE: OnceLock<Regex> = OnceLock::new();
static PAREN_GROUP_RE: OnceLock<Regex> = OnceLock::new();

#[derive(Debug, Eq, PartialEq)]
enum Lookup {
    Hit(Vec<u8>),
    Miss,
    Unknown,
}

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let query = request
        .uri()
        .query()
        .map(|value| {
            let mut values = HashMap::new();
            for (key, value) in form_urlencoded::parse(value.as_bytes()) {
                values
                    .entry(key.into_owned())
                    .or_insert_with(|| value.into_owned());
            }
            values
        })
        .unwrap_or_default();
    let domain = query
        .get("domain")
        .map(|value| value.trim().to_lowercase())
        .unwrap_or_default();
    let company = query
        .get("company")
        .map(|value| value.trim())
        .unwrap_or_default();

    let (key, candidates) = if !domain.is_empty() {
        if !valid_domain(&domain) {
            return text_response(StatusCode::BAD_REQUEST, "bad domain");
        }
        let key = domain
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '.' | '-') {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>();
        (key, vec![domain])
    } else if !company.is_empty() {
        let Some(key) = company_cache_key(company) else {
            return text_response(StatusCode::BAD_REQUEST, "bad company");
        };
        let candidates = company_domains(company);
        if candidates.is_empty() {
            return text_response(StatusCode::NOT_FOUND, "no logo");
        }
        (key, candidates)
    } else {
        return text_response(StatusCode::BAD_REQUEST, "need domain or company");
    };

    let data_root = state.data_root.as_deref().unwrap_or_else(|| Path::new("."));
    let cache_dir = data_root.join(".career-ops-web").join("logo-cache");
    let file = cache_dir.join(format!("{key}.png"));
    if !file.starts_with(&cache_dir) {
        return text_response(StatusCode::BAD_REQUEST, "bad key");
    }

    // Both successful icons and confirmed misses live forever in this cache.
    // Any read error is a cache miss, matching the legacy route's best-effort
    // handling of an absent or unreadable cache entry.
    if let Ok(bytes) = fs::read(&file) {
        if !bytes.is_empty() {
            return image_response(bytes);
        }
        return text_response(StatusCode::NOT_FOUND, "no logo");
    }

    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(20))
        .build()
    {
        Ok(client) => client,
        Err(_) => return text_response(StatusCode::NOT_FOUND, "no logo"),
    };
    let result = resolve_logo(&client, &candidates).await;
    cache_logo_result(&file, &result);

    match result {
        Lookup::Hit(bytes) => image_response(bytes),
        Lookup::Miss | Lookup::Unknown => text_response(StatusCode::NOT_FOUND, "no logo"),
    }
}

fn text_response(status: StatusCode, body: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(body))
        .expect("static logo response is valid")
}

fn image_response(bytes: Vec<u8>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CACHE_CONTROL, "public, max-age=604800")
        .body(Body::from(bytes))
        .expect("static logo response headers are valid")
}

fn valid_domain(domain: &str) -> bool {
    if domain.contains("..") {
        return false;
    }
    let Some((prefix, suffix)) = domain.rsplit_once('.') else {
        return false;
    };
    (1..=253).contains(&prefix.len())
        && suffix.len() >= 2
        && prefix.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
        && suffix.bytes().all(|byte| byte.is_ascii_lowercase())
}

fn domain_overrides() -> &'static HashMap<String, String> {
    DOMAIN_OVERRIDES.get_or_init(|| {
        serde_json::from_str(DOMAIN_OVERRIDES_JSON)
            .expect("compiled curated company domains must be valid JSON")
    })
}

fn legal_suffix_regex() -> &'static Regex {
    LEGAL_SUFFIX_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(^|[^\p{L}\p{N}_-])(?:inc|llc|ltd|limited|gmbh|co|corp|corporation|sa|s\.a|ag|plc|sl|s\.l|bv|oy|ab|company|group|holdings|technologies|technology|labs|systems)($|[^\p{L}\p{N}_-])",
        )
        .expect("legal suffix expression is valid")
    })
}

fn curated_company_domain(name: &str) -> Option<&'static str> {
    let key = name.trim().to_lowercase();
    let overrides = domain_overrides();
    if let Some(domain) = overrides.get(&key) {
        return Some(domain);
    }

    let mut cleaned = key
        .chars()
        .map(|character| {
            if matches!(character, '®' | '™' | '©') {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    cleaned = legal_suffix_regex().replace_all(&cleaned, " ").into_owned();
    cleaned = cleaned
        .chars()
        .map(|character| {
            if matches!(
                character,
                '.' | ',' | '&' | '\'' | '’' | '/' | '(' | ')' | '|'
            ) {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let cleaned = collapse_whitespace(&cleaned).to_lowercase();
    overrides.get(&cleaned).map(String::as_str)
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parenthetical_acronym_regex() -> &'static Regex {
    PAREN_ACRONYM_RE.get_or_init(|| {
        Regex::new(r"\(([A-Za-z0-9]{2,12})\)").expect("parenthetical acronym expression is valid")
    })
}

fn parenthetical_group_regex() -> &'static Regex {
    PAREN_GROUP_RE
        .get_or_init(|| Regex::new(r"\([^()]*\)").expect("parenthetical group expression is valid"))
}

fn company_domains(company: &str) -> Vec<String> {
    let paren = parenthetical_acronym_regex()
        .captures(company)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_lowercase());
    let base = parenthetical_group_regex()
        .replace_all(company, "")
        .trim()
        .to_owned();
    let compact = ascii_fold(&base.replace('&', "and")).replace(' ', "");
    let first_word = base
        .split_whitespace()
        .next()
        .map(ascii_fold)
        .unwrap_or_default();

    let mut stems = Vec::new();
    let mut seen_stems = HashSet::new();
    for stem in [Some(compact), paren, Some(first_word)]
        .into_iter()
        .flatten()
    {
        if (2..=30).contains(&stem.len()) && seen_stems.insert(stem.clone()) {
            stems.push(stem);
        }
    }

    let mut domains = Vec::new();
    let mut seen_domains = HashSet::new();
    if let Some(curated) = curated_company_domain(&base) {
        seen_domains.insert(curated.to_owned());
        domains.push(curated.to_owned());
    }
    for suffix in [".com", ".ai", ".io", ".co"] {
        for stem in &stems {
            let domain = format!("{stem}{suffix}");
            if seen_domains.insert(domain.clone()) {
                domains.push(domain);
            }
        }
    }
    domains.truncate(5);
    domains
}

fn ascii_fold(value: &str) -> String {
    let lowered = value.to_lowercase();
    let mut folded = String::new();
    for character in lowered
        .nfkd()
        .filter(|character| !is_combining_mark(*character))
    {
        match character {
            'ø' => folded.push('o'),
            'æ' => folded.push_str("ae"),
            'œ' => folded.push_str("oe"),
            'ß' => folded.push_str("ss"),
            'đ' => folded.push('d'),
            'ł' => folded.push('l'),
            'þ' => folded.push_str("th"),
            'ð' => folded.push('d'),
            'ħ' => folded.push('h'),
            'ı' => folded.push('i'),
            'ŋ' => folded.push_str("ng"),
            'ŧ' => folded.push('t'),
            'ĸ' => folded.push('k'),
            'ſ' => folded.push('s'),
            value if value.is_ascii_alphanumeric() || value == ' ' => folded.push(value),
            _ => {}
        }
    }
    collapse_whitespace(&folded)
}

fn normalize_text_key(value: &str) -> String {
    value
        .nfkc()
        .collect::<String>()
        .to_lowercase()
        .chars()
        .filter(|character| {
            *character != '\u{0307}'
                && (character.is_alphanumeric() || is_combining_mark(*character))
        })
        .collect()
}

fn company_cache_key(company: &str) -> Option<String> {
    let normalized = normalize_text_key(company);
    if normalized.is_empty() {
        return None;
    }
    let digest = format!("{:x}", Sha256::digest(normalized.as_bytes()));
    let prefix = normalized.chars().take(40).collect::<String>();
    Some(format!("co_{CACHE_VERSION}_{prefix}_{}", &digest[..10]))
}

async fn resolve_logo(client: &reqwest::Client, candidates: &[String]) -> Lookup {
    resolve_logo_at(client, candidates, GOOGLE_FAVICON_URL, REQUEST_TIMEOUT).await
}

async fn resolve_logo_at(
    client: &reqwest::Client,
    candidates: &[String],
    base_url: &str,
    request_timeout: Duration,
) -> Lookup {
    let mut unknown = false;
    for domain in candidates {
        match fetch_favicon(client, domain, base_url, request_timeout).await {
            Lookup::Hit(bytes) => return Lookup::Hit(bytes),
            Lookup::Miss => {}
            Lookup::Unknown => unknown = true,
        }
    }
    if unknown {
        Lookup::Unknown
    } else {
        Lookup::Miss
    }
}

async fn fetch_favicon(
    client: &reqwest::Client,
    domain: &str,
    base_url: &str,
    request_timeout: Duration,
) -> Lookup {
    let Ok(mut url) = Url::parse(base_url) else {
        return Lookup::Unknown;
    };
    url.set_path("/s2/favicons");
    url.query_pairs_mut()
        .append_pair("domain", domain)
        .append_pair("sz", "64");

    let response = match timeout(
        request_timeout,
        client
            .get(url)
            .header(header::ACCEPT, "image/*")
            .timeout(request_timeout)
            .send(),
    )
    .await
    {
        Ok(Ok(response)) => response,
        _ => return Lookup::Unknown,
    };
    if response.status() == StatusCode::NOT_FOUND {
        return Lookup::Miss;
    }
    if !response.status().is_success() {
        return Lookup::Unknown;
    }
    match timeout(request_timeout, response.bytes()).await {
        Ok(Ok(bytes)) if bytes.len() > PLACEHOLDER_MAX_BYTES => Lookup::Hit(bytes.to_vec()),
        Ok(Ok(_)) => Lookup::Miss,
        _ => Lookup::Unknown,
    }
}

fn cache_logo_result(file: &Path, result: &Lookup) -> bool {
    let bytes: &[u8] = match result {
        Lookup::Hit(bytes) => bytes,
        Lookup::Miss => &[],
        Lookup::Unknown => return false,
    };
    if let Some(parent) = file.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    fs::write(file, bytes).is_ok()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::sleep,
    };

    use super::{
        Lookup, ascii_fold, cache_logo_result, company_cache_key, company_domains, fetch_favicon,
        resolve_logo_at,
    };

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    async fn serve(
        responses: Vec<Vec<u8>>,
        delay: Duration,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0_u8; 2048];
                let length = stream.read(&mut request).await.unwrap();
                requests.push(String::from_utf8_lossy(&request[..length]).to_string());
                if !delay.is_zero() {
                    sleep(delay).await;
                }
                stream.write_all(&response).await.unwrap();
            }
            requests
        });
        (format!("http://{address}"), task)
    }

    fn response(status: u16, body: &[u8]) -> Vec<u8> {
        let mut bytes = format!(
            "HTTP/1.1 {status} test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("career-ops-logo-unit-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ac_163_company_keys_and_domain_candidates_match_legacy_rules() {
        assert_eq!(
            company_cache_key("Notion").as_deref(),
            Some("co_v6_notion_31f61ed3e6")
        );
        assert_eq!(company_cache_key("!!!"), None);
        assert_ne!(company_cache_key("Škoda"), company_cache_key("Koda"));
        assert!(company_cache_key("日本電産").is_some());
        assert!(
            company_cache_key(&format!("{}𠀀trailing", "a".repeat(39)))
                .unwrap()
                .contains("𠀀")
        );

        assert_eq!(
            company_domains("Notion"),
            [
                "notion.so",
                "notion.com",
                "notion.ai",
                "notion.io",
                "notion.co"
            ]
            .map(str::to_owned)
        );
        assert_eq!(
            company_domains("Telefónica"),
            [
                "telefonica.com",
                "telefonica.ai",
                "telefonica.io",
                "telefonica.co"
            ]
            .map(str::to_owned)
        );
        assert_eq!(
            company_domains("AT&T").get(..2).unwrap(),
            ["att.com", "atandt.com"].map(str::to_owned)
        );
        assert_eq!(company_domains("日本電産"), Vec::<String>::new());
        assert_eq!(ascii_fold("Ørsted"), "orsted");
        assert_eq!(company_domains("Stripe, Inc.")[0], "stripe.com");
    }

    #[tokio::test]
    async fn ac_164_provider_results_preserve_hit_miss_and_unknown_semantics() {
        let mut large = vec![9_u8; 300];
        let (base, task) = serve(
            vec![response(404, &vec![1; 726]), response(200, &large)],
            Duration::ZERO,
        )
        .await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(20))
            .build()
            .unwrap();
        let result = resolve_logo_at(
            &client,
            &["first.example".to_owned(), "second.example".to_owned()],
            &base,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(result, Lookup::Hit(std::mem::take(&mut large)));
        let requests = task.await.unwrap();
        assert!(requests[0].starts_with("GET /s2/favicons?domain=first.example&sz=64 "));
        assert!(requests[1].starts_with("GET /s2/favicons?domain=second.example&sz=64 "));

        let (base, task) = serve(vec![response(200, &vec![1; 220])], Duration::ZERO).await;
        assert_eq!(
            fetch_favicon(&client, "small.example", &base, Duration::from_secs(1)).await,
            Lookup::Miss
        );
        task.await.unwrap();

        let (base, task) = serve(vec![response(429, b"busy")], Duration::ZERO).await;
        assert_eq!(
            fetch_favicon(&client, "busy.example", &base, Duration::from_secs(1)).await,
            Lookup::Unknown
        );
        task.await.unwrap();

        let (base, task) = serve(vec![response(200, b"partial")], Duration::from_millis(100)).await;
        assert_eq!(
            fetch_favicon(&client, "slow.example", &base, Duration::from_millis(5)).await,
            Lookup::Unknown
        );
        task.abort();

        let root = TempDir::new();
        let path = root.0.join("cached.png");
        assert!(!cache_logo_result(&path, &Lookup::Unknown));
        assert!(!path.exists());
        assert!(cache_logo_result(&path, &Lookup::Miss));
        assert!(path.exists());
        assert_eq!(fs::read(path).unwrap(), Vec::<u8>::new());
    }
}
