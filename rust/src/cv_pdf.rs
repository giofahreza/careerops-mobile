use std::{
    collections::HashSet,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::UNIX_EPOCH,
};

use axum::{
    body::Body,
    extract::State,
    http::{HeaderValue, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use regex::Regex;
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;
use url::form_urlencoded;

use crate::{AppState, documents, posting_urls, tracker};

const TAILORED_CV_MISSING: &str =
    "No tailored CV file for this offer. On the report, choose Generate tailored CV.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PdfKind {
    Cv,
    Cover,
}

impl PdfKind {
    fn query(value: Option<&str>) -> Self {
        if value == Some("cover") {
            Self::Cover
        } else {
            Self::Cv
        }
    }

    fn manifest_name(self) -> &'static str {
        match self {
            Self::Cv => "cv",
            Self::Cover => "cover",
        }
    }
}

enum IndexLookup {
    Missing,
    Rejected,
    Found(PathBuf),
}

struct PdfPaths<'a> {
    data_root: &'a Path,
    code_root: &'a Path,
    tracker_path: &'a Path,
    output_dir: &'a Path,
}

pub async fn get(State(state): State<AppState>, request: Request<Body>) -> Response {
    let query = request.uri().query().unwrap_or_default();
    let params = form_urlencoded::parse(query.as_bytes()).collect::<Vec<_>>();
    let get = |key: &str| {
        params
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default()
    };
    let n = get("n");
    let company = get("company");
    let application = get("application");
    let kind = PdfKind::query(
        params
            .iter()
            .find(|(name, _)| name == "kind")
            .map(|(_, value)| value.as_ref()),
    );
    let download = params
        .iter()
        .find(|(name, _)| name == "download")
        .is_some_and(|(_, value)| value == "1");

    let Some(data_root) = state.data_root.as_deref() else {
        return plain(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let output_dir = data_root.join("output");
    let paths = PdfPaths {
        data_root,
        code_root,
        tracker_path: &tracker_path,
        output_dir: &output_dir,
    };

    let located = match locate_pdf(&paths, &n, &company, &application, kind) {
        Ok(path) => path,
        Err((status, message)) => return plain(status, &message),
    };
    serve_file(&located, &output_dir, download)
}

pub async fn get_cover(State(state): State<AppState>, request: Request<Body>) -> Response {
    let query = request.uri().query().unwrap_or_default();
    let params = form_urlencoded::parse(query.as_bytes()).collect::<Vec<_>>();
    let get = |key: &str| {
        params
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default()
    };
    let company = get("company");
    let application = get("application");
    if application.is_empty() && company_slug(&company).is_none() {
        return plain(StatusCode::BAD_REQUEST, "company required");
    }

    let Some(data_root) = state.data_root.as_deref() else {
        return plain(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let output_dir = data_root.join("output");
    let applications = read_applications(data_root, code_root, &tracker_path);
    let application_row = if application.is_empty() {
        None
    } else {
        applications.as_deref().and_then(|rows| {
            let target = application.parse::<u64>().ok()?;
            rows.iter()
                .find(|row| row.n.parse::<u64>().ok() == Some(target))
        })
    };
    if !application.is_empty() && application_row.is_none() {
        return plain(
            StatusCode::NOT_FOUND,
            "no tailored cover letter found for this offer",
        );
    }

    let linked_report = application_row
        .and_then(|row| report_number_from_cell(&row.report))
        .is_some();
    let report = application_row.and_then(|row| {
        report_number_from_cell(&row.report)
            .or_else(|| report_file_number(&application, row, data_root, code_root, &tracker_path))
    });

    if let Some(report) = report {
        match indexed_pdf(
            data_root,
            &tracker_path,
            &output_dir,
            report,
            PdfKind::Cover,
        ) {
            IndexLookup::Found(path) => return serve_file(&path, &output_dir, false),
            IndexLookup::Rejected => {
                return plain(
                    StatusCode::NOT_FOUND,
                    "no tailored cover letter found for this offer",
                );
            }
            IndexLookup::Missing => {}
        }
    }

    let slugs = company_slug(
        application_row
            .map(|row| row.company.as_str())
            .unwrap_or(&company),
    );
    let entries = match fs::read_dir(&output_dir) {
        Ok(entries) => entries,
        Err(_) => {
            return plain(
                StatusCode::NOT_FOUND,
                "no tailored cover letter found for this offer",
            );
        }
    };
    let mut role_tokens = Vec::new();
    if let Some(row) = application_row
        && let Some(role) = company_slug(&row.role)
    {
        for value in [role.folded, role.legacy] {
            if !value.is_empty() && !role_tokens.contains(&value) {
                let shortened = value.chars().take(30).collect::<String>();
                role_tokens.push(value);
                if !role_tokens.contains(&shortened) {
                    role_tokens.push(shortened);
                }
            }
        }
    }

    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let filename = entry.file_name().to_string_lossy().into_owned();
        let lower = filename.to_ascii_lowercase();
        if !lower.ends_with(".pdf") {
            continue;
        }
        let linked_standard = linked_report && standard_name(&lower);
        let company_match = slugs.as_ref().is_some_and(|slugs| {
            matches_company_keys(&lower, slugs, &slugs.folded, PdfKind::Cover)
        });
        if !linked_standard && !company_match {
            continue;
        }
        let Some(path) = regular_contained_file(&entry.path(), &output_dir) else {
            continue;
        };

        if application_row.is_some() {
            let matches_application = if standard_name(&lower) {
                report.is_some_and(|report| parse_int_prefix(&lower) == Some(report))
                    && standard_kind(&lower, None) == Some(PdfKind::Cover)
            } else {
                role_tokens.iter().any(|role| has_token(&lower, role))
            };
            if !matches_application {
                continue;
            }
        }

        let Some(mtime) = fs::metadata(&path)
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .map(|mtime| {
                mtime.duration_since(UNIX_EPOCH).map_or_else(
                    |error| -(error.duration().as_secs_f64()),
                    |duration| duration.as_secs_f64(),
                )
            })
        else {
            continue;
        };
        candidates.push((mtime, path));
    }
    candidates.sort_by(|left, right| right.0.total_cmp(&left.0));
    let Some((_, path)) = candidates.into_iter().next() else {
        return plain(
            StatusCode::NOT_FOUND,
            "no tailored cover letter found for this offer",
        );
    };
    serve_file(&path, &output_dir, false)
}

pub async fn post_reveal(State(state): State<AppState>, request: Request<Body>) -> Response {
    let query = request.uri().query().unwrap_or_default();
    let params = form_urlencoded::parse(query.as_bytes()).collect::<Vec<_>>();
    let get = |key: &str| {
        params
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default()
    };
    let n = get("n");
    let company = get("company");
    let application = get("application");
    let kind = PdfKind::query(
        params
            .iter()
            .find(|(name, _)| name == "kind")
            .map(|(_, value)| value.as_ref()),
    );

    let Some(data_root) = state.data_root.as_deref() else {
        return no_store(plain(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        ));
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let output_dir = data_root.join("output");
    let paths = PdfPaths {
        data_root,
        code_root,
        tracker_path: &tracker_path,
        output_dir: &output_dir,
    };
    let file = match locate_pdf(&paths, &n, &company, &application, kind) {
        Ok(file) => file,
        Err((status, message)) => return no_store(plain(status, &message)),
    };
    reveal_file(data_root, &file, env::consts::OS)
}

fn reveal_file(root: &Path, file: &Path, platform: &str) -> Response {
    reveal_file_with(root, file, platform, spawn_reveal)
}

fn reveal_file_with(
    root: &Path,
    file: &Path,
    platform: &str,
    spawn: impl FnOnce(&OsStr, &[OsString]) -> io::Result<()>,
) -> Response {
    let Some(relative) = relative_inside(root, file) else {
        return no_store(plain(StatusCode::NOT_FOUND, "tailored CV is unavailable"));
    };
    let Some((program, args)) = reveal_command(platform, file) else {
        return no_store(plain(
            StatusCode::NOT_IMPLEMENTED,
            &relative.to_string_lossy(),
        ));
    };
    if spawn(&program, &args).is_err() {
        return no_store(plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not reveal the file.",
        ));
    }
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    no_store(response)
}

fn reveal_command(platform: &str, file: &Path) -> Option<(OsString, Vec<OsString>)> {
    let file = file.as_os_str().to_owned();
    match platform {
        "macos" | "darwin" => Some(("open".into(), vec!["-R".into(), file])),
        "windows" | "win32" => Some((
            "explorer".into(),
            vec![OsString::from(format!(
                "/select,{}",
                file.to_string_lossy()
            ))],
        )),
        "linux" => {
            let parent = Path::new(&file)
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            Some(("xdg-open".into(), vec![parent.as_os_str().to_owned()]))
        }
        _ => None,
    }
}

fn relative_inside(root: &Path, file: &Path) -> Option<PathBuf> {
    let root = absolute_lexical(root);
    let file = absolute_lexical(file);
    let relative = file.strip_prefix(root).ok()?;
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return None;
    }
    Some(relative.to_owned())
}

fn spawn_reveal(program: &OsStr, args: &[OsString]) -> io::Result<()> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.spawn().map(drop)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn locate_pdf(
    paths: &PdfPaths<'_>,
    report: &str,
    company: &str,
    application: &str,
    kind: PdfKind,
) -> Result<PathBuf, (StatusCode, String)> {
    if kind == PdfKind::Cover && report.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            "indexed cover letter is unavailable".to_owned(),
        ));
    }

    if !report.is_empty() {
        let Some(report_number) = report_number(report) else {
            return Err((StatusCode::BAD_REQUEST, "invalid report number".to_owned()));
        };
        match indexed_pdf(
            paths.data_root,
            paths.tracker_path,
            paths.output_dir,
            report_number,
            kind,
        ) {
            IndexLookup::Found(path) => return Ok(path),
            IndexLookup::Rejected => {
                return Err((
                    StatusCode::NOT_FOUND,
                    indexed_unavailable_message(kind).to_owned(),
                ));
            }
            IndexLookup::Missing if kind == PdfKind::Cover => {
                return Err((
                    StatusCode::NOT_FOUND,
                    "indexed cover letter is unavailable".to_owned(),
                ));
            }
            IndexLookup::Missing => {}
        }
    }

    if !application.is_empty() {
        let apps = read_applications(paths.data_root, paths.code_root, paths.tracker_path);
        let app = apps.as_ref().and_then(|apps| {
            apps.iter()
                .find(|row| row.n.parse::<u64>().ok() == application.parse::<u64>().ok())
        });
        let report_number = if let Some(app) = app {
            report_number_from_cell(&app.report).or_else(|| {
                report_file_number(
                    application,
                    app,
                    paths.data_root,
                    paths.code_root,
                    paths.tracker_path,
                )
            })
        } else {
            application.parse::<u64>().ok()
        };
        if let Some(report_number) = report_number
            && let IndexLookup::Found(path) = indexed_pdf(
                paths.data_root,
                paths.tracker_path,
                paths.output_dir,
                report_number,
                PdfKind::Cv,
            )
        {
            return Ok(path);
        }
    }

    if company.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "company required".to_owned()));
    }
    let Some(slugs) = company_slug(company) else {
        return Err((StatusCode::NOT_FOUND, TAILORED_CV_MISSING.to_owned()));
    };
    let mut files = match fs::read_dir(paths.output_dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let filename = entry.file_name().to_string_lossy().into_owned();
                (filename.to_ascii_lowercase().ends_with(".pdf")).then(|| (filename, entry.path()))
            })
            .filter_map(|(filename, path)| {
                let real = regular_contained_file(&path, paths.output_dir)?;
                Some((filename, real))
            })
            .collect::<Vec<_>>(),
        Err(_) => return Err((StatusCode::NOT_FOUND, TAILORED_CV_MISSING.to_owned())),
    };

    files.retain(|(filename, _)| {
        let lower = filename.to_lowercase();
        matches_company_keys(&lower, &slugs, &slugs.folded, PdfKind::Cv)
            && (report.is_empty() || !names_other_report(&lower, report))
    });
    if files.is_empty() {
        return Err((StatusCode::NOT_FOUND, TAILORED_CV_MISSING.to_owned()));
    }

    let styled = styled_cv_names(&files);
    if styled.is_empty() {
        return Err((StatusCode::NOT_FOUND, TAILORED_CV_MISSING.to_owned()));
    }
    let mut candidates = styled
        .into_iter()
        .filter_map(|index| {
            let (_, path) = &files[index];
            let mtime = fs::metadata(path)
                .ok()?
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .map_or_else(
                    |error| -(error.duration().as_secs_f64()),
                    |duration| duration.as_secs_f64(),
                );
            Some((mtime, path.clone()))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| right.0.total_cmp(&left.0));
    candidates
        .into_iter()
        .next()
        .map(|(_, path)| path)
        .ok_or_else(|| (StatusCode::NOT_FOUND, TAILORED_CV_MISSING.to_owned()))
}

