//! PostHog's `event_definitions` and `property_definitions` APIs over the definitions the writer
//! keeps (`crate::definitions`), with the description, tags, verified and hidden people set.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::insights::{user_basic, users};
use super::rows::iso;
use super::{find_project, present, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::definitions::{EVENT_PROPERTY, GROUP_PROPERTY, PERSON_PROPERTY, event_id};
use crate::http::AppState;
use crate::models::{EventDefinition, EventProperty, Project, PropertyDefinition, User};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1_000;
const DAY_MS: i64 = 86_400_000;
/// The longest event name PostHog takes.
const MAX_NAME: usize = 400;
/// Event properties PostHog never lists: set by some SDKs only, or by group analytics.
const ALWAYS_EXCLUDED: [&str; 12] = [
    "distinct_id",
    "$initial_referrer",
    "$initial_referring_domain",
    "$groups",
    "$group_type",
    "$group_key",
    "$group_set",
    "$group_0",
    "$group_1",
    "$group_2",
    "$group_3",
    "$group_4",
];
const PROPERTY_TYPES: [&str; 5] = ["DateTime", "String", "Numeric", "Boolean", "Duration"];

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project}/event_definitions/",
            get(list_events).post(create_event),
        )
        .route(
            "/api/projects/{project}/event_definitions/by_name/",
            get(event_by_name),
        )
        .route(
            "/api/projects/{project}/event_definitions/{definition}/",
            get(get_event).patch(update_event),
        )
        .route(
            "/api/projects/{project}/property_definitions/",
            get(list_properties),
        )
        .route(
            "/api/projects/{project}/property_definitions/{definition}/",
            get(get_property).patch(update_property),
        )
}

/// A 400 in PostHog's shape, naming the field at fault.
pub(crate) fn invalid(detail: &str, attr: Option<&str>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "type": "validation_error", "code": "invalid_input", "detail": detail, "attr": attr })),
    )
        .into_response()
}

pub(crate) fn not_found(detail: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "type": "invalid_request", "code": "not_found", "detail": detail, "attr": null })),
    )
        .into_response()
}

fn tags(stored: &str) -> Value {
    serde_json::from_str(stored).unwrap_or_else(|_| json!([]))
}

fn time(ms: Option<i64>) -> Value {
    ms.map_or(Value::Null, |ms| Value::String(iso(ms)))
}

/// An event definition in PostHog's `EnterpriseEventDefinition` shape.
pub(crate) fn event_json(definition: &EventDefinition, users: &HashMap<uuid::Uuid, User>) -> Value {
    let updated = definition
        .updated_at_ms
        .or(definition.last_seen_at_ms)
        .or(definition.created_at_ms);
    json!({
        "id": definition.id,
        "name": definition.name,
        "owner": null,
        "description": definition.description,
        "tags": tags(&definition.tags),
        "created_at": time(definition.created_at_ms),
        "updated_at": time(updated),
        "updated_by": user_basic(users, definition.updated_by),
        "last_seen_at": time(definition.last_seen_at_ms),
        "last_updated_at": time(updated),
        "verified": definition.verified,
        "verified_at": time(definition.verified_at_ms),
        "verified_by": user_basic(users, definition.verified_by),
        "hidden": definition.hidden,
        "scheduled_deletion_at": null,
        "enforcement_mode": "allow",
        "primary_property": null,
        "is_action": false,
        "action_id": null,
        "is_calculating": false,
        "last_calculated_at": null,
        "created_by": null,
        "post_to_slack": false,
        "default_columns": [],
        "media_preview_urls": [],
        "volume_30_day": null,
        "query_usage_30_day": null,
    })
}

