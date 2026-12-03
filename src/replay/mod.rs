//! Session replay: recordings at `/s/` as PostHog's capture takes them, summed per session as its
//! replay ingestion does (docs/compat/replay.md).

pub mod api;
pub mod filters;

use std::collections::HashSet;
use std::io::Write;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::clock::now_ms;
use crate::http::AppState;
use crate::intake::budget::Held;
use crate::intake::decode::{self, DecodeError, LegacyInput};
use crate::intake::time::parse_lenient;
use crate::intake::{cpu, raw};
use crate::intake::{normalize_distinct_id, token};
use crate::models::{Recording, RecordingBlock, RecordingConsoleLog, RecordingView};

/// Request bodies larger than this are refused before decoding.
pub const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;
/// Decoded payloads larger than this are refused.
const MAX_DECODED_BYTES: usize = 100 * 1024 * 1024;
const MAX_SESSION_ID_BYTES: usize = 70;
const MAX_URL_BYTES: usize = 4096;
/// Events further than this from now are dropped, as PostHog's ingestion drops them.
const MAX_EVENT_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Clock skew is corrected in steps of this.
const SKEW_STEP_MS: i64 = 5 * 60 * 1000;
/// A segment stays active this long after its last active event.
const ACTIVITY_THRESHOLD_MS: f64 = 5000.0;

/// One request's events of a recording, ready for the writer.
#[derive(Debug)]
pub struct Snapshot {
    pub project_id: uuid::Uuid,
    pub session_id: String,
    pub distinct_id: String,
    pub source: String,
    pub library: Option<String>,
    pub received_ms: i64,
    /// Days its project keeps new recordings, stamped on the recording its first block creates.
    pub retention_days: i64,
    pub summary: Summary,
    /// Gzipped JSON lines of `[windowId, event]`.
    pub block: Vec<u8>,
}

/// What one block adds to its recording.
#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub first_ms: i64,
    pub last_ms: i64,
    pub first_url: Option<String>,
    pub clicks: i64,
    pub keypresses: i64,
    pub mouse_activity: i64,
    pub active_ms: i64,
    pub console_log: i64,
    pub console_warn: i64,
    pub console_error: i64,
    pub size: i64,
    pub event_count: i64,
    /// The block's console lines, once each per level and text, as PostHog keeps them for filters; the first
    /// [`CONSOLE_LINES`].
    pub console_lines: Vec<ConsoleLine>,
}

impl Summary {
    /// Roughly the memory and the rows its console lines take.
    pub fn console_bytes(&self) -> usize {
        self.console_lines
            .iter()
            .map(|line| 64 + line.message.len())
            .sum()
    }
}

/// One console line of a recording, for `console_log_filters`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsoleLine {
    pub timestamp_ms: i64,
    /// `info`, `warn` or `error`.
    pub level: &'static str,
    pub message: String,
}

/// The console level PostHog files an `rrweb/console@1` level under.
pub fn console_level(level: Option<&str>) -> &'static str {
    match level {
        Some("warn" | "countReset") => "warn",
        Some("error" | "assert") => "error",
        _ => "info",
    }
}

/// Characters kept of each text item of a console line…
const CONSOLE_ITEM_CHARS: usize = 2_999;
/// …bytes kept of the line…
pub const CONSOLE_MESSAGE_BYTES: usize = 16 * 1024;
/// …and distinct lines kept of a block.
pub const CONSOLE_LINES: usize = 1_000;

/// A console line's text as PostHog's replay ingestion keeps it: its non-empty text items, cut, joined by spaces;
/// then cut to [`CONSOLE_MESSAGE_BYTES`]. posthog-ios sends one string, which PostHog drops and Oxtrail keeps.
fn console_message(payload: &Value) -> String {
    let items: Vec<&str> = match payload {
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
        Value::String(text) => vec![text],
        _ => Vec::new(),
    };
    let mut message = String::new();
    for item in items.into_iter().filter(|item| !item.is_empty()) {
        if message.len() > CONSOLE_MESSAGE_BYTES {
            break;
        }
        if !message.is_empty() {
            message.push(' ');
        }
        message.extend(item.chars().take(CONSOLE_ITEM_CHARS));
    }
    let mut end = message.len().min(CONSOLE_MESSAGE_BYTES);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message.truncate(end);
    message
}

struct Rejection(StatusCode, String);

impl Rejection {
    fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }
}

