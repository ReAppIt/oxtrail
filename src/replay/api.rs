//! PostHog's session recordings API, at `/api/projects/:id/session_recordings/` (docs/compat/replay.md §5).

use std::io::Read;

use axum::body::Body;
use axum::extract::{Path, RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use flate2::read::MultiGzDecoder;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use crate::api::rows::{Binds, Row, iso};
use crate::api::{display_name, find_project, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{PersonDistinctId, Project, RecordingView};
use crate::query::dates::{DateRangeInput, Interval, Range};
use crate::query::filters::Sql;
use crate::query::{Failure, QueryError};
use crate::retention;

use super::filters;

const DEFAULT_LIMIT: i64 = 50;
const DAY_MS: i64 = 86_400_000;
const MAX_LIMIT: i64 = 500;
/// A recording is ongoing while blocks arrived this recently.
const ONGOING_MS: i64 = 5 * 60 * 1000;
/// Most blocks one snapshots request may span, as PostHog allows for browsers.
const MAX_BLOCK_SPAN: i64 = 100;
const DEFAULT_CONSOLE_LIMIT: usize = 100;
const MAX_CONSOLE_LIMIT: usize = 500;
const MAX_CONSOLE_MESSAGE_CHARS: usize = 3000;
/// PostHog's namespace for the uuid of a person who isn't stored.
const MISSING_PERSON_NAMESPACE: uuid::Uuid = uuid::uuid!("932979b4-65c3-4424-8467-0b66ec27bc22");

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{project}/session_recordings/", get(list))
        .route(
            "/api/projects/{project}/session_recordings/bulk_delete/",
            post(bulk_delete),
        )
        .route(
            "/api/projects/{project}/session_recordings/{session}/",
            get(retrieve).patch(update).delete(delete),
        )
        .route(
            "/api/projects/{project}/session_recordings/{session}/snapshots/",
            get(snapshots),
        )
        .route(
            "/api/projects/{project}/session_recordings/{session}/console_logs/",
            get(console_logs),
        )
        .route(
            "/api/projects/{project}/session_recordings/{session}/viewed/",
            get(viewed),
        )
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "type": "invalid_request",
            "code": "not_found",
            "detail": "Recording not found",
            "attr": null,
        })),
    )
        .into_response()
}

fn invalid(detail: impl Into<String>) -> Response {
    Failure::from(QueryError::new(detail)).into_response()
}

/// A `RecordingsQuery`, from query parameters or a `/query/` body.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
// Some fields are accepted, as PostHog's clients send them, but don't change the answer yet.
#[allow(dead_code)]
pub struct RecordingsQuery {
    kind: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    after: Option<String>,
    order: Option<String>,
    order_direction: Option<String>,
    session_ids: Option<Vec<String>>,
    session_recording_id: Option<String>,
    person_uuid: Option<String>,
    distinct_ids: Option<Vec<String>>,
    properties: Option<Value>,
    having_predicates: Option<Value>,
    operand: Option<String>,
    filter_test_accounts: Option<bool>,
    events: Option<Vec<Value>>,
    actions: Option<Vec<Value>>,
    console_log_filters: Option<Vec<Value>>,
    comment_text: Option<Value>,
    hide_viewed_recordings: Option<Value>,
    event_match_scope: Option<String>,
    user_modified_filters: Option<Value>,
    experiment_exposure: Option<Value>,
    modifiers: Option<Value>,
    tags: Option<Value>,
    response: Option<Value>,
}

/// Parameters PostHog's list reads before the query, which don't apply here.
const IGNORED_PARAMETERS: &[&str] = &[
    "add_events_to_property_queries",
    "filter_session_ids_by_date",
    "as_query",
    "version",
    "hogql_filtering",
];

