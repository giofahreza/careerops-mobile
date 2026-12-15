use std::{collections::BTreeMap, fs, path::Path};

use axum::{
    Json,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{Datelike, Local, NaiveDate, SecondsFormat, Utc};
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;

use crate::{AppState, profile};

const DEFAULT_MAX_AGE_MONTHS: u64 = 12;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone)]
struct Row {
    values: serde_yaml_ng::Mapping,
    container: String,
    index: usize,
    synthesized_jurisdiction: Option<String>,
}

struct Table {
    file: String,
    document: YamlValue,
}

pub async fn get(State(state): State<AppState>, request: Request<axum::body::Body>) -> Response {
    let query = match parse_query(request.uri().query().unwrap_or_default()) {
        Ok(query) => query,
        Err(message) => return bad_request(message),
    };

    let today = match query.today {
        Some(value) => match parse_iso_date(&value) {
            Some(date) => date,
            None => return bad_request("Invalid today value — expected YYYY-MM-DD"),
        },
        None => Local::now().date_naive(),
    };

    let Some(data_root) = state.data_root.as_deref() else {
        return bad_request(
            state
                .data_root_refusal
                .as_deref()
                .unwrap_or("data root refused"),
        );
    };
    let Some(code_root) = state.code_root.as_deref() else {
        return bad_request("code root refused");
    };

    let (configured_months, config_warning) =
        load_config_max_age(data_root, state.profile_override.as_deref());
    let max_age_months = query
        .max_age_months
        .or(configured_months)
        .unwrap_or(DEFAULT_MAX_AGE_MONTHS);

    let (tables, mut warnings) = match load_tables(&code_root.join("templates")) {
        Ok(result) => result,
        Err(message) => return internal_error(&message),
    };
    if let Some(warning) = config_warning {
        warnings.insert(0, warning);
    }

    let mut findings = Vec::new();
    let mut tables_scanned = 0usize;
    let mut rows_checked = 0usize;
    for table in &tables {
        let rows = extract_rows(&table.document);
        if rows.is_empty() {
            continue;
        }
        tables_scanned += 1;
        check_rows(
            &table.file,
            rows,
            today,
            max_age_months,
            &mut rows_checked,
            &mut findings,
            &mut warnings,
        );
    }

    let exit_code = if findings.iter().any(|finding| finding["type"] == "expired") {
        1
    } else {
        0
    };
    Json(json!({
        "generatedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "today": format_date(today),
        "maxAgeMonths": max_age_months,
        "tablesScanned": tables_scanned,
        "rowsChecked": rows_checked,
        "findings": findings,
        "warnings": warnings,
        "exitCode": exit_code,
    }))
    .into_response()
}

struct Query {
    today: Option<String>,
    max_age_months: Option<u64>,
}

fn parse_query(query: &str) -> Result<Query, &'static str> {
    let mut values = BTreeMap::<String, String>::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if matches!(key.as_ref(), "today" | "maxAgeMonths")
            && values
                .insert(key.into_owned(), value.into_owned())
                .is_some()
        {
            return Err("Duplicate query parameter");
        }
    }
    let today = values.remove("today");
    let max_age_months = match values.remove("maxAgeMonths") {
        Some(value) => Some(
            parse_positive_int(&value)
                .ok_or("Invalid maxAgeMonths value — expected a safe positive integer")?,
        ),
        None => None,
    };
    Ok(Query {
        today,
        max_age_months,
    })
}

fn parse_positive_int(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let parsed = value.parse::<u64>().ok()?;
    (parsed > 0 && parsed <= MAX_SAFE_INTEGER).then_some(parsed)
}

fn parse_yaml_positive_int(value: &YamlValue) -> Option<u64> {
    match value {
        YamlValue::String(value) => parse_positive_int(value),
        YamlValue::Number(value) => {
            if let Some(integer) = value.as_u64() {
                return (integer > 0 && integer <= MAX_SAFE_INTEGER).then_some(integer);
            }
            let number = value.as_f64()?;
            (number.is_finite()
                && number.fract() == 0.0
                && number > 0.0
                && number <= MAX_SAFE_INTEGER as f64)
                .then_some(number as u64)
        }
        _ => None,
    }
}

