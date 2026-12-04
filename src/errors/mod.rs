//! Error tracking: `$exception` events grouped into issues by fingerprint (docs/compat/errors.md).
//! Adapted from PostHog's cymbal (`rust/cymbal`, MIT, Copyright (c) 2023 PostHog): frame resolution
//! without symbol files, the V2 fingerprint, and the properties written back on the event.

pub mod api;
pub(crate) mod apple;
pub mod container;
mod cycles;
pub mod dsym;
pub mod formulas;
pub mod frames;
mod ids;
pub mod issues;
pub mod native;
pub mod releases;
pub mod sentry;
pub mod store;
pub mod symbol_sets;
pub mod symbols;

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha512};

/// What an `$exception` event needs from the writer: its issue, made when new.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExceptionStep {
    pub fingerprint: String,
    /// The new issue's name, description and severity, if this fingerprint has none yet.
    pub name: String,
    pub description: String,
    pub severity: Option<String>,
    /// Frames resolved against a symbol set, for the writer to keep with their source context.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<frames::FrameRecord>,
    /// The id and creation time (Unix ms) of the event's `$exception_release`, which reopens or keeps the issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<(uuid::Uuid, i64)>,
    /// Fingerprints of earlier formulas that differ from `fingerprint`, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<String>,
}

impl ExceptionStep {
    /// Bytes its frame records take while queued.
    pub fn weight(&self) -> usize {
        self.frames.iter().map(frames::FrameRecord::weight).sum()
    }

    /// The same issue fields under another fingerprint, without frames.
    pub fn with_fingerprint(&self, fingerprint: &str) -> Self {
        Self {
            fingerprint: fingerprint.to_owned(),
            name: self.name.clone(),
            description: self.description.clone(),
            severity: self.severity.clone(),
            release: self.release,
            frames: Vec::new(),
            earlier: Vec::new(),
        }
    }
}

/// Properties only the server writes: what clients send under these names is dropped.
const SERVER_ONLY: &[&str] = &[
    "$exception_sources",
    "$exception_types",
    "$exception_values",
    "$exception_functions",
    "$exception_release",
    "$exception_fingerprint_version",
    "$exception_proposed_fingerprint",
    "$exception_fingerprint_record",
    "$exception_issue_id",
];

/// A frame after resolution, as the fingerprint reads it and a resolved stack trace keeps it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Frame {
    pub source: Option<String>,
    pub module: Option<String>,
    pub resolved_name: Option<String>,
    pub mangled_name: String,
    pub lang: String,
    pub in_app: bool,
    pub line: Option<u64>,
    pub column: Option<u64>,
    pub resolved: bool,
    pub resolve_failure: Option<String>,
    pub suspicious: bool,
    /// An unresolved Apple frame of Apple's own code, hashed without its function (§2 (e)).
    pub system: bool,
}

impl Frame {
    /// cymbal's resolved frame under `raw_id`, keeping `raw` in its `junk_drawer`.
    pub fn to_json(&self, raw: &Value, raw_id: String) -> Value {
        let mut out = Map::new();
        out.insert("raw_id".into(), json!(raw_id));
        out.insert("mangled_name".into(), json!(self.mangled_name));
        for (key, value) in [("line", self.line), ("column", self.column)] {
            if let Some(value) = value {
                out.insert(key.into(), json!(value));
            }
        }
        for (key, value) in [("source", &self.source), ("module", &self.module)] {
            if let Some(value) = value {
                out.insert(key.into(), json!(value));
            }
        }
        out.insert("in_app".into(), json!(self.in_app));
        if let Some(name) = &self.resolved_name {
            out.insert("resolved_name".into(), json!(name));
        }
        out.insert("lang".into(), json!(self.lang));
        out.insert("resolved".into(), json!(self.resolved));
        if let Some(failure) = &self.resolve_failure {
            out.insert("resolve_failure".into(), json!(failure));
        }
        let synthetic = raw.get("synthetic").and_then(Value::as_bool) == Some(true);
        out.insert("synthetic".into(), json!(synthetic));
        out.insert("suspicious".into(), json!(self.suspicious));
        out.insert("junk_drawer".into(), json!({ "raw_frame": raw }));
        Value::Object(out)
    }
}