/// Resolve the PDF selected by the apply-fill flow, then name its readable
/// rendering just as apply-prefill does. A supplied application number is
/// authoritative: if it has no indexed CV, never guess a sibling role by title.
pub(crate) fn resolve_apply_cv_source(
    data_root: &Path,
    code_root: &Path,
    company: Option<&str>,
    application: Option<&str>,
    title: &str,
) -> Option<String> {
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let selected = resolve_apply_cv_pdf(data_root, code_root, company, application, title)?;
    apply_cv_source(data_root, &tracker_path, &selected)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApplyCvAttachment {
    pub(crate) path: PathBuf,
    pub(crate) upload_name: String,
}

/// Resolve the same tailored PDF used by prefill, with the display name the
/// legacy apply flow gives to the employer's file input.
pub(crate) fn resolve_apply_cv_attachment(
    data_root: &Path,
    code_root: &Path,
    profile: &serde_yaml_ng::Value,
    company: Option<&str>,
    application: Option<&str>,
    title: &str,
) -> Option<ApplyCvAttachment> {
    let path = resolve_apply_cv_pdf(data_root, code_root, company, application, title)?;
    let full_name = profile
        .get("candidate")
        .and_then(|candidate| candidate.get("full_name"))
        .and_then(serde_yaml_ng::Value::as_str)
        .unwrap_or_default();
    let application_role = application
        .filter(|value| !value.trim().is_empty())
        .and_then(|application| application.parse::<u64>().ok())
        .and_then(|target| {
            let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
            fs::read(&tracker_path).ok().and_then(|bytes| {
                tracker::parse_applications(&String::from_utf8_lossy(&bytes), data_root, code_root)
                    .into_iter()
                    .find(|row| row.n.parse::<u64>().ok() == Some(target))
                    .map(|row| row.role)
            })
        })
        .filter(|role| !role.trim().is_empty())
        .unwrap_or_else(|| title.to_owned());
    Some(ApplyCvAttachment {
        path,
        upload_name: crate::cv_render::cv_upload_name(full_name, &application_role),
    })
}

/// Pick the PDF using the legacy application index first and exact company
/// matcher second. A supplied application number never borrows a sibling role.
pub(crate) fn resolve_apply_cv_pdf(
    data_root: &Path,
    code_root: &Path,
    company: Option<&str>,
    application: Option<&str>,
    title: &str,
) -> Option<PathBuf> {
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let output_dir = data_root.join("output");
    let paths = PdfPaths {
        data_root,
        code_root,
        tracker_path: &tracker_path,
        output_dir: &output_dir,
    };

    if let Some(application) = application.filter(|value| !value.trim().is_empty()) {
        let application = application.trim();
        let parsed_id = application
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| application.parse::<u64>().ok())
            .flatten();
        let row = parsed_id.and_then(|target| {
            read_applications(data_root, code_root, &tracker_path).and_then(|rows| {
                rows.into_iter()
                    .find(|row| row.n.parse::<u64>().ok() == Some(target))
            })
        });
        let report = row
            .as_ref()
            .and_then(|row| report_number_from_cell(&row.report))
            .or_else(|| {
                row.as_ref().and_then(|row| {
                    report_file_number(application, row, data_root, code_root, &tracker_path)
                })
            })
            .or_else(|| row.is_none().then_some(parsed_id).flatten());
        return report.and_then(|report| {
            match indexed_pdf(data_root, &tracker_path, &output_dir, report, PdfKind::Cv) {
                IndexLookup::Found(path) => Some(path),
                IndexLookup::Missing | IndexLookup::Rejected => None,
            }
        });
    }

    let from_company = company
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .and_then(|company| locate_pdf(&paths, "", &company, "", PdfKind::Cv).ok());
    from_company.or_else(|| {
        // In the legacy resolver, a truthy application string blocks the
        // form-title fallback even when its trimmed value is blank.
        application
            .filter(|value| !value.is_empty())
            .is_none()
            .then(|| company_from_apply_title(title))
            .filter(|company| !company.is_empty())
            .and_then(|company| locate_pdf(&paths, "", &company, "", PdfKind::Cv).ok())
    })
}

