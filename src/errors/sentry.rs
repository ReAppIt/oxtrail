//! Sentry SDKs' errors: `POST /api/<number>/envelope/` and `/store/`, by DSN, turned into the `$exception`
//! events PostHog's SDKs send (docs/compat/errors.md §3). Other item types are accepted and dropped.

use std::collections::HashMap;
use std::ops::Range;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use super::symbols::Symbols;
use crate::client::ClientAddress;
use crate::http::AppState;
use crate::intake::budget::Held;
use crate::intake::decode::{ReadError, read_to_vec};
use crate::intake::writer::{EventWriter, NewEvent};
use crate::intake::{MAX_EVENT_BYTES, cpu, normalize_distinct_id};
use crate::models::Project;
use crate::{clock, persons};

/// Most bytes one request may carry, compressed or not.
const MAX_BODY_BYTES: usize = 20 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::mirror_request())
        .allow_methods([Method::POST, Method::OPTIONS])
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers([
            HeaderName::from_static("retry-after"),
            HeaderName::from_static("x-sentry-rate-limits"),
            HeaderName::from_static("x-sentry-error"),
        ]);
    Router::new()
        .route("/api/{number}/envelope/", post(envelope))
        .route("/api/{number}/store/", post(store))
        .layer(cors)
}

fn refuse(status: StatusCode, detail: &str) -> Response {
    let mut response = (status, Json(json!({ "detail": detail, "causes": [] }))).into_response();
    if let Ok(value) = HeaderValue::from_str(detail) {
        response.headers_mut().insert("x-sentry-error", value);
    }
    response
}

/// The DSN key: `?sentry_key=`, `X-Sentry-Auth: Sentry sentry_key=…`, or an envelope's `dsn`.
fn sentry_key(
    query: &Map<String, Value>,
    headers: &HeaderMap,
    dsn: Option<&str>,
) -> Option<String> {
    if let Some(key) = query.get("sentry_key").and_then(Value::as_str) {
        return Some(key.to_owned());
    }
    for name in [
        HeaderName::from_static("x-sentry-auth"),
        header::AUTHORIZATION,
    ] {
        if let Some(found) = headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                value
                    .split([',', ' '])
                    .find_map(|part| part.trim().strip_prefix("sentry_key="))
            })
        {
            return Some(found.to_owned());
        }
    }
    let dsn = dsn?;
    let (_, rest) = dsn.split_once("://")?;
    let (key, _) = rest.split_once('@')?;
    Some(key.split(':').next().unwrap_or(key).to_owned())
}

/// The project whose number is in the path and whose token is the DSN key.
async fn project(state: &AppState, number: &str, key: Option<String>) -> Result<Project, Response> {
    let number: i64 = number
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .map_err(|_| refuse(StatusCode::NOT_FOUND, "unknown project"))?;
    let key = key.ok_or_else(|| refuse(StatusCode::FORBIDDEN, "missing sentry_key"))?;
    let mut db = state.db.clone();
    let project = Project::filter_by_api_token(&key)
        .first()
        .exec(&mut db)
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "database unavailable"))?
        .ok_or_else(|| refuse(StatusCode::UNAUTHORIZED, "unknown sentry_key"))?;
    if project.number != number {
        return Err(refuse(
            StatusCode::UNAUTHORIZED,
            "the sentry_key belongs to another project",
        ));
    }
    Ok(project)
}

/// The body, decompressed by `Content-Encoding` (or by its gzip magic), refused past
/// [`MAX_BODY_BYTES`]; what it decompresses to is held in `held`.
fn decompress(headers: &HeaderMap, body: &[u8], held: &mut Held) -> Result<Vec<u8>, Refused> {
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let result = match encoding.as_str() {
        "gzip" | "x-gzip" => read_to_vec(flate2::read::GzDecoder::new(body), MAX_BODY_BYTES, held),
        "deflate" => {
            match read_to_vec(flate2::read::ZlibDecoder::new(body), MAX_BODY_BYTES, held) {
                Err(ReadError::Io(_)) => read_to_vec(
                    flate2::read::DeflateDecoder::new(body),
                    MAX_BODY_BYTES,
                    held,
                ),
                other => other,
            }
        }
        "" | "identity" if body.starts_with(&[0x1f, 0x8b]) => {
            read_to_vec(flate2::read::GzDecoder::new(body), MAX_BODY_BYTES, held)
        }
        "" | "identity" => {
            held.take(body.len()).map_err(|_| busy())?;
            return Ok(body.to_vec());
        }
        other => {
            return Err(Refused(
                StatusCode::BAD_REQUEST,
                format!("unsupported Content-Encoding {other}"),
            ));
        }
    };
    result.map_err(|error| match error {
        ReadError::Io(_) => Refused(
            StatusCode::BAD_REQUEST,
            "the body can't be decompressed".into(),
        ),
        ReadError::TooLarge => Refused(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the envelope is too large".into(),
        ),
        ReadError::Busy => busy(),
    })
}

/// Intake's budget of bytes in flight is spent: Sentry's SDKs retry a 503.
fn busy() -> Refused {
    Refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "transient error, please retry".into(),
    )
}

/// A refusal decided off the async workers, answered by [`refuse`].
struct Refused(StatusCode, String);

impl From<Refused> for Response {
    fn from(Refused(status, detail): Refused) -> Self {
        refuse(status, &detail)
    }
}

fn too_large(detail: &str) -> Response {
    refuse(StatusCode::PAYLOAD_TOO_LARGE, detail)
}

/// One envelope item: its type, and its payload as a range of the body.
struct Item {
    kind: String,
    payload: Range<usize>,
}

