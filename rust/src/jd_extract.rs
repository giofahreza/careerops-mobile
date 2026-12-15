use std::{error::Error, fmt, io::Read, process::Stdio, sync::OnceLock, time::Duration};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use flate2::read::DeflateDecoder;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

use crate::AppState;

const MAX_FILE_BYTES: usize = 10_000_000;
const MAX_BODY_BYTES: usize = MAX_FILE_BYTES + 64 * 1024;
const MAX_TEXT_FILE_BYTES: usize = 800_000;
const MAX_JD_CHARS: usize = 200_000;
const MAX_DOCX_XML_BYTES: usize = 8 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 5_000;
const MAX_PDF_PAGES: usize = 30;
const PDF_TIMEOUT: Duration = Duration::from_secs(20);
const PDF_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
const PDF_RAW_TEXT_CHARS: usize = MAX_JD_CHARS * 2;
const MAX_PDF_WORKER_OUTPUT_BYTES: usize = MAX_JD_CHARS * 6 + 4_096;

const BAD_UPLOAD: &str =
    "That upload could not be read. Choose the file again, or paste the posting text.";
const TOO_LARGE: &str =
    "That file is larger than 10 MB. Choose the job description itself, or paste the text.";
const UNREADABLE: &str = "That file could not be read. Paste the posting text instead.";
const TOO_LONG: &str = "That file holds more than 200,000 characters of text, too long to store as one job description. Paste just the posting.";
const TEXT_FILE_TOO_LARGE: &str = "That text file is larger than 800 KB, more than this reader takes for one job description. Paste the posting text instead.";
const DOCX_NOT_ZIP: &str =
    "That .docx could not be opened. Re-save it from Word, or paste the posting text instead.";
const DOCX_MISSING: &str = "That .docx has no document text in it. Re-save it from Word, or paste the posting text instead.";
const DOCX_ENCRYPTED: &str =
    "That .docx is password protected. Save an unlocked copy, or paste the posting text instead.";
const DOCX_UNSUPPORTED: &str = "That .docx uses a format this reader doesn't open. Save it again as .docx or PDF, or paste the posting text instead.";
const DOCX_CORRUPT: &str = "That .docx is damaged and could not be read. Re-save it from Word, or paste the posting text instead.";
const DOCX_EMPTY: &str = "That .docx has no readable text in it. Paste the posting text instead.";
const PDF_TOO_MANY_PAGES: &str =
    "That PDF has more than 30 pages. Upload just the job description, or paste its text.";
const PDF_NO_TEXT: &str = "That PDF has no text layer, so it is probably a scan or an image. Paste the posting text instead.";
const PDF_PASSWORD: &str =
    "That PDF is password protected. Upload an unlocked copy, or paste the posting text instead.";
const PDF_INVALID: &str = "That PDF could not be read. Paste the posting text instead.";
const PDF_TIMEOUT_ERROR: &str = "That PDF took too long to read. Paste the posting text instead.";
const PDF_UNAVAILABLE: &str = "PDF reading isn't available in this install (the web app's dependencies are missing; run npm install in web/). Paste the posting text instead.";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExtractResult {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl ExtractResult {
    fn success(text: String) -> Self {
        Self {
            ok: true,
            text: Some(text),
            error: None,
        }
    }

    fn failure(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: None,
            error: Some(error.into()),
        }
    }
}

struct UploadedFile {
    filename: Option<String>,
    bytes: Vec<u8>,
}

pub(crate) async fn post(State(state): State<AppState>, request: Request<Body>) -> Response {
    let content_type = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !is_multipart_content_type(&content_type) {
        return error_response(StatusCode::BAD_REQUEST, BAD_UPLOAD);
    }

    if request
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .is_some_and(|length| length.is_finite() && length > MAX_BODY_BYTES as f64)
    {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE);
    }

    let body = match to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) if body_limit_error(&error) => {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE);
        }
        Err(_) => return error_response(StatusCode::BAD_REQUEST, BAD_UPLOAD),
    };

    let boundary = match multer::parse_boundary(&content_type) {
        Ok(boundary) => boundary,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, BAD_UPLOAD),
    };
    let stream = Body::from(body).into_data_stream();
    let constraints = multer::Constraints::new().size_limit(
        multer::SizeLimit::new()
            .whole_stream(MAX_BODY_BYTES as u64)
            .per_field(MAX_BODY_BYTES as u64),
    );
    let mut multipart = multer::Multipart::with_constraints(stream, boundary, constraints);
    let mut upload = None;
    let mut file_fields = 0;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) if multipart_limit_error(&error) => {
                return error_response(StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE);
            }
            Err(_) => return error_response(StatusCode::BAD_REQUEST, BAD_UPLOAD),
        };
        let is_file_field = field.name() == Some("file");
        let filename = field.file_name().map(str::to_owned);
        if is_file_field {
            file_fields += 1;
            if file_fields > 1 {
                return error_response(StatusCode::BAD_REQUEST, "Choose one file.");
            }
        }
        let bytes = match field.bytes().await {
            Ok(bytes) => bytes,
            Err(error) if multipart_limit_error(&error) => {
                return error_response(StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE);
            }
            Err(_) => return error_response(StatusCode::BAD_REQUEST, BAD_UPLOAD),
        };
        if is_file_field {
            upload = Some(UploadedFile {
                filename,
                bytes: bytes.to_vec(),
            });
        }
    }

    let Some(upload) = upload.filter(|_| file_fields == 1) else {
        return error_response(StatusCode::BAD_REQUEST, "Choose one file.");
    };
    let Some(filename) = upload.filename else {
        return error_response(StatusCode::BAD_REQUEST, "Choose one file.");
    };
    if let Some(message) = upload_error(&filename, upload.bytes.len()) {
        let status = if upload.bytes.len() > MAX_FILE_BYTES {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        };
        return error_response(status, message);
    }

    let extracted = match extension_of(&filename).as_str() {
        ".pdf" => match extract_pdf_child(&upload.bytes, &state).await {
            Ok(text) => finish(&text, PDF_NO_TEXT),
            Err(message) => ExtractResult::failure(message),
        },
        ".docx" => extract_docx(&upload.bytes),
        _ => extract_text(&upload.bytes),
    };

    match extracted {
        ExtractResult {
            ok: true,
            text: Some(text),
            ..
        } => Json(ExtractResult::success(text)).into_response(),
        ExtractResult {
            error: Some(error), ..
        } => error_response(StatusCode::BAD_REQUEST, error),
        _ => error_response(StatusCode::BAD_REQUEST, UNREADABLE),
    }
}

