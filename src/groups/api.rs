//! Adapted from PostHog's `products/groups` API (MIT), see THIRD_PARTY_NOTICES.md. The group types and groups
//! PostHog's MCP server and the dashboard read and change (docs/compat/groups.md §3).

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value, json};
use toasty::stmt::{Type, Value as Sql};

use super::{Group, MAX_TEXT};
use crate::api::definitions::{invalid, not_found};
use crate::api::rows::{escape_like, iso};
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::definitions::Sightings;
use crate::http::AppState;
use crate::models::{GroupType, Project};

/// Groups per page, as PostHog's list.
const PAGE: usize = 100;
/// Values `property_values` answers at most…
const VALUES: usize = 20;
/// …from this many of the type's newest groups.
const SAMPLE: i64 = crate::api::taxonomy::SAMPLE;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{project}/groups_types/", get(list_types))
        .route(
            "/api/projects/{project}/groups_types/update_metadata/",
            patch(update_metadata),
        )
        .route(
            "/api/projects/{project}/groups_types/{index}/",
            delete(delete_type),
        )
        .route("/api/projects/{project}/groups/", get(list).post(create))
        .route("/api/projects/{project}/groups/find/", get(find))
        .route(
            "/api/projects/{project}/groups/update_property/",
            post(update_property),
        )
        .route(
            "/api/projects/{project}/groups/delete_property/",
            post(delete_property),
        )
        .route(
            "/api/projects/{project}/groups/property_values/",
            get(property_values),
        )
}

type Params = Query<HashMap<String, String>>;

/// PostHog's group type mapping.
fn type_json(group_type: &GroupType) -> Value {
    json!({
        "group_type": group_type.group_type,
        "group_type_index": group_type.group_type_index,
        "name_singular": group_type.name_singular,
        "name_plural": group_type.name_plural,
        "detail_dashboard": null,
        "default_columns": null,
        "created_at": iso(group_type.created_at_ms),
    })
}

async fn types(db: &mut toasty::Db, project: uuid::Uuid) -> toasty::Result<Vec<GroupType>> {
    let mut types = GroupType::filter_by_project_id(project).exec(db).await?;
    types.sort_by_key(|group_type| group_type.group_type_index);
    Ok(types)
}

async fn types_response(db: &mut toasty::Db, project: &Project) -> Response {
    match types(db, project.id).await {
        Ok(types) => Json(types.iter().map(type_json).collect::<Vec<_>>()).into_response(),
        Err(error) => unavailable(error),
    }
}

async fn list_types(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    types_response(&mut state.db.clone(), &project).await
}

/// `[{group_type_index, name_singular?, name_plural?}]` (or `{"updates": [...]}`): the names given change.
async fn update_metadata(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    body: Bytes,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let items = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Array(items)) => items,
        Ok(Value::Object(mut body)) => match body.remove("updates") {
            Some(Value::Array(items)) => items,
            _ => return invalid("Expected a list of items.", None),
        },
        _ => return invalid("Expected a list of items.", None),
    };
    if items.len() > super::MAX_GROUP_TYPES as usize {
        return invalid("Ensure this field has no more than 5 elements.", None);
    }
    let mut db = state.db.clone();
    let stored = match types(&mut db, project.id).await {
        Ok(stored) => stored,
        Err(error) => return unavailable(error),
    };
    for item in &items {
        let Some(index) = item.get("group_type_index").and_then(Value::as_i64) else {
            return invalid("This field is required.", Some("group_type_index"));
        };
        let mut names = [None, None];
        for (at, field) in ["name_singular", "name_plural"].iter().enumerate() {
            match item.get(*field) {
                None => {}
                Some(Value::Null) => names[at] = Some(None),
                Some(Value::String(name)) if name.chars().count() <= MAX_TEXT => {
                    names[at] = Some(Some(name.clone()));
                }
                Some(Value::String(_)) => {
                    return invalid(
                        "Ensure this field has no more than 400 characters.",
                        Some(field),
                    );
                }
                Some(_) => return invalid("Not a valid string.", Some(field)),
            }
        }
        let Some(mut group_type) = stored
            .iter()
            .find(|group_type| group_type.group_type_index == index)
            .map(|group_type| GroupType {
                project_id: group_type.project_id,
                group_type_index: group_type.group_type_index,
                group_type: group_type.group_type.clone(),
                name_singular: group_type.name_singular.clone(),
                name_plural: group_type.name_plural.clone(),
                created_at_ms: group_type.created_at_ms,
            })
        else {
            continue;
        };
        let [singular, plural] = names;
        let singular = singular.unwrap_or_else(|| group_type.name_singular.clone());
        let plural = plural.unwrap_or_else(|| group_type.name_plural.clone());
        if let Err(error) = toasty::update!(group_type {
            name_singular: singular,
            name_plural: plural,
        })
        .exec(&mut db)
        .await
        {
            return unavailable(error);
        }
    }
    types_response(&mut db, &project).await
}

