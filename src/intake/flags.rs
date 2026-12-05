//! `/flags`, `/decide` and remote config `/array/<token>/config` (docs/compat/intake.md §3 and §4,
//! docs/compat/flags.md §2): each project's flags evaluated for the request, without writing anything.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use super::budget::{self, Held};
use super::decode::{self, DecodeError};
use super::token;
use crate::clock::now_ms;
use crate::flags::continuity;
use crate::flags::eval::{
    Context, ContinuityRead, EvalError, KnownAbsent, Match, Matcher, Properties, Reads, Stored,
};
use crate::flags::gate::Busy;
use crate::flags::model::{Flag, Payload};
use crate::flags::runtime::{self, Runtime};
use crate::flags::size;
use crate::flags::snapshot::{RequestFilter, Snapshot};
use crate::flags::store::SnapshotError;
use crate::http::AppState;
use crate::models::Project;
use crate::surveys::Running;

/// Request bodies larger than this are refused before they are read.
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 4 * 1024 * 1024;
/// Uncompressed bodies up to this size are decoded on the request's task; others in a turn of the gate.
const INLINE_BYTES: usize = 64 * 1024;
/// Keys a known-absent list names, per list (PostHog's `MAX_KNOWN_ABSENT_KEYS`).
pub const MAX_KNOWN_ABSENT_KEYS: usize = 1_000;
/// Characters of `distinct_id` evaluation reads; PostHog cuts the rest.
const MAX_DISTINCT_ID_CHARS: usize = 200;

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
            let config = remote_config(None, false);
            let mut extra = Map::new();
            for key in ["supportedCompression", "sessionRecording"] {
                extra.insert(key.into(), config[key].clone());
            }
            extra.insert("config".into(), json!({"enable_collect_everything": true}));
            extra.insert("toolbarParams".into(), json!({}));
            extra.insert("isAuthenticated".into(), json!(false));
            return respond(&state, encode(Shape::V2, &[], false, Some(extra), None));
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

    let held = state.in_flight.share();
    let compression = param("compression").map(str::to_owned);
    let decoded = if light(&headers, compression.as_deref(), &body) {
        decode_request(&headers, compression.as_deref(), &body, held)
    } else {
        let headers = headers.clone();
        let body = body.clone();
        match state
            .flags
            .gate()
            .run(move || decode_request(&headers, compression.as_deref(), &body, held))
            .await
        {
            Ok(decoded) => decoded,
            Err(busy) => return pool_busy(busy),
        }
    };
    let (request, held) = match decoded {
        Ok(decoded) => decoded,
        Err(DecodeError::Busy) => return retry(),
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
                Some(Value::String(text)) => {
                    Some(text.chars().take(MAX_DISTINCT_ID_CHARS).collect())
                }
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
        Err(SnapshotError::Busy(busy)) => return pool_busy(busy),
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
    let config = include_config
        .then(|| remote_config(Some(&project), snapshot.has_active_flags()))
        .and_then(|config| match config {
            Value::Object(config) => Some(config),
            _ => None,
        });
    let Some(distinct_id) = distinct_id.filter(|_| !flags_disabled && !snapshot.flags().is_empty())
    else {
        drop((request, held));
        let raw = surveys.as_deref().and_then(raw_surveys);
        return answer_built(
            &state,
            raw.map_or(0, |raw| raw.get().len()),
            "application/json",
            retry,
            || encode(shape, &[], false, config, raw),
        );
    };

    let geoip = if snapshot.reads_geoip()
        && request.get("geoip_disable") != Some(&Value::Bool(true))
        && let Some(database) = state.geoip.current()
    {
        database.flag_properties(client)
    } else {
        Vec::new()
    };
    let explicit = request
        .get("evaluation_runtime")
        .and_then(Value::as_str)
        .map(Runtime::parse);
    let inputs = Inputs {
        runtime: runtime::detect(explicit, &headers),
        only_survey_flags: matches!(
            param("only_evaluate_survey_feature_flags"),
            Some("true" | "1")
        ),
        only_use_override_person_properties: matches!(
            param("only_use_override_person_properties"),
            Some("true" | "1")
        ),
        geoip,
    };
    let job = Job {
        shape,
        config,
        surveys,
        held,
    };
    let answer = evaluate(
        &state,
        project.id,
        snapshot,
        request,
        distinct_id,
        known_absent,
        inputs,
        Box::new(move |matcher| answer(matcher, job)),
    )
    .await;
    match answer {
        Ok(bytes) => respond(&state, bytes),
        Err(busy) => pool_busy(busy),
    }
}

