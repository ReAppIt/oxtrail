//! The dashboard's REST API, in PostHog's shapes: `{ "results": [...], "next": <url or null> }` lists.
//! Every route needs a signed-in user; every project is visible to every user.

mod annotations;
pub(crate) mod definitions;
mod flags;
pub(crate) mod insights;
pub(crate) mod rows;
pub(crate) mod taxonomy;

use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::auth::{CurrentUser, problem};
use crate::http::AppState;
use crate::models::{PersonDistinctId, Project};
use crate::{organization, projects, retention};
use rows::{Row, cursor_after, iso};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
/// The most distinct IDs of a person one statement of the events list reads, one by one.
const PERSON_BRANCHES: usize = 50;
/// The most distinct IDs of a person the events list reads one by one; past it, one scan of the project.
const PERSON_IDS: usize = 1_000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(insights::routes())
        .merge(annotations::routes())
        .merge(flags::routes())
        .merge(definitions::routes())
        .merge(crate::groups::api::routes())
        .merge(crate::surveys::api::routes())
        .route("/api/organizations/", get(list_organizations))
        .route("/api/organizations/{organization}/", get(get_organization))
        .route(
            "/api/organizations/{organization}/projects/",
            get(list_projects_of_organization),
        )
        .route(
            "/api/organizations/{organization}/projects/{project}/",
            get(get_project_of_organization).patch(update_project_of_organization),
        )
        .route("/api/geoip/", get(geoip))
        .route("/api/projects/", get(list_projects).post(create_project))
        .route(
            "/api/projects/{project}/",
            get(get_project).patch(update_project),
        )
        .route("/api/projects/{project}/reset_token/", patch(reset_token))
        .route("/api/projects/{project}/events/", get(list_events))
        .route("/api/projects/{project}/persons/", get(list_persons))
        .route("/api/projects/{project}/persons/{person}/", get(get_person))
        .route(
            "/api/projects/{project}/mcp_tools/read_taxonomy/",
            post(taxonomy::read),
        )
        .route("/api/projects/{project}/integrations/", get(nothing))
        .route(
            "/api/projects/{project}/business_knowledge/sources/availability/",
            get(nothing),
        )
        .route(
            "/api/projects/{project}/data_catalog/metric_availability/",
            get(nothing),
        )
        .route(
            "/api/projects/{project}/mcp_server_installations/available_tools/",
            get(nothing),
        )
}

/// A project, with the PostHog fields its MCP server reads; projects have no timezone setting yet.
pub(crate) fn project_json(project: &Project) -> Value {
    json!({
        "id": project.number,
        "uuid": project.id,
        "project_id": project.number,
        "organization": organization::ID,
        "name": project.name,
        "api_token": project.api_token,
        "timezone": "UTC",
        "week_start_day": 0,
        "test_account_filters": [],
        "test_account_filters_default_checked": false,
        "session_recording_opt_in": project.session_recording_opt_in.unwrap_or(false),
        "capture_console_log_opt_in": project.capture_console_log_opt_in.unwrap_or(true),
        "session_recording_retention_period": retention::recording_period(project),
        "logs_settings": project
            .logs_retention_days
            .map(|days| json!({ "retention_days": days })),
        // Every `$exception` becomes an issue; the SDKs' remote config still leaves autocapture off.
        "autocapture_exceptions_opt_in": true,
        "autocapture_opt_out": false,
        "autocapture_web_vitals_opt_in": project.autocapture_web_vitals_opt_in.unwrap_or(false),
        "autocapture_web_vitals_allowed_metrics": web_vitals_metrics(project),
        "capture_performance_opt_in": false,
        "heatmaps_opt_in": false,
        "surveys_opt_in": project.surveys_opt_in.unwrap_or(false),
        "created_at": iso(project.created_at_ms),
    })
}

/// The web vitals posthog-js may capture, as a JSON array; `null` for all of them.
pub(crate) fn web_vitals_metrics(project: &Project) -> Value {
    project
        .autocapture_web_vitals_allowed_metrics
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

/// The metrics `autocapture_web_vitals_allowed_metrics` may name.
const WEB_VITALS: [&str; 4] = ["LCP", "CLS", "FCP", "INP"];

/// The stored text of `autocapture_web_vitals_allowed_metrics` (`None`: all), or why it's refused.
fn web_vitals_setting(value: &Value) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::Array(items)
            if items
                .iter()
                .all(|item| item.as_str().is_some_and(|name| WEB_VITALS.contains(&name))) =>
        {
            Ok(Some(value.to_string()))
        }
        _ => Err("autocapture_web_vitals_allowed_metrics must be null or a list of LCP, CLS, FCP and INP.".into()),
    }
}