/// Parses `header\n(item-header\npayload\n)*`; a payload without `length` runs to the next newline.
fn parse_envelope(body: &[u8]) -> Result<(Value, Vec<Item>), &'static str> {
    let line = |from: usize| -> (usize, usize) {
        let end = body[from..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(body.len(), |at| from + at);
        (end, (end + 1).min(body.len()))
    };
    let (end, mut at) = line(0);
    let header: Value =
        serde_json::from_slice(&body[..end]).map_err(|_| "invalid envelope header")?;
    let mut items = Vec::new();
    while at < body.len() {
        let (end, next) = line(at);
        if body[at..end].iter().all(u8::is_ascii_whitespace) {
            at = next;
            continue;
        }
        let item: Value =
            serde_json::from_slice(&body[at..end]).map_err(|_| "invalid item header")?;
        at = next;
        let payload = match item.get("length").and_then(Value::as_u64) {
            Some(length) => {
                let end = usize::try_from(length)
                    .ok()
                    .and_then(|length| at.checked_add(length))
                    .filter(|end| *end <= body.len())
                    .ok_or("an item's length runs past the envelope")?;
                let payload = at..end;
                at = (end + 1).min(body.len());
                payload
            }
            None => {
                let (end, next) = line(at);
                let payload = at..end;
                at = next;
                payload
            }
        };
        items.push(Item {
            kind: item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            payload,
        });
    }
    Ok((header, items))
}

/// The project of a key sent outside the body, checked before the body is read.
async fn project_of_header_key(
    state: &AppState,
    number: &str,
    query: &Map<String, Value>,
    headers: &HeaderMap,
) -> Result<Option<Project>, Response> {
    match sentry_key(query, headers, None) {
        Some(key) => project(state, number, Some(key)).await.map(Some),
        None => Ok(None),
    }
}

async fn envelope(
    State(state): State<AppState>,
    address: ClientAddress,
    Path(number): Path<String>,
    Query(query): Query<Map<String, Value>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > MAX_BODY_BYTES {
        return too_large("the envelope is too large");
    }
    let known = match project_of_header_key(&state, &number, &query, &headers).await {
        Ok(known) => known,
        Err(response) => return response,
    };
    let read_headers = headers.clone();
    let mut held = state.in_flight.share();
    let read = cpu::run(move || {
        let body = decompress(&read_headers, &body, &mut held)?;
        let (header, items) = parse_envelope(&body)
            .map_err(|detail| Refused(StatusCode::BAD_REQUEST, detail.into()))?;
        Ok::<_, Refused>((body, header, items, held))
    })
    .await;
    let (body, header, items, held) = match read {
        Ok(read) => read,
        Err(refused) => return refused.into(),
    };
    let project = match known {
        Some(project) => project,
        None => {
            let key = sentry_key(&query, &headers, header.get("dsn").and_then(Value::as_str));
            match project(&state, &number, key).await {
                Ok(project) => project,
                Err(response) => return response,
            }
        }
    };
    let writer = state.events.clone();
    let symbols = state.symbols.clone();
    let ip = address.text();
    cpu::run(move || {
        let _held = held;
        let mut events = Vec::new();
        for item in items.iter().filter(|item| item.kind == "event") {
            let payload = &body[item.payload.clone()];
            if payload.len() > MAX_EVENT_BYTES {
                return too_large("the event is larger than 1 MiB");
            }
            let Ok(event) = serde_json::from_slice::<Value>(payload) else {
                return refuse(StatusCode::BAD_REQUEST, "an event item isn't JSON");
            };
            events.extend(to_event(
                project.id,
                &event,
                &header,
                &headers,
                ip.clone(),
                Some(&symbols),
            ));
        }
        accept(
            &writer,
            events,
            header.get("event_id").and_then(Value::as_str),
        )
    })
    .await
}

async fn store(
    State(state): State<AppState>,
    address: ClientAddress,
    Path(number): Path<String>,
    Query(query): Query<Map<String, Value>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let project = match project(&state, &number, sentry_key(&query, &headers, None)).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let writer = state.events.clone();
    let symbols = state.symbols.clone();
    let ip = address.text();
    let mut held = state.in_flight.share();
    cpu::run(move || {
        let body = match decompress(&headers, &body, &mut held) {
            Ok(body) => body,
            Err(refused) => return refused.into(),
        };
        if body.len() > MAX_EVENT_BYTES {
            return too_large("the event is larger than 1 MiB");
        }
        let Ok(event) = serde_json::from_slice::<Value>(&body) else {
            return refuse(StatusCode::BAD_REQUEST, "the event isn't JSON");
        };
        let events = to_event(
            project.id,
            &event,
            &Value::Null,
            &headers,
            ip,
            Some(&symbols),
        )
        .into_iter()
        .collect();
        accept(
            &writer,
            events,
            event.get("event_id").and_then(Value::as_str),
        )
    })
    .await
}

fn accept(writer: &EventWriter, events: Vec<NewEvent>, event_id: Option<&str>) -> Response {
    if events
        .iter()
        .any(|event| event.properties.len() > MAX_EVENT_BYTES)
    {
        return too_large("the event is larger than 1 MiB");
    }
    if writer.try_send_all(events).is_err() {
        let mut response = refuse(StatusCode::TOO_MANY_REQUESTS, "Oxtrail is busy");
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("10"));
        return response;
    }
    Json(match event_id {
        Some(id) => json!({ "id": id }),
        None => json!({}),
    })
    .into_response()
}