/// What the request asks beyond its context.
struct Inputs {
    runtime: Option<Runtime>,
    only_survey_flags: bool,
    only_use_override_person_properties: bool,
    geoip: Vec<(&'static str, String)>,
}

/// What the last turn needs to answer: the shape, the config and surveys to merge, and the request's share of the
/// budget.
struct Job {
    shape: Shape,
    config: Option<Map<String, Value>>,
    surveys: Option<Arc<Running>>,
    held: Held,
}

/// What the last turn makes of the matcher once its reads are done.
type Finish<T> = Box<dyn FnOnce(Matcher) -> T + Send>;

/// Where an evaluation stands between turns.
enum Step<T> {
    Answered(T),
    GroupTypes(Box<Pending<T>>),
    Reads(Box<Pending<T>>),
}

struct Pending<T> {
    matcher: Matcher,
    reads: Option<Reads>,
    continuity: Option<ContinuityRead>,
    finish: Finish<T>,
}

/// What an API request evaluates: a distinct id, its groups, the flags it asks for (with their dependencies),
/// and the person's stored properties as overrides when the caller read them; stored groups are still read.
pub(crate) struct Ask {
    pub distinct_id: String,
    pub groups: Map<String, Value>,
    pub flag_keys: Option<Vec<String>>,
    pub person: Option<Map<String, Value>>,
}

/// Evaluates `snapshot` for an API request as `/flags` does, in turns of the same gate with the same reads and
/// work bound, for every runtime and without GeoIP; `finish` runs in the last turn.
pub(crate) async fn evaluate_for<T: Send + 'static>(
    state: &AppState,
    project: uuid::Uuid,
    snapshot: Arc<Snapshot>,
    ask: Ask,
    finish: impl FnOnce(Matcher) -> T + Send + 'static,
) -> Result<T, Busy> {
    let mut request = Map::new();
    request.insert("groups".into(), Value::Object(ask.groups));
    if let Some(keys) = ask.flag_keys {
        request.insert("flag_keys".into(), Value::from(keys));
    }
    if let Some(person) = ask.person {
        request.insert("person_properties".into(), Value::Object(person));
    }
    let inputs = Inputs {
        runtime: Some(Runtime::All),
        only_survey_flags: false,
        only_use_override_person_properties: false,
        geoip: Vec::new(),
    };
    evaluate(
        state,
        project,
        snapshot,
        request,
        ask.distinct_id,
        KnownAbsent::default(),
        inputs,
        Box::new(finish),
    )
    .await
}

