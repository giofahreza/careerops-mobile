use std::{
    env, fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use chrono::Local;
use sha2::{Digest, Sha256};
use tokio::{process::Command, time::timeout};
use url::Url;

/// Start a bounded, detached native-browser capture after a row enters
/// Interview. The tracker write is already committed and the caller has
/// released its lock; archive failures therefore cannot undo the status.
pub(crate) fn archive_after_interview(
    tracker_file: &Path,
    report_cell: &str,
    company: &str,
    role: &str,
    posting_url: &str,
) {
    let tracker_file = tracker_file.to_owned();
    let report_cell = report_cell.to_owned();
    let company = company.to_owned();
    let role = role.to_owned();
    let posting_url = posting_url.to_owned();
    tokio::spawn(async move {
        archive_after_interview_inner(&tracker_file, &report_cell, &company, &role, &posting_url)
            .await;
    });
}

async fn archive_after_interview_inner(
    tracker_file: &Path,
    report_cell: &str,
    company: &str,
    role: &str,
    posting_url: &str,
) {
    let workspace = workspace_root(tracker_file);
    let reports = workspace.join("reports");
    let jds = workspace.join("jds");
    let report_path = resolve_report_path(&workspace, &reports, report_cell);
    let report_number = report_path
        .as_deref()
        .and_then(|path| report_number_from_name(path.file_name()?.to_str()?))
        .or_else(|| report_number_from_cell(report_cell));

    if report_path.as_deref().is_some_and(embedded_job_description) {
        return;
    }
    let Some(report_number) = report_number else {
        return;
    };
    let company_slug = capture_slug(company);
    if has_report_capture(&jds, report_number, &company_slug) {
        return;
    }
    let Some(url) = safe_public_url(posting_url).await else {
        return;
    };
    let Some(browser) = browser_executable() else {
        eprintln!("JD archive trigger skipped: no supported browser executable is available");
        return;
    };

    if fs::create_dir_all(&jds).is_err() {
        return;
    }
    let output = archive_output_path(&jds, report_number, company, role, url.as_str());
    let Ok(addresses) = resolve_public_addresses(&url).await else {
        return;
    };
    if addresses.is_empty() {
        return;
    }
    let resolver_rules = host_resolver_rules(&url, &addresses);
    let profile = env::temp_dir().join(format!(
        "career-ops-jd-archive-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    if fs::create_dir(&profile).is_err() {
        return;
    }
    let mut command = Command::new(browser);
    command
        .arg("--headless")
        .arg("--disable-gpu")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg(format!("--host-resolver-rules={resolver_rules}"))
        .arg(format!("--print-to-pdf={}", output.display()))
        .arg(url.as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = fs::remove_dir_all(&profile);
            eprintln!("JD archive could not start (status change already succeeded): {error}");
            return;
        }
    };
    let duration = archive_timeout();
    tokio::spawn(async move {
        match timeout(duration, child.wait()).await {
            Ok(Ok(status)) if status.success() => {}
            Ok(Ok(status)) => eprintln!("JD archive browser exited with {status}"),
            Ok(Err(error)) => eprintln!("JD archive browser failed: {error}"),
            Err(_) => {
                let _ = child.kill().await;
                eprintln!(
                    "JD archive browser timed out after {}ms",
                    duration.as_millis()
                );
            }
        }
        let _ = fs::remove_dir_all(profile);
    });
}

fn workspace_root(tracker: &Path) -> PathBuf {
    let directory = tracker.parent().unwrap_or_else(|| Path::new("."));
    if directory.file_name().is_some_and(|name| name == "data") {
        directory.parent().unwrap_or(directory).to_owned()
    } else {
        directory.to_owned()
    }
}

fn resolve_report_path(workspace: &Path, reports: &Path, report_cell: &str) -> Option<PathBuf> {
    let raw = crate::posting_urls::first_markdown_link_target(report_cell)
        .unwrap_or_else(|| report_cell.trim().to_owned());
    if raw.is_empty() || matches!(raw.as_str(), "-" | "—") {
        return None;
    }
    let normalized = raw.trim_matches(['<', '>']).replace('\\', "/");
    let normalized = normalized.trim_start_matches("../");
    let candidate = if normalized.contains('/') {
        workspace.join(normalized)
    } else {
        reports.join(normalized)
    };
    let real_reports = fs::canonicalize(reports).ok()?;
    let real_candidate = fs::canonicalize(candidate).ok()?;
    (real_candidate.starts_with(&real_reports) && real_candidate.is_file())
        .then_some(real_candidate)
}

fn embedded_job_description(report: &Path) -> bool {
    let Ok(content) = fs::read_to_string(report) else {
        return false;
    };
    let lines: Vec<_> = content.lines().collect();
    let Some(start) = lines.iter().position(|line| {
        line.trim_start()
            .to_ascii_lowercase()
            .starts_with("## job description")
    }) else {
        return false;
    };
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| line.trim_start().starts_with("## "))
        .map_or(lines.len(), |(index, _)| index);
    let body = lines[start + 1..end].join("\n");
    let without_comments = strip_html_comments(&body);
    without_comments
        .chars()
        .filter(|character| !character.is_whitespace())
        .count()
        >= 40
        && !without_comments
            .contains("(the posting's full text, pasted verbatim — see requirement below)")
}

