//! Legacy capture: `/e/`, `/i/v0/e/`, `/batch/`, `/capture/`, `/track/`, `/engage/`
//! (docs/compat/intake.md §1).

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::budget::Held;
use super::decode::{self, DecodeError, LegacyInput};
use super::time::{correct_skew, from_offset, parse_lenient};
use super::token;
use super::writer::NewEvent;
use super::{MAX_EVENT_BYTES, normalize_distinct_id, now_v7_at};
use super::{cpu, raw};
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
    /// Intake's budget of bytes in flight is spent.
    Busy,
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
            Self::Busy => super::budget::busy(),
        }
    }
}

pub async fn handle(
    route: Route,
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    ip: Option<String>,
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
        body,
        query_data: param("data").map(str::to_owned),
        query_compression: param("compression").map(str::to_owned),
        content_type: header(header::CONTENT_TYPE).map(str::to_owned),
        content_encoding: header(header::CONTENT_ENCODING).map(str::to_owned),
        second_base64_pass: !matches!(route, Route::Plain),
    };
    let query_sent_at = param("_")
        .or_else(|| param("sent_at"))
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|ms| *ms > EARLIEST_SENT_AT_MS);
    let engage = matches!(route, Route::Engage);
    let result = accept(&state, engage, input, query_sent_at, received_at_ms, ip).await;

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

/// Decodes and splits the body, checks its token and project, and only then reads its events.
async fn accept(
    state: &AppState,
    engage: bool,
    input: LegacyInput,
    query_sent_at: Option<i64>,
    received_at_ms: i64,
    ip: Option<String>,
) -> Result<Accepted, Rejection> {
    let held = state.in_flight.share();
    let batch = cpu::run(move || Batch::read(&input, held)).await?;
    token::validate(&batch.token)
        .map_err(|reason| Rejection::Unauthorized(format!("API key is not valid: {reason}")))?;
    if batch.events == 0 {
        return Ok(Accepted::Stored);
    }
    let project_id = match state.tokens.project_id(&batch.token).await {
        Ok(Some(id)) => id,
        Ok(None) => return Ok(Accepted::UnknownProject),
        Err(error) => {
            tracing::error!(%error, "project lookup failed");
            return Ok(Accepted::QueueFull);
        }
    };
    let writer = state.events.clone();
    let symbols = state.symbols.clone();
    let geoip = state.geoip.current();
    cpu::run(move || {
        let mut batch = batch;
        let sent_at_ms = batch
            .split
            .sent_at
            .as_deref()
            .and_then(parse_lenient)
            .or(query_sent_at);
        let mut new_events = Vec::with_capacity(batch.events);
        batch.split.each(&batch.text, |event| {
            let mut raw: Map<String, Value> = serde_json::from_str(event)
                .map_err(|error| Rejection::BadRequest(error.to_string()))?;
            if engage && batch.split.single && !raw.contains_key("event") {
                raw.insert("event".into(), Value::String("$identify".into()));
            }
            let geoip = geoip.as_deref().map(|geoip| (geoip, ip.as_deref()));
            let event = parse_event(raw, Some((&symbols, project_id)), geoip)?;
            batch
                .held
                .take(event.properties.len())
                .map_err(|_| Rejection::Busy)?;
            if event.name != "$performance_event" {
                new_events.push(event.into_new_event(
                    project_id,
                    sent_at_ms,
                    received_at_ms,
                    ip.clone(),
                ));
            }
            Ok(())
        })?;
        drop(batch);
        Ok(match writer.try_send_all(new_events) {
            Ok(()) => Accepted::Stored,
            Err(_) => Accepted::QueueFull,
        })
    })
    .await
}

/// A decoded body, its events found but not read, and its token.
struct Batch {
    text: String,
    /// The text and the events made from it, in intake's budget.
    held: Held,
    split: raw::Split,
    events: usize,
    token: String,
}