/// Query parameters as PostHog reads them: each JSON-decoded when it parses, else kept as text.
fn query_from_parameters(raw: Option<&str>) -> Result<RecordingsQuery, QueryError> {
    let mut object = Map::new();
    for (key, value) in form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        if IGNORED_PARAMETERS.contains(&key.as_ref()) {
            continue;
        }
        let value = serde_json::from_str(&value).unwrap_or(Value::String(value.into_owned()));
        if value.is_null() {
            continue;
        }
        object.insert(key.into_owned(), value);
    }
    // Numbers stay numbers, but text fields such as ids must stay text.
    for key in [
        "date_from",
        "date_to",
        "after",
        "person_uuid",
        "session_recording_id",
    ] {
        if let Some(value) = object.get_mut(key)
            && !value.is_string()
        {
            *value = Value::String(value.to_string());
        }
    }
    serde_json::from_value(Value::Object(object))
        .map_err(|error| QueryError::new(format!("The recordings query isn't valid: {error}")))
}

/// The `ORDER BY` expression for `order`; unstamped recordings expire after `default_days`.
fn order_expression(order: &str, default_days: i64) -> Option<String> {
    Some(
        match order {
            "start_time" => "r.start_ms",
            "recording_ttl" => return Some(retention::expiry_sql(default_days)),
            "duration" | "recording_duration" => "(r.end_ms - r.start_ms)",
            "active_seconds" => "r.active_ms",
            "inactive_seconds" => "((r.end_ms - r.start_ms) - r.active_ms)",
            "console_error_count" => "r.console_error_count",
            "click_count" => "r.click_count",
            "keypress_count" => "r.keypress_count",
            "mouse_activity_count" => "r.mouse_activity_count",
            "activity_score" => ACTIVITY_SCORE,
            _ => return None,
        }
        .to_owned(),
    )
}

/// PostHog's activity score, 0 to 100.
const ACTIVITY_SCORE: &str = "min(max(\
    (r.active_ms / 1000 + r.click_count + r.keypress_count + r.console_error_count) * 100.0 \
    / nullif(r.mouse_activity_count + (r.end_ms - r.start_ms) / 1000 + r.console_error_count \
    + r.console_log_count + r.console_warn_count, 0), 0), 100)";

const COLUMNS: &str = "CAST(r.session_id AS TEXT), CAST(r.distinct_id AS TEXT), CAST(r.start_ms AS INTEGER), \
    CAST(r.end_ms AS INTEGER), CAST(coalesce(r.first_url, '') AS TEXT), CAST(r.click_count AS INTEGER), \
    CAST(r.keypress_count AS INTEGER), CAST(r.mouse_activity_count AS INTEGER), CAST(r.active_ms AS INTEGER), \
    CAST(r.console_log_count AS INTEGER), CAST(r.console_warn_count AS INTEGER), \
    CAST(r.console_error_count AS INTEGER), CAST(r.size AS INTEGER), CAST(r.event_count AS INTEGER), \
    CAST(r.snapshot_source AS TEXT), CAST(coalesce(r.snapshot_library, '') AS TEXT), \
    CAST(r.received_ms AS INTEGER), p.id, CAST(coalesce(p.properties, '{}') AS TEXT), \
    CAST(coalesce(p.created_at_ms, 0) AS INTEGER)";

const COLUMN_TYPES: &[Type] = &[
    Type::String,
    Type::String,
    Type::I64,
    Type::I64,
    Type::String,
    Type::I64,
    Type::I64,
    Type::I64,
    Type::I64,
    Type::I64,
    Type::I64,
    Type::I64,
    Type::I64,
    Type::I64,
    Type::String,
    Type::String,
    Type::I64,
    Type::Bytes,
    Type::String,
    Type::I64,
];

const FROM: &str = "recordings r \
    LEFT JOIN person_distinct_ids d ON d.project_id = r.project_id AND d.distinct_id = r.distinct_id \
    LEFT JOIN people p ON p.id = d.person_id";

#[derive(Deserialize, serde::Serialize)]
struct Cursor {
    order_value: f64,
    secondary_value: String,
}