/// Evaluates the request's flags in turns of the gate, reading between turns only what they need: group types,
/// then the person, groups and continuity overrides.
#[allow(clippy::too_many_arguments)]
async fn evaluate<T: Send + 'static>(
    state: &AppState,
    project: uuid::Uuid,
    snapshot: Arc<Snapshot>,
    request: Map<String, Value>,
    distinct_id: String,
    known_absent: KnownAbsent,
    inputs: Inputs,
    finish: Finish<T>,
) -> Result<T, Busy> {
    let gate = state.flags.gate();
    let shared = Arc::clone(&snapshot);
    let mut step = gate
        .run(move || {
            let flag_keys = strings(&request, &["flag_keys", "flag_keys_to_evaluate"]);
            let contexts = strings(
                &request,
                &["evaluation_contexts", "evaluation_environments"],
            );
            let mut ctx = context(request, distinct_id, known_absent);
            ctx.only_use_override_person_properties = inputs.only_use_override_person_properties;
            ctx.add_geoip(inputs.geoip);
            let filter = RequestFilter {
                flag_keys: flag_keys.as_deref(),
                runtime: inputs.runtime,
                evaluation_contexts: contexts.as_deref(),
                only_survey_flags: inputs.only_survey_flags,
            };
            let matcher = Matcher::new(snapshot, ctx, &filter);
            if matcher.needs_group_types() {
                return Step::GroupTypes(Box::new(Pending {
                    matcher,
                    reads: None,
                    continuity: None,
                    finish,
                }));
            }
            plan(matcher, finish)
        })
        .await?;
    if let Step::GroupTypes(mut pending) = step {
        let db = state.db.clone();
        let types = crate::db::detached(async move {
            let mut db = db;
            crate::groups::read(&mut db, project).await
        })
        .await;
        let types = match types {
            Ok(types) => Ok(types
                .into_iter()
                .filter_map(|(index, name)| Some((i32::try_from(index).ok()?, name)))
                .collect()),
            Err(error) => {
                tracing::error!(%error, "reading the project's group types failed");
                Err(())
            }
        };
        step = gate
            .run(move || {
                pending.matcher.set_group_types(types);
                plan(pending.matcher, pending.finish)
            })
            .await?;
    }
    let pending = match step {
        Step::Answered(bytes) => return Ok(bytes),
        Step::Reads(pending) => pending,
        Step::GroupTypes(_) => unreachable!("group types are read once"),
    };
    let Pending {
        mut matcher,
        reads,
        continuity,
        finish,
    } = *pending;
    let stored = match &reads {
        Some(reads) => {
            Some(read_stored(state, project, &matcher.context().distinct_id, reads).await)
        }
        None => None,
    };
    let overrides = match &continuity {
        Some(read) => Some(read_continuity(state, project, read, shared.continuity_keys()).await),
        None => None,
    };
    gate.run(move || {
        if let (Some(stored), Some(reads)) = (stored, &reads) {
            matcher.stored(stored, reads);
        }
        if let Some(overrides) = overrides {
            matcher.set_continuity(overrides);
        }
        finish(matcher)
    })
    .await
}

/// The reads the matcher needs next, or its answer when it needs none.
fn plan<T>(mut matcher: Matcher, finish: Finish<T>) -> Step<T> {
    let reads = matcher.reads();
    let continuity = matcher.continuity();
    if reads.is_none() && continuity.is_none() {
        return Step::Answered(finish(matcher));
    }
    Step::Reads(Box::new(Pending {
        matcher,
        reads,
        continuity,
        finish,
    }))
}

/// Evaluates and encodes the answer; the request's share of the budget is given back once its context is gone.
fn answer(matcher: Matcher, job: Job) -> Vec<u8> {
    let evaluation = matcher.evaluate();
    drop(job.held);
    let answered: Vec<Answered> = evaluation.iter().collect();
    let surveys = job.surveys.as_deref().and_then(raw_surveys);
    encode(job.shape, &answered, evaluation.errors, job.config, surveys)
}