/// Removes the type's mapping only; its groups stay, as in PostHog.
async fn delete_type(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, index)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(index) = index.parse::<i64>() else {
        return not_found("Group type not found");
    };
    let mut db = state.db.clone();
    let found = GroupType::filter_by_project_id_and_group_type_index(project.id, index)
        .first()
        .exec(&mut db)
        .await;
    match found {
        Ok(Some(group_type)) => match group_type.delete().exec(&mut db).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => unavailable(error),
        },
        Ok(None) => not_found("Group type not found"),
        Err(error) => unavailable(error),
    }
}

/// `?group_type_index=`, which every groups route needs, or the 400 to send.
fn index_param(query: &HashMap<String, String>) -> Result<i64, Box<Response>> {
    let invalid = |detail| Box::new(invalid(detail, Some("group_type_index")));
    match query.get("group_type_index").map(|index| index.trim()) {
        None | Some("") => Err(invalid("You must pass ?group_type_index= in this URL.")),
        Some(index) => index
            .parse()
            .map_err(|_| invalid("A valid integer is required.")),
    }
}

/// `?group_type_index=&group_key=`: the group they name, or the response to send instead.
async fn named(
    state: &AppState,
    project: &str,
    query: &HashMap<String, String>,
) -> Result<(Project, Group), Response> {
    let project = find_project(state, project).await?;
    let index = index_param(query).map_err(|response| *response)?;
    let Some(key) = query.get("group_key").filter(|key| !key.is_empty()) else {
        return Err(invalid("This field is required.", Some("group_key")));
    };
    match super::find(&mut state.db.clone(), project.id, index, key).await {
        Ok(Some(group)) => Ok((project, group)),
        Ok(None) => Err(not_found("Not found.")),
        Err(error) => Err(unavailable(error)),
    }
}

/// PostHog's list cursor: base64url of `{"c": created_at in µs, "k": group_key}`.
fn cursor(created_at_ms: i64, key: &str) -> String {
    URL_SAFE_NO_PAD.encode(json!({ "c": created_at_ms * 1000, "k": key }).to_string())
}

fn read_cursor(cursor: &str) -> Option<(i64, String)> {
    let bytes = URL_SAFE_NO_PAD.decode(cursor.trim_end_matches('=')).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    Some((
        value.get("c")?.as_i64()?.div_euclid(1000),
        value.get("k")?.as_str()?.to_owned(),
    ))
}