/// `/s/`: answers 200 `{"status": "Ok"}` once stored (or for an unknown token), as PostHog's capture does.
pub async fn intake(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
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
    let input = LegacyInput {
        body,
        query_data: param("data").map(str::to_owned),
        query_compression: param("compression").map(str::to_owned),
        content_type: header(header::CONTENT_TYPE).map(str::to_owned),
        content_encoding: header(header::CONTENT_ENCODING).map(str::to_owned),
        second_base64_pass: false,
    };
    let query_sent_at = param("_")
        .or_else(|| param("sent_at"))
        .and_then(|value| value.parse::<i64>().ok());
    let received_ms = now_ms();
    let user_agent = header(header::USER_AGENT).map(str::to_owned);
    let result = accept(&state, input, user_agent, query_sent_at, received_ms).await;
    match result {
        Ok(()) if param("beacon") == Some("1") => StatusCode::NO_CONTENT.into_response(),
        Ok(()) => Json(json!({"status": "Ok"})).into_response(),
        Err(Rejection(status, message)) => (status, message).into_response(),
    }
}

/// Reads the first event's token, session and ids; the project, then whether it records, decide
/// whether the snapshots are read at all.
async fn accept(
    state: &AppState,
    input: LegacyInput,
    user_agent: Option<String>,
    query_sent_at: Option<i64>,
    received_ms: i64,
) -> Result<(), Rejection> {
    let held = state.in_flight.share();
    let request = cpu::run(move || Request::read(&input, user_agent.as_deref(), held)).await?;
    token::validate(&request.token).map_err(|reason| {
        Rejection(
            StatusCode::UNAUTHORIZED,
            format!("API key is not valid: {reason}"),
        )
    })?;
    let project = state
        .tokens
        .project(&request.token)
        .await
        .map_err(|error| {
            tracing::error!(%error, "project lookup failed");
            Rejection(
                StatusCode::SERVICE_UNAVAILABLE,
                "transient error, please retry".into(),
            )
        })?;
    // An unknown project's recordings, and a project's with recording off, are dropped, as PostHog does.
    let Some(project) = project.filter(|project| project.session_recording_opt_in == Some(true))
    else {
        return Ok(());
    };
    let sent_at = request
        .sent_at
        .as_deref()
        .and_then(parse_lenient)
        .or(query_sent_at);
    let skew = sent_at.map_or(0, |sent_at| {
        ((sent_at - received_ms) as f64 / SKEW_STEP_MS as f64).round() as i64 * SKEW_STEP_MS
    });
    let console = project.capture_console_log_opt_in.unwrap_or(true);
    let retention_days = crate::retention::project_recording_days(&project);
    let project_id = project.id;
    let snapshot = cpu::run(move || {
        let mut block = Block::new(
            GzEncoder::new(Vec::new(), Compression::default()),
            &request.window_id,
            console,
        );
        request.split.each(&request.text, |event| {
            snapshots(event, |item| {
                let event = serde_json::from_str::<Value>(item.get())
                    .ok()
                    .and_then(|event| valid_event(event, skew, received_ms));
                match event {
                    Some(event) => block
                        .add(&event)
                        .map_err(|error| Rejection::bad(error.to_string())),
                    None => Ok(()),
                }
            })
        })?;
        let (summary, gzip) = block.finish();
        if summary.event_count == 0 {
            return Ok(None);
        }
        let block = gzip
            .finish()
            .map_err(|error| Rejection::bad(error.to_string()))?;
        Ok(Some(Snapshot {
            project_id,
            session_id: request.session_id,
            distinct_id: request.distinct_id,
            source: request.source,
            library: request.library,
            received_ms,
            retention_days,
            summary,
            block,
        }))
    })
    .await?;
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    state.events.store_recording(snapshot).await.map_err(|_| {
        Rejection(
            StatusCode::SERVICE_UNAVAILABLE,
            "transient error, please retry".into(),
        )
    })
}

/// A request's events, merged under its first event's token, session, window and distinct id.
#[derive(Debug)]
struct Request {
    token: String,
    distinct_id: String,
    session_id: String,
    window_id: String,
    source: String,
    library: Option<String>,
    sent_at: Option<String>,
    /// The decoded body, and where its events are.
    text: String,
    split: raw::Split,
    /// The decoded body in intake's budget, given back when the request is dropped.
    _held: Held,
}