fn is_multipart_content_type(content_type: &str) -> bool {
    let Some(prefix) = content_type.get(.."multipart/form-data".len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("multipart/form-data") {
        return false;
    }
    content_type
        .as_bytes()
        .get(prefix.len())
        .is_none_or(|next| !next.is_ascii_alphanumeric() && *next != b'_')
}

fn body_limit_error(error: &axum::Error) -> bool {
    Error::source(error).is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
}

fn multipart_limit_error(error: &multer::Error) -> bool {
    matches!(
        error,
        multer::Error::FieldSizeExceeded { .. } | multer::Error::StreamSizeExceeded { .. }
    )
}

fn error_response(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({"error": error.into()}))).into_response()
}

fn extension_of(filename: &str) -> String {
    filename
        .rfind('.')
        .filter(|position| *position > 0)
        .map_or_else(String::new, |position| {
            filename[position..].to_ascii_lowercase()
        })
}

fn upload_error(filename: &str, size: usize) -> Option<&'static str> {
    match extension_of(filename).as_str() {
        ".doc" => Some(
            "Old Word .doc files can't be read reliably. Save it as .docx or PDF, or paste the text.",
        ),
        ".rtf" => Some("RTF isn't supported. Save it as .docx or PDF, or paste the text."),
        ".odt" => {
            Some("OpenDocument .odt isn't supported. Save it as .docx or PDF, or paste the text.")
        }
        ".pages" => {
            Some("Apple Pages files aren't supported. Export to PDF or Word, or paste the text.")
        }
        ".pdf" | ".docx" | ".md" | ".markdown" | ".txt" => {
            if size == 0 {
                Some("That file is empty. Choose the job description itself.")
            } else if size > MAX_FILE_BYTES {
                Some(TOO_LARGE)
            } else {
                None
            }
        }
        _ => Some("Choose a PDF, Word (.docx), Markdown or text file, or paste the text."),
    }
}

fn extract_text(bytes: &[u8]) -> ExtractResult {
    if bytes.len() > MAX_TEXT_FILE_BYTES {
        return ExtractResult::failure(TEXT_FILE_TOO_LARGE);
    }
    let Ok(mut text) = std::str::from_utf8(bytes).map(str::to_owned) else {
        return ExtractResult::failure(
            "That file isn't UTF-8 text. Save it as UTF-8, or paste the posting text instead.",
        );
    };
    if text.contains('\0') {
        return ExtractResult::failure(
            "That file looks like binary data, not text. Paste the posting text instead.",
        );
    }
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    let control_count = text
        .chars()
        .filter(|character| is_stray_control(*character))
        .count();
    let text_chars = js_len(&text);
    if control_count > 0 && control_count > 8usize.max(text_chars / 100) {
        return ExtractResult::failure(
            "That file looks like binary data, not text. Paste the posting text instead.",
        );
    }
    text.retain(|character| !is_stray_control(character));
    finish(&text, "That file is empty. Paste the posting text instead.")
}

fn is_stray_control(character: char) -> bool {
    matches!(character as u32, 0x1..=0x8 | 0xb | 0xe..=0x1f | 0x7f)
}

fn finish(raw: &str, empty_message: &'static str) -> ExtractResult {
    let text = tidy(raw);
    if text.is_empty() {
        return ExtractResult::failure(empty_message);
    }
    if js_len(&text) > MAX_JD_CHARS {
        return ExtractResult::failure(TOO_LONG);
    }
    ExtractResult::success(text)
}

fn tidy(raw: &str) -> String {
    let line_endings = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut normalized = String::with_capacity(line_endings.len());
    for character in line_endings.chars() {
        if character == '\u{c}' {
            normalized.push_str("\n\n");
        } else if !matches!(character as u32, 0x0..=0x8 | 0xb | 0xe..=0x1f | 0x7f) {
            normalized.push(character);
        }
    }

    let mut trailing_spaces_removed = String::with_capacity(normalized.len());
    let chars: Vec<char> = normalized.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        if matches!(chars[at], ' ' | '\t') {
            let start = at;
            while at < chars.len() && matches!(chars[at], ' ' | '\t') {
                at += 1;
            }
            if at >= chars.len() || chars[at] != '\n' {
                trailing_spaces_removed.extend(chars[start..at].iter());
            }
        } else {
            trailing_spaces_removed.push(chars[at]);
            at += 1;
        }
    }

    let mut compact = String::with_capacity(trailing_spaces_removed.len());
    let mut newline_run = 0;
    for character in trailing_spaces_removed.chars() {
        if character == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                compact.push(character);
            }
        } else {
            newline_run = 0;
            compact.push(character);
        }
    }
    let start = compact
        .char_indices()
        .find_map(|(index, character)| (!is_js_whitespace(character)).then_some(index))
        .unwrap_or(compact.len());
    let end = compact
        .char_indices()
        .rev()
        .find_map(|(index, character)| {
            (!is_js_whitespace(character)).then_some(index + character.len_utf8())
        })
        .unwrap_or(start);
    compact[start..end].to_owned()
}

fn is_js_whitespace(character: char) -> bool {
    matches!(
        character as u32,
        0x0009..=0x000d
            | 0x0020
            | 0x00a0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028..=0x2029
            | 0x202f
            | 0x205f
            | 0x3000
            | 0xfeff
    )
}