fn property_json(
    definition: &PropertyDefinition,
    users: &HashMap<uuid::Uuid, User>,
    seen: Option<bool>,
) -> Value {
    json!({
        "id": definition.id,
        "name": definition.name,
        "description": definition.description,
        "tags": tags(&definition.tags),
        "is_numerical": definition.property_type.as_deref() == Some("Numeric"),
        "property_type": definition.property_type,
        "updated_at": time(definition.updated_at_ms),
        "updated_by": user_basic(users, definition.updated_by),
        "is_seen_on_filtered_events": seen,
        "verified": definition.verified,
        "verified_at": time(definition.verified_at_ms),
        "verified_by": user_basic(users, definition.verified_by),
        "hidden": definition.hidden,
        "warehouse_origin": null,
        "type": match definition.kind {
            PERSON_PROPERTY => "person",
            GROUP_PROPERTY => "group",
            _ => "event",
        },
        "group_type_index": definition.group_type_index,
    })
}

/// PostHog's offset-paged list: `{count, next, previous, results}`, of `total` matches.
fn page(
    project: &Project,
    list: &str,
    query: &HashMap<String, String>,
    (limit, offset): (usize, usize),
    total: usize,
    results: Vec<Value>,
) -> Response {
    let url = |offset: usize| {
        let mut parameters = form_urlencoded::Serializer::new(String::new());
        let mut keys: Vec<&String> = query
            .keys()
            .filter(|key| !["limit", "offset"].contains(&key.as_str()))
            .collect();
        keys.sort();
        for key in keys {
            parameters.append_pair(key, &query[key]);
        }
        parameters.append_pair("limit", &limit.to_string());
        parameters.append_pair("offset", &offset.to_string());
        format!(
            "/api/projects/{}/{list}/?{}",
            project.number,
            parameters.finish()
        )
    };
    Json(json!({
        "count": total,
        "next": (offset.saturating_add(limit) < total).then(|| url(offset + limit)),
        "previous": (offset > 0).then(|| url(offset.saturating_sub(limit))),
        "results": results,
    }))
    .into_response()
}

fn limit_and_offset(query: &HashMap<String, String>) -> (usize, usize) {
    let number = |key: &str| query.get(key).and_then(|value| value.parse::<usize>().ok());
    (
        number("limit").unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
        number("offset").unwrap_or(0),
    )
}

fn flag(query: &HashMap<String, String>, key: &str) -> Option<bool> {
    query
        .get(key)
        .map(|value| matches!(value.to_ascii_lowercase().as_str(), "true" | "1"))
}

/// Whether `name` holds `search`, ignoring case.
fn matches_search(name: &str, search: Option<&str>) -> bool {
    search.is_none_or(|search| name.to_lowercase().contains(&search.to_lowercase()))
}