#[derive(Deserialize)]
struct First<'a> {
    #[serde(borrow, default)]
    token: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "$token")]
    dollar_token: Option<&'a RawValue>,
    #[serde(borrow, default)]
    api_key: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw::present")]
    distinct_id: Option<&'a RawValue>,
    #[serde(
        borrow,
        default,
        rename = "$distinct_id",
        deserialize_with = "raw::present"
    )]
    dollar_distinct_id: Option<&'a RawValue>,
    #[serde(borrow, default)]
    sent_at: Option<&'a RawValue>,
    #[serde(borrow, default)]
    properties: Option<&'a RawValue>,
}

#[derive(Default, Deserialize)]
struct FirstProperties<'a> {
    #[serde(borrow, default)]
    token: Option<&'a RawValue>,
    #[serde(borrow, default, deserialize_with = "raw::present")]
    distinct_id: Option<&'a RawValue>,
    #[serde(
        borrow,
        default,
        rename = "$session_id",
        deserialize_with = "raw::present"
    )]
    session_id: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "$window_id")]
    window_id: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "$snapshot_source")]
    source: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "$lib")]
    lib: Option<&'a RawValue>,
}

impl Request {
    /// Decodes the body and reads its first event; the snapshots stay unread.
    fn read(
        input: &LegacyInput,
        user_agent: Option<&str>,
        mut held: Held,
    ) -> Result<Self, Rejection> {
        let text =
            decode::legacy(input, MAX_DECODED_BYTES, &mut held).map_err(|error| match error {
                DecodeError::Busy => Rejection(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "transient error, please retry".into(),
                ),
                DecodeError::Empty => {
                    Rejection::bad("failed to parse request: request missing data payload")
                }
                DecodeError::Invalid(message) => {
                    Rejection::bad(format!("failed to parse request: {message}"))
                }
                DecodeError::TooLarge => Rejection(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "maximum event size exceeded: decoded payload too large".into(),
                ),
            })?;
        let split = raw::split(&text, false).map_err(|message| match message.as_str() {
            "an event is not an object" => {
                Rejection::bad("failed to parse request: event is not an object")
            }
            "payload is not an object or array" => {
                Rejection::bad("failed to parse request: not an event")
            }
            _ => Rejection::bad(format!("failed to parse request: {message}")),
        })?;
        let mut first = None;
        let _ = split.each(&text, |event| {
            first = Some(raw::range_in(&text, event));
            Err(())
        });
        let Some(first) = first else {
            return Err(Rejection::bad("request holds no event"));
        };
        let first: First = serde_json::from_str(&text[first])
            .map_err(|error| Rejection::bad(format!("failed to parse request: {error}")))?;
        let properties: FirstProperties = first
            .properties
            .and_then(|properties| serde_json::from_str(properties.get()).ok())
            .unwrap_or_default();

        let token = raw::any_string(first.token)
            .or_else(|| raw::any_string(first.dollar_token))
            .or_else(|| raw::any_string(first.api_key))
            .or_else(|| raw::any_string(properties.token))
            .ok_or_else(|| {
                Rejection(
                    StatusCode::UNAUTHORIZED,
                    "event submitted without an api_key".into(),
                )
            })?;
        let distinct_id = first
            .distinct_id
            .or(first.dollar_distinct_id)
            .or(properties.distinct_id)
            .and_then(id_text)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Rejection::bad("event submitted without a distinct_id"))?;
        let session_id = match properties.session_id {
            None => return Err(Rejection::bad("replay event submitted without session id")),
            Some(raw) if raw.get() == "null" => {
                return Err(Rejection::bad("replay event submitted without session id"));
            }
            Some(raw) => raw::any_string(Some(raw))
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= MAX_SESSION_ID_BYTES
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                })
                .ok_or_else(|| Rejection::bad("replay event has invalid session id"))?,
        };
        let window_id = raw::any_string(properties.window_id).unwrap_or_else(|| session_id.clone());
        let source = raw::any_string(properties.source).unwrap_or_else(|| "web".into());
        let library = raw::any_string(properties.lib).or_else(|| {
            user_agent
                .filter(|agent| agent.contains("posthog"))
                .and_then(|agent| agent.split('/').next())
                .map(str::to_owned)
        });
        let sent_at = raw::any_string(first.sent_at);
        Ok(Self {
            token,
            distinct_id: normalize_distinct_id(&distinct_id),
            session_id,
            window_id,
            source,
            library,
            sent_at,
            text,
            split,
            _held: held,
        })
    }
}

/// A distinct id as text: a string as it is, `null` as none, anything else as its JSON.
fn id_text(raw: &RawValue) -> Option<String> {
    match raw.get() {
        "null" => None,
        text if text.starts_with('"') => raw::any_string(Some(raw)),
        text if text.len() <= MAX_URL_BYTES => serde_json::from_str::<Value>(text)
            .ok()
            .map(|value| value.to_string()),
        text => Some(text.to_owned()),
    }
}