/// Empty answers to what PostHog's MCP server looks up around a tool call: integrations,
/// knowledge sources, saved metrics and third-party tools, which Oxtrail has none of.
async fn nothing(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    uri: Uri,
) -> Response {
    if let Err(response) = find_project(&state, &project).await {
        return response;
    }
    let path = uri.path();
    Json(if path.ends_with("/sources/availability/") {
        json!({ "has_sources": false, "has_repositories": false })
    } else if path.ends_with("/metric_availability/") {
        json!({ "has_metrics": false })
    } else if path.ends_with("/available_tools/") {
        json!({ "servers": [] })
    } else {
        json!({ "count": 0, "next": null, "previous": null, "results": [] })
    })
    .into_response()
}

/// PostHog's 404 for an `/api/` path Oxtrail doesn't serve, naming what the path is for.
pub fn not_served(path: &str) -> Response {
    let segments: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .skip(1)
        .filter(|segment| !segment.is_empty())
        .collect();
    // `projects/:id/feature_flags/...` is about feature flags, `users/...` about users.
    let rest = match segments.as_slice() {
        ["projects" | "environments" | "organizations", _, rest @ ..] if !rest.is_empty() => rest,
        rest => rest,
    };
    // A flag's id or key sits between `feature_flags` and what is asked of it.
    let flag_key = match rest {
        ["feature_flags", key, _, ..] if *key != "copy_flags" => Some(1),
        _ => None,
    };
    let words: Vec<String> = rest
        .iter()
        .enumerate()
        .filter(|(index, segment)| Some(*index) != flag_key && !is_identifier(segment))
        .map(|(_, segment)| segment)
        .map(|segment| segment.replace(['_', '-'], " "))
        .collect();
    let feature = match words.first().map(String::as_str) {
        None => "this path".to_owned(),
        Some("mcp tools") => format!("the {} MCP tool", words[1..].join(" ")),
        Some("early access feature") => "early access features".to_owned(),
        Some("hog functions") => "data pipelines (hog functions)".to_owned(),
        Some("alerts") => "insight alerts".to_owned(),
        Some("groups types") => "groups".to_owned(),
        Some("session recording playlists") => "recording playlists".to_owned(),
        Some("members") if segments.first() == Some(&"organizations") => {
            "organization members".to_owned()
        }
        Some("surveys") => match words.get(1).map(String::as_str) {
            Some("summarize responses" | "summary headline") => "survey summaries".to_owned(),
            Some("generate translations") => "survey translations".to_owned(),
            Some("archive response" | "unarchive response") => {
                "archived survey responses".to_owned()
            }
            Some(other) => format!("survey {other}"),
            None => "surveys".to_owned(),
        },
        Some("external surveys") => "hosted surveys".to_owned(),
        Some("change feed") => "the change feed".to_owned(),
        Some(_) => words.join(" "),
    };
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "type": "invalid_request",
            "code": "not_found",
            "detail": format!("Oxtrail doesn't serve {feature} yet."),
            "attr": null,
        })),
    )
        .into_response()
}

/// An id in a path: a number, a UUID, `@current` or `@me`.
fn is_identifier(segment: &str) -> bool {
    segment.starts_with('@')
        || segment.bytes().all(|byte| byte.is_ascii_digit())
        || uuid::Uuid::parse_str(segment).is_ok()
}

async fn list_organizations(_: CurrentUser) -> Json<Value> {
    Json(json!({ "results": [organization::basic_json()], "next": null }))
}

async fn get_organization(_: CurrentUser, Path(id): Path<String>) -> Response {
    if organization::matches(&id) {
        Json(organization::json()).into_response()
    } else {
        problem(
            StatusCode::NOT_FOUND,
            "not_found",
            "There is no such organization.",
        )
    }
}

async fn list_projects_of_organization(
    user: CurrentUser,
    state: State<AppState>,
    Path(id): Path<String>,
) -> Response {
    if organization::matches(&id) {
        list_projects(user, state).await
    } else {
        no_organization()
    }
}

fn no_organization() -> Response {
    problem(
        StatusCode::NOT_FOUND,
        "not_found",
        "There is no such organization.",
    )
}

