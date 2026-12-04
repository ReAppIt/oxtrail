//! The error-tracking REST endpoints PostHog's MCP server and the dashboard call (docs/compat/errors.md §4).
//! Events find their issue through their fingerprint.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::stmt::Type;

use crate::api::rows::iso;
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::http::AppState;
use crate::models::{ErrorFingerprint, ErrorIssue, Project};
use crate::query::dates::{DateRangeInput, Interval, Range};
use crate::query::filters::{ACTOR, Sql};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project}/error_tracking/query/issues/",
            post(list_issues),
        )
        .route(
            "/api/projects/{project}/error_tracking/query/issue/",
            post(one_issue),
        )
        .route(
            "/api/projects/{project}/error_tracking/query/issue_events/",
            post(issue_events),
        )
        .route(
            "/api/projects/{project}/error_tracking/issues/{issue}/",
            get(get_issue).patch(update_issue).put(update_issue),
        )
}

fn invalid(detail: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "type": "validation_error", "code": "invalid_input", "detail": detail, "attr": null })),
    )
        .into_response()
}

fn issue_not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "type": "invalid_request", "code": "not_found", "detail": "Issue not found", "attr": null })))
        .into_response()
}

/// The issue in PostHog's `ErrorTrackingRelationalIssue` shape.
fn issue_json(issue: &ErrorIssue, first_seen_ms: Option<i64>) -> Value {
    json!({
        "id": issue.id,
        "name": issue.name,
        "description": issue.description,
        "status": issue.status,
        "severity": issue.severity,
        "first_seen": first_seen_ms.map(iso),
        "assignee": null,
        "cohort": null,
        "external_issues": [],
    })
}

/// The range a request asks for, `-7d` when it doesn't.
fn range(input: Option<DateRangeInput>) -> Range {
    let input = input.unwrap_or(DateRangeInput {
        date_from: Some("-7d".to_owned()),
        ..DateRangeInput::default()
    });
    let now = jiff::ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
    Range::new(&input, Interval::Day, &now, None)
}

/// Each issue's first sighting: the earliest of its fingerprints'.
async fn first_seen(
    db: &mut toasty::Db,
    project: uuid::Uuid,
) -> toasty::Result<HashMap<uuid::Uuid, i64>> {
    let mut seen: HashMap<uuid::Uuid, i64> = HashMap::new();
    for fingerprint in ErrorFingerprint::filter_by_project_id(project)
        .exec(db)
        .await?
    {
        let entry = seen
            .entry(fingerprint.issue_id)
            .or_insert(fingerprint.first_seen_ms);
        *entry = (*entry).min(fingerprint.first_seen_ms);
    }
    Ok(seen)
}

/// `FROM events e` joined to its issue `f.issue_id` through the fingerprint, for `$exception` events in range.
fn from(sql: &mut Sql, (lower, upper): (i64, i64)) -> String {
    format!(
        "FROM events e JOIN error_fingerprints f ON f.project_id = e.project_id \
         AND f.fingerprint = json_extract(e.properties, '$.\"$exception_fingerprint\"') \
         LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id \
         WHERE e.project_id = ?1 AND e.event = '$exception' AND e.timestamp_ms >= {} AND e.timestamp_ms <= {}",
        sql.binds.int(lower),
        sql.binds.int(upper)
    )
}

const SESSION: &str = "NULLIF(json_extract(e.properties, '$.\"$session_id\"'), '')";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListBody {
    date_range: Option<DateRangeInput>,
    status: Option<String>,
    order_by: Option<String>,
    order_direction: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    volume_resolution: Option<usize>,
    search_query: Option<String>,
}

struct Aggregates {
    issue: uuid::Uuid,
    occurrences: i64,
    users: i64,
    sessions: i64,
    last_seen: i64,
}