/// The project's event definitions as PostHog orders them: seen most recently (by day) first,
/// shortest first when searching, or by `ordering` (`name`, `last_seen_at`, `created_at`, `-` for
/// descending); `exclude_hidden` leaves hidden ones out.
async fn list_events(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let (definitions, users) = match (
        EventDefinition::filter_by_project_id(project.id)
            .exec(&mut db)
            .await,
        users(&mut db).await,
    ) {
        (Ok(definitions), Ok(users)) => (definitions, users),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    let search = query
        .get("search")
        .map(|search| search.trim())
        .filter(|search| !search.is_empty());
    let exclude_hidden = flag(&query, "exclude_hidden").unwrap_or(false);
    let mut definitions: Vec<EventDefinition> = definitions
        .into_iter()
        .filter(|definition| matches_search(&definition.name, search))
        .filter(|definition| !(exclude_hidden && definition.hidden))
        .collect();
    sort_events(
        &mut definitions,
        query.get("ordering").map(String::as_str),
        search.is_some(),
    );
    let (limit, offset) = limit_and_offset(&query);
    let results = definitions
        .iter()
        .skip(offset)
        .take(limit)
        .map(|definition| event_json(definition, &users))
        .collect();
    page(
        &project,
        "event_definitions",
        &query,
        (limit, offset),
        definitions.len(),
        results,
    )
}

/// PostHog's orders for event definitions; `name` breaks every tie.
pub(crate) fn sort_events(
    definitions: &mut [EventDefinition],
    ordering: Option<&str>,
    searching: bool,
) {
    let fields: Vec<(&str, bool)> = ordering
        .unwrap_or_default()
        .split(',')
        .filter_map(|field| {
            let descending = field.starts_with('-');
            let field = field.trim_start_matches('-');
            ["name", "last_seen_at", "created_at"]
                .contains(&field)
                .then_some((field, descending))
        })
        .collect();
    definitions.sort_by(|a, b| {
        let mut order = std::cmp::Ordering::Equal;
        if fields.is_empty() {
            if searching {
                order = a.name.len().cmp(&b.name.len());
            }
            // Newest day first, never-seen last.
            let day = |definition: &EventDefinition| {
                definition.last_seen_at_ms.map(|ms| ms.div_euclid(DAY_MS))
            };
            order = order.then_with(|| day(b).cmp(&day(a)));
        }
        for (field, descending) in &fields {
            let next = match *field {
                "name" => a.name.cmp(&b.name),
                "last_seen_at" => nulls_last(a.last_seen_at_ms, b.last_seen_at_ms, *descending),
                _ => nulls_last(a.created_at_ms, b.created_at_ms, *descending),
            };
            let next = if *descending && *field == "name" {
                next.reverse()
            } else {
                next
            };
            order = order.then(next);
        }
        order.then_with(|| a.name.cmp(&b.name))
    });
}

/// Compares times ascending (or descending), with unset ones after the rest either way.
fn nulls_last(a: Option<i64>, b: Option<i64>, descending: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(a), Some(b)) if descending => b.cmp(&a),
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

async fn find_event(
    state: &AppState,
    project: &Project,
    id: &str,
) -> Result<EventDefinition, Response> {
    let missing = || not_found("Not found.");
    let id = uuid::Uuid::parse_str(id).map_err(|_| missing())?;
    let mut db = state.db.clone();
    EventDefinition::filter_by_id(id)
        .first()
        .exec(&mut db)
        .await
        .map_err(unavailable)?
        .filter(|definition| definition.project_id == project.id)
        .ok_or_else(missing)
}

async fn respond_event(
    state: &AppState,
    definition: &EventDefinition,
    status: StatusCode,
) -> Response {
    let mut db = state.db.clone();
    match users(&mut db).await {
        Ok(users) => (status, Json(event_json(definition, &users))).into_response(),
        Err(error) => unavailable(error),
    }
}

async fn get_event(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    match find_event(&state, &project, &id).await {
        Ok(definition) => respond_event(&state, &definition, StatusCode::OK).await,
        Err(response) => response,
    }
}

/// PostHog's `by_name`: the definition named exactly `name`, or 404.
async fn event_by_name(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Some(name) = query.get("name").filter(|name| !name.is_empty()) else {
        return invalid("Query parameter 'name' is required", Some("name"));
    };
    let mut db = state.db.clone();
    match EventDefinition::filter_by_id(event_id(project.id, name))
        .first()
        .exec(&mut db)
        .await
    {
        Ok(Some(definition)) => respond_event(&state, &definition, StatusCode::OK).await,
        Ok(None) => not_found(&format!("Event definition with name '{name}' not found")),
        Err(error) => unavailable(error),
    }
}

/// What people may set on a definition, as PostHog's MCP tools and API types send it.
#[derive(Deserialize)]
struct Metadata {
    name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    description: Option<Value>,
    tags: Option<Vec<String>>,
    verified: Option<bool>,
    hidden: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    owner: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    property_type: Option<Value>,
}

/// A definition's metadata as stored.
struct Changes {
    description: Option<String>,
    tags: String,
    verified: bool,
    verified_at_ms: Option<i64>,
    verified_by: Option<uuid::Uuid>,
    hidden: bool,
}

/// A change PostHog refuses: what's wrong, and the field.
struct Refused(String, Option<&'static str>);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        invalid(&self.0, self.1)
    }
}