/// One page of recordings kept at this time: `{results, has_next, next_cursor?}`. `viewer` marks
/// what they have watched.
pub async fn run(
    db: &toasty::Db,
    project: &Project,
    query: &RecordingsQuery,
    viewer: Option<uuid::Uuid>,
) -> Result<Value, Failure> {
    if let Some(kind) = &query.kind
        && kind != "RecordingsQuery"
    {
        return Err(QueryError::new("The query kind must be RecordingsQuery.").into());
    }
    crate::query::filters::filter_budget(
        [&query.events, &query.actions, &query.console_log_filters]
            .into_iter()
            .flatten()
            .flatten()
            .chain(&query.properties)
            .chain(&query.having_predicates),
    )?;
    let entities = [&query.events, &query.actions]
        .into_iter()
        .flatten()
        .map(Vec::len)
        .sum::<usize>();
    if entities > filters::MAX_EVENTS {
        return Err(QueryError::new(format!(
            "The query filters by {entities} events and actions; it can have at most {}.",
            filters::MAX_EVENTS
        ))
        .into());
    }
    let event_filters = filters::event_filters(query.properties.as_ref());
    if event_filters > filters::MAX_EVENTS {
        return Err(QueryError::new(format!(
            "The query has {event_filters} event property filters; it can have at most {}.",
            filters::MAX_EVENTS
        ))
        .into());
    }
    for (what, ids) in [
        ("session_ids", &query.session_ids),
        ("distinct_ids", &query.distinct_ids),
    ] {
        crate::query::filters::within_list(what, ids.as_ref().map_or(0, Vec::len))?;
    }
    let default_days = retention::project_recording_days(project);
    let order = query.order.as_deref().unwrap_or("start_time");
    let order_by = order_expression(order, default_days)
        .ok_or_else(|| QueryError::new(format!("Recordings can't be ordered by {order:?}.")))?;
    let ascending = match query.order_direction.as_deref() {
        None | Some("DESC") => false,
        Some("ASC") => true,
        Some(other) => {
            return Err(QueryError::new(format!(
                "order_direction must be ASC or DESC, not {other:?}."
            ))
            .into());
        }
    };
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let now = now_ms();
    let mut sql = Sql::new(project.id);
    sql.no_events = Some("Event properties filter recordings only in a list of `properties`.");
    let mut conditions = vec![
        "r.project_id = ?1".to_owned(),
        format!(
            "{} >= {}",
            retention::expiry_sql(default_days),
            sql.binds.int(now)
        ),
    ];
    let today = jiff::ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
    let input = DateRangeInput {
        date_from: Some(query.date_from.clone().unwrap_or_else(|| "-3d".into())),
        date_to: query.date_to.clone(),
        explicit_date: Some(true),
        ..Default::default()
    };
    let range = Range::new(&input, Interval::Minute, &today, None);
    let (from_ms, to_ms) = (
        range.from.timestamp().as_millisecond(),
        range.to.timestamp().as_millisecond(),
    );
    match &query.session_ids {
        Some(ids) if ids.is_empty() => return Ok(json!({ "results": [], "has_next": false })),
        Some(ids) => {
            let list: Vec<String> = ids.iter().map(|id| sql.binds.text(id)).collect();
            conditions.push(format!("r.session_id IN ({})", list.join(", ")));
        }
        None => {
            let from = sql.binds.int(from_ms);
            let to = sql.binds.int(to_ms);
            conditions.push(format!("r.start_ms >= {from} AND r.start_ms <= {to}"));
        }
    }
    let mut people = Vec::new();
    if let Some(person) = query.person_uuid.as_deref().filter(|id| !id.is_empty()) {
        let person = uuid::Uuid::parse_str(person)
            .map_err(|_| QueryError::new("person_uuid must be a UUID."))?;
        people.push(format!("d.person_id = {}", sql.binds.uuid(person)));
    }
    if let Some(ids) = query.distinct_ids.as_ref().filter(|ids| !ids.is_empty()) {
        let list: Vec<String> = ids.iter().map(|id| sql.binds.text(id)).collect();
        people.push(format!("r.distinct_id IN ({})", list.join(", ")));
    }
    if !people.is_empty() {
        conditions.push(format!("({})", people.join(" OR ")));
    }
    let any = match query.operand.as_deref() {
        None | Some("AND") => false,
        Some("OR") => true,
        Some(other) => {
            return Err(
                QueryError::new(format!("operand must be AND or OR, not {other:?}.")).into(),
            );
        }
    };
    let within_recording = match query.event_match_scope.as_deref() {
        None | Some("session") => false,
        Some("recording") => true,
        Some(other) => {
            return Err(QueryError::new(format!(
                "event_match_scope must be session or recording, not {other:?}."
            ))
            .into());
        }
    };
    // Events may start before or end after their recording: a day each side, never past now.
    let filters = filters::Filters {
        events: query.events.as_deref().unwrap_or_default(),
        actions: query.actions.as_deref().unwrap_or_default(),
        properties: query.properties.as_ref(),
        console_logs: query.console_log_filters.as_deref().unwrap_or_default(),
        any,
        within_recording,
        window: (from_ms - DAY_MS, (to_ms + DAY_MS).min(now)),
        sessions: query.session_ids.as_deref(),
    };
    // Balanced: a chain of one term per filter is as tall as the filters are many, and Turso refuses past 100.
    let filtered = filters::conditions(&mut sql, &filters)?;
    if !filtered.is_empty() {
        conditions.push(crate::query::filters::balanced(&filtered, " AND "));
    }
    if let Some(predicates) = &query.having_predicates
        && let Some(part) = sql.condition(predicates)?
    {
        conditions.push(part);
    }

    let direction = if ascending { "ASC" } else { "DESC" };
    let mut offset = 0;
    if let Some(after) = query.after.as_deref() {
        let cursor: Cursor = base64::engine::general_purpose::STANDARD
            .decode(after)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| QueryError::new("The cursor isn't valid."))?;
        let value = sql.binds.real(cursor.order_value);
        let session = sql.binds.text(&cursor.secondary_value);
        let sign = if ascending { ">" } else { "<" };
        conditions.push(format!(
            "({order_by} {sign} {value} OR ({order_by} = {value} AND r.session_id {sign} {session}))"
        ));
    } else {
        offset = query.offset.unwrap_or(0).max(0);
    }
    let statement = format!(
        "SELECT {COLUMNS}, CAST(coalesce(r.retention_period_days, {default_days}) AS INTEGER), \
         CAST({order_by} AS REAL) FROM {FROM} WHERE {} \
         ORDER BY {order_by} {direction}, r.session_id {direction} LIMIT {} OFFSET {offset}",
        conditions.join(" AND "),
        limit + 1
    );
    let mut types = COLUMN_TYPES.to_vec();
    types.extend([Type::I64, Type::F64]);
    let mut rows = sql.binds.query(db, &statement, &types).await?;
    let has_next = rows.len() as i64 > limit;
    rows.truncate(limit as usize);

    let sessions: Vec<String> = rows.iter().map(|row| row.text(0)).collect();
    let views = views(db, project.id, &sessions).await?;
    let mut results = Vec::with_capacity(rows.len());
    for row in &rows {
        let session = row.text(0);
        let watchers: Vec<&(String, uuid::Uuid, String)> =
            views.iter().filter(|(id, _, _)| *id == session).collect();
        let viewed = viewer.is_some_and(|me| watchers.iter().any(|(_, user, _)| *user == me));
        let viewers: Vec<&str> = watchers
            .iter()
            .filter(|(_, user, _)| Some(*user) != viewer)
            .map(|(_, _, email)| email.as_str())
            .collect();
        let mut recording = recording_json(db, project.id, row, now).await?;
        recording["viewed"] = json!(viewed);
        recording["viewers"] = json!(viewers);
        results.push(recording);
    }
    let mut answer = json!({ "results": results, "has_next": has_next });
    if has_next
        && query.offset.is_none()
        && let Some(last) = rows.last()
    {
        let cursor = Cursor {
            order_value: last.float(COLUMN_TYPES.len() + 1).unwrap_or_default(),
            secondary_value: last.text(0),
        };
        answer["next_cursor"] = json!(
            base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&cursor).unwrap_or_default())
        );
    }
    Ok(answer)
}

