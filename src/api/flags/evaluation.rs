//! The flags API that evaluates flags (docs/compat/flags.md §3.2), adapted from PostHog's `api/feature_flag.py`
//! (MIT), see THIRD_PARTY_NOTICES.md: `evaluation_reasons`, `my_flags` and `test_evaluation`. Each evaluates
//! through `/flags`'s pipeline, in the same turns, work bound and budget.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{find, object, refused, text};
use crate::api::rows::Binds;
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::flags::eval::{ConditionAnalysis, EvalError, Match, Matcher};
use crate::flags::gate::Busy;
use crate::flags::model::enrollment_key;
use crate::flags::size;
use crate::flags::snapshot::Snapshot;
use crate::flags::store::{self, SURVEYS, SnapshotError};
use crate::flags::validate::Invalid;
use crate::http::AppState;
use crate::intake::budget::{self, Held};
use crate::intake::flags::{Ask, answer_built, evaluate_for};
use crate::models::{FeatureFlag, Project};
use toasty::stmt::Type;

/// Bytes of the query string `evaluation_reasons` and `my_flags` read; a longer one is refused with 400.
/// Under the 65,534 bytes a URI may have, so the bound is reachable.
pub const MAX_QUERY_BYTES: usize = 32 * 1024;
/// Bytes of a `test_evaluation` body; a longer one is refused with 400.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Characters of a `distinct_id`, as intake stores them.
pub const MAX_DISTINCT_ID_CHARS: usize = 200;

const UNAVAILABLE: &str =
    "Feature flag evaluation service is temporarily unavailable. Please try again.";

/// PostHog's answer when its flags service can't evaluate: 503, retried after a second.
fn evaluation_unavailable() -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": UNAVAILABLE })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

fn busy(busy: Busy) -> Response {
    tracing::warn!(
        waited_ms = busy.waited.as_millis() as u64,
        "no evaluation turn came for an API request"
    );
    evaluation_unavailable()
}

async fn snapshot(state: &AppState, project: &Project) -> Result<Arc<Snapshot>, Response> {
    match state.flags.get(project.id).await {
        Ok(snapshot) => Ok(snapshot),
        Err(SnapshotError::Busy(waited)) => Err(busy(waited)),
        Err(SnapshotError::Database(error)) => Err(unavailable(error)),
    }
}

/// A JSON answer held in intake's budget until it is sent; past the budget, intake's 503.
fn answer(state: &AppState, value: &impl Serialize) -> Response {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    answer_built(state, 0, "application/json", budget::busy, || bytes)
}

/// The query string's values by name, in order, after its bound.
fn query_values(query: Option<&str>) -> Result<HashMap<String, Vec<String>>, Invalid> {
    let query = query.unwrap_or_default();
    if query.len() > MAX_QUERY_BYTES {
        return Err(Invalid::new(
            None,
            "max_length",
            format!("The query string may be at most {MAX_QUERY_BYTES} bytes."),
        ));
    }
    let mut values: HashMap<String, Vec<String>> = HashMap::new();
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        values
            .entry(key.into_owned())
            .or_default()
            .push(value.into_owned());
    }
    Ok(values)
}

/// `groups` as PostHog's `GroupsJSONField` reads it: JSON object text, empty for none.
fn groups_text(text: Option<&str>) -> Result<Map<String, Value>, Invalid> {
    let text = text.unwrap_or_default();
    if text.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(groups)) => Ok(groups),
        Ok(_) => Err(Invalid::new(
            Some("groups"),
            "invalid",
            "groups must be a JSON object",
        )),
        Err(_) => Err(Invalid::new(
            Some("groups"),
            "invalid",
            "Invalid JSON in groups parameter",
        )),
    }
}

/// `flag_keys` as PostHog's `FlagKeysField` reads it: repeated values, or one JSON array; empty is none.
fn flag_keys(values: Option<&Vec<String>>) -> Result<Option<Vec<String>>, Invalid> {
    let invalid = |detail: &str| Invalid::new(Some("flag_keys"), "invalid", detail);
    let Some(values) = values else {
        return Ok(None);
    };
    let keys: Vec<String> = match values.as_slice() {
        [single] if single.trim().starts_with('[') => {
            let parsed: Value = serde_json::from_str(single.trim())
                .map_err(|_| invalid("Invalid JSON in flag_keys parameter"))?;
            let Value::Array(items) = parsed else {
                return Err(invalid("flag_keys must be a JSON array"));
            };
            items
                .into_iter()
                .map(|item| match item {
                    Value::String(text) => Ok(text),
                    Value::Number(number) => Ok(number.to_string()),
                    _ => Err(invalid("Not a valid string.")),
                })
                .collect::<Result<_, _>>()?
        }
        values => values.to_vec(),
    };
    if keys.iter().any(String::is_empty) {
        return Err(Invalid::new(
            Some("flag_keys"),
            "blank",
            "This field may not be blank.",
        ));
    }
    Ok((!keys.is_empty()).then_some(keys))
}