/// Applies `metadata` to the current values: hiding unverifies, verifying unhides, as in PostHog.
fn changes(
    metadata: &Metadata,
    current: Changes,
    kind: &str,
    user: &User,
) -> Result<Changes, Refused> {
    if metadata.hidden == Some(true) && metadata.verified == Some(true) {
        return Err(Refused(
            format!("{kind} cannot be both hidden and verified"),
            None,
        ));
    }
    if metadata
        .owner
        .as_ref()
        .is_some_and(|owner| !owner.is_null())
    {
        return Err(Refused(
            "Oxtrail can't set an owner yet: its users have no numeric ids.".to_owned(),
            Some("owner"),
        ));
    }
    let description = match &metadata.description {
        None => current.description,
        Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(Refused(
                "description must be text.".to_owned(),
                Some("description"),
            ));
        }
    };
    let tags = metadata
        .tags
        .as_ref()
        .map_or(current.tags, |tags| json!(tags).to_string());
    let mut verified = metadata.verified.unwrap_or(current.verified);
    let mut hidden = metadata.hidden.unwrap_or(current.hidden);
    if metadata.hidden == Some(true) {
        verified = false;
    } else if metadata.verified == Some(true) {
        hidden = false;
    }
    let (verified_at_ms, verified_by) = match (current.verified, verified) {
        (false, true) => (Some(now_ms()), Some(user.id)),
        (true, true) => (current.verified_at_ms, current.verified_by),
        (_, false) => (None, None),
    };
    Ok(Changes {
        description,
        tags,
        verified,
        verified_at_ms,
        verified_by,
        hidden,
    })
}

/// PostHog's `POST event_definitions/`: an event defined before its first event arrives.
async fn create_event(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(metadata): Json<Metadata>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let name = metadata.name.clone().unwrap_or_default();
    if name.trim().is_empty() {
        return invalid("This field is required.", Some("name"));
    }
    if name.chars().count() > MAX_NAME {
        return invalid(
            &format!("Ensure this field has no more than {MAX_NAME} characters."),
            Some("name"),
        );
    }
    let id = event_id(project.id, &name);
    let mut db = state.db.clone();
    match EventDefinition::filter_by_id(id)
        .first()
        .exec(&mut db)
        .await
    {
        Ok(None) => {}
        Ok(Some(_)) => {
            return invalid(
                &format!("Event definition with name '{name}' already exists"),
                Some("name"),
            );
        }
        Err(error) => return unavailable(error),
    }
    let blank = Changes {
        description: None,
        tags: "[]".to_owned(),
        verified: false,
        verified_at_ms: None,
        verified_by: None,
        hidden: false,
    };
    let changes = match changes(&metadata, blank, "An event", &user) {
        Ok(changes) => changes,
        Err(refused) => return refused.into_response(),
    };
    let created = toasty::create!(EventDefinition {
        id,
        project_id: project.id,
        name,
        description: changes.description,
        tags: changes.tags,
        verified: changes.verified,
        verified_at_ms: changes.verified_at_ms,
        verified_by: changes.verified_by,
        hidden: changes.hidden,
        updated_at_ms: Some(now_ms()),
        updated_by: Some(user.id),
    })
    .exec(&mut db)
    .await;
    match created {
        Ok(definition) => respond_event(&state, &definition, StatusCode::CREATED).await,
        Err(error) => unavailable(error),
    }
}

async fn update_event(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(metadata): Json<Metadata>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut definition = match find_event(&state, &project, &id).await {
        Ok(definition) => definition,
        Err(response) => return response,
    };
    let current = Changes {
        description: definition.description.clone(),
        tags: definition.tags.clone(),
        verified: definition.verified,
        verified_at_ms: definition.verified_at_ms,
        verified_by: definition.verified_by,
        hidden: definition.hidden,
    };
    let changes = match changes(&metadata, current, "An event", &user) {
        Ok(changes) => changes,
        Err(refused) => return refused.into_response(),
    };
    let mut db = state.db.clone();
    let updated = toasty::update!(definition {
        description: changes.description,
        tags: changes.tags,
        verified: changes.verified,
        verified_at_ms: changes.verified_at_ms,
        verified_by: changes.verified_by,
        hidden: changes.hidden,
        updated_at_ms: Some(now_ms()),
        updated_by: Some(user.id),
    })
    .exec(&mut db)
    .await;
    match updated {
        Ok(()) => respond_event(&state, &definition, StatusCode::OK).await,
        Err(error) => unavailable(error),
    }
}