fn strip_html_comments(text: &str) -> String {
    let mut remaining = text;
    let mut output = String::new();
    while let Some(start) = remaining.find("<!--") {
        output.push_str(&remaining[..start]);
        let after = &remaining[start + 4..];
        let Some(end) = after.find("-->") else {
            return output;
        };
        remaining = &after[end + 3..];
    }
    output.push_str(remaining);
    output
}

fn report_number_from_name(name: &str) -> Option<u64> {
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || name.as_bytes().get(digits) != Some(&b'-') {
        return None;
    }
    name[..digits].parse().ok()
}

fn report_number_from_cell(report: &str) -> Option<u64> {
    let trimmed = report.trim();
    let label = trimmed.strip_prefix('[')?.split_once("](")?.0;
    if label.is_empty() || !label.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    label.parse().ok()
}

fn has_report_capture(jds: &Path, report_number: u64, company_slug: &str) -> bool {
    let Ok(entries) = fs::read_dir(jds) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        if !file_type.is_file() {
            return false;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(number) = report_number_from_name(&name) else {
            return false;
        };
        if number != report_number {
            return false;
        }
        let rest = name
            .split_once('-')
            .map(|(_, rest)| rest)
            .unwrap_or_default()
            .trim_start_matches(|character: char| {
                character.is_ascii_digit() || matches!(character, '-' | '_')
            });
        let rest = strip_capture_date(rest);
        let company_slug = if company_slug.is_empty() {
            "unknown"
        } else {
            company_slug
        };
        rest.to_ascii_lowercase()
            .starts_with(&company_slug.to_ascii_lowercase())
            && rest[company_slug.len()..]
                .chars()
                .next()
                .is_none_or(|next| matches!(next, '-' | '_' | '.'))
    })
}

fn strip_capture_date(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 11
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && matches!(bytes[10], b'_' | b'-')
    {
        &value[11..]
    } else {
        value
    }
}

fn capture_slug(text: &str) -> String {
    let mut output = String::new();
    let mut separator = false;
    for character in text.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            if separator && !output.is_empty() {
                output.push('-');
            }
            separator = false;
            output.push(character);
        } else if character.is_whitespace() || character == '_' || character == '-' {
            separator = true;
        }
        if output.len() >= 60 {
            break;
        }
    }
    while output.ends_with('-') {
        output.pop();
    }
    output
}

fn archive_output_path(jds: &Path, number: u64, company: &str, role: &str, url: &str) -> PathBuf {
    let company = capture_slug(company);
    let role = capture_slug(role);
    let date = Local::now().format("%Y-%m-%d");
    let digest = Sha256::digest(url.as_bytes());
    let hash = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let stem = format!("{number:03}-{date}_{company}_{role}_{hash}");
    let mut candidate = jds.join(format!("{stem}.pdf"));
    let mut suffix = 2;
    while candidate.exists() {
        candidate = jds.join(format!("{stem}-{suffix}.pdf"));
        suffix += 1;
    }
    candidate
}

