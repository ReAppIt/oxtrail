//! PostHog's feature flags API (docs/compat/flags.md §3), adapted from its `api/feature_flag.py` and
//! `posthog/api/tagged_item.py` (MIT), see THIRD_PARTY_NOTICES.md: list, create, read and change flags, the
//! lifecycle and rollout actions, dependent flags, an empty activity log and the bulk endpoints.

use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::insights::{user_basic, users};
use super::rows::iso;
use super::{find_project, not_served, unavailable};
use crate::auth::CurrentUser;
use crate::flags::store::{self, Change, Deletion, Error, NewFlag, SURVEYS};
use crate::flags::validate::{self, Invalid, Rules};
use crate::http::AppState;
use crate::models::{FeatureFlag, Project, User};

mod evaluation;
mod remote;
mod usage;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1_000;
/// `search` in characters, as PostHog bounds it.
const MAX_SEARCH_CHARS: usize = 200;
/// Ids one `bulk_keys` or `bulk_delete` request names.
pub const MAX_BULK_IDS: usize = 2_000;
/// Ids, tags, and ids times distinct tags of one `bulk_update_tags` request (PostHog's bounds).
pub const MAX_BULK_TAG_IDS: usize = 500;
pub const MAX_BULK_TAGS: usize = 100;
pub const MAX_BULK_TAG_CHANGES: usize = 10_000;
/// Variants a flag needs to back an experiment, as PostHog counts them.
const EXPERIMENT_VARIANTS: std::ops::RangeInclusive<usize> = 2..=20;
/// Filters `bulk_delete` takes, as the list does.
const BULK_DELETE_FILTERS: [&str; 10] = [
    "active",
    "archived",
    "created_by_id",
    "search",
    "key",
    "type",
    "evaluation_runtime",
    "excluded_properties",
    "tags",
    "excluded_tags",
];

pub fn routes() -> Router<AppState> {
    let base = "/api/projects/{project}/feature_flags";
    Router::new()
        .route(&format!("{base}/"), get(list).post(create))
        .route(&format!("{base}/activity/"), get(activity))
        .route(&format!("{base}/bulk_keys/"), post(bulk_keys))
        .route(&format!("{base}/bulk_delete/"), post(bulk_delete))
        .route(&format!("{base}/bulk_update_tags/"), post(bulk_update_tags))
        .route(
            &format!("{base}/evaluation_reasons/"),
            get(evaluation::evaluation_reasons),
        )
        .route(&format!("{base}/my_flags/"), get(evaluation::my_flags))
        .route(
            &format!("{base}/{{flag}}/"),
            get(read)
                .patch(change)
                .put(change)
                .delete(refuse_delete)
                .post(collection_action),
        )
        .route(&format!("{base}/{{flag}}/enable/"), post(enable))
        .route(&format!("{base}/{{flag}}/disable/"), post(disable))
        .route(&format!("{base}/{{flag}}/archive/"), post(archive))
        .route(&format!("{base}/{{flag}}/unarchive/"), post(unarchive))
        .route(
            &format!("{base}/{{flag}}/set_release_condition_rollout/"),
            post(set_release_condition_rollout),
        )
        .route(
            &format!("{base}/{{flag}}/roll_out_to_everyone/"),
            post(roll_out_to_everyone),
        )
        .route(
            &format!("{base}/{{flag}}/dependent_flags/"),
            get(dependent_flags),
        )
        .route(&format!("{base}/{{flag}}/activity/"), get(flag_activity))
        .route(&format!("{base}/{{flag}}/status/"), get(usage::flag_status))
        .route(&format!("{base}/{{flag}}/usage/"), get(usage::usage))
        .route(
            &format!("{base}/{{flag}}/remote_config/"),
            any(remote::remote_config),
        )
        .route(
            &format!("{base}/{{flag}}/test_evaluation/"),
            post(evaluation::test_evaluation),
        )
}

/// `POST feature_flags/<word>/` is an action Oxtrail doesn't serve yet, such as `user_blast_radius`.
async fn collection_action(uri: Uri) -> Response {
    let path = uri.path();
    let word = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if word.bytes().all(|byte| byte.is_ascii_digit()) {
        StatusCode::METHOD_NOT_ALLOWED.into_response()
    } else {
        not_served(path)
    }
}

/// PostHog soft-deletes by `PATCH {"deleted": true}` and refuses `DELETE` with an empty 405.
async fn refuse_delete() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

fn refused(invalid: Invalid) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "type": "validation_error",
            "code": invalid.code,
            "detail": invalid.detail,
            "attr": invalid.attr,
        })),
    )
        .into_response()
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "type": "invalid_request", "code": "not_found", "detail": "Not found.", "attr": null })),
    )
        .into_response()
}

fn conflict(detail: String) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({ "type": "invalid_request", "code": "conflict", "detail": detail, "attr": null })),
    )
        .into_response()
}

fn failed(error: Error) -> Response {
    match error {
        Error::Invalid(invalid) => refused(invalid),
        Error::NotFound => not_found(),
        Error::Database(error) => unavailable(error),
    }
}

/// PostHog's answer to a lifecycle or rollout action on a soft-deleted flag.
fn deleted_flag(restore_hint: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "success": false,
            "error": format!("This feature flag has been deleted. Restore it before {restore_hint}."),
        })),
    )
        .into_response()
}

fn version_conflict(sent: i64, current: i64) -> Response {
    conflict(format!(
        "This feature flag has changed since version {sent}; it is now at version {current}. Nothing was written. \
         Read the flag again and decide the change against its current definition."
    ))
}