fn load_config_max_age(
    data_root: &Path,
    profile_override: Option<&Path>,
) -> (Option<u64>, Option<Value>) {
    let profile_file = profile::profile_path(data_root, profile_override);
    let Ok(bytes) = fs::read(profile_file) else {
        return (None, None);
    };
    let source = crate::storage::decode_utf8_lossy(&bytes);
    let Ok(profile) = profile::parse_yaml(&source) else {
        return (None, None);
    };
    let setting = profile
        .as_mapping()
        .and_then(|mapping| mapping.get(YamlValue::String("table_freshness".to_owned())))
        .and_then(YamlValue::as_mapping)
        .and_then(|mapping| mapping.get(YamlValue::String("max_age_months".to_owned())));
    let Some(setting) = setting else {
        return (None, None);
    };
    if let Some(months) = parse_yaml_positive_int(setting) {
        return (Some(months), None);
    }
    let raw = serde_json::to_value(setting).unwrap_or(Value::Null);
    let raw_display = serde_json::to_string(&raw).unwrap_or_else(|_| "null".to_owned());
    (
        None,
        Some(json!({
            "type":"warning",
            "file":"config/profile.yml",
            "jurisdiction":null,
            "field":"table_freshness.max_age_months",
            "detail":format!("invalid value {raw_display} — expected a safe positive integer (whole months); using default {DEFAULT_MAX_AGE_MONTHS}"),
        })),
    )
}

fn load_tables(templates: &Path) -> Result<(Vec<Table>, Vec<Value>), String> {
    let entries = match fs::read_dir(templates) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => return Err(format!("could not read templates directory: {error}")),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("could not read templates directory: {error}"))?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !(name.to_ascii_lowercase().ends_with(".yml")
            || name.to_ascii_lowercase().ends_with(".yaml"))
        {
            continue;
        }
        paths.push((name.to_owned(), path));
    }
    paths.sort_by(|left, right| left.0.cmp(&right.0));

    let mut tables = Vec::new();
    let mut warnings = Vec::new();
    for (file, path) in paths {
        let parsed = fs::read_to_string(&path)
            .map_err(|error| error.to_string())
            .and_then(|source| profile::parse_yaml(&source).map_err(|error| error.to_string()));
        match parsed {
            Ok(document) => tables.push(Table { file, document }),
            Err(error) => warnings.push(json!({
                "type":"warning",
                "file":file,
                "jurisdiction":null,
                "field":null,
                "detail":format!("YAML parse error — file skipped: {}", error.lines().next().unwrap_or("unknown error")),
            })),
        }
    }
    Ok((tables, warnings))
}

fn extract_rows(document: &YamlValue) -> Vec<Row> {
    match document {
        YamlValue::Sequence(items) => {
            if !items.iter().any(|item| {
                item.as_mapping().is_some_and(|mapping| {
                    mapping.contains_key(YamlValue::String("as_of".to_owned()))
                })
            }) {
                return Vec::new();
            }
            items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    item.as_mapping().map(|values| Row {
                        values: values.clone(),
                        container: "(top-level)".to_owned(),
                        index,
                        synthesized_jurisdiction: None,
                    })
                })
                .collect()
        }
        YamlValue::Mapping(top_level) => {
            let mut rows = Vec::new();
            for (key, value) in top_level {
                let container = yaml_key_string(key);
                match value {
                    YamlValue::Sequence(items)
                        if items.iter().any(|item| {
                            item.as_mapping().is_some_and(|mapping| {
                                mapping.contains_key(YamlValue::String("as_of".to_owned()))
                            })
                        }) =>
                    {
                        rows.extend(items.iter().enumerate().filter_map(|(index, item)| {
                            item.as_mapping().map(|values| Row {
                                values: values.clone(),
                                container: container.clone(),
                                index,
                                synthesized_jurisdiction: None,
                            })
                        }));
                    }
                    YamlValue::Mapping(entries)
                        if entries.values().any(|entry| {
                            entry.as_mapping().is_some_and(|mapping| {
                                mapping.contains_key(YamlValue::String("as_of".to_owned()))
                            })
                        }) =>
                    {
                        let children = entries
                            .iter()
                            .filter_map(|(key, entry)| {
                                entry.as_mapping().map(|mapping| (key, mapping))
                            })
                            .collect::<Vec<_>>();
                        rows.extend(children.into_iter().enumerate().map(
                            |(index, (key, values))| {
                                Row {
                                    values: values.clone(),
                                    container: container.clone(),
                                    index,
                                    synthesized_jurisdiction: (!values.contains_key(
                                        YamlValue::String("jurisdiction".to_owned()),
                                    ))
                                    .then(|| yaml_key_string(key)),
                                }
                            },
                        ));
                    }
                    _ => {}
                }
            }
            rows
        }
        _ => Vec::new(),
    }
}

