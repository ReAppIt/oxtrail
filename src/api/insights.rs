//! Saved insights and dashboards, in the shape of PostHog's `insights` and `dashboards` APIs
//! (docs/compat/insights.md). Results are computed when asked for with `refresh`: there is no cache.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::rows::iso;
use super::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{Dashboard, DashboardTile, Insight, Project, User};
use crate::query::{self, Failure, QueryError};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1_000;
/// `run_insights` cuts each tile's result text to this many characters by default.
const DEFAULT_RESULT_CHARS: usize = 2_000;
/// Query kinds PostHog stores inside an `InsightVizNode`.
const VIZ_KINDS: &[&str] = &[
    "TrendsQuery",
    "FunnelsQuery",
    "RetentionQuery",
    "PathsQuery",
    "StickinessQuery",
    "LifecycleQuery",
    "WebStatsTableQuery",
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project}/insights/",
            get(list_insights).post(create_insight),
        )
        .route(
            "/api/projects/{project}/insights/{insight}/",
            get(get_insight)
                .patch(update_insight)
                .put(update_insight)
                .delete(refuse_delete),
        )
        .route(
            "/api/projects/{project}/dashboards/",
            get(list_dashboards).post(create_dashboard),
        )
        .route(
            "/api/projects/{project}/dashboards/{dashboard}/",
            get(get_dashboard)
                .patch(update_dashboard)
                .delete(refuse_delete),
        )
        .route(
            "/api/projects/{project}/dashboards/{dashboard}/add_insight/",
            post(add_insight),
        )
        .route(
            "/api/projects/{project}/dashboards/{dashboard}/delete_tile/",
            post(delete_tile),
        )
        .route(
            "/api/projects/{project}/dashboards/{dashboard}/create_text_tile/",
            post(create_text_tile),
        )
        .route(
            "/api/projects/{project}/dashboards/{dashboard}/run_insights/",
            get(run_insights),
        )
}

/// PostHog deletes by `PATCH {"deleted": true}` and refuses `DELETE` with an empty 405.
async fn refuse_delete() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

fn invalid(attr: &str, detail: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "type": "validation_error", "code": "invalid_input", "detail": detail.into(), "attr": attr })),
    )
        .into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "type": "invalid_request", "code": "not_found", "detail": "Not found.", "attr": null })))
        .into_response()
}

#[derive(Deserialize)]
struct ListParams {
    short_id: Option<String>,
    search: Option<String>,
    saved: Option<String>,
    favorited: Option<String>,
    pinned: Option<String>,
    refresh: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Deserialize)]
struct ItemParams {
    refresh: Option<String>,
}

/// `refresh` set to anything but `false`, `0`, `no` or a cache-only mode computes results now.
fn wants_results(refresh: Option<&str>) -> bool {
    refresh.is_some_and(|refresh| {
        !matches!(
            refresh,
            "false" | "0" | "no" | "force_cache" | "async_except_on_cache_miss" | "lazy_async"
        )
    })
}

fn truthy(value: Option<&str>) -> Option<bool> {
    value.map(|value| matches!(value, "true" | "1" | "yes" | "True"))
}

/// The `limit` and `offset` of a list request.
fn window(params: &ListParams) -> (usize, usize) {
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    (limit, params.offset.unwrap_or(0))
}

/// PostHog's offset-paged list envelope of `count` items, `results` being the page [`window`] asks for.
fn page(base: &str, params: &ListParams, count: usize, results: Vec<Value>) -> Json<Value> {
    let (limit, offset) = window(params);
    let url = |offset: usize| format!("{base}?limit={limit}&offset={offset}");
    let next = offset.saturating_add(limit);
    Json(json!({
        "count": count,
        "next": (next < count).then(|| url(next)),
        "previous": (offset > 0).then(|| url(offset.saturating_sub(limit))),
        "results": results,
    }))
}

/// PostHog's `UserBasic`.
pub(super) fn user_basic(users: &HashMap<uuid::Uuid, User>, id: Option<uuid::Uuid>) -> Value {
    match id.and_then(|id| users.get(&id)) {
        Some(user) => json!({
            "id": user.id,
            "uuid": user.id,
            "distinct_id": user.id.to_string(),
            "first_name": user.name,
            "last_name": "",
            "email": user.email,
            "is_email_verified": null,
            "hedgehog_config": null,
            "role_at_organization": null,
        }),
        None => Value::Null,
    }
}

pub(super) async fn users(db: &mut toasty::Db) -> toasty::Result<HashMap<uuid::Uuid, User>> {
    Ok(User::all()
        .exec(db)
        .await?
        .into_iter()
        .map(|user| (user.id, user))
        .collect())
}

