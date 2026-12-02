//! Logs: OTLP log records at `/i/v1/logs` and `/v1/logs`, stored as PostHog's capture-logs stores them
//! (docs/compat/logs.md). Adapted from PostHog's `rust/capture-logs` (MIT, Copyright (c) 2023 PostHog).

pub mod api;

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::{Mutex, PoisonError};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use prost::Message;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use crate::http::AppState;
use crate::intake::cpu;
use crate::models::{LogRecord, LogResource};

/// Most bytes one request may carry, before or after decompression.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Most bytes of rows one request may build, counted as PostHog's capture-logs counts them.
const MAX_EXPANDED_BYTES: usize = 32 * 1024 * 1024;
const ROW_OVERHEAD_BYTES: usize = 256;
const ATTRIBUTE_OVERHEAD_BYTES: usize = 64;
/// Rows written per transaction, so other writes get their turn in between.
const ROWS_PER_TRANSACTION: usize = 1_000;
/// Timestamps further than this from now are replaced by the time received.
const MAX_SKEW_US: i64 = 24 * 3_600 * 1_000_000;

/// The arrival times handed out, and those of each project's requests not all stored yet.
static ARRIVALS: Mutex<Arrivals> = Mutex::new(Arrivals {
    last_us: 0,
    pending: BTreeMap::new(),
});

struct Arrivals {
    /// The latest time handed out, so that times never go back when the clock does.
    last_us: i64,
    /// `(project, observed_us)` → how many requests with that time are still being stored.
    pending: BTreeMap<(uuid::Uuid, i64), usize>,
}

impl Arrivals {
    fn lock() -> std::sync::MutexGuard<'static, Self> {
        ARRIVALS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&mut self) -> i64 {
        self.last_us = self.last_us.max(jiff::Timestamp::now().as_microsecond());
        self.last_us
    }
}

/// A request's logs from arrival until stored or dropped; its time is their `observed_us`.
pub(crate) struct Arrival {
    project: uuid::Uuid,
    pub(crate) observed_us: i64,
}

impl Arrival {
    pub(crate) fn new(project: uuid::Uuid) -> Self {
        let mut arrivals = Arrivals::lock();
        let observed_us = arrivals.now();
        *arrivals.pending.entry((project, observed_us)).or_default() += 1;
        Self {
            project,
            observed_us,
        }
    }
}

impl Drop for Arrival {
    fn drop(&mut self) {
        let mut arrivals = Arrivals::lock();
        let key = (self.project, self.observed_us);
        if let Some(count) = arrivals.pending.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                arrivals.pending.remove(&key);
            }
        }
    }
}

/// PostHog's `live_logs_checkpoint`: every log of `project` observed before it is stored. Take it
/// before reading, and the read sees them all; later arrivals are observed at it or after.
pub(crate) fn checkpoint(project: uuid::Uuid) -> i64 {
    let mut arrivals = Arrivals::lock();
    let earliest = arrivals
        .pending
        .range((project, i64::MIN)..=(project, i64::MAX))
        .next()
        .map(|((_, observed_us), _)| *observed_us);
    earliest.unwrap_or_else(|| arrivals.now())
}

/// The lowest v7 uuid of the millisecond `us` falls in; rows observed at `us` or later sort at or above it.
pub(crate) fn first_uuid_at(us: i64) -> uuid::Uuid {
    let millis = u64::try_from(us.div_euclid(1_000)).unwrap_or(0);
    let mut bytes = [0; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    uuid::Uuid::from_bytes(bytes)
}

pub fn routes() -> Router<AppState> {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::mirror_request())
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers(AllowHeaders::mirror_request())
        .allow_credentials(true);
    Router::new()
        .route("/i/v1/logs", post(export).options(options))
        .route("/i/v1/logs/", post(export).options(options))
        .route("/v1/logs", post(export).options(options))
        .layer(cors)
}

async fn options() -> Json<Value> {
    Json(json!({}))
}

fn error(status: StatusCode, message: &str) -> Response {
    Refusal(status, message.to_owned()).into_response()
}

fn refusal(status: StatusCode, message: &str) -> Refusal {
    Refusal(status, message.to_owned())
}

/// A refused request: its status, and the message of its `{"error": …}` body (none when empty).
#[derive(Debug)]
pub(crate) struct Refusal(pub StatusCode, pub String);

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        if self.1.is_empty() {
            return self.0.into_response();
        }
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