/// `(session, user, email)` of everyone who watched these recordings.
async fn views(
    db: &toasty::Db,
    project: uuid::Uuid,
    sessions: &[String],
) -> toasty::Result<Vec<(String, uuid::Uuid, String)>> {
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let mut binds = Binds::new(project);
    let list: Vec<String> = sessions.iter().map(|id| binds.text(id)).collect();
    let statement = format!(
        "SELECT CAST(v.session_id AS TEXT), v.user_id, CAST(u.email AS TEXT) FROM recording_views v \
         JOIN users u ON u.id = v.user_id WHERE v.project_id = ?1 AND v.session_id IN ({})",
        list.join(", ")
    );
    let rows = binds
        .query(db, &statement, &[Type::String, Type::Bytes, Type::String])
        .await?;
    Ok(rows
        .iter()
        .map(|row| (row.text(0), row.uuid(1), row.text(2)))
        .collect())
}

/// A recording as PostHog's list shows it; `row` is [`COLUMNS`] then its retention in days.
async fn recording_json(
    db: &toasty::Db,
    project: uuid::Uuid,
    row: &Row,
    now: i64,
) -> toasty::Result<Value> {
    let distinct_id = row.text(1);
    let (start, end) = (row.int(2), row.int(3));
    let duration = (end - start) / 1000;
    let active = row.int(8) / 1000;
    let (clicks, keypresses, mouse) = (row.int(5), row.int(6), row.int(7));
    let (logs, warns, errors) = (row.int(9), row.int(10), row.int(11));
    let denominator = mouse + duration + errors + logs + warns;
    let activity_score = (denominator > 0).then(|| {
        let score = (active + clicks + keypresses + errors) as f64 * 100.0 / denominator as f64;
        (score.clamp(0.0, 100.0) * 100.0).round() / 100.0
    });
    let person = match row.optional_uuid(17) {
        Some(id) => {
            let mut db = db.clone();
            let mut distinct_ids: Vec<String> = PersonDistinctId::filter_by_person_id(id)
                .exec(&mut db)
                .await?
                .into_iter()
                .map(|link| link.distinct_id)
                .collect();
            distinct_ids.sort();
            distinct_ids.truncate(10);
            let properties = row.object(18);
            json!({
                "id": id,
                "uuid": id,
                "name": display_name(&properties, &distinct_id),
                "distinct_ids": distinct_ids,
                "properties": properties,
                "created_at": iso(row.int(19)),
                "last_seen_at": null,
            })
        }
        None => json!({
            "id": null,
            "uuid": uuid::Uuid::new_v5(&MISSING_PERSON_NAMESPACE, format!("{project}:{distinct_id}").as_bytes()),
            "name": null,
            "distinct_ids": [distinct_id],
            "properties": {},
            "created_at": null,
            "last_seen_at": null,
        }),
    };
    let text_or_null = |index: usize| {
        let text = row.text(index);
        if text.is_empty() {
            Value::Null
        } else {
            Value::String(text)
        }
    };
    let start_url = row.text(4).chars().take(512).collect::<String>();
    let retention_days = row.int(COLUMN_TYPES.len());
    let expiry = retention::expiry_ms(start, retention_days);
    Ok(json!({
        "id": row.text(0),
        "distinct_id": distinct_id,
        "viewed": false,
        "viewers": [],
        "recording_duration": duration,
        "active_seconds": active,
        "inactive_seconds": (duration - active).max(0),
        "start_time": iso(start),
        "end_time": iso(end),
        "click_count": clicks,
        "keypress_count": keypresses,
        "mouse_activity_count": mouse,
        "console_log_count": logs,
        "console_warn_count": warns,
        "console_error_count": errors,
        "start_url": if start_url.is_empty() { Value::Null } else { Value::String(start_url) },
        "person": person,
        "retention_period_days": retention_days,
        "expiry_time": iso(expiry),
        "recording_ttl": retention::days_left(expiry, now),
        "snapshot_source": row.text(14),
        "snapshot_library": text_or_null(15),
        "ongoing": row.int(16) >= now - ONGOING_MS,
        "activity_score": activity_score,
        "external_references": [],
        "matches_filters": true,
        "total_size": row.int(12),
        "event_count": row.int(13),
    }))
}

