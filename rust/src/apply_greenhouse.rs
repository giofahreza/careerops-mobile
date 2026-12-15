use std::{collections::HashMap, sync::LazyLock, time::Duration};

use regex::Regex;
use serde_json::{Value, json};
use url::Url;

const GREENHOUSE_SCHEMA_BASE: &str = "https://boards-api.greenhouse.io/v1/boards";
const GREENHOUSE_SCHEMA_TIMEOUT: Duration = Duration::from_secs(8);

static GREENHOUSE_JOB_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/([^/]+)/jobs/(\d+)").expect("valid Greenhouse path regex"));

#[derive(Clone, Debug, PartialEq)]
struct GreenhousePosting {
    token: String,
    job_id: String,
}

#[derive(Clone, Debug, PartialEq)]
struct GreenhouseField {
    label: String,
    field_type: &'static str,
    required: bool,
    options: Vec<String>,
}

type GreenhouseSchema = HashMap<String, GreenhouseField>;

pub(crate) async fn enrich_fields(raw_url: &str, fields: &mut [Value]) {
    enrich_fields_with_api(GREENHOUSE_SCHEMA_BASE, raw_url, fields).await;
}

async fn enrich_fields_with_api(api_base: &str, raw_url: &str, fields: &mut [Value]) {
    let Some(posting) = parse_greenhouse_url(raw_url) else {
        return;
    };
    let Some(schema) = fetch_greenhouse_schema(api_base, &posting.token, &posting.job_id).await
    else {
        return;
    };
    apply_greenhouse_schema(fields, &schema);
}

fn parse_greenhouse_url(raw_url: &str) -> Option<GreenhousePosting> {
    let url = Url::parse(raw_url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host != "greenhouse.io" && !host.ends_with(".greenhouse.io") {
        return None;
    }
    if let Some(captures) = GREENHOUSE_JOB_PATH.captures(url.path()) {
        return Some(GreenhousePosting {
            token: captures.get(1)?.as_str().to_owned(),
            job_id: captures.get(2)?.as_str().to_owned(),
        });
    }
    let query_value = |name: &str| {
        url.query_pairs()
            .find_map(|(key, value)| (key == name).then(|| value.into_owned()))
    };
    let token = query_value("for").filter(|value| !value.is_empty())?;
    let job_id = query_value("token").filter(|value| !value.is_empty())?;
    Some(GreenhousePosting { token, job_id })
}

async fn fetch_greenhouse_schema(
    api_base: &str,
    token: &str,
    job_id: &str,
) -> Option<GreenhouseSchema> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(GREENHOUSE_SCHEMA_TIMEOUT)
        .build()
        .ok()?;
    let endpoint = format!(
        "{}/{}/jobs/{}?questions=true",
        api_base.trim_end_matches('/'),
        encode_uri_component(token),
        encode_uri_component(job_id)
    );
    let response = client
        .get(endpoint)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    parse_greenhouse_schema(&response.json::<Value>().await.ok()?)
}

fn parse_greenhouse_schema(data: &Value) -> Option<GreenhouseSchema> {
    let questions = match data.get("questions") {
        None | Some(Value::Null) => return None,
        Some(Value::Array(questions)) => questions,
        Some(_) => return None,
    };
    let mut schema = HashMap::new();
    for question in questions {
        let question = question.as_object()?;
        let label = match question.get("label") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(label)) => clean_question_label(label),
            Some(_) => return None,
        };
        let required = question.get("required").is_some_and(json_truthy);
        let fields = match question.get("fields") {
            None | Some(Value::Null) => continue,
            Some(Value::Array(fields)) => fields,
            Some(_) => return None,
        };
        for field in fields {
            let field = field.as_object()?;
            let name = match field.get("name") {
                None | Some(Value::Null) => continue,
                Some(Value::String(name)) if !name.is_empty() => name.clone(),
                Some(Value::String(_)) | Some(Value::Number(_)) | Some(Value::Bool(_)) => continue,
                Some(_) => continue,
            };
            let source_type = field
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let field_type = match source_type {
                "textarea" => "textarea",
                "input_file" => "file",
                "multi_value_single_select"
                | "multi_value_multi_select"
                | "multi_select"
                | "single_select" => "select",
                "boolean" => "radio",
                _ => "text",
            };
            let values: &[Value] = match field.get("values") {
                None | Some(Value::Null) => &[],
                Some(Value::Array(values)) => values,
                Some(_) => return None,
            };
            let mut options = Vec::new();
            for value in values {
                let value = value.as_object()?;
                let option = match value.get("label") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(label)) => label.trim().to_owned(),
                    Some(_) => return None,
                };
                if !option.is_empty() {
                    options.push(option);
                }
            }
            let entry = GreenhouseField {
                label: label.clone(),
                field_type,
                required,
                options,
            };
            schema.insert(name, entry.clone());
            if !label.is_empty() {
                schema.insert(format!("label:{}", label.to_lowercase()), entry);
            }
        }
    }
    (!schema.is_empty()).then_some(schema)
}