fn browser_executable() -> Option<PathBuf> {
    if let Some(configured) = env::var_os("CAREER_OPS_BROWSER_EXECUTABLE") {
        let configured = PathBuf::from(configured);
        if configured.is_file() {
            return Some(configured);
        }
        return None;
    }
    let candidates = if cfg!(windows) {
        ["chrome.exe", "chromium.exe", "msedge.exe"]
    } else if cfg!(target_os = "macos") {
        ["Google Chrome", "chromium", "chromium-browser"]
    } else {
        ["chromium", "chromium-browser", "google-chrome"]
    };
    env::split_paths(&env::var_os("PATH")?).find_map(|directory| {
        candidates
            .iter()
            .map(|name| directory.join(name))
            .find(|candidate| candidate.is_file())
    })
}

async fn safe_public_url(value: &str) -> Option<Url> {
    let url = Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    if host.eq_ignore_ascii_case("localhost")
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return None;
    }
    Some(url)
}

async fn resolve_public_addresses(url: &Url) -> Result<Vec<SocketAddr>, ()> {
    let host = url.host_str().ok_or(())?;
    let port = url.port_or_known_default().ok_or(())?;
    if let Ok(address) = host.parse::<IpAddr>() {
        return is_public_ip(address)
            .then_some(vec![SocketAddr::new(address, port)])
            .ok_or(());
    }
    let addresses: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| ())?
        .collect();
    if addresses.is_empty() || addresses.iter().any(|address| !is_public_ip(address.ip())) {
        return Err(());
    }
    Ok(addresses)
}

fn is_public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, _, _] = address.octets();
    !address.is_unspecified()
        && !address.is_loopback()
        && !address.is_private()
        && !address.is_link_local()
        && !address.is_multicast()
        && !address.is_broadcast()
        && a != 0
        && !(a == 100 && (64..=127).contains(&b))
        && !(a == 192 && b == 0)
        && !(a == 198 && (b == 18 || b == 19))
        && a < 240
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if let Some(mapped) = address.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    !address.is_unspecified()
        && !address.is_loopback()
        && !address.is_multicast()
        && !(address.segments()[0] & 0xfe00 == 0xfc00)
        && !(address.segments()[0] & 0xffc0 == 0xfe80)
}

fn host_resolver_rules(url: &Url, addresses: &[SocketAddr]) -> String {
    let host = url.host_str().unwrap_or_default();
    let resolved = addresses
        .iter()
        .map(|address| address.ip().to_string())
        .collect::<Vec<_>>()
        .join(",");
    format!("MAP {host} {resolved}, MAP * ~NOTFOUND")
}

fn archive_timeout() -> Duration {
    let millis = env::var("CAREER_OPS_JD_ARCHIVE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(120_000)
        .clamp(100, 300_000);
    Duration::from_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::{
        capture_slug, is_public_ipv4, is_public_ipv6, report_number_from_cell,
        report_number_from_name, strip_capture_date,
    };

    #[test]
    fn ac_115_archive_names_and_report_numbers_keep_identity() {
        assert_eq!(report_number_from_name("001-acme-2026-01-01.md"), Some(1));
        assert_eq!(
            report_number_from_cell("[64](../reports/064-acme.md)"),
            Some(64)
        );
        assert_eq!(capture_slug("Acme, Inc."), "acme-inc");
        assert_eq!(
            strip_capture_date("2026-12-09_acme_engineer.pdf"),
            "acme_engineer.pdf"
        );
    }

    #[test]
    fn ac_115_archive_rejects_non_public_network_addresses() {
        assert!(!is_public_ipv4(std::net::Ipv4Addr::LOCALHOST));
        assert!(!is_public_ipv4(std::net::Ipv4Addr::new(192, 168, 1, 4)));
        assert!(is_public_ipv4(std::net::Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!is_public_ipv6(std::net::Ipv6Addr::LOCALHOST));
    }
}