/// One exception of the list: its type, message and resolved frames (`None` without a stack trace).
struct Exception {
    kind: String,
    value: String,
    frames: Option<Vec<Frame>>,
}

/// For an `$exception` event, writes back what PostHog does and returns what its issue needs.
/// `None` for other events, and for an `$exception` without a usable `$exception_list`.
pub fn prepare(event: &str, properties: &mut Map<String, Value>) -> Option<ExceptionStep> {
    prepare_with(event, properties, None)
}

/// [`prepare`], resolving frames against the symbol sets of `project` first, as cymbal does before
/// it fingerprints. Call it off the async workers: it may wait for the database and for a parse.
pub fn prepare_with(
    event: &str,
    properties: &mut Map<String, Value>,
    symbols: Option<(&symbols::Symbols, uuid::Uuid)>,
) -> Option<ExceptionStep> {
    prepare_full(event, properties, symbols, None)
}

/// [`prepare_with`]; `previous` is the `$exception_list` the previous version made of a Sentry event.
pub(crate) fn prepare_full(
    event: &str,
    properties: &mut Map<String, Value>,
    symbols: Option<(&symbols::Symbols, uuid::Uuid)>,
    previous: Option<Value>,
) -> Option<ExceptionStep> {
    if event != "$exception" {
        return None;
    }
    for key in SERVER_ONLY {
        properties.remove(*key);
    }
    let started = std::time::Instant::now();
    let mut records = symbols
        .map(|(symbols, project)| symbols.resolve(project, properties))
        .unwrap_or_default();
    let own = !matches!(
        properties.get("$exception_fingerprint"),
        Some(Value::Null) | None
    );
    let earlier = (!own)
        .then(|| formulas::previous(properties, previous.as_ref()))
        .flatten();
    if let Some((symbols, project)) = symbols {
        records.extend(symbols.resolve_native(project, properties, started));
    }
    if properties.get("$lib").and_then(Value::as_str) == Some("sentry.cocoa") {
        apple::cut_sentry_frames(properties);
    }
    let items = properties.get("$exception_list")?.as_array()?;
    if items.is_empty() {
        return None;
    }
    let exceptions: Vec<Exception> = items
        .iter()
        .map(|item| exception_with(item, frame))
        .collect::<Option<_>>()?;
    let first_handled = items[0]
        .pointer("/mechanism/handled")
        .and_then(Value::as_bool);
    let handled = first_handled.unwrap_or(false);

    let (fingerprint, version) = match properties.get("$exception_fingerprint") {
        Some(Value::Null) | None => (fingerprint_v2(&exceptions), Some("v2")),
        Some(value) => (manual(value), None),
    };
    let unique = |values: Vec<String>| {
        let mut seen = std::collections::HashSet::with_capacity(values.len());
        let kept: Vec<String> = values
            .into_iter()
            .filter(|value| seen.insert(value.clone()))
            .collect();
        json!(kept)
    };
    let in_app = || {
        exceptions
            .iter()
            .flat_map(|exception| exception.frames.iter().flatten())
            .filter(|frame| frame.in_app)
    };
    properties.insert(
        "$exception_types".into(),
        unique(
            exceptions
                .iter()
                .map(|exception| exception.kind.clone())
                .collect(),
        ),
    );
    properties.insert(
        "$exception_values".into(),
        unique(
            exceptions
                .iter()
                .map(|exception| exception.value.clone())
                .collect(),
        ),
    );
    properties.insert(
        "$exception_sources".into(),
        unique(in_app().filter_map(|frame| frame.source.clone()).collect()),
    );
    properties.insert(
        "$exception_functions".into(),
        unique(
            in_app()
                .filter_map(|frame| frame.resolved_name.clone())
                .collect(),
        ),
    );
    properties.insert("$exception_handled".into(), json!(handled));
    properties.insert("$exception_fingerprint".into(), json!(fingerprint));
    if let Some(version) = version {
        properties.insert("$exception_fingerprint_version".into(), json!(version));
    }

    let proposed = |key: &str| {
        properties
            .get(key)
            .and_then(Value::as_str)
            .map(|text| cut_chars(text, 255))
    };
    let severity = proposed("$issue_severity")
        .map(|severity| severity.to_lowercase())
        .filter(|severity| matches!(severity.as_str(), "low" | "medium" | "high" | "critical"))
        .or_else(|| {
            severity(
                properties.get("$exception_level").and_then(Value::as_str),
                first_handled,
            )
        });
    let earlier = earlier
        .filter(|earlier| *earlier != fingerprint)
        .into_iter()
        .collect();
    Some(ExceptionStep {
        fingerprint,
        name: proposed("$issue_name").unwrap_or_else(|| cut_chars(&exceptions[0].kind, 255)),
        description: proposed("$issue_description")
            .unwrap_or_else(|| cut_chars(&exceptions[0].value, 255)),
        severity,
        release: release_of(properties),
        frames: records,
        earlier,
    })
}