fn distinct_id_bound(distinct_id: &str) -> Result<(), Invalid> {
    if distinct_id.is_empty() {
        return Err(Invalid::new(
            Some("distinct_id"),
            "blank",
            "This field may not be blank.",
        ));
    }
    if distinct_id.chars().count() > MAX_DISTINCT_ID_CHARS {
        return Err(Invalid::new(
            Some("distinct_id"),
            "max_length",
            format!("Ensure this field has no more than {MAX_DISTINCT_ID_CHARS} characters."),
        ));
    }
    Ok(())
}

/// Holds `bytes` of the request and the parsed size of `groups` in intake's budget; `None` past it.
fn hold(state: &AppState, bytes: usize, groups: &Map<String, Value>) -> Option<Held> {
    let mut held = state.in_flight.share();
    let tree = size::heap(&Value::Object(groups.clone()));
    held.take(bytes.saturating_mul(2).saturating_add(tree))
        .ok()?;
    Some(held)
}

/// A flag's value as PostHog's API reads a `/flags` answer: its variant when enabled with one, else whether
/// it is enabled; `false` when it failed.
fn value(result: &Result<Match, EvalError>) -> Value {
    match result {
        Ok(Match {
            enabled: true,
            variant: Some(variant),
            ..
        }) => Value::String(variant.clone()),
        Ok(found) => Value::Bool(found.enabled),
        Err(_) => Value::Bool(false),
    }
}

/// The values of the matcher's evaluation by flag key.
fn values_by_key(matcher: Matcher) -> HashMap<String, Value> {
    let evaluation = matcher.evaluate();
    evaluation
        .iter()
        .map(|(flag, result)| (flag.key.clone(), value(result)))
        .collect()
}

/// `GET feature_flags/evaluation_reasons/?distinct_id=&groups=&flag_keys=`: each evaluated flag's value and
/// reason, every runtime, and inactive flags as `disabled`.
pub(super) async fn evaluation_reasons(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let values = match query_values(query.as_deref()) {
        Ok(values) => values,
        Err(invalid) => return refused(invalid),
    };
    let last = |name: &str| {
        values
            .get(name)
            .and_then(|all| all.last())
            .map(String::as_str)
    };
    let Some(distinct_id) = last("distinct_id") else {
        return refused(Invalid::new(
            Some("distinct_id"),
            "required",
            "This field is required.",
        ));
    };
    let parsed = distinct_id_bound(distinct_id).and_then(|()| {
        Ok((
            groups_text(last("groups"))?,
            flag_keys(values.get("flag_keys"))?,
        ))
    });
    let (groups, keys) = match parsed {
        Ok(parsed) => parsed,
        Err(invalid) => return refused(invalid),
    };
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Some(held) = hold(&state, query.as_deref().map_or(0, str::len), &groups) else {
        return budget::busy();
    };
    let snapshot = match snapshot(&state, &project).await {
        Ok(snapshot) => snapshot,
        Err(response) => return response,
    };
    let rows = Binds::new(project.id)
        .query(
            &state.db,
            "SELECT key FROM feature_flags WHERE project_id = ?1 AND deleted = 0 AND active = 0",
            &[Type::String],
        )
        .await;
    let disabled: Vec<String> = match rows {
        Ok(rows) => rows.iter().map(|row| row.text(0)).collect(),
        Err(error) => return unavailable(error),
    };
    let ask = Ask {
        distinct_id: distinct_id.to_owned(),
        groups,
        flag_keys: keys.clone(),
        person: None,
    };
    let evaluated = evaluate_for(&state, project.id, snapshot, ask, move |matcher| {
        let evaluation = matcher.evaluate();
        drop(held);
        evaluation
            .iter()
            .map(|(flag, result)| {
                let (code, condition_index, description) = match result {
                    Ok(found) => (
                        found.reason.code(),
                        found.condition_index,
                        found.reason.description(found.condition_index),
                    ),
                    Err(error) => (error.code(), None, error.description().to_owned()),
                };
                let reason = json!({
                    "value": value(result),
                    "evaluation": {
                        "reason": code,
                        "condition_index": condition_index,
                        "description": description,
                    },
                });
                (flag.key.clone(), reason)
            })
            .collect::<Map<String, Value>>()
    })
    .await;
    let mut reasons = match evaluated {
        Ok(reasons) => reasons,
        Err(waited) => return busy(waited),
    };
    let wanted: Option<HashSet<&String>> = keys.as_ref().map(|keys| keys.iter().collect());
    for key in disabled {
        if wanted.as_ref().is_none_or(|wanted| wanted.contains(&key)) {
            reasons.insert(
                key,
                json!({"value": false, "evaluation": {"reason": "disabled", "condition_index": null}}),
            );
        }
    }
    answer(&state, &reasons)
}