async fn aggregates(
    db: &toasty::Db,
    project: uuid::Uuid,
    bounds: (i64, i64),
    issue: Option<uuid::Uuid>,
    search: Option<&str>,
) -> toasty::Result<Vec<Aggregates>> {
    let mut sql = Sql::new(project);
    let mut statement = format!(
        "SELECT f.issue_id, CAST(count(*) AS INTEGER), CAST(count(DISTINCT {ACTOR}) AS INTEGER), \
         CAST(count(DISTINCT {SESSION}) AS INTEGER), CAST(max(e.timestamp_ms) AS INTEGER) {}",
        from(&mut sql, bounds)
    );
    if let Some(issue) = issue {
        statement += &format!(" AND f.issue_id = {}", sql.binds.uuid(issue));
    }
    for token in search.unwrap_or_default().split_whitespace() {
        let token = sql.binds.text(&token.to_lowercase());
        let fields: Vec<String> = [
            "$exception_types",
            "$exception_values",
            "$exception_sources",
            "$exception_functions",
            "email",
        ]
        .iter()
        .map(|key| {
            format!(
                "instr(lower(CAST(json_extract(e.properties, '$.\"{key}\"') AS TEXT)), {token}) > 0"
            )
        })
        .collect();
        statement += &format!(" AND ({})", fields.join(" OR "));
    }
    statement += " GROUP BY f.issue_id";
    let rows = sql
        .binds
        .query(
            db,
            &statement,
            &[Type::Bytes, Type::I64, Type::I64, Type::I64, Type::I64],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| Aggregates {
            issue: row.uuid(0),
            occurrences: row.int(1),
            users: row.int(2),
            sessions: row.int(3),
            last_seen: row.int(4),
        })
        .collect())
}

/// The newest event of an issue in range: `(timestamp, distinct_id, properties)`.
async fn newest(
    db: &toasty::Db,
    project: uuid::Uuid,
    bounds: (i64, i64),
    issue: uuid::Uuid,
    offset: usize,
    limit: usize,
    ascending: bool,
) -> toasty::Result<Vec<(uuid::Uuid, i64, String, Value)>> {
    let mut sql = Sql::new(project);
    let statement = format!(
        "SELECT e.uuid, CAST(e.timestamp_ms AS INTEGER), e.distinct_id, e.properties {} AND f.issue_id = {} \
         ORDER BY e.timestamp_ms {}, e.uuid LIMIT {} OFFSET {}",
        from(&mut sql, bounds),
        sql.binds.uuid(issue),
        if ascending { "ASC" } else { "DESC" },
        limit,
        offset.min(i64::MAX as usize)
    );
    let rows = sql
        .binds
        .query(
            db,
            &statement,
            &[Type::Bytes, Type::I64, Type::String, Type::String],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            (
                row.uuid(0),
                row.int(1),
                row.text(2),
                serde_json::from_str(&row.text(3)).unwrap_or(Value::Null),
            )
        })
        .collect())
}

/// The properties of the issue's event at `at`, its newest from [`aggregates`], by one seek of the event index;
/// at the same millisecond the lowest uuid, as [`newest`] orders them. `Null` without one.
async fn newest_at(
    db: &toasty::Db,
    project: uuid::Uuid,
    issue: uuid::Uuid,
    at: i64,
) -> toasty::Result<Value> {
    let mut sql = Sql::new(project);
    let statement = format!(
        "SELECT e.properties FROM events e JOIN error_fingerprints f ON f.project_id = e.project_id \
         AND f.fingerprint = json_extract(e.properties, '$.\"$exception_fingerprint\"') \
         WHERE e.project_id = ?1 AND e.event = '$exception' AND e.timestamp_ms = {} AND f.issue_id = {} \
         ORDER BY e.uuid LIMIT 1",
        sql.binds.int(at),
        sql.binds.uuid(issue)
    );
    let rows = sql.binds.query(db, &statement, &[Type::String]).await?;
    Ok(rows
        .first()
        .and_then(|row| serde_json::from_str(&row.text(0)).ok())
        .unwrap_or(Value::Null))
}

fn last_of(properties: &Value, key: &str) -> Value {
    properties
        .get(key)
        .and_then(Value::as_array)
        .and_then(|items| items.last().cloned())
        .unwrap_or(Value::Null)
}

/// Occurrences per equal slice of the range.
async fn volume(
    db: &toasty::Db,
    project: uuid::Uuid,
    bounds: (i64, i64),
    resolution: usize,
) -> toasty::Result<HashMap<uuid::Uuid, Vec<i64>>> {
    let width = ((bounds.1 - bounds.0 + 1) / resolution as i64).max(1);
    let mut sql = Sql::new(project);
    let lower = sql.binds.int(bounds.0);
    let width_bind = sql.binds.int(width);
    let statement = format!(
        "SELECT f.issue_id, CAST((e.timestamp_ms - {lower}) / {width_bind} AS INTEGER), CAST(count(*) AS INTEGER) {} GROUP BY 1, 2",
        from(&mut sql, bounds)
    );
    let rows = sql
        .binds
        .query(db, &statement, &[Type::Bytes, Type::I64, Type::I64])
        .await?;
    let mut volumes: HashMap<uuid::Uuid, Vec<i64>> = HashMap::new();
    for row in &rows {
        let slot = (row.int(1).max(0) as usize).min(resolution - 1);
        volumes
            .entry(row.uuid(0))
            .or_insert_with(|| vec![0; resolution])[slot] += row.int(2);
    }
    Ok(volumes)
}

