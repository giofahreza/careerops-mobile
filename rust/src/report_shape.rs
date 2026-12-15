use std::{
    collections::HashMap,
    fs::{self, File},
    io::Read,
    path::Path,
};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::json;

use crate::{AppState, doctor, pipeline};

const MAX_SOURCE_PROBE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportShape {
    runtime: RuntimeIdentity,
    setup: doctor::ShapeSetup,
    data: StructuralCounts,
    capabilities: Capabilities,
}

#[derive(Serialize)]
struct RuntimeIdentity {
    rust: String,
    platform: String,
    arch: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StructuralCounts {
    inbox: RowCounts,
    tracker: RowCounts,
    reports: usize,
    pdfs: usize,
    followups_file: bool,
}

#[derive(Serialize)]
struct RowCounts {
    candidates: usize,
    parsed: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    scan_json: bool,
    tracker_delete: bool,
}

pub async fn get(State(state): State<AppState>) -> Response {
    let Some(data_root) = state.data_root.as_deref() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let code_root = state.code_root.as_deref().unwrap_or(data_root);
    let structural = match pipeline::read_structural_data(data_root, code_root) {
        Ok(structural) => structural,
        Err(()) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not read the user's pipeline data.",
            );
        }
    };

    let inbox_candidates = count_inbox_candidates(structural.pipeline_markdown.as_deref());
    let tracker_candidates = count_tracker_candidates(structural.tracker_markdown.as_deref());
    let has_data =
        !structural.applications.is_empty() || structural.inbox.iter().any(|job| !job.done);
    let env: HashMap<String, String> = std::env::vars().collect();
    let setup = doctor::shape_setup(data_root, code_root, &env, has_data);
    let counts = StructuralCounts {
        inbox: RowCounts {
            candidates: inbox_candidates,
            parsed: structural.inbox.len(),
        },
        tracker: RowCounts {
            candidates: tracker_candidates,
            parsed: structural.applications.len(),
        },
        reports: count_direct_names(&data_root.join("reports"), ".md"),
        pdfs: count_direct_names(&data_root.join("output"), ".pdf"),
        followups_file: data_root.join("data/follow-ups.md").exists(),
    };
    let capabilities = Capabilities {
        scan_json: source_contains_all(&code_root.join("scan-ats-full.mjs"), &["--json", "capHit"]),
        tracker_delete: source_contains_all(&code_root.join("tracker.mjs"), &["delete", "--num"]),
    };

    Json(ReportShape {
        runtime: runtime_identity(std::env::consts::OS, std::env::consts::ARCH),
        setup,
        data: counts,
        capabilities,
    })
    .into_response()
}

fn count_inbox_candidates(markdown: Option<&str>) -> usize {
    markdown
        .into_iter()
        .flat_map(str::lines)
        .filter(|line| is_inbox_candidate(line))
        .count()
}

fn is_inbox_candidate(line: &str) -> bool {
    let Some(line) = line.trim_start().strip_prefix('-') else {
        return false;
    };
    let Some(marked) = line.trim_start().strip_prefix('[') else {
        return false;
    };
    let bytes = marked.as_bytes();
    matches!(bytes.first(), Some(b' ' | b'x' | b'X')) && bytes.get(1) == Some(&b']')
}

fn count_tracker_candidates(markdown: Option<&str>) -> usize {
    markdown
        .into_iter()
        .flat_map(str::lines)
        .filter(|line| is_tracker_candidate(line))
        .count()
}

fn is_tracker_candidate(line: &str) -> bool {
    let line = line.trim();
    let Some(rest) = line.strip_prefix('|') else {
        return false;
    };
    let rest = rest.trim_start();
    let header = rest
        .strip_prefix('#')
        .is_some_and(|after_hash| after_hash.trim_start().starts_with('|'));
    if header {
        return false;
    }
    let separator = rest.strip_prefix(':').unwrap_or(rest);
    let hyphens = separator.bytes().take_while(|byte| *byte == b'-').count();
    hyphens < 2
}

fn count_direct_names(directory: &Path, suffix: &str) -> usize {
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries {
        let Ok(entry) = entry else {
            return 0;
        };
        if entry.file_name().to_string_lossy().ends_with(suffix) {
            count += 1;
        }
    }
    count
}

fn source_contains_all(path: &Path, needles: &[&str]) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut source = Vec::new();
    if file
        .take(MAX_SOURCE_PROBE_BYTES)
        .read_to_end(&mut source)
        .is_err()
    {
        return false;
    }
    needles.iter().all(|needle| {
        let needle = needle.as_bytes();
        source.windows(needle.len()).any(|window| window == needle)
    })
}

fn runtime_identity(os: &str, arch: &str) -> RuntimeIdentity {
    RuntimeIdentity {
        rust: format!("Rust {}", env!("CARGO_PKG_VERSION")),
        platform: node_platform_label(os).to_owned(),
        arch: node_arch_label(arch).to_owned(),
    }
}

fn node_platform_label(os: &str) -> &str {
    match os {
        "macos" | "ios" => "darwin",
        "windows" | "cygwin" => "win32",
        "solaris" | "illumos" => "sunos",
        "dragonfly" => "freebsd",
        other => other,
    }
}

fn node_arch_label(arch: &str) -> &str {
    match arch {
        "x86_64" => "x64",
        "x86" => "ia32",
        "aarch64" => "arm64",
        "powerpc" => "ppc",
        "powerpc64" => "ppc64",
        "loongarch64" => "loong64",
        other => other,
    }
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::{node_arch_label, node_platform_label, runtime_identity};

    #[test]
    fn ac_020_runtime_identity_maps_rust_host_names() {
        let identity = runtime_identity("macos", "aarch64");
        assert!(identity.rust.starts_with("Rust "));
        assert_eq!(identity.platform, "darwin");
        assert_eq!(identity.arch, "arm64");
        assert_eq!(node_platform_label("windows"), "win32");
        assert_eq!(node_arch_label("x86_64"), "x64");
    }
}