fn js_len(value: &str) -> usize {
    value.encode_utf16().count()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZipFailure {
    NotZip,
    Missing,
    Encrypted,
    TooLarge,
    Unsupported,
    Corrupt,
}

fn extract_docx(bytes: &[u8]) -> ExtractResult {
    let xml_bytes = match read_zip_entry(bytes, "word/document.xml", MAX_DOCX_XML_BYTES) {
        Ok(bytes) => bytes,
        Err(ZipFailure::NotZip) => return ExtractResult::failure(DOCX_NOT_ZIP),
        Err(ZipFailure::Missing) => return ExtractResult::failure(DOCX_MISSING),
        Err(ZipFailure::Encrypted) => return ExtractResult::failure(DOCX_ENCRYPTED),
        Err(ZipFailure::TooLarge) => return ExtractResult::failure(TOO_LONG),
        Err(ZipFailure::Unsupported) => return ExtractResult::failure(DOCX_UNSUPPORTED),
        Err(ZipFailure::Corrupt) => return ExtractResult::failure(DOCX_CORRUPT),
    };
    let xml = decode_xml(&xml_bytes);
    if other_word_prefix(&xml) {
        return ExtractResult::failure(DOCX_UNSUPPORTED);
    }
    let Some(text) = docx_xml_to_text(&xml, MAX_JD_CHARS * 2) else {
        return ExtractResult::failure(TOO_LONG);
    };
    finish(&text, DOCX_EMPTY)
}

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn directory_fits(bytes: &[u8], at: usize) -> bool {
    let Some(total) = read_u16(bytes, at + 10).map(usize::from) else {
        return false;
    };
    let Some(start) = read_u32(bytes, at + 16).map(u64::from) else {
        return false;
    };
    let Some(size) = read_u32(bytes, at + 12).map(u64::from) else {
        return false;
    };
    let Some(end) = start.checked_add(size) else {
        return false;
    };
    if total == 0 || total > MAX_ZIP_ENTRIES || end > at as u64 {
        return false;
    }
    let mut position = start;
    for _ in 0..total {
        let Some(record_start) = usize::try_from(position).ok() else {
            return false;
        };
        if position + 46 > end || read_u32(bytes, record_start) != Some(0x0201_4b50) {
            return false;
        }
        let Some(name_len) = read_u16(bytes, record_start + 28).map(u64::from) else {
            return false;
        };
        let Some(extra_len) = read_u16(bytes, record_start + 30).map(u64::from) else {
            return false;
        };
        let Some(comment_len) = read_u16(bytes, record_start + 32).map(u64::from) else {
            return false;
        };
        let Some(next) = position
            .checked_add(46)
            .and_then(|value| value.checked_add(name_len))
            .and_then(|value| value.checked_add(extra_len))
            .and_then(|value| value.checked_add(comment_len))
        else {
            return false;
        };
        if next > end {
            return false;
        }
        position = next;
    }
    position == end
}

fn read_zip_entry(bytes: &[u8], wanted: &str, max_bytes: usize) -> Result<Vec<u8>, ZipFailure> {
    if bytes.len() < 22 {
        return Err(ZipFailure::NotZip);
    }
    const EOCD: u32 = 0x0605_4b50;
    const CEN: u32 = 0x0201_4b50;
    const LOC: u32 = 0x0403_4b50;
    let floor = bytes.len().saturating_sub(22 + 0xffff);
    let mut at = bytes.len() - 22;
    let mut candidate = None;
    let mut chosen = None;
    loop {
        if read_u32(bytes, at) == Some(EOCD)
            && read_u16(bytes, at + 20)
                .and_then(|comment| at.checked_add(22 + usize::from(comment)))
                .is_some_and(|end| end <= bytes.len())
        {
            candidate.get_or_insert(at);
            if directory_fits(bytes, at) {
                chosen = Some(at);
                break;
            }
        }
        if at == floor {
            break;
        }
        at -= 1;
    }
    let eocd = chosen.or(candidate).ok_or(ZipFailure::NotZip)?;

    let disk = read_u16(bytes, eocd + 4).ok_or(ZipFailure::Corrupt)?;
    let central_disk = read_u16(bytes, eocd + 6).ok_or(ZipFailure::Corrupt)?;
    let disk_count = read_u16(bytes, eocd + 8).ok_or(ZipFailure::Corrupt)?;
    let total = read_u16(bytes, eocd + 10).ok_or(ZipFailure::Corrupt)?;
    let dir_size = read_u32(bytes, eocd + 12).ok_or(ZipFailure::Corrupt)?;
    let dir_start = read_u32(bytes, eocd + 16).ok_or(ZipFailure::Corrupt)?;
    if disk != 0 || central_disk != 0 || disk_count != total {
        return Err(ZipFailure::Unsupported);
    }
    if total == u16::MAX || dir_start == u32::MAX || dir_size == u32::MAX {
        return Err(ZipFailure::Unsupported);
    }
    if usize::from(total) > MAX_ZIP_ENTRIES {
        return Err(ZipFailure::Unsupported);
    }
    let dir_end = u64::from(dir_start) + u64::from(dir_size);
    if dir_end > eocd as u64 {
        return Err(ZipFailure::Corrupt);
    }

    let mut found: Option<(u16, u16, u32, u32, u32, u32)> = None;
    let mut position = u64::from(dir_start);
    for _ in 0..total {
        let record = usize::try_from(position).map_err(|_| ZipFailure::Corrupt)?;
        if position + 46 > dir_end || read_u32(bytes, record) != Some(CEN) {
            return Err(ZipFailure::Corrupt);
        }
        let name_len = usize::from(read_u16(bytes, record + 28).ok_or(ZipFailure::Corrupt)?);
        let extra_len = usize::from(read_u16(bytes, record + 30).ok_or(ZipFailure::Corrupt)?);
        let comment_len = usize::from(read_u16(bytes, record + 32).ok_or(ZipFailure::Corrupt)?);
        let next = record
            .checked_add(46)
            .and_then(|value| value.checked_add(name_len))
            .and_then(|value| value.checked_add(extra_len))
            .and_then(|value| value.checked_add(comment_len))
            .ok_or(ZipFailure::Corrupt)?;
        if next as u64 > dir_end {
            return Err(ZipFailure::Corrupt);
        }
        let name = String::from_utf8_lossy(
            bytes
                .get(record + 46..record + 46 + name_len)
                .ok_or(ZipFailure::Corrupt)?,
        );
        if name == wanted {
            if found.is_some() {
                return Err(ZipFailure::Corrupt);
            }
            found = Some((
                read_u16(bytes, record + 8).ok_or(ZipFailure::Corrupt)?,
                read_u16(bytes, record + 10).ok_or(ZipFailure::Corrupt)?,
                read_u32(bytes, record + 16).ok_or(ZipFailure::Corrupt)?,
                read_u32(bytes, record + 20).ok_or(ZipFailure::Corrupt)?,
                read_u32(bytes, record + 24).ok_or(ZipFailure::Corrupt)?,
                read_u32(bytes, record + 42).ok_or(ZipFailure::Corrupt)?,
            ));
        }
        position = next as u64;
    }
    if position != dir_end {
        return Err(ZipFailure::Corrupt);
    }
    let Some((flags, method, expected_crc, compressed_size, uncompressed_size, local_offset)) =
        found
    else {
        return if total == u16::MAX || dir_start == u32::MAX || dir_size == u32::MAX {
            Err(ZipFailure::Unsupported)
        } else {
            Err(ZipFailure::Missing)
        };
    };
    if flags & 1 != 0 {
        return Err(ZipFailure::Encrypted);
    }
    if compressed_size == u32::MAX || uncompressed_size == u32::MAX || local_offset == u32::MAX {
        return Err(ZipFailure::Unsupported);
    }
    if method != 0 && method != 8 {
        return Err(ZipFailure::Unsupported);
    }
    let declared_size = usize::try_from(uncompressed_size).map_err(|_| ZipFailure::TooLarge)?;
    if declared_size > max_bytes {
        return Err(ZipFailure::TooLarge);
    }

    let local = usize::try_from(local_offset).map_err(|_| ZipFailure::Corrupt)?;
    if local
        .checked_add(30)
        .is_none_or(|end| end as u64 > u64::from(dir_start))
        || read_u32(bytes, local) != Some(LOC)
    {
        return Err(ZipFailure::Corrupt);
    }
    let local_name_len = usize::from(read_u16(bytes, local + 26).ok_or(ZipFailure::Corrupt)?);
    let local_extra_len = usize::from(read_u16(bytes, local + 28).ok_or(ZipFailure::Corrupt)?);
    let data_start = local
        .checked_add(30)
        .and_then(|value| value.checked_add(local_name_len))
        .and_then(|value| value.checked_add(local_extra_len))
        .ok_or(ZipFailure::Corrupt)?;
    let local_name = bytes
        .get(local + 30..local + 30 + local_name_len)
        .ok_or(ZipFailure::Corrupt)?;
    if String::from_utf8_lossy(local_name) != wanted || read_u16(bytes, local + 8) != Some(method) {
        return Err(ZipFailure::Corrupt);
    }
    let data_end = data_start
        .checked_add(usize::try_from(compressed_size).map_err(|_| ZipFailure::Corrupt)?)
        .ok_or(ZipFailure::Corrupt)?;
    if data_end as u64 > u64::from(dir_start) {
        return Err(ZipFailure::Corrupt);
    }
    let compressed = bytes.get(data_start..data_end).ok_or(ZipFailure::Corrupt)?;
    let mut data = Vec::with_capacity(declared_size.min(max_bytes));
    if method == 0 {
        if compressed.len() != declared_size {
            return Err(ZipFailure::Corrupt);
        }
        data.extend_from_slice(compressed);
    } else {
        let decoder = DeflateDecoder::new(compressed);
        let inflate_limit = declared_size.min(max_bytes) as u64;
        let mut bounded = decoder.take(inflate_limit + 1);
        bounded
            .read_to_end(&mut data)
            .map_err(|_| ZipFailure::Corrupt)?;
        if data.len() > declared_size {
            return Err(ZipFailure::Corrupt);
        }
        if data.len() > max_bytes {
            return Err(ZipFailure::TooLarge);
        }
        if data.len() != declared_size {
            return Err(ZipFailure::Corrupt);
        }
    }
    if crc32fast::hash(&data) != expected_crc {
        return Err(ZipFailure::Corrupt);
    }
    Ok(data)
}

fn decode_xml(bytes: &[u8]) -> String {
    let le = bytes.starts_with(&[0xff, 0xfe])
        || bytes
            .get(..4)
            .is_some_and(|prefix| prefix == [0x3c, 0x00, 0x3f, 0x00]);
    let be = bytes.starts_with(&[0xfe, 0xff])
        || bytes
            .get(..4)
            .is_some_and(|prefix| prefix == [0x00, 0x3c, 0x00, 0x3f]);
    if !le && !be {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let bom = usize::from(bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff])) * 2;
    let end = bytes.len() - ((bytes.len() - bom) % 2);
    let units: Vec<u16> = bytes[bom..end]
        .chunks_exact(2)
        .map(|pair| {
            if le {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    char::decode_utf16(units)
        .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn is_xml_char(value: u32) -> bool {
    matches!(value, 0x9 | 0xa | 0xd | 0x20..=0xd7ff | 0xe000..=0xfffd | 0x10000..=0x10ffff)
}

fn decode_xml_entities(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut at = 0;
    while let Some(relative) = value[at..].find('&') {
        let amp = at + relative;
        output.push_str(&value[at..amp]);
        let Some(relative_end) = value[amp + 1..].find(';') else {
            output.push_str(&value[amp..]);
            return output;
        };
        let end = amp + 1 + relative_end;
        let entity = &value[amp + 1..end];
        let decoded = match entity {
            "lt" => Some("<".to_owned()),
            "gt" => Some(">".to_owned()),
            "quot" => Some("\"".to_owned()),
            "apos" => Some("'".to_owned()),
            "amp" => Some("&".to_owned()),
            _ if is_numeric_entity(entity) => Some(
                parse_numeric_entity(entity)
                    .and_then(char::from_u32)
                    .filter(|ch| is_xml_char(*ch as u32))
                    .map_or_else(String::new, |ch| ch.to_string()),
            ),
            _ => None,
        };
        if let Some(decoded) = decoded {
            output.push_str(&decoded);
            at = end + 1;
        } else {
            output.push_str(&value[amp..end + 1]);
            at = end + 1;
        }
    }
    output.push_str(&value[at..]);
    output
}

fn parse_numeric_entity(entity: &str) -> Option<u32> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) || hex.is_empty() {
            return None;
        }
        u32::from_str_radix(hex, 16).ok()
    } else if let Some(decimal) = entity.strip_prefix('#') {
        if !decimal.bytes().all(|byte| byte.is_ascii_digit()) || decimal.is_empty() {
            return None;
        }
        decimal.parse().ok()
    } else {
        None
    }
}

fn is_numeric_entity(entity: &str) -> bool {
    let digits = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
        .map(|digits| (digits, true))
        .or_else(|| entity.strip_prefix('#').map(|digits| (digits, false)));
    digits.is_some_and(|(digits, hex)| {
        !digits.is_empty()
            && digits.bytes().all(|byte| {
                if hex {
                    byte.is_ascii_hexdigit()
                } else {
                    byte.is_ascii_digit()
                }
            })
    })
}

fn word_namespace() -> &'static str {
    "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
}