fn json_or(text: &str, fallback: Value) -> Value {
    serde_json::from_str(text).unwrap_or(fallback)
}

/// A bare query of a chart kind goes inside an `InsightVizNode`, as PostHog stores it.
fn wrap(query: Value) -> Value {
    match query.get("kind").and_then(Value::as_str) {
        Some(kind) if VIZ_KINDS.contains(&kind) => {
            json!({ "kind": "InsightVizNode", "source": query })
        }
        Some("HogQLQuery") => json!({ "kind": "DataVisualizationNode", "source": query }),
        _ => query,
    }
}

/// The query a dashboard runs: its `date_from`/`date_to` replace the insight's range, its properties add to it.
fn effective_query(query: &Value, filters: Option<&Value>) -> Value {
    let mut query = query.clone();
    let Some(filters) = filters.filter(|filters| {
        filters
            .as_object()
            .is_some_and(|filters| !filters.is_empty())
    }) else {
        return query;
    };
    let source = if query.get("kind").and_then(Value::as_str) == Some("InsightVizNode") {
        query.get_mut("source")
    } else {
        Some(&mut query)
    };
    let Some(source) = source.and_then(Value::as_object_mut) else {
        return query;
    };
    if let Some(from) = filters.get("date_from").filter(|from| !from.is_null()) {
        source.insert(
            "dateRange".into(),
            json!({ "date_from": from, "date_to": filters.get("date_to").cloned().unwrap_or(Value::Null) }),
        );
    }
    if let Some(properties) = filters.get("properties").filter(|properties| {
        properties.as_array().is_some_and(|items| !items.is_empty()) || properties.is_object()
    }) {
        let existing = source.remove("properties").unwrap_or(json!([]));
        source.insert(
            "properties".into(),
            json!({ "type": "AND", "values": [{ "type": "AND", "values": [existing] }, { "type": "AND", "values": [properties] }] }),
        );
    }
    query
}

/// Everything about one project's insights and dashboards a response may need.
struct Context {
    users: HashMap<uuid::Uuid, User>,
    tiles: Vec<DashboardTile>,
    live_dashboards: HashSet<i64>,
}

async fn context(db: &mut toasty::Db, project: &Project) -> toasty::Result<Context> {
    let dashboards: Vec<Dashboard> = Dashboard::all()
        .exec(db)
        .await?
        .into_iter()
        .filter(|dashboard| dashboard.project_id == project.id)
        .collect();
    let ids: HashSet<i64> = dashboards.iter().map(|dashboard| dashboard.id).collect();
    let tiles = DashboardTile::all()
        .exec(db)
        .await?
        .into_iter()
        .filter(|tile| ids.contains(&tile.dashboard_id))
        .collect();
    Ok(Context {
        users: users(db).await?,
        tiles,
        live_dashboards: dashboards
            .iter()
            .filter(|dashboard| !dashboard.deleted)
            .map(|dashboard| dashboard.id)
            .collect(),
    })
}

async fn project_insights(db: &mut toasty::Db, project: &Project) -> toasty::Result<Vec<Insight>> {
    let mut insights: Vec<Insight> = Insight::all()
        .exec(db)
        .await?
        .into_iter()
        .filter(|insight| insight.project_id == project.id && !insight.deleted)
        .collect();
    insights.sort_by(|a, b| {
        b.last_modified_at_ms
            .cmp(&a.last_modified_at_ms)
            .then(b.id.cmp(&a.id))
    });
    Ok(insights)
}

/// An insight by numeric id or `short_id`; deleted ones are gone.
async fn find_insight(
    db: &mut toasty::Db,
    project: &Project,
    id: &str,
) -> Result<Insight, Response> {
    let found = match id.parse::<i64>() {
        Ok(number) => Insight::filter_by_id(number)
            .first()
            .exec(db)
            .await
            .map_err(unavailable)?,
        Err(_) => None,
    };
    let found = match found {
        Some(insight) => Some(insight),
        None => Insight::filter_by_short_id(id)
            .first()
            .exec(db)
            .await
            .map_err(unavailable)?,
    };
    found
        .filter(|insight| insight.project_id == project.id && !insight.deleted)
        .ok_or_else(not_found)
}

async fn find_dashboard(
    db: &mut toasty::Db,
    project: &Project,
    id: &str,
) -> Result<Dashboard, Response> {
    let Ok(id) = id.parse::<i64>() else {
        return Err(not_found());
    };
    Dashboard::filter_by_id(id)
        .first()
        .exec(db)
        .await
        .map_err(unavailable)?
        .filter(|dashboard| dashboard.project_id == project.id && !dashboard.deleted)
        .ok_or_else(not_found)
}