fn yaml_key_string(key: &YamlValue) -> String {
    match key {
        YamlValue::String(value) => value.clone(),
        YamlValue::Null => "null".to_owned(),
        YamlValue::Bool(value) => value.to_string(),
        YamlValue::Number(value) => value.to_string(),
        _ => format!("{key:?}"),
    }
}

fn check_rows(
    file: &str,
    rows: Vec<Row>,
    today: NaiveDate,
    max_age_months: u64,
    rows_checked: &mut usize,
    findings: &mut Vec<Value>,
    warnings: &mut Vec<Value>,
) {
    let months_since_year_zero = i64::from(today.year()) * 12 + i64::from(today.month0());
    let review_cutoff = if max_age_months as u128 > months_since_year_zero as u128 {
        None
    } else {
        add_months(today, -(max_age_months as i64))
    };

    for row in rows {
        let jurisdiction = row
            .values
            .get(YamlValue::String("jurisdiction".to_owned()))
            .filter(|value| !matches!(value, YamlValue::Null))
            .and_then(YamlValue::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or(row.synthesized_jurisdiction)
            .unwrap_or_else(|| format!("{}[{}]", row.container, row.index));

        if !row
            .values
            .contains_key(YamlValue::String("as_of".to_owned()))
        {
            warnings.push(warning(
                file,
                Some(&jurisdiction),
                "as_of",
                "row is missing the mandatory as_of field — every jurisdiction row must carry one (quoted YYYY-MM-DD); row skipped",
            ));
            continue;
        }
        let raw_as_of = row
            .values
            .get(YamlValue::String("as_of".to_owned()))
            .unwrap_or(&YamlValue::Null);
        let Some(as_of) = parse_yaml_date(raw_as_of) else {
            let raw =
                serde_json::to_string(&serde_json::to_value(raw_as_of).unwrap_or(Value::Null))
                    .unwrap_or_else(|_| "null".to_owned());
            warnings.push(warning(
                file,
                Some(&jurisdiction),
                "as_of",
                &format!("malformed as_of value {raw} — expected quoted YYYY-MM-DD; row skipped"),
            ));
            continue;
        };

        let next_effective_value = row
            .values
            .get(YamlValue::String("next_effective".to_owned()));
        let next_effective = match next_effective_value {
            None | Some(YamlValue::Null) => None,
            Some(value) => match parse_yaml_date(value) {
                Some(date) => Some(date),
                None => {
                    let raw =
                        serde_json::to_string(&serde_json::to_value(value).unwrap_or(Value::Null))
                            .unwrap_or_else(|_| "null".to_owned());
                    warnings.push(warning(
                        file,
                        Some(&jurisdiction),
                        "next_effective",
                        &format!("malformed next_effective value {raw} — expected quoted YYYY-MM-DD; row skipped"),
                    ));
                    continue;
                }
            },
        };

        *rows_checked += 1;
        let sources = row
            .values
            .get(YamlValue::String("sources".to_owned()))
            .filter(|value| !matches!(value, YamlValue::Null))
            .or_else(|| row.values.get(YamlValue::String("source".to_owned())))
            .map(|value| serde_json::to_value(value).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);

        if let Some(next_effective) = next_effective
            && today >= next_effective
            && as_of < next_effective
        {
            findings.push(json!({
                "type":"expired",
                "file":file,
                "jurisdiction":jurisdiction,
                "field":"next_effective",
                "detail":format!("next_effective {} has passed (today {}) and the row was last verified {} — the pre-announced change arrived but the table was not updated", format_date(next_effective), format_date(today), format_date(as_of)),
                "sources":sources,
            }));
        }
        if review_cutoff.is_some_and(|cutoff| as_of < cutoff) {
            let cutoff = review_cutoff.expect("checked above");
            findings.push(json!({
                "type":"review-due",
                "file":file,
                "jurisdiction":jurisdiction,
                "field":"as_of",
                "detail":format!("as_of {} is older than {max_age_months} months (review cutoff {})", format_date(as_of), format_date(cutoff)),
                "sources":sources,
            }));
        }
    }
}

fn warning(file: &str, jurisdiction: Option<&str>, field: &str, detail: &str) -> Value {
    json!({
        "type":"warning",
        "file":file,
        "jurisdiction":jurisdiction,
        "field":field,
        "detail":detail,
    })
}

fn parse_yaml_date(value: &YamlValue) -> Option<NaiveDate> {
    let text = match value {
        YamlValue::String(value) => value.trim(),
        _ => return None,
    };
    parse_iso_date(text)
}

fn parse_iso_date(value: &str) -> Option<NaiveDate> {
    let value = value.trim();
    if value.len() != 10
        || !value.is_ascii()
        || !value.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
    {
        return None;
    }
    let year = value.get(..4)?.parse::<i32>().ok()?;
    let month = value.get(5..7)?.parse::<u32>().ok()?;
    let day = value.get(8..10)?.parse::<u32>().ok()?;
    NaiveDate::from_ymd_opt(year, month, day).filter(|date| format_date(*date) == value)
}

fn format_date(value: NaiveDate) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        value.year(),
        value.month(),
        value.day()
    )
}