/// The id and creation time of the release [`releases::apply`] wrote as `$exception_release`.
fn release_of(properties: &Map<String, Value>) -> Option<(uuid::Uuid, i64)> {
    let release = properties.get("$exception_release")?;
    let id = uuid::Uuid::parse_str(release.get("id")?.as_str()?).ok()?;
    let created: jiff::Timestamp = release.get("timestamp")?.as_str()?.parse().ok()?;
    Some((id, created.as_millisecond()))
}

/// cymbal's guess from the level and whether the first exception was handled.
fn severity(level: Option<&str>, handled: Option<bool>) -> Option<String> {
    let severity = match level?.to_lowercase().as_str() {
        "fatal" | "critical" => "critical",
        "warning" | "warn" => "medium",
        "info" | "log" | "debug" | "trace" => "low",
        "error" => match handled? {
            true => "medium",
            false => "high",
        },
        _ => return None,
    };
    Some(severity.to_owned())
}

/// A client's own `$exception_fingerprint`: kept as is up to 64 bytes, hashed beyond.
fn manual(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    if text.len() > 64 {
        hex(&Sha512::digest(text.as_bytes()))
    } else {
        text.replace('\0', "\u{fffd}")
    }
}

/// One `$exception_list` item, its raw frames read by `raw`, or `None` when it has no `type`
/// (cymbal refuses the event then).
fn exception_with(item: &Value, raw: fn(&Value) -> Frame) -> Option<Exception> {
    let kind = item.get("type")?.as_str()?;
    let value = item
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let frames = item
        .get("stacktrace")
        .filter(|stack| !stack.is_null())
        .map(|stack| {
            let read = match stack.get("type").and_then(Value::as_str) {
                Some("resolved") => resolved_frame,
                _ => raw,
            };
            stack
                .get("frames")
                .and_then(Value::as_array)
                .map(|frames| frames.iter().map(read).collect())
                .unwrap_or_default()
        });
    Some(Exception {
        kind: cut_bytes(kind, 255),
        value: cut_bytes(value, 10_000),
        frames,
    })
}

/// A frame of a stack trace that resolution already wrote, as cymbal stores it.
fn resolved_frame(stored: &Value) -> Frame {
    let text = |key: &str| stored.get(key).and_then(Value::as_str).map(str::to_owned);
    let resolved = stored.get("resolved").and_then(Value::as_bool) != Some(false);
    let raw = stored.pointer("/junk_drawer/raw_frame");
    let apple = raw
        .and_then(|raw| raw.get("platform"))
        .and_then(Value::as_str)
        == Some("apple");
    Frame {
        source: text("source"),
        module: text("module"),
        resolved_name: text("resolved_name"),
        mangled_name: text("mangled_name").unwrap_or_else(|| "?".to_owned()),
        lang: text("lang").unwrap_or_else(|| "custom".to_owned()),
        in_app: stored
            .get("in_app")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        system: !resolved && apple && raw.is_some_and(apple::is_system),
        ..Frame::default()
    }
}