fn company_from_apply_title(title: &str) -> String {
    static AT_SIGN: OnceLock<Regex> = OnceLock::new();
    static AT_WORD: OnceLock<Regex> = OnceLock::new();
    if let Some(captures) = AT_SIGN
        .get_or_init(|| Regex::new(r"@\s*([^|@]+?)\s*$").unwrap())
        .captures(title)
        && let Some(company) = captures.get(1)
    {
        return company.as_str().trim().to_owned();
    }
    AT_WORD
        .get_or_init(|| Regex::new(r"\bat\s+([A-Z][\w&.\- ]+?)\s*$").unwrap())
        .captures(title)
        .and_then(|captures| captures.get(1))
        .map(|company| company.as_str().trim().to_owned())
        .unwrap_or_default()
}

fn apply_cv_source(data_root: &Path, tracker_path: &Path, pdf: &Path) -> Option<String> {
    let root = absolute_lexical(data_root);
    let pdf = absolute_lexical(pdf);
    let relative_pdf = pdf.strip_prefix(&root).ok()?;
    let relative_pdf = relative_pdf.to_string_lossy().replace('\\', "/");

    let manifest = documents::resolve_manifest_path(tracker_path);
    let manifest_html = fs::read(manifest).ok().and_then(|bytes| {
        let text = String::from_utf8_lossy(&bytes);
        text.lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
            .filter_map(|line| {
                let columns = line.split('\t').collect::<Vec<_>>();
                (columns.get(1).copied().unwrap_or_default().trim() == relative_pdf).then(|| {
                    columns
                        .get(2)
                        .copied()
                        .unwrap_or_default()
                        .trim()
                        .to_owned()
                })
            })
            .next_back()
            .filter(|path| !path.is_empty())
    });

    if let Some(html) = manifest_html.as_deref()
        && !temporary_render_path(html)
        && let Some(path) = contained_data_file(data_root, html)
    {
        return root_relative_string(data_root, &path);
    }

    let lower = relative_pdf.to_ascii_lowercase();
    if lower.ends_with(".pdf") {
        let sibling = format!("{}.html", &relative_pdf[..relative_pdf.len() - 4]);
        if let Some(path) = contained_data_file(data_root, &sibling) {
            return root_relative_string(data_root, &path);
        }
    }
    root_relative_string(data_root, pdf)
}

