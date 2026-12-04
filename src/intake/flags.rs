//! `/flags`, `/decide` and remote config `/array/<token>/config` (docs/compat/intake.md §3 and §4,
//! docs/compat/flags.md §2): each project's flags evaluated for the request, without writing anything.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::budget::{self, Held};
use super::decode::{self, DecodeError};
use super::token;
use crate::clock::now_ms;
use crate::flags::eval::{
    Context, EvalError, Evaluation, KnownAbsent, Match, Matcher, Properties, Reads, Stored,
};
use crate::flags::runtime::{self, Runtime};
use crate::flags::snapshot::{RequestFilter, Snapshot};
use crate::http::AppState;
use crate::models::Project;

/// Request bodies larger than this are refused before they are read.
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 4 * 1024 * 1024;
/// Keys a known-absent list names, per list (PostHog's `MAX_KNOWN_ABSENT_KEYS`).
pub const MAX_KNOWN_ABSENT_KEYS: usize = 1_000;
/// Characters of `distinct_id` evaluation reads; PostHog cuts the rest.
const MAX_DISTINCT_ID_CHARS: usize = 200;
/// The `$anon_distinct_id` every cookieless visitor shares, never a hash key.
const COOKIELESS_SENTINEL: &str = "$posthog_cookieless";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Flags,
    Decide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `flags`: a map of flag objects.
    V2,
    /// `featureFlags` and `featureFlagPayloads` maps.
    Legacy,
    /// `/decide` v1: `featureFlags` is an array of enabled keys.
    DecideKeys,
    /// `/decide` v2: `featureFlags` maps enabled keys only.
    DecideEnabled,
}

/// The remote config: flags as [`has_feature_flags`] says, `surveys` false until
/// [`crate::surveys::public::with_surveys`] sets them, session recording and web vitals as `project` sets them.
pub fn remote_config(project: Option<&Project>, has_feature_flags: bool) -> Value {
    let recording = project
        .filter(|project| project.session_recording_opt_in == Some(true))
        .map_or(Value::Bool(false), |project| {
            json!({
                "endpoint": "/s/",
                "consoleLogRecordingEnabled": project.capture_console_log_opt_in.unwrap_or(true),
                "recorderVersion": "v2",
                "version": 1,
                "sampleRate": null,
                "minimumDurationMilliseconds": null,
                "linkedFlag": null,
                "networkPayloadCapture": null,
                "masking": null,
                "urlTriggers": [],
                "urlBlocklist": [],
                "eventTriggers": [],
                "triggerMatchType": null,
                "scriptConfig": null,
                "domains": [],
                "recordCanvas": false,
                "canvasFps": null,
                "canvasQuality": null,
            })
        });
    let performance = project
        .filter(|project| project.autocapture_web_vitals_opt_in == Some(true))
        .map_or(Value::Bool(false), |project| {
            json!({
                "network_timing": false,
                "web_vitals": true,
                "web_vitals_allowed_metrics": crate::api::web_vitals_metrics(project),
            })
        });
    json!({
        "supportedCompression": ["gzip", "gzip-js"],
        "hasFeatureFlags": has_feature_flags,
        "analytics": {"endpoint": "/i/v0/e/"},
        "elementsChainAsString": true,
        "autocapture_opt_out": false,
        "autocaptureExceptions": false,
        "captureDeadClicks": false,
        "capturePerformance": performance,
        "heatmaps": false,
        "sessionRecording": recording,
        "surveys": false,
        "productTours": false,
        "conversations": false,
        "logs": {"captureConsoleLogs": false},
        "errorTracking": {"autocaptureExceptions": false, "suppressionRules": []},
        "push": {"appIds": []},
        "defaultIdentifiedOnly": true,
        "siteApps": [],
    })
}

/// Remote config's `hasFeatureFlags`: the project has an active flag. When its flags can't be read, `true`, so the
/// SDKs that skip `/flags` on `false` keep the flags they hold.
pub async fn has_feature_flags(state: &AppState, project: uuid::Uuid) -> bool {
    match state.flags.get(project).await {
        Ok(snapshot) => snapshot.has_active_flags(),
        Err(error) => {
            tracing::error!(%error, "reading the project's flags failed");
            true
        }
    }
}

