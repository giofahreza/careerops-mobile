//! Legacy-compatible `data/scan-runs.tsv` summaries for configured feed runs.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
    time::Duration,
};

use chrono::{SecondsFormat, Utc};
use serde_json::Value;

use crate::{AppState, followups_log, followups_log::FollowupsLockError};

const HEADER: &str = "timestamp\tstatus\tcompanies\tboards\tfound\tfiltered_title\tfiltered_tier\tfiltered_location\tfiltered_posting_age\tfiltered_salary\tfiltered_content\tfiltered_cooldown\tdupes\tnew_added\terrors\tfiltered_blacklist\tfiltered_visa\tfiltered_posted_date\tfiltered_country_eligibility\tboards_failed\tboards_recovered\n";

pub(crate) async fn append(
    state: &AppState,
    results: &[Value],
    errors: &[Value],
    added: usize,
    status: &str,
) -> Result<(), String> {
    let data_root = state.data_root.as_deref().ok_or_else(|| {
        state
            .data_root_refusal
            .clone()
            .unwrap_or_else(|| "data root refused".to_owned())
    })?;
    let path = data_root.join("data/scan-runs.tsv");
    let row = summary_row(results, errors, added, status);
    let result = followups_log::with_pipeline_lock(
        &path,
        Duration::from_secs(8),
        Duration::from_millis(80),
        || append_locked(&path, &row),
    )
    .await;
    match result {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(FollowupsLockError::Busy) => Err("scan-runs lock timeout".to_owned()),
        Err(FollowupsLockError::Io(error)) => Err(error.to_string()),
    }
}

fn summary_row(results: &[Value], errors: &[Value], added: usize, status: &str) -> String {
    let filtered_seen = sum(results, "filteredSeen");
    let filtered_duplicate_url = sum(results, "filteredDuplicateUrl");
    let columns = [
        Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        status.to_owned(),
        "0".to_owned(),
        results.len().saturating_add(errors.len()).to_string(),
        sum(results, "found").to_string(),
        sum(results, "filteredTitle").to_string(),
        sum(results, "filteredTier").to_string(),
        sum(results, "filteredLocation").to_string(),
        sum(results, "filteredPostingAge").to_string(),
        sum(results, "filteredSalary").to_string(),
        sum(results, "filteredContent").to_string(),
        sum(results, "filteredCooldown").to_string(),
        filtered_seen
            .saturating_add(filtered_duplicate_url)
            .to_string(),
        added.to_string(),
        errors.len().to_string(),
        sum(results, "filteredBlacklist").to_string(),
        sum(results, "filteredVisa").to_string(),
        "0".to_owned(),
        sum(results, "filteredCountryEligibility").to_string(),
        errors.len().to_string(),
        "0".to_owned(),
    ];
    format!("{}\n", columns.join("\t"))
}

fn sum(results: &[Value], field: &str) -> usize {
    results.iter().fold(0usize, |total, result| {
        let value = result
            .get(field)
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or_default();
        total.saturating_add(value)
    })
}

fn append_locked(path: &Path, row: &str) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "scan-runs path has no parent")
    })?;
    fs::create_dir_all(parent)?;
    if path.exists() {
        warn_on_header_mismatch(path)?;
    } else {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(HEADER.as_bytes())?;
    }

    let mut file = OpenOptions::new().read(true).append(true).open(path)?;
    let before = file.metadata()?.len();
    let needs_newline = if before == 0 {
        false
    } else {
        let mut last = [0_u8; 1];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        last[0] != b'\n'
    };
    let mut output = String::with_capacity(row.len() + usize::from(needs_newline));
    if needs_newline {
        output.push('\n');
    }
    output.push_str(row);
    if let Err(error) = file.write_all(output.as_bytes()) {
        if let Err(rollback) = file.set_len(before) {
            return Err(io::Error::other(format!(
                "scan-runs append failed ({error}) and rollback failed ({rollback})"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn warn_on_header_mismatch(path: &Path) -> io::Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut first_line = Vec::new();
    reader.read_until(b'\n', &mut first_line)?;
    let actual = String::from_utf8_lossy(&first_line);
    if actual != HEADER {
        eprintln!(
            "Warning: {} has a scan-runs.tsv header that differs from this build; the existing header was preserved.",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, sync::atomic::AtomicU64};

    use serde_json::json;

    use super::*;

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    fn temp_path() -> PathBuf {
        let id = NEXT_ROOT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!(
                "career-ops-scan-run-log-{}-{id}",
                std::process::id()
            ))
            .join("data/scan-runs.tsv")
    }

    #[tokio::test]
    async fn ac_393_appends_legacy_counters_and_repairs_unterminated_rows() {
        let path = temp_path();
        let root = path.parent().unwrap().parent().unwrap().to_path_buf();
        let state = crate::state_from_roots(Ok(crate::data_root::DataRoots {
            data_root: root.clone(),
            code_root: root.clone(),
        }));
        let results = [json!({
            "found": 20,
            "filteredTitle": 1,
            "filteredTier": 2,
            "filteredLocation": 3,
            "filteredPostingAge": 4,
            "filteredSalary": 5,
            "filteredContent": 6,
            "filteredCooldown": 7,
            "filteredSeen": 8,
            "filteredDuplicateUrl": 9,
            "filteredBlacklist": 10,
            "filteredVisa": 11,
            "filteredCountryEligibility": 12
        })];
        let errors = [json!({"provider":"remoteok","error":"outage"})];

        append(&state, &results, &errors, 13, "completed")
            .await
            .unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert!(first.starts_with(HEADER));
        let row = first
            .lines()
            .nth(1)
            .unwrap()
            .split('\t')
            .collect::<Vec<_>>();
        assert_eq!(row.len(), 21);
        assert!(row[0].ends_with('Z'));
        assert_eq!(row[1], "completed");
        assert_eq!(row[2], "0");
        assert_eq!(row[3], "2");
        assert_eq!(row[4], "20");
        assert_eq!(row[5], "1");
        assert_eq!(row[6], "2");
        assert_eq!(row[7], "3");
        assert_eq!(row[8], "4");
        assert_eq!(row[9], "5");
        assert_eq!(row[10], "6");
        assert_eq!(row[11], "7");
        assert_eq!(row[12], "17");
        assert_eq!(row[13], "13");
        assert_eq!(row[14], "1");
        assert_eq!(row[15], "10");
        assert_eq!(row[16], "11");
        assert_eq!(row[17], "0");
        assert_eq!(row[18], "12");
        assert_eq!(row[19], "1");
        assert_eq!(row[20], "0");

        fs::write(&path, first.trim_end_matches('\n')).unwrap();
        append(&state, &results, &errors, 13, "completed")
            .await
            .unwrap();
        let repaired = fs::read_to_string(&path).unwrap();
        assert_eq!(repaired.lines().count(), 3);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn ac_393_preserves_an_existing_header_even_when_it_is_outdated() {
        let path = temp_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "old\theader\nexisting row\n").unwrap();

        append_locked(
            &path,
            "timestamp\tcompleted\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\n",
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("old\theader\n"));
        assert!(text.contains("existing row\ntimestamp\tcompleted"));
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }
}