fn temporary_render_path(path: &str) -> bool {
    let mut parts = Vec::new();
    let normalized = path.replace('\\', "/");
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/").starts_with(".career-ops-web/pdf-tmp/")
}

fn contained_data_file(data_root: &Path, candidate: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from(candidate);
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        data_root.join(candidate)
    };
    let real_root = fs::canonicalize(data_root).ok()?;
    let real = fs::canonicalize(candidate).ok()?;
    let relative = real.strip_prefix(&real_root).ok()?;
    (!relative.as_os_str().is_empty() && real.is_file()).then_some(real)
}

fn root_relative_string(data_root: &Path, path: impl AsRef<Path>) -> Option<String> {
    let root = fs::canonicalize(data_root).ok()?;
    let path = fs::canonicalize(path).ok()?;
    let relative = path.strip_prefix(root).ok()?;
    (!relative.as_os_str().is_empty()).then(|| relative.to_string_lossy().replace('\\', "/"))
}

struct CompanySlugs {
    folded: String,
    legacy: String,
    keys: Vec<String>,
}

fn company_slug(company: &str) -> Option<CompanySlugs> {
    let company = company.trim();
    if company.is_empty() {
        return None;
    }
    let folded = slug_tokens(
        company
            .nfkd()
            .filter(|ch| !('\u{0300}'..='\u{036f}').contains(ch)),
    );
    if folded.is_empty() {
        return None;
    }
    let legacy = slug_tokens(company.chars().flat_map(char::to_lowercase));
    let legacy_key = if legacy.is_empty() {
        folded.clone()
    } else {
        legacy.clone()
    };
    let mut keys = vec![folded.clone()];
    if !legacy.is_empty() && legacy != folded && legacy != "cv" && legacy != "cover" {
        keys.push(legacy);
    }
    Some(CompanySlugs {
        folded,
        legacy: legacy_key,
        keys,
    })
}