fn add_months(date: NaiveDate, delta: i64) -> Option<NaiveDate> {
    let month_index = i64::from(date.year()) * 12 + i64::from(date.month0()) + delta;
    if month_index < 0 {
        return None;
    }
    let year = i32::try_from(month_index.div_euclid(12)).ok()?;
    let month = u32::try_from(month_index.rem_euclid(12) + 1).ok()?;
    let next_month = if month == 12 {
        NaiveDate::from_ymd_opt(year.checked_add(1)?, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)?
    };
    let last_day = (next_month - chrono::Days::new(1)).day();
    NaiveDate::from_ymd_opt(year, month, date.day().min(last_day))
}

fn bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error":message}))).into_response()
}

fn internal_error(message: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error":message})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac_322_extracts_array_and_mapping_rows_with_missing_dates() {
        let document: YamlValue = serde_yaml_ng::from_str(
            "rows:\n  - jurisdiction: XX-ONE\n    as_of: '2026-01-01'\n  - jurisdiction: XX-MISSING\n    rule: absent\nregions:\n  XX-MAP:\n    as_of: '2026-01-01'\n  XX-MAP-MISSING:\n    rule: absent\n",
        )
        .unwrap();
        let rows = extract_rows(&document);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[2].synthesized_jurisdiction.as_deref(), Some("XX-MAP"));
        assert_eq!(
            rows[3].synthesized_jurisdiction.as_deref(),
            Some("XX-MAP-MISSING")
        );
    }

    #[test]
    fn ac_322_clamps_utc_months_and_rejects_unsafe_thresholds() {
        let march_31 = parse_iso_date("2026-03-31").unwrap();
        assert_eq!(format_date(add_months(march_31, -1).unwrap()), "2026-02-28");
        let year_0099 = parse_iso_date("0099-03-31").unwrap();
        assert_eq!(
            format_date(add_months(year_0099, -1).unwrap()),
            "0099-02-28"
        );
        assert_eq!(parse_positive_int("6.5"), None);
        assert_eq!(parse_positive_int("9007199254740992"), None);
        assert_eq!(
            parse_positive_int("9007199254740991"),
            Some(MAX_SAFE_INTEGER)
        );
        assert_eq!(parse_iso_date("2026-02-30"), None);
    }
}