async fn get_project_of_organization(
    user: CurrentUser,
    state: State<AppState>,
    Path((organization, project)): Path<(String, String)>,
) -> Response {
    if !organization::matches(&organization) {
        return no_organization();
    }
    get_project(user, state, Path(project)).await
}

async fn update_project_of_organization(
    user: CurrentUser,
    state: State<AppState>,
    Path((organization, project)): Path<(String, String)>,
    changes: Json<ProjectChanges>,
) -> Response {
    if !organization::matches(&organization) {
        return no_organization();
    }
    update_project(user, state, Path(project), changes).await
}

/// The `OXTRAIL_GEOIP_DB` database in use: `{"database": null}` when there is none.
async fn geoip(_: CurrentUser, State(state): State<AppState>) -> Response {
    Json(json!({ "database": state.geoip.describe() })).into_response()
}

async fn list_projects(_: CurrentUser, State(state): State<AppState>) -> Response {
    let mut db = state.db.clone();
    match projects::list(&mut db).await {
        Ok(projects) => {
            let results: Vec<Value> = projects.iter().map(project_json).collect();
            Json(json!({ "results": results, "next": null })).into_response()
        }
        Err(error) => unavailable(error),
    }
}

#[derive(Deserialize)]
struct NewProject {
    name: String,
}

async fn create_project(
    _: CurrentUser,
    State(state): State<AppState>,
    Json(body): Json<NewProject>,
) -> Response {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "Enter a name of up to 100 characters.",
        );
    }
    let mut db = state.db.clone();
    match projects::create(&mut db, name).await {
        Ok(project) => (StatusCode::CREATED, Json(project_json(&project))).into_response(),
        Err(error) => unavailable(error),
    }
}