async fn list(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    RawQuery(raw): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let query = match query_from_parameters(raw.as_deref()) {
        Ok(query) => query,
        Err(error) => return Failure::from(error).into_response(),
    };
    match run(&state.db, &project, &query, Some(user.id)).await {
        Ok(mut answer) => {
            answer["version"] = json!(4);
            Json(answer).into_response()
        }
        Err(failure) => failure.into_response(),
    }
}

/// The recording of `session` as the list shows it, or `None`.
async fn find(
    state: &AppState,
    project: &Project,
    session: &str,
    viewer: uuid::Uuid,
) -> Result<Option<Value>, Failure> {
    let query = RecordingsQuery {
        session_ids: Some(vec![session.to_owned()]),
        ..Default::default()
    };
    let mut answer = run(&state.db, project, &query, Some(viewer)).await?;
    Ok(match answer["results"].as_array_mut().and_then(Vec::pop) {
        Some(mut recording) => {
            recording["activity_score"] = Value::Null;
            Some(recording)
        }
        None => None,
    })
}

async fn retrieve(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path((project, session)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    match find(&state, &project, &session, user.id).await {
        Ok(Some(recording)) => Json(recording).into_response(),
        Ok(None) => not_found(),
        Err(failure) => failure.into_response(),
    }
}

#[derive(Deserialize)]
struct Update {
    viewed: Option<bool>,
    analyzed: Option<bool>,
}

async fn update(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path((project, session)): Path<(String, String)>,
    Json(body): Json<Update>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    if body.viewed.is_none() && body.analyzed.is_none() {
        return invalid("Send viewed or analyzed.");
    }
    match exists(&state, &project, &session).await {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(error) => return unavailable(error),
    }
    if body.viewed == Some(true) {
        let mut db = state.db.clone();
        let seen = RecordingView::filter_by_project_id_and_session_id_and_user_id(
            project.id, &session, user.id,
        )
        .first()
        .exec(&mut db)
        .await;
        let result = match seen {
            Ok(Some(_)) => Ok(()),
            Ok(None) => toasty::create!(RecordingView {
                project_id: project.id,
                session_id: session.clone(),
                user_id: user.id,
            })
            .exec(&mut db)
            .await
            .map(|_| ()),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            return unavailable(error);
        }
    }
    Json(json!({ "success": true })).into_response()
}

/// Whether the project has this recording and keeps it at this time.
async fn exists(state: &AppState, project: &Project, session: &str) -> toasty::Result<bool> {
    let mut db = state.db.clone();
    let found = crate::models::Recording::filter_by_project_id_and_session_id(project.id, session)
        .first()
        .exec(&mut db)
        .await?;
    Ok(found.is_some_and(|recording| {
        let days = recording
            .retention_period_days
            .unwrap_or_else(|| retention::project_recording_days(project));
        retention::expiry_ms(recording.start_ms, days) >= now_ms()
    }))
}

async fn delete(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, session)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    match state
        .events
        .delete_recordings(project.id, vec![session])
        .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => unavailable("the writer is busy"),
    }
}