/// The project's event or person property definitions with PostHog's filters and order
/// (docs/compat/definitions.md §4); group and session properties list none yet.
async fn list_properties(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let kind_name = query.get("type").map_or("event", String::as_str);
    let group_index = match query
        .get("group_type_index")
        .filter(|index| !index.is_empty())
    {
        None if kind_name == "group" => {
            return invalid(
                "`group_type_index` must be set for `group` type",
                Some("group_type_index"),
            );
        }
        Some(_) if kind_name != "group" => {
            return invalid(
                "`group_type_index` can only be set for `group` type",
                Some("group_type_index"),
            );
        }
        None => None,
        Some(index) => match index.parse::<i64>() {
            Ok(index) => Some(index),
            Err(_) => return invalid("A valid integer is required.", Some("group_type_index")),
        },
    };
    let kind = match kind_name {
        "event" => EVENT_PROPERTY,
        "person" => PERSON_PROPERTY,
        "group" => GROUP_PROPERTY,
        "session" => {
            let range = limit_and_offset(&query);
            return page(
                &project,
                "property_definitions",
                &query,
                range,
                0,
                Vec::new(),
            );
        }
        other => {
            return invalid(&format!("\"{other}\" is not a valid choice."), Some("type"));
        }
    };
    let list = |key: &str| -> Option<Vec<String>> {
        query
            .get(key)
            .and_then(|value| serde_json::from_str(value).ok())
    };
    let names: Option<HashSet<&str>> = query
        .get("properties")
        .filter(|names| !names.is_empty())
        .map(|names| names.split(',').collect());
    let excluded: HashSet<String> = list("excluded_properties")
        .unwrap_or_default()
        .into_iter()
        .collect();
    let event_names = list("event_names").unwrap_or_default();
    let feature_flags = flag(&query, "is_feature_flag");
    let numerical = flag(&query, "is_numerical").unwrap_or(false);
    let exclude_core = flag(&query, "exclude_core_properties").unwrap_or(false);
    let exclude_hidden = flag(&query, "exclude_hidden").unwrap_or(false);
    let only_seen = flag(&query, "filter_by_event_names").unwrap_or(false);
    let search = query
        .get("search")
        .map(|search| search.trim())
        .filter(|search| !search.is_empty());

    let mut db = state.db.clone();
    let (definitions, users) = match (
        PropertyDefinition::filter_by_project_id_and_kind(project.id, kind)
            .exec(&mut db)
            .await,
        users(&mut db).await,
    ) {
        (Ok(definitions), Ok(users)) => (definitions, users),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    // Feature flags are global, so they're never scoped by event names.
    let scoped = kind == EVENT_PROPERTY && !event_names.is_empty() && feature_flags != Some(true);
    let mut seen = HashSet::new();
    if scoped {
        for event in &event_names {
            match EventProperty::filter_by_project_id_and_event(project.id, event)
                .exec(&mut db)
                .await
            {
                Ok(pairs) => seen.extend(pairs.into_iter().map(|pair| pair.property)),
                Err(error) => return unavailable(error),
            }
        }
    }
    let mut rows: Vec<(PropertyDefinition, Option<bool>)> = definitions
        .into_iter()
        .filter(|definition| {
            let name = definition.name.as_str();
            let flag_property = name.starts_with("$feature/");
            definition.group_type_index == group_index
                && names.as_ref().is_none_or(|names| names.contains(name))
                && matches_search(name, search)
                && !excluded.contains(name)
                && !(kind == EVENT_PROPERTY && ALWAYS_EXCLUDED.contains(&name))
                && !(kind == EVENT_PROPERTY && exclude_core && name.starts_with('$'))
                && !(exclude_hidden && definition.hidden)
                && feature_flags.is_none_or(|wanted| wanted == flag_property)
                && (!numerical
                    || (definition.property_type.as_deref() == Some("Numeric")
                        && !["distinct_id", "timestamp"].contains(&name)))
        })
        .map(|definition| {
            let on_events = scoped.then(|| seen.contains(&definition.name));
            (definition, on_events)
        })
        .filter(|(_, on_events)| !(scoped && only_seen) || *on_events == Some(true))
        .collect();
    rows.sort_by(|(a, a_seen), (b, b_seen)| {
        b_seen
            .unwrap_or(false)
            .cmp(&a_seen.unwrap_or(false))
            .then_with(|| match search {
                Some(_) => a.name.len().cmp(&b.name.len()),
                None => std::cmp::Ordering::Equal,
            })
            .then_with(|| b.verified.cmp(&a.verified))
            .then_with(|| a.name.cmp(&b.name))
    });
    let (limit, offset) = limit_and_offset(&query);
    let results = rows
        .iter()
        .skip(offset)
        .take(limit)
        .map(|(definition, on_events)| property_json(definition, &users, *on_events))
        .collect();
    page(
        &project,
        "property_definitions",
        &query,
        (limit, offset),
        rows.len(),
        results,
    )
}

async fn find_property(
    state: &AppState,
    project: &Project,
    id: &str,
) -> Result<PropertyDefinition, Response> {
    let missing = || not_found("Not found.");
    let id = uuid::Uuid::parse_str(id).map_err(|_| missing())?;
    let mut db = state.db.clone();
    PropertyDefinition::filter_by_id(id)
        .first()
        .exec(&mut db)
        .await
        .map_err(unavailable)?
        .filter(|definition| definition.project_id == project.id)
        .ok_or_else(missing)
}

async fn respond_property(state: &AppState, definition: &PropertyDefinition) -> Response {
    let mut db = state.db.clone();
    match users(&mut db).await {
        Ok(users) => Json(property_json(definition, &users, None)).into_response(),
        Err(error) => unavailable(error),
    }
}

async fn get_property(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    match find_property(&state, &project, &id).await {
        Ok(definition) => respond_property(&state, &definition).await,
        Err(response) => response,
    }
}

async fn update_property(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(metadata): Json<Metadata>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut definition = match find_property(&state, &project, &id).await {
        Ok(definition) => definition,
        Err(response) => return response,
    };
    let property_type = match &metadata.property_type {
        None => definition.property_type.clone(),
        Some(Value::Null) => None,
        Some(Value::String(name)) if PROPERTY_TYPES.contains(&name.as_str()) => Some(name.clone()),
        Some(other) => {
            return invalid(
                &format!("{other} is not a valid choice."),
                Some("property_type"),
            );
        }
    };
    let current = Changes {
        description: definition.description.clone(),
        tags: definition.tags.clone(),
        verified: definition.verified,
        verified_at_ms: definition.verified_at_ms,
        verified_by: definition.verified_by,
        hidden: definition.hidden,
    };
    let changes = match changes(&metadata, current, "A property", &user) {
        Ok(changes) => changes,
        Err(refused) => return refused.into_response(),
    };
    let mut db = state.db.clone();
    let updated = toasty::update!(definition {
        property_type: property_type,
        description: changes.description,
        tags: changes.tags,
        verified: changes.verified,
        verified_at_ms: changes.verified_at_ms,
        verified_by: changes.verified_by,
        hidden: changes.hidden,
        updated_at_ms: Some(now_ms()),
        updated_by: Some(user.id),
    })
    .exec(&mut db)
    .await;
    match updated {
        Ok(()) => respond_property(&state, &definition).await,
        Err(error) => unavailable(error),
    }
}
