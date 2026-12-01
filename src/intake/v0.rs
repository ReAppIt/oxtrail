//! Legacy capture: `/e/`, `/i/v0/e/`, `/batch/`, `/capture/`, `/track/`, `/engage/`
//! (docs/compat/intake.md §1).

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::decode::{self, DecodeError, LegacyInput};
use super::time::{correct_skew, parse_lenient};
use super::token;
use super::writer::NewEvent;
use super::{MAX_EVENT_BYTES, client_ip, normalize_distinct_id, now_v7_at};
use crate::clock::now_ms;
use crate::http::AppState;
use crate::persons::{self, PersonStep};

/// Decoded payloads larger than this are refused.
pub const MAX_DECODED_BYTES: usize = 100 * 1024 * 1024;
/// Request bodies larger than this are refused before decoding.
pub const MAX_BODY_BYTES: usize = 20 * 1024 * 1024;
/// `sent_at` given in milliseconds counts only after 2020-01-01.
const EARLIEST_SENT_AT_MS: i64 = 1_577_836_800_000;

#[derive(Debug, Clone, Copy)]
pub enum Route {
    /// `/e`, `/capture`, `/track`: decode base64 once more at the end.
    Classic,
    /// `/engage`: like `Classic`, and an object without `event` becomes `$identify`.
    Engage,
    /// `/i/v0/e`, `/batch`.
    Plain,
}

#[derive(Debug)]
enum Rejection {
    BadRequest(String),
    Unauthorized(String),
    TooLarge(String),
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        match self {
            Self::BadRequest(message) => (
                StatusCode::BAD_REQUEST,
                format!("failed to parse request: {message}"),
            )
                .into_response(),
            Self::Unauthorized(message) => (StatusCode::UNAUTHORIZED, message).into_response(),
            Self::TooLarge(message) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("maximum event size exceeded: {message}"),
            )
                .into_response(),
        }
    }
}

pub async fn handle(
    route: Route,
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    peer: Option<std::net::SocketAddr>,
    body: Bytes,
) -> Response {
    if method == Method::OPTIONS {
        return Json(json!({"status": "Ok"})).into_response();
    }
    let query: Vec<(String, String)> = uri
        .query()
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let param = |name: &str| {
        query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let header = |name: header::HeaderName| headers.get(name).and_then(|value| value.to_str().ok());

    let received_at_ms = now_ms();
    let input = LegacyInput {
        body: &body,
        query_data: param("data"),
        query_compression: param("compression"),
        content_type: header(header::CONTENT_TYPE),
        content_encoding: header(header::CONTENT_ENCODING),
        second_base64_pass: !matches!(route, Route::Plain),
    };
    let ip = client_ip(&headers, peer);
    let query_sent_at = param("_")
        .or_else(|| param("sent_at"))
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|ms| *ms > EARLIEST_SENT_AT_MS);
    let result = accept(&state, route, &input, query_sent_at, received_at_ms, ip).await;

    match result {
        Ok(Accepted::Stored | Accepted::UnknownProject) if param("beacon") == Some("1") => {
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Accepted::Stored | Accepted::UnknownProject) => {
            Json(json!({"status": "Ok"})).into_response()
        }
        Ok(Accepted::QueueFull) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "transient error, please retry",
        )
            .into_response(),
        Err(rejection) => rejection.into_response(),
    }
}

enum Accepted {
    Stored,
    UnknownProject,
    QueueFull,
}

async fn accept(
    state: &AppState,
    route: Route,
    input: &LegacyInput<'_>,
    query_sent_at: Option<i64>,
    received_at_ms: i64,
    ip: Option<String>,
) -> Result<Accepted, Rejection> {
    let text = decode::legacy(input, MAX_DECODED_BYTES).map_err(|error| match error {
        DecodeError::Empty => Rejection::BadRequest("request missing data payload".into()),
        DecodeError::Invalid(message) => Rejection::BadRequest(message),
        DecodeError::TooLarge => Rejection::TooLarge("decoded payload too large".into()),
    })?;
    let payload: Value =
        serde_json::from_str(&text).map_err(|error| Rejection::BadRequest(error.to_string()))?;
    let batch = Batch::from_payload(payload, matches!(route, Route::Engage))?;
    let sent_at_ms = batch
        .sent_at
        .as_deref()
        .and_then(parse_lenient)
        .or(query_sent_at);

    let mut events = Vec::with_capacity(batch.events.len());
    let mut event_tokens = Vec::new();
    for raw in batch.events {
        let event = parse_event(raw)?;
        if event.name == "$performance_event" {
            continue;
        }
        if let Some(token) = &event.token {
            event_tokens.push(token.clone());
        }
        events.push(event);
    }

    let token = match batch.token {
        Some(token) => token,
        None => {
            if event_tokens.windows(2).any(|pair| pair[0] != pair[1]) {
                return Err(Rejection::Unauthorized(
                    "batch submitted with inconsistent api_key values".into(),
                ));
            }
            event_tokens.into_iter().next().ok_or_else(|| {
                Rejection::Unauthorized("event submitted without an api_key".into())
            })?
        }
    };
    token::validate(&token)
        .map_err(|reason| Rejection::Unauthorized(format!("API key is not valid: {reason}")))?;
    if events.is_empty() {
        return Ok(Accepted::Stored);
    }

    let project_id = match state.tokens.project_id(&token).await {
        Ok(Some(id)) => id,
        Ok(None) => return Ok(Accepted::UnknownProject),
        Err(error) => {
            tracing::error!(%error, "project lookup failed");
            return Ok(Accepted::QueueFull);
        }
    };

    let new_events = events
        .into_iter()
        .map(|event| event.into_new_event(project_id, sent_at_ms, received_at_ms, ip.clone()))
        .collect();
    Ok(match state.events.try_send_all(new_events) {
        Ok(()) => Accepted::Stored,
        Err(_) => Accepted::QueueFull,
    })
}

