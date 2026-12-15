use std::{
    env, fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderValue, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use icu_collator::{CollatorBorrowed, options::CollatorOptions};
use icu_locale::Locale;
use serde::Serialize;
use url::form_urlencoded;

use crate::{
    AppState,
    posting_urls::first_markdown_link_target,
    tracker::{self, Application},
};

#[derive(Clone, Debug)]
struct PdfManifestRow {
    pdf: String,
    report_id: String,
    date: String,
    format: String,
    kind: String,
}

#[derive(Clone, Debug)]
struct DiscoveredDocument {
    filename: String,
    kind: String,
    date: Option<String>,
    report_id: Option<String>,
    format: Option<String>,
    mtime_ms: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PresentedDocument {
    id: String,
    filename: String,
    kind: String,
    date: Option<String>,
    report_id: Option<String>,
    format: Option<String>,
    mtime_ms: f64,
    company: String,
    role: String,
    title: String,
}

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .unwrap_or_else(|| "data root refused".to_owned()),
        )
            .into_response();
    };

    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let query = request.uri().query().unwrap_or_default();
    let id = form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "id")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty());

    let output_dir = data_root.join("output");
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let manifest_path = resolve_manifest_path(&tracker_path);
    let documents = match discover_documents(data_root, &output_dir, &manifest_path) {
        Ok(documents) => documents,
        Err(()) => {
            return plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to discover documents",
            );
        }
    };

    if let Some(id) = id {
        let Some(filename) = decode_base64url(&id) else {
            return plain(StatusCode::BAD_REQUEST, "invalid identifier");
        };
        let Some(document) = documents
            .iter()
            .find(|document| document.filename == filename)
        else {
            return plain(StatusCode::NOT_FOUND, "document not found");
        };
        return serve_document(&output_dir, document);
    }

    let applications = read_applications(data_root, code_root, &tracker_path);
    let presented = documents
        .iter()
        .map(|document| present_document(document, applications.as_deref()))
        .collect::<Vec<_>>();
    let mut response = Json(presented).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn resolve_manifest_path(tracker_path: &Path) -> PathBuf {
    let override_path = env::var("CAREER_OPS_PDF_INDEX").ok();
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_manifest_path_with(tracker_path, override_path.as_deref(), &cwd)
}

fn resolve_manifest_path_with(
    tracker_path: &Path,
    override_path: Option<&str>,
    cwd: &Path,
) -> PathBuf {
    if let Some(value) = override_path.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        return if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        };
    }

    let tracker_dir = tracker_path.parent().unwrap_or(tracker_path);
    let workspace_root = if tracker_dir.file_name().is_some_and(|name| name == "data") {
        tracker_dir.parent().unwrap_or(tracker_dir)
    } else {
        tracker_dir
    };
    workspace_root.join("data/pdf-index.tsv")
}

fn read_applications(
    data_root: &Path,
    code_root: &Path,
    tracker_path: &Path,
) -> Option<Vec<Application>> {
    let contents = fs::read(tracker_path).ok()?;
    let contents = String::from_utf8_lossy(&contents);
    Some(tracker::parse_applications(&contents, data_root, code_root))
}