/// A flag in the shape of PostHog's `FeatureFlagSerializer`, with its latest call from the `flag_calls` rollup.
fn flag_json(
    flag: &FeatureFlag,
    users: &HashMap<Uuid, User>,
    last_called_ms: Option<i64>,
    now_ms: i64,
) -> Value {
    let filters = store::filters(flag);
    let status = crate::flags::status::check(flag, &filters, last_called_ms, now_ms).status;
    let variants = validate::variant_keys(&filters).count();
    json!({
        "id": flag.id,
        "name": flag.name,
        "key": flag.key,
        "filters": filters,
        "deleted": flag.deleted,
        "active": flag.active,
        "archived": flag.archived,
        "created_by": user_basic(users, flag.created_by),
        "created_at": iso(flag.created_at_ms),
        "updated_at": iso(flag.updated_at_ms),
        "version": flag.version,
        "last_modified_by": user_basic(users, flag.last_modified_by),
        "ensure_experience_continuity": flag.ensure_experience_continuity,
        "experiment_set": [],
        "experiment_set_metadata": [],
        "surveys": [],
        "features": [],
        "can_edit": true,
        "tags": store::tags(flag),
        "evaluation_contexts": store::evaluation_contexts(flag),
        "usage_dashboard": null,
        "analytics_dashboards": [],
        "has_enriched_analytics": false,
        "user_access_level": "editor",
        "is_remote_configuration": flag.is_remote_configuration,
        "has_encrypted_payloads": false,
        "status": status.name(),
        "evaluation_runtime": flag.evaluation_runtime,
        "bucketing_identifier": flag.bucketing_identifier,
        "last_called_at": last_called_ms.map(iso),
        "is_used_in_replay_settings": false,
        "is_eligible_for_experiment": EXPERIMENT_VARIANTS.contains(&variants),
    })
}