pub async fn flags(
    route: Route,
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    client: Option<IpAddr>,
    body: Bytes,
) -> Response {
    match method {
        Method::OPTIONS => {
            return (
                StatusCode::NO_CONTENT,
                [(header::ALLOW, "GET, POST, OPTIONS, HEAD")],
            )
                .into_response();
        }
        Method::HEAD => return StatusCode::OK.into_response(),
        Method::GET => {
            let mut body = empty_body(Shape::V2);
            if let Value::Object(object) = &mut body {
                let config = remote_config(None, false);
                for key in ["supportedCompression", "sessionRecording"] {
                    object.insert(key.into(), config[key].clone());
                }
                object.insert("config".into(), json!({"enable_collect_everything": true}));
                object.insert("toolbarParams".into(), json!({}));
                object.insert("isAuthenticated".into(), json!(false));
            }
            return Json(body).into_response();
        }
        Method::POST => {}
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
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
    let version = param("v").or_else(|| param("version"));
    let config = param("config").map(|value| matches!(value, "true" | "1"));

    let mut held = state.in_flight.share();
    let request = match decode_request(&headers, param("compression"), &body, &mut held) {
        Ok(request) => request,
        Err(DecodeError::Busy) => return budget::busy(),
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Failed to decode request: {}", describe(error)),
            )
                .into_response();
        }
    };
    let known_absent = match known_absent(&request) {
        Ok(known_absent) => known_absent,
        Err(message) => return (StatusCode::BAD_REQUEST, message).into_response(),
    };

    let token = ["token", "api_key", "$token"]
        .iter()
        .find_map(|key| request.get(*key).and_then(Value::as_str));
    let Some(token) = token else {
        return not_authenticated("not_authenticated", "No API token provided.");
    };
    let project = match token::validate(token) {
        Err(_) => None,
        Ok(()) => match state.tokens.project(token).await {
            Ok(project) => project,
            Err(error) => {
                tracing::error!(%error, "project lookup failed");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        },
    };
    let Some(project) = project else {
        return not_authenticated("authentication_failed", "Project API key invalid.");
    };
    let flags_disabled = request.get("disable_flags") == Some(&Value::Bool(true));
    let distinct_id =
        ["distinct_id", "$distinct_id"]
            .iter()
            .find_map(|key| match request.get(*key) {
                Some(Value::String(text)) => Some(text.clone()),
                Some(Value::Number(number)) => Some(number.to_string()),
                _ => None,
            });
    if !flags_disabled && distinct_id.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            "The distinct_id field is missing from the request. Please include a valid identifier.",
        )
            .into_response();
    }

    let (shape, include_config) = shape(route, version, config);
    let snapshot = match state.flags.get(project.id).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::error!(%error, "reading the project's flags failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let surveys = if include_config {
        match crate::surveys::public::remote(&state, &project).await {
            Ok(surveys) => surveys,
            Err(error) => {
                tracing::error!(%error, "reading the running surveys failed");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        }
    } else {
        None
    };
    let mut body = match distinct_id.filter(|_| !flags_disabled && !snapshot.flags().is_empty()) {
        None => empty_body(shape),
        Some(distinct_id) => {
            let mut ctx = context(&request, distinct_id, known_absent, param);
            if snapshot.reads_geoip()
                && request.get("geoip_disable") != Some(&Value::Bool(true))
                && let Some(database) = state.geoip.current()
            {
                ctx.add_geoip(database.flag_properties(client));
            }
            let flag_keys = strings(&request, &["flag_keys", "flag_keys_to_evaluate"]);
            let contexts = strings(
                &request,
                &["evaluation_contexts", "evaluation_environments"],
            );
            let explicit = request
                .get("evaluation_runtime")
                .and_then(Value::as_str)
                .map(Runtime::parse);
            let filter = RequestFilter {
                flag_keys: flag_keys.as_deref(),
                runtime: runtime::detect(explicit, &headers),
                evaluation_contexts: contexts.as_deref(),
                only_survey_flags: matches!(
                    param("only_evaluate_survey_feature_flags"),
                    Some("true" | "1")
                ),
            };
            let evaluation = evaluate(&state, project.id, &snapshot, &ctx, &filter).await;
            answer(shape, &evaluation)
        }
    };
    drop(held);
    if include_config
        && let Value::Object(body) = &mut body
        && let Value::Object(config) = remote_config(Some(&project), snapshot.has_active_flags())
    {
        for (key, value) in config {
            body.entry(key).or_insert(value);
        }
    }
    let text = crate::surveys::public::with_surveys(body, surveys.as_deref());
    ([(header::CONTENT_TYPE, "application/json")], text).into_response()
}