/// The insight in PostHog's shape; with `compute`, its results under the given dashboard filters.
async fn insight_json(
    state: &AppState,
    insight: &Insight,
    context: &Context,
    compute: Option<Option<&Value>>,
) -> Value {
    let stored = json_or(&insight.query, Value::Null);
    let tiles: Vec<&DashboardTile> = context
        .tiles
        .iter()
        .filter(|tile| tile.insight_id == Some(insight.id))
        .collect();
    let dashboards: Vec<i64> = tiles
        .iter()
        .filter(|tile| !tile.deleted && context.live_dashboards.contains(&tile.dashboard_id))
        .map(|tile| tile.dashboard_id)
        .collect();
    let mut object = json!({
        "id": insight.id,
        "short_id": insight.short_id,
        "name": insight.name,
        "derived_name": insight.derived_name,
        "query": stored,
        "order": null,
        "deleted": insight.deleted,
        "dashboards": dashboards,
        "dashboard_tiles": tiles.iter().map(|tile| json!({ "id": tile.id, "dashboard_id": tile.dashboard_id, "deleted": tile.deleted })).collect::<Vec<_>>(),
        "last_refresh": null,
        "cache_target_age": null,
        "next_allowed_client_refresh": null,
        "result": null,
        "hasMore": null,
        "columns": null,
        "created_at": iso(insight.created_at_ms),
        "created_by": user_basic(&context.users, insight.created_by),
        "description": insight.description,
        "updated_at": iso(insight.last_modified_at_ms),
        "tags": json_or(&insight.tags, json!([])),
        "favorited": insight.favorited,
        "saved": insight.saved,
        "is_sample": false,
        "last_modified_at": iso(insight.last_modified_at_ms),
        "last_modified_by": user_basic(&context.users, insight.last_modified_by),
        "user_access_level": "editor",
        "timezone": null,
        "is_cached": false,
        "query_status": null,
        "hogql": null,
        "types": null,
        "resolved_date_range": null,
        "resolved_compare_date_range": null,
        "action_names": null,
        "warnings": null,
        "alerts": [],
        "filter_override_context": null,
        "last_viewed_at": null,
        "filters_hash": null,
    });
    if let Some(filters) = compute {
        let query = effective_query(&stored, filters);
        let object = object.as_object_mut().expect("built as an object");
        object.insert("query".into(), query.clone());
        let run = query::run(
            &state.db,
            &state.reads,
            state.events.web(),
            insight.project_id,
            &query,
        );
        match run.await {
            Ok(mut response) => {
                for key in [
                    "last_refresh",
                    "cache_target_age",
                    "next_allowed_client_refresh",
                    "hasMore",
                    "timezone",
                    "resolved_date_range",
                    "resolved_compare_date_range",
                    "action_names",
                ] {
                    if let Some(value) = response.get(key) {
                        object.insert(key.into(), value.clone());
                    }
                }
                object.insert("result".into(), response["results"].take());
                object.insert("filters_hash".into(), response["cache_key"].clone());
            }
            Err(Failure::Invalid(QueryError(detail))) => {
                object.insert(
                    "query_status".into(),
                    json!({ "insight_id": insight.id, "error": true, "error_message": detail }),
                );
            }
            Err(Failure::Rebuilding(percent)) => {
                object.insert(
                    "query_status".into(),
                    json!({ "insight_id": insight.id, "error": true, "error_message": Failure::rebuilding_detail(percent) }),
                );
            }
            Err(Failure::Busy) => {
                object.insert("last_refresh".into(), json!(iso(now_ms())));
                object.insert(
                    "query_status".into(),
                    json!({ "insight_id": insight.id, "error": true, "error_message": query::BUSY_DETAIL, "error_code": "rate_limited" }),
                );
            }
            Err(Failure::Database(error)) => {
                tracing::error!(%error, insight = insight.id, "insight query failed");
                object.insert(
                    "query_status".into(),
                    json!({ "insight_id": insight.id, "error": true, "error_message": "Oxtrail could not reach its database." }),
                );
            }
        }
    }
    object
}