fn discover_documents(
    data_root: &Path,
    output_dir: &Path,
    manifest_path: &Path,
) -> Result<Vec<DiscoveredDocument>, ()> {
    let entries = match fs::read_dir(output_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };

    let rows = read_manifest(manifest_path, output_dir)?;
    let output_absolute = normalize_absolute(output_dir);
    let mut documents = Vec::new();

    for entry in entries {
        let Ok(entry) = entry else {
            return Err(());
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let filename = entry.file_name().to_string_lossy().into_owned();
        if !filename.to_lowercase().ends_with(".pdf") {
            continue;
        }
        if !is_regular_contained_file(&path, output_dir) {
            continue;
        }
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }

        let path_absolute = normalize_absolute(&path);
        let matching_row = rows.iter().rev().find(|row| {
            let manifest_path = normalize_absolute(&data_root.join(&row.pdf));
            manifest_path.parent() == Some(output_absolute.as_path())
                && manifest_path == path_absolute
        });

        let mut kind = matching_row
            .map(|row| row.kind.clone())
            .unwrap_or_else(|| "unknown".to_owned());
        let mut report_id = matching_row
            .map(|row| row.report_id.clone())
            .filter(|value| !value.is_empty());
        let mut date = matching_row
            .map(|row| row.date.clone())
            .filter(|value| !value.is_empty());
        let mut format = matching_row
            .map(|row| row.format.clone())
            .filter(|value| !value.is_empty());

        if kind == "unknown" {
            kind = filename_fallback_kind(&filename)
                .unwrap_or("unknown")
                .to_owned();
            if matching_row.is_none() {
                report_id = None;
                date = None;
                format = None;
            }
        }

        documents.push(DiscoveredDocument {
            filename,
            kind,
            date,
            report_id,
            format,
            mtime_ms: modified_milliseconds(&metadata),
        });
    }

    let collator = default_collator();
    documents.sort_by(|left, right| {
        right
            .mtime_ms
            .total_cmp(&left.mtime_ms)
            .then_with(|| collator.compare(&left.filename, &right.filename))
    });
    Ok(documents)
}

fn read_manifest(path: &Path, output_dir: &Path) -> Result<Vec<PdfManifestRow>, ()> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let text = String::from_utf8_lossy(&bytes);
    let output_absolute = normalize_absolute(output_dir);
    let mut rows = Vec::new();

    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let columns = line.split('\t').collect::<Vec<_>>();
        let cell = |index: usize| columns.get(index).copied().unwrap_or_default().trim();
        let pdf = cell(1).to_owned();
        if pdf.is_empty() {
            continue;
        }
        let pdf_path = normalize_absolute(&data_root_for_manifest(output_dir).join(&pdf));
        if pdf_path.parent() != Some(output_absolute.as_path()) {
            continue;
        }

        let raw_kind = cell(5).to_lowercase();
        let kind = match raw_kind.as_str() {
            "cover" => "cover".to_owned(),
            "cv" => "cv".to_owned(),
            "" => untagged_manifest_kind(&pdf),
            _ => "unknown".to_owned(),
        };
        rows.push(PdfManifestRow {
            pdf,
            report_id: cell(0).to_owned(),
            date: cell(4).to_owned(),
            format: cell(3).to_owned(),
            kind,
        });
    }
    Ok(rows)
}

fn data_root_for_manifest(output_dir: &Path) -> &Path {
    output_dir.parent().unwrap_or(output_dir)
}

pub(crate) fn untagged_manifest_kind(path: &str) -> String {
    let filename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower = filename.to_lowercase();
    let stem = lower.strip_suffix(".pdf").unwrap_or(&lower);
    let standard_stem = overflow_base(stem).unwrap_or(stem);
    standard_kind(standard_stem)
        .or_else(|| filename_fallback_kind(stem))
        .unwrap_or("cv")
        .to_owned()
}

fn overflow_base(stem: &str) -> Option<&str> {
    let marker = stem.rfind(".overflow")?;
    let suffix = &stem[marker + ".overflow".len()..];
    if suffix.is_empty()
        || suffix.strip_prefix('-').is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        Some(&stem[..marker])
    } else {
        None
    }
}

fn filename_fallback_kind(filename: &str) -> Option<&'static str> {
    let filename = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let lower = filename.to_lowercase();
    let name = lower.strip_suffix(".pdf").unwrap_or(&lower);
    if name.starts_with("cv-") {
        Some("cv")
    } else if name.starts_with("cover-")
        || name.starts_with("cover_")
        || name == "cover"
        || name.ends_with("-cover")
        || name.ends_with("_cover")
    {
        Some("cover")
    } else {
        None
    }
}