fn other_word_prefix(xml: &str) -> bool {
    static MARKUP: OnceLock<Regex> = OnceLock::new();
    let markup = MARKUP.get_or_init(|| {
        Regex::new(r#"(?s)(<!--|<!\[CDATA\[)|(<[^ \t\r\n<>!?/"'=][^ \t\r\n<>/"'=]*)"#)
            .expect("valid XML markup regex")
    });
    let mut cursor = 0;
    while let Some(captures) = markup.captures_at(xml, cursor) {
        let whole = captures.get(0).expect("regex capture");
        cursor = whole.end();
        if let Some(skip) = captures.get(1) {
            let terminator = if skip.as_str() == "<!--" {
                "-->"
            } else {
                "]]>"
            };
            let Some(end) = xml[cursor..].find(terminator) else {
                return false;
            };
            cursor += end + terminator.len();
            continue;
        }
        let Some(start_tag) = captures.get(2) else {
            continue;
        };
        let mut attr_at = start_tag.end();
        while let Some((name, value, next)) = read_xml_attribute(xml, attr_at) {
            attr_at = next;
            let prefix = if name == "xmlns" {
                Some("")
            } else {
                name.strip_prefix("xmlns:")
            };
            if let Some(prefix) = prefix {
                let namespace = decode_xml_entities(value);
                if prefix != "w"
                    && (namespace == word_namespace()
                        || namespace == "http://purl.oclc.org/ooxml/wordprocessingml/main")
                {
                    return true;
                }
            }
        }
    }
    false
}

fn read_xml_attribute(xml: &str, mut at: usize) -> Option<(&str, &str, usize)> {
    let bytes = xml.as_bytes();
    while bytes
        .get(at)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        at += 1;
    }
    if bytes.get(at).is_none_or(|byte| matches!(byte, b'/' | b'>')) {
        return None;
    }
    let name_start = at;
    while bytes.get(at).is_some_and(|byte| {
        !matches!(
            byte,
            b' ' | b'\t' | b'\r' | b'\n' | b'=' | b'/' | b'>' | b'"' | b'\''
        )
    }) {
        at += 1;
    }
    if at == name_start {
        return None;
    }
    let name_end = at;
    while bytes
        .get(at)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        at += 1;
    }
    if bytes.get(at) != Some(&b'=') {
        return None;
    }
    at += 1;
    while bytes
        .get(at)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        at += 1;
    }
    let quote = *bytes.get(at)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    at += 1;
    let value_start = at;
    while bytes.get(at).is_some_and(|byte| *byte != quote) {
        at += 1;
    }
    if bytes.get(at) != Some(&quote) {
        return None;
    }
    Some((&xml[name_start..name_end], &xml[value_start..at], at + 1))
}