/// The request's evaluation context, moved out of `request`: its distinct id and overrides, devices, and the
/// keys it says are absent.
fn context(
    mut request: Map<String, Value>,
    distinct_id: String,
    known_absent: KnownAbsent,
) -> Context {
    let mut object = |keys: &[&str]| {
        let key = keys
            .iter()
            .find(|key| request.get(**key).is_some_and(Value::is_object))?;
        match request.remove(*key) {
            Some(Value::Object(map)) => Some(map),
            _ => None,
        }
    };
    let person: Properties = object(&["person_properties", "$properties"])
        .map(|properties| properties.into_iter().collect())
        .unwrap_or_default();
    let groups: HashMap<String, Value> = object(&["groups", "$groups"])
        .map(|groups| groups.into_iter().collect())
        .unwrap_or_default();
    let group_properties: HashMap<String, Properties> =
        object(&["group_properties", "$group_properties"])
            .map(|groups| {
                groups
                    .into_iter()
                    .filter_map(|(name, properties)| match properties {
                        Value::Object(properties) => Some((name, properties.into_iter().collect())),
                        _ => None,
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
        .find(|id| id != continuity::COOKIELESS_SENTINEL);
    drop(request);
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

/// The continuity overrides of the request's persons. When an active continuity flag has none and the request
/// sends `$anon_distinct_id`, the writer stores it for them; this answer already uses it.
async fn read_continuity(
    state: &AppState,
    project: uuid::Uuid,
    read: &ContinuityRead,
    continuity_keys: &[String],
) -> Result<HashMap<String, String>, ()> {
    let ids: Vec<String> = read
        .distinct_ids
        .iter()
        .map(|id| super::normalize_distinct_id(id))
        .collect();
    let db = state.db.clone();
    let found = crate::db::detached(async move {
        let mut db = db;
        continuity::read(&mut db, project, &ids).await
    })
    .await;
    let mut found = found.map_err(|error| {
        tracing::error!(%error, "reading the continuity overrides failed");
    })?;
    if let Some(anon) = read.distinct_ids.get(1)
        && anon.chars().count() <= continuity::MAX_HASH_KEY_CHARS
        && found.should_write(continuity_keys)
    {
        let stored = state.events.store_hash_key_overrides(
            project,
            found.person_ids(),
            anon.clone(),
            continuity_keys.to_vec(),
        );
        if stored.is_err() {
            tracing::warn!("the write queue is full; continuity overrides were not stored");
        }
        found.assume_stored(anon, continuity_keys);
    }
    Ok(found.overrides())
}

/// The running surveys' array as raw JSON for [`encode`], borrowed from the cache's text.
fn raw_surveys(running: &Running) -> Option<&RawValue> {
    serde_json::from_str(running.json.get()).ok()
}

/// One evaluated flag and its result.
type Answered<'a> = (&'a Flag, &'a Result<Match, EvalError>);

/// The flags answer in `shape` (docs/compat/flags.md §2), its keys sorted, `extra` added where the answer has no
/// such key, and `surveys` as `surveys`; payloads and surveys are written as stored.
fn encode(
    shape: Shape,
    answered: &[Answered],
    errors: bool,
    extra: Option<Map<String, Value>>,
    surveys: Option<&RawValue>,
) -> Vec<u8> {
    let mut sorted = answered.to_vec();
    sorted.sort_by(|(a, _), (b, _)| a.key.cmp(&b.key));
    let mut fields: Vec<(String, Field)> = vec![
        (
            "errorsWhileComputingFlags".into(),
            Field::Value(json!(errors)),
        ),
        (
            "requestId".into(),
            Field::Value(json!(uuid::Uuid::now_v7().to_string())),
        ),
        ("evaluatedAt".into(), Field::Value(json!(now_ms()))),
    ];
    match shape {
        Shape::V2 => fields.push(("flags".into(), Field::Details(&sorted))),
        Shape::Legacy => {
            fields.push(("featureFlags".into(), Field::Values(&sorted)));
            fields.push(("featureFlagPayloads".into(), Field::Payloads(&sorted)));
        }
        Shape::DecideKeys => fields.push(("featureFlags".into(), Field::Keys(answered))),
        Shape::DecideEnabled => fields.push(("featureFlags".into(), Field::Enabled(&sorted))),
    }
    for (key, value) in extra.into_iter().flatten() {
        if !fields.iter().any(|(name, _)| *name == key) {
            fields.push((key, Field::Value(value)));
        }
    }
    if let Some(surveys) = surveys {
        fields.retain(|(name, _)| name != "surveys");
        fields.push(("surveys".into(), Field::Raw(surveys)));
    }
    fields.sort_by(|(a, _), (b, _)| a.cmp(b));
    serde_json::to_vec(&Object(&fields)).unwrap_or_default()
}

struct Object<'a>(&'a [(String, Field<'a>)]);

impl Serialize for Object<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(key, value)| (key, value)))
    }
}

/// A part of the answer: a plain value, or the flags in one of the shapes.
enum Field<'a> {
    Value(Value),
    /// JSON kept as text: the running surveys.
    Raw(&'a RawValue),
    /// v2: every flag's details.
    Details(&'a [Answered<'a>]),
    /// Legacy: every flag's value, `false` when it failed.
    Values(&'a [Answered<'a>]),
    /// Legacy: the payload of each served flag that has one.
    Payloads(&'a [Answered<'a>]),
    /// `/decide` v1: the enabled keys, in evaluation order.
    Keys(&'a [Answered<'a>]),
    /// `/decide` v2: the enabled flags' values.
    Enabled(&'a [Answered<'a>]),
}