fn apply_greenhouse_schema(fields: &mut [Value], schema: &GreenhouseSchema) {
    for field in fields {
        let Some(field_object) = field.as_object_mut() else {
            continue;
        };
        let hit = field_string(field_object.get("nativeName"))
            .and_then(|name| schema.get(name))
            .or_else(|| field_string(field_object.get("nativeId")).and_then(|id| schema.get(id)))
            .or_else(|| {
                field_string(field_object.get("label"))
                    .map(|label| format!("label:{}", label.to_lowercase()))
                    .and_then(|key| schema.get(&key))
            });
        let Some(hit) = hit else {
            continue;
        };
        if !hit.label.is_empty() {
            field_object.insert("label".to_owned(), Value::String(hit.label.clone()));
        }
        field_object.insert("type".to_owned(), Value::String(hit.field_type.to_owned()));
        if !hit.options.is_empty() {
            field_object.insert("options".to_owned(), json!(hit.options));
        }
        if hit.required {
            field_object.insert("required".to_owned(), Value::Bool(true));
        }
    }
}

fn clean_question_label(label: &str) -> String {
    let without_trailing_space = label.trim_end();
    let without_stars = without_trailing_space.trim_end_matches('*');
    if without_stars.len() != without_trailing_space.len() {
        without_stars.trim_end().to_owned()
    } else {
        label.trim().to_owned()
    }
}