async fn respond(state: &AppState, flag: &FeatureFlag, status: StatusCode) -> Response {
    let last = match usage::last_call(state, flag.project_id, &flag.key).await {
        Ok(last) => last,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    match users(&mut db).await {
        Ok(users) => {
            let json = flag_json(flag, &users, last, crate::clock::now_ms());
            (status, Json(json)).into_response()
        }
        Err(error) => unavailable(error),
    }
}

/// Runs `work` in one write transaction and drops the project's snapshot once the commit returns, whatever it
/// returns: a commit that fails may still have landed.
async fn write<T, F>(state: &AppState, project: Uuid, work: F) -> Result<T, Response>
where
    F: AsyncFnOnce(&mut toasty::Transaction<'_>) -> Result<T, Response>,
{
    let mut db = state.db.clone();
    let mut tx = db.transaction().await.map_err(unavailable)?;
    let done = work(&mut tx).await?;
    let committed = tx.commit().await;
    state.flags.forget(project);
    committed.map_err(unavailable)?;
    Ok(done)
}

/// A query string as PostHog's `request.GET.dict()` reads it: the last value of each name.
fn params(query: Option<&str>) -> HashMap<String, Value> {
    query
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .map(|(key, value)| (key.into_owned(), Value::String(value.into_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// DRF's reading of a boolean: `true`, and the strings it takes for true or false.
fn truthy(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::Number(number) => match number.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        Value::String(text) => match text.as_str() {
            "t" | "T" | "y" | "Y" | "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on"
            | "On" | "ON" | "1" => Some(true),
            "f" | "F" | "n" | "N" | "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off"
            | "Off" | "OFF" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn boolean(body: &Map<String, Value>, attr: &str) -> Result<Option<bool>, Invalid> {
    match body.get(attr) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => truthy(value)
            .map(Some)
            .ok_or_else(|| Invalid::new(Some(attr), "invalid", "Must be a valid boolean.")),
    }
}

fn text(body: &Map<String, Value>, attr: &str) -> Result<Option<String>, Invalid> {
    match body.get(attr) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(Value::Number(number)) => Ok(Some(number.to_string())),
        Some(_) => Err(Invalid::new(Some(attr), "invalid", "Not a valid string.")),
    }
}

fn integer(body: &Map<String, Value>, attr: &str) -> Result<Option<i64>, Invalid> {
    match body.get(attr) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_i64() {
            Some(number) if number >= 0 => Ok(Some(number)),
            Some(_) => Err(Invalid::new(
                Some(attr),
                "min_value",
                "Ensure this value is greater than or equal to 0.",
            )),
            None => Err(Invalid::new(
                Some(attr),
                "invalid",
                "A valid integer is required.",
            )),
        },
    }
}

fn required(attr: &str) -> Invalid {
    Invalid::new(Some(attr), "required", "This field is required.")
}

/// DRF's refusal of a body that isn't an object, naming its Python type.
fn object(body: &Value) -> Result<&Map<String, Value>, Invalid> {
    body.as_object().ok_or_else(|| {
        let kind = match body {
            Value::Array(_) => "list",
            Value::String(_) => "str",
            Value::Bool(_) => "bool",
            Value::Number(number) if number.is_f64() => "float",
            Value::Number(_) => "int",
            _ => "NoneType",
        };
        plain(format!(
            "Invalid data. Expected a dictionary, but got {kind}."
        ))
    })
}

/// Remote-config flags always serve 100%: no conditions becomes one, 0% and unset rollouts become 100%.
fn remote_config_defaults(filters: Option<&Value>) -> Value {
    let mut filters = filters.cloned().unwrap_or_else(|| json!({}));
    let Some(object) = filters.as_object_mut() else {
        return filters;
    };
    match object.get_mut("groups").and_then(Value::as_array_mut) {
        Some(groups) if !groups.is_empty() => {
            for group in groups.iter_mut().filter_map(Value::as_object_mut) {
                if matches!(group.get("rollout_percentage"), None | Some(Value::Null))
                    || group.get("rollout_percentage").and_then(Value::as_f64) == Some(0.0)
                {
                    group.insert("rollout_percentage".to_owned(), json!(100));
                }
            }
        }
        _ => {
            object.insert(
                "groups".to_owned(),
                json!([{"properties": [], "rollout_percentage": 100, "variant": null}]),
            );
        }
    }
    filters
}

/// The fields of a create or change request every write shares.
fn change_of(body: &Map<String, Value>, user: Uuid) -> Result<Change, Invalid> {
    if boolean(body, "has_encrypted_payloads")? == Some(true) {
        return Err(Invalid::new(
            Some("has_encrypted_payloads"),
            "invalid_input",
            "Oxtrail doesn't support encrypted payloads yet.",
        ));
    }
    let tags = match body.get("tags") {
        None | Some(Value::Null) => None,
        Some(value) => Some(validate::names("tags", value, validate::MAX_TAGS)?),
    };
    let evaluation_contexts = match body.get("evaluation_contexts") {
        None | Some(Value::Null) => None,
        Some(value) => Some(validate::names(
            "evaluation_contexts",
            value,
            validate::MAX_EVALUATION_CONTEXTS,
        )?),
    };
    let is_remote_configuration = boolean(body, "is_remote_configuration")?;
    let mut filters = body
        .get("filters")
        .filter(|filters| !filters.is_null())
        .cloned();
    if is_remote_configuration == Some(true) {
        filters = Some(remote_config_defaults(filters.as_ref()));
    }
    Ok(Change {
        key: text(body, "key")?,
        name: text(body, "name")?,
        filters,
        active: boolean(body, "active")?,
        archived: boolean(body, "archived")?,
        deleted: boolean(body, "deleted")?,
        ensure_experience_continuity: boolean(body, "ensure_experience_continuity")?,
        is_remote_configuration,
        evaluation_runtime: text(body, "evaluation_runtime")?,
        bucketing_identifier: text(body, "bucketing_identifier")?,
        tags,
        evaluation_contexts,
        modified_by: Some(user),
    })
}

async fn list(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let params = params(query.as_deref());
    let mut db = state.db.clone();
    let mut flags = match flags_of(&mut db, &project, &params).await {
        Ok(flags) => flags,
        Err(response) => return response,
    };
    let filter = match Filter::new(&params) {
        Ok(filter) => filter,
        Err(invalid) => return refused(invalid),
    };
    let last_calls = match usage::last_calls(&state, project.id).await {
        Ok(last_calls) => last_calls,
        Err(response) => return response,
    };
    let now_ms = crate::clock::now_ms();
    let last = |flag: &FeatureFlag| last_calls.get(&flag.key).copied();
    flags.retain(|flag| filter.keeps(flag, last(flag), now_ms));
    order(&mut flags, params.get("order").and_then(Value::as_str));
    let number = |name: &str| {
        params
            .get(name)
            .and_then(Value::as_str)
            .and_then(|text| text.parse::<usize>().ok())
    };
    let limit = number("limit").unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = number("offset").unwrap_or(0);
    let users = match users(&mut db).await {
        Ok(users) => users,
        Err(error) => return unavailable(error),
    };
    let count = flags.len();
    let results: Vec<Value> = flags
        .iter()
        .skip(offset)
        .take(limit)
        .map(|flag| flag_json(flag, &users, last(flag), now_ms))
        .collect();
    let base = format!("/api/projects/{}/feature_flags/", project.number);
    let url = |offset: Option<usize>| page_url(&base, query.as_deref(), limit, offset);
    let next = offset.saturating_add(limit);
    let previous =
        (offset > 0).then(|| url(offset.checked_sub(limit).filter(|offset| *offset > 0)));
    Json(json!({
        "count": count,
        "next": (next < count).then(|| url(Some(next))),
        "previous": previous,
        "results": results,
    }))
    .into_response()
}

/// A page link as DRF's `LimitOffsetPagination` writes it: the request's parameters in key order, with `limit`
/// and `offset` replaced; `offset` is left out on the first page.
fn page_url(base: &str, query: Option<&str>, limit: usize, offset: Option<usize>) -> String {
    let mut kept: Vec<(String, String)> =
        form_urlencoded::parse(query.unwrap_or_default().as_bytes())
            .filter(|(key, _)| key != "limit" && key != "offset")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
    kept.push(("limit".to_owned(), limit.to_string()));
    if let Some(offset) = offset {
        kept.push(("offset".to_owned(), offset.to_string()));
    }
    kept.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut encoded = form_urlencoded::Serializer::new(String::new());
    for (key, value) in &kept {
        encoded.append_pair(key, value);
    }
    format!("{base}?{}", encoded.finish())
}

/// The flags a list shows before its filters: live ones (or deleted with `deleted=true`), no survey flags, and
/// archived ones only when asked for.
async fn flags_of(
    db: &mut toasty::Db,
    project: &Project,
    params: &HashMap<String, Value>,
) -> Result<Vec<FeatureFlag>, Response> {
    let deleted = params.get("deleted").and_then(truthy).unwrap_or(false);
    let mut flags = if deleted {
        store::deleted(db, project.id).await
    } else {
        store::live(db, project.id).await
    }
    .map_err(unavailable)?;
    if let Some(ids) = params.get("ids").and_then(Value::as_str) {
        let ids: HashSet<i64> = ids
            .split(',')
            .filter_map(|id| id.trim().parse().ok())
            .collect();
        flags.retain(|flag| ids.contains(&flag.id));
        return Ok(flags);
    }
    let archived_asked = params.contains_key("archived") || deleted;
    flags.retain(|flag| {
        flag.creation_context.as_deref() != Some(SURVEYS) && (archived_asked || !flag.archived)
    });
    Ok(flags)
}

/// The list's filters, also those of `bulk_delete`.
struct Filter {
    active: Option<Option<bool>>,
    archived: Option<bool>,
    created_by: Vec<String>,
    search: Option<String>,
    key: Option<String>,
    kind: Option<String>,
    runtime: Option<String>,
    excluded_keys: Vec<String>,
    tags: Vec<String>,
    excluded_tags: Vec<String>,
}

/// A list a filter takes as a JSON array or JSON text; anything else is no list.
fn names(value: Option<&Value>) -> Vec<String> {
    let parsed;
    let value = match value {
        Some(Value::String(text)) => {
            parsed = serde_json::from_str::<Value>(text).unwrap_or(Value::Null);
            &parsed
        }
        Some(value) => value,
        None => return Vec::new(),
    };
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .collect()
}

/// Lower case without the separators PostHog's search treats as one: spaces, `-` and `_`.
fn searchable(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_whitespace() && *character != '-' && *character != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

impl Filter {
    fn new(params: &HashMap<String, Value>) -> Result<Self, Invalid> {
        let text = |name: &str| match params.get(name) {
            Some(Value::String(text)) => Some(text.trim().to_owned()),
            Some(Value::Bool(value)) => Some(value.to_string()),
            Some(Value::Number(number)) => Some(number.to_string()),
            _ => None,
        };
        let search = text("search").filter(|search| !search.is_empty());
        if let Some(search) = &search
            && search.chars().count() > MAX_SEARCH_CHARS
        {
            return Err(Invalid::new(
                None,
                "invalid_input",
                format!("Search term cannot exceed {MAX_SEARCH_CHARS} characters"),
            ));
        }
        let created_by = match params.get("created_by_id") {
            Some(Value::Array(_)) => names(params.get("created_by_id")),
            _ => text("created_by_id")
                .map(|ids| {
                    ids.split(',')
                        .map(|id| id.trim().to_owned())
                        .filter(|id| !id.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        };
        Ok(Self {
            active: params.get("active").map(|value| match value.as_str() {
                Some("STALE") => None,
                _ => Some(truthy(value).unwrap_or(false)),
            }),
            archived: params
                .get("archived")
                .map(|value| truthy(value).unwrap_or(false)),
            created_by,
            search: search.map(|search| searchable(&search)),
            key: text("key")
                .filter(|key| !key.is_empty())
                .map(|key| key.to_lowercase()),
            kind: text("type"),
            runtime: text("evaluation_runtime"),
            excluded_keys: names(params.get("excluded_properties")),
            tags: names(params.get("tags")),
            excluded_tags: names(params.get("excluded_tags")),
        })
    }

    /// Whether `flag` passes; `active=STALE` reads its latest call against `now_ms`.
    fn keeps(&self, flag: &FeatureFlag, last_called_ms: Option<i64>, now_ms: i64) -> bool {
        let tags = store::tags(flag);
        let variants = store::variant_keys(flag);
        let active = match self.active {
            None => true,
            Some(None) => crate::flags::status::stale_in_list(
                flag,
                &store::filters(flag),
                last_called_ms,
                now_ms,
            ),
            Some(Some(active)) => flag.active == active,
        };
        active
            && self
                .archived
                .is_none_or(|archived| flag.archived == archived)
            && (self.created_by.is_empty()
                || flag
                    .created_by
                    .is_some_and(|user| self.created_by.iter().any(|id| *id == user.to_string())))
            && self.search.as_ref().is_none_or(|search| {
                searchable(&flag.key).contains(search.as_str())
                    || searchable(&flag.name).contains(search.as_str())
            })
            && self
                .key
                .as_ref()
                .is_none_or(|key| flag.key.to_lowercase() == *key)
            && match self.kind.as_deref() {
                Some("boolean") => variants.is_empty(),
                Some("multivariant") => !variants.is_empty(),
                Some("experiment") => false,
                Some("remote_config") => flag.is_remote_configuration,
                _ => true,
            }
            && self
                .runtime
                .as_ref()
                .is_none_or(|runtime| flag.evaluation_runtime == *runtime)
            && !self.excluded_keys.contains(&flag.key)
            && (self.tags.is_empty() || tags.iter().any(|tag| self.tags.contains(tag)))
            && !tags.iter().any(|tag| self.excluded_tags.contains(tag))
    }
}

/// PostHog's `order` (a field, `-` for descending); newest first by default.
fn order(flags: &mut [FeatureFlag], order: Option<&str>) {
    let (descending, field) = match order {
        Some(order) => order
            .strip_prefix('-')
            .map_or((false, order), |field| (true, field)),
        None => (true, "created_at"),
    };
    match field {
        "key" => flags.sort_by(|a, b| a.key.cmp(&b.key)),
        "name" => flags.sort_by(|a, b| a.name.cmp(&b.name)),
        "updated_at" => flags.sort_by_key(|flag| (flag.updated_at_ms, flag.id)),
        "active" => flags.sort_by_key(|flag| (flag.active, flag.id)),
        _ => flags.sort_by_key(|flag| (flag.created_at_ms, flag.id)),
    }
    if descending {
        flags.reverse();
    }
}

async fn create(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let body = match object(&body) {
        Ok(body) => body,
        Err(invalid) => return refused(invalid),
    };
    let new = match new_flag(body, user.id) {
        Ok(new) => new,
        Err(invalid) => return refused(invalid),
    };
    let created = write(&state, project.id, async |tx| {
        store::create(tx, project.id, new, Rules::All)
            .await
            .map_err(failed)
    })
    .await;
    match created {
        Ok(flag) => respond(&state, &flag, StatusCode::CREATED).await,
        Err(response) => response,
    }
}

fn new_flag(body: &Map<String, Value>, user: Uuid) -> Result<NewFlag, Invalid> {
    let change = change_of(body, user)?;
    let key = change.key.ok_or_else(|| required("key"))?;
    let defaults = NewFlag::default();
    Ok(NewFlag {
        key,
        name: change.name.unwrap_or_default(),
        filters: change.filters.unwrap_or(defaults.filters),
        active: change.active.unwrap_or(true),
        creation_context: text(body, "creation_context")?,
        ensure_experience_continuity: change.ensure_experience_continuity.unwrap_or(false),
        is_remote_configuration: change.is_remote_configuration.unwrap_or(false),
        evaluation_runtime: change
            .evaluation_runtime
            .unwrap_or(defaults.evaluation_runtime),
        bucketing_identifier: change
            .bucketing_identifier
            .unwrap_or(defaults.bucketing_identifier),
        tags: change.tags.unwrap_or_default(),
        evaluation_contexts: change.evaluation_contexts.unwrap_or_default(),
        created_by: Some(user),
    })
}

/// The project and the flag a detail route names, deleted or not.
async fn find(
    state: &AppState,
    project: &str,
    flag: &str,
    uri: &Uri,
) -> Result<(Project, FeatureFlag), Response> {
    let project = find_project(state, project).await?;
    if !flag.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(not_served(uri.path()));
    }
    let id: i64 = flag.parse().map_err(|_| not_found())?;
    let mut db = state.db.clone();
    let flag = store::find(&mut db, project.id, id)
        .await
        .map_err(unavailable)?
        .ok_or_else(not_found)?;
    Ok((project, flag))
}

async fn read(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, flag)): Path<(String, String)>,
    uri: Uri,
) -> Response {
    match find(&state, &project, &flag, &uri).await {
        Ok((_, flag)) => respond(&state, &flag, StatusCode::OK).await,
        Err(response) => response,
    }
}

/// The fields of a change request PostHog compares with `original_flag`.
const COMPARED: [&str; 12] = [
    "key",
    "name",
    "filters",
    "active",
    "archived",
    "deleted",
    "ensure_experience_continuity",
    "is_remote_configuration",
    "evaluation_runtime",
    "bucketing_identifier",
    "tags",
    "evaluation_contexts",
];

async fn change(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path((project, flag)): Path<(String, String)>,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    let (project, id) = match find(&state, &project, &flag, &uri).await {
        Ok((project, flag)) => (project, flag.id),
        Err(response) => return response,
    };
    let body = match object(&body) {
        Ok(body) => body.clone(),
        Err(invalid) => return refused(invalid),
    };
    let version = match integer(&body, "version") {
        Ok(version) => version,
        Err(invalid) => return refused(invalid),
    };
    let mut db = state.db.clone();
    let users = match users(&mut db).await {
        Ok(users) => users,
        Err(error) => return unavailable(error),
    };
    let changed = write(&state, project.id, async |tx| {
        let flag = store::find(tx, project.id, id)
            .await
            .map_err(unavailable)?
            .ok_or_else(not_found)?;
        let mut body = body;
        if let Some(sent) = version
            && sent != flag.version
            && let Some(original) = body
                .get("original_flag")
                .and_then(Value::as_object)
                .filter(|original| !original.is_empty())
                .cloned()
        {
            let current = flag_json(&flag, &users, None, 0);
            let clashes = COMPARED.iter().any(|field| {
                let (Some(new), Some(before)) = (body.get(*field), original.get(*field)) else {
                    return false;
                };
                new != before && before != &current[*field] && new != &current[*field]
            });
            if clashes {
                let by = flag
                    .last_modified_by
                    .and_then(|id| users.get(&id))
                    .map_or("another user".to_owned(), |user| user.email.clone());
                return Err(conflict(format!(
                    "The feature flag was updated by {by} since you started editing it. Please refresh and try again."
                )));
            }
            body.retain(|field, value| original.get(field) != Some(value) || !COMPARED.contains(&field.as_str()));
        }
        let change = change_of(&body, user.id).map_err(refused)?;
        store::update(tx, flag, change, Rules::All).await.map_err(failed)
    })
    .await;
    match changed {
        Ok(flag) => respond(&state, &flag, StatusCode::OK).await,
        Err(response) => response,
    }
}

/// What a lifecycle action does to a flag that isn't already in its state.
#[derive(Clone, Copy)]
enum Lifecycle {
    Enable,
    Disable,
    Archive,
    Unarchive,
}

async fn enable(
    user: CurrentUser,
    state: State<AppState>,
    path: Path<(String, String)>,
    uri: Uri,
    body: Bytes,
) -> Response {
    lifecycle(user, state, path, uri, body, Lifecycle::Enable).await
}

async fn disable(
    user: CurrentUser,
    state: State<AppState>,
    path: Path<(String, String)>,
    uri: Uri,
    body: Bytes,
) -> Response {
    lifecycle(user, state, path, uri, body, Lifecycle::Disable).await
}

async fn archive(
    user: CurrentUser,
    state: State<AppState>,
    path: Path<(String, String)>,
    uri: Uri,
    body: Bytes,
) -> Response {
    lifecycle(user, state, path, uri, body, Lifecycle::Archive).await
}

async fn unarchive(
    user: CurrentUser,
    state: State<AppState>,
    path: Path<(String, String)>,
    uri: Uri,
    body: Bytes,
) -> Response {
    lifecycle(user, state, path, uri, body, Lifecycle::Unarchive).await
}

async fn lifecycle(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path((project, flag)): Path<(String, String)>,
    uri: Uri,
    body: Bytes,
    action: Lifecycle,
) -> Response {
    let (project, flag) = match find(&state, &project, &flag, &uri).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let body: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let version = match body.as_object().map(|body| integer(body, "version")) {
        Some(Err(invalid)) => return refused(invalid),
        Some(Ok(version)) => version,
        None => None,
    };
    let hint = match action {
        Lifecycle::Enable => "enabling it",
        Lifecycle::Disable => "disabling it",
        Lifecycle::Archive => "archiving it",
        Lifecycle::Unarchive => "unarchiving it",
    };
    if flag.deleted {
        return deleted_flag(hint);
    }
    let done = match action {
        Lifecycle::Enable => flag.active,
        Lifecycle::Disable => !flag.active,
        Lifecycle::Archive => flag.archived,
        Lifecycle::Unarchive => !flag.archived,
    };
    if done {
        return respond(&state, &flag, StatusCode::OK).await;
    }
    let id = flag.id;
    let changed = write(&state, project.id, async |tx| {
        let flag = store::find(tx, project.id, id)
            .await
            .map_err(unavailable)?
            .ok_or_else(not_found)?;
        if let Some(sent) =
            version.filter(|_| matches!(action, Lifecycle::Enable | Lifecycle::Disable))
            && sent != flag.version
        {
            return Err(version_conflict(sent, flag.version));
        }
        let change = match action {
            Lifecycle::Enable => Change {
                active: Some(true),
                ..Change::default()
            },
            Lifecycle::Disable => Change {
                active: Some(false),
                ..Change::default()
            },
            Lifecycle::Archive => Change {
                archived: Some(true),
                active: flag.active.then_some(false),
                ..Change::default()
            },
            Lifecycle::Unarchive => Change {
                archived: Some(false),
                ..Change::default()
            },
        };
        let change = Change {
            modified_by: Some(user.id),
            ..change
        };
        store::update(tx, flag, change, Rules::All)
            .await
            .map_err(failed)
    })
    .await;
    match changed {
        Ok(flag) => respond(&state, &flag, StatusCode::OK).await,
        Err(response) => response,
    }
}

/// A rollout action's `version`: required, `null` read as 0, as PostHog reads it.
fn rollout_version(body: &Map<String, Value>) -> Result<i64, Invalid> {
    if !body.contains_key("version") {
        return Err(required("version"));
    }
    Ok(integer(body, "version")?.unwrap_or(0))
}

/// Writes the filters a rollout action makes of the stored ones, unless they come out the same.
async fn rollout(
    state: &AppState,
    user: Uuid,
    (project, flag): &(String, String),
    uri: &Uri,
    body: Value,
    hint: &str,
    transform: impl FnOnce(&Map<String, Value>) -> Result<Map<String, Value>, Invalid>,
) -> Response {
    let (project, flag) = match find(state, project, flag, uri).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let body = match object(&body) {
        Ok(body) => body.clone(),
        Err(invalid) => return refused(invalid),
    };
    let version = match rollout_version(&body) {
        Ok(version) => version,
        Err(invalid) => return refused(invalid),
    };
    if flag.deleted {
        return deleted_flag(hint);
    }
    let id = flag.id;
    let changed = write(state, project.id, async |tx| {
        let flag = store::find(tx, project.id, id)
            .await
            .map_err(unavailable)?
            .ok_or_else(not_found)?;
        if flag.deleted {
            return Err(deleted_flag(hint));
        }
        if version != flag.version {
            return Err(version_conflict(version, flag.version));
        }
        let stored = store::filters(&flag);
        let filters = transform(&stored).map_err(refused)?;
        if filters == stored {
            return Ok(flag);
        }
        let change = Change {
            filters: Some(Value::Object(filters)),
            modified_by: Some(user),
            ..Change::default()
        };
        store::update(tx, flag, change, Rules::All)
            .await
            .map_err(failed)
    })
    .await;
    match changed {
        Ok(flag) => respond(state, &flag, StatusCode::OK).await,
        Err(response) => response,
    }
}

/// DRF's `ValidationError(message)`: code `invalid`, no attribute.
fn plain(detail: impl Into<String>) -> Invalid {
    Invalid::new(None, "invalid", detail)
}

async fn set_release_condition_rollout(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(path): Path<(String, String)>,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    let fields = body.as_object().cloned().unwrap_or_default();
    let index = match integer(&fields, "condition_index") {
        Ok(Some(index)) => index,
        Ok(None) => return refused(required("condition_index")),
        Err(invalid) => return refused(invalid),
    };
    let percentage = match fields.get("rollout_percentage") {
        None | Some(Value::Null) => return refused(required("rollout_percentage")),
        Some(value) => match value.as_f64().filter(|_| value.is_number()) {
            None => {
                return refused(Invalid::new(
                    Some("rollout_percentage"),
                    "invalid",
                    "A valid number is required.",
                ));
            }
            Some(number) if !(0.0..=100.0).contains(&number) => {
                let detail = if number < 0.0 {
                    "Ensure this value is greater than or equal to 0."
                } else {
                    "Ensure this value is less than or equal to 100."
                };
                let code = if number < 0.0 {
                    "min_value"
                } else {
                    "max_value"
                };
                return refused(Invalid::new(Some("rollout_percentage"), code, detail));
            }
            Some(number) if number.fract() == 0.0 => json!(number as i64),
            Some(_) => value.clone(),
        },
    };
    let transform = move |stored: &Map<String, Value>| {
        let mut filters = stored.clone();
        let groups = filters.get_mut("groups").and_then(Value::as_array_mut);
        let count = groups.as_ref().map_or(0, |groups| groups.len());
        let Some(condition) = groups
            .and_then(|groups| groups.get_mut(usize::try_from(index).unwrap_or(usize::MAX)))
            .and_then(Value::as_object_mut)
        else {
            return Err(plain(if count > 0 {
                format!(
                    "This feature flag has no release condition at index {index}. It has {count}, so the valid \
                     indexes are 0 through {}.",
                    count - 1
                )
            } else {
                "This feature flag has no release conditions, so there is none to set a percentage on.".to_owned()
            }));
        };
        condition.insert("rollout_percentage".to_owned(), percentage);
        Ok(filters)
    };
    rollout(
        &state,
        user.id,
        &path,
        &uri,
        body,
        "changing its rollout",
        transform,
    )
    .await
}

async fn roll_out_to_everyone(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(path): Path<(String, String)>,
    uri: Uri,
    Json(body): Json<Value>,
) -> Response {
    let fields = body.as_object().cloned().unwrap_or_default();
    let variant_key = match text(&fields, "variant_key") {
        Ok(variant_key) => variant_key.filter(|key| !key.is_empty()),
        Err(invalid) => return refused(invalid),
    };
    let transform = move |stored: &Map<String, Value>| {
        if stored.get("feature_enrollment") == Some(&Value::Bool(true)) {
            return Err(plain(
                "This feature flag is gated on early access enrollment, which is evaluated before its release \
                 conditions, so rolling it out here would not reach anyone who has opted in or out. Move its early \
                 access feature to general availability instead.",
            ));
        }
        let keys: Vec<String> = validate::variant_keys(stored).map(str::to_owned).collect();
        let mut filters = stored.clone();
        match (&variant_key, keys.is_empty()) {
            (Some(_), true) => {
                return Err(plain(
                    "This feature flag has no variants, so it cannot roll one out. Omit `variant_key`.",
                ));
            }
            (None, false) => {
                return Err(plain(format!(
                    "This feature flag is multivariate, so rolling it out to everyone has to name the variant \
                     everyone gets. Pass one of: {}. To serve everyone and keep the current split between variants, \
                     use a feature flag update instead.",
                    keys.join(", ")
                )));
            }
            (Some(key), false) if !keys.contains(key) => {
                return Err(plain(format!(
                    "This feature flag has no variant '{key}'. It defines: {}.",
                    keys.join(", ")
                )));
            }
            (Some(key), false) => {
                if let Some(variants) = filters
                    .get_mut("multivariate")
                    .and_then(|multivariate| multivariate.get_mut("variants"))
                    .and_then(Value::as_array_mut)
                {
                    for variant in variants.iter_mut().filter_map(Value::as_object_mut) {
                        let share = if variant.get("key").and_then(Value::as_str) == Some(key) {
                            100
                        } else {
                            0
                        };
                        variant.insert("rollout_percentage".to_owned(), json!(share));
                    }
                }
            }
            (None, true) => {}
        }
        if !leads_with_everyone(&filters) {
            let mut groups = filters
                .get("groups")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            groups.insert(0, json!({"properties": [], "rollout_percentage": 100}));
            filters.insert("groups".to_owned(), Value::Array(groups));
        }
        Ok(filters)
    };
    rollout(
        &state,
        user.id,
        &path,
        &uri,
        body,
        "rolling it out to everyone",
        transform,
    )
    .await
}

/// Whether the first condition already serves everyone the flag aggregates: no filters, no variant, 100%.
fn leads_with_everyone(filters: &Map<String, Value>) -> bool {
    let Some(first) = filters
        .get("groups")
        .and_then(Value::as_array)
        .and_then(|groups| groups.first())
        .and_then(Value::as_object)
    else {
        return false;
    };
    let has_properties = first
        .get("properties")
        .and_then(Value::as_array)
        .is_some_and(|properties| !properties.is_empty());
    let has_variant = first
        .get("variant")
        .and_then(Value::as_str)
        .is_some_and(|variant| !variant.is_empty());
    let rollout = first
        .get("rollout_percentage")
        .and_then(Value::as_f64)
        .unwrap_or(100.0);
    let flag_level = filters
        .get("aggregation_group_type_index")
        .cloned()
        .unwrap_or(Value::Null);
    let aggregation = first
        .get("aggregation_group_type_index")
        .cloned()
        .unwrap_or(flag_level.clone());
    !has_properties && !has_variant && rollout == 100.0 && aggregation == flag_level
}

async fn dependent_flags(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, flag)): Path<(String, String)>,
    uri: Uri,
) -> Response {
    let (project, flag) = match find(&state, &project, &flag, &uri).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let flags = match store::live(&mut db, project.id).await {
        Ok(flags) => flags,
        Err(error) => return unavailable(error),
    };
    let dependents: Vec<Value> = store::dependents(&flags, flag.id)
        .into_iter()
        .map(|flag| {
            let name = if flag.name.is_empty() {
                &flag.key
            } else {
                &flag.name
            };
            json!({ "id": flag.id, "key": flag.key, "name": name })
        })
        .collect();
    Json(dependents).into_response()
}

fn empty_activity() -> Response {
    Json(json!({ "results": [], "next": null, "previous": null, "total_count": 0 })).into_response()
}

/// Oxtrail keeps no activity log yet: every page is empty.
async fn activity(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Response {
    match find_project(&state, &project).await {
        Ok(_) => empty_activity(),
        Err(response) => response,
    }
}

async fn flag_activity(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, flag)): Path<(String, String)>,
    uri: Uri,
) -> Response {
    match find(&state, &project, &flag, &uri).await {
        Ok(_) => empty_activity(),
        Err(response) => response,
    }
}

fn error(detail: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": detail.into() })),
    )
        .into_response()
}

/// Ids as PostHog's bulk endpoints read them: numbers and digit strings; the rest unread.
fn ids(value: Option<&Value>) -> (Vec<i64>, Vec<Value>) {
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    for item in value.and_then(Value::as_array).into_iter().flatten() {
        match item {
            Value::Number(number) if number.as_i64().is_some() => valid.extend(number.as_i64()),
            Value::String(text)
                if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                match text.parse() {
                    Ok(id) => valid.push(id),
                    Err(_) => invalid.push(item.clone()),
                }
            }
            other => invalid.push(other.clone()),
        }
    }
    (valid, invalid)
}

fn too_many(what: &str, count: usize, bound: usize) -> Response {
    refused(Invalid::new(
        Some(what),
        "invalid_input",
        format!("`{what}` has {count} items; one request can have at most {bound}."),
    ))
}

async fn bulk_keys(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let requested = body
        .get("ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if requested > MAX_BULK_IDS {
        return too_many("ids", requested, MAX_BULK_IDS);
    }
    let (valid, invalid) = ids(body.get("ids"));
    if requested == 0 {
        return Json(json!({ "keys": {} })).into_response();
    }
    if valid.is_empty() {
        return error("Invalid flag IDs provided");
    }
    let mut db = state.db.clone();
    let flags = match (
        store::live(&mut db, project.id).await,
        store::deleted(&mut db, project.id).await,
    ) {
        (Ok(live), Ok(deleted)) => live.into_iter().chain(deleted),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    let keys: Map<String, Value> = flags
        .filter(|flag| valid.contains(&flag.id))
        .map(|flag| (flag.id.to_string(), Value::from(flag.key)))
        .collect();
    let mut answer = json!({ "keys": keys });
    if !invalid.is_empty() {
        answer["warning"] = json!(format!(
            "Invalid flag IDs ignored: {}",
            python_list(&invalid)
        ));
    }
    Json(answer).into_response()
}

/// A list as Python prints it, which PostHog's `bulk_keys` warning quotes.
fn python_list(items: &[Value]) -> String {
    let item = |value: &Value| match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        other => other.to_string(),
    };
    format!(
        "[{}]",
        items.iter().map(item).collect::<Vec<_>>().join(", ")
    )
}

async fn bulk_delete(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let filters = body
        .get("filters")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let explicit = body
        .get("ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !filters.is_empty() && !explicit.is_empty() {
        return error("Provide either filters or ids, not both");
    }
    if filters.is_empty() && explicit.is_empty() {
        return error("Must provide either filters or ids");
    }
    if explicit.len() > MAX_BULK_IDS {
        return too_many("ids", explicit.len(), MAX_BULK_IDS);
    }
    let mut unknown: Vec<&str> = filters
        .keys()
        .map(String::as_str)
        .filter(|key| !BULK_DELETE_FILTERS.contains(key))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return error(format!("Unknown filter keys: {}", unknown.join(", ")));
    }
    let filter = if filters.is_empty() {
        None
    } else {
        let params: HashMap<String, Value> = filters.into_iter().collect();
        match Filter::new(&params) {
            Ok(filter) => Some((filter, params.contains_key("archived"))),
            Err(invalid) => return refused(invalid),
        }
    };
    let (valid, _) = ids(Some(&Value::Array(explicit.clone())));
    let last_calls = if filter.is_some() {
        match usage::last_calls(&state, project.id).await {
            Ok(last_calls) => last_calls,
            Err(response) => return response,
        }
    } else {
        HashMap::new()
    };
    let now_ms = crate::clock::now_ms();
    let deletions = write(&state, project.id, async |tx| {
        let mut flags = store::live(tx, project.id).await.map_err(unavailable)?;
        flags.retain(|flag| flag.creation_context.as_deref() != Some(SURVEYS));
        let chosen: Vec<i64> = match &filter {
            Some((filter, archived_asked)) => flags
                .iter()
                .filter(|flag| {
                    (*archived_asked || !flag.archived)
                        && filter.keeps(flag, last_calls.get(&flag.key).copied(), now_ms)
                })
                .map(|flag| flag.id)
                .collect(),
            None => valid
                .iter()
                .copied()
                .filter(|id| flags.iter().any(|flag| flag.id == *id))
                .collect(),
        };
        store::delete_many(tx, project.id, &chosen, Some(user.id))
            .await
            .map_err(failed)
    })
    .await;
    let deletions = match deletions {
        Ok(deletions) => deletions,
        Err(response) => return response,
    };
    let found: HashSet<i64> = deletions
        .iter()
        .map(|deletion| match deletion {
            Deletion::Deleted(flag) | Deletion::Depended(flag, _) => flag.id,
        })
        .collect();
    let mut errors = Vec::new();
    for item in &explicit {
        match ids(Some(&Value::Array(vec![item.clone()]))).0.first() {
            Some(id) if !found.contains(id) => {
                errors.push(json!({ "id": id, "reason": "Flag not found" }))
            }
            Some(_) => {}
            None => errors.push(json!({ "id": item, "reason": "Invalid flag ID format" })),
        }
    }
    let mut deleted = Vec::new();
    for deletion in deletions {
        match deletion {
            Deletion::Deleted(flag) => {
                let (rollout_state, active_variant) =
                    crate::flags::status::rollout_state(&store::filters(&flag));
                deleted.push(json!({
                    "id": flag.id,
                    "key": flag.key,
                    "rollout_state": rollout_state,
                    "active_variant": active_variant,
                }));
            }
            Deletion::Depended(flag, dependents) => {
                let mut names: Vec<String> = dependents
                    .iter()
                    .take(3)
                    .map(|dependent| format!("{} (ID: {})", dependent.key, dependent.id))
                    .collect();
                if dependents.len() > 3 {
                    names.push(format!("and {} more", dependents.len() - 3));
                }
                errors.push(json!({
                    "id": flag.id,
                    "key": flag.key,
                    "reason": format!("Cannot delete because other flags depend on it: {}", names.join(", ")),
                }));
            }
        }
    }
    Json(json!({ "deleted": deleted, "errors": errors })).into_response()
}