fn standard_kind(stem: &str) -> Option<&'static str> {
    let mut parts = stem.split('-').collect::<Vec<_>>();
    if parts
        .last()
        .is_some_and(|last| *last == "ats" || *last == "canva")
    {
        parts.pop();
    }
    if parts.len() < 7 || parts[0].len() < 3 || !parts[0].bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let date_start = parts.len().checked_sub(3)?;
    let [year, month, day] = parts.get(date_start..)?.try_into().ok()?;
    if year.len() != 4
        || month.len() != 2
        || day.len() != 2
        || !year.bytes().all(|byte| byte.is_ascii_digit())
        || !month.bytes().all(|byte| byte.is_ascii_digit())
        || !day.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let head = &parts[1..date_start];
    if head.len() < 3 {
        return None;
    }
    let kinds = head[1..head.len() - 1]
        .iter()
        .filter(|part| **part == "cv" || **part == "cover")
        .copied()
        .collect::<Vec<_>>();
    match kinds.as_slice() {
        ["cv"] => Some("cv"),
        ["cover"] => Some("cover"),
        _ => None,
    }
}

fn present_document(
    document: &DiscoveredDocument,
    applications: Option<&[Application]>,
) -> PresentedDocument {
    let (company, role) = names_for_report(
        applications.unwrap_or_default(),
        document.report_id.as_deref(),
    );
    let label = match document.kind.as_str() {
        "cv" => "Tailored CV",
        "cover" => "Cover letter",
        _ => "Document",
    };
    let subject = [clean(&company), clean(&role)]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let title = if subject.is_empty() {
        label.to_owned()
    } else {
        format!("{label} — {subject}")
    };
    PresentedDocument {
        id: encode_base64url(&document.filename),
        filename: document.filename.clone(),
        kind: document.kind.clone(),
        date: document.date.clone(),
        report_id: document.report_id.clone(),
        format: document.format.clone(),
        mtime_ms: document.mtime_ms,
        company,
        role,
        title,
    }
}

fn names_for_report(applications: &[Application], report_id: Option<&str>) -> (String, String) {
    let by_report = applications.iter().find(|application| {
        same_number(
            report_file_number(&application.report).as_deref(),
            report_id,
        )
    });
    let application = by_report.or_else(|| {
        applications.iter().find(|application| {
            report_file_number(&application.report).is_none()
                && same_number(Some(application.n.as_str()), report_id)
        })
    });
    application.map_or_else(
        || (String::new(), String::new()),
        |application| (application.company.clone(), application.role.clone()),
    )
}

fn report_file_number(cell: &str) -> Option<String> {
    let target = first_markdown_link_target(cell)?;
    let target = target.split(['?', '#']).next().unwrap_or_default();
    let filename = target.rsplit(['/', '\\']).next().unwrap_or_default();
    let extension_start = filename.len().checked_sub(3)?;
    if !filename.get(extension_start..)?.eq_ignore_ascii_case(".md") {
        return None;
    }
    let stem = filename.get(..extension_start)?;
    let (number, suffix) = stem
        .split_once('-')
        .map_or((stem, None), |(number, suffix)| (number, Some(suffix)));
    if number.is_empty()
        || !number.bytes().all(|byte| byte.is_ascii_digit())
        || suffix.is_some_and(str::is_empty)
    {
        return None;
    }
    Some(number.to_owned())
}

fn same_number(left: Option<&str>, right: Option<&str>) -> bool {
    let (Some(left), Some(right)) = (left, right) else {
        return false;
    };
    if left.is_empty()
        || right.is_empty()
        || !left.bytes().all(|byte| byte.is_ascii_digit())
        || !right.bytes().all(|byte| byte.is_ascii_digit())
    {
        return false;
    }
    let left = left.trim_start_matches('0');
    let left = if left.is_empty() { "0" } else { left };
    let right = right.trim_start_matches('0');
    let right = if right.is_empty() { "0" } else { right };
    left == right
}

fn clean(value: &str) -> String {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if value.is_empty() || value == "—" || value == "-" || value == "–" {
        String::new()
    } else {
        value
    }
}