#[derive(Deserialize)]
struct SnapshotEvent<'a> {
    #[serde(borrow, default)]
    properties: Option<SnapshotProperties<'a>>,
}

#[derive(Deserialize)]
struct SnapshotProperties<'a> {
    #[serde(borrow, default, rename = "$snapshot_data")]
    data: Option<&'a RawValue>,
}

/// Calls `f` with each of one `$snapshot` event's `$snapshot_data`: an array of snapshots, or one.
fn snapshots<'a>(
    event: &'a str,
    mut f: impl FnMut(&'a RawValue) -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    let missing = || Rejection::bad("replay event submitted without snapshot data");
    let data = serde_json::from_str::<SnapshotEvent>(event)
        .ok()
        .and_then(|event| event.properties)
        .and_then(|properties| properties.data)
        .ok_or_else(missing)?;
    match data.get().as_bytes().first() {
        Some(b'[') => raw::each(data.get(), f).map_err(|stopped| match stopped {
            raw::Stopped::By(rejection) => rejection,
            raw::Stopped::Json(_) => missing(),
        }),
        Some(b'{') => f(data),
        _ => Err(missing()),
    }
}

/// An object with a positive numeric `timestamp` within 7 days of now, corrected for clock skew.
fn valid_event(mut event: Value, skew: i64, now: i64) -> Option<Value> {
    let timestamp = event.get("timestamp")?.as_f64().filter(|ms| *ms > 0.0)?;
    let corrected = timestamp - skew as f64;
    if (corrected - now as f64).abs() > MAX_EVENT_AGE_MS as f64 {
        return None;
    }
    if skew != 0 {
        event["timestamp"] = json!(corrected);
    }
    Some(event)
}

/// A block's events, summed into what they add to their recording and written out as JSON lines.
pub struct Block<W> {
    out: W,
    window_id: Value,
    console: bool,
    summary: Summary,
    /// The level and text of each console line kept.
    lines: HashSet<(&'static str, String)>,
    first: f64,
    last: f64,
    segmentation: Vec<(f64, bool)>,
}

impl<W: Write> Block<W> {
    /// Console logs count only when `console`.
    pub fn new(out: W, window_id: &str, console: bool) -> Self {
        Self {
            out,
            window_id: Value::String(window_id.to_owned()),
            console,
            summary: Summary::default(),
            lines: HashSet::new(),
            first: f64::MAX,
            last: f64::MIN,
            segmentation: Vec::new(),
        }
    }

    pub fn add(&mut self, event: &Value) -> std::io::Result<()> {
        let summary = &mut self.summary;
        let timestamp = event["timestamp"].as_f64().unwrap_or_default();
        self.first = self.first.min(timestamp);
        self.last = self.last.max(timestamp);
        let kind = event["type"].as_i64();
        let data = &event["data"];
        let source = data["source"].as_i64();
        if kind == Some(3) {
            match source {
                Some(2) if matches!(data["type"].as_i64(), Some(2 | 3 | 4 | 9)) => {
                    summary.clicks += 1
                }
                Some(5) => summary.keypresses += 1,
                _ => {}
            }
            if matches!(source, Some(1 | 2 | 6)) {
                summary.mouse_activity += 1;
            }
        }
        if summary.first_url.is_none() {
            summary.first_url = href(event);
        }
        if self.console && kind == Some(6) && data["plugin"] == "rrweb/console@1" {
            let level = console_level(data["payload"]["level"].as_str());
            match level {
                "warn" => summary.console_warn += 1,
                "error" => summary.console_error += 1,
                _ => summary.console_log += 1,
            }
            if summary.console_lines.len() < CONSOLE_LINES {
                let message = console_message(&data["payload"]["payload"]);
                if self.lines.insert((level, message.clone())) {
                    summary.console_lines.push(ConsoleLine {
                        timestamp_ms: timestamp as i64,
                        level,
                        message,
                    });
                }
            }
        }
        let active = kind == Some(3) && matches!(source, Some(1..=7 | 12));
        self.segmentation.push((timestamp, active));
        let mut line = serde_json::to_vec(&[&self.window_id, event])?;
        line.push(b'\n');
        self.out.write_all(&line)?;
        summary.size += line.len() as i64;
        summary.event_count += 1;
        Ok(())
    }