/// Resolves a raw frame as cymbal does without source maps or symbol files.
pub(crate) fn frame(raw: &Value) -> Frame {
    let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_owned);
    let function = text("function").unwrap_or_else(|| "?".to_owned());
    let platform = text("platform").unwrap_or_else(|| "custom".to_owned());
    let in_app = raw.get("in_app").and_then(Value::as_bool).unwrap_or(true);
    let line = raw.get("lineno").and_then(Value::as_u64);
    let column = raw.get("colno").and_then(Value::as_u64);
    let resolved = |source: Option<String>, lang: &str, module: Option<String>| Frame {
        source,
        module,
        resolved_name: Some(function.clone()),
        mangled_name: function.clone(),
        lang: lang.to_owned(),
        in_app,
        line,
        column,
        resolved: true,
        ..Frame::default()
    };
    match platform.as_str() {
        "web:javascript" | "javascript" => {
            let filename = text("filename");
            let url_path = filename.as_deref().and_then(url_path);
            let in_app = in_app && filename.as_deref() != Some("<anonymous>");
            // Without a source map a frame reads as minified when its column is past 300.
            let minified = url_path.is_some() && column.is_some_and(|column| column > 300);
            Frame {
                source: url_path,
                resolved_name: (!minified).then(|| function.clone()),
                lang: "javascript".to_owned(),
                in_app,
                resolved: !minified,
                ..resolved(None, "javascript", None)
            }
        }
        "node:javascript" => {
            let filename = text("filename");
            let in_app = in_app
                && !filename
                    .as_deref()
                    .is_some_and(|file| file.contains("node_modules"));
            Frame {
                in_app,
                ..resolved(filename, "javascript", text("module"))
            }
        }
        "hermes" => Frame {
            source: Some(text("filename").unwrap_or_default()),
            resolved_name: None,
            lang: "javascript".to_owned(),
            line: Some(1),
            resolved: false,
            ..resolved(None, "javascript", None)
        },
        "java" => Frame {
            resolved_name: None,
            column: None,
            ..resolved(text("filename"), "java", text("module"))
        },
        "apple" => apple::failure(raw, None),
        "dart" => resolved(text("abs_path"), "dart", None),
        "custom" => {
            let lang = text("lang").unwrap_or_else(|| "custom".to_owned());
            let mut frame = resolved(text("filename"), &lang, text("module"));
            if raw.get("resolved").and_then(Value::as_bool) == Some(false) {
                frame.resolved_name = None;
                frame.resolved = false;
            }
            frame
        }
        "native" | "rust" => resolved(text("filename"), &platform, text("module")),
        other => resolved(text("filename").or_else(|| text("abs_path")), other, None),
    }
}

/// The path of an `http(s)` URL, which is what cymbal keeps as a JavaScript frame's source.
pub(crate) fn url_path(filename: &str) -> Option<String> {
    let rest = filename
        .strip_prefix("https://")
        .or_else(|| filename.strip_prefix("http://"))?;
    let path = rest.find('/').map_or("/", |at| &rest[at..]);
    let end = path.find(['?', '#']).unwrap_or(path.len());
    Some(path[..end].to_owned())
}

static HASHED_CHUNK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9]{8,}").expect("valid regex"));
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"'[^']*'|"[^"]*""#).expect("valid regex"));
static HEX_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"0x[0-9a-fA-F]+|[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}|[0-9a-fA-F]{16,}",
    )
    .expect("valid regex")
});
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+(\.\d+)?").expect("valid regex"));