fn serve_document(output_dir: &Path, document: &DiscoveredDocument) -> Response {
    let path = output_dir.join(&document.filename);
    if !is_regular_contained_file(&path, output_dir) {
        return plain(StatusCode::NOT_FOUND, "document unavailable");
    }

    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
    };
    #[cfg(not(unix))]
    let opened = fs::OpenOptions::new().read(true).open(&path);

    let Ok(file) = opened else {
        return plain(StatusCode::NOT_FOUND, "document unavailable");
    };
    let Ok(metadata) = file.metadata() else {
        return plain(StatusCode::NOT_FOUND, "document unavailable");
    };
    if !metadata.is_file() {
        return plain(StatusCode::NOT_FOUND, "document unavailable");
    }
    read_pdf_response(file, &document.filename)
}

fn read_pdf_response(mut reader: impl Read, filename: &str) -> Response {
    let mut bytes = Vec::new();
    if reader.read_to_end(&mut bytes).is_err() {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "could not read the PDF");
    }
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/pdf"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, content_disposition(filename));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn content_disposition(filename: &str) -> HeaderValue {
    let mut fallback = filename
        .encode_utf16()
        .map(|unit| {
            if (0x20..=0x7e).contains(&unit) {
                char::from_u32(u32::from(unit)).unwrap_or('?')
            } else {
                '?'
            }
        })
        .collect::<String>();
    fallback = fallback.replace('\\', "\\\\").replace('"', "\\\"");
    let encoded = percent_encode_filename(filename);
    HeaderValue::from_str(&format!(
        "inline; filename=\"{fallback}\"; filename*=UTF-8''{encoded}"
    ))
    .expect("sanitized content disposition is a valid header")
}

fn percent_encode_filename(filename: &str) -> String {
    let mut output = String::new();
    for byte in filename.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'!' | b'~') {
            output.push(char::from(*byte));
        } else {
            output.push('%');
            output.push_str(&format!("{byte:02X}"));
        }
    }
    output
}

fn encode_base64url(value: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes = value.as_bytes();
    let mut encoded = String::new();
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or_default();
        let third = chunk.get(2).copied().unwrap_or_default();
        encoded.push(TABLE[(first >> 2) as usize] as char);
        encoded.push(TABLE[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            encoded.push(TABLE[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            encoded.push(TABLE[(third & 0x3f) as usize] as char);
        }
    }
    encoded
}

fn decode_base64url(value: &str) -> Option<String> {
    let mut buffer = 0u32;
    let mut bits = 0u8;
    let mut bytes = Vec::new();
    for byte in value.bytes() {
        if byte == b'=' {
            break;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn is_regular_contained_file(path: &Path, base: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        && fs::canonicalize(path)
            .ok()
            .zip(fs::canonicalize(base).ok())
            .is_some_and(|(target, root)| target != root && target.starts_with(root))
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(value) => normalized.push(value),
        }
    }
    normalized
}

fn modified_milliseconds(metadata: &fs::Metadata) -> f64 {
    match metadata.modified() {
        Ok(modified) => match modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_secs_f64() * 1_000.0,
            Err(error) => -error.duration().as_secs_f64() * 1_000.0,
        },
        Err(_) => 0.0,
    }
}

pub(crate) fn default_collator() -> CollatorBorrowed<'static> {
    let locale = environment_locale()
        .or_else(|| {
            sys_locale::get_locale()
                .as_deref()
                .and_then(parse_system_locale)
        })
        .or_else(|| "en-US".parse::<Locale>().ok())
        .expect("the bundled en-US locale is valid");
    CollatorBorrowed::try_new(locale.into(), CollatorOptions::default())
        .expect("the bundled collation data is available")
}

fn environment_locale() -> Option<Locale> {
    for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = env::var(name) {
            if value.is_empty() {
                return "und".parse().ok();
            }
            return parse_system_locale(&value).or_else(|| "en-US".parse().ok());
        }
    }
    None
}

fn parse_system_locale(value: &str) -> Option<Locale> {
    let normalized = value
        .split('@')
        .next()?
        .split('.')
        .next()?
        .replace('_', "-");
    normalized.parse().ok()
}