async fn list_issues(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<ListBody>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let range = range(body.date_range);
    let bounds = range.millis();
    let status = body.status.unwrap_or_else(|| "active".to_owned());
    let order = body.order_by.unwrap_or_else(|| "occurrences".to_owned());
    if !matches!(
        order.as_str(),
        "last_seen" | "first_seen" | "occurrences" | "users" | "sessions"
    ) {
        return invalid("orderBy is one of last_seen, first_seen, occurrences, users or sessions.");
    }
    let ascending = match body.order_direction.as_deref() {
        Some(direction) => direction.eq_ignore_ascii_case("ASC"),
        None => order == "first_seen",
    };
    let limit = body.limit.unwrap_or(10).clamp(1, 100);
    let offset = body.offset.unwrap_or(0);
    let resolution = body.volume_resolution.unwrap_or(0).min(200);

    let mut db = state.db.clone();
    let issues: HashMap<uuid::Uuid, ErrorIssue> = match ErrorIssue::filter_by_project_id(project.id)
        .exec(&mut db)
        .await
    {
        Ok(issues) => issues.into_iter().map(|issue| (issue.id, issue)).collect(),
        Err(error) => return unavailable(error),
    };
    let first = match first_seen(&mut db, project.id).await {
        Ok(first) => first,
        Err(error) => return unavailable(error),
    };
    let mut rows = match aggregates(
        &state.db,
        project.id,
        bounds,
        None,
        body.search_query.as_deref(),
    )
    .await
    {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    rows.retain(|row| {
        issues
            .get(&row.issue)
            .is_some_and(|issue| status == "all" || issue.status == status)
    });
    let key = |row: &Aggregates| -> i64 {
        match order.as_str() {
            "last_seen" => row.last_seen,
            "first_seen" => first.get(&row.issue).copied().unwrap_or_default(),
            "users" => row.users,
            "sessions" => row.sessions,
            _ => row.occurrences,
        }
    };
    rows.sort_by(|a, b| {
        let ordered = key(a).cmp(&key(b));
        (if ascending {
            ordered
        } else {
            ordered.reverse()
        })
        .then(a.issue.cmp(&b.issue))
    });
    let has_more = rows.len() > offset.saturating_add(limit);
    let page: Vec<&Aggregates> = rows.iter().skip(offset).take(limit).collect();
    let volumes = if resolution > 0 {
        match volume(&state.db, project.id, bounds, resolution).await {
            Ok(volumes) => volumes,
            Err(error) => return unavailable(error),
        }
    } else {
        HashMap::new()
    };
    let width = (bounds.1 - bounds.0 + 1) / resolution.max(1) as i64;
    let mut results = Vec::new();
    for row in page {
        let issue = &issues[&row.issue];
        let properties = match newest_at(&state.db, project.id, row.issue, row.last_seen).await {
            Ok(properties) => properties,
            Err(error) => return unavailable(error),
        };
        let mut aggregations = json!({ "occurrences": row.occurrences, "users": row.users.min(row.occurrences), "sessions": row.sessions.min(row.occurrences) });
        if resolution > 0 {
            let counts = volumes
                .get(&row.issue)
                .cloned()
                .unwrap_or_else(|| vec![0; resolution]);
            aggregations["volumeRange"] = json!(counts);
            aggregations["volume_buckets"] = json!(counts
                .iter()
                .enumerate()
                .map(|(at, value)| json!({ "label": iso(bounds.0 + at as i64 * width), "value": value }))
                .collect::<Vec<_>>());
        }
        let mut row_json = issue_json(issue, first.get(&row.issue).copied());
        let object = row_json.as_object_mut().expect("built as an object");
        if let Some(description) = issue.description.as_ref() {
            object.insert(
                "description".into(),
                json!(description.chars().take(300).collect::<String>()),
            );
        }
        object.insert("last_seen".into(), json!(iso(row.last_seen)));
        object.insert(
            "library".into(),
            properties.get("$lib").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "function".into(),
            last_of(&properties, "$exception_functions"),
        );
        object.insert("source".into(), last_of(&properties, "$exception_sources"));
        object.insert("aggregations".into(), aggregations);
        results.push(row_json);
    }
    Json(json!({
        "results": results,
        "hasMore": has_more,
        "limit": limit,
        "offset": offset,
        "nextOffset": has_more.then_some(offset.saturating_add(limit)),
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueBody {
    issue_id: uuid::Uuid,
    date_range: Option<DateRangeInput>,
    limit: Option<usize>,
    offset: Option<usize>,
    order_direction: Option<String>,
}

async fn find_issue(
    state: &AppState,
    project: &Project,
    id: uuid::Uuid,
) -> Result<ErrorIssue, Response> {
    let mut db = state.db.clone();
    ErrorIssue::filter_by_id(id)
        .first()
        .exec(&mut db)
        .await
        .map_err(unavailable)?
        .filter(|issue| issue.project_id == project.id)
        .ok_or_else(issue_not_found)
}

/// One issue with its impact, the frame it happens in, and how it moved against the period before.
async fn one_issue(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<IssueBody>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let issue = match find_issue(&state, &project, body.issue_id).await {
        Ok(issue) => issue,
        Err(response) => return response,
    };
    let range = range(body.date_range);
    let bounds = range.millis();
    let previous = range.previous().millis();
    let mut db = state.db.clone();
    let first = match first_seen(&mut db, project.id).await {
        Ok(first) => first,
        Err(error) => return unavailable(error),
    };
    let (current, before) = match (
        aggregates(&state.db, project.id, bounds, Some(issue.id), None).await,
        aggregates(&state.db, project.id, previous, Some(issue.id), None).await,
    ) {
        (Ok(current), Ok(before)) => (current, before),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    let now = current.first();
    let occurrences = now.map_or(0, |row| row.occurrences);
    let earlier = before.first().map_or(0, |row| row.occurrences);
    let properties = match now {
        Some(row) => match newest_at(&state.db, project.id, issue.id, row.last_seen).await {
            Ok(properties) => properties,
            Err(error) => return unavailable(error),
        },
        None => Value::Null,
    };
    let first_seen_ms = first.get(&issue.id).copied();
    let direction = if first_seen_ms.is_some_and(|first| first >= bounds.0) {
        "new"
    } else if occurrences > earlier {
        "increasing"
    } else if occurrences < earlier {
        "decreasing"
    } else {
        "stable"
    };
    let mut body = issue_json(&issue, first_seen_ms);
    let object = body.as_object_mut().expect("built as an object");
    object.insert("last_seen".into(), json!(now.map(|row| iso(row.last_seen))));
    object.insert(
        "library".into(),
        properties.get("$lib").cloned().unwrap_or(Value::Null),
    );
    object.insert(
        "function".into(),
        last_of(&properties, "$exception_functions"),
    );
    object.insert("source".into(), last_of(&properties, "$exception_sources"));
    object.insert("top_in_app_frame".into(), top_frame(&properties));
    object.insert(
        "impact".into(),
        json!({ "occurrences": occurrences, "users": now.map_or(0, |row| row.users), "sessions": now.map_or(0, |row| row.sessions) }),
    );
    object.insert(
        "trend".into(),
        json!({
            "direction": direction,
            "current_occurrences": occurrences,
            "previous_occurrences": earlier,
            "change_percent": (earlier > 0).then(|| ((occurrences - earlier) as f64 * 100.0 / earlier as f64).round()),
        }),
    );
    object.insert("latest_release".into(), latest_release(&properties));
    object.insert("first_release".into(), Value::Null);
    object.insert("summary_status".into(), json!("unavailable"));
    Json(body).into_response()
}

/// The newest event's last in-app frame: where the error happened in the app's own code. A resolved
/// stack trace names it as cymbal does.
fn top_frame(properties: &Value) -> Value {
    let Some(stack) = properties.pointer("/$exception_list/0/stacktrace") else {
        return Value::Null;
    };
    let resolved = stack.get("type").and_then(Value::as_str) == Some("resolved");
    let frames = stack
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    frames
        .iter()
        .rev()
        .find(|frame| frame.get("in_app").and_then(Value::as_bool).unwrap_or(true))
        .map(|frame| match resolved {
            true => json!({
                "function": frame.get("resolved_name").or_else(|| frame.get("mangled_name")),
                "source": frame.get("source"),
                "line": frame.get("line"),
                "column": frame.get("column"),
                "in_app": true,
            }),
            false => json!({
                "function": frame.get("function"),
                "source": frame.get("filename").or_else(|| frame.get("abs_path")),
                "line": frame.get("lineno"),
                "column": frame.get("colno"),
                "in_app": true,
            }),
        })
        .unwrap_or(Value::Null)
}

/// The release of the newest event, in the shape of PostHog's issue `latest_release`.
fn latest_release(properties: &Value) -> Value {
    match properties.get("$exception_release") {
        Some(release @ Value::Object(_)) => json!({
            "id": release.get("id"),
            "version": release.get("version"),
            "project": release.get("project"),
            "created_at": release.get("timestamp"),
        }),
        _ => Value::Null,
    }
}

async fn issue_events(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<IssueBody>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let issue = match find_issue(&state, &project, body.issue_id).await {
        Ok(issue) => issue,
        Err(response) => return response,
    };
    let bounds = range(body.date_range).millis();
    let limit = body.limit.unwrap_or(1).clamp(1, 20);
    let offset = body.offset.unwrap_or(0);
    let ascending = body
        .order_direction
        .as_deref()
        .is_some_and(|direction| direction.eq_ignore_ascii_case("ASC"));
    match newest(
        &state.db,
        project.id,
        bounds,
        issue.id,
        offset,
        limit + 1,
        ascending,
    )
    .await
    {
        Ok(events) => {
            let has_more = events.len() > limit;
            let results: Vec<Value> = events
                .into_iter()
                .take(limit)
                .map(|(uuid, timestamp, distinct_id, properties)| {
                    json!({ "uuid": uuid, "timestamp": iso(timestamp), "distinct_id": distinct_id, "properties": properties })
                })
                .collect();
            Json(json!({ "results": results, "hasMore": has_more, "limit": limit, "offset": offset })).into_response()
        }
        Err(error) => unavailable(error),
    }
}

async fn get_issue(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, issue)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(id) = uuid::Uuid::parse_str(&issue) else {
        return issue_not_found();
    };
    let issue = match find_issue(&state, &project, id).await {
        Ok(issue) => issue,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    match first_seen(&mut db, project.id).await {
        Ok(first) => Json(issue_json(&issue, first.get(&issue.id).copied())).into_response(),
        Err(error) => unavailable(error),
    }
}

#[derive(Deserialize)]
struct IssueUpdate {
    status: Option<String>,
    #[serde(default, deserialize_with = "present")]
    severity: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    name: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    description: Option<Value>,
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// `status` (`active`, `resolved` or `suppressed`), `severity`, `name` and `description`.
async fn update_issue(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, issue)): Path<(String, String)>,
    Json(body): Json<IssueUpdate>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(id) = uuid::Uuid::parse_str(&issue) else {
        return issue_not_found();
    };
    let mut issue = match find_issue(&state, &project, id).await {
        Ok(issue) => issue,
        Err(response) => return response,
    };
    if let Some(status) = &body.status
        && !matches!(status.as_str(), "active" | "resolved" | "suppressed")
    {
        return invalid("status is active, resolved or suppressed.");
    }
    let severity = match &body.severity {
        Some(Value::String(severity))
            if matches!(severity.as_str(), "low" | "medium" | "high" | "critical") =>
        {
            Some(Some(severity.clone()))
        }
        Some(Value::Null) => Some(None),
        Some(_) => return invalid("severity is low, medium, high, critical or null."),
        None => None,
    };
    let text = |value: &Option<Value>| {
        value
            .as_ref()
            .map(|value| value.as_str().map(str::to_owned))
    };
    let mut db = state.db.clone();
    let update = toasty::update!(issue {
        status: body.status.clone().unwrap_or(issue.status.clone()),
        severity: severity.unwrap_or(issue.severity.clone()),
        name: text(&body.name).unwrap_or(issue.name.clone()),
        description: text(&body.description).unwrap_or(issue.description.clone()),
    });
    if let Err(error) = update.exec(&mut db).await {
        return unavailable(error);
    }
    match first_seen(&mut db, project.id).await {
        Ok(first) => Json(issue_json(&issue, first.get(&issue.id).copied())).into_response(),
        Err(error) => unavailable(error),
    }
}