impl Batch {
    /// Refuses, in order: an undecodable body, a missing or mixed token, and an event over 1 MiB.
    fn read(input: &LegacyInput, mut held: Held) -> Result<Self, Rejection> {
        let text =
            decode::legacy(input, MAX_DECODED_BYTES, &mut held).map_err(|error| match error {
                DecodeError::Busy => Rejection::Busy,
                DecodeError::Empty => Rejection::BadRequest("request missing data payload".into()),
                DecodeError::Invalid(message) => Rejection::BadRequest(message),
                DecodeError::TooLarge => Rejection::TooLarge("decoded payload too large".into()),
            })?;
        let split = raw::split(&text, true).map_err(Rejection::BadRequest)?;
        let (mut events, mut too_large) = (0, false);
        let (mut first, mut mixed) = (None::<String>, false);
        let _ = split.each(&text, |event| {
            events += 1;
            too_large |= event.len() > MAX_EVENT_BYTES;
            if split.token.is_none()
                && let (name, Some(token)) = raw::name_and_token(event)
                && name.as_deref() != Some("$performance_event")
            {
                match &first {
                    None => first = Some(token),
                    Some(first) => mixed |= *first != token,
                }
            }
            Ok::<_, ()>(())
        });
        let token = match (&split.token, first) {
            (Some(token), _) => token.clone(),
            (None, _) if mixed => {
                return Err(Rejection::Unauthorized(
                    "batch submitted with inconsistent api_key values".into(),
                ));
            }
            (None, Some(token)) => token,
            (None, None) => {
                return Err(Rejection::Unauthorized(
                    "event submitted without an api_key".into(),
                ));
            }
        };
        if too_large {
            return Err(Rejection::TooLarge("one event is larger than 1 MiB".into()));
        }
        Ok(Self {
            text,
            held,
            split,
            events,
            token,
        })
    }
}

struct LegacyEvent {
    name: String,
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
        if let Some(at) = self
            .offset_ms
            .and_then(|offset| from_offset(received_at_ms, offset))
        {
            timestamp_ms = at;
        }
        let mut person = self.person;
        let mut properties = self.properties;
        if self.name == "survey shown"
            && let Ok(mut parsed) = serde_json::from_str::<Map<String, Value>>(&properties)
        {
            crate::surveys::last_seen(&self.name, &mut parsed, &mut person, timestamp_ms);
            properties = Value::Object(parsed).to_string();
        }
        NewEvent {
            uuid: self.uuid.unwrap_or_else(|| now_v7_at(timestamp_ms)),
            project_id,
            event: self.name,
            distinct_id: self.distinct_id,
            timestamp_ms,
            received_at_ms,
            properties,
            ip,
            person,
            exception: self.exception,
        }
    }
}

fn parse_event(
    mut raw: Map<String, Value>,
    symbols: Option<(&crate::errors::symbols::Symbols, uuid::Uuid)>,
    geoip: Option<(&crate::geoip::Database, Option<&str>)>,
) -> Result<LegacyEvent, Rejection> {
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
    let enriched = geoip.map_or(0, |(geoip, client)| geoip.enrich(&mut properties, client));
    let person = persons::prepare(&name, &mut properties);
    let exception = crate::errors::prepare_with(&name, &mut properties, symbols);
    let properties = Value::Object(properties).to_string();
    // Sized as sent, without what GeoIP added.
    if properties.len().saturating_sub(enriched) > MAX_EVENT_BYTES {
        return Err(Rejection::TooLarge("one event is larger than 1 MiB".into()));
    }

    Ok(LegacyEvent {
        name,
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

fn string_field(object: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| match object.get(*key) {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_672_574_400_000; // 2023-01-01T12:00:00Z

    fn event(timestamp: Option<&str>, offset_ms: Option<i64>) -> LegacyEvent {
        LegacyEvent {
            name: "x".into(),
            distinct_id: "d".into(),
            uuid: None,
            properties: "{}".into(),
            person: PersonStep::Personless,
            exception: None,
            ignore_sent_at: false,
            timestamp: timestamp.map(str::to_owned),
            offset_ms,
        }
    }

    fn timestamp(event: LegacyEvent) -> i64 {
        event
            .into_new_event(uuid::Uuid::nil(), None, NOW, None)
            .timestamp_ms
    }

    /// PostHog's `an_offset_out_of_range_is_ignored_rather_than_fatal`.
    #[test]
    fn an_offset_out_of_range_is_ignored_rather_than_fatal() {
        for offset in [i64::MIN, i64::MIN + 1, i64::MAX, -8_300_000_000_000_000] {
            assert_eq!(timestamp(event(None, Some(offset))), NOW, "offset={offset}");
            assert_eq!(
                timestamp(event(Some("2023-01-01T11:00:00Z"), Some(offset))),
                NOW - 3_600_000,
                "offset={offset}"
            );
        }
        assert_eq!(timestamp(event(None, Some(1_000))), NOW - 1_000);
        // An offset into the far future is clamped as any timestamp is.
        assert_eq!(timestamp(event(None, Some(-48 * 3_600_000))), NOW);
    }
}
