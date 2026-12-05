//! Capture V1: `POST /i/v1/analytics/events` (docs/compat/intake.md §2).

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use super::decode::{self, DecodeError};
use super::time::{correct_skew, parse_strict};
use super::token;
use super::writer::NewEvent;
use super::{MAX_EVENT_BYTES, is_placeholder_distinct_id, normalize_distinct_id};
use super::{cpu, raw};
use crate::client::ClientAddress;
use crate::clock::now_ms;
use crate::errors::symbols::Symbols;
use crate::geoip::Database;
use crate::http::AppState;
use crate::persons;

/// Request bodies larger than this are refused before decoding.
pub const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 50 * 1024 * 1024;
const MAX_NAME_BYTES: usize = 200;
const ERROR_URI: &str = "https://github.com/ReAppIt/oxtrail/blob/main/docs/compat/intake.md";
const REQUEST_ID: HeaderName = HeaderName::from_static("posthog-request-id");
const REQUEST_TIMESTAMP: &str = "posthog-request-timestamp";
const REQUIRED_HEADERS: [&str; 5] = [
    "posthog-sdk-info",
    "posthog-attempt",
    "posthog-request-id",
    REQUEST_TIMESTAMP,
    "user-agent",
];

fn error(status: StatusCode, tag: &str, description: impl Into<String>) -> Response {
    let mut response = (
        status,
        Json(json!({
            "error": tag,
            "error_description": description.into(),
            "error_uri": ERROR_URI,
        })),
    )
        .into_response();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

pub async fn handle(
    State(state): State<AppState>,
    headers: HeaderMap,
    address: ClientAddress,
    body: Bytes,
) -> Response {
    let received_at_ms = now_ms();
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());

    let token = match header("authorization").map(str::trim) {
        None => {
            return error(
                StatusCode::UNAUTHORIZED,
                "missing_authorization",
                "send the project token as `Authorization: Bearer <token>`",
            );
        }
        Some(value) => match value.split_once(' ') {
            Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => token.trim(),
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "invalid_header_value",
                    "Authorization must use the Bearer scheme",
                );
            }
        },
    };
    if let Err(reason) = token::validate(token) {
        return error(
            StatusCode::UNAUTHORIZED,
            "invalid_api_token",
            format!("the project token is {reason}"),
        );
    }
    let mut missing: Vec<&str> = REQUIRED_HEADERS
        .into_iter()
        .filter(|name| header(name).is_none())
        .collect();
    match header("content-type") {
        None => missing.push("content-type"),
        Some(content_type) if !content_type.trim_start().starts_with("application/json") => {
            return error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type",
                "Content-Type must be application/json",
            );
        }
        Some(_) => {}
    }
    if !missing.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "missing_required_headers",
            format!("missing headers: {}", missing.join(", ")),
        );
    }
    let content_encoding = header("content-encoding");
    if let Some(encoding) = content_encoding
        && !matches!(
            encoding.to_ascii_lowercase().as_str(),
            "gzip" | "deflate" | "identity"
        )
    {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_content_encoding",
            format!("Content-Encoding {encoding} is not supported; use gzip or deflate"),
        );
    }
    let Some(request_timestamp_ms) = header(REQUEST_TIMESTAMP).and_then(parse_strict) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_header_value",
            "PostHog-Request-Timestamp is not RFC 3339",
        );
    };
    if header("posthog-attempt")
        .and_then(|attempt| attempt.trim().parse::<u32>().ok())
        .is_none_or(|attempt| attempt == 0)
    {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_header_value",
            "PostHog-Attempt must be an integer of at least 1",
        );
    }
    let request_id = headers.get(&REQUEST_ID).cloned();
    if request_id
        .as_ref()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .is_none()
    {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_header_value",
            "PostHog-Request-Id must be a UUID",
        );
    }

    let content_encoding = content_encoding.map(str::to_owned);
    let mut held = state.in_flight.share();
    let batch = cpu::run(move || {
        let text = decode::json_body(
            &body,
            content_encoding.as_deref(),
            MAX_DECODED_BYTES,
            &mut held,
        )?;
        drop(body);
        Ok((parse_batch(&text), held))
    })
    .await;
    // `held` stays with the parsed events, which take about what their text took.
    let (batch, held) = match batch {
        Ok((Ok(batch), held)) => (batch, held),
        Ok((Err(message), _)) => return error(StatusCode::BAD_REQUEST, "invalid_body", message),
        Err(DecodeError::Busy) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "transient error, please retry",
            );
        }
        Err(DecodeError::TooLarge) => {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "decoded body is too large",
            );
        }
        Err(DecodeError::Empty | DecodeError::Invalid(_)) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "cannot decode the body",
            );
        }
    };

    let project_id = match state.tokens.project_id(token).await {
        Ok(project_id) => project_id,
        Err(lookup_error) => {
            tracing::error!(error = %lookup_error, "project lookup failed");
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "transient error, please retry",
            );
        }
    };
    let ip = address.text();
    let writer = state.events.clone();
    let symbols = state.symbols.clone();
    let geoip = state.geoip.current();
    let (results, queued) = cpu::run(move || {
        let (results, new_events) = process(
            batch,
            project_id,
            request_timestamp_ms,
            received_at_ms,
            ip,
            Lookups {
                symbols: Some(&symbols),
                geoip: geoip.as_deref(),
            },
        );
        drop(held);
        (results, writer.try_send_all(new_events))
    })
    .await;
    if queued.is_err() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            "transient error, please retry",
        );
    }

    let mut response = Json(json!({ "results": results })).into_response();
    if let Some(request_id) = request_id {
        response.headers_mut().insert(REQUEST_ID, request_id);
    }
    response
}