    pub fn finish(mut self) -> (Summary, W) {
        self.summary.first_ms = self.first as i64;
        self.summary.last_ms = self.last as i64;
        self.summary.active_ms = active_ms(self.segmentation);
        (self.summary, self.out)
    }
}

/// The block's JSON lines and what they add to the recording; console logs count only when `console`.
pub fn summarize(events: &[Value], window_id: &str, console: bool) -> (Summary, Vec<u8>) {
    let mut block = Block::new(Vec::new(), window_id, console);
    for event in events {
        block.add(event).expect("a Vec takes every write");
    }
    block.finish()
}

/// The page or screen an event names: a meta event's `href`, or a custom event's `payload.href`.
fn href(event: &Value) -> Option<String> {
    if event["type"] == 5 && event["data"]["tag"] == "$json_ld" {
        return None;
    }
    [&event["data"]["href"], &event["data"]["payload"]["href"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|href| !href.is_empty())
        .map(|href| {
            let mut end = href.len().min(MAX_URL_BYTES);
            while !href.is_char_boundary(end) {
                end -= 1;
            }
            href[..end].to_owned()
        })
}

/// PostHog's segmenter: active segments break after 5 s without activity and count at least 1 ms.
fn active_ms(mut events: Vec<(f64, bool)>) -> i64 {
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut total = 0.0;
    // (start, end, active) of the open segment.
    let mut segment: Option<(f64, f64, bool)> = None;
    let mut last_active = 0.0;
    for (timestamp, active) in events {
        let new = match segment {
            None => true,
            Some((_, _, open_active)) => {
                (active && !open_active)
                    || (open_active && last_active + ACTIVITY_THRESHOLD_MS < timestamp)
            }
        };
        if active {
            last_active = timestamp;
        }
        if new {
            if let Some((start, end, true)) = segment {
                total += (end - start).max(1.0);
            }
            segment = Some((timestamp, timestamp, active));
        } else if let Some(open) = &mut segment {
            open.1 = timestamp;
        }
    }
    if let Some((start, end, true)) = segment {
        total += (end - start).max(1.0);
    }
    total.floor() as i64
}

/// Console lines per `INSERT`.
const CONSOLE_ROWS_PER_STATEMENT: usize = 100;

/// Writes `snapshot` as a block and adds its summary to its recording; only the writer calls it.
pub(crate) async fn store(db: &mut toasty::Db, snapshot: &Snapshot) -> toasty::Result<()> {
    let summary = &snapshot.summary;
    let mut tx = db.transaction().await?;
    for chunk in summary.console_lines.chunks(CONSOLE_ROWS_PER_STATEMENT) {
        let rows: Vec<String> = (0..chunk.len())
            .map(|row| {
                let at = row * 3;
                format!("(?1, ?2, ?{}, ?{}, ?{})", at + 3, at + 4, at + 5)
            })
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO recording_console_logs (project_id, session_id, timestamp_ms, level, message) \
             VALUES {}",
            rows.join(", ")
        ))
        .bind(snapshot.project_id.as_bytes().to_vec())
        .bind(snapshot.session_id.clone());
        for line in chunk {
            statement = statement
                .bind(line.timestamp_ms)
                .bind(line.level.to_owned())
                .bind(line.message.clone());
        }
        statement.exec(&mut tx).await?;
    }
    toasty::create!(RecordingBlock {
        project_id: snapshot.project_id,
        session_id: snapshot.session_id.clone(),
        first_ms: summary.first_ms,
        last_ms: summary.last_ms,
        data: snapshot.block.clone(),
    })
    .exec(&mut tx)
    .await?;
    let found =
        Recording::filter_by_project_id_and_session_id(snapshot.project_id, &snapshot.session_id)
            .first()
            .exec(&mut tx)
            .await?;
    match found {
        Some(recording) => {
            let first_url = if summary.first_ms < recording.start_ms && summary.first_url.is_some()
            {
                summary.first_url.clone()
            } else {
                recording
                    .first_url
                    .clone()
                    .or_else(|| summary.first_url.clone())
            };
            let start_ms = recording.start_ms.min(summary.first_ms);
            let end_ms = recording.end_ms.max(summary.last_ms);
            let click_count = recording.click_count + summary.clicks;
            let keypress_count = recording.keypress_count + summary.keypresses;
            let mouse_activity_count = recording.mouse_activity_count + summary.mouse_activity;
            let active_ms = recording.active_ms + summary.active_ms;
            let console_log_count = recording.console_log_count + summary.console_log;
            let console_warn_count = recording.console_warn_count + summary.console_warn;
            let console_error_count = recording.console_error_count + summary.console_error;
            let size = recording.size + summary.size;
            let event_count = recording.event_count + summary.event_count;
            let message_count = recording.message_count + 1;
            let retention_period_days = recording
                .retention_period_days
                .or(Some(snapshot.retention_days));
            let mut recording = recording;
            toasty::update!(recording {
                start_ms: start_ms,
                end_ms: end_ms,
                first_url: first_url,
                click_count: click_count,
                keypress_count: keypress_count,
                mouse_activity_count: mouse_activity_count,
                active_ms: active_ms,
                console_log_count: console_log_count,
                console_warn_count: console_warn_count,
                console_error_count: console_error_count,
                size: size,
                event_count: event_count,
                message_count: message_count,
                received_ms: snapshot.received_ms,
                retention_period_days: retention_period_days,
            })
            .exec(&mut tx)
            .await?;
        }
        None => {
            toasty::create!(Recording {
                project_id: snapshot.project_id,
                session_id: snapshot.session_id.clone(),
                distinct_id: snapshot.distinct_id.clone(),
                start_ms: summary.first_ms,
                end_ms: summary.last_ms,
                first_url: summary.first_url.clone(),
                click_count: summary.clicks,
                keypress_count: summary.keypresses,
                mouse_activity_count: summary.mouse_activity,
                active_ms: summary.active_ms,
                console_log_count: summary.console_log,
                console_warn_count: summary.console_warn,
                console_error_count: summary.console_error,
                size: summary.size,
                event_count: summary.event_count,
                message_count: 1,
                snapshot_source: snapshot.source.clone(),
                snapshot_library: snapshot.library.clone(),
                received_ms: snapshot.received_ms,
                retention_period_days: Some(snapshot.retention_days),
            })
            .exec(&mut tx)
            .await?;
        }
    }
    tx.commit().await
}