/// A Sentry error event as the `$exception` event a PostHog SDK would send; `None` for non-errors.
fn to_event(
    project_id: uuid::Uuid,
    event: &Value,
    envelope: &Value,
    headers: &HeaderMap,
    ip: Option<String>,
    symbols: Option<&Symbols>,
) -> Option<NewEvent> {
    let received_at_ms = clock::now_ms();
    let text = |pointer: &str| {
        event
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let event_id = text("/event_id").or_else(|| {
        envelope
            .get("event_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let platform = text("/platform").unwrap_or_else(|| "other".to_owned());
    let sdk = text("/sdk/name").unwrap_or_default();

    let values: Vec<Value> = match event.get("exception") {
        Some(Value::Object(exception)) => exception
            .get("values")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Some(Value::Array(values)) => values.clone(),
        _ => Vec::new(),
    };
    let debug_ids = debug_ids(event);
    let hermes = text("/contexts/react_native_context/js_engine").as_deref() == Some("hermes");
    let read = |legacy: bool| -> Vec<Value> {
        let reading = Reading {
            event,
            platform: &platform,
            sdk: &sdk,
            debug_ids: &debug_ids,
            hermes,
            legacy,
        };
        values
            .iter()
            .rev()
            .filter(|value| value.get("type").is_some() || value.get("value").is_some())
            .map(|value| exception(value, &reading))
            .collect()
    };
    let mut list = read(false);
    // The list the previous version made, for the fingerprint of issues it made (errors.md §1).
    let previous = (platform == "cocoa" || hermes).then(|| Value::Array(read(true)));
    if list.is_empty() {
        // A message (`captureMessage`), as posthog-ios sends messages.
        let message = text("/logentry/formatted")
            .or_else(|| text("/message/formatted"))
            .or_else(|| text("/message"))
            .or_else(|| text("/logentry/message"))?;
        list.push(json!({
            "type": "Message",
            "value": message,
            "mechanism": { "type": "message", "handled": true, "synthetic": true },
        }));
    }

    let user = |key: &str| text(&format!("/user/{key}")).filter(|value| !value.is_empty());
    let known = user("id")
        .or_else(|| user("email"))
        .or_else(|| user("username"));
    let distinct_id = normalize_distinct_id(
        &known
            .clone()
            .unwrap_or_else(|| format!("sentry:{}", event_id.clone().unwrap_or_default())),
    );
    let mut properties = Map::new();
    properties.insert("$exception_list".into(), Value::Array(list));
    let images = macho_images(event);
    if !images.is_empty() {
        properties.insert("$debug_images".into(), Value::Array(images));
    }
    properties.insert(
        "$exception_level".into(),
        json!(text("/level").unwrap_or_else(|| "error".to_owned())),
    );
    if let Some(id) = &event_id {
        properties.insert("$sentry_event_id".into(), json!(id));
    }
    if !sdk.is_empty() {
        properties.insert("$lib".into(), json!(sdk));
    }
    if let Some(version) = text("/sdk/version") {
        properties.insert("$lib_version".into(), json!(version));
    }
    if let Some(source) = values
        .last()
        .and_then(|value| value.pointer("/mechanism/type"))
        .and_then(Value::as_str)
    {
        properties.insert("$exception_source".into(), json!(source));
    }
    if let Some(fingerprint) = fingerprint(event) {
        properties.insert("$exception_fingerprint".into(), json!(fingerprint));
    }
    if let Some(email) = user("email") {
        properties.insert("email".into(), json!(email));
    }
    if let Some(url) = text("/request/url") {
        if let Some(rest) = url.split_once("://").map(|(_, rest)| rest) {
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
            properties.insert("$host".into(), json!(host));
            let path = rest.find('/').map_or("/", |at| &rest[at..]);
            let end = path.find(['?', '#']).unwrap_or(path.len());
            properties.insert("$pathname".into(), json!(&path[..end]));
        }
        properties.insert("$current_url".into(), json!(url));
    }
    let user_agent = event
        .pointer("/request/headers/User-Agent")
        .or_else(|| event.pointer("/request/headers/user-agent"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            headers
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        });
    if let Some(agent) = user_agent {
        properties.insert("$raw_user_agent".into(), json!(agent));
    }
    for (pointer, key) in [
        ("/contexts/browser/name", "$browser"),
        ("/contexts/browser/version", "$browser_version"),
        ("/contexts/os/name", "$os"),
        ("/contexts/os/version", "$os_version"),
        ("/contexts/device/model", "$device_model"),
        ("/contexts/device/manufacturer", "$device_manufacturer"),
        ("/contexts/app/app_identifier", "$app_namespace"),
        ("/contexts/app/app_name", "$app_name"),
        ("/contexts/app/app_version", "$app_version"),
        ("/contexts/app/app_build", "$app_build"),
        ("/contexts/trace/trace_id", "$trace_id"),
        ("/contexts/trace/span_id", "$span_id"),
        ("/release", "$sentry_release"),
        ("/environment", "$sentry_environment"),
        ("/server_name", "$sentry_server_name"),
        ("/transaction", "$sentry_transaction"),
    ] {
        if let Some(value) = text(pointer) {
            properties.insert(key.into(), json!(value));
        }
    }
    // Sentry's `release` is `package@version+build`: it names the app's release where `contexts.app` doesn't.
    if let Some(release) = text("/release")
        && let Some((namespace, version)) = release.rsplit_once('@')
        && !namespace.is_empty()
        && !version.is_empty()
    {
        let (version, build) = match version.split_once('+') {
            Some((version, build)) => (version, Some(build)),
            None => (version, None),
        };
        for (key, value) in [
            ("$app_namespace", Some(namespace)),
            ("$app_version", Some(version)),
            ("$app_build", build),
        ] {
            if let Some(value) = value
                && !properties.contains_key(key)
            {
                properties.insert(key.into(), json!(value));
            }
        }
    }
    if let Some(tags) = event.get("tags").filter(|tags| !tags.is_null()) {
        properties.insert("$sentry_tags".into(), tags.clone());
    }
    if known.is_none() {
        properties.insert("$process_person_profile".into(), json!(false));
    }

    let timestamp_ms = match event.get("timestamp") {
        Some(Value::Number(seconds)) => seconds.as_f64().map(|seconds| (seconds * 1000.0) as i64),
        Some(Value::String(text)) => crate::intake::time::parse_lenient(text),
        _ => None,
    }
    .unwrap_or(received_at_ms);
    let uuid = event_id
        .as_deref()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .unwrap_or_else(uuid::Uuid::now_v7);
    let person = persons::prepare("$exception", &mut properties);
    let exception = super::prepare_full(
        "$exception",
        &mut properties,
        symbols.map(|symbols| (symbols, project_id)),
        previous,
    );
    Some(NewEvent {
        uuid,
        project_id,
        event: "$exception".to_owned(),
        distinct_id,
        timestamp_ms,
        received_at_ms,
        properties: Value::Object(properties).to_string(),
        ip,
        person,
        exception,
    })
}

/// Sentry's `fingerprint`: absent or `{{ default }}` alone means PostHog's own; otherwise its parts, with
/// `{{ default }}` standing for the type and message.
fn fingerprint(event: &Value) -> Option<String> {
    let parts: Vec<String> = event
        .get("fingerprint")?
        .as_array()?
        .iter()
        .map(|part| {
            part.as_str()
                .map_or_else(|| part.to_string(), str::to_owned)
        })
        .collect();
    let is_default = |part: &String| part.replace(' ', "") == "{{default}}";
    if parts.is_empty() || parts.iter().all(is_default) {
        return None;
    }
    let default = || {
        let first = event
            .pointer("/exception/values")
            .and_then(Value::as_array)
            .and_then(|values| values.last());
        let part = |key: &str| {
            first
                .and_then(|value| value.get(key))
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        format!("{}: {}", part("type"), part("value"))
    };
    Some(
        parts
            .iter()
            .map(|part| {
                if is_default(part) {
                    default()
                } else {
                    part.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\u{1f}"),
    )
}

/// Sentry's `debug_meta.images` of type `sourcemap`: each script's debug id, by its URL.
fn debug_ids(event: &Value) -> HashMap<String, String> {
    event
        .pointer("/debug_meta/images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|image| image.get("type").and_then(Value::as_str) == Some("sourcemap"))
        .filter_map(|image| {
            let file = image.get("code_file").and_then(Value::as_str)?;
            let id = image.get("debug_id").and_then(Value::as_str)?;
            Some((file.to_owned(), id.to_owned()))
        })
        .collect()
}

/// The `abs_path` of the frame both Dart SDKs put between the traces of an asynchronous chain.
const ASYNC_GAP: &str = "<asynchronous suspension>";

/// Sentry Dart's gap frame (only `abs_path`, `sentry_stack_trace_factory.dart`) as posthog_flutter's
/// (`dart_exception_processor.dart`); `None` for any other frame.
fn dart_gap(frame: &Value) -> Option<Value> {
    let bare = frame.get("platform").and_then(Value::as_str).is_none();
    (bare && frame.get("abs_path").and_then(Value::as_str) == Some(ASYNC_GAP)).then(
        || json!({ "platform": "dart", "abs_path": ASYNC_GAP, "in_app": false, "synthetic": true }),
    )
}

/// How one event's exceptions are read: as this version does, or as the previous one did (`legacy`).
struct Reading<'a> {
    event: &'a Value,
    platform: &'a str,
    sdk: &'a str,
    debug_ids: &'a HashMap<String, String>,
    /// React Native on Hermes, as Sentry's `react_native_context` says.
    hermes: bool,
    legacy: bool,
}

/// A Sentry exception value as a `$exception_list` item, its frames as the platform's PostHog SDK sends them.
fn exception(value: &Value, reading: &Reading) -> Value {
    let text = |key: &str| value.get(key).and_then(Value::as_str);
    let (platform, sdk) = (reading.platform, reading.sdk);
    let node = platform == "node"
        || [
            "sentry.javascript.node",
            "sentry.javascript.bun",
            "sentry.javascript.deno",
        ]
        .iter()
        .any(|name| sdk.starts_with(name));
    let dart = sdk.starts_with("sentry.dart");
    let mut kind = text("type").unwrap_or("Error");
    let mut module = text("module");
    let nserror = value.pointer("/mechanism/type").and_then(Value::as_str) == Some("NSError");
    if !reading.legacy
        && sdk == "sentry.cocoa"
        && nserror
        && let Some((bridged_module, name)) = bridged(kind)
    {
        kind = name;
        module = Some(bridged_module);
    }
    let mut item = json!({
        "type": kind,
        "value": text("value").unwrap_or_default(),
    });
    if let Some(module) = module {
        item["module"] = json!(module);
    }
    if let Some(mechanism) = value.get("mechanism").and_then(Value::as_object) {
        let mut kept = Map::new();
        for key in [
            "type",
            "handled",
            "synthetic",
            "exception_id",
            "parent_id",
            "source",
        ] {
            if let Some(field) = mechanism.get(key) {
                kept.insert(key.into(), field.clone());
            }
        }
        item["mechanism"] = Value::Object(kept);
    }
    let frames = value
        .pointer("/stacktrace/frames")
        .and_then(Value::as_array)
        .or_else(|| {
            (!reading.legacy && platform == "cocoa")
                .then(|| thread_frames(reading.event, value.get("thread_id")))
                .flatten()
        });
    if let Some(frames) = frames {
        let mut frames: Vec<Value> = frames
            .iter()
            .map(|frame| match dart_gap(frame) {
                Some(gap) if dart => gap,
                _ => self::frame(frame, reading, node),
            })
            .collect();
        // posthog-js, posthog-node and posthog-react-native fold repeated cycles; Sentry's JavaScript SDKs don't.
        if sdk.starts_with("sentry.javascript.") {
            super::cycles::fold(&mut frames);
        }
        item["stacktrace"] = json!({ "type": "raw", "frames": frames });
    }
    item
}

/// A Swift error bridged to `NSError`, typed by its domain (`ShopFeatures.PaymentError`): its module
/// and type as posthog-ios writes them; `None` for a plain domain such as `NSURLErrorDomain`.
fn bridged(kind: &str) -> Option<(&str, &str)> {
    let (module, name) = kind.rsplit_once('.')?;
    let segment = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_uppercase())
            && part.chars().all(|c| c.is_alphanumeric() || c == '_')
    };
    (module.split('.').all(segment) && segment(name)).then_some((module, name))
}

/// The frames of the thread an exception happened on: its `thread_id`, else the current, else the crashed one.
fn thread_frames<'a>(event: &'a Value, thread_id: Option<&Value>) -> Option<&'a Vec<Value>> {
    let threads = event.pointer("/threads/values")?.as_array()?;
    let frames = |thread: &'a Value| thread.pointer("/stacktrace/frames")?.as_array();
    let pick = |test: &dyn Fn(&Value) -> bool| {
        threads
            .iter()
            .filter(|thread| test(thread))
            .find_map(frames)
    };
    let flag =
        |key: &'static str| move |thread: &Value| thread.get(key) == Some(&Value::Bool(true));
    thread_id
        .and_then(|id| pick(&|thread: &Value| thread.get("id") == Some(id)))
        .or_else(|| pick(&flag("current")))
        .or_else(|| pick(&flag("crashed")))
}

/// Sentry's `debug_meta.images` of type `macho` as posthog-ios's `$debug_images`, debug ids uppercase.
fn macho_images(event: &Value) -> Vec<Value> {
    event
        .pointer("/debug_meta/images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|image| image.get("type").and_then(Value::as_str) == Some("macho"))
        .take(super::apple::MAX_IMAGES)
        .filter_map(|image| {
            let mut kept = Map::new();
            kept.insert("type".into(), json!("macho"));
            let id = image.get("debug_id").and_then(Value::as_str)?;
            kept.insert("debug_id".into(), json!(id.to_uppercase()));
            for key in [
                "image_addr",
                "image_vmaddr",
                "image_size",
                "code_file",
                "arch",
            ] {
                if let Some(field) = image.get(key).filter(|field| !field.is_null()) {
                    kept.insert(key.into(), field.clone());
                }
            }
            Some(Value::Object(kept))
        })
        .collect()
}

/// A cocoa frame with an address as posthog-ios's `apple` frame: its module is its image's file name.
fn apple_frame(frame: &Value) -> Value {
    let mut out = Map::new();
    out.insert("platform".into(), json!("apple"));
    for key in [
        "instruction_addr",
        "image_addr",
        "symbol_addr",
        "package",
        "function",
        "filename",
        "lineno",
        "colno",
        "in_app",
    ] {
        if let Some(field) = frame.get(key).filter(|field| !field.is_null()) {
            out.insert(key.into(), field.clone());
        }
    }
    if let Some(package) = frame.get("package").and_then(Value::as_str) {
        out.insert(
            "module".into(),
            json!(package.rsplit('/').next().unwrap_or(package)),
        );
    }
    Value::Object(out)
}

fn frame(frame: &Value, reading: &Reading, node: bool) -> Value {
    let platform = frame
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or(reading.platform);
    if !reading.legacy && platform == "cocoa" && frame.get("instruction_addr").is_some() {
        return apple_frame(frame);
    }
    let hermes = reading.hermes && !reading.legacy;
    let mut out = Map::new();
    let (posthog, js) = match platform {
        "javascript" if node => ("node:javascript", true),
        "javascript" if hermes => ("hermes", true),
        "javascript" => ("web:javascript", true),
        "node" => ("node:javascript", true),
        "python" | "java" | "ruby" | "php" => (platform, false),
        "dart" if frame.get("abs_path").is_some() => ("dart", false),
        _ => ("custom", false),
    };
    out.insert("platform".into(), json!(posthog));
    if posthog == "custom" {
        out.insert("lang".into(), json!(platform));
    }
    for key in [
        "filename",
        "abs_path",
        "function",
        "lineno",
        "colno",
        "in_app",
        "context_line",
        "pre_context",
        "post_context",
    ] {
        if let Some(field) = frame.get(key).filter(|field| !field.is_null()) {
            out.insert(key.into(), field.clone());
        }
    }
    // PostHog's JavaScript frames carry no module; Sentry Node's would split issues.
    if !js && let Some(module) = frame.get("module").filter(|module| !module.is_null()) {
        out.insert("module".into(), module.clone());
    }
    // PostHog's CLI adopts a bundle's debug id as its chunk id, so a Sentry frame finds the same set.
    if matches!(posthog, "web:javascript" | "hermes")
        && let Some(id) = ["abs_path", "filename"]
            .iter()
            .filter_map(|key| frame.get(*key).and_then(Value::as_str))
            .find_map(|file| reading.debug_ids.get(file))
    {
        out.insert("chunk_id".into(), json!(id));
    }
    out.entry("function").or_insert_with(|| json!("?"));
    out.entry("filename").or_insert_with(|| json!(""));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_without_length_run_to_the_newline() {
        let body = b"{\"event_id\":\"6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d\"}\n{\"type\":\"event\"}\n{\"a\":1}\n{\"type\":\"attachment\",\"length\":3}\nabc\n{\"type\":\"session\"}\n{}";
        let (header, items) = parse_envelope(body).unwrap();
        assert_eq!(header["event_id"], "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d");
        let kinds: Vec<&str> = items.iter().map(|item| item.kind.as_str()).collect();
        assert_eq!(kinds, ["event", "attachment", "session"]);
        assert_eq!(&body[items[0].payload.clone()], b"{\"a\":1}");
        assert_eq!(&body[items[1].payload.clone()], b"abc");
        assert!(parse_envelope(b"{}\n{\"type\":\"event\",\"length\":99}\n{}").is_err());
    }

    /// The worked example: Sentry JS sends the same TypeError posthog-js does, so it gets the same issue.
    #[test]
    fn a_sentry_error_fingerprints_like_posthog_js() {
        let event = json!({
            "event_id": "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d", "timestamp": 1796119200.1, "platform": "javascript",
            "level": "error", "release": "shop@1.4.0",
            "exception": { "values": [{ "type": "TypeError", "value": "Cannot read properties of undefined (reading 'id')",
                "mechanism": { "type": "generic", "handled": true },
                "stacktrace": { "frames": [
                    { "filename": "https://shop.example.com/static/checkout.js", "function": "HTMLButtonElement.onCheckout", "in_app": true, "lineno": 10, "colno": 5 },
                    { "filename": "https://shop.example.com/static/cart.js", "function": "getCartItem", "in_app": true, "lineno": 42, "colno": 17 }
                ] } }] },
            "request": { "url": "https://shop.example.com/checkout" },
            "user": { "id": "u_42" },
            "sdk": { "name": "sentry.javascript.browser", "version": "10.0.0" }
        });
        let event = to_event(
            uuid::Uuid::nil(),
            &event,
            &Value::Null,
            &HeaderMap::new(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(event.distinct_id, "u_42");
        assert_eq!(
            event.uuid.simple().to_string(),
            "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d"
        );
        assert_eq!(event.timestamp_ms, 1_796_119_200_100);
        assert_eq!(
            event.exception.unwrap().fingerprint,
            "d2fddc6a58e4c5ea1d6f33148bbdc8bff2230aead7907ecbff4fc19ad07361af7e0154f5404166a70c3608710fd4c4d37aea249a74e2892d984b70d6c817c471"
        );
        let properties: Value = serde_json::from_str(&event.properties).unwrap();
        assert_eq!(properties["$lib"], "sentry.javascript.browser");
        assert_eq!(properties["$pathname"], "/checkout");
    }

    fn sentry_fingerprint(event: &Value) -> (String, Value) {
        let event = to_event(
            uuid::Uuid::nil(),
            event,
            &Value::Null,
            &HeaderMap::new(),
            None,
            None,
        )
        .unwrap();
        let properties: Value = serde_json::from_str(&event.properties).unwrap();
        (
            event.exception.unwrap().fingerprint,
            properties["$exception_list"][0]["stacktrace"]["frames"].clone(),
        )
    }

    fn posthog_fingerprint(lib: &str, kind: &str, frames: Value) -> String {
        let mut properties = json!({ "$lib": lib, "$exception_list": [{ "type": kind,
            "value": "Payment provider unreachable", "stacktrace": { "type": "raw", "frames": frames } }] });
        super::super::prepare("$exception", properties.as_object_mut().unwrap())
            .unwrap()
            .fingerprint
    }

    /// posthog_flutter's and sentry_flutter's frames of one trace, an asynchronous gap included: one issue.
    #[test]
    fn a_sentry_dart_gap_fingerprints_like_posthog_flutters() {
        let dart = |abs_path: &str, function: &str, line: u64| {
            json!({ "platform": "dart", "abs_path": abs_path, "function": function, "in_app": true,
                "filename": abs_path.rsplit('/').next(), "package": "oxtrail_shop", "lineno": line, "colno": 5 })
        };
        let shop = "package:oxtrail_shop/shop.dart";
        let posthog = json!([dart(shop, "Shop.load", 9),
            { "platform": "dart", "abs_path": ASYNC_GAP, "in_app": false, "synthetic": true },
            dart(shop, "Shop.checkOut", 52), dart(shop, "Shop._chargeCard", 64)]);
        let sentry = json!({ "event_id": "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7e", "platform": "other",
            "exception": { "values": [{ "type": "PaymentFailure", "value": "Payment provider unreachable",
                "stacktrace": { "frames": [dart(shop, "Shop.load", 9), { "abs_path": ASYNC_GAP },
                    dart(shop, "Shop.checkOut", 52), dart(shop, "Shop._chargeCard", 64)] } }] },
            "sdk": { "name": "sentry.dart.flutter", "version": "10.5.0" } });
        let (fingerprint, frames) = sentry_fingerprint(&sentry);
        assert_eq!(frames[1], posthog[1]);
        assert_eq!(
            fingerprint,
            posthog_fingerprint("posthog-flutter", "PaymentFailure", posthog)
        );
    }

    /// A recursion from one call site, which posthog-react-native folds and Sentry sends whole: one issue.
    #[test]
    fn a_sentry_javascript_stack_folds_like_posthogs() {
        let js = |function: &str, line: u64, column: u64| json!({ "filename": "app:///index.android.bundle", "function": function, "lineno": line, "colno": column });
        let with_platform = |frames: &[Value]| {
            let mut frames = frames.to_vec();
            for frame in &mut frames {
                frame["platform"] = json!("hermes");
            }
            Value::Array(frames)
        };
        let outer = js("onPress", 1, 400);
        let retry = js("retry", 1, 230);
        let posthog = [
            outer.clone(),
            retry.clone(),
            js("retry", 1, 260),
            js("chargeCard", 1, 90),
        ];
        let mut sent = posthog.to_vec();
        sent.insert(1, retry);
        let sentry = json!({ "event_id": "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7f", "platform": "javascript",
            "contexts": { "react_native_context": { "js_engine": "hermes" } },
            "exception": { "values": [{ "type": "Error", "value": "Payment provider unreachable",
                "stacktrace": { "frames": sent } }] },
            "sdk": { "name": "sentry.javascript.react-native", "version": "8.36.0" } });
        let (fingerprint, frames) = sentry_fingerprint(&sentry);
        assert_eq!(frames.as_array().unwrap().len(), 4);
        assert_eq!(
            fingerprint,
            posthog_fingerprint("posthog-react-native", "Error", with_platform(&posthog))
        );
        let mut android = sentry.clone();
        android["sdk"]["name"] = json!("sentry.java.android");
        assert_eq!(sentry_fingerprint(&android).1.as_array().unwrap().len(), 5);
    }

    fn stored(event: &Value) -> (crate::errors::ExceptionStep, Value) {
        let event = to_event(
            uuid::Uuid::nil(),
            event,
            &Value::Null,
            &HeaderMap::new(),
            None,
            None,
        )
        .unwrap();
        (
            event.exception.unwrap(),
            serde_json::from_str(&event.properties).unwrap(),
        )
    }

    fn sha512(parts: &[&str]) -> String {
        use sha2::{Digest, Sha512};
        let mut hasher = Sha512::new();
        for part in parts {
            hasher.update(part.as_bytes());
        }
        crate::errors::hex(&hasher.finalize())
    }

    /// sentry-cocoa 9.35.0's `SentrySDK.capture(error:)` from the iOS example, as it arrived (paths cut).
    fn cocoa_event() -> Value {
        let runner = "/tmp/examples/ios/.build/out/Products/Debug/shop-runner";
        json!({ "event_id": "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c80", "platform": "cocoa",
            "sdk": { "name": "sentry.cocoa", "version": "9.35.0" },
            "exception": { "values": [{ "value": "Payment provider unreachable (Code: 1)",
                "type": "ShopFeatures.PaymentError",
                "mechanism": { "type": "NSError", "description": "Payment provider unreachable",
                    "meta": { "ns_error": { "code": 1, "domain": "ShopFeatures.PaymentError" } } } }] },
            "threads": { "values": [
                { "id": 1, "current": false, "crashed": false },
                { "id": 0, "current": true, "crashed": false, "main": true, "stacktrace": { "frames": [
                    { "package": "dyld", "instruction_addr": "0x000000018e554d7c", "image_addr": "0x000000018e523000", "in_app": false },
                    { "package": runner, "instruction_addr": "0x00000001042d21c4", "image_addr": "0x00000001042d0000", "in_app": false },
                    { "package": runner, "instruction_addr": "0x0000000104513ed0", "image_addr": "0x00000001042d0000", "in_app": false }] } }] },
            "debug_meta": { "images": [
                { "image_vmaddr": "0x0000000180487000", "debug_id": "d8104ed6-185e-3a2f-ad71-b91eddbe2598",
                  "image_addr": "0x000000018e523000", "type": "macho", "image_size": 785540, "code_file": "dyld" },
                { "image_vmaddr": "0x0000000100000000", "debug_id": "7919FB80-2CBF-3C96-A713-BA051885A568",
                  "image_addr": "0x00000001042d0000", "type": "macho", "image_size": 2703360, "code_file": runner },
                { "type": "sourcemap", "debug_id": "x", "code_file": "app.js" }] } })
    }

    /// §2 (a) and (d): the current thread's frames as posthog-ios's `apple` frames, the debug images
    /// kept, and the Swift error's bridged domain read back as its module and type.
    #[test]
    fn a_sentry_cocoa_error_reads_like_posthog_ios() {
        let (step, properties) = stored(&cocoa_event());
        let item = &properties["$exception_list"][0];
        assert_eq!(
            (&item["type"], &item["module"]),
            (&json!("PaymentError"), &json!("ShopFeatures"))
        );
        let frames = item["stacktrace"]["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(
            frames[0],
            json!({ "platform": "apple", "module": "dyld", "package": "dyld", "in_app": false,
                "instruction_addr": "0x000000018e554d7c", "image_addr": "0x000000018e523000" })
        );
        assert_eq!(frames[2]["module"], "shop-runner");
        assert!(frames[2].get("function").is_none());
        let images = properties["$debug_images"].as_array().unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(
            images[0]["debug_id"],
            "D8104ED6-185E-3A2F-AD71-B91EDDBE2598"
        );
        assert_eq!(images[1]["image_size"], 2703360);
        assert_eq!(
            step.fingerprint,
            sha512(&[
                "PaymentError",
                "dyld +*",
                "dyld",
                "shop-runner +*",
                "shop-runner",
                "",
                "swift",
                "shop-runner +*",
                "shop-runner",
                "",
                "swift"
            ])
        );
        assert_eq!(
            step.earlier,
            [sha512(&[
                "ShopFeatures.PaymentError",
                "Payment provider unreachable (Code: #)"
            ])],
            "the previous version kept no stack"
        );
    }

    #[test]
    fn the_error_type_is_corrected_only_for_a_bridged_swift_error() {
        let kind = |sdk: &str, mechanism: &str, kind: &str| {
            let mut event = cocoa_event();
            event["sdk"]["name"] = json!(sdk);
            event["exception"]["values"][0]["mechanism"]["type"] = json!(mechanism);
            event["exception"]["values"][0]["type"] = json!(kind);
            let item = stored(&event).1["$exception_list"][0].clone();
            (item["type"].clone(), item.get("module").cloned())
        };
        let swift = (json!("PaymentError"), Some(json!("ShopFeatures")));
        assert_eq!(
            kind("sentry.cocoa", "NSError", "ShopFeatures.PaymentError"),
            swift
        );
        assert_eq!(
            kind("sentry.cocoa", "NSError", "Shop.Features.PaymentError").1,
            Some(json!("Shop.Features"))
        );
        let unchanged = |kind: &str| (json!(kind), None);
        assert_eq!(
            kind("sentry.cocoa", "NSError", "NSURLErrorDomain"),
            unchanged("NSURLErrorDomain")
        );
        assert_eq!(
            kind("sentry.cocoa", "NSError", "kCFErrorDomainCFNetwork.x"),
            unchanged("kCFErrorDomainCFNetwork.x")
        );
        assert_eq!(
            kind("sentry.cocoa", "mach", "ShopFeatures.PaymentError"),
            unchanged("ShopFeatures.PaymentError")
        );
        assert_eq!(
            kind(
                "sentry.java.android",
                "NSError",
                "ShopFeatures.PaymentError"
            ),
            unchanged("ShopFeatures.PaymentError")
        );
    }

    #[test]
    fn the_stack_comes_from_the_exceptions_thread_then_the_current_then_the_crashed() {
        let mut event = cocoa_event();
        let frames = |count: usize| json!({ "frames": vec![json!({ "package": "x", "instruction_addr": "0x1" }); count] });
        event["threads"]["values"] = json!([
            { "id": 7, "crashed": true, "stacktrace": frames(1) },
            { "id": 8, "current": true, "stacktrace": frames(2) },
            { "id": 9, "stacktrace": frames(3) }]);
        let count = |event: &Value| {
            stored(event).1["$exception_list"][0]["stacktrace"]["frames"]
                .as_array()
                .map(Vec::len)
        };
        assert_eq!(count(&event), Some(2));
        event["exception"]["values"][0]["thread_id"] = json!(9);
        assert_eq!(count(&event), Some(3));
        event["exception"]["values"][0]["thread_id"] = json!(5);
        event["threads"]["values"][1]["current"] = json!(false);
        assert_eq!(count(&event), Some(1));
        event["exception"]["values"][0]["stacktrace"] = frames(4);
        assert_eq!(count(&event), Some(4), "the exception's own stack first");
        event["platform"] = json!("other");
        event["exception"]["values"][0]
            .as_object_mut()
            .unwrap()
            .remove("stacktrace");
        assert_eq!(count(&event), None, "threads are read for cocoa only");
    }

    #[test]
    fn debug_images_are_bounded() {
        let mut event = cocoa_event();
        let image = json!({ "type": "macho", "debug_id": "a", "image_addr": "0x1" });
        event["debug_meta"]["images"] = json!(vec![image; super::super::apple::MAX_IMAGES + 1]);
        let properties = stored(&event).1;
        assert_eq!(
            properties["$debug_images"].as_array().unwrap().len(),
            super::super::apple::MAX_IMAGES
        );
    }

    /// React Native on Hermes reads as posthog-react-native's `hermes` frames; the previous reading is kept
    /// for the issues it made.
    #[test]
    fn a_sentry_hermes_event_reads_hermes_frames() {
        let event = json!({ "event_id": "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c81", "platform": "javascript",
            "sdk": { "name": "sentry.javascript.react-native", "version": "8.36.0" },
            "contexts": { "react_native_context": { "js_engine": "hermes" } },
            "debug_meta": { "images": [{ "type": "sourcemap", "code_file": "app:///index.android.bundle", "debug_id": "c0ffee" }] },
            "exception": { "values": [{ "type": "Error", "value": "Payment provider unreachable",
                "stacktrace": { "frames": [{ "filename": "app:///index.android.bundle", "function": "chargeCard",
                    "lineno": 1, "colno": 1234, "in_app": true }] } }] } });
        let (step, properties) = stored(&event);
        let frame = &properties["$exception_list"][0]["stacktrace"]["frames"][0];
        assert_eq!(
            (&frame["platform"], &frame["chunk_id"]),
            (&json!("hermes"), &json!("c0ffee"))
        );
        assert_eq!(
            step.fingerprint,
            sha512(&["Error", "index.android.bundle", "chargeCard", "javascript"])
        );
        assert_eq!(step.earlier, [sha512(&["Error", "chargeCard"])]);
        let mut jsc = event.clone();
        jsc["contexts"]["react_native_context"]["js_engine"] = json!("jsc");
        let (step, properties) = stored(&jsc);
        assert_eq!(
            properties["$exception_list"][0]["stacktrace"]["frames"][0]["platform"],
            "web:javascript"
        );
        assert!(step.earlier.is_empty());
    }
}