enum RunRead {
    End,
    Text(String, usize),
    Markup(usize),
}

fn read_run(source: &str, from: usize) -> RunRead {
    let mut text = String::new();
    let mut at = from;
    loop {
        let Some(relative_lt) = source[at..].find('<') else {
            return RunRead::End;
        };
        let lt = at + relative_lt;
        text.push_str(&decode_xml_entities(&source[at..lt]));
        if source[lt..].starts_with("<![CDATA[") {
            let Some(relative_end) = source[lt + 9..].find("]]>") else {
                return RunRead::End;
            };
            let end = lt + 9 + relative_end;
            text.push_str(&source[lt + 9..end]);
            at = end + 3;
        } else if source[lt..].starts_with("<!--") {
            let Some(relative_end) = source[lt + 4..].find("-->") else {
                return RunRead::End;
            };
            at = lt + 4 + relative_end + 3;
        } else if let Some(end) = run_close_end(source, lt) {
            return RunRead::Text(text, end);
        } else {
            return RunRead::Markup(lt);
        }
    }
}

fn run_close_end(source: &str, at: usize) -> Option<usize> {
    let rest = source.get(at..)?.strip_prefix("</w:t")?;
    let mut position = at + "</w:t".len();
    for byte in rest.bytes() {
        if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
            position += 1;
        } else if byte == b'>' {
            return Some(position + 1);
        } else {
            return None;
        }
    }
    None
}

fn docx_xml_to_text(xml: &str, max_chars: usize) -> Option<String> {
    static TOKENS: OnceLock<Regex> = OnceLock::new();
    let token = TOKENS.get_or_init(|| {
        Regex::new(r"(?s)(<!--|<!\[CDATA\[)|(<w:t)(?:[ \t\r\n]([^<>]*))?>|<w:(tab|br|cr)\b[^<>]*>|</w:(p|tc|tr)[ \t\r\n]*>|<(\/?)((?:w:tabs|mc:Fallback))\b([^<>]*)>")
            .expect("valid WordprocessingML token regex")
    });
    let mut output = String::new();
    let mut cursor = 0;
    let mut tab_stops = 0usize;
    let mut fallback = 0usize;
    let mut paragraph_end = false;
    while let Some(captures) = token.captures_at(xml, cursor) {
        let whole = captures.get(0).expect("regex capture");
        cursor = whole.end();
        if let Some(skip) = captures.get(1) {
            let terminator = if skip.as_str() == "<!--" {
                "-->"
            } else {
                "]]>"
            };
            let Some(relative_end) = xml[cursor..].find(terminator) else {
                break;
            };
            cursor += relative_end + terminator.len();
            continue;
        }

        let mut run_text = None;
        if captures.get(2).is_some() {
            let attributes = captures.get(3).map_or("", |value| value.as_str());
            if attributes.ends_with('/') {
                continue;
            }
            match read_run(xml, cursor) {
                RunRead::End => break,
                RunRead::Text(text, next) => {
                    run_text = Some(text);
                    cursor = next;
                }
                RunRead::Markup(next) => cursor = next,
            }
        }

        let container = captures.get(7).map(|value| value.as_str());
        if let Some(container) = container {
            let attributes = captures.get(8).map_or("", |value| value.as_str());
            if !attributes.ends_with('/') {
                if captures.get(6).is_some_and(|slash| slash.as_str() == "/") {
                    if container == "w:tabs" {
                        tab_stops = tab_stops.saturating_sub(1);
                    } else {
                        fallback = fallback.saturating_sub(1);
                    }
                } else if container == "w:tabs" {
                    tab_stops = tab_stops.saturating_add(1);
                } else {
                    fallback = fallback.saturating_add(1);
                }
            }
            continue;
        }
        if fallback > 0 {
            continue;
        }
        let inline = captures.get(4).map(|value| value.as_str());
        if inline == Some("tab") && tab_stops > 0 {
            continue;
        }
        let close = captures.get(5).map(|value| value.as_str());
        if paragraph_end && !matches!(close, Some("tc" | "tr")) {
            output.push('\n');
        }
        paragraph_end = close == Some("p");
        if paragraph_end {
            if js_len(&output) > max_chars {
                return None;
            }
            continue;
        }
        if let Some(run_text) = run_text {
            output.push_str(&run_text);
        } else {
            output.push_str(match inline.or(close) {
                Some("tab" | "tc") => "\t",
                Some("br" | "cr" | "tr") => "\n",
                _ => "",
            });
        }
        if js_len(&output) > max_chars {
            return None;
        }
    }
    if paragraph_end {
        output.push('\n');
    }
    Some(tidy(&output))
}