fn plain(status: StatusCode, body: &'static str) -> Response {
    (status, body).into_response()
}

#[cfg(test)]
mod tests {
    use super::{
        default_collator, filename_fallback_kind, parse_system_locale, read_pdf_response,
        report_file_number, resolve_manifest_path_with, same_number, standard_kind,
        untagged_manifest_kind,
    };
    use axum::{body::to_bytes, http::StatusCode};
    use icu_collator::{CollatorBorrowed, options::CollatorOptions};
    use icu_locale::Locale;
    use std::path::Path;

    #[test]
    fn standard_names_and_untagged_manifest_defaults_match_legacy_rules() {
        assert_eq!(
            standard_kind("001-acme-cover-jane-2026-01-02"),
            Some("cover")
        );
        assert_eq!(standard_kind("001-acme-cv-jane-2026-01-02"), Some("cv"));
        assert_eq!(standard_kind("001-acme-cover-cv-jane-2026-01-02"), None);
        assert_eq!(untagged_manifest_kind("output/plain.pdf"), "cv");
        assert_eq!(
            untagged_manifest_kind("output/001-acme-cover-jane-2026-01-02.overflow-2.pdf"),
            "cover"
        );
        assert_eq!(filename_fallback_kind("cv-resume.pdf"), Some("cv"));
        assert_eq!(filename_fallback_kind("client-cover.pdf"), Some("cover"));
    }

    #[test]
    fn ac_017_manifest_path_resolution_uses_tracker_workspace_and_override() {
        assert_eq!(
            resolve_manifest_path_with(
                Path::new("/workspace/data/applications.md"),
                None,
                Path::new("/server")
            ),
            Path::new("/workspace/data/pdf-index.tsv")
        );
        assert_eq!(
            resolve_manifest_path_with(
                Path::new("/workspace/applications.md"),
                None,
                Path::new("/server")
            ),
            Path::new("/workspace/data/pdf-index.tsv")
        );
        assert_eq!(
            resolve_manifest_path_with(
                Path::new("/workspace/data/applications.md"),
                Some("custom/pdf-index.tsv"),
                Path::new("/server")
            ),
            Path::new("/server/custom/pdf-index.tsv")
        );
        assert_eq!(
            resolve_manifest_path_with(
                Path::new("/workspace/data/applications.md"),
                Some("/custom/pdf-index.tsv"),
                Path::new("/server")
            ),
            Path::new("/custom/pdf-index.tsv")
        );
    }

    #[test]
    fn ac_017_tie_order_uses_locale_aware_stable_filename_comparison() {
        let collator = "en-US".parse::<Locale>().unwrap();
        let collator =
            CollatorBorrowed::try_new(collator.into(), CollatorOptions::default()).unwrap();
        let mut filenames = vec!["z.pdf", "ä.pdf", "a.pdf", "á.pdf"];
        filenames.sort_by(|left, right| collator.compare(left, right));
        assert_eq!(filenames, ["a.pdf", "á.pdf", "ä.pdf", "z.pdf"]);
        assert!(parse_system_locale("en_US.UTF-8").is_some());
        assert!(parse_system_locale("C.UTF-8").is_none());
        let _ = default_collator();
    }

    #[tokio::test]
    async fn ac_019_pdf_read_failure_returns_the_legacy_error() {
        struct FailsRead;
        impl std::io::Read for FailsRead {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated read failure"))
            }
        }

        let response = read_pdf_response(FailsRead, "resume.pdf");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap(),
            "could not read the PDF"
        );
    }

    #[test]
    fn report_link_numbers_use_destination_and_allow_numeric_padding() {
        assert_eq!(
            report_file_number("[5](../reports/00042-example.md)"),
            Some("00042".into())
        );
        assert_eq!(
            report_file_number("see [42] before [7](7-report.md)"),
            Some("7".into())
        );
        assert_eq!(report_file_number("not a report"), None);
        assert!(same_number(Some("00042"), Some("42")));
        assert!(!same_number(Some("042x"), Some("42")));
    }
}