/// The project token: the `Authorization` header when there is one (with or without `Bearer `), else `?token=`.
fn token(headers: &HeaderMap, query: &Map<String, Value>) -> Result<String, Refusal> {
    let token = match headers.get(header::AUTHORIZATION) {
        Some(value) => {
            let value = value.to_str().unwrap_or_default();
            value
                .rsplit("Bearer ")
                .next()
                .unwrap_or(value)
                .trim()
                .to_owned()
        }
        None => match query.get("token").and_then(Value::as_str) {
            Some(token) => token.trim().to_owned(),
            None => return Err(refusal(StatusCode::UNAUTHORIZED, "No token provided")),
        },
    };
    let reason = if token.is_empty() {
        Some("empty")
    } else if token.len() > 64 {
        Some("too_long")
    } else if !token.is_ascii() {
        Some("not_ascii")
    } else if token.starts_with("phx_") {
        Some("personal_api_key")
    } else if token.contains('\0') {
        Some("null_byte")
    } else {
        None
    };
    match reason {
        Some(reason) => Err(refusal(
            StatusCode::UNAUTHORIZED,
            &format!(
                "Invalid project API key ({reason}). Use your project API key, which you can find in your project settings."
            ),
        )),
        None => Ok(token),
    }
}

/// The body, gunzipped when `Content-Encoding`, posthog-js's `?compression=` or gzip's magic says so.
fn decompress(
    headers: &HeaderMap,
    query: &Map<String, Value>,
    body: &[u8],
) -> Result<Vec<u8>, Refusal> {
    let mut encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if encoding.is_empty()
        && matches!(
            query.get("compression").and_then(Value::as_str),
            Some("gzip-js" | "gzip")
        )
    {
        encoding = "gzip".to_owned();
    }
    let limit = MAX_BODY_BYTES as u64 + 1;
    let mut out = Vec::new();
    let read = match encoding.as_str() {
        "gzip" | "x-gzip" => flate2::read::GzDecoder::new(body)
            .take(limit)
            .read_to_end(&mut out),
        "deflate" => flate2::read::ZlibDecoder::new(body)
            .take(limit)
            .read_to_end(&mut out),
        "" | "identity" if body.starts_with(&[0x1f, 0x8b]) => flate2::read::GzDecoder::new(body)
            .take(limit)
            .read_to_end(&mut out),
        "" | "identity" => return Ok(body.to_vec()),
        _ => return Err(Refusal(StatusCode::UNSUPPORTED_MEDIA_TYPE, String::new())),
    };
    read.map_err(|problem| {
        refusal(
            StatusCode::BAD_REQUEST,
            &format!("Failed to decompress the body: {problem}"),
        )
    })?;
    if out.len() > MAX_BODY_BYTES {
        return Err(refusal(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The request is larger than 2 MiB once decompressed.",
        ));
    }
    Ok(out)
}

/// OTLP protobuf, else OTLP/JSON, else JSON lines of requests.
fn decode(body: &[u8]) -> Result<ExportLogsServiceRequest, Refusal> {
    let protobuf = match ExportLogsServiceRequest::decode(body) {
        Ok(request) if !request.resource_logs.is_empty() || body.is_empty() => return Ok(request),
        Ok(_) => "no resource logs".to_owned(),
        Err(problem) => problem.to_string(),
    };
    let json_error = match serde_json::from_slice::<Value>(body) {
        Ok(value) => match serde_json::from_value::<ExportLogsServiceRequest>(patch(value)) {
            Ok(request) => return Ok(request),
            Err(problem) => problem.to_string(),
        },
        Err(problem) => problem.to_string(),
    };
    let mut merged = ExportLogsServiceRequest::default();
    let lines: Vec<&[u8]> = body
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .collect();
    if lines.len() > 1 {
        for line in lines {
            let value: Value =
                serde_json::from_slice(line).map_err(|_| decode_error(&json_error, &protobuf))?;
            let request: ExportLogsServiceRequest = serde_json::from_value(patch(value))
                .map_err(|_| decode_error(&json_error, &protobuf))?;
            merged.resource_logs.extend(request.resource_logs);
        }
        return Ok(merged);
    }
    Err(decode_error(&json_error, &protobuf))
}