async fn extract_pdf_child(bytes: &[u8], state: &AppState) -> Result<String, &'static str> {
    let executable = match state
        .jd_pdf_worker_executable
        .clone()
        .or_else(|| std::env::current_exe().ok())
    {
        Some(executable) => executable,
        None => return Err(PDF_UNAVAILABLE),
    };
    let output = run_pdf_child(&executable, bytes, PDF_TIMEOUT).await?;
    let answer: ExtractResult = serde_json::from_slice(&output.stdout).map_err(|_| PDF_INVALID)?;
    if !output.status.success() {
        return if output.stdout.len() > MAX_PDF_WORKER_OUTPUT_BYTES {
            Err(TOO_LONG)
        } else {
            Err(PDF_INVALID)
        };
    }
    if answer.ok {
        let text = answer.text.ok_or(PDF_INVALID)?;
        let finished = finish(&text, PDF_NO_TEXT);
        return if let Some(text) = finished.text {
            Ok(text)
        } else {
            Err(PDF_NO_TEXT)
        };
    }
    let Some(error) = answer.error else {
        return Err(PDF_INVALID);
    };
    if is_known_pdf_error(&error) {
        Err(match error.as_str() {
            PDF_TOO_MANY_PAGES => PDF_TOO_MANY_PAGES,
            TOO_LONG => TOO_LONG,
            PDF_NO_TEXT => PDF_NO_TEXT,
            PDF_PASSWORD => PDF_PASSWORD,
            PDF_INVALID => PDF_INVALID,
            PDF_UNAVAILABLE => PDF_UNAVAILABLE,
            _ => PDF_INVALID,
        })
    } else {
        Err(PDF_INVALID)
    }
}

/// Extract PDF text for CV ingestion using the same bounded worker as job
/// description uploads, with the CV route's own text limit and error wording.
pub(crate) async fn extract_pdf_for_cv(
    bytes: &[u8],
    state: &AppState,
) -> Result<String, &'static str> {
    const CV_TOO_LONG: &str = "That CV contains too much text. Upload a shorter CV.";
    const CV_TOO_MANY_PAGES: &str = "That PDF has more than 30 pages. Upload only your CV pages.";
    const CV_NO_TEXT: &str = "That PDF has no readable text (it may be scanned). Upload the TeX source or paste the CV text instead.";
    const CV_PASSWORD: &str =
        "That PDF is password protected. Upload an unlocked copy or the TeX source.";
    const CV_INVALID: &str = "That PDF could not be read. Upload a valid PDF or the TeX source.";
    const MAX_CV_CHARS: usize = 60_000;

    let text = extract_pdf_child(bytes, state)
        .await
        .map_err(|error| match error {
            PDF_TOO_MANY_PAGES => CV_TOO_MANY_PAGES,
            TOO_LONG => CV_TOO_LONG,
            PDF_NO_TEXT => CV_NO_TEXT,
            PDF_PASSWORD => CV_PASSWORD,
            _ => CV_INVALID,
        })?;
    if js_len(&text) > MAX_CV_CHARS {
        return Err(CV_TOO_LONG);
    }
    Ok(text)
}

fn is_known_pdf_error(error: &str) -> bool {
    matches!(
        error,
        PDF_TOO_MANY_PAGES | TOO_LONG | PDF_NO_TEXT | PDF_PASSWORD | PDF_INVALID | PDF_UNAVAILABLE
    )
}

async fn run_pdf_child(
    executable: &std::path::Path,
    bytes: &[u8],
    time_limit: Duration,
) -> Result<std::process::Output, &'static str> {
    let mut command = Command::new(executable);
    command
        .arg("--career-ops-jd-pdf-worker")
        .env_clear()
        .env("TOKIO_WORKER_THREADS", "1")
        .env("RAYON_NUM_THREADS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    set_pdf_child_memory_limit(&mut command);
    #[cfg(windows)]
    let job = WindowsPdfJob::new().map_err(|_| PDF_INVALID)?;
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            PDF_UNAVAILABLE
        } else {
            PDF_INVALID
        }
    })?;
    #[cfg(windows)]
    if job.assign(child.raw_handle().ok_or(PDF_INVALID)?).is_err() {
        let _ = child.start_kill();
        return Err(PDF_INVALID);
    }
    let result = timeout(time_limit, async move {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("missing PDF worker stdin"))
            .map_err(PdfChildError::Io)?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("missing PDF worker stdout"))
            .map_err(PdfChildError::Io)?;
        let write_stdin = async move {
            let mut stdin = stdin;
            stdin.write_all(bytes).await.map_err(PdfChildError::Io)?;
            Ok::<(), PdfChildError>(())
        };
        let read_stdout = async move {
            let mut stdout = stdout.take(MAX_PDF_WORKER_OUTPUT_BYTES as u64 + 1);
            let mut bytes = Vec::with_capacity(MAX_PDF_WORKER_OUTPUT_BYTES + 1);
            stdout
                .read_to_end(&mut bytes)
                .await
                .map_err(PdfChildError::Io)?;
            if bytes.len() > MAX_PDF_WORKER_OUTPUT_BYTES {
                return Err(PdfChildError::OutputTooLarge);
            }
            let status = child.wait().await.map_err(PdfChildError::Io)?;
            Ok::<_, PdfChildError>(std::process::Output {
                status,
                stdout: bytes,
                stderr: Vec::new(),
            })
        };
        tokio::try_join!(write_stdin, read_stdout).map(|(_, output)| output)
    })
    .await;
    #[cfg(windows)]
    drop(job);
    match result {
        Err(_) => Err(PDF_TIMEOUT_ERROR),
        Ok(Err(PdfChildError::OutputTooLarge)) => Err(TOO_LONG),
        Ok(Err(PdfChildError::Io(_error))) => Err(PDF_INVALID),
        Ok(Ok(output)) => Ok(output),
    }
}

#[derive(Debug)]
enum PdfChildError {
    OutputTooLarge,
    Io(std::io::Error),
}