impl Serialize for Field<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Field::Value(value) => value.serialize(serializer),
            Field::Raw(raw) => raw.serialize(serializer),
            Field::Details(answered) => serializer.collect_map(
                answered
                    .iter()
                    .map(|(flag, result)| (&flag.key, details(flag, result))),
            ),
            Field::Values(answered) => {
                serializer.collect_map(answered.iter().map(|(flag, result)| {
                    let shown = result.as_ref().map_or(Shown::Enabled(false), shown);
                    (&flag.key, shown)
                }))
            }
            Field::Payloads(answered) => serializer.collect_map(
                served(answered)
                    .filter_map(|(key, found)| Some((key, found.payload.as_ref()?.raw()))),
            ),
            Field::Keys(answered) => serializer.collect_seq(
                served(answered)
                    .filter(|(_, found)| found.enabled)
                    .map(|(key, _)| key),
            ),
            Field::Enabled(answered) => serializer.collect_map(
                served(answered)
                    .filter(|(_, found)| found.enabled)
                    .map(|(key, found)| (key, shown(found))),
            ),
        }
    }
}

/// The flags evaluated without error, with their matches.
fn served<'a>(answered: &'a [Answered<'a>]) -> impl Iterator<Item = (&'a str, &'a Match)> {
    answered
        .iter()
        .filter_map(|(flag, result)| Some((flag.key.as_str(), result.as_ref().ok()?)))
}

/// A flag's value: its variant when enabled with one, else whether it is enabled.
#[derive(Serialize)]
#[serde(untagged)]
enum Shown<'a> {
    Variant(&'a str),
    Enabled(bool),
}

fn shown(found: &Match) -> Shown<'_> {
    match (&found.variant, found.enabled) {
        (Some(variant), true) => Shown::Variant(variant),
        (_, enabled) => Shown::Enabled(enabled),
    }
}

/// One flag of a v2 answer: PostHog's `FlagDetails`, `failed` only when it couldn't be evaluated.
#[derive(Serialize)]
struct Details<'a> {
    enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed: Option<bool>,
    key: &'a str,
    metadata: Metadata<'a>,
    reason: Why,
    variant: Option<&'a str>,
}

#[derive(Serialize)]
struct Metadata<'a> {
    description: Option<&'a str>,
    has_experiment: bool,
    id: i64,
    payload: Option<&'a RawValue>,
    version: i64,
}

#[derive(Serialize)]
struct Why {
    code: &'static str,
    condition_index: Option<usize>,
    description: Cow<'static, str>,
}

fn details<'a>(flag: &'a Flag, result: &'a Result<Match, EvalError>) -> Details<'a> {
    let metadata = |payload: Option<&'a RawValue>| Metadata {
        description: None,
        has_experiment: false,
        id: flag.id,
        payload,
        version: flag.version,
    };
    match result {
        Ok(found) => Details {
            enabled: found.enabled,
            failed: None,
            key: &flag.key,
            metadata: metadata(
                found
                    .payload
                    .as_ref()
                    .filter(|_| found.enabled)
                    .map(Payload::raw),
            ),
            reason: Why {
                code: found.reason.code(),
                condition_index: found.condition_index,
                description: Cow::Owned(found.reason.description(found.condition_index)),
            },
            variant: found.variant.as_deref().filter(|_| found.enabled),
        },
        Err(error) => Details {
            enabled: false,
            failed: Some(true),
            key: &flag.key,
            metadata: metadata(None),
            reason: Why {
                code: error.code(),
                condition_index: None,
                description: Cow::Borrowed(error.description()),
            },
            variant: None,
        },
    }
}

/// An answer's bytes, holding their share of the budget until the connection lets go of them.
struct HeldBytes {
    bytes: Vec<u8>,
    _held: Held,
}