#[derive(Debug)]
struct V1Event {
    uuid: uuid::Uuid,
    event: String,
    distinct_id: String,
    timestamp: String,
    session_id: Option<String>,
    window_id: Option<String>,
    /// Kept as sent until the event is checked: `options` is small, `properties` up to 1 MiB.
    options: Option<Box<RawValue>>,
    properties: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct Body<'a> {
    #[serde(borrow, default)]
    created_at: Option<&'a RawValue>,
    #[serde(borrow, default)]
    batch: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Item<'a> {
    #[serde(borrow, default)]
    uuid: Option<&'a RawValue>,
    #[serde(borrow, default)]
    event: Option<&'a RawValue>,
    #[serde(borrow, default)]
    distinct_id: Option<&'a RawValue>,
    #[serde(borrow, default)]
    timestamp: Option<&'a RawValue>,
    #[serde(borrow, default)]
    session_id: Option<&'a RawValue>,
    #[serde(borrow, default)]
    window_id: Option<&'a RawValue>,
    #[serde(borrow, default)]
    options: Option<&'a RawValue>,
    #[serde(borrow, default)]
    properties: Option<&'a RawValue>,
}

/// Checks the request-level rules; any failure rejects the whole request.
fn parse_batch(text: &str) -> Result<Vec<V1Event>, String> {
    let body: Body =
        serde_json::from_str(text).map_err(|error| format!("invalid JSON: {error}"))?;
    let created_at =
        raw::any_string(body.created_at).ok_or("created_at is missing or not a string")?;
    parse_strict(&created_at).ok_or("created_at is not RFC 3339")?;
    let items: Vec<&RawValue> = body
        .batch
        .filter(|batch| batch.get().starts_with('['))
        .and_then(|batch| serde_json::from_str(batch.get()).ok())
        .filter(|items: &Vec<&RawValue>| !items.is_empty())
        .ok_or("batch is missing, not an array, or empty")?;

    let mut events = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        let item: Item = item
            .get()
            .starts_with('{')
            .then(|| serde_json::from_str(item.get()).ok())
            .flatten()
            .ok_or_else(|| format!("batch[{index}] is not an object"))?;
        let field = |name: &str, raw: Option<&RawValue>| -> Result<String, String> {
            raw::any_string(raw)
                .ok_or_else(|| format!("batch[{index}].{name} is missing or not a string"))
        };
        let uuid_text = field("uuid", item.uuid)?;
        let uuid = uuid::Uuid::parse_str(uuid_text.trim())
            .map_err(|_| format!("batch[{index}].uuid is not a UUID"))?;
        events.push(V1Event {
            uuid,
            event: field("event", item.event)?,
            distinct_id: field("distinct_id", item.distinct_id)?.trim().to_owned(),
            timestamp: field("timestamp", item.timestamp)?,
            session_id: raw::any_string(item.session_id),
            window_id: raw::any_string(item.window_id),
            options: item.options.map(RawValue::to_owned),
            properties: item.properties.map(RawValue::to_owned),
        });
    }
    Ok(events)
}

/// What events are looked up in as they are read: uploaded symbol sets and the GeoIP database.
#[derive(Clone, Copy, Default)]
struct Lookups<'a> {
    symbols: Option<&'a Symbols>,
    geoip: Option<&'a Database>,
}