#[derive(Deserialize)]
struct BulkDelete {
    session_recording_ids: Vec<String>,
}

async fn bulk_delete(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<BulkDelete>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    if body.session_recording_ids.is_empty() || body.session_recording_ids.len() > 100 {
        return invalid("Send 1 to 100 session_recording_ids.");
    }
    let requested = body.session_recording_ids.len();
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for session in body.session_recording_ids {
        match exists(&state, &project, &session).await {
            Ok(true) => found.push(session),
            Ok(false) => missing.push(session),
            Err(error) => return unavailable(error),
        }
    }
    let deleted = found.len();
    match state.events.delete_recordings(project.id, found).await {
        Ok(()) => Json(json!({
            "success": true,
            "deleted_count": deleted,
            "total_requested": requested,
            "failed_ids": missing,
        }))
        .into_response(),
        Err(_) => unavailable("the writer is busy"),
    }
}

/// `(first_ms, last_ms)` of each block, in order.
async fn blocks(
    db: &toasty::Db,
    project: uuid::Uuid,
    session: &str,
) -> toasty::Result<Vec<(i64, i64)>> {
    let mut binds = Binds::new(project);
    let statement = format!(
        "SELECT CAST(first_ms AS INTEGER), CAST(last_ms AS INTEGER) FROM recording_blocks \
         WHERE project_id = ?1 AND session_id = {} ORDER BY first_ms, id",
        binds.text(session)
    );
    let rows = binds.query(db, &statement, &[Type::I64, Type::I64]).await?;
    Ok(rows.iter().map(|row| (row.int(0), row.int(1))).collect())
}