/// The request's evaluation context: its distinct id and overrides, devices, and the keys it says are absent.
fn context<'q>(
    request: &Map<String, Value>,
    distinct_id: String,
    known_absent: KnownAbsent,
    param: impl Fn(&str) -> Option<&'q str>,
) -> Context {
    let object = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| request.get(*key).and_then(Value::as_object))
    };
    let person: Properties = object(&["person_properties", "$properties"])
        .map(|properties| properties.clone().into_iter().collect())
        .unwrap_or_default();
    let groups: HashMap<String, Value> = object(&["groups", "$groups"])
        .map(|groups| groups.clone().into_iter().collect())
        .unwrap_or_default();
    let group_properties: HashMap<String, Properties> =
        object(&["group_properties", "$group_properties"])
            .map(|groups| {
                groups
                    .iter()
                    .filter_map(|(name, properties)| {
                        let properties = properties.as_object()?.clone().into_iter().collect();
                        Some((name.clone(), properties))
                    })
                    .collect()
            })
            .unwrap_or_default();
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| request.get(*key).and_then(Value::as_str))
            .map(str::to_owned)
    };
    let device_id = text(&["$device_id", "device_id"])
        .filter(|device_id| !device_id.is_empty())
        .or_else(|| {
            person
                .get("$device_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let anon_distinct_id = text(&["$anon_distinct_id", "anon_distinct_id"])
        .into_iter()
        .chain(
            person
                .get("$anon_distinct_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
        .find(|id| id != COOKIELESS_SENTINEL);
    let distinct_id = if distinct_id.len() > MAX_DISTINCT_ID_CHARS {
        distinct_id.chars().take(MAX_DISTINCT_ID_CHARS).collect()
    } else {
        distinct_id
    };
    let mut ctx = Context::new(
        distinct_id,
        person,
        groups,
        group_properties,
        chrono::Utc::now(),
    );
    ctx.device_id = device_id;
    ctx.anon_distinct_id = anon_distinct_id;
    ctx.known_absent = known_absent;
    ctx.only_use_override_person_properties = matches!(
        param("only_use_override_person_properties"),
        Some("true" | "1")
    );
    ctx
}

/// A list of strings under the first of `keys` the request sends; the strings of it, others skipped.
fn strings(request: &Map<String, Value>, keys: &[&str]) -> Option<Vec<String>> {
    let list = keys
        .iter()
        .find_map(|key| request.get(*key).and_then(Value::as_array))?;
    Some(
        list.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    )
}

/// `person_property_keys_known_absent` and `group_property_keys_known_absent`, or PostHog's plain-text 400.
fn known_absent(request: &Map<String, Value>) -> Result<KnownAbsent, String> {
    const PERSON: &str = "person_property_keys_known_absent";
    const GROUP: &str = "group_property_keys_known_absent";
    let keys = |value: &Value, wrong: &dyn Fn() -> String, many: &dyn Fn() -> String| {
        let list = value.as_array().ok_or_else(wrong)?;
        if list.len() > MAX_KNOWN_ABSENT_KEYS {
            return Err(many());
        }
        list.iter()
            .map(|key| key.as_str().map(str::to_owned).ok_or_else(wrong))
            .collect::<Result<HashSet<String>, String>>()
    };
    let mut known = KnownAbsent::default();
    if let Some(value) = request.get(PERSON).filter(|value| !value.is_null()) {
        known.person = keys(
            value,
            &|| format!("{PERSON} must be an array of strings"),
            &|| format!("{PERSON} allows at most {MAX_KNOWN_ABSENT_KEYS} keys"),
        )?;
        known
            .person
            .retain(|key| !key.starts_with("__posthog_person_metadata__"));
    }
    if let Some(value) = request.get(GROUP).filter(|value| !value.is_null()) {
        let wrong = || format!("{GROUP} must be an object whose values are arrays of strings");
        for (name, list) in value.as_object().ok_or_else(wrong)? {
            let listed = keys(list, &wrong, &|| {
                format!("{GROUP} allows at most {MAX_KNOWN_ABSENT_KEYS} keys per group type")
            })?;
            known.groups.insert(name.clone(), listed);
        }
    }
    Ok(known)
}

/// Evaluates the request's flags, reading only what they need: group types, then the person and groups.
async fn evaluate<'s>(
    state: &AppState,
    project: uuid::Uuid,
    snapshot: &'s Snapshot,
    ctx: &'s Context,
    filter: &RequestFilter<'_>,
) -> Evaluation<'s> {
    let mut matcher = Matcher::new(snapshot, ctx, filter);
    if matcher.is_empty() {
        return matcher.evaluate();
    }
    if matcher.needs_group_types() {
        let db = state.db.clone();
        let types = crate::db::detached(async move {
            let mut db = db;
            crate::groups::read(&mut db, project).await
        })
        .await;
        matcher.set_group_types(match types {
            Ok(types) => Ok(types
                .into_iter()
                .filter_map(|(index, name)| Some((i32::try_from(index).ok()?, name)))
                .collect()),
            Err(error) => {
                tracing::error!(%error, "reading the project's group types failed");
                Err(())
            }
        });
    }
    if let Some(reads) = matcher.reads() {
        let stored = read_stored(state, project, &ctx.distinct_id, &reads).await;
        matcher.stored(stored, &reads);
    }
    matcher.evaluate()
}

/// The stored person of `distinct_id` and the groups `reads` names; a missing one is empty.
async fn read_stored(
    state: &AppState,
    project: uuid::Uuid,
    distinct_id: &str,
    reads: &Reads,
) -> Result<Stored, ()> {
    let db = state.db.clone();
    let distinct_id = super::normalize_distinct_id(distinct_id);
    let groups: Vec<(i32, String)> = reads
        .groups
        .iter()
        .filter_map(|(index, key)| {
            let key = crate::groups::text(&Value::String(key.clone()))?;
            (key.chars().count() <= crate::groups::MAX_TEXT).then_some((*index, key))
        })
        .collect();
    let read = crate::db::detached(async move {
        let mut db = db;
        let person = crate::persons::store::find(&mut db, project, &distinct_id).await?;
        let mut stored = Stored {
            person: person
                .map(|person| serde_json::from_str(&person.properties).unwrap_or_default())
                .unwrap_or_default(),
            groups: HashMap::new(),
        };
        for (index, key) in groups {
            if let Some(group) =
                crate::groups::find(&mut db, project, i64::from(index), &key).await?
            {
                stored
                    .groups
                    .insert(index, group.properties.into_iter().collect());
            }
        }
        Ok::<_, toasty::Error>(stored)
    })
    .await;
    read.map_err(|error| tracing::error!(%error, "reading the person or groups for flags failed"))
}

/// The answer without any flag: every shape's empty flags.
fn empty_body(shape: Shape) -> Value {
    answer(
        shape,
        &Evaluation {
            flags: Vec::new(),
            errors: false,
        },
    )
}

/// A served payload as the SDKs read it: the stored JSON text.
fn payload(found: &Match) -> Value {
    match &found.payload {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(text)) => Value::String(text.clone()),
        Some(other) => Value::String(other.to_string()),
    }
}

/// The flags answer in `shape` (docs/compat/flags.md §2).
fn answer(shape: Shape, evaluation: &Evaluation) -> Value {
    let mut body = Map::new();
    body.insert("errorsWhileComputingFlags".into(), json!(evaluation.errors));
    let value = |found: &Match| match (&found.variant, found.enabled) {
        (Some(variant), true) => json!(variant),
        (_, enabled) => json!(enabled),
    };
    let served = || {
        evaluation
            .flags
            .iter()
            .filter_map(|evaluated| Some((evaluated.flag, evaluated.result.as_ref().ok()?)))
    };
    match shape {
        Shape::V2 => {
            let flags: Map<String, Value> = evaluation
                .flags
                .iter()
                .map(|evaluated| {
                    (
                        evaluated.flag.key.clone(),
                        details(evaluated.flag, &evaluated.result),
                    )
                })
                .collect();
            body.insert("flags".into(), Value::Object(flags));
        }
        Shape::Legacy => {
            let flags: Map<String, Value> = evaluation
                .flags
                .iter()
                .map(|evaluated| {
                    let shown = evaluated.result.as_ref().map_or(json!(false), value);
                    (evaluated.flag.key.clone(), shown)
                })
                .collect();
            let payloads: Map<String, Value> = served()
                .map(|(flag, found)| (flag.key.clone(), payload(found)))
                .filter(|(_, payload)| !payload.is_null())
                .collect();
            body.insert("featureFlags".into(), Value::Object(flags));
            body.insert("featureFlagPayloads".into(), Value::Object(payloads));
        }
        Shape::DecideKeys => {
            let keys: Vec<Value> = served()
                .filter(|(_, found)| found.enabled)
                .map(|(flag, _)| json!(flag.key))
                .collect();
            body.insert("featureFlags".into(), Value::Array(keys));
        }
        Shape::DecideEnabled => {
            let flags: Map<String, Value> = served()
                .filter(|(_, found)| found.enabled)
                .map(|(flag, found)| (flag.key.clone(), value(found)))
                .collect();
            body.insert("featureFlags".into(), Value::Object(flags));
        }
    }
    body.insert("requestId".into(), json!(uuid::Uuid::now_v7().to_string()));
    body.insert("evaluatedAt".into(), json!(now_ms()));
    Value::Object(body)
}

/// One flag of a v2 answer: PostHog's `FlagDetails`, `failed` only when it couldn't be evaluated.
fn details(flag: &crate::flags::model::Flag, result: &Result<Match, EvalError>) -> Value {
    let metadata = |payload: Value| {
        json!({
            "id": flag.id,
            "version": flag.version,
            "description": null,
            "payload": payload,
            "has_experiment": false,
        })
    };
    match result {
        Ok(found) => json!({
            "key": flag.key,
            "enabled": found.enabled,
            "variant": found.variant.as_ref().filter(|_| found.enabled),
            "reason": {
                "code": found.reason.code(),
                "condition_index": found.condition_index,
                "description": found.reason.description(found.condition_index),
            },
            "metadata": metadata(if found.enabled { payload(found) } else { Value::Null }),
        }),
        Err(error) => json!({
            "key": flag.key,
            "enabled": false,
            "variant": null,
            "failed": true,
            "reason": {"code": error.code(), "condition_index": null, "description": error.description()},
            "metadata": metadata(Value::Null),
        }),
    }
}

/// `/flags/definitions`: local evaluation, which Oxtrail doesn't serve yet; a JSON 404 the SDKs can read.
pub async fn definitions() -> Response {
    crate::api::not_served("/api/feature_flag/local_evaluation/")
}

pub async fn config(
    State(state): State<AppState>,
    method: Method,
    Path((token, file)): Path<(String, String)>,
) -> Response {
    if method == Method::OPTIONS {
        return (
            StatusCode::NO_CONTENT,
            [(header::ALLOW, "GET, OPTIONS, HEAD")],
        )
            .into_response();
    }
    if file != "config" && file != "config.js" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if token.is_empty() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if token.len() > 200
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let project = match state.tokens.project(&token).await {
        Ok(Some(project)) => project,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(%error, "project lookup failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };

    let surveys = match crate::surveys::public::remote(&state, &project).await {
        Ok(surveys) => surveys,
        Err(error) => {
            tracing::error!(%error, "reading the running surveys failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let config = crate::surveys::public::with_surveys(
        remote_config(Some(&project), has_feature_flags(&state, project.id).await),
        surveys.as_deref(),
    );
    let mut response = if file == "config" {
        ([(header::CONTENT_TYPE, "application/json")], config).into_response()
    } else {
        // `token` is only letters, digits, `_` and `-` (checked above), so it is safe inside the quotes.
        let script = format!(
            "(function() {{\n  window._POSTHOG_REMOTE_CONFIG = window._POSTHOG_REMOTE_CONFIG || {{}};\n  window._POSTHOG_REMOTE_CONFIG['{token}'] = {{\n    config: {config},\n    siteApps: []\n  }}\n}})();"
        );
        ([(header::CONTENT_TYPE, "application/javascript")], script).into_response()
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin, Referer"));
    response
}

/// Picks the response shape from the path, `v` and `config` (§3 table).
fn shape(route: Route, version: Option<&str>, config: Option<bool>) -> (Shape, bool) {
    let version = version.map(|v| v.parse::<u32>().ok());
    match route {
        Route::Decide => {
            let shape = match version {
                None | Some(Some(0 | 1)) | Some(None) => Shape::DecideKeys,
                Some(Some(2)) => Shape::DecideEnabled,
                Some(Some(3)) => Shape::Legacy,
                Some(Some(_)) => Shape::V2,
            };
            (shape, true)
        }
        Route::Flags => match (version, config) {
            (None, None) => (Shape::V2, true),
            (Some(Some(v)), config) if v >= 2 => (Shape::V2, config.unwrap_or(false)),
            (_, config) => (Shape::Legacy, config.unwrap_or(false)),
        },
    }
}

fn not_authenticated(code: &str, detail: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "type": "authentication_error",
            "code": code,
            "detail": detail,
            "attr": null,
        })),
    )
        .into_response()
}

/// Reads a flags request body: JSON or text (maybe gzipped or base64), or a form with base64 `data`.
fn decode_request(
    headers: &HeaderMap,
    compression: Option<&str>,
    body: &[u8],
    held: &mut Held,
) -> Result<Map<String, Value>, DecodeError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json");
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let text = match media_type.as_str() {
        "application/x-www-form-urlencoded" => {
            let data = form_urlencoded::parse(body)
                .find(|(key, _)| key == "data")
                .map(|(_, value)| value.into_owned())
                .ok_or_else(|| invalid("form has no data field"))?;
            held.take(data.len()).map_err(|_| DecodeError::Busy)?;
            let bytes = decode::base64(&data)?;
            String::from_utf8(bytes).map_err(|_| invalid("data is not UTF-8"))?
        }
        "application/json" | "text/plain" => {
            let gzip = match compression.map(str::to_ascii_lowercase).as_deref() {
                None | Some("gzip" | "gzip-js") => compression.is_some(),
                Some("base64") => false,
                Some(other) => return Err(invalid(&format!("unsupported compression {other}"))),
            };
            let encoding = headers
                .get(header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok());
            let encoding = if gzip { Some("gzip") } else { encoding };
            let text = decode::json_body(body, encoding, MAX_DECODED_BYTES, held)?;
            if serde_json::from_str::<serde::de::IgnoredAny>(&text).is_ok() {
                text
            } else {
                let bytes = decode::base64(&text)?;
                held.take(bytes.len()).map_err(|_| DecodeError::Busy)?;
                String::from_utf8(bytes).map_err(|_| invalid("body is not UTF-8"))?
            }
        }
        other => return Err(invalid(&format!("unsupported content type {other}"))),
    };
    held.take(text.len()).map_err(|_| DecodeError::Busy)?;
    match serde_json::from_str(&text) {
        Ok(Value::Object(request)) => Ok(request),
        Ok(_) => Err(invalid("body is not a JSON object")),
        Err(error) => Err(invalid(&format!("invalid JSON: {error}"))),
    }
}

fn invalid(message: &str) -> DecodeError {
    DecodeError::Invalid(message.to_owned())
}

fn describe(error: DecodeError) -> String {
    match error {
        DecodeError::Empty => "empty body".into(),
        DecodeError::Invalid(message) => message,
        DecodeError::TooLarge => "body too large".into(),
        DecodeError::Busy => "too busy to read the body".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_follow_path_version_and_config() {
        assert_eq!(shape(Route::Flags, None, None), (Shape::V2, true));
        assert_eq!(shape(Route::Flags, Some("4"), None), (Shape::V2, false));
        assert_eq!(
            shape(Route::Flags, Some("2"), Some(true)),
            (Shape::V2, true)
        );
        assert_eq!(shape(Route::Flags, Some("1"), None), (Shape::Legacy, false));
        assert_eq!(shape(Route::Flags, None, Some(true)), (Shape::Legacy, true));
        assert_eq!(shape(Route::Decide, None, None), (Shape::DecideKeys, true));
        assert_eq!(shape(Route::Decide, Some("3"), None), (Shape::Legacy, true));
        assert_eq!(shape(Route::Decide, Some("4"), None), (Shape::V2, true));
    }

    #[test]
    fn v2_body_without_config() {
        let body = empty_body(Shape::V2);
        assert_eq!(body["flags"], json!({}));
        assert_eq!(body["errorsWhileComputingFlags"], json!(false));
        assert!(body.get("hasFeatureFlags").is_none());
    }
}