#[cfg(unix)]
fn set_pdf_child_memory_limit(command: &mut Command) {
    use std::{io, os::unix::process::CommandExt};

    unsafe {
        command.as_std_mut().pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: PDF_MEMORY_BYTES as libc::rlim_t,
                rlim_max: PDF_MEMORY_BYTES as libc::rlim_t,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &limit) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
struct WindowsPdfJob(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
// Kernel job handles remain valid when moved between threads; ownership is
// unique and CloseHandle still runs once when the guard is dropped.
unsafe impl Send for WindowsPdfJob {}

#[cfg(windows)]
impl WindowsPdfJob {
    fn new() -> std::io::Result<Self> {
        use std::{io, mem::size_of, ptr::null};
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectExtendedLimitInformation, SetInformationJobObject,
            },
        };

        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut information = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        information.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        information.ProcessMemoryLimit = PDF_MEMORY_BYTES as usize;
        let result = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&information as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if result == 0 {
            unsafe { CloseHandle(handle) };
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    fn assign(&self, process: windows_sys::Win32::Foundation::HANDLE) -> std::io::Result<()> {
        use std::io;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        if unsafe { AssignProcessToJobObject(self.0, process) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsPdfJob {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

fn run_pdf_core(bytes: &[u8]) -> Result<String, &'static str> {
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut document = lopdf::Document::load_mem(bytes).map_err(|_| PDF_INVALID)?;
        if document.is_encrypted() && document.decrypt("").is_err() {
            return Err(PDF_PASSWORD);
        }
        let pages = document.get_pages();
        if pages.len() > MAX_PDF_PAGES {
            return Err(PDF_TOO_MANY_PAGES);
        }
        if pages.is_empty() {
            return Err(PDF_NO_TEXT);
        }
        let mut output = LimitedText::new(PDF_RAW_TEXT_CHARS);
        for page in pages.keys().copied() {
            let page_result = {
                let mut plain_text = pdf_extract::PlainTextOutput::new(&mut output);
                pdf_extract::output_doc_page(&document, &mut plain_text, page)
            };
            if output.exceeded {
                return Err(TOO_LONG);
            }
            page_result.map_err(|_| PDF_INVALID)?;
            if !fmt::Write::write_str(&mut output, "\n\n").is_ok() || output.exceeded {
                return Err(TOO_LONG);
            }
        }
        if output.text.trim().is_empty() {
            return Err(PDF_NO_TEXT);
        }
        Ok(tidy(&output.text))
    }));
    match parsed {
        Ok(result) => result,
        Err(_) => Err(PDF_INVALID),
    }
}

struct LimitedText {
    text: String,
    chars: usize,
    max_chars: usize,
    exceeded: bool,
}

impl LimitedText {
    fn new(max_chars: usize) -> Self {
        Self {
            text: String::new(),
            chars: 0,
            max_chars,
            exceeded: false,
        }
    }
}

impl fmt::Write for LimitedText {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let chars = js_len(value);
        if self.chars.saturating_add(chars) > self.max_chars {
            self.exceeded = true;
            return Err(fmt::Error);
        }
        self.chars += chars;
        self.text.push_str(value);
        Ok(())
    }
}

impl pdf_extract::ConvertToFmt for &mut LimitedText {
    type Writer = Self;

    fn convert(self) -> Self::Writer {
        self
    }
}

fn pdf_worker_result(bytes: &[u8]) -> ExtractResult {
    match run_pdf_core(bytes) {
        Ok(text) => finish(&text, PDF_NO_TEXT),
        Err(error) => ExtractResult::failure(error),
    }
}

pub(crate) fn run_pdf_worker() -> Result<(), Box<dyn Error>> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let result = if bytes.len() > MAX_FILE_BYTES {
        ExtractResult::failure(PDF_INVALID)
    } else {
        pdf_worker_result(&bytes)
    };
    serde_json::to_writer(std::io::stdout().lock(), &result)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::DeflateEncoder};
    use std::io::Write;

    #[test]
    fn ac_090_text_limits_and_normalization() {
        assert_eq!(js_len("A😀"), 3);
        assert_eq!(
            tidy("\u{feff}Alpha  \r\n\r\n\r\nBeta\u{c}End\u{7f}"),
            "Alpha\n\nBeta\n\nEnd"
        );
        let exact = "A".repeat(MAX_JD_CHARS);
        assert!(finish(&exact, "empty").ok);
        assert_eq!(
            finish(&(exact + "A"), "empty").error.as_deref(),
            Some(TOO_LONG)
        );
    }

    #[test]
    fn ac_091_rejects_hostile_zip_and_xml_inputs() {
        assert_eq!(
            read_zip_entry(b"not a zip", "word/document.xml", MAX_DOCX_XML_BYTES),
            Err(ZipFailure::NotZip)
        );
        let xml = b"<w:p><w:r><w:t>Extracted DOCX text</w:t></w:r></w:p>";
        assert_eq!(
            read_zip_entry(
                &test_zip(&[("word/document.xml", xml)], false),
                "word/document.xml",
                MAX_DOCX_XML_BYTES
            )
            .unwrap(),
            xml
        );
        assert_eq!(
            read_zip_entry(
                &test_zip(&[("word/document.xml", xml)], true),
                "word/document.xml",
                MAX_DOCX_XML_BYTES
            )
            .unwrap(),
            xml
        );
        assert_eq!(
            read_zip_entry(
                &test_zip(&[("other.xml", xml)], false),
                "word/document.xml",
                MAX_DOCX_XML_BYTES
            ),
            Err(ZipFailure::Missing)
        );
        assert_eq!(
            read_zip_entry(
                &test_zip(
                    &[("word/document.xml", xml), ("word/document.xml", xml)],
                    false
                ),
                "word/document.xml",
                MAX_DOCX_XML_BYTES
            ),
            Err(ZipFailure::Corrupt)
        );
        let mut encrypted = test_zip(&[("word/document.xml", xml)], false);
        let central = read_u32(&encrypted, encrypted.len() - 6).unwrap() as usize;
        encrypted[central + 8] = 1;
        assert_eq!(
            read_zip_entry(&encrypted, "word/document.xml", MAX_DOCX_XML_BYTES),
            Err(ZipFailure::Encrypted)
        );
        let mut bad_crc = test_zip(&[("word/document.xml", xml)], false);
        let central = read_u32(&bad_crc, bad_crc.len() - 6).unwrap() as usize;
        bad_crc[central + 16] ^= 1;
        assert_eq!(
            read_zip_entry(&bad_crc, "word/document.xml", MAX_DOCX_XML_BYTES),
            Err(ZipFailure::Corrupt)
        );
        let mut unsupported_method = test_zip(&[("word/document.xml", xml)], false);
        let central = read_u32(&unsupported_method, unsupported_method.len() - 6).unwrap() as usize;
        unsupported_method[central + 10..central + 12].copy_from_slice(&12u16.to_le_bytes());
        unsupported_method[8..10].copy_from_slice(&12u16.to_le_bytes());
        assert_eq!(
            read_zip_entry(&unsupported_method, "word/document.xml", MAX_DOCX_XML_BYTES),
            Err(ZipFailure::Unsupported)
        );
        let mut zip64 = test_zip(&[("word/document.xml", xml)], false);
        let central = read_u32(&zip64, zip64.len() - 6).unwrap() as usize;
        zip64[central + 24..central + 28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            read_zip_entry(&zip64, "word/document.xml", MAX_DOCX_XML_BYTES),
            Err(ZipFailure::Unsupported)
        );
        let bomb_bytes = vec![b'A'; MAX_DOCX_XML_BYTES + 1_000];
        let mut bomb = test_zip(&[("word/document.xml", &bomb_bytes)], true);
        let central = read_u32(&bomb, bomb.len() - 6).unwrap() as usize;
        bomb[central + 24..central + 28].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(
            read_zip_entry(&bomb, "word/document.xml", MAX_DOCX_XML_BYTES),
            Err(ZipFailure::Corrupt)
        );
        let mut too_large = test_zip(&[("word/document.xml", xml)], false);
        let central = read_u32(&too_large, too_large.len() - 6).unwrap() as usize;
        too_large[central + 24..central + 28]
            .copy_from_slice(&((MAX_DOCX_XML_BYTES + 1) as u32).to_le_bytes());
        assert_eq!(
            read_zip_entry(&too_large, "word/document.xml", MAX_DOCX_XML_BYTES),
            Err(ZipFailure::TooLarge)
        );
        let many: Vec<(String, Vec<u8>)> = (0..=MAX_ZIP_ENTRIES)
            .map(|index| (format!("entry-{index}"), Vec::new()))
            .collect();
        let many_refs: Vec<(&str, &[u8])> = many
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect();
        assert_eq!(
            read_zip_entry(
                &test_zip(&many_refs, false),
                "word/document.xml",
                MAX_DOCX_XML_BYTES
            ),
            Err(ZipFailure::Unsupported)
        );
        assert_eq!(
            docx_xml_to_text(
                "<w:p><w:r><w:t>A&amp;lt;B &#x1F600; &#0; &#xZZ;</w:t></w:r></w:p>",
                100
            )
            .unwrap(),
            "A&lt;B 😀  &#xZZ;"
        );
        assert_eq!(
            docx_xml_to_text(
                "<w:p><w:r><w:t>visible</w:t><w:delText>hidden</w:delText></w:r></w:p>",
                100
            )
            .unwrap(),
            "visible"
        );
        let utf8_xml = "<?xml version='1.0'?><w:t>UTF-16 text</w:t>";
        let utf16_le: Vec<u8> = utf8_xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let utf16_be: Vec<u8> = utf8_xml.encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(decode_xml(&utf16_le), utf8_xml);
        assert_eq!(decode_xml(&utf16_be), utf8_xml);
        assert_eq!(decode_xml(&[0xff, 0xfe, 0x3c]), "");
        assert!(docx_xml_to_text("<w:t>123456</w:t>", 5).is_none());
        assert!(other_word_prefix(
            "<document xmlns:x=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:t>ignored</w:t>"
        ));
        assert!(!other_word_prefix(
            "<!-- <x xmlns=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"> --><w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">"
        ));
        assert_eq!(
            docx_xml_to_text("<w:p><w:r><w:t>Cell A</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Left</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Right</w:t></w:r></w:p></w:tc></w:tr></w:tbl>", 200).unwrap(),
            "Cell A\nLeft\tRight"
        );
    }

    #[test]
    fn ac_092_pdf_page_and_text_limits() {
        assert!(run_pdf_core(&test_pdf(1, "Senior Platform Engineer")).is_ok());
        assert_eq!(
            run_pdf_core(&test_pdf(31, "Posting")),
            Err(PDF_TOO_MANY_PAGES)
        );
        assert_eq!(run_pdf_core(&test_pdf(1, "")), Err(PDF_NO_TEXT));
        assert_eq!(
            pdf_worker_result(&test_pdf(1, &"x".repeat(210_000)))
                .error
                .as_deref(),
            Some(TOO_LONG)
        );
        assert_eq!(run_pdf_core(b"not a PDF"), Err(PDF_INVALID));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ac_092_pdf_child_timeout_returns_a_safe_refusal() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let script =
            std::env::temp_dir().join(format!("career-ops-jd-pdf-timeout-{}", std::process::id()));
        fs::write(&script, "#!/bin/sh\nwhile :; do :; done\n").unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&script, permissions).unwrap();
        let result = run_pdf_child(&script, b"bounded fixture", Duration::from_millis(40)).await;
        let _ = fs::remove_file(&script);
        assert_eq!(result, Err(PDF_TIMEOUT_ERROR));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ac_092_pdf_child_output_is_bounded() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let script =
            std::env::temp_dir().join(format!("career-ops-jd-pdf-output-{}", std::process::id()));
        let repeated = "a".repeat(8_192);
        fs::write(
            &script,
            format!("#!/bin/sh\nwhile :; do printf '{repeated}'; done\n"),
        )
        .unwrap();
        let mut permissions = fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&script, permissions).unwrap();
        let result = run_pdf_child(&script, b"bounded fixture", Duration::from_secs(2)).await;
        let _ = fs::remove_file(&script);
        assert_eq!(result.unwrap_err(), TOO_LONG);
    }

    fn test_pdf(page_count: usize, page_text: &str) -> Vec<u8> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            String::new(),
        ];
        let font = 3 + page_count * 2;
        let mut kids = Vec::new();
        for page in 0..page_count {
            let page_id = 3 + page * 2;
            let contents_id = page_id + 1;
            kids.push(format!("{page_id} 0 R"));
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {font} 0 R >> >> /Contents {contents_id} 0 R >>"
            ));
            let stream = format!("BT /F1 10 Tf 40 760 Td ({page_text}) Tj ET");
            objects.push(format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            ));
        }
        objects[1] = format!(
            "<< /Type /Pages /Kids [{}] /Count {page_count} >>",
            kids.join(" ")
        );
        objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned());

        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let xref = pdf.len();
        pdf.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF",
            objects.len() + 1
        ));
        pdf.into_bytes()
    }

    fn test_zip(entries: &[(&str, &[u8])], deflate: bool) -> Vec<u8> {
        let mut archive = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let name = name.as_bytes();
            let compressed = if deflate {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap()
            } else {
                data.to_vec()
            };
            let method = if deflate { 8u16 } else { 0u16 };
            let crc = crc32fast::hash(data);
            let local_offset = archive.len() as u32;
            archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            archive.extend_from_slice(&20u16.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(&method.to_le_bytes());
            archive.extend_from_slice(&[0; 4]);
            archive.extend_from_slice(&crc.to_le_bytes());
            archive.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
            archive.extend_from_slice(&(name.len() as u16).to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(name);
            archive.extend_from_slice(&compressed);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name);
        }
        let central_offset = archive.len() as u32;
        archive.extend_from_slice(&central);
        archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        archive.extend_from_slice(&[0; 4]);
        archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        archive.extend_from_slice(&(central.len() as u32).to_le_bytes());
        archive.extend_from_slice(&central_offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive
    }
}