/// Gives every uuid a result and returns the events to store (none for an unknown project).
fn process(
    batch: Vec<V1Event>,
    project_id: Option<uuid::Uuid>,
    request_timestamp_ms: i64,
    received_at_ms: i64,
    ip: Option<String>,
    lookups: Lookups,
) -> (Map<String, Value>, Vec<NewEvent>) {
    let mut results = Map::new();
    let mut duplicates: HashMap<uuid::Uuid, u64> = HashMap::new();
    let mut new_events = Vec::new();

    for event in batch {
        let key = event.uuid.to_string();
        if results.contains_key(&key) {
            *duplicates.entry(event.uuid).or_default() += 1;
            continue;
        }
        let mut event = event;
        let result = match check(&mut event) {
            Err(details) => json!({"result": "drop", "details": details}),
            Ok(checked) => {
                let person_processing_disabled = checked.person_processing_disabled;
                if let Some(project_id) = project_id {
                    new_events.push(to_new_event(
                        event,
                        checked,
                        project_id,
                        request_timestamp_ms,
                        received_at_ms,
                        ip.clone(),
                        lookups,
                    ));
                }
                if person_processing_disabled {
                    json!({"result": "ok", "details": "person_processing_disabled"})
                } else {
                    json!({"result": "ok"})
                }
            }
        };
        results.insert(key, result);
    }
    for (uuid, count) in duplicates {
        if let Some(Value::Object(entry)) = results.get_mut(&uuid.to_string()) {
            entry.insert("duplicates_dropped".into(), json!(count));
        }
    }
    (results, new_events)
}

struct Checked {
    timestamp_ms: i64,
    /// The distinct ID is a placeholder: the event is kept without person processing.
    person_processing_disabled: bool,
    /// `properties` as sent, or `None` when absent or `null`.
    properties: Option<Box<RawValue>>,
    options: Map<String, Value>,
}

/// The per-event rules: a failure drops only this event, named by its `details`.
fn check(event: &mut V1Event) -> Result<Checked, &'static str> {
    if event.event == "$performance_event" {
        return Err("dropped_performance_event");
    }
    if event.event.is_empty() {
        return Err("missing_event_name");
    }
    if event.event.len() > MAX_NAME_BYTES {
        return Err("event_name_too_long");
    }
    if event.distinct_id.is_empty() {
        return Err("missing_distinct_id");
    }
    if event.distinct_id.len() > MAX_NAME_BYTES {
        return Err("distinct_id_too_large");
    }
    let timestamp_ms = parse_strict(&event.timestamp).ok_or("invalid_event_timestamp")?;
    let properties = match event.properties.take() {
        None => None,
        Some(raw) if raw.get() == "null" => None,
        Some(raw) if raw.get().starts_with('{') => Some(raw),
        Some(_) => return Err("malformed_event_properties"),
    };
    let options = match event.options.as_deref().map(RawValue::get) {
        None | Some("null") => Map::new(),
        Some(text) => serde_json::from_str(text).map_err(|_| "invalid_options")?,
    };
    for key in [
        "process_person_profile",
        "cookieless_mode",
        "disable_skew_correction",
    ] {
        if let Some(value) = options.get(key)
            && lenient_bool(value).is_none()
        {
            return Err("invalid_options");
        }
    }
    if options
        .get("product_tour_id")
        .is_some_and(|value| !value.is_string() && !value.is_null())
    {
        return Err("invalid_options");
    }
    Ok(Checked {
        timestamp_ms,
        person_processing_disabled: is_placeholder_distinct_id(&event.distinct_id),
        properties,
        options,
    })
}

fn to_new_event(
    event: V1Event,
    checked: Checked,
    project_id: uuid::Uuid,
    request_timestamp_ms: i64,
    received_at_ms: i64,
    ip: Option<String>,
    lookups: Lookups,
) -> NewEvent {
    let Checked {
        timestamp_ms,
        person_processing_disabled,
        properties,
        options,
    } = checked;
    // Over 1 MiB, the event is kept without its properties.
    let oversized = properties
        .as_ref()
        .is_some_and(|raw| raw.get().len() > MAX_EVENT_BYTES);
    let mut properties: Map<String, Value> = properties
        .filter(|_| !oversized)
        .and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or_default();
    let skip_skew = options
        .get("disable_skew_correction")
        .and_then(lenient_bool)
        .unwrap_or(false);
    let timestamp_ms = correct_skew(
        timestamp_ms,
        (!skip_skew).then_some(request_timestamp_ms),
        received_at_ms,
    );

    // PostHog's ingestion writes these back onto their `$` properties; so does Oxtrail, at intake.
    for (key, value) in [
        ("$session_id", event.session_id),
        ("$window_id", event.window_id),
    ] {
        if let Some(value) = value {
            properties.entry(key).or_insert(Value::String(value));
        }
    }
    for (option, property) in [
        ("process_person_profile", "$process_person_profile"),
        ("cookieless_mode", "$cookieless_mode"),
    ] {
        if let Some(flag) = options.get(option).and_then(lenient_bool) {
            properties.insert(property.into(), Value::Bool(flag));
        }
    }
    if let Some(Value::String(tour)) = options.get("product_tour_id") {
        properties.insert("$product_tour_id".into(), Value::String(tour.clone()));
    }
    if person_processing_disabled {
        properties.insert("$process_person_profile".into(), Value::Bool(false));
    }
    let enriched = lookups
        .geoip
        .map_or(0, |geoip| geoip.enrich(&mut properties, ip.as_deref()));
    let mut person = persons::prepare(&event.event, &mut properties);
    crate::surveys::last_seen(&event.event, &mut properties, &mut person, timestamp_ms);
    let exception = crate::errors::prepare_with(
        &event.event,
        &mut properties,
        lookups.symbols.map(|symbols| (symbols, project_id)),
    );
    let mut properties = Value::Object(properties).to_string();
    // Sized as sent, without what GeoIP added.
    if oversized || properties.len().saturating_sub(enriched) > MAX_EVENT_BYTES {
        tracing::warn!(uuid = %event.uuid, "event properties over 1 MiB were replaced by {{}}");
        properties = "{}".to_owned();
    }

    NewEvent {
        uuid: event.uuid,
        project_id,
        event: event.event,
        distinct_id: normalize_distinct_id(&event.distinct_id),
        timestamp_ms,
        received_at_ms,
        properties,
        ip,
        person,
        exception,
    }
}