/// `GET feature_flags/my_flags/?flag_keys=&groups=`: every flag but survey flags, newest first, with its value
/// for the signed-in user (their id is their distinct id).
pub(super) async fn my_flags(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let values = match query_values(query.as_deref()) {
        Ok(values) => values,
        Err(invalid) => return refused(invalid),
    };
    let last = |name: &str| {
        values
            .get(name)
            .and_then(|all| all.last())
            .map(String::as_str)
    };
    let parsed = groups_text(last("groups"))
        .and_then(|groups| Ok((groups, flag_keys(values.get("flag_keys"))?)));
    let (groups, keys) = match parsed {
        Ok(parsed) => parsed,
        Err(invalid) => return refused(invalid),
    };
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let mut flags = match store::live(&mut db, project.id).await {
        Ok(flags) => flags,
        Err(error) => return unavailable(error),
    };
    flags.retain(|flag| {
        flag.creation_context.as_deref() != Some(SURVEYS)
            && keys.as_ref().is_none_or(|keys| keys.contains(&flag.key))
    });
    if flags.is_empty() {
        return answer(&state, &json!([]));
    }
    flags.sort_by_key(|flag| std::cmp::Reverse((flag.created_at_ms, flag.id)));
    let Some(held) = hold(&state, query.as_deref().map_or(0, str::len), &groups) else {
        return budget::busy();
    };
    let snapshot = match snapshot(&state, &project).await {
        Ok(snapshot) => snapshot,
        Err(response) => return response,
    };
    let ask = Ask {
        distinct_id: user.id.to_string(),
        groups,
        flag_keys: keys,
        person: None,
    };
    let evaluated = evaluate_for(&state, project.id, snapshot, ask, move |matcher| {
        let found = values_by_key(matcher);
        drop(held);
        found
    })
    .await;
    let found = match evaluated {
        Ok(found) => found,
        Err(waited) => return busy(waited),
    };
    let listed: Vec<Value> = flags
        .iter()
        .map(|flag| {
            json!({
                "feature_flag": store::minimal_json(flag, project.number),
                "value": found.get(&flag.key).cloned().unwrap_or(Value::Bool(false)),
            })
        })
        .collect();
    answer(&state, &listed)
}

/// The person a test evaluates: its stored properties and the distinct id it is bucketed by.
struct Tested {
    properties: Map<String, Value>,
    distinct_id: String,
    /// Whether the caller sent that distinct id, so the answer may say it.
    echoed: bool,
}