impl AsRef<[u8]> for HeldBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// What `build` makes, held in `budget` until its last copy is dropped: `estimate` bytes are held before it runs,
/// so a crowd can't build past the budget, and the rest after.
fn held_bytes(
    budget: &budget::Budget,
    estimate: usize,
    build: impl FnOnce() -> Vec<u8>,
) -> Result<Bytes, budget::Spent> {
    let mut held = budget.share();
    held.take(estimate)?;
    let bytes = build();
    held.take(bytes.len().saturating_sub(estimate))?;
    Ok(Bytes::from_owner(HeldBytes { bytes, _held: held }))
}

/// [`held_bytes`] as the answer, or `refused` past the budget.
pub(crate) fn answer_built(
    state: &AppState,
    estimate: usize,
    content_type: &'static str,
    refused: fn() -> Response,
    build: impl FnOnce() -> Vec<u8>,
) -> Response {
    match held_bytes(&state.in_flight, estimate, build) {
        Ok(body) => ([(header::CONTENT_TYPE, content_type)], Body::from(body)).into_response(),
        Err(budget::Spent) => refused(),
    }
}

/// A JSON answer held in the budget until it is sent; past the budget, the 504 the SDKs retry.
fn respond(state: &AppState, bytes: Vec<u8>) -> Response {
    answer_built(state, 0, "application/json", retry, || bytes)
}

/// The answer when no turn came: PostHog's 504, which the SDKs retry.
fn pool_busy(busy: Busy) -> Response {
    tracing::warn!(
        waited_ms = busy.waited.as_millis() as u64,
        "no evaluation turn came"
    );
    (StatusCode::GATEWAY_TIMEOUT, busy.to_string()).into_response()
}