fn field_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};

    use axum::{
        Json, Router,
        body::Body,
        extract::State,
        http::{Request, StatusCode},
        response::{IntoResponse, Response},
        routing::get,
    };
    use serde_json::{Value, json};
    use tokio::{net::TcpListener, task::JoinHandle};

    use super::*;

    #[test]
    fn ac_361_greenhouse_url_parsing_matches_legacy_board_and_embed_forms() {
        assert_eq!(
            parse_greenhouse_url("https://boards.greenhouse.io/acme/jobs/123?gh_src=mail"),
            Some(GreenhousePosting {
                token: "acme".to_owned(),
                job_id: "123".to_owned()
            })
        );
        assert_eq!(
            parse_greenhouse_url("https://job-boards.eu.greenhouse.io/acme-eu/jobs/456/"),
            Some(GreenhousePosting {
                token: "acme-eu".to_owned(),
                job_id: "456".to_owned()
            })
        );
        assert_eq!(
            parse_greenhouse_url("https://boards.greenhouse.io/embed/job_app?for=acme&token=789"),
            Some(GreenhousePosting {
                token: "acme".to_owned(),
                job_id: "789".to_owned()
            })
        );
        assert_eq!(
            parse_greenhouse_url("https://boards.greenhouse.io.evil.test/acme/jobs/123"),
            None
        );
        assert_eq!(
            parse_greenhouse_url("https://boards.greenhouse.io/embed/job_board?for=acme&token=789"),
            Some(GreenhousePosting {
                token: "acme".to_owned(),
                job_id: "789".to_owned()
            })
        );
        assert_eq!(
            parse_greenhouse_url("https://boards.greenhouse.io/embed/job_app?for=acme"),
            None
        );
    }

    struct FixtureState {
        status: StatusCode,
        payload: Value,
        raw_body: Option<String>,
        requests: StdMutex<Vec<(String, String, String)>>,
    }

    async fn greenhouse_fixture(
        State(state): State<Arc<FixtureState>>,
        request: Request<Body>,
    ) -> Response {
        state.requests.lock().unwrap().push((
            request.uri().path().to_owned(),
            request.uri().query().unwrap_or_default().to_owned(),
            request
                .headers()
                .get(axum::http::header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned(),
        ));
        if let Some(body) = &state.raw_body {
            Response::builder()
                .status(state.status)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.clone()))
                .unwrap()
        } else {
            (state.status, Json(state.payload.clone())).into_response()
        }
    }

    async fn fixture_server_with_raw_body(
        status: StatusCode,
        payload: Value,
        raw_body: Option<String>,
    ) -> (String, Arc<FixtureState>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(FixtureState {
            status,
            payload,
            raw_body,
            requests: StdMutex::new(Vec::new()),
        });
        let app = Router::new()
            .route("/v1/boards/{token}/jobs/{job_id}", get(greenhouse_fixture))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}/v1/boards"), state, task)
    }

    async fn fixture_server(
        status: StatusCode,
        payload: Value,
    ) -> (String, Arc<FixtureState>, JoinHandle<()>) {
        fixture_server_with_raw_body(status, payload, None).await
    }

    #[tokio::test]
    async fn ac_361_schema_enrichment_maps_fields_and_preserves_unmatched_metadata() {
        let payload = json!({
            "questions": [
                {"label":"Will you require sponsorship? *  ","required":true,"fields":[
                    {"name":"question_1","type":"boolean","values":[{"label":"Yes"},{"label":"No"}]}
                ]},
                {"label":"Locations **","required":false,"fields":[
                    {"name":"question_2","type":"multi_value_multi_select","values":[{"label":"Remote"},{"label":"  "},{"label":"Springfield"}]}
                ]},
                {"label":"How did you hear about us?","required":true,"fields":[
                    {"name":"question_3","type":"input_text"}
                ]}
            ]
        });
        let (api_base, state, server) = fixture_server(StatusCode::OK, payload).await;
        let mut fields = vec![
            json!({"id":"a","nativeName":"question_1","type":"text","label":"Sponsorship","required":false,"combobox":true,"framePath":[0,1]}),
            json!({"id":"b","nativeId":"question_2","type":"text","label":"Where?","required":true}),
            json!({"id":"c","type":"text","label":"how did you hear about us?","required":false}),
            json!({"id":"d","nativeName":"missing","type":"text","label":"Unmatched","required":false,"options":["existing"]}),
        ];
        enrich_fields_with_api(
            &api_base,
            "https://boards.greenhouse.io/acme/jobs/123",
            &mut fields,
        )
        .await;

        assert_eq!(fields[0]["label"], "Will you require sponsorship?");
        assert_eq!(fields[0]["type"], "radio");
        assert_eq!(fields[0]["required"], true);
        assert_eq!(fields[0]["options"], json!(["Yes", "No"]));
        assert_eq!(fields[0]["combobox"], true);
        assert_eq!(fields[0]["framePath"], json!([0, 1]));
        assert_eq!(fields[1]["label"], "Locations");
        assert_eq!(fields[1]["type"], "select");
        assert_eq!(
            fields[1]["required"], true,
            "schema false does not demote required controls"
        );
        assert_eq!(fields[1]["options"], json!(["Remote", "Springfield"]));
        assert_eq!(fields[2]["label"], "How did you hear about us?");
        assert_eq!(fields[2]["required"], true);
        assert_eq!(fields[3]["label"], "Unmatched");
        assert_eq!(fields[3]["options"], json!(["existing"]));
        assert_eq!(
            state.requests.lock().unwrap().as_slice(),
            &[(
                "/v1/boards/acme/jobs/123".to_owned(),
                "questions=true".to_owned(),
                "application/json".to_owned()
            )]
        );
        server.abort();
    }

    #[tokio::test]
    async fn ac_361_schema_failures_leave_fields_unchanged() {
        let (api_base, _, server) =
            fixture_server(StatusCode::INTERNAL_SERVER_ERROR, json!({})).await;
        let mut fields = vec![json!({
            "id":"f1","nativeName":"question_1","type":"text","label":"Original",
            "required":false,"options":["old"],"framePath":[0]
        })];
        let original = fields.clone();
        enrich_fields_with_api(
            &api_base,
            "https://boards.greenhouse.io/acme/jobs/123",
            &mut fields,
        )
        .await;
        assert_eq!(fields, original);
        server.abort();

        let (api_base, _, server) = fixture_server_with_raw_body(
            StatusCode::OK,
            json!({}),
            Some("not valid json".to_owned()),
        )
        .await;
        enrich_fields_with_api(
            &api_base,
            "https://boards.greenhouse.io/acme/jobs/123",
            &mut fields,
        )
        .await;
        assert_eq!(fields, original);
        server.abort();

        let malformed = parse_greenhouse_schema(&json!({"questions":"bad"}));
        assert!(malformed.is_none());
        assert!(parse_greenhouse_schema(&json!({"questions":[]})).is_none());
        let (api_base, _, server) = fixture_server(StatusCode::OK, json!({"questions":[]})).await;
        enrich_fields_with_api(
            &api_base,
            "https://boards.greenhouse.io/acme/jobs/123",
            &mut fields,
        )
        .await;
        assert_eq!(fields, original);
        server.abort();
    }

    #[test]
    fn encode_uri_component_matches_javascript_path_encoding() {
        assert_eq!(encode_uri_component("acme / tech"), "acme%20%2F%20tech");
        assert_eq!(encode_uri_component("é"), "%C3%A9");
        assert_eq!(encode_uri_component("A_B-1.2~"), "A_B-1.2~");
    }
}