async fn bulk_update_tags(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let fields = body.as_object().cloned().unwrap_or_default();
    let Some(requested) = fields.get("ids").and_then(Value::as_array) else {
        return refused(required("ids"));
    };
    if requested.is_empty() {
        return refused(Invalid::new(
            Some("ids"),
            "empty",
            "This list may not be empty.",
        ));
    }
    if requested.len() > MAX_BULK_TAG_IDS {
        return too_many("ids", requested.len(), MAX_BULK_TAG_IDS);
    }
    let (ids, invalid) = ids(fields.get("ids"));
    if !invalid.is_empty() {
        return refused(Invalid::new(
            Some("ids"),
            "invalid",
            "A valid integer is required.",
        ));
    }
    let action = match fields.get("action").and_then(Value::as_str) {
        Some(action @ ("add" | "remove" | "set")) => action.to_owned(),
        Some(other) => {
            return refused(Invalid::new(
                Some("action"),
                "invalid_choice",
                format!("\"{other}\" is not a valid choice."),
            ));
        }
        None => return refused(required("action")),
    };
    let Some(tags) = fields.get("tags") else {
        return refused(required("tags"));
    };
    let count = tags.as_array().map_or(0, Vec::len);
    if count > MAX_BULK_TAGS {
        return too_many("tags", count, MAX_BULK_TAGS);
    }
    let tags = match validate::names("tags", tags, MAX_BULK_TAGS) {
        Ok(tags) => tags,
        Err(invalid) => return refused(invalid),
    };
    if action != "set" && tags.is_empty() {
        return refused(Invalid::new(
            Some("tags"),
            "invalid_input",
            format!("tags must not be empty for action '{action}'."),
        ));
    }
    if ids.len() * tags.len() > MAX_BULK_TAG_CHANGES {
        return refused(Invalid::new(
            Some("tags"),
            "invalid_input",
            format!(
                "Too many changes in one request: ids × distinct tags must not exceed {MAX_BULK_TAG_CHANGES}."
            ),
        ));
    }
    let outcome = write(&state, project.id, async |tx| {
        let mut flags = store::live(tx, project.id).await.map_err(unavailable)?;
        flags.retain(|flag| flag.creation_context.as_deref() != Some(SURVEYS));
        let mut updated = Vec::new();
        let mut skipped = Vec::new();
        for id in ids {
            let Some(flag) = flags.iter().find(|flag| flag.id == id) else {
                skipped.push(json!({ "id": id, "reason": "Not found or no edit access" }));
                continue;
            };
            let mut current = store::tags(flag);
            current.sort();
            let mut next: Vec<String> = match action.as_str() {
                "add" => current.iter().chain(&tags).cloned().collect(),
                "remove" => current
                    .iter()
                    .filter(|tag| !tags.contains(tag))
                    .cloned()
                    .collect(),
                _ => tags.clone(),
            };
            next.sort();
            next.dedup();
            if next.len() > validate::MAX_TAGS {
                return Err(refused(Invalid::new(
                    Some("tags"),
                    "invalid_input",
                    format!(
                        "Flag {id} would have {} tags; a flag can have at most {}.",
                        next.len(),
                        validate::MAX_TAGS
                    ),
                )));
            }
            if next != current {
                store::retag(tx, flag.clone(), next.clone(), Some(user.id))
                    .await
                    .map_err(failed)?;
            }
            updated.push(json!({ "id": id, "tags": next }));
        }
        Ok((updated, skipped))
    })
    .await;
    match outcome {
        Ok((updated, skipped)) => {
            Json(json!({ "updated": updated, "skipped": skipped })).into_response()
        }
        Err(response) => response,
    }
}