async fn list_insights(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(params): Query<ListParams>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let (insights, context) = match (
        project_insights(&mut db, &project).await,
        context(&mut db, &project).await,
    ) {
        (Ok(insights), Ok(context)) => (insights, context),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    let search = params.search.as_deref().map(str::to_lowercase);
    let saved = truthy(params.saved.as_deref());
    let listed: Vec<&Insight> = insights
        .iter()
        .filter(|insight| {
            let haystack = || {
                [&insight.name, &insight.derived_name, &insight.description]
                    .into_iter()
                    .flatten()
                    .map(|text| text.to_lowercase())
                    .chain(std::iter::once(insight.tags.to_lowercase()))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            params
                .short_id
                .as_deref()
                .is_none_or(|short_id| short_id == insight.short_id)
                && (params.favorited.is_none() || insight.favorited)
                && saved.is_none_or(|saved| saved == insight.saved)
                && (search.as_ref()).is_none_or(|search| haystack().contains(search.as_str()))
        })
        .collect();
    // Only the page's insights are computed.
    let (limit, offset) = window(&params);
    let compute = wants_results(params.refresh.as_deref()).then_some(None);
    let mut rows = Vec::new();
    for insight in listed.iter().skip(offset).take(limit) {
        rows.push(insight_json(&state, insight, &context, compute).await);
    }
    page(
        &format!("/api/projects/{}/insights/", project.number),
        &params,
        listed.len(),
        rows,
    )
    .into_response()
}

async fn get_insight(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Query(params): Query<ItemParams>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let insight = match find_insight(&mut db, &project, &id).await {
        Ok(insight) => insight,
        Err(response) => return response,
    };
    let context = match context(&mut db, &project).await {
        Ok(context) => context,
        Err(error) => return unavailable(error),
    };
    let compute = wants_results(params.refresh.as_deref()).then_some(None);
    Json(insight_json(&state, &insight, &context, compute).await).into_response()
}

#[derive(Deserialize)]
struct InsightBody {
    #[serde(default, deserialize_with = "present")]
    query: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    name: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    derived_name: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    description: Option<Value>,
    tags: Option<Vec<String>>,
    favorited: Option<bool>,
    saved: Option<bool>,
    deleted: Option<bool>,
    dashboards: Option<Vec<i64>>,
}

/// Tells a field sent as `null` (`Some(Value::Null)`) from one not sent (`None`).
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn text(value: &Option<Value>) -> Option<Option<String>> {
    value
        .as_ref()
        .map(|value| value.as_str().map(str::to_owned))
}

fn new_short_id() -> String {
    crate::projects::new_key("")
        .unwrap_or_default()
        .chars()
        .take(8)
        .collect()
}

async fn create_insight(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<InsightBody>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Some(query) = body
        .query
        .clone()
        .filter(|query| query.as_object().is_some_and(|query| !query.is_empty()))
    else {
        return invalid(
            "query",
            "Creating an insight needs a query. Send a `query`, such as a TrendsQuery.",
        );
    };
    let mut db = state.db.clone();
    let now = now_ms();
    let created = toasty::create!(Insight {
        short_id: new_short_id(),
        project_id: project.id,
        name: text(&body.name).flatten(),
        derived_name: text(&body.derived_name).flatten(),
        description: text(&body.description).flatten(),
        query: wrap(query).to_string(),
        tags: json!(body.tags.clone().unwrap_or_default()).to_string(),
        favorited: body.favorited.unwrap_or(false),
        saved: body.saved.unwrap_or(true),
        deleted: false,
        created_at_ms: now,
        created_by: Some(user.id),
        last_modified_at_ms: now,
        last_modified_by: Some(user.id),
    })
    .exec(&mut db)
    .await;
    let insight = match created {
        Ok(insight) => insight,
        Err(error) => return unavailable(error),
    };
    if let Some(dashboards) = &body.dashboards
        && let Err(response) = set_dashboards(&mut db, &project, insight.id, dashboards).await
    {
        return response;
    }
    respond_insight(&state, &project, &insight, StatusCode::CREATED).await
}

async fn respond_insight(
    state: &AppState,
    project: &Project,
    insight: &Insight,
    status: StatusCode,
) -> Response {
    let mut db = state.db.clone();
    match context(&mut db, project).await {
        Ok(context) => (
            status,
            Json(insight_json(state, insight, &context, None).await),
        )
            .into_response(),
        Err(error) => unavailable(error),
    }
}

/// Makes `dashboards` the insight's exact set of dashboards: other tiles are removed, removed ones restored.
async fn set_dashboards(
    db: &mut toasty::Db,
    project: &Project,
    insight: i64,
    dashboards: &[i64],
) -> Result<(), Response> {
    let mut missing = Vec::new();
    for id in dashboards {
        if find_dashboard(db, project, &id.to_string()).await.is_err() {
            missing.push(id.to_string());
        }
    }
    if !missing.is_empty() {
        return Err(invalid(
            "dashboards",
            format!("Dashboard not found: {}", missing.join(", ")),
        ));
    }
    let tiles: Vec<DashboardTile> = DashboardTile::all()
        .exec(db)
        .await
        .map_err(unavailable)?
        .into_iter()
        .filter(|tile| tile.insight_id == Some(insight))
        .collect();
    for tile in tiles
        .iter()
        .filter(|tile| !dashboards.contains(&tile.dashboard_id) && !tile.deleted)
    {
        let mut tile = DashboardTile::filter_by_id(tile.id)
            .first()
            .exec(db)
            .await
            .map_err(unavailable)?
            .ok_or_else(not_found)?;
        toasty::update!(tile { deleted: true })
            .exec(db)
            .await
            .map_err(unavailable)?;
    }
    for &dashboard in dashboards {
        match tiles.iter().find(|tile| tile.dashboard_id == dashboard) {
            Some(tile) if tile.deleted => {
                let mut tile = DashboardTile::filter_by_id(tile.id)
                    .first()
                    .exec(db)
                    .await
                    .map_err(unavailable)?
                    .ok_or_else(not_found)?;
                toasty::update!(tile { deleted: false })
                    .exec(db)
                    .await
                    .map_err(unavailable)?;
            }
            Some(_) => {}
            None => {
                toasty::create!(DashboardTile {
                    dashboard_id: dashboard,
                    insight_id: Some(insight),
                    text: None,
                    layouts: "{}".to_owned(),
                    color: None,
                    deleted: false,
                })
                .exec(db)
                .await
                .map_err(unavailable)?;
            }
        }
    }
    Ok(())
}

async fn update_insight(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(body): Json<InsightBody>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let mut insight = match find_insight(&mut db, &project, &id).await {
        Ok(insight) => insight,
        Err(response) => return response,
    };
    let query = match &body.query {
        Some(query) if !query.as_object().is_some_and(|query| !query.is_empty()) => {
            return invalid(
                "query",
                "An insight needs a query: send one, or leave `query` out to keep it.",
            );
        }
        Some(query) => Some(wrap(query.clone()).to_string()),
        None => None,
    };
    let material = body.name.is_some() || body.description.is_some() || query.is_some();
    let now = now_ms();
    let update = toasty::update!(insight {
        name: text(&body.name).unwrap_or(insight.name.clone()),
        derived_name: text(&body.derived_name).unwrap_or(insight.derived_name.clone()),
        description: text(&body.description).unwrap_or(insight.description.clone()),
        query: query.unwrap_or(insight.query.clone()),
        tags: body
            .tags
            .as_ref()
            .map_or(insight.tags.clone(), |tags| json!(tags).to_string()),
        favorited: body.favorited.unwrap_or(insight.favorited),
        saved: body.saved.unwrap_or(true),
        deleted: body.deleted.unwrap_or(false),
        last_modified_at_ms: if material {
            now
        } else {
            insight.last_modified_at_ms
        },
        last_modified_by: if material {
            Some(user.id)
        } else {
            insight.last_modified_by
        },
    });
    if let Err(error) = update.exec(&mut db).await {
        return unavailable(error);
    }
    if body.deleted == Some(true) {
        if let Err(response) = set_dashboards(&mut db, &project, insight.id, &[]).await {
            return response;
        }
    } else if let Some(dashboards) = &body.dashboards
        && let Err(response) = set_dashboards(&mut db, &project, insight.id, dashboards).await
    {
        return response;
    }
    respond_insight(&state, &project, &insight, StatusCode::OK).await
}

/// Tiles in grid order: by `layouts.sm.y`, then `x`, then id.
fn ordered_tiles<'a>(
    context: &'a Context,
    dashboard: i64,
    live_insights: &HashMap<i64, Insight>,
) -> Vec<&'a DashboardTile> {
    let mut tiles: Vec<&DashboardTile> = context
        .tiles
        .iter()
        .filter(|tile| {
            tile.dashboard_id == dashboard
                && !tile.deleted
                && tile
                    .insight_id
                    .is_none_or(|insight| live_insights.contains_key(&insight))
        })
        .collect();
    let position = |tile: &&DashboardTile, axis: &str| {
        json_or(&tile.layouts, Value::Null)["sm"][axis]
            .as_i64()
            .unwrap_or(100)
    };
    tiles.sort_by_key(|tile| (position(tile, "y"), position(tile, "x"), tile.id));
    tiles
}