async fn get_project(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Response {
    match find_project(&state, &project).await {
        Ok(project) => Json(project_json(&project)).into_response(),
        Err(response) => response,
    }
}

/// What PATCH may change on a project, as PostHog's `projects` API names it.
#[derive(Deserialize)]
struct ProjectChanges {
    name: Option<String>,
    session_recording_opt_in: Option<bool>,
    capture_console_log_opt_in: Option<bool>,
    session_recording_retention_period: Option<String>,
    autocapture_web_vitals_opt_in: Option<bool>,
    surveys_opt_in: Option<bool>,
    /// `null` means all four.
    #[serde(default, deserialize_with = "present")]
    autocapture_web_vitals_allowed_metrics: Option<Value>,
    /// `null` clears it; of the object, only `retention_days` is kept.
    #[serde(default, deserialize_with = "present")]
    logs_settings: Option<Value>,
}

/// A field that was sent, `null` included.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// The logs retention `logs_settings` asks for (`None`: the default), or PostHog's refusal.
fn logs_retention(settings: &Value) -> Result<Option<i64>, String> {
    let days = match settings {
        Value::Null => return Ok(None),
        Value::Object(settings) => settings.get("retention_days").unwrap_or(&Value::Null),
        _ => return Err("logs_settings must be an object or null.".into()),
    };
    match days {
        Value::Null => Ok(None),
        Value::Number(number) => {
            let days = number
                .as_i64()
                .ok_or_else(|| "retention_days must be an integer".to_owned())?;
            match retention::logs_days_error(days) {
                Some(error) => Err(error),
                None => Ok(Some(days)),
            }
        }
        _ => Err("retention_days must be an integer".into()),
    }
}

async fn update_project(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(changes): Json<ProjectChanges>,
) -> Response {
    let mut project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let name = match changes.name.map(|name| name.trim().to_owned()) {
        Some(name) if name.is_empty() => {
            return problem(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "The name can't be empty.",
            );
        }
        Some(name) => name,
        None => project.name.clone(),
    };
    let recording = changes
        .session_recording_opt_in
        .or(project.session_recording_opt_in);
    let console = changes
        .capture_console_log_opt_in
        .or(project.capture_console_log_opt_in);
    let recording_period = match changes.session_recording_retention_period {
        Some(period) if retention::recording_days(&period).is_none() => {
            let options: Vec<String> = retention::RECORDING_PERIODS
                .iter()
                .map(|(name, _)| format!("'{name}'"))
                .collect();
            return problem(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                &format!(
                    "Must provide a valid retention period. Options are: [{}].",
                    options.join(", ")
                ),
            );
        }
        Some(period) => Some(period),
        None => project.session_recording_retention_period.clone(),
    };
    let logs_days = match changes.logs_settings.as_ref().map(logs_retention) {
        Some(Ok(days)) => days,
        Some(Err(error)) => return problem(StatusCode::BAD_REQUEST, "invalid_input", &error),
        None => project.logs_retention_days,
    };
    let web_vitals = changes
        .autocapture_web_vitals_opt_in
        .or(project.autocapture_web_vitals_opt_in);
    let surveys = changes.surveys_opt_in.or(project.surveys_opt_in);
    let web_vitals_metrics = match changes
        .autocapture_web_vitals_allowed_metrics
        .as_ref()
        .map(web_vitals_setting)
    {
        Some(Ok(metrics)) => metrics,
        Some(Err(error)) => return problem(StatusCode::BAD_REQUEST, "invalid_input", &error),
        None => project.autocapture_web_vitals_allowed_metrics.clone(),
    };
    let mut db = state.db.clone();
    let updated = toasty::update!(project {
        name: name,
        session_recording_opt_in: recording,
        capture_console_log_opt_in: console,
        session_recording_retention_period: recording_period,
        logs_retention_days: logs_days,
        autocapture_web_vitals_opt_in: web_vitals,
        autocapture_web_vitals_allowed_metrics: web_vitals_metrics,
        surveys_opt_in: surveys,
    })
    .exec(&mut db)
    .await;
    state.tokens.forget_project(project.id);
    match updated {
        Ok(()) => Json(project_json(&project)).into_response(),
        Err(error) => unavailable(error),
    }
}

/// PostHog's `PATCH /api/projects/:id/reset_token/` (admins): a new token, the old one refused at once.
async fn reset_token(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Response {
    if !user.is_admin {
        return problem(
            StatusCode::FORBIDDEN,
            "admin_only",
            "Only an admin can do this.",
        );
    }
    let mut project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let token = match projects::new_api_token() {
        Ok(token) => token,
        Err(error) => return unavailable(error),
    };
    let mut db = state.db.clone();
    let updated = toasty::update!(project { api_token: token })
        .exec(&mut db)
        .await;
    state.tokens.forget_project(project.id);
    match updated {
        Ok(()) => Json(project_json(&project)).into_response(),
        Err(error) => unavailable(error),
    }
}

/// `@current` in a project path with `?token=` (or `api_key`) is that token's project, as PostHog scopes the
/// SDKs' requests; a token of no project names no project, so the route answers as for any unknown one.
/// Runs before routing.
pub async fn current_by_token(
    State(state): State<AppState>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let uri = request.uri();
    let mut segments: Vec<&str> = uri.path().split('/').collect();
    let current = matches!(
        segments.as_slice(),
        ["", "api", "projects" | "environments", "@current", ..]
    );
    let token = uri.query().filter(|_| current).and_then(|query| {
        form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "token" || key == "api_key")
            .map(|(_, token)| token.into_owned())
    });
    let Some(token) = token else {
        return next.run(request).await;
    };
    let project = match state.tokens.project_id(&token).await {
        Ok(project) => project.unwrap_or(uuid::Uuid::nil()).to_string(),
        Err(error) => return unavailable(error),
    };
    segments[3] = &project;
    let path = segments.join("/");
    let target = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    if let Ok(target) = target.parse() {
        *request.uri_mut() = target;
    }
    next.run(request).await
}

/// The project a path names: by its number, its UUID, or `@current` (the first, `@me`'s `team`).
pub(crate) async fn find_project(state: &AppState, id: &str) -> Result<Project, Response> {
    let not_found = || {
        problem(
            StatusCode::NOT_FOUND,
            "not_found",
            "There is no such project.",
        )
    };
    let mut db = state.db.clone();
    let found = if id == "@current" {
        projects::list(&mut db)
            .await
            .map_err(unavailable)?
            .into_iter()
            .next()
    } else if !id.is_empty() && id.len() <= 18 && id.bytes().all(|byte| byte.is_ascii_digit()) {
        let number: i64 = id.parse().map_err(|_| not_found())?;
        Project::filter_by_number(number)
            .first()
            .exec(&mut db)
            .await
            .map_err(unavailable)?
    } else {
        let id = uuid::Uuid::parse_str(id).map_err(|_| not_found())?;
        Project::filter_by_id(id)
            .first()
            .exec(&mut db)
            .await
            .map_err(unavailable)?
    };
    found.ok_or_else(not_found)
}

#[derive(Deserialize)]
struct EventFilters {
    event: Option<String>,
    distinct_id: Option<String>,
    person_id: Option<uuid::Uuid>,
    /// Only events after this time (exclusive), as PostHog takes it: RFC 3339 or a UTC date-time.
    after: Option<String>,
    /// Only events before this time (exclusive).
    before: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
    /// PostHog's property filters as JSON, such as `[{"key": "$group_0", "value": "acme", "type": "event"}]`.
    properties: Option<String>,
}

/// Newest first. A person filter covers every distinct ID merged into that person, each read on its own
/// ([`PERSON_BRANCHES`] to a statement, merged here) up to [`PERSON_IDS`] of them. `next` is the request
/// with every parameter it had and a new `cursor`.
async fn list_events(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(filters): Query<EventFilters>,
    RawQuery(raw): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let limit = filters.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let mut range = [None, None];
    for (slot, (name, value)) in range
        .iter_mut()
        .zip([("after", &filters.after), ("before", &filters.before)])
    {
        if let Some(value) = value {
            match crate::intake::time::parse_lenient(value) {
                Some(ms) => *slot = Some(ms),
                None => {
                    return problem(
                        StatusCode::BAD_REQUEST,
                        &format!("invalid_{name}"),
                        &format!("`{name}` must be a date and time, such as 2026-12-01T10:00:00Z."),
                    );
                }
            }
        }
    }
    let mut filter = crate::query::filters::Sql::new(project.id);
    let condition = match filters
        .properties
        .as_deref()
        .map(serde_json::from_str::<Value>)
    {
        None => Ok(None),
        Some(Ok(properties)) => crate::query::filters::filter_budget([&properties])
            .and_then(|()| filter.condition(&properties)),
        Some(Err(_)) => Err(crate::query::QueryError::new("Properties are unparsable!")),
    };
    let condition = match condition {
        Ok(condition) => condition,
        Err(error) => return crate::query::Failure::Invalid(error).into_response(),
    };
    let select = events_select(&filter.group_joins("e"));
    let mut terms = String::new();
    if let Some(condition) = condition {
        terms += &format!(" AND {condition}");
    }
    let mut binds = filter.binds;
    if let Some(event) = &filters.event {
        terms += &format!(" AND e.event = {}", binds.text(event));
    }
    if let Some(distinct_id) = &filters.distinct_id {
        terms += &format!(" AND e.distinct_id = {}", binds.text(distinct_id));
    }
    if let [Some(after), _] = range {
        terms += &format!(" AND e.timestamp_ms > {}", binds.int(after));
    }
    if let [_, Some(before)] = range {
        terms += &format!(" AND e.timestamp_ms < {}", binds.int(before));
    }
    if let Some((ms, id)) = filters.cursor.as_deref().and_then(cursor_after) {
        let (ms, id) = (binds.int(ms), binds.uuid(id));
        terms +=
            &format!(" AND (e.timestamp_ms < {ms} OR (e.timestamp_ms = {ms} AND e.uuid < {id}))");
    }
    let order = newest_first(limit + 1);
    let rows = match filters.person_id {
        None => {
            binds
                .query(
                    &state.db,
                    &format!("{select}{terms}{order}"),
                    rows::EVENT_COLUMNS,
                )
                .await
        }
        Some(person) => {
            let mut db = state.db.clone();
            let distinct_ids: Vec<String> = match PersonDistinctId::filter_by_person_id(person)
                .exec(&mut db)
                .await
            {
                Ok(links) => links
                    .into_iter()
                    .filter(|link| link.project_id == project.id)
                    .map(|link| link.distinct_id)
                    .collect(),
                Err(error) => return unavailable(error),
            };
            if distinct_ids.is_empty() {
                return Json(json!({ "results": [], "next": null })).into_response();
            } else if distinct_ids.len() > PERSON_IDS {
                let sql = format!(
                    "{select} AND d.person_id = {}{terms}{order}",
                    binds.uuid(person)
                );
                binds.query(&state.db, &sql, rows::EVENT_COLUMNS).await
            } else {
                let mut merged = Vec::new();
                for chunk in distinct_ids.chunks(PERSON_BRANCHES) {
                    let mut binds = binds.clone();
                    let ids: Vec<String> = chunk.iter().map(|id| binds.text(id)).collect();
                    let sql = by_distinct_ids(&select, &terms, &ids, limit + 1);
                    match binds.query(&state.db, &sql, rows::EVENT_COLUMNS).await {
                        Ok(rows) => merged.extend(rows),
                        Err(error) => return unavailable(error),
                    }
                }
                merged.sort_by_key(|row| std::cmp::Reverse((row.int(3), row.uuid(0))));
                merged.truncate(limit + 1);
                Ok(merged)
            }
        }
    };
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let has_more = rows.len() > limit;
    let results: Vec<Value> = rows.iter().take(limit).map(event_json).collect();
    let next = has_more.then(|| {
        let last = &rows[limit - 1];
        let mut query = form_urlencoded::Serializer::new(String::new());
        let given = form_urlencoded::parse(raw.as_deref().unwrap_or_default().as_bytes());
        query.extend_pairs(given.filter(|(key, _)| key != "cursor"));
        query.append_pair("cursor", &format!("{}_{}", last.int(3), last.uuid(0)));
        format!(
            "/api/projects/{}/events/?{}",
            project.number,
            query.finish()
        )
    });
    Json(json!({ "results": results, "next": next })).into_response()
}

/// The events list's rows ([`rows::EVENT_COLUMNS`]) of project `?1`, before its other conditions.
fn events_select(group_joins: &str) -> String {
    format!(
        "SELECT e.uuid AS uuid, e.event AS event, e.distinct_id AS distinct_id, \
         e.timestamp_ms AS timestamp_ms, e.properties AS properties, \
         p.id AS person_id, p.properties AS person_properties, p.is_identified AS is_identified \
         FROM events e \
         LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id \
         LEFT JOIN people p ON p.id = d.person_id{group_joins} \
         WHERE e.project_id = ?1"
    )
}

/// The order the event indexes keep, so the list reads no more than `rows` and sorts nothing.
fn newest_first(rows: usize) -> String {
    format!(" ORDER BY e.timestamp_ms DESC, e.uuid DESC LIMIT {rows}")
}

/// The newest `rows` of `select … terms` over the distinct IDs bound at `ids`: one walk of the
/// distinct-ID index per ID, merged; Turso seeks no index once per value of an `IN` list.
fn by_distinct_ids(select: &str, terms: &str, ids: &[String], rows: usize) -> String {
    let order = newest_first(rows);
    let branches: Vec<String> = ids
        .iter()
        .map(|id| format!("SELECT * FROM ({select} AND e.distinct_id = {id}{terms}{order})"))
        .collect();
    format!(
        "SELECT * FROM ({}) ORDER BY timestamp_ms DESC, uuid DESC LIMIT {rows}",
        branches.join(" UNION ALL ")
    )
}

fn event_json(row: &Row) -> Value {
    let properties = row.object(4);
    let person = row.optional_uuid(5).map(|id| {
        let person_properties = row.object(6);
        json!({
            "id": id,
            "name": display_name(&person_properties, &row.text(2)),
            "is_identified": row.flag(7),
        })
    });
    json!({
        "id": row.uuid(0),
        "event": row.text(1),
        "distinct_id": row.text(2),
        "timestamp": iso(row.int(3)),
        "properties": properties,
        "person": person,
    })
}

/// PostHog's default: the `email`, `name` or `username` property, else the distinct ID.
pub(crate) fn display_name(properties: &Map<String, Value>, fallback: &str) -> String {
    ["email", "name", "username"]
        .iter()
        .find_map(|key| {
            properties
                .get(*key)
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        })
        .unwrap_or(fallback)
        .to_owned()
}

#[derive(Deserialize)]
struct PersonFilters {
    search: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
}

/// Newest first; `search` matches a property value or a distinct ID.
async fn list_persons(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(filters): Query<PersonFilters>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let limit = filters.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let mut sql = String::from(
        "SELECT p.id, p.properties, p.is_identified, p.created_at_ms FROM people p WHERE p.project_id = ?1",
    );
    let mut binds = rows::Binds::new(project.id);
    if let Some(search) = filters
        .search
        .as_deref()
        .map(str::trim)
        .filter(|search| !search.is_empty())
    {
        let pattern = binds.text(&format!("%{}%", rows::escape_like(search)));
        sql += &format!(
            " AND (p.properties LIKE {pattern} ESCAPE '\\' OR EXISTS (SELECT 1 FROM person_distinct_ids d \
             WHERE d.person_id = p.id AND d.distinct_id LIKE {pattern} ESCAPE '\\'))"
        );
    }
    if let Some((ms, id)) = filters.cursor.as_deref().and_then(cursor_after) {
        let (ms, id) = (binds.int(ms), binds.uuid(id));
        sql +=
            &format!(" AND (p.created_at_ms < {ms} OR (p.created_at_ms = {ms} AND p.id < {id}))");
    }
    sql += &format!(
        " ORDER BY p.created_at_ms DESC, p.id DESC LIMIT {}",
        limit + 1
    );

    let rows = match binds.query(&state.db, &sql, rows::PERSON_COLUMNS).await {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let mut results = Vec::with_capacity(rows.len().min(limit));
    for row in rows.iter().take(limit) {
        match person_json(&state, row).await {
            Ok(person) => results.push(person),
            Err(error) => return unavailable(error),
        }
    }
    let next = (rows.len() > limit).then(|| {
        let last = &rows[limit - 1];
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.append_pair("cursor", &format!("{}_{}", last.int(3), last.uuid(0)));
        if let Some(search) = &filters.search {
            query.append_pair("search", search);
        }
        format!(
            "/api/projects/{}/persons/?{}",
            project.number,
            query.finish()
        )
    });
    Json(json!({ "results": results, "next": next })).into_response()
}

async fn get_person(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, person)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(person) = uuid::Uuid::parse_str(&person) else {
        return problem(
            StatusCode::NOT_FOUND,
            "not_found",
            "There is no such person.",
        );
    };
    let mut binds = rows::Binds::new(project.id);
    let sql = format!(
        "SELECT p.id, p.properties, p.is_identified, p.created_at_ms FROM people p \
         WHERE p.project_id = ?1 AND p.id = {}",
        binds.uuid(person)
    );
    match binds.query(&state.db, &sql, rows::PERSON_COLUMNS).await {
        Ok(rows) => match rows.first() {
            Some(row) => match person_json(&state, row).await {
                Ok(person) => Json(person).into_response(),
                Err(error) => unavailable(error),
            },
            None => problem(
                StatusCode::NOT_FOUND,
                "not_found",
                "There is no such person.",
            ),
        },
        Err(error) => unavailable(error),
    }
}

async fn person_json(state: &AppState, row: &Row) -> toasty::Result<Value> {
    let id = row.uuid(0);
    let mut db = state.db.clone();
    let mut distinct_ids: Vec<String> = PersonDistinctId::filter_by_person_id(id)
        .exec(&mut db)
        .await?
        .into_iter()
        .map(|link| link.distinct_id)
        .collect();
    distinct_ids.sort();
    let properties = row.object(1);
    Ok(json!({
        "id": id,
        "name": display_name(&properties, distinct_ids.first().map_or("", String::as_str)),
        "distinct_ids": distinct_ids,
        "properties": properties,
        "is_identified": row.flag(2),
        "created_at": iso(row.int(3)),
    }))
}

pub(crate) fn unavailable(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "api request failed");
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "Oxtrail could not reach its database. Try again.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(plan: &[String], text: &str) -> bool {
        plan.iter().any(|step| step.contains(text))
    }

    /// The list must read the events of a project in index order: a sort reads every event first.
    #[tokio::test]
    async fn the_events_list_sorts_nothing() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let select = events_select("");
        let list = rows::Binds::new(project)
            .plan(&db, &format!("{select}{}", newest_first(101)))
            .await;
        assert!(
            has(
                &list,
                "index_events_by_project_id_and_timestamp_ms_and_uuid "
            ),
            "{list:?}"
        );
        assert!(!has(&list, "SORTER"), "{list:?}");

        // Each distinct ID of a person filter, with or without an event, walks the distinct-ID index.
        for event in [None, Some("$pageview")] {
            let mut binds = rows::Binds::new(project);
            let id = binds.text("anon-1");
            let terms = event.map_or_else(String::new, |event| {
                format!(" AND e.event = {}", binds.text(event))
            });
            let branch = binds
                .plan(
                    &db,
                    &format!(
                        "{select} AND e.distinct_id = {id}{terms}{}",
                        newest_first(101)
                    ),
                )
                .await;
            assert!(
                has(
                    &branch,
                    "index_events_by_project_id_and_distinct_id_and_timestamp_ms_and_uuid"
                ),
                "{branch:?}"
            );
            assert!(!has(&branch, "SORTER"), "{branch:?}");
        }
    }
}