/// The JSON lines of blocks `first..=last`, decompressed.
async fn block_lines(
    db: &toasty::Db,
    project: uuid::Uuid,
    session: &str,
    first: i64,
    last: i64,
) -> toasty::Result<Vec<u8>> {
    let mut binds = Binds::new(project);
    let statement = format!(
        "SELECT data FROM recording_blocks WHERE project_id = ?1 AND session_id = {} \
         ORDER BY first_ms, id LIMIT {} OFFSET {first}",
        binds.text(session),
        last - first + 1
    );
    let rows = binds.query(db, &statement, &[Type::Bytes]).await?;
    let mut lines = Vec::new();
    for row in rows {
        let data = row.bytes(0);
        if let Err(error) = MultiGzDecoder::new(data.as_slice()).read_to_end(&mut lines) {
            tracing::warn!(%error, "a recording block can't be read");
        }
    }
    Ok(lines)
}

async fn snapshots(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, session)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let parameters: Vec<(String, String)> =
        form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let parameter = |name: &str| {
        parameters
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    match exists(&state, &project, &session).await {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(error) => return unavailable(error),
    }
    let blocks = match blocks(&state.db, project.id, &session).await {
        Ok(blocks) => blocks,
        Err(error) => return unavailable(error),
    };
    match parameter("source") {
        None => {
            let sources: Vec<Value> = blocks
                .iter()
                .enumerate()
                .map(|(index, (first, last))| {
                    json!({
                        "source": "blob_v2",
                        "start_timestamp": iso(*first),
                        "end_timestamp": iso(*last),
                        "blob_key": index.to_string(),
                    })
                })
                .collect();
            Json(json!({
                "sources": sources,
                "replay_proxy_token": null,
                "block_token": null,
                "block_token_expires_at": null,
            }))
            .into_response()
        }
        Some("blob_v2") => {
            let key = |name: &str| parameter(name).and_then(|value| value.parse::<i64>().ok());
            let (Some(first), Some(last)) = (key("start_blob_key"), key("end_blob_key")) else {
                return invalid(
                    "start_blob_key and end_blob_key are required with source=blob_v2.",
                );
            };
            if first < 0 || last < first || last - first >= MAX_BLOCK_SPAN {
                return invalid(format!(
                    "Ask for 1 to {MAX_BLOCK_SPAN} blocks, from start_blob_key to end_blob_key."
                ));
            }
            if blocks.is_empty() {
                return not_found();
            }
            if last >= blocks.len() as i64 {
                return (StatusCode::NOT_FOUND, "Block index out of range").into_response();
            }
            let mut lines = match block_lines(&state.db, project.id, &session, first, last).await {
                Ok(lines) => lines,
                Err(error) => return unavailable(error),
            };
            if lines.last() == Some(&b'\n') {
                lines.pop();
            }
            (
                [
                    (header::CONTENT_TYPE, "application/jsonl"),
                    (header::CACHE_CONTROL, "max-age=3600"),
                    (header::CONTENT_DISPOSITION, "inline"),
                ],
                Body::from(lines),
            )
                .into_response()
        }
        Some(other) => invalid(format!("Unknown snapshot source {other:?}: use blob_v2.")),
    }
}