fn dashboard_basic(project: &Project, dashboard: &Dashboard, context: &Context) -> Value {
    json!({
        "id": dashboard.id,
        "name": dashboard.name,
        "description": dashboard.description,
        "pinned": dashboard.pinned,
        "created_at": iso(dashboard.created_at_ms),
        "created_by": user_basic(&context.users, dashboard.created_by),
        "last_accessed_at": null,
        "last_viewed_at": null,
        "is_shared": false,
        "deleted": dashboard.deleted,
        "creation_mode": "default",
        "tags": json_or(&dashboard.tags, json!([])),
        "user_access_level": "editor",
        "last_refresh": null,
        "team_id": project.number,
        "folder": null,
        "file_system_id": null,
        "file_system_path": null,
    })
}

async fn dashboard_json(
    state: &AppState,
    project: &Project,
    dashboard: &Dashboard,
    compute: bool,
) -> Response {
    let mut db = state.db.clone();
    let (context, insights) = match (
        context(&mut db, project).await,
        project_insights(&mut db, project).await,
    ) {
        (Ok(context), Ok(insights)) => (context, insights),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    let insights: HashMap<i64, Insight> = insights
        .into_iter()
        .map(|insight| (insight.id, insight))
        .collect();
    let filters = json_or(&dashboard.filters, json!({}));
    let mut tiles = Vec::new();
    for (order, tile) in ordered_tiles(&context, dashboard.id, &insights)
        .iter()
        .enumerate()
    {
        let insight = match tile.insight_id.and_then(|id| insights.get(&id)) {
            Some(insight) => {
                insight_json(state, insight, &context, compute.then_some(Some(&filters))).await
            }
            None => Value::Null,
        };
        let last_refresh = insight.get("last_refresh").cloned().unwrap_or(Value::Null);
        tiles.push(json!({
            "id": tile.id,
            "insight": insight,
            "text": tile.text.as_ref().map(|body| json!({
                "id": tile.id, "body": body, "agent_context": null, "created_by": null,
                "last_modified_by": null, "last_modified_at": null, "team": project.number, "dashboard_tiles": [],
            })),
            "button_tile": null,
            "widget": null,
            "layouts": json_or(&tile.layouts, json!({})),
            "color": tile.color,
            "filters_overrides": null,
            "show_description": null,
            "transparent_background": null,
            "group_key": null,
            "badge": null,
            "order": order,
            "last_refresh": last_refresh,
            "is_cached": false,
        }));
    }
    let mut body = dashboard_basic(project, dashboard, &context);
    let object = body.as_object_mut().expect("built as an object");
    let persisted = (filters
        .as_object()
        .is_some_and(|filters| !filters.is_empty()))
    .then(|| filters.clone());
    for (key, value) in [
        ("filters", filters),
        ("variables", Value::Null),
        ("breakdown_colors", json!([])),
        ("data_color_theme_id", Value::Null),
        ("persisted_filters", persisted.unwrap_or(Value::Null)),
        ("persisted_variables", Value::Null),
        ("quick_filter_ids", json!([])),
        ("customization", json!({})),
        ("tiles", Value::Array(tiles)),
    ] {
        object.insert(key.into(), value);
    }
    Json(body).into_response()
}

async fn list_dashboards(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(params): Query<ListParams>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let context = match context(&mut db, &project).await {
        Ok(context) => context,
        Err(error) => return unavailable(error),
    };
    let mut dashboards: Vec<Dashboard> = match Dashboard::all().exec(&mut db).await {
        Ok(dashboards) => dashboards
            .into_iter()
            .filter(|dashboard| dashboard.project_id == project.id && !dashboard.deleted)
            .collect(),
        Err(error) => return unavailable(error),
    };
    let search = params.search.as_deref().map(str::to_lowercase);
    dashboards.retain(|dashboard| {
        (truthy(params.pinned.as_deref()) != Some(true) || dashboard.pinned)
            && search.as_ref().is_none_or(|search| {
                format!(
                    "{} {} {}",
                    dashboard.name.clone().unwrap_or_default(),
                    dashboard.description,
                    dashboard.tags
                )
                .to_lowercase()
                .contains(search.as_str())
            })
    });
    dashboards.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then(a.name.cmp(&b.name))
            .then(a.id.cmp(&b.id))
    });
    let (limit, offset) = window(&params);
    let rows = dashboards
        .iter()
        .skip(offset)
        .take(limit)
        .map(|dashboard| dashboard_basic(&project, dashboard, &context))
        .collect();
    page(
        &format!("/api/projects/{}/dashboards/", project.number),
        &params,
        dashboards.len(),
        rows,
    )
    .into_response()
}