fn decode_error(json: &str, protobuf: &str) -> Refusal {
    refusal(
        StatusCode::BAD_REQUEST,
        &format!("Failed to decode JSON: {json} or Protobuf: {protobuf}"),
    )
}

/// `"value": {}` and `"body": {}` mean no value, which the OTLP types can't read as an empty `AnyValue`.
fn patch(mut value: Value) -> Value {
    fn walk(value: &mut Value) {
        match value {
            Value::Object(object) => {
                for key in ["value", "body"] {
                    if object
                        .get(key)
                        .is_some_and(|inner| inner.as_object().is_some_and(Map::is_empty))
                    {
                        object.insert(key.into(), Value::Null);
                    }
                }
                object.values_mut().for_each(walk);
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut value);
    value
}

/// An attribute value as stored: strings as they are, anything else as its JSON text.
fn text(value: Option<&AnyValue>) -> String {
    match value.and_then(|value| value.value.as_ref()) {
        None => String::new(),
        Some(any_value::Value::StringValue(text)) => text.clone(),
        other => json_of(other).to_string(),
    }
}

fn json_of(value: Option<&any_value::Value>) -> Value {
    match value {
        None => Value::String(String::new()),
        Some(any_value::Value::StringValue(text)) => json!(text),
        Some(any_value::Value::BoolValue(flag)) => json!(flag),
        Some(any_value::Value::IntValue(number)) => json!(number),
        Some(any_value::Value::DoubleValue(number)) => json!(number),
        Some(any_value::Value::ArrayValue(array)) => Value::Array(
            array
                .values
                .iter()
                .map(|item| json_of(item.value.as_ref()))
                .collect(),
        ),
        Some(any_value::Value::KvlistValue(list)) => Value::Object(
            list.values
                .iter()
                .map(|pair| {
                    (
                        pair.key.clone(),
                        json_of(pair.value.as_ref().and_then(|value| value.value.as_ref())),
                    )
                })
                .collect(),
        ),
        Some(any_value::Value::BytesValue(bytes)) => {
            use base64::Engine;
            json!(base64::engine::general_purpose::STANDARD.encode(bytes))
        }
        #[allow(unreachable_patterns)]
        Some(_) => Value::String(String::new()),
    }
}

fn attributes(pairs: &[KeyValue]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|pair| (pair.key.clone(), text(pair.value.as_ref())))
        .collect()
}

/// PostHog's severity: a number above 0 decides; else a level in a JSON body, else the text. Unknown is `info`.
pub fn severity(number: i32, text: &str, body: &str) -> (String, i64) {
    let name = |number: i32| match number {
        1..=4 => "trace",
        5..=8 => "debug",
        9..=12 => "info",
        13..=16 => "warn",
        17..=20 => "error",
        21..=24 => "fatal",
        _ => "unknown",
    };
    if number > 0 {
        return (name(number).to_owned(), i64::from(number));
    }
    let word = |word: &str| match word.to_ascii_lowercase().as_str() {
        "critical" | "fatal" | "crit" | "alert" | "emerg" => Some("fatal"),
        "error" | "err" | "eror" => Some("error"),
        "warn" | "warning" => Some("warn"),
        "info" | "information" | "informational" => Some("info"),
        "debug" | "dbug" => Some("debug"),
        "trace" => Some("trace"),
        _ => None,
    };
    let from_body = body
        .starts_with('{')
        .then(|| serde_json::from_str::<Value>(body).ok())
        .flatten()
        .and_then(|value| {
            [
                "level",
                "severity",
                "log.level",
                "config.log_level",
                "levelname",
            ]
            .iter()
            .find_map(|key| value.get(*key).and_then(Value::as_str).and_then(word))
        });
    let level = from_body.or_else(|| word(text)).unwrap_or("info");
    let number = match level {
        "trace" => 1,
        "debug" => 5,
        "warn" => 13,
        "error" => 17,
        "fatal" => 21,
        _ => 9,
    };
    (level.to_owned(), number)
}

fn hex(bytes: &[u8], size: usize) -> String {
    if bytes.len() != size || bytes.iter().all(|byte| *byte == 0) {
        return String::new();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// One request's log rows and their resources, each resource once.
#[derive(Debug, Default)]
pub struct Rows {
    pub records: Vec<LogRecord>,
    pub resources: Vec<LogResource>,
    /// What they expand to, as [`MAX_EXPANDED_BYTES`] counts it.
    pub bytes: usize,
}

impl Rows {
    fn charge(&mut self, bytes: usize) -> Result<(), Refusal> {
        self.bytes += bytes;
        if self.bytes > MAX_EXPANDED_BYTES {
            return Err(refusal(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!(
                    "Request expands to more than {MAX_EXPANDED_BYTES} bytes of rows. Send fewer records per request."
                ),
            ));
        }
        Ok(())
    }
}

/// The rows of one request, as PostHog builds them; refused past [`MAX_EXPANDED_BYTES`].
fn rows(
    project_id: uuid::Uuid,
    request: ExportLogsServiceRequest,
    now_us: i64,
) -> Result<Rows, Refusal> {
    let mut rows = Rows::default();
    // Uuids from the arrival time, never earlier, which `first_uuid_at` relies on.
    let ids = uuid::ContextV7::new();
    let (seconds, nanos) = (
        u64::try_from(now_us.div_euclid(1_000_000)).unwrap_or(0),
        u32::try_from(now_us.rem_euclid(1_000_000) * 1_000).unwrap_or(0),
    );
    for resource_logs in request.resource_logs {
        let resource = attributes(
            resource_logs
                .resource
                .as_ref()
                .map_or(&[][..], |resource| &resource.attributes),
        );
        let service_name = resource.get("service.name").cloned().unwrap_or_default();
        let resource_json = json!(resource).to_string();
        let digest = Sha256::digest(resource_json.as_bytes());
        let fingerprint = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes")).to_string();
        if !rows
            .resources
            .iter()
            .any(|known| known.fingerprint == fingerprint)
        {
            rows.charge(resource_json.len() + resource.len() * ATTRIBUTE_OVERHEAD_BYTES)?;
            rows.resources.push(LogResource {
                project_id,
                fingerprint: fingerprint.clone(),
                attributes: resource_json,
                last_seen_us: now_us,
            });
        }
        for scope_logs in resource_logs.scope_logs {
            let scope = scope_logs
                .scope
                .as_ref()
                .map(|scope| format!("{}@{}", scope.name, scope.version))
                .unwrap_or_default();
            for record in scope_logs.log_records {
                let body = match record.body.as_ref().and_then(|body| body.value.as_ref()) {
                    None => String::new(),
                    Some(any_value::Value::StringValue(text)) => text.clone(),
                    other => json_of(other).to_string(),
                };
                let mut attributes = attributes(&record.attributes);
                let sent_us = i64::try_from(record.time_unix_nano / 1_000).unwrap_or(i64::MAX);
                let timestamp_us = if record.time_unix_nano == 0 {
                    now_us
                } else if (sent_us - now_us).abs() > MAX_SKEW_US {
                    if let Ok(original) = jiff::Timestamp::from_microsecond(sent_us) {
                        attributes
                            .insert("posthog.original_timestamp".into(), original.to_string());
                    }
                    now_us
                } else {
                    sent_us
                };
                let (severity_text, severity_number) =
                    severity(record.severity_number, &record.severity_text, &body);
                let attribute_count = attributes.len();
                let attributes = json!(attributes).to_string();
                rows.charge(
                    ROW_OVERHEAD_BYTES
                        + body.len()
                        + attributes.len()
                        + service_name.len()
                        + scope.len()
                        + record.event_name.len()
                        + attribute_count * ATTRIBUTE_OVERHEAD_BYTES,
                )?;
                rows.records.push(LogRecord {
                    uuid: uuid::Uuid::new_v7(uuid::Timestamp::from_unix(&ids, seconds, nanos)),
                    project_id,
                    timestamp_us,
                    observed_us: now_us,
                    body,
                    severity_text,
                    severity_number,
                    service_name: service_name.clone(),
                    attributes,
                    resource_attributes: String::new(),
                    resource_fingerprint: fingerprint.clone(),
                    instrumentation_scope: scope.clone(),
                    event_name: record.event_name.clone(),
                    trace_id: hex(&record.trace_id, 16),
                    span_id: hex(&record.span_id, 8),
                });
            }
        }
    }
    Ok(rows)
}

async fn export(
    State(state): State<AppState>,
    Query(query): Query<Map<String, Value>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = match token(&headers, &query) {
        Ok(token) => token,
        Err(refusal) => return refusal.into_response(),
    };
    if body.len() > MAX_BODY_BYTES {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The request is larger than 2 MiB.",
        );
    }
    // An unknown token answers as a known one does, as PostHog does: its logs are dropped unread.
    let project = match state.tokens.project_id(&token).await {
        Ok(project) => project,
        Err(problem) => {
            tracing::error!(%problem, "looking up a logs token failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
        }
    };
    let protobuf = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(';').next().unwrap_or_default().trim() == "application/x-protobuf"
        });
    if let Some(project) = project {
        let arrival = Arrival::new(project);
        let now_us = arrival.observed_us;
        let rows = cpu::run(move || {
            let body = decompress(&headers, &query, &body)?;
            rows(project, decode(&body)?, now_us)
        })
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(refusal) => return refusal.into_response(),
        };
        // A task of its own, so the arrival lasts until the writer is done even if the client leaves.
        let events = state.events.clone();
        let stored = tokio::spawn(async move {
            let _arrival = arrival;
            events.store_logs(rows).await
        })
        .await;
        if !matches!(stored, Ok(Ok(()))) {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Logs can't be stored now: try again later",
            );
        }
    }
    if protobuf {
        let mut response = StatusCode::OK.into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-protobuf"),
        );
        return response;
    }
    Json(json!({})).into_response()
}