/// Deletes these recordings with their blocks and views; only the writer calls it.
pub(crate) async fn delete(
    db: &mut toasty::Db,
    project: uuid::Uuid,
    sessions: &[String],
) -> toasty::Result<()> {
    let mut tx = db.transaction().await?;
    for session in sessions {
        RecordingBlock::filter_by_project_id_and_session_id(project, session)
            .delete()
            .exec(&mut tx)
            .await?;
        RecordingView::filter_by_project_id_and_session_id(project, session)
            .delete()
            .exec(&mut tx)
            .await?;
        RecordingConsoleLog::filter_by_project_id_and_session_id(project, session)
            .delete()
            .exec(&mut tx)
            .await?;
        Recording::filter_by_project_id_and_session_id(project, session)
            .delete()
            .exec(&mut tx)
            .await?;
    }
    tx.commit().await
}

/// Deletes up to `limit` of the project's recordings whose expiry passed at `now_ms`, oldest first,
/// with their blocks and views; only the writer calls it. Returns how many it deleted.
pub(crate) async fn expire(
    db: &mut toasty::Db,
    project: uuid::Uuid,
    default_days: i64,
    now_ms: i64,
    limit: u64,
) -> toasty::Result<u64> {
    let mut binds = crate::api::rows::Binds::new(project);
    let statement = format!(
        "SELECT CAST(r.session_id AS TEXT) FROM recordings r \
         WHERE r.project_id = ?1 AND r.start_ms < {} AND {} < {} ORDER BY r.start_ms LIMIT {limit}",
        binds.int(crate::retention::recording_start_cutoff(now_ms)),
        crate::retention::expiry_sql(default_days),
        binds.int(now_ms),
    );
    let rows = binds
        .query(db, &statement, &[toasty::stmt::Type::String])
        .await?;
    let sessions: Vec<String> = rows.iter().map(|row| row.text(0)).collect();
    if !sessions.is_empty() {
        delete(db, project, &sessions).await?;
    }
    Ok(sessions.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(timestamp: i64, kind: i64, data: Value) -> Value {
        json!({ "type": kind, "timestamp": timestamp, "data": data })
    }

    #[test]
    fn summary_like_posthog() {
        let events = [
            event(
                1_000,
                4,
                json!({ "href": " https://shop.example/ ", "width": 1280, "height": 720 }),
            ),
            event(1_010, 2, json!("compressed")),
            event(2_000, 3, json!({ "source": 1, "positions": [] })),
            event(3_000, 3, json!({ "source": 2, "type": 2, "id": 7 })),
            event(3_500, 3, json!({ "source": 5, "text": "a", "id": 9 })),
            event(
                4_000,
                6,
                json!({ "plugin": "rrweb/console@1", "payload": { "level": "error" } }),
            ),
            event(
                4_100,
                6,
                json!({ "plugin": "rrweb/console@1", "payload": { "level": "log" } }),
            ),
            // 10 s later: a new active segment of one event, counted as 1 ms.
            event(14_000, 3, json!({ "source": 2, "type": 9, "id": 7 })),
        ];
        let (summary, lines) = summarize(&events, "w", true);
        assert_eq!(
            summary,
            Summary {
                first_ms: 1_000,
                last_ms: 14_000,
                first_url: Some("https://shop.example/".into()),
                clicks: 2,
                keypresses: 1,
                mouse_activity: 3,
                // 2.0 s → 4.1 s, then 1 ms.
                active_ms: 2_101,
                console_log: 1,
                console_warn: 0,
                console_error: 1,
                size: lines.len() as i64,
                event_count: 8,
                console_lines: vec![
                    ConsoleLine {
                        timestamp_ms: summary.console_lines[0].timestamp_ms,
                        level: "error",
                        message: String::new(),
                    },
                    ConsoleLine {
                        timestamp_ms: summary.console_lines[1].timestamp_ms,
                        level: "info",
                        message: String::new(),
                    },
                ],
            }
        );
        let first_line = std::str::from_utf8(&lines).unwrap().lines().next().unwrap();
        assert!(first_line.starts_with(r#"["w",{"#));
        assert_eq!(summarize(&events, "w", false).0.console_error, 0);
    }

    #[test]
    fn console_lines_as_posthog_keeps_them() {
        let levels = [
            ("log", "info"),
            ("debug", "info"),
            ("timeLog", "info"),
            ("warn", "warn"),
            ("countReset", "warn"),
            ("error", "error"),
            ("assert", "error"),
            ("unknown", "info"),
        ];
        for (sent, kept) in levels {
            assert_eq!(console_level(Some(sent)), kept, "{sent}");
        }
        assert_eq!(console_level(None), "info");
        let long = "x".repeat(3_005);
        assert_eq!(
            console_message(&json!(["a", 1, null, {"b": 2}, "c"])),
            "a c"
        );
        assert_eq!(console_message(&json!([long])).len(), 2_999);
        // PostHog drops an empty item.
        assert_eq!(console_message(&json!(["a", "", "b"])), "a b");
        assert_eq!(console_message(&json!({ "text": "x" })), "");
        assert_eq!(console_message(&json!(12)), "");
    }

    /// Each SDK's console line keeps its text: posthog-js sends its arguments as texts, posthog-android (and
    /// react-native and flutter on Android) one `tag: text`, posthog-ios (and both on iOS) one plain string.
    #[test]
    fn console_lines_keep_the_text_of_every_sdk() {
        let line = |payload: Value| {
            let data = json!({ "plugin": "rrweb/console@1", "payload": { "level": "warn", "payload": payload } });
            let (summary, _) = summarize(&[event(1_000, 6, data)], "w", true);
            assert_eq!(summary.console_warn, 1);
            summary.console_lines[0].message.clone()
        };
        assert_eq!(
            line(json!(["\"cart\"", "{\"items\":2}"])),
            "\"cart\" {\"items\":2}"
        );
        assert_eq!(
            line(json!(["MainActivity: tapped buy"])),
            "MainActivity: tapped buy"
        );
        assert_eq!(line(json!("signed in as shopper")), "signed in as shopper");
        assert_eq!(line(json!("x".repeat(3_005))).len(), 2_999);
    }

    fn console(timestamp: i64, text: String) -> Value {
        event(
            timestamp,
            6,
            json!({ "plugin": "rrweb/console@1", "payload": { "level": "log", "payload": [text] } }),
        )
    }

    /// The review's blocks: tens of thousands of distinct lines, and lines of 90 KB.
    #[test]
    fn a_block_keeps_its_first_thousand_distinct_lines_of_16_kib() {
        let started = std::time::Instant::now();
        let events: Vec<Value> = (0..30_000)
            .map(|at| console(at, format!("m{at}")))
            .collect();
        let (summary, _) = summarize(&events, "w", true);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(summary.console_log, 30_000);
        assert_eq!(summary.console_lines.len(), CONSOLE_LINES);
        assert_eq!(summary.console_lines[999].message, "m999");

        let repeated: Vec<Value> = (0..2_000).map(|at| console(at, "same".into())).collect();
        assert_eq!(summarize(&repeated, "w", true).0.console_lines.len(), 1);

        let item = "é".repeat(2_999);
        let message = console_message(&json!(vec![item; 30]));
        assert!(message.len() <= CONSOLE_MESSAGE_BYTES, "{}", message.len());
        assert!(
            message.len() > CONSOLE_MESSAGE_BYTES - 4,
            "{}",
            message.len()
        );
        assert!(message.starts_with("éé"));
    }

    fn parse(body: Value, user_agent: Option<&str>) -> Result<Request, Rejection> {
        let input = LegacyInput {
            body: body.to_string().into(),
            query_data: None,
            query_compression: None,
            content_type: None,
            content_encoding: None,
            second_base64_pass: false,
        };
        Request::read(&input, user_agent, Held::default())
    }

    fn count(request: &Request) -> usize {
        let mut count = 0;
        request
            .split
            .each(&request.text, |event| {
                snapshots(event, |_| {
                    count += 1;
                    Ok(())
                })
            })
            .ok()
            .unwrap();
        count
    }

    #[test]
    fn capture_rules() {
        let request = json!([{
            "event": "$snapshot",
            "properties": {
                "token": "phc_x", "distinct_id": "d1", "$session_id": "s-1", "$window_id": "w-1",
                "$snapshot_data": [{ "type": 4, "timestamp": 1, "data": {} }]
            }
        }, {
            "event": "$snapshot",
            "properties": { "$snapshot_data": { "type": 3, "timestamp": 2, "data": {} } }
        }]);
        let parsed = parse(request, None).ok().unwrap();
        assert_eq!(
            (
                parsed.token.as_str(),
                parsed.distinct_id.as_str(),
                parsed.session_id.as_str()
            ),
            ("phc_x", "d1", "s-1")
        );
        assert_eq!(
            (parsed.window_id.as_str(), parsed.source.as_str()),
            ("w-1", "web")
        );
        assert_eq!(count(&parsed), 2);

        let mobile = json!([{ "event": "$snapshot", "api_key": "phc_x", "distinct_id": "d",
            "properties": { "$session_id": "s", "$snapshot_source": "mobile", "$snapshot_data": [] } }]);
        let parsed = parse(mobile, Some("posthog-ios/4.2.1")).ok().unwrap();
        assert_eq!(
            (parsed.window_id.as_str(), parsed.library.as_deref()),
            ("s", Some("posthog-ios"))
        );

        let reject = |body: Value| {
            parse(body, None)
                .err()
                .map(|Rejection(status, message)| (status.as_u16(), message))
        };
        assert_eq!(
            reject(json!([])),
            Some((400, "request holds no event".into()))
        );
        assert_eq!(
            reject(
                json!({ "properties": { "distinct_id": "d", "$session_id": "s", "$snapshot_data": [] } })
            ),
            Some((401, "event submitted without an api_key".into()))
        );
        assert_eq!(
            reject(
                json!({ "api_key": "phc_x", "distinct_id": "d", "properties": { "$snapshot_data": [] } })
            ),
            Some((400, "replay event submitted without session id".into()))
        );
        assert_eq!(
            reject(
                json!({ "api_key": "phc_x", "distinct_id": "d", "properties": { "$session_id": "a b", "$snapshot_data": [] } })
            ),
            Some((400, "replay event has invalid session id".into()))
        );
        let missing =
            json!({ "api_key": "phc_x", "distinct_id": "d", "properties": { "$session_id": "s" } });
        assert_eq!(
            snapshots(&missing.to_string(), |_| Ok(()))
                .err()
                .map(|Rejection(status, message)| (status.as_u16(), message)),
            Some((400, "replay event submitted without snapshot data".into()))
        );
    }

    #[test]
    fn events_need_a_recent_timestamp() {
        let now = 10 * MAX_EVENT_AGE_MS;
        let events = [
            json!({ "timestamp": now - 1_000 }),
            json!({ "timestamp": 0 }),
            json!({ "timestamp": "1" }),
            json!({ "timestamp": now - 2 * MAX_EVENT_AGE_MS }),
        ];
        let valid = |skew: i64| -> Vec<Value> {
            events
                .iter()
                .filter_map(|event| valid_event(event.clone(), skew, now))
                .collect()
        };
        assert_eq!(valid(0).len(), 1);
        let corrected = valid(SKEW_STEP_MS);
        assert_eq!(
            corrected[0]["timestamp"],
            json!((now - 1_000 - SKEW_STEP_MS) as f64)
        );
    }
}