async fn console_logs(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, session)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let parameters: Vec<(String, String)> =
        form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let parameter = |name: &str| {
        parameters
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let levels: Vec<&str> = parameter("level")
        .map(|levels| {
            levels
                .split(',')
                .map(str::trim)
                .filter(|level| !level.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let time = |name: &str| parameter(name).and_then(crate::intake::time::parse_lenient);
    let (after, before) = (time("after"), time("before"));
    let limit = parameter("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_CONSOLE_LIMIT)
        .clamp(1, MAX_CONSOLE_LIMIT);
    let offset = parameter("offset")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);

    match exists(&state, &project, &session).await {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(error) => return unavailable(error),
    }
    let blocks = match blocks(&state.db, project.id, &session).await {
        Ok(blocks) if !blocks.is_empty() => blocks,
        Ok(_) => return not_found(),
        Err(error) => return unavailable(error),
    };
    let mut entries = Vec::new();
    let mut start = 0;
    while start < blocks.len() as i64 {
        let end = (start + MAX_BLOCK_SPAN - 1).min(blocks.len() as i64 - 1);
        let lines = match block_lines(&state.db, project.id, &session, start, end).await {
            Ok(lines) => lines,
            Err(error) => return unavailable(error),
        };
        for line in lines.split(|byte| *byte == b'\n') {
            let Ok(Value::Array(pair)) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let event = pair.get(1).unwrap_or(&Value::Null);
            if event["type"] != 6 || event["data"]["plugin"] != "rrweb/console@1" {
                continue;
            }
            let timestamp = event["timestamp"].as_f64().unwrap_or_default() as i64;
            let level = super::console_level(event["data"]["payload"]["level"].as_str());
            if !levels.is_empty() && !levels.contains(&level)
                || after.is_some_and(|after| timestamp <= after)
                || before.is_some_and(|before| timestamp >= before)
            {
                continue;
            }
            let message = match &event["data"]["payload"]["payload"] {
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
                Value::String(text) => text.clone(),
                _ => String::new(),
            };
            let truncated = message.chars().count() > MAX_CONSOLE_MESSAGE_CHARS;
            entries.push((
                timestamp,
                json!({
                    "timestamp": iso(timestamp),
                    "level": level,
                    "message": message.chars().take(MAX_CONSOLE_MESSAGE_CHARS).collect::<String>(),
                    "truncated": truncated,
                }),
            ));
        }
        start = end + 1;
    }
    entries.sort_by_key(|(timestamp, _)| *timestamp);
    let has_more = entries.len() > offset.saturating_add(limit);
    let results: Vec<Value> = entries
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, entry)| entry)
        .collect();
    Json(json!({
        "results": results,
        "has_more": has_more,
        "console_log_capture_enabled": project.capture_console_log_opt_in.unwrap_or(true),
        "logs_expired": false,
    }))
    .into_response()
}

async fn viewed(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path((project, session)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    match views(&state.db, project.id, &[session]).await {
        Ok(views) => {
            let viewed = views.iter().any(|(_, id, _)| *id == user.id);
            let others = views.iter().filter(|(_, id, _)| *id != user.id).count();
            Json(json!({ "viewed": viewed, "other_viewers": others })).into_response()
        }
        Err(error) => unavailable(error),
    }
}