/// `POST feature_flags/<id>/test_evaluation/` with `{distinct_id | person_id, groups?}`: how the flag evaluates
/// for that person now, condition by condition. Oxtrail keeps no flag history, so `timestamp` is refused.
pub(super) async fn test_evaluation(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, flag)): Path<(String, String)>,
    uri: Uri,
    body: Bytes,
) -> Response {
    if body.len() > MAX_BODY_BYTES {
        return refused(Invalid::new(
            None,
            "max_length",
            format!("The request body may be at most {MAX_BODY_BYTES} bytes."),
        ));
    }
    let parsed: Value = if body.is_empty() {
        Value::Object(Map::new())
    } else {
        match serde_json::from_slice(&body) {
            Ok(parsed) => parsed,
            Err(error) => {
                return refused(Invalid::new(
                    None,
                    "parse_error",
                    format!("JSON parse error - {error}"),
                ));
            }
        }
    };
    let request = match test_request(&parsed) {
        Ok(request) => request,
        Err(invalid) => return refused(invalid),
    };
    if request.timestamp {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Could not reconstruct flag at timestamp due to incomplete history."
            })),
        )
            .into_response();
    }
    let (project, flag) = match find(&state, &project, &flag, &uri).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let tested = match tested(&state, &project, &request).await {
        Ok(tested) => tested,
        Err(response) => return response,
    };
    let Some(mut held) = hold(&state, body.len(), &request.groups) else {
        return budget::busy();
    };
    if held
        .take(size::heap(&Value::Object(tested.properties.clone())))
        .is_err()
    {
        return budget::busy();
    }
    let snapshot = match snapshot(&state, &project).await {
        Ok(snapshot) => snapshot,
        Err(response) => return response,
    };
    let shown_properties = person_properties(&flag, &tested.properties);
    let ask = Ask {
        distinct_id: tested.distinct_id.clone(),
        groups: request.groups,
        flag_keys: Some(vec![flag.key.clone()]),
        person: Some(tested.properties),
    };
    let key = flag.key.clone();
    let evaluated = evaluate_for(&state, project.id, snapshot, ask, move |matcher| {
        let (evaluation, conditions) = matcher.explain(&key);
        drop(held);
        let result = evaluation
            .iter()
            .find(|(flag, _)| flag.key == key)
            .map(|(_, result)| result.clone());
        (result, conditions)
    })
    .await;
    let (result, conditions) = match evaluated {
        Ok(evaluated) => evaluated,
        Err(waited) => return busy(waited),
    };
    let answer_json = test_answer(
        &flag.key,
        result.as_ref(),
        conditions.unwrap_or_default(),
        shown_properties,
        tested.echoed.then_some(tested.distinct_id),
    );
    answer(&state, &answer_json)
}

struct TestRequest {
    distinct_id: Option<String>,
    person_id: Option<String>,
    groups: Map<String, Value>,
    /// Whether the caller asked for a past evaluation, which Oxtrail can't reconstruct.
    timestamp: bool,
}

/// The body as PostHog's `FeatureFlagTestEvaluationRequestSerializer` validates it.
fn test_request(body: &Value) -> Result<TestRequest, Invalid> {
    let body = object(body)?;
    let identifier = |attr: &str| -> Result<Option<String>, Invalid> {
        match text(body, attr)? {
            Some(value) if value.is_empty() => Err(Invalid::new(
                Some(attr),
                "blank",
                "This field may not be blank.",
            )),
            value => Ok(value),
        }
    };
    let distinct_id = identifier("distinct_id")?;
    let person_id = identifier("person_id")?;
    if let Some(distinct_id) = &distinct_id {
        distinct_id_bound(distinct_id)?;
    }
    let groups = match body.get("groups") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(groups)) => groups.clone(),
        Some(_) => {
            return Err(Invalid::new(
                Some("groups"),
                "invalid",
                "groups must be a JSON object",
            ));
        }
    };
    match (&distinct_id, &person_id) {
        (None, None) => Err(Invalid::new(
            None,
            "invalid",
            "Either distinct_id or person_id must be provided",
        )),
        (Some(_), Some(_)) => Err(Invalid::new(
            None,
            "invalid",
            "Cannot provide both distinct_id and person_id",
        )),
        _ => Ok(TestRequest {
            distinct_id,
            person_id,
            groups,
            timestamp: body
                .get("timestamp")
                .is_some_and(|timestamp| !timestamp.is_null()),
        }),
    }
}

/// The person `request` names, by distinct id (none found: no properties) or by person id (none: 404).
async fn tested(
    state: &AppState,
    project: &Project,
    request: &TestRequest,
) -> Result<Tested, Response> {
    let properties = |text: String| match serde_json::from_str(&text) {
        Ok(Value::Object(properties)) => properties,
        _ => Map::new(),
    };
    if let Some(distinct_id) = &request.distinct_id {
        let mut binds = Binds::new(project.id);
        let sql = format!(
            "SELECT p.properties FROM person_distinct_ids d JOIN people p ON p.id = d.person_id \
             WHERE d.project_id = ?1 AND d.distinct_id = {}",
            binds.text(&crate::intake::normalize_distinct_id(distinct_id))
        );
        let rows = binds
            .query(&state.db, &sql, &[Type::String])
            .await
            .map_err(unavailable)?;
        return Ok(Tested {
            properties: rows
                .first()
                .map(|row| properties(row.text(0)))
                .unwrap_or_default(),
            distinct_id: distinct_id.clone(),
            echoed: true,
        });
    }
    let person_id = request.person_id.clone().unwrap_or_default();
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "detail": format!("Person not found for person_id: {person_id}") })),
        )
            .into_response()
    };
    let Ok(id) = uuid::Uuid::parse_str(&person_id) else {
        return Err(not_found());
    };
    let mut binds = Binds::new(project.id);
    let sql = format!(
        "SELECT p.properties, MIN(d.distinct_id) FROM people p \
         JOIN person_distinct_ids d ON d.project_id = p.project_id AND d.person_id = p.id \
         WHERE p.project_id = ?1 AND p.id = {} GROUP BY p.id",
        binds.uuid(id)
    );
    let rows = binds
        .query(&state.db, &sql, &[Type::String, Type::String])
        .await
        .map_err(unavailable)?;
    let Some(row) = rows.first() else {
        return Err(not_found());
    };
    Ok(Tested {
        properties: properties(row.text(0)),
        distinct_id: row.text(1),
        echoed: false,
    })
}