async fn get_dashboard(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Query(params): Query<ItemParams>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    match find_dashboard(&mut db, &project, &id).await {
        Ok(dashboard) => {
            dashboard_json(
                &state,
                &project,
                &dashboard,
                wants_results(params.refresh.as_deref()),
            )
            .await
        }
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct DashboardBody {
    #[serde(default, deserialize_with = "present")]
    name: Option<Value>,
    description: Option<String>,
    pinned: Option<bool>,
    tags: Option<Vec<String>>,
    filters: Option<Value>,
    deleted: Option<bool>,
    tiles: Option<Vec<Value>>,
}

async fn create_dashboard(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<DashboardBody>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let created = toasty::create!(Dashboard {
        project_id: project.id,
        name: text(&body.name).flatten(),
        description: body.description.clone().unwrap_or_default(),
        pinned: body.pinned.unwrap_or(false),
        tags: json!(body.tags.clone().unwrap_or_default()).to_string(),
        filters: body
            .filters
            .clone()
            .filter(Value::is_object)
            .unwrap_or(json!({}))
            .to_string(),
        deleted: false,
        created_at_ms: now_ms(),
        created_by: Some(user.id),
    })
    .exec(&mut db)
    .await;
    match created {
        Ok(dashboard) => {
            let response = dashboard_json(&state, &project, &dashboard, false).await;
            (StatusCode::CREATED, response).into_response()
        }
        Err(error) => unavailable(error),
    }
}

async fn update_dashboard(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(body): Json<DashboardBody>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let mut dashboard = match find_dashboard(&mut db, &project, &id).await {
        Ok(dashboard) => dashboard,
        Err(response) => return response,
    };
    let update = toasty::update!(dashboard {
        name: text(&body.name).unwrap_or(dashboard.name.clone()),
        description: body
            .description
            .clone()
            .unwrap_or(dashboard.description.clone()),
        pinned: body.pinned.unwrap_or(dashboard.pinned),
        tags: body
            .tags
            .as_ref()
            .map_or(dashboard.tags.clone(), |tags| json!(tags).to_string()),
        filters: body
            .filters
            .clone()
            .filter(Value::is_object)
            .map_or(dashboard.filters.clone(), |filters| filters.to_string()),
        deleted: body.deleted.unwrap_or(false),
    });
    if let Err(error) = update.exec(&mut db).await {
        return unavailable(error);
    }
    for change in body.tiles.iter().flatten() {
        if let Err(response) = update_tile(&mut db, dashboard.id, change).await {
            return response;
        }
    }
    if body.deleted == Some(true) {
        return Json(json!({ "id": dashboard.id, "deleted": true })).into_response();
    }
    dashboard_json(&state, &project, &dashboard, false).await
}

/// One `tiles` item of a dashboard PATCH: edits a tile's layout, colour or text, removes it, or adds a text tile.
async fn update_tile(db: &mut toasty::Db, dashboard: i64, change: &Value) -> Result<(), Response> {
    let body = change
        .get("text")
        .and_then(|text| text.get("body"))
        .and_then(Value::as_str);
    let layouts = change.get("layouts").filter(|layouts| layouts.is_object());
    let Some(id) = change.get("id").and_then(Value::as_i64) else {
        if let Some(body) = body {
            create_text(
                db,
                dashboard,
                body,
                layouts,
                change.get("color").and_then(Value::as_str),
            )
            .await?;
        }
        return Ok(());
    };
    let mut tile = DashboardTile::filter_by_id(id)
        .first()
        .exec(db)
        .await
        .map_err(unavailable)?
        .filter(|tile| tile.dashboard_id == dashboard)
        .ok_or_else(|| invalid("tiles", format!("Tile {id} isn't on this dashboard.")))?;
    let color = match change.get("color") {
        Some(Value::String(color)) => Some(color.clone()),
        Some(_) => None,
        None => tile.color.clone(),
    };
    toasty::update!(tile {
        layouts: layouts.map_or(tile.layouts.clone(), Value::to_string),
        color: color,
        text: body.map(str::to_owned).or(tile.text.clone()),
        deleted: change
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(tile.deleted),
    })
    .exec(db)
    .await
    .map_err(unavailable)
}

async fn create_text(
    db: &mut toasty::Db,
    dashboard: i64,
    body: &str,
    layouts: Option<&Value>,
    color: Option<&str>,
) -> Result<DashboardTile, Response> {
    if body.is_empty() || body.chars().count() > 4_000 {
        return Err(invalid("body", "A text tile holds 1 to 4,000 characters."));
    }
    toasty::create!(DashboardTile {
        dashboard_id: dashboard,
        insight_id: None,
        text: Some(body.to_owned()),
        layouts: layouts.map_or_else(|| "{}".to_owned(), Value::to_string),
        color: color.map(str::to_owned),
        deleted: false,
    })
    .exec(db)
    .await
    .map_err(unavailable)
}

#[derive(Deserialize)]
struct AddInsight {
    insight_id: i64,
}

async fn add_insight(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(body): Json<AddInsight>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let dashboard = match find_dashboard(&mut db, &project, &id).await {
        Ok(dashboard) => dashboard,
        Err(response) => return response,
    };
    if let Err(response) = find_insight(&mut db, &project, &body.insight_id.to_string()).await {
        return response;
    }
    let tiles = match DashboardTile::filter_by_dashboard_id(dashboard.id)
        .exec(&mut db)
        .await
    {
        Ok(tiles) => tiles,
        Err(error) => return unavailable(error),
    };
    let tile = match tiles
        .into_iter()
        .find(|tile| tile.insight_id == Some(body.insight_id))
    {
        Some(mut tile) => {
            if let Err(error) = toasty::update!(tile { deleted: false }).exec(&mut db).await {
                return unavailable(error);
            }
            tile
        }
        None => {
            match toasty::create!(DashboardTile {
                dashboard_id: dashboard.id,
                insight_id: Some(body.insight_id),
                text: None,
                layouts: "{}".to_owned(),
                color: None,
                deleted: false,
            })
            .exec(&mut db)
            .await
            {
                Ok(tile) => tile,
                Err(error) => return unavailable(error),
            }
        }
    };
    Json(json!({ "id": tile.id, "dashboard_id": dashboard.id, "deleted": false })).into_response()
}

#[derive(Deserialize)]
struct DeleteTile {
    tile_id: i64,
}

async fn delete_tile(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(body): Json<DeleteTile>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let dashboard = match find_dashboard(&mut db, &project, &id).await {
        Ok(dashboard) => dashboard,
        Err(response) => return response,
    };
    let change = json!({ "id": body.tile_id, "deleted": true });
    match update_tile(&mut db, dashboard.id, &change).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct TextTile {
    body: String,
    layouts: Option<Value>,
    color: Option<String>,
}

async fn create_text_tile(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(body): Json<TextTile>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let dashboard = match find_dashboard(&mut db, &project, &id).await {
        Ok(dashboard) => dashboard,
        Err(response) => return response,
    };
    match create_text(&mut db, dashboard.id, &body.body, body.layouts.as_ref(), body.color.as_deref()).await {
        Ok(tile) => (
            StatusCode::CREATED,
            Json(json!({
                "id": tile.id,
                "insight": null,
                "text": { "id": tile.id, "body": tile.text, "agent_context": null, "team": project.number },
                "layouts": json_or(&tile.layouts, json!({})),
                "color": tile.color,
                "order": null,
                "last_refresh": null,
                "is_cached": false,
            })),
        )
            .into_response(),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct RunParams {
    output_format: Option<String>,
    tile_ids: Option<String>,
    max_result_chars: Option<usize>,
}

/// Every insight tile's results, computed now: `optimized` (the default) gives them as text, cut to size.
async fn run_insights(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Query(params): Query<RunParams>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let dashboard = match find_dashboard(&mut db, &project, &id).await {
        Ok(dashboard) => dashboard,
        Err(response) => return response,
    };
    let (context, insights) = match (
        context(&mut db, &project).await,
        project_insights(&mut db, &project).await,
    ) {
        (Ok(context), Ok(insights)) => (context, insights),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    let insights: HashMap<i64, Insight> = insights
        .into_iter()
        .map(|insight| (insight.id, insight))
        .collect();
    let tiles = ordered_tiles(&context, dashboard.id, &insights);
    let wanted: Option<Vec<i64>> = params.tile_ids.as_deref().map(|ids| {
        ids.split(',')
            .filter_map(|id| id.trim().parse().ok())
            .collect()
    });
    if let Some(wanted) = &wanted
        && let Some(unknown) = wanted
            .iter()
            .find(|id| !tiles.iter().any(|tile| tile.id == **id))
    {
        return invalid(
            "tile_ids",
            format!("Tile {unknown} isn't on this dashboard."),
        );
    }
    let optimized = params.output_format.as_deref() != Some("json");
    let limit = params.max_result_chars.unwrap_or(DEFAULT_RESULT_CHARS);
    let filters = json_or(&dashboard.filters, json!({}));
    let mut results = Vec::new();
    for (order, tile) in tiles.iter().enumerate() {
        let Some(insight) = tile.insight_id.and_then(|id| insights.get(&id)) else {
            continue;
        };
        if wanted
            .as_ref()
            .is_some_and(|wanted| !wanted.contains(&tile.id))
        {
            continue;
        }
        let mut full = insight_json(&state, insight, &context, Some(Some(&filters))).await;
        let result = if optimized {
            let text = full["result"].to_string();
            json!(if text.chars().count() > limit {
                format!("{}…", text.chars().take(limit).collect::<String>())
            } else {
                text
            })
        } else {
            full["result"].take()
        };
        let mut summary = Map::new();
        for key in [
            "id",
            "short_id",
            "name",
            "derived_name",
            "warnings",
            "user_access_level",
        ] {
            summary.insert(key.into(), full[key].clone());
        }
        summary.insert("result".into(), result);
        results.push(json!({
            "id": tile.id,
            "insight": summary,
            "order": order,
            "last_refresh": full["last_refresh"],
            "is_cached": false,
        }));
    }
    Json(json!({ "results": results })).into_response()
}
