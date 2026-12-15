use std::{
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use url::form_urlencoded;

use crate::AppState;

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

    let file = request
        .uri()
        .query()
        .and_then(|query| {
            form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == "file")
                .map(|(_, value)| value.into_owned())
        })
        .filter(|file| !file.is_empty());
    match file {
        Some(file) => serve_file(data_root, &file),
        None => list_files(data_root),
    }
}

fn list_files(data_root: &Path) -> Response {
    let output_root = data_root.join("output");
    let prep_root = data_root.join("interview-prep");
    let mut files = Vec::new();
    let mut unreadable = 0;
    walk(
        "output",
        &output_root,
        &output_root,
        true,
        &mut files,
        &mut unreadable,
    );
    walk(
        "interview-prep",
        &prep_root,
        &prep_root,
        false,
        &mut files,
        &mut unreadable,
    );
    Json(json!({ "files": files, "unreadable": unreadable })).into_response()
}

fn walk(
    prefix: &str,
    base: &Path,
    directory: &Path,
    recursive: bool,
    files: &mut Vec<Value>,
    unreadable: &mut usize,
) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            *unreadable += 1;
            return;
        }
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                *unreadable += 1;
                continue;
            }
        };
        let path = entry.path();
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(_) => {
                *unreadable += 1;
                continue;
            }
        };
        if kind.is_dir() {
            if recursive {
                walk(prefix, base, &path, recursive, files, unreadable);
            }
            continue;
        }
        if !kind.is_file() || content_type(&path).is_none() {
            continue;
        }

        let metadata = match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(_) => {
                *unreadable += 1;
                continue;
            }
        };
        if !regular_contained_file(&path, base) {
            continue;
        }
        let Some(relative) = path.strip_prefix(base).ok() else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        files.push(json!({
            "path": format!("{prefix}/{relative}"),
            "size": metadata.len(),
            "mtime": modified_milliseconds(&metadata),
        }));
    }
}

fn serve_file(data_root: &Path, file: &str) -> Response {
    let Some(slash) = file.find('/') else {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    };
    let prefix = &file[..slash];
    let relative = &file[slash + 1..];
    let base = match prefix {
        "output" => data_root.join("output"),
        "interview-prep" => data_root.join("interview-prep"),
        _ => return plain(StatusCode::FORBIDDEN, "forbidden"),
    };
    let Some(mime) = content_type(Path::new(file)) else {
        return plain(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported");
    };
    let Some(real_path) = real_inside(&base, relative) else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    let bytes = match fs::read(real_path) {
        Ok(bytes) => bytes,
        Err(_) => return plain(StatusCode::NOT_FOUND, "not found"),
    };

    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        mime.parse().expect("static content type"),
    );
    response.headers_mut().insert(
        "x-content-type-options",
        header::HeaderValue::from_static("nosniff"),
    );
    if mime.starts_with("text/html") {
        response.headers_mut().insert(
            "content-security-policy",
            header::HeaderValue::from_static("sandbox"),
        );
    }
    response
}

fn content_type(path: &Path) -> Option<&'static str> {
    match path
        .extension()?
        .to_string_lossy()
        .to_ascii_lowercase()
        .as_str()
    {
        "pdf" => Some("application/pdf"),
        "html" => Some("text/html; charset=utf-8"),
        "md" | "json" | "txt" => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}

fn real_inside(base: &Path, relative: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(base).ok()?;
    let target = fs::canonicalize(base.join(relative)).ok()?;
    if target == root || !target.starts_with(&root) {
        return None;
    }
    Some(target)
}

fn regular_contained_file(path: &Path, base: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        && path
            .strip_prefix(base)
            .ok()
            .and_then(|relative| real_inside(base, &relative.to_string_lossy()))
            .is_some()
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

fn plain(status: StatusCode, body: &'static str) -> Response {
    (status, body).into_response()
}