/// Booleans the way PostHog reads them: `"false"`, `0` and `"off"` are false.
fn lenient_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Null => Some(false),
        Value::Number(number) => Some(number.as_f64().is_some_and(|n| n != 0.0)),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "on" | "yes" => Some(true),
            "false" | "0" | "off" | "no" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_764_583_200_000;

    fn event(uuid: uuid::Uuid, name: &str, distinct_id: &str) -> V1Event {
        V1Event {
            uuid,
            event: name.to_owned(),
            distinct_id: distinct_id.to_owned(),
            timestamp: "2025-12-01T09:59:58Z".to_owned(),
            session_id: Some("s1".to_owned()),
            window_id: None,
            options: RawValue::from_string(json!({"process_person_profile": "false"}).to_string())
                .ok(),
            properties: RawValue::from_string(json!({"plan": "pro"}).to_string()).ok(),
        }
    }

    #[test]
    fn results_cover_every_uuid() {
        let ok = uuid::Uuid::now_v7();
        let dropped = uuid::Uuid::now_v7();
        let anonymous = uuid::Uuid::now_v7();
        let (results, stored) = process(
            vec![
                event(ok, "signed_up", "user-1"),
                event(ok, "signed_up", "user-1"),
                event(dropped, "", "user-1"),
                event(anonymous, "clicked", "undefined"),
            ],
            Some(uuid::Uuid::now_v7()),
            NOW + 5_000,
            NOW,
            None,
            Lookups::default(),
        );
        assert_eq!(
            results[&ok.to_string()],
            json!({"result": "ok", "duplicates_dropped": 1})
        );
        assert_eq!(
            results[&dropped.to_string()],
            json!({"result": "drop", "details": "missing_event_name"})
        );
        assert_eq!(
            results[&anonymous.to_string()],
            json!({"result": "ok", "details": "person_processing_disabled"})
        );
        assert_eq!(stored.len(), 2);
        // The client clock ran 5 s fast.
        assert_eq!(stored[0].timestamp_ms, NOW - 2_000 - 5_000);
        let properties: Value = serde_json::from_str(&stored[0].properties).unwrap();
        assert_eq!(properties["$session_id"], "s1");
        assert_eq!(properties["$process_person_profile"], false);
    }

    #[test]
    fn survey_shown_keeps_its_last_seen_date_in_its_own_set() {
        let mut shown = event(uuid::Uuid::now_v7(), "survey shown", "user-1");
        shown.options = None;
        let (_, stored) = process(
            vec![shown],
            Some(uuid::Uuid::now_v7()),
            NOW,
            NOW,
            None,
            Lookups::default(),
        );
        let properties: Value = serde_json::from_str(&stored[0].properties).unwrap();
        assert_eq!(
            properties["$set"]["$survey_last_seen_date"],
            "2025-12-01T09:59:58.000Z"
        );
    }

    #[test]
    fn unknown_project_answers_ok_and_stores_nothing() {
        let (results, stored) = process(
            vec![event(uuid::Uuid::now_v7(), "signed_up", "user-1")],
            None,
            NOW,
            NOW,
            None,
            Lookups::default(),
        );
        assert_eq!(results.len(), 1);
        assert!(stored.is_empty());
    }

    #[test]
    fn request_rules() {
        assert!(parse_batch("{\"created_at\":\"2025-12-01T10:00:00Z\",\"batch\":[]}").is_err());
        assert!(
            parse_batch(
                "{\"created_at\":\"2025-12-01T10:00:00Z\",\"batch\":[{\"event\":\"x\",\"uuid\":\"nope\",\"distinct_id\":\"a\",\"timestamp\":\"2025-12-01T10:00:00Z\"}]}"
            )
            .unwrap_err()
            .contains("uuid")
        );
    }
}