/// Writes the next [`ROWS_PER_TRANSACTION`] records after the first `*stored`, the resources with
/// the first, in one transaction; only the writer calls it. Returns whether all are stored.
pub(crate) async fn store(
    db: &mut toasty::Db,
    rows: &Rows,
    stored: &mut usize,
) -> toasty::Result<bool> {
    let mut tx = db.transaction().await?;
    if *stored == 0 {
        for resource in &rows.resources {
            toasty::sql::statement(
                "INSERT INTO log_resources (project_id, fingerprint, attributes, last_seen_us) \
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT (project_id, fingerprint) \
                 DO UPDATE SET last_seen_us = max(last_seen_us, excluded.last_seen_us)",
            )
            .bind(resource.project_id.as_bytes().to_vec())
            .bind(resource.fingerprint.clone())
            .bind(resource.attributes.clone())
            .bind(resource.last_seen_us)
            .exec(&mut tx)
            .await?;
        }
    }
    let end = (*stored + ROWS_PER_TRANSACTION).min(rows.records.len());
    for row in &rows.records[*stored..end] {
        toasty::create!(LogRecord {
            uuid: row.uuid,
            project_id: row.project_id,
            timestamp_us: row.timestamp_us,
            observed_us: row.observed_us,
            body: row.body.clone(),
            severity_text: row.severity_text.clone(),
            severity_number: row.severity_number,
            service_name: row.service_name.clone(),
            attributes: row.attributes.clone(),
            resource_attributes: row.resource_attributes.clone(),
            resource_fingerprint: row.resource_fingerprint.clone(),
            instrumentation_scope: row.instrumentation_scope.clone(),
            event_name: row.event_name.clone(),
            trace_id: row.trace_id.clone(),
            span_id: row.span_id.clone(),
        })
        .exec(&mut tx)
        .await?;
    }
    tx.commit().await?;
    *stored = end;
    Ok(end == rows.records.len())
}