/// PostHog's V2 fingerprint: SHA-512 over every exception's type (its message when it has no stack)
/// and every frame's file name, module and function (none for an unresolved Apple system frame).
fn fingerprint_v2(exceptions: &[Exception]) -> String {
    let mut hasher = Sha512::new();
    for exception in exceptions {
        hasher.update(exception.kind.as_bytes());
        let Some(frames) = &exception.frames else {
            hasher.update(normalize_message(&exception.value).as_bytes());
            continue;
        };
        // Sentry's SDK drops the frames of its own event wrapper; so does this, so both SDKs' reports agree.
        for frame in frames
            .iter()
            .filter(|frame| !frame.mangled_name.contains("sentryWrapped"))
        {
            if let Some(source) = &frame.source {
                hasher.update(normalize_source(source).as_bytes());
            }
            if let Some(module) = &frame.module {
                hasher.update(module.split('?').next().unwrap_or_default().as_bytes());
            }
            if frame.system {
                continue;
            }
            match &frame.resolved_name {
                Some(name) => hasher.update(name.as_bytes()),
                None => {
                    hasher.update(frame.mangled_name.as_bytes());
                    hasher.update(frame.lang.as_bytes());
                }
            }
        }
    }
    hex(&hasher.finalize())
}

/// No query string, the file name only, and build hashes (8+ letters and digits with a digit, or all
/// capitals) as `*`.
fn normalize_source(source: &str) -> String {
    let source = source.split('?').next().unwrap_or_default();
    let name = source.rsplit(['/', '\\']).next().unwrap_or(source);
    HASHED_CHUNK
        .replace_all(name, |found: &regex::Captures| {
            let token = &found[0];
            let hash = token.chars().any(|c| c.is_ascii_digit())
                || token.chars().all(|c| c.is_ascii_uppercase());
            if hash {
                "*".to_owned()
            } else {
                token.to_owned()
            }
        })
        .into_owned()
}

/// Quoted text as `'*'`, ids and hex as `*`, numbers as `#`, at most 200 characters.
fn normalize_message(message: &str) -> String {
    let message = QUOTED.replace_all(message, "'*'");
    let message = HEX_ID.replace_all(&message, "*");
    let message = NUMBER.replace_all(&message, "#");
    message.chars().take(200).collect()
}

fn cut_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