/// Newest first, 100 a page; `group_key` contains, `search` in the properties or the whole key.
async fn list(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Params,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let index = match index_param(&query) {
        Ok(index) => index,
        Err(response) => return *response,
    };
    let text = |name: &str| {
        query
            .get(name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    };
    let mut conditions = vec![
        "project_id = ?1".to_owned(),
        "group_type_index = ?2".to_owned(),
    ];
    let mut binds: Vec<Sql> = vec![Sql::Bytes(project.id.as_bytes().to_vec()), Sql::I64(index)];
    let bind = |value: Sql, binds: &mut Vec<Sql>| {
        binds.push(value);
        format!("?{}", binds.len())
    };
    if let Some((at_ms, key)) = text("cursor").and_then(read_cursor) {
        let at = bind(Sql::I64(at_ms), &mut binds);
        let key = bind(Sql::String(key), &mut binds);
        conditions.push(format!(
            "(created_at_ms < {at} OR (created_at_ms = {at} AND group_key < {key}))"
        ));
    }
    if let Some(key) = text("group_key") {
        let pattern = bind(
            Sql::String(format!("%{}%", escape_like(&key.to_lowercase()))),
            &mut binds,
        );
        conditions.push(format!("lower(group_key) LIKE {pattern} ESCAPE '\\'"));
    }
    if let Some(search) = text("search") {
        let pattern = bind(
            Sql::String(format!("%{}%", escape_like(&search.to_lowercase()))),
            &mut binds,
        );
        let exact = bind(Sql::String(search.to_lowercase()), &mut binds);
        conditions.push(format!(
            "(lower(properties) LIKE {pattern} ESCAPE '\\' OR lower(group_key) = {exact})"
        ));
    }
    let mut statement = toasty::sql::query(format!(
        "SELECT CAST(group_key AS TEXT), CAST(properties AS TEXT), CAST(created_at_ms AS INTEGER) \
         FROM \"groups\" WHERE {} ORDER BY created_at_ms DESC, group_key DESC LIMIT {}",
        conditions.join(" AND "),
        PAGE + 1
    ))
    .column_types([Type::String, Type::String, Type::I64]);
    for value in binds {
        statement = statement.bind(value);
    }
    let mut db = state.db.clone();
    let rows = match crate::db::statement(async move { statement.exec(&mut db).await }).await {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let mut groups: Vec<Group> = rows
        .into_iter()
        .filter_map(|row| match row {
            Sql::Record(record) => match record.fields.as_slice() {
                [Sql::String(key), Sql::String(properties), Sql::I64(at)] => Some(Group {
                    index,
                    key: key.clone(),
                    properties: serde_json::from_str(properties).unwrap_or_default(),
                    created_at_ms: *at,
                }),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let more = groups.len() > PAGE;
    groups.truncate(PAGE);
    let next = groups.last().filter(|_| more).map(|last| {
        let mut parameters = form_urlencoded::Serializer::new(String::new());
        parameters.append_pair("group_type_index", &index.to_string());
        parameters.append_pair("cursor", &cursor(last.created_at_ms, &last.key));
        for name in ["search", "group_key"] {
            if let Some(value) = text(name) {
                parameters.append_pair(name, value);
            }
        }
        format!(
            "/api/projects/{}/groups/?{}",
            project.number,
            parameters.finish()
        )
    });
    Json(json!({
        "next": next,
        "previous": null,
        "results": groups.iter().map(Group::json).collect::<Vec<_>>(),
    }))
    .into_response()
}

async fn find(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Params,
) -> Response {
    match named(&state, &project, &query).await {
        Ok((_, group)) => {
            let mut body = group.json();
            body["notebook"] = Value::Null;
            Json(body).into_response()
        }
        Err(response) => response,
    }
}

/// `{group_type_index, group_key, group_properties?}`: a new group, 400 when the key is taken.
async fn create(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    body: Bytes,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&body) else {
        return invalid("Expected a JSON object.", None);
    };
    let Some(index) = body.get("group_type_index").and_then(Value::as_i64) else {
        return invalid("This field is required.", Some("group_type_index"));
    };
    if index < 0 {
        return invalid(
            "Ensure this value is greater than or equal to 0.",
            Some("group_type_index"),
        );
    }
    if index >= super::MAX_GROUP_TYPES {
        return invalid(
            "Ensure this value is less than or equal to 4.",
            Some("group_type_index"),
        );
    }
    let key = match body.get("group_key") {
        Some(Value::String(key)) if key.is_empty() => {
            return invalid("This field may not be blank.", Some("group_key"));
        }
        Some(Value::String(key)) if key.chars().count() > MAX_TEXT => {
            return invalid(
                "Ensure this field has no more than 400 characters.",
                Some("group_key"),
            );
        }
        Some(Value::String(key)) => key.clone(),
        _ => return invalid("This field is required.", Some("group_key")),
    };
    let properties = match body.get("group_properties") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(properties)) => properties.clone(),
        Some(_) => return invalid("Expected a JSON object.", Some("group_properties")),
    };
    if super::too_large(&properties) {
        return too_large("group_properties");
    }
    let mut db = state.db.clone();
    let result = async {
        let mut tx = db.transaction().await?;
        if super::find(&mut tx, project.id, index, &key)
            .await?
            .is_some()
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let now = now_ms();
        super::insert(&mut tx, project.id, index, &key, &properties, now).await?;
        define(&mut tx, project.id, index, &properties).await?;
        tx.commit().await?;
        Ok::<_, toasty::Error>(Some(Group {
            index,
            key: key.clone(),
            properties: properties.clone(),
            created_at_ms: now,
        }))
    }
    .await;
    match result {
        Ok(Some(group)) => (StatusCode::CREATED, Json(group.json())).into_response(),
        Ok(None) => invalid("A group with this key already exists", None),
        Err(error) => unavailable(error),
    }
}

/// The group property definitions a change of these properties makes.
async fn define(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    index: i64,
    properties: &Map<String, Value>,
) -> toasty::Result<()> {
    let mut sightings = Sightings::default();
    sightings.group(project, index, properties);
    if sightings.is_empty() {
        return Ok(());
    }
    crate::definitions::store(executor, &sightings).await
}

/// The 400 for properties past [`super::MAX_PROPERTIES_BYTES`].
fn too_large(field: &str) -> Response {
    invalid(
        &format!(
            "Group properties can't be larger than {} bytes of JSON.",
            super::MAX_PROPERTIES_BYTES
        ),
        Some(field),
    )
}

/// Changes one stored group's properties with `change`, which answers the 400 to send instead.
async fn change(
    state: &AppState,
    project: &str,
    query: &HashMap<String, String>,
    change: impl FnOnce(&mut Map<String, Value>) -> Result<Option<(String, Value)>, Box<Response>>,
) -> Response {
    let (project, group) = match named(state, project, query).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let result = async {
        let mut tx = db.transaction().await?;
        // Changed as read inside the transaction, so a write since doesn't get lost.
        let Some(mut stored) = super::find(&mut tx, project.id, group.index, &group.key).await?
        else {
            tx.rollback().await?;
            return Ok(Err(not_found("Not found.")));
        };
        let defined = match change(&mut stored.properties) {
            Ok(defined) => defined,
            Err(response) => {
                tx.rollback().await?;
                return Ok(Err(*response));
            }
        };
        if let Some((name, value)) = &defined {
            if super::too_large(&stored.properties) {
                tx.rollback().await?;
                return Ok(Err(too_large("value")));
            }
            let one: Map<String, Value> = [(name.clone(), value.clone())].into_iter().collect();
            define(&mut tx, project.id, group.index, &one).await?;
        }
        super::save(
            &mut tx,
            project.id,
            stored.index,
            &stored.key,
            &stored.properties,
            stored.created_at_ms,
        )
        .await?;
        tx.commit().await?;
        Ok::<_, toasty::Error>(Ok(stored))
    }
    .await;
    match result {
        Ok(Ok(group)) => Json(group.json()).into_response(),
        Ok(Err(response)) => response,
        Err(error) => unavailable(error),
    }
}

/// `{key, value}`: sets one property.
async fn update_property(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Params,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let key = match body.get("key") {
        Some(Value::String(key)) if !key.is_empty() => key.clone(),
        _ => {
            return invalid(
                "This field is required and must be a non-empty string.",
                Some("key"),
            );
        }
    };
    let value = match body.get("value") {
        None | Some(Value::Null) => return invalid("This field is required.", Some("value")),
        Some(value) => value.clone(),
    };
    change(&state, &project, &query, |properties| {
        properties.insert(key.clone(), value.clone());
        Ok(Some((key, value)))
    })
    .await
}

/// `{"$unset": name}`: removes one property.
async fn delete_property(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Params,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let Some(name) = body.get("$unset").and_then(Value::as_str) else {
        return invalid(
            "This field is required and must be a string (the property name to delete).",
            Some("$unset"),
        );
    };
    let name = name.to_owned();
    change(&state, &project, &query, |properties| {
        if properties.remove(&name).is_none() {
            return Err(Box::new(invalid(
                &format!("Property '{name}' does not exist on this group."),
                Some("$unset"),
            )));
        }
        Ok(None)
    })
    .await
}

/// `?key=[&value=]`: each value groups of the type have for `key`, with how many, most first.
async fn property_values(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Params,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let index = match index_param(&query) {
        Ok(index) => index,
        Err(response) => return *response,
    };
    let Some(key) = query.get("key").filter(|key| !key.is_empty()) else {
        return invalid("This field is required.", Some("key"));
    };
    if key.contains('"') {
        return invalid(
            &format!("The property name {key:?} can't contain a double quote."),
            Some("key"),
        );
    }
    let empty = Json(json!({ "results": [], "refreshing": false })).into_response();
    if !(0..super::MAX_GROUP_TYPES).contains(&index) {
        return empty;
    }
    let value = "(CASE json_type(properties, ?3) WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' \
                 ELSE CAST(json_extract(properties, ?3) AS TEXT) END)";
    let wanted = query
        .get("value")
        .filter(|wanted| !wanted.is_empty())
        .map(|wanted| format!("%{}%", escape_like(&wanted.to_lowercase())));
    let statement = format!(
        "SELECT CAST(v AS TEXT), CAST(min(t) AS TEXT), CAST(count(*) AS INTEGER) FROM \
         (SELECT {value} AS v, json_type(properties, ?3) AS t FROM \
         (SELECT properties FROM \"groups\" WHERE project_id = ?1 AND group_type_index = ?2 \
         ORDER BY created_at_ms DESC LIMIT {SAMPLE})) \
         WHERE v IS NOT NULL{} GROUP BY v ORDER BY 3 DESC, 1 LIMIT {VALUES}",
        if wanted.is_some() {
            " AND lower(v) LIKE ?4 ESCAPE '\\'"
        } else {
            ""
        }
    );
    let mut rows = toasty::sql::query(statement)
        .column_types([Type::String, Type::String, Type::I64])
        .bind(project.id.as_bytes().to_vec())
        .bind(index)
        .bind(format!("$.\"{key}\""));
    if let Some(wanted) = wanted {
        rows = rows.bind(wanted);
    }
    let mut db = state.db.clone();
    let rows = match crate::db::statement(async move { rows.exec(&mut db).await }).await {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let results: Vec<Value> = rows
        .into_iter()
        .filter_map(|row| match row {
            Sql::Record(record) => match record.fields.as_slice() {
                [Sql::String(text), Sql::String(kind), Sql::I64(count)] => {
                    Some(json!({ "name": stored_value(text, kind), "count": count }))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    Json(json!({ "results": results, "refreshing": false })).into_response()
}

/// A property's value from its text and its `json_type`.
fn stored_value(text: &str, kind: &str) -> Value {
    match kind {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "integer" | "real" | "object" | "array" => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
        }
        _ => Value::String(text.to_owned()),
    }
}