/// The answer when the budget is spent: 504, the status the SDKs retry for flags (they don't retry 503).
pub fn retry() -> Response {
    let mut response =
        (StatusCode::GATEWAY_TIMEOUT, "transient error, please retry").into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// Whether the body is small and uncompressed, so decoding it on the request's task costs little.
fn light(headers: &HeaderMap, compression: Option<&str>, body: &[u8]) -> bool {
    body.len() <= INLINE_BYTES
        && !headers.contains_key(header::CONTENT_ENCODING)
        && compression.is_none_or(|compression| compression.eq_ignore_ascii_case("base64"))
        && !decode::is_gzip(body)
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
    let has_flags = has_feature_flags(&state, project.id).await;
    let estimate = surveys
        .as_deref()
        .map_or(0, |running| running.json.get().len());
    let script = file != "config";
    let content_type = if script {
        "application/javascript"
    } else {
        "application/json"
    };
    let mut response = answer_built(&state, estimate, content_type, budget::busy, || {
        let config = crate::surveys::public::with_surveys(
            remote_config(Some(&project), has_flags),
            surveys.as_deref(),
        );
        if !script {
            return config.into_bytes();
        }
        // `token` is only letters, digits, `_` and `-` (checked above), so it is safe inside the quotes.
        format!(
            "(function() {{\n  window._POSTHOG_REMOTE_CONFIG = window._POSTHOG_REMOTE_CONFIG || {{}};\n  window._POSTHOG_REMOTE_CONFIG['{token}'] = {{\n    config: {config},\n    siteApps: []\n  }}\n}})();"
        )
        .into_bytes()
    });
    if !response.status().is_success() {
        return response;
    }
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

/// Reads a flags request body (JSON or text, maybe gzipped or base64, or a form with base64 `data`), holding
/// in `held` its text and the size of its parsed tree, counted before the tree is built.
fn decode_request(
    headers: &HeaderMap,
    compression: Option<&str>,
    body: &[u8],
    mut held: Held,
) -> Result<(Map<String, Value>, Held), DecodeError> {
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
            let text = decode::json_body(body, encoding, MAX_DECODED_BYTES, &mut held)?;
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
    let tree = size::parsed(&text).map_err(|error| invalid(&format!("invalid JSON: {error}")))?;
    held.take(tree).map_err(|_| DecodeError::Busy)?;
    match serde_json::from_str(&text) {
        Ok(Value::Object(request)) => Ok((request, held)),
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
    fn an_answer_holds_its_bytes_in_the_budget_until_the_last_copy_is_dropped() {
        let budget = budget::Budget::new(10);
        let body = held_bytes(&budget, 0, || vec![b'x'; 8]).unwrap();
        assert!(held_bytes(&budget, 0, || vec![b'y'; 3]).is_err());
        assert!(
            held_bytes(&budget, 3, || unreachable!("built past the budget")).is_err(),
            "the estimate is held before the answer is built"
        );
        let copy = body.clone();
        drop(body);
        let mut other = budget.share();
        assert_eq!(other.take(3), Err(budget::Spent));
        drop(copy);
        assert_eq!(other.take(3), Ok(()));
    }

    #[test]
    fn every_shape_writes_payloads_as_stored_and_keys_in_order() {
        use crate::flags::model::Flag;
        let flag = |id: i64, key: &str, filters: Value| Flag {
            id,
            key: key.into(),
            version: 2,
            active: true,
            filters: Flag::compile(serde_json::from_value(filters).unwrap()),
            ensure_experience_continuity: false,
            evaluation_runtime: None,
            bucketing_identifier: None,
            evaluation_contexts: Vec::new(),
            creation_context: None,
        };
        let snapshot = Arc::new(Snapshot::build(vec![
            flag(
                1,
                "zeta",
                json!({"groups": [{"rollout_percentage": 100}], "payloads": {"true": {"b": 1, "a": [2]}}}),
            ),
            flag(2, "alpha", json!({"groups": [{"rollout_percentage": 0}]})),
            flag(
                3,
                "mid",
                json!({"groups": [{"rollout_percentage": 100}], "payloads": {"true": "plain"}}),
            ),
        ]));
        let ctx = Context::new(
            "ann".into(),
            Properties::new(),
            HashMap::new(),
            HashMap::new(),
            chrono::Utc::now(),
        );
        let evaluation = Matcher::new(snapshot, ctx, &RequestFilter::default()).evaluate();
        let answered: Vec<Answered> = evaluation.iter().collect();
        let shaped = |shape| {
            let bytes = encode(shape, &answered, false, None, None);
            let mut body: Value = serde_json::from_slice(&bytes).unwrap();
            let body = body.as_object_mut().unwrap();
            assert!(body.remove("requestId").is_some() && body.remove("evaluatedAt").is_some());
            (
                String::from_utf8(bytes).unwrap(),
                Value::Object(body.clone()),
            )
        };
        let (text, legacy) = shaped(Shape::Legacy);
        assert!(text.contains(r#""zeta":"{\"a\":[2],\"b\":1}""#), "{text}");
        assert_eq!(
            legacy,
            json!({"errorsWhileComputingFlags": false,
                "featureFlags": {"alpha": false, "mid": true, "zeta": true},
                "featureFlagPayloads": {"mid": "plain", "zeta": "{\"a\":[2],\"b\":1}"}})
        );
        let (text, v2) = shaped(Shape::V2);
        let keys: Vec<&str> = v2["flags"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["alpha", "mid", "zeta"]);
        assert!(text.find("\"alpha\"").unwrap() < text.find("\"zeta\"").unwrap());
        assert_eq!(
            v2["flags"]["mid"]["metadata"],
            json!({"description": null, "has_experiment": false, "id": 3, "payload": "plain", "version": 2})
        );
        assert_eq!(v2["flags"]["alpha"]["metadata"]["payload"], Value::Null);
        assert_eq!(
            v2["flags"]["alpha"]["reason"]["code"],
            "out_of_rollout_bound"
        );
        assert!(v2["flags"]["alpha"].get("failed").is_none());
        let (_, keys) = shaped(Shape::DecideKeys);
        assert_eq!(
            keys["featureFlags"],
            json!(["zeta", "mid"]),
            "evaluation order"
        );
        let (_, enabled) = shaped(Shape::DecideEnabled);
        assert_eq!(enabled["featureFlags"], json!({"mid": true, "zeta": true}));
    }

    #[test]
    fn v2_body_without_config() {
        let body: Value =
            serde_json::from_slice(&encode(Shape::V2, &[], false, None, None)).unwrap();
        assert_eq!(body["flags"], json!({}));
        assert_eq!(body["errorsWhileComputingFlags"], json!(false));
        assert!(body.get("hasFeatureFlags").is_none());
    }
}