pub(crate) fn cut_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    /// The worked example: an unminified browser TypeError, as posthog-js sends it.
    fn type_error() -> Map<String, Value> {
        properties(json!({
            "$lib": "web",
            "$exception_level": "error",
            "$exception_list": [{
                "type": "TypeError",
                "value": "Cannot read properties of undefined (reading 'id')",
                "mechanism": { "type": "generic", "handled": true, "synthetic": false },
                "stacktrace": { "type": "raw", "frames": [
                    { "platform": "web:javascript", "filename": "https://shop.example.com/static/checkout.js",
                      "function": "HTMLButtonElement.onCheckout", "in_app": true, "lineno": 10, "colno": 5 },
                    { "platform": "web:javascript", "filename": "https://shop.example.com/static/cart.js",
                      "function": "getCartItem", "in_app": true, "lineno": 42, "colno": 17 }
                ] }
            }]
        }))
    }

    #[test]
    fn fingerprints_like_posthog() {
        let mut props = type_error();
        let step = prepare("$exception", &mut props).unwrap();
        assert_eq!(
            step.fingerprint,
            "d2fddc6a58e4c5ea1d6f33148bbdc8bff2230aead7907ecbff4fc19ad07361af7e0154f5404166a70c3608710fd4c4d37aea249a74e2892d984b70d6c817c471"
        );
        assert_eq!(step.name, "TypeError");
        assert_eq!(step.severity.as_deref(), Some("medium"));
        assert_eq!(
            props["$exception_sources"],
            json!(["/static/checkout.js", "/static/cart.js"])
        );
        assert_eq!(
            props["$exception_functions"],
            json!(["HTMLButtonElement.onCheckout", "getCartItem"])
        );
        assert_eq!(props["$exception_fingerprint_version"], "v2");
        assert_eq!(props["$exception_handled"], true);
    }

    #[test]
    fn without_a_stack_the_message_counts_masked() {
        let mut first = properties(
            json!({ "$exception_list": [{ "type": "Error", "value": "timeout after 30s (attempt 2)" }] }),
        );
        let mut second = properties(
            json!({ "$exception_list": [{ "type": "Error", "value": "timeout after 45.5s (attempt 7)" }] }),
        );
        let mut other =
            properties(json!({ "$exception_list": [{ "type": "Error", "value": "disk full" }] }));
        let fingerprint =
            |props: &mut Map<String, Value>| prepare("$exception", props).unwrap().fingerprint;
        assert_eq!(fingerprint(&mut first), fingerprint(&mut second));
        assert_ne!(fingerprint(&mut first), fingerprint(&mut other));
    }

    #[test]
    fn build_hashes_in_file_names_do_not_split_issues() {
        assert_eq!(
            normalize_source("/static/chunk-SURMLCAQ.js"),
            normalize_source("/static/chunk-DJSITZHL.js")
        );
        assert_eq!(normalize_source("http://x.com/app.js?v=abc123"), "app.js");
        assert_eq!(normalize_source("checkout.js"), "checkout.js");
    }

    #[test]
    fn sentry_wrapper_frames_do_not_count() {
        let mut plain = type_error();
        let mut wrapped = type_error();
        wrapped["$exception_list"][0]["stacktrace"]["frames"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({ "platform": "web:javascript", "function": "HTMLDivElement.sentryWrapped",
                "filename": "https://shop.example.com/assets/sentry.js", "lineno": 1, "colno": 14 }));
        let fingerprint =
            |props: &mut Map<String, Value>| prepare("$exception", props).unwrap().fingerprint;
        assert_eq!(fingerprint(&mut plain), fingerprint(&mut wrapped));
    }

    /// The review's quadratic case: 100k distinct in-app frames took 37 s.
    #[test]
    fn many_frames_take_linear_time() {
        let frames: Vec<Value> = (0..100_000)
            .map(|i| json!({ "filename": format!("f{i}"), "function": format!("g{i}") }))
            .collect();
        let mut props = properties(
            json!({ "$exception_list": [{ "type": "Error", "stacktrace": { "frames": frames } }] }),
        );
        let started = std::time::Instant::now();
        prepare("$exception", &mut props).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(
            props["$exception_sources"].as_array().unwrap().len(),
            100_000
        );
        assert_eq!(props["$exception_sources"][99_999], "f99999");
    }

    #[test]
    fn a_client_fingerprint_wins() {
        let mut props = type_error();
        props.insert("$exception_fingerprint".into(), json!("checkout-bug"));
        let step = prepare("$exception", &mut props).unwrap();
        assert_eq!(step.fingerprint, "checkout-bug");
        assert!(!props.contains_key("$exception_fingerprint_version"));
        assert!(prepare("$pageview", &mut type_error()).is_none());
        assert!(
            prepare(
                "$exception",
                &mut properties(json!({ "$exception_list": [] }))
            )
            .is_none()
        );
    }

    fn sha512(parts: &[&str]) -> String {
        let mut hasher = Sha512::new();
        for part in parts {
            hasher.update(part.as_bytes());
        }
        hex(&hasher.finalize())
    }

    fn one(kind: &str, frames: Value) -> Map<String, Value> {
        properties(
            json!({ "$exception_list": [{ "type": kind, "value": "failed",
            "stacktrace": { "type": "raw", "frames": frames } }] }),
        )
    }

    /// posthog-android's frame: the file and module count, the function hashes with its language.
    #[test]
    fn java_frames_read_as_cymbal_reads_them() {
        let mut props = one(
            "PaymentError",
            json!([{ "platform": "java", "filename": "Shop.kt", "function": "checkOut",
                "module": "com.shop.Shop", "lineno": 97, "in_app": true }]),
        );
        let step = prepare("$exception", &mut props).unwrap();
        assert_eq!(
            step.fingerprint,
            sha512(&[
                "PaymentError",
                "Shop.kt",
                "com.shop.Shop",
                "checkOut",
                "java"
            ])
        );
        assert_eq!(
            step.earlier,
            [sha512(&[
                "PaymentError",
                "com.shop.Shop",
                "checkOut",
                "java"
            ])]
        );
        assert_eq!(props["$exception_sources"], json!(["Shop.kt"]));
        assert_eq!(props["$exception_functions"], json!([]));
    }

    /// posthog-react-native's frame on Hermes, without a map: the bundle's name, then the function.
    #[test]
    fn hermes_frames_read_as_cymbal_reads_them() {
        let mut props = one(
            "Error",
            json!([{ "platform": "hermes", "filename": "app:///index.android.bundle",
                "function": "chargeCard", "lineno": 1, "colno": 1234, "in_app": true }]),
        );
        let step = prepare("$exception", &mut props).unwrap();
        assert_eq!(
            step.fingerprint,
            sha512(&["Error", "index.android.bundle", "chargeCard", "javascript"])
        );
        assert_eq!(step.earlier, [sha512(&["Error", "chargeCard"])]);
        assert_eq!(
            props["$exception_sources"],
            json!(["app:///index.android.bundle"])
        );
    }

    /// posthog-ios's frames with no symbol set: the image and its load address (as `*`) stand for the
    /// file, and Apple's own frame counts without its function (§2 (e)).
    #[test]
    fn apple_frames_without_symbols_read_as_cymbal_failure_frames() {
        let dyld = json!({ "platform": "apple", "module": "dyld", "package": "/usr/lib/dyld",
            "function": "start", "image_addr": "0x000000018e523000",
            "instruction_addr": "0x000000018e554d7c", "in_app": false });
        let main = |image: &str| {
            json!({ "platform": "apple", "module": "shop-runner",
            "package": "/private/tmp/shop-runner", "function": "main", "image_addr": image,
            "instruction_addr": "0x00000001042d21c4", "in_app": true })
        };
        let fingerprint =
            |frames: Value| prepare("$exception", &mut one("PaymentError", frames)).unwrap();
        let step = fingerprint(json!([dyld, main("0x00000001042d0000")]));
        assert_eq!(
            step.fingerprint,
            sha512(&[
                "PaymentError",
                "dyld +*",
                "dyld",
                "shop-runner +*",
                "shop-runner",
                "main"
            ])
        );
        assert_eq!(
            step.earlier,
            [sha512(&[
                "PaymentError",
                "dyld",
                "start",
                "shop-runner",
                "main"
            ])]
        );
        let elsewhere = fingerprint(json!([dyld, main("0x0000000100ac0000")]));
        assert_eq!(
            elsewhere.fingerprint, step.fingerprint,
            "ASLR moves the image"
        );
        let mut renamed = dyld.clone();
        renamed["function"] = json!("start_wrapper");
        let renamed = fingerprint(json!([renamed, main("0x00000001042d0000")]));
        assert_eq!(
            renamed.fingerprint, step.fingerprint,
            "a system frame's function doesn't count"
        );

        let mut props = one("PaymentError", json!([dyld, main("0x00000001042d0000")]));
        prepare("$exception", &mut props).unwrap();
        assert_eq!(
            props["$exception_sources"],
            json!(["shop-runner +0x00000001042d0000"])
        );
        assert_eq!(props["$exception_functions"], json!(["main"]));
    }

    #[test]
    fn earlier_formulas_only_where_the_reading_changed() {
        let step = prepare("$exception", &mut type_error()).unwrap();
        assert!(step.earlier.is_empty());
        let mut own = one(
            "Error",
            json!([{ "platform": "java", "function": "f", "module": "m" }]),
        );
        own.insert("$exception_fingerprint".into(), json!("mine"));
        assert!(prepare("$exception", &mut own).unwrap().earlier.is_empty());
        let mut same = one(
            "Error",
            json!([{ "platform": "java", "function": "f", "module": "m" }]),
        );
        let step = prepare("$exception", &mut same).unwrap();
        assert!(
            step.earlier.is_empty(),
            "a Java frame without a file hashes alike in both"
        );
        let mut unchanged = one(
            "Error",
            json!([{ "platform": "custom", "lang": "go", "function": "f" }]),
        );
        assert!(
            prepare("$exception", &mut unchanged)
                .unwrap()
                .earlier
                .is_empty()
        );
    }
}