fn slug_tokens(chars: impl Iterator<Item = char>) -> String {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in chars {
        for lower in ch.to_lowercase() {
            if lower.is_ascii_alphanumeric() {
                current.push(lower);
            } else if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens.join("-")
}

fn matches_company_keys(filename: &str, slugs: &CompanySlugs, slug: &str, kind: PdfKind) -> bool {
    if matches_tailored(filename, slug, kind) {
        return true;
    }
    if standard_name(filename) {
        return false;
    }
    slugs
        .keys
        .iter()
        .skip(1)
        .any(|legacy| matches_tailored(filename, legacy, kind))
}

fn matches_tailored(filename: &str, slug: &str, kind: PdfKind) -> bool {
    if overflow_draft(filename) {
        return false;
    }
    if standard_name(filename) {
        return standard_kind(filename, Some(slug)) == Some(kind);
    }
    match kind {
        PdfKind::Cv => filename.starts_with("cv-") && has_token(filename, slug),
        PdfKind::Cover => {
            !filename.starts_with("cv-")
                && !filename.ends_with(".ats.pdf")
                && has_token(filename, "cover")
                && has_token(filename, slug)
        }
    }
}

fn has_token(filename: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    filename.match_indices(token).any(|(start, _)| {
        let end = start + token.len();
        let before = filename[..start].chars().next_back();
        let after = filename[end..].chars().next();
        before.is_none_or(|ch| !ch.is_ascii_alphanumeric())
            && after.is_none_or(|ch| !ch.is_ascii_alphanumeric())
    })
}

fn overflow_draft(filename: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.overflow(-\d+)?\.pdf$").unwrap())
        .is_match(filename)
}

fn standard_name(filename: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{3,}-(.+)-\d{4}-\d{2}-\d{2}(?:-(?:ats|canva))?\.[a-z0-9]+$").unwrap()
    })
    .is_match(filename)
}

fn standard_kind(filename: &str, slug: Option<&str>) -> Option<PdfKind> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let captures = RE
        .get_or_init(|| {
            Regex::new(r"^\d{3,}-(.+)-\d{4}-\d{2}-\d{2}(?:-(?:ats|canva))?\.[a-z0-9]+$").unwrap()
        })
        .captures(filename)?;
    let head = captures.get(1)?.as_str();
    let parts = head.split('-').collect::<Vec<_>>();
    let kinds = parts
        .iter()
        .skip(1)
        .take(parts.len().saturating_sub(2))
        .filter(|part| matches!(**part, "cv" | "cover"))
        .copied()
        .collect::<Vec<_>>();
    let kind = match kinds.as_slice() {
        ["cv"] => PdfKind::Cv,
        ["cover"] => PdfKind::Cover,
        _ => return None,
    };
    if let Some(slug) = slug {
        let prefix = format!("{slug}-");
        if !head.starts_with(&prefix)
            || head[prefix.len()..].split('-').next() != Some(kind.manifest_name())
        {
            return None;
        }
    }
    Some(kind)
}

fn names_other_report(filename: &str, report: &str) -> bool {
    if !standard_name(filename) {
        return false;
    }
    let Some(own) = filename
        .split('-')
        .next()
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return false;
    };
    report_number(report).is_some_and(|target| own != target)
}

fn styled_cv_names(files: &[(String, PathBuf)]) -> Vec<usize> {
    let mut hidden = HashSet::new();
    let names = files
        .iter()
        .map(|(filename, _)| filename.as_str())
        .collect::<HashSet<_>>();
    for (index, (name, _)) in files.iter().enumerate() {
        if name.to_ascii_lowercase().ends_with(".ats.pdf") {
            hidden.insert(index);
        }
    }
    for (index, (name, _)) in files.iter().enumerate() {
        let lower = name.to_ascii_lowercase();
        if hidden.contains(&index) || lower.ends_with(".ats.pdf") {
            continue;
        }
        for sibling in [ats_pdf_name(name), legacy_ats_pdf_name(name)] {
            if sibling != *name
                && names.contains(sibling.as_str())
                && let Some(sibling_index) = files
                    .iter()
                    .position(|(candidate, _)| candidate == &sibling)
            {
                hidden.insert(sibling_index);
            }
        }
    }
    (0..files.len())
        .filter(|index| !hidden.contains(index))
        .collect()
}

fn ats_pdf_name(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".ats.pdf") {
        return name.to_owned();
    }
    name.get(..name.len().saturating_sub(4))
        .map(|prefix| format!("{prefix}.ats.pdf"))
        .unwrap_or_else(|| name.to_owned())
}

fn legacy_ats_pdf_name(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".ats.pdf") {
        return name.to_owned();
    }
    static DATED: OnceLock<Regex> = OnceLock::new();
    let dated = DATED.get_or_init(|| Regex::new(r"-(\d{4}-\d{2}-\d{2})(\.pdf)$").unwrap());
    if let Some(captures) = dated.captures(name) {
        let start = captures.get(0).unwrap().start();
        let date = captures.get(1).unwrap().as_str();
        return format!("{}-ats-{date}.pdf", &name[..start]);
    }
    name.get(..name.len().saturating_sub(4))
        .map(|prefix| format!("{prefix}-ats.pdf"))
        .unwrap_or_else(|| name.to_owned())
}

fn report_number(raw: &str) -> Option<u64> {
    let value = raw.trim();
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn indexed_pdf(
    data_root: &Path,
    tracker_path: &Path,
    output_dir: &Path,
    target: u64,
    kind: PdfKind,
) -> IndexLookup {
    let manifest = documents::resolve_manifest_path(tracker_path);
    let Ok(bytes) = fs::read(manifest) else {
        return IndexLookup::Missing;
    };
    let text = String::from_utf8_lossy(&bytes);
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let columns = line.split('\t').collect::<Vec<_>>();
        let cell = |index: usize| columns.get(index).copied().unwrap_or_default().trim();
        if report_number(cell(0)) != Some(target) || manifest_kind(cell(1), cell(5)) != Some(kind) {
            continue;
        }
        let relative = cell(1);
        if relative.is_empty() {
            return IndexLookup::Rejected;
        }
        let stored = PathBuf::from(relative);
        let candidate = if stored.is_absolute() {
            stored
        } else {
            data_root.join(stored)
        };
        return regular_contained_file(&candidate, output_dir)
            .map_or(IndexLookup::Rejected, IndexLookup::Found);
    }
    IndexLookup::Missing
}