/// Deletes up to `limit` of the project's logs from before `before_us`, oldest first, then the
/// resources no record can still name; only the writer calls it. Returns how many logs it deleted.
pub(crate) async fn expire(
    db: &mut toasty::Db,
    project: uuid::Uuid,
    before_us: i64,
    limit: u64,
) -> toasty::Result<u64> {
    let deleted = toasty::sql::statement(format!(
        "DELETE FROM log_records WHERE rowid IN (SELECT rowid FROM log_records \
         WHERE project_id = ?1 AND timestamp_us <= ?2 ORDER BY timestamp_us LIMIT {limit})"
    ))
    .bind(project.as_bytes().to_vec())
    .bind(before_us)
    .exec(db)
    .await?;
    // Records are timed within a day of arrival, so a resource unseen a day past the cut has none.
    toasty::sql::statement(
        "DELETE FROM log_resources WHERE project_id = ?1 AND last_seen_us <= ?2",
    )
    .bind(project.as_bytes().to_vec())
    .bind(before_us.saturating_sub(MAX_SKEW_US))
    .exec(db)
    .await?;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_like_posthog() {
        assert_eq!(severity(17, "ERROR", ""), ("error".to_owned(), 17));
        assert_eq!(severity(0, "WARNING", ""), ("warn".to_owned(), 13));
        assert_eq!(
            severity(0, "", r#"{"level":"fatal","msg":"x"}"#),
            ("fatal".to_owned(), 21)
        );
        assert_eq!(severity(0, "whatever", ""), ("info".to_owned(), 9));
    }

    /// PostHog's worked example, as OTLP/JSON.
    #[test]
    fn otlp_json_becomes_rows() {
        let body = br#"{"resourceLogs":[{"resource":{"attributes":[
           {"key":"service.name","value":{"stringValue":"checkout"}},
           {"key":"deployment.environment","value":{"stringValue":"prod"}}]},
         "scopeLogs":[{"scope":{"name":"web","version":"1.300.0"},"logRecords":[{
           "timeUnixNano":"1796119200123000000","observedTimeUnixNano":"1796119200123000000",
           "severityNumber":17,"severityText":"ERROR","body":{"stringValue":"payment failed"},
           "attributes":[{"key":"posthogDistinctId","value":{"stringValue":"user-42"}},
                         {"key":"http.status_code","value":{"intValue":"502"}},
                         {"key":"retry","value":{"boolValue":true}},
                         {"key":"empty","value":{}}],
           "traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174"}]}]}]}"#;
        let request = decode(body).unwrap();
        let now = 1_796_119_205_000_000;
        let rows = rows(uuid::Uuid::nil(), request, now).unwrap().records;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.timestamp_us, 1_796_119_200_123_000);
        assert_eq!(row.observed_us, now);
        assert_eq!(
            (row.severity_text.as_str(), row.severity_number),
            ("error", 17)
        );
        assert_eq!(row.service_name, "checkout");
        assert_eq!(row.instrumentation_scope, "web@1.300.0");
        assert_eq!(row.trace_id, "5b8efff798038103d269b633813fc60c");
        assert_eq!(row.span_id, "eee19b7ec3c1b174");
        let attributes: Value = serde_json::from_str(&row.attributes).unwrap();
        assert_eq!(
            attributes,
            json!({ "posthogDistinctId": "user-42", "http.status_code": "502", "retry": "true", "empty": "" })
        );
        let protobuf = decode(&ExportLogsServiceRequest::default().encode_to_vec()).unwrap();
        assert!(protobuf.resource_logs.is_empty());
    }

    #[test]
    fn the_checkpoint_waits_for_logs_on_their_way() {
        let (project, other) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let first = Arrival::new(project);
        let second = Arrival::new(project);
        let elsewhere = Arrival::new(other);
        let (first_us, second_us) = (first.observed_us, second.observed_us);
        assert!(first_us <= second_us && second_us <= elsewhere.observed_us);
        assert_eq!(checkpoint(project), first_us);
        drop(first);
        assert_eq!(checkpoint(project), second_us);
        drop(second);
        let quiet = checkpoint(project);
        assert!(quiet >= second_us);
        assert!(Arrival::new(project).observed_us >= quiet);
        assert_eq!(checkpoint(other), elsewhere.observed_us);
    }

    #[test]
    fn uuids_start_at_the_arrival_millisecond() {
        let body = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{},{},{}]}]}]}"#;
        let now = 1_796_119_205_123_999;
        let records = rows(uuid::Uuid::nil(), decode(body).unwrap(), now)
            .unwrap()
            .records;
        let ids: Vec<uuid::Uuid> = records.iter().map(|row| row.uuid).collect();
        assert!(ids.is_sorted());
        assert!(ids[0] >= first_uuid_at(now));
        assert!(ids[2] < first_uuid_at(now + 1_000));
    }

    #[test]
    fn far_off_timestamps_are_replaced() {
        let body = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"timeUnixNano":"1000000000","body":{"stringValue":"old"}}]}]}]}"#;
        let rows = rows(
            uuid::Uuid::nil(),
            decode(body).unwrap(),
            1_796_119_205_000_000,
        )
        .unwrap()
        .records;
        assert_eq!(rows[0].timestamp_us, 1_796_119_205_000_000);
        assert!(rows[0].attributes.contains("posthog.original_timestamp"));
        assert_eq!(rows[0].service_name, "");
    }
}