/// The stored properties the flag's filters read, as PostHog's `_filter_person_properties_for_flag` picks them.
fn person_properties(flag: &FeatureFlag, properties: &Map<String, Value>) -> Map<String, Value> {
    let filters = store::filters(flag);
    let mut keys: HashSet<String> = HashSet::new();
    if filters
        .get("feature_enrollment")
        .is_some_and(|enrollment| enrollment.as_bool() == Some(true))
    {
        keys.insert(enrollment_key(&flag.key));
    }
    let person_keys = |list: Option<&Value>| -> Vec<String> {
        list.and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|property| property.get("type").and_then(Value::as_str) == Some("person"))
            .filter_map(|property| property.get("key").and_then(Value::as_str))
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .collect()
    };
    for condition in filters
        .get("groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        keys.extend(person_keys(condition.get("properties")));
    }
    keys.extend(person_keys(filters.get("multivariate").and_then(
        |multivariate| multivariate.get("override_property_values"),
    )));
    properties
        .iter()
        .filter(|(key, _)| keys.contains(*key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// PostHog's `FeatureFlagTestEvaluationResponseSerializer`; a flag that wasn't evaluated is `flag_not_found`.
fn test_answer(
    key: &str,
    result: Option<&Result<Match, EvalError>>,
    conditions: Vec<ConditionAnalysis>,
    person_properties: Map<String, Value>,
    evaluation_distinct_id: Option<String>,
) -> Value {
    let (result, reason, description, condition_index, payload) = match result {
        None => (
            Value::Bool(false),
            "flag_not_found",
            None,
            None,
            Value::Null,
        ),
        Some(Err(error)) => (
            Value::Bool(false),
            error.code(),
            Some(error.description().to_owned()),
            None,
            Value::Null,
        ),
        Some(Ok(found)) => {
            let payload = found
                .payload
                .as_ref()
                .filter(|_| found.enabled)
                .and_then(|payload| serde_json::from_str(payload.json()).ok())
                .unwrap_or(Value::Null);
            (
                value(&Ok(found.clone())),
                found.reason.code(),
                Some(found.reason.description(found.condition_index)),
                found.condition_index,
                payload,
            )
        }
    };
    json!({
        "flag_key": key,
        "result": result,
        "reason": reason,
        "reason_description": description,
        "condition_index": condition_index,
        "payload": payload,
        "person_properties": person_properties,
        "evaluation_distinct_id": evaluation_distinct_id,
        "conditions": conditions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_keys_are_read_as_repeated_values_or_one_json_array() {
        let list = |values: &[&str]| values.iter().map(|value| (*value).to_owned()).collect();
        assert_eq!(flag_keys(None).unwrap(), None);
        assert_eq!(
            flag_keys(Some(&list(&["a", "b"]))).unwrap(),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
        assert_eq!(
            flag_keys(Some(&list(&[r#"["a", 2]"#]))).unwrap(),
            Some(vec!["a".to_owned(), "2".to_owned()])
        );
        assert_eq!(
            flag_keys(Some(&list(&["[a"]))).unwrap_err().detail,
            "Invalid JSON in flag_keys parameter"
        );
        assert_eq!(
            flag_keys(Some(&list(&[r#"{"a": 1}"#]))).unwrap(),
            Some(vec![r#"{"a": 1}"#.to_owned()])
        );
        assert_eq!(flag_keys(Some(&list(&["[]"]))).unwrap(), None);
    }

    #[test]
    fn groups_must_be_a_json_object() {
        assert!(groups_text(None).unwrap().is_empty());
        assert_eq!(
            groups_text(Some("[1]")).unwrap_err().detail,
            "groups must be a JSON object"
        );
        assert_eq!(
            groups_text(Some("{")).unwrap_err().detail,
            "Invalid JSON in groups parameter"
        );
    }
}