/// Return the legacy keyword-match CV source for one report. The route scores
/// the sibling HTML rendering only when that report has a valid indexed PDF;
/// it does not use the index's optional HTML column.
pub(crate) fn keyword_match_html(
    data_root: &Path,
    code_root: &Path,
    target: u64,
) -> Option<PathBuf> {
    let tracker_path = tracker::resolve_tracker_path(data_root, code_root);
    let output_dir = data_root.join("output");
    let IndexLookup::Found(pdf) =
        indexed_pdf(data_root, &tracker_path, &output_dir, target, PdfKind::Cv)
    else {
        return None;
    };
    if !pdf
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
    {
        return None;
    }
    regular_contained_file(&pdf.with_extension("html"), &output_dir)
}

fn manifest_kind(pdf: &str, raw: &str) -> Option<PdfKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cv" => Some(PdfKind::Cv),
        "cover" => Some(PdfKind::Cover),
        "" => match documents::untagged_manifest_kind(pdf).as_str() {
            "cover" => Some(PdfKind::Cover),
            "cv" => Some(PdfKind::Cv),
            _ => None,
        },
        _ => None,
    }
}

fn indexed_unavailable_message(kind: PdfKind) -> &'static str {
    match kind {
        PdfKind::Cv => "indexed tailored CV is unavailable",
        PdfKind::Cover => "indexed cover letter is unavailable",
    }
}

fn read_applications(
    data_root: &Path,
    code_root: &Path,
    tracker_path: &Path,
) -> Option<Vec<tracker::Application>> {
    let bytes = fs::read(tracker_path).ok()?;
    Some(tracker::parse_applications(
        &String::from_utf8_lossy(&bytes),
        data_root,
        code_root,
    ))
}

fn report_number_from_cell(report: &str) -> Option<u64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[(\d+)\]\(").unwrap())
        .captures(report)
        .and_then(|captures| captures.get(1))
        .and_then(|value| value.as_str().parse().ok())
}

fn report_file_number(
    application: &str,
    app: &tracker::Application,
    data_root: &Path,
    code_root: &Path,
    tracker_path: &Path,
) -> Option<u64> {
    if let Some(target) = posting_urls::first_markdown_link_target(&app.report) {
        let target_path = PathBuf::from(target);
        let raw_tracker = raw_tracker_path(data_root, code_root);
        let dirs = [tracker_path.parent(), raw_tracker.parent(), Some(data_root)];
        for dir in dirs.into_iter().flatten() {
            let path = dir.join(&target_path);
            if has_markdown_extension(&path)
                && contained_report_file(&path, data_root)
                && let Some(name) = path.file_name().and_then(|name| name.to_str())
                && let Some(number) = parse_int_prefix(name)
            {
                return Some(number);
            }
        }
    }
    let reports = data_root.join("reports");
    for entry in fs::read_dir(reports).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_ascii_lowercase().ends_with(".md")
            || is_reserved_report(&name)
            || parse_int_prefix(&name) != application.parse::<u64>().ok()
        {
            continue;
        }
        if contained_report_file(&entry.path(), data_root) {
            return parse_int_prefix(&name);
        }
    }
    None
}

fn raw_tracker_path(data_root: &Path, code_root: &Path) -> PathBuf {
    if let Ok(value) = env::var("CAREER_OPS_TRACKER") {
        let value = value.trim();
        if !value.is_empty() {
            let path = PathBuf::from(value);
            return if path.is_absolute() {
                path
            } else {
                code_root.join(path)
            };
        }
    }
    let data_layout = data_root.join("data/applications.md");
    if data_layout.exists() {
        data_layout
    } else {
        data_root.join("applications.md")
    }
}

fn parse_int_prefix(filename: &str) -> Option<u64> {
    let digits = filename.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0)
        .then(|| filename.get(..digits)?.parse().ok())
        .flatten()
}

fn has_markdown_extension(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

fn is_reserved_report(name: &str) -> bool {
    name.strip_suffix("-RESERVED.md").is_some_and(|prefix| {
        !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn contained_report_file(path: &Path, data_root: &Path) -> bool {
    let Ok(root) = fs::canonicalize(data_root) else {
        return false;
    };
    fs::canonicalize(path).is_ok_and(|real| real.is_file() && real.starts_with(root))
}

fn regular_contained_file(path: &Path, output_dir: &Path) -> Option<PathBuf> {
    let output_lexical = absolute_lexical(output_dir);
    let candidate_lexical = absolute_lexical(path);
    if candidate_lexical == output_lexical || !candidate_lexical.starts_with(&output_lexical) {
        return None;
    }
    let real_root = fs::canonicalize(output_dir).ok()?;
    let real = fs::canonicalize(path).ok()?;
    let metadata = fs::metadata(&real).ok()?;
    (metadata.is_file() && real.starts_with(&real_root) && real != real_root)
        .then_some(candidate_lexical)
}

fn absolute_lexical(path: &Path) -> PathBuf {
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

fn serve_file(path: &Path, output_dir: &Path, download: bool) -> Response {
    let Some(candidate) = regular_contained_file(path, output_dir) else {
        return plain(StatusCode::NOT_FOUND, "could not read the PDF");
    };
    let Ok(real_root) = fs::canonicalize(output_dir) else {
        return plain(StatusCode::NOT_FOUND, "could not read the PDF");
    };
    let Ok(read_path) = fs::canonicalize(candidate) else {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "could not read the PDF");
    };
    if !read_path.starts_with(real_root) {
        return plain(StatusCode::NOT_FOUND, "could not read the PDF");
    }
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&read_path)
    };
    #[cfg(not(unix))]
    let opened = fs::OpenOptions::new().read(true).open(&read_path);
    let Ok(file) = opened else {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "could not read the PDF");
    };
    let Ok(metadata) = file.metadata() else {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "could not read the PDF");
    };
    if !metadata.is_file() {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "could not read the PDF");
    }
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "document.pdf".into());
    pdf_response(file, &filename, download)
}