struct Batch {
    token: Option<String>,
    sent_at: Option<String>,
    events: Vec<Map<String, Value>>,
}

impl Batch {
    fn from_payload(payload: Value, engage: bool) -> Result<Self, Rejection> {
        match payload {
            Value::Array(items) => Ok(Self {
                token: None,
                sent_at: None,
                events: items.into_iter().map(as_object).collect::<Result<_, _>>()?,
            }),
            Value::Object(mut object) => {
                let token = string_field(&object, &["api_key", "token"]);
                if let (Some(token), Some(Value::Array(_))) = (&token, object.get("batch")) {
                    let Some(Value::Array(items)) = object.remove("batch") else {
                        unreachable!()
                    };
                    return Ok(Self {
                        token: Some(token.clone()),
                        sent_at: string_field(&object, &["sent_at"]),
                        events: items.into_iter().map(as_object).collect::<Result<_, _>>()?,
                    });
                }
                if engage && !object.contains_key("event") {
                    object.insert("event".into(), Value::String("$identify".into()));
                }
                Ok(Self {
                    token: None,
                    sent_at: None,
                    events: vec![object],
                })
            }
            _ => Err(Rejection::BadRequest(
                "payload is not an object or array".into(),
            )),
        }
    }
}

struct LegacyEvent {
    name: String,
    token: Option<String>,
    distinct_id: String,
    uuid: Option<uuid::Uuid>,
    /// The `properties` object as JSON text.
    properties: String,
    person: PersonStep,
    exception: Option<crate::errors::ExceptionStep>,
    ignore_sent_at: bool,
    timestamp: Option<String>,
    offset_ms: Option<i64>,
}

impl LegacyEvent {
    fn into_new_event(
        self,
        project_id: uuid::Uuid,
        sent_at_ms: Option<i64>,
        received_at_ms: i64,
        ip: Option<String>,
    ) -> NewEvent {
        let mut timestamp_ms = match self.timestamp.as_deref().and_then(parse_lenient) {
            Some(ms) => correct_skew(
                ms,
                if self.ignore_sent_at {
                    None
                } else {
                    sent_at_ms
                },
                received_at_ms,
            ),
            None => received_at_ms,
        };
        if let Some(offset) = self.offset_ms {
            timestamp_ms = received_at_ms - offset;
        }
        NewEvent {
            uuid: self.uuid.unwrap_or_else(|| now_v7_at(timestamp_ms)),
            project_id,
            event: self.name,
            distinct_id: self.distinct_id,
            timestamp_ms,
            received_at_ms,
            properties: self.properties,
            ip,
            person: self.person,
            exception: self.exception,
        }
    }
}

fn parse_event(mut raw: Map<String, Value>) -> Result<LegacyEvent, Rejection> {
    let name = match raw.get("event") {
        Some(Value::String(name)) if !name.is_empty() => name.clone(),
        _ => {
            return Err(Rejection::BadRequest(
                "event name is missing or empty".into(),
            ));
        }
    };
    let mut properties = match raw.remove("properties") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(properties)) => properties,
        Some(_) => return Err(Rejection::BadRequest("properties is not an object".into())),
    };
    let token = string_field(&raw, &["token", "$token", "api_key"])
        .or_else(|| string_field(&properties, &["token"]));

    let distinct_id = ["distinct_id", "$distinct_id"]
        .iter()
        .find_map(|key| raw.get(*key).filter(|value| !value.is_null()))
        .or_else(|| {
            properties
                .get("distinct_id")
                .filter(|value| !value.is_null())
        })
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| Rejection::BadRequest("distinct_id is missing or empty".into()))?;

    let uuid = match raw.get("uuid") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => Some(
            uuid::Uuid::parse_str(text)
                .map_err(|_| Rejection::BadRequest(format!("uuid is not a UUID: {text}")))?,
        ),
        Some(_) => return Err(Rejection::BadRequest("uuid is not a string".into())),
    };

    for key in ["$set", "$set_once"] {
        if let Some(Value::Object(top)) = raw.remove(key) {
            match properties.get_mut(key) {
                Some(Value::Object(existing)) => existing.extend(top),
                _ => {
                    properties.insert(key.into(), Value::Object(top));
                }
            }
        }
    }
    let ignore_sent_at = properties.get("$ignore_sent_at") == Some(&Value::Bool(true));
    let person = persons::prepare(&name, &mut properties);
    let exception = crate::errors::prepare(&name, &mut properties);
    let properties = Value::Object(properties).to_string();
    if properties.len() > MAX_EVENT_BYTES {
        return Err(Rejection::TooLarge("one event is larger than 1 MiB".into()));
    }

    Ok(LegacyEvent {
        name,
        token,
        distinct_id: normalize_distinct_id(&distinct_id),
        uuid,
        properties,
        person,
        exception,
        ignore_sent_at,
        timestamp: string_field(&raw, &["timestamp"]),
        offset_ms: raw.get("offset").and_then(Value::as_i64),
    })
}

fn as_object(value: Value) -> Result<Map<String, Value>, Rejection> {
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(Rejection::BadRequest("an event is not an object".into())),
    }
}

fn string_field(object: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| match object.get(*key) {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    })
}