fn pdf_response(mut reader: impl Read, filename: &str, download: bool) -> Response {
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
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        content_disposition(filename, download),
    );
    response
}

fn content_disposition(filename: &str, download: bool) -> HeaderValue {
    let ascii = filename
        .encode_utf16()
        .map(|unit| {
            if (0x20..=0x7e).contains(&unit) {
                char::from_u32(u32::from(unit)).unwrap_or('?')
            } else {
                '?'
            }
        })
        .collect::<String>()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let encoded = filename
        .as_bytes()
        .iter()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'!' | b'~') {
                char::from(*byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect::<String>();
    let kind = if download { "attachment" } else { "inline" };
    HeaderValue::from_str(&format!(
        "{kind}; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
    ))
    .expect("sanitized content disposition is a valid header")
}

fn plain(status: StatusCode, message: &str) -> Response {
    (status, message.to_owned()).into_response()
}

#[cfg(test)]
mod tests {
    use super::{
        PdfKind, company_slug, content_disposition, pdf_response, resolve_apply_cv_attachment,
        resolve_apply_cv_source, reveal_file_with, standard_kind,
    };
    use axum::{body::to_bytes, http::StatusCode};
    use std::{
        fs,
        io::{self, Read},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_APPLY_CV_ROOT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn ac_130_slug_and_standard_name_rules_keep_accent_and_company_boundaries() {
        let slug = company_slug("Zoë Café").unwrap();
        assert_eq!(slug.folded, "zoe-cafe");
        assert_eq!(slug.keys, ["zoe-cafe", "zo-caf"]);
        assert_eq!(
            standard_kind("001-acme-cv-jane-2026-01-02.pdf", Some("acme")),
            Some(PdfKind::Cv)
        );
        assert_eq!(
            standard_kind("001-acme-bank-cv-jane-2026-01-02.pdf", Some("acme")),
            None
        );
        assert_eq!(
            standard_kind("001-acme-cv-cover-jane-2026-01-02.pdf", Some("acme")),
            None
        );
    }

    #[test]
    fn ac_131_content_disposition_uses_utf8_and_attachment_mode() {
        assert_eq!(
            content_disposition("cv-Łukasz.pdf", false),
            "inline; filename=\"cv-?ukasz.pdf\"; filename*=UTF-8''cv-%C5%81ukasz.pdf"
        );
        assert_eq!(
            content_disposition("cv-a.pdf", true),
            "attachment; filename=\"cv-a.pdf\"; filename*=UTF-8''cv-a.pdf"
        );
    }

    struct FailedRead;

    impl Read for FailedRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("read failed"))
        }
    }

    #[tokio::test]
    async fn ac_131_pdf_read_failure_returns_legacy_error() {
        let response = pdf_response(FailedRead, "cv.pdf", false);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap(),
            "could not read the PDF"
        );
    }

    #[test]
    fn ac_137_reveal_launches_native_commands_and_maps_spawn_failures() {
        let root =
            std::env::temp_dir().join(format!("career-ops-reveal-root-{}", std::process::id()));
        let file = root.join("output/cv-document.pdf");
        for (platform, expected_program, expected_args) in [
            (
                "darwin",
                "open",
                vec!["-R".to_owned(), file.display().to_string()],
            ),
            (
                "win32",
                "explorer",
                vec![format!("/select,{}", file.display())],
            ),
            (
                "linux",
                "xdg-open",
                vec![file.parent().unwrap().display().to_string()],
            ),
        ] {
            let mut invocation = None;
            let response = reveal_file_with(&root, &file, platform, |program, args| {
                invocation = Some((
                    program.to_string_lossy().into_owned(),
                    args.iter()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect::<Vec<_>>(),
                ));
                Ok(())
            });
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{platform}");
            assert_eq!(
                invocation,
                Some((expected_program.to_owned(), expected_args)),
                "{platform}"
            );
            assert_eq!(response.headers()["cache-control"], "no-store");
        }

        let response = reveal_file_with(&root, &file, "darwin", |_, _| {
            Err(io::Error::other("spawn failed"))
        });
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn ac_138_reveal_refuses_outside_paths_and_reports_unsupported_platforms() {
        let root =
            std::env::temp_dir().join(format!("career-ops-reveal-root-{}", std::process::id()));
        let file = root.join("output/cv-document.pdf");
        let outside = root.with_file_name("career-ops-reveal-outside.pdf");
        let mut spawned = false;
        let response = reveal_file_with(&root, &outside, "linux", |_, _| {
            spawned = true;
            Ok(())
        });
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!spawned);

        let response = reveal_file_with(&root, &file, "freebsd", |_, _| {
            spawned = true;
            Ok(())
        });
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            to_bytes(response.into_body(), usize::MAX).await.unwrap(),
            PathBuf::from("output/cv-document.pdf")
                .to_string_lossy()
                .as_bytes()
        );
        assert!(!spawned);
    }

    #[test]
    fn ac_349_resolves_session_cv_and_readable_source() {
        let root = std::env::temp_dir().join(format!(
            "career-ops-apply-cv-{}-{}",
            std::process::id(),
            NEXT_APPLY_CV_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("output")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join(".career-ops-web/pdf-tmp")).unwrap();
        let pdf = root.join("output/cv-acme-corp-2026-01-10.pdf");
        let html = root.join("output/cv-acme-corp-2026-01-10.html");
        fs::write(&pdf, b"pdf").unwrap();
        fs::write(&html, b"tailored source").unwrap();
        fs::write(
            root.join("data/pdf-index.tsv"),
            "# report\tpdf\thtml\tformat\tdate\tkind\n12\toutput/cv-acme-corp-2026-01-10.pdf\t.career-ops-web/pdf-tmp/draft.html\tletter\t2026-01-10\tcv\n",
        )
        .unwrap();

        let company_match = resolve_apply_cv_source(
            &root,
            &root,
            Some("Acme Corp"),
            None,
            "Acme Corp — Senior Engineer",
        );
        assert_eq!(
            company_match.as_deref(),
            Some("output/cv-acme-corp-2026-01-10.html")
        );

        // A stale or unrelated explicit company must not suppress the legacy
        // form-title fallback when no application number was supplied.
        let title_fallback = resolve_apply_cv_source(
            &root,
            &root,
            Some("Other Company"),
            None,
            "Senior Engineer @ Acme Corp",
        );
        assert_eq!(
            title_fallback.as_deref(),
            Some("output/cv-acme-corp-2026-01-10.html")
        );

        fs::write(
            root.join("applications.md"),
            "# Applications Tracker\n\n| # | Date | Company | Via | Role | Location | Score | Status | PDF | Report | Notes | URL | Apply Link | Follow-up |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n| 7 | 2026-01-10 | Acme Corp | Greenhouse | Senior Engineer | Remote | 4 | Applied | Yes | [12](reports/012-acme-2026-01-10.md) | | | | |\n",
        )
        .unwrap();
        let application_match = resolve_apply_cv_source(
            &root,
            &root,
            Some("Other Company"),
            Some("007"),
            "Acme Corp — Senior Engineer",
        );
        assert_eq!(
            application_match.as_deref(),
            Some("output/cv-acme-corp-2026-01-10.html")
        );

        let no_cross_role_guess = resolve_apply_cv_source(
            &root,
            &root,
            None,
            Some("999"),
            "Senior Engineer @ Acme Corp",
        );
        assert_eq!(no_cross_role_guess, None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn ac_351_resolves_attachable_pdf_for_application_and_company_fallback_without_cross_role_guess()
     {
        let root = std::env::temp_dir().join(format!(
            "career-ops-apply-attachment-{}-{}",
            std::process::id(),
            NEXT_APPLY_CV_ROOT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("output")).unwrap();
        fs::create_dir_all(root.join("reports")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(
            root.join("output/cv-acme-corp-2026-01-10.pdf"),
            b"%PDF-1.4 tailored",
        )
        .unwrap();
        fs::write(
            root.join("output/cv-acme-corp-2026-01-10.ats.pdf"),
            b"%PDF-1.4 ATS",
        )
        .unwrap();
        fs::write(root.join("reports/012-acme-2026-01-10.md"), "report").unwrap();
        fs::write(
            root.join("data/pdf-index.tsv"),
            "# report\tpdf\thtml\tformat\tdate\tkind\n12\toutput/cv-acme-corp-2026-01-10.pdf\t\tletter\t2026-01-10\tcv\n",
        )
        .unwrap();
        fs::write(
            root.join("applications.md"),
            "# Applications Tracker\n\n| # | Date | Company | Via | Role | Location | Score | Status | PDF | Report | Notes | URL | Apply Link | Follow-up |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n| 7 | 2026-01-10 | Acme Corp | Greenhouse | Senior Data Engineer, Data Quality | Remote | 4 | Applied | Yes | [12](reports/012-acme-2026-01-10.md) | | | | |\n",
        )
        .unwrap();
        let profile =
            serde_yaml_ng::from_str::<serde_yaml_ng::Value>("candidate:\n  full_name: JANE DOE\n")
                .unwrap();

        let application = resolve_apply_cv_attachment(
            &root,
            &root,
            &profile,
            Some("Wrong Company"),
            Some("007"),
            "Acme Corp — Senior Data Engineer",
        )
        .unwrap();
        assert_eq!(
            application.path.file_name().unwrap(),
            "cv-acme-corp-2026-01-10.pdf"
        );
        assert_eq!(
            application.upload_name,
            "Jane-Doe-Senior-Data-Engineer-CV.pdf"
        );

        let company_match = resolve_apply_cv_attachment(
            &root,
            &root,
            &profile,
            Some("Acme Corp"),
            None,
            "Other Company — Engineer",
        )
        .unwrap();
        assert_eq!(
            company_match.path.file_name().unwrap(),
            "cv-acme-corp-2026-01-10.pdf"
        );

        assert!(
            resolve_apply_cv_attachment(
                &root,
                &root,
                &profile,
                Some("Acme Corp"),
                Some("999"),
                "Engineer @ Acme Corp",
            )
            .is_none()
        );
        let _ = fs::remove_dir_all(root);
    }
}
