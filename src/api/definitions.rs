//! Event and property names seen in a project, in the shape of PostHog's `event_definitions` and
//! `property_definitions` lists. Computed from the data, so there's nothing to edit.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::stmt::Type;

use super::rows::{Binds, escape_like, iso};
use super::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::http::AppState;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1_000;
/// The largest offset SQL takes; any beyond it is past every row anyway.
const MAX_OFFSET: usize = i64::MAX as usize;
/// Property names come from this many of the newest events, or people...
const SAMPLE: i64 = 10_000;
/// ... and from no more of their properties than this, in characters.
const SAMPLE_CHARS: i64 = 32 * 1024 * 1024;
const DAY_MS: i64 = 86_400_000;
/// Ids are stable per project and name, as PostHog's are per definition.
const NAMESPACE: uuid::Uuid = uuid::uuid!("6f1b2c3d-1e9a-4f0b-9a57-0d7c1a4b8e21");

#[derive(Deserialize)]
pub(super) struct Filters {
    search: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

/// Event names, most frequent in the last 30 days first.
pub(super) async fn events(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(filters): Query<Filters>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let (limit, offset) = page(&filters);
    let mut binds = Binds::new(project.id);
    let since = binds.int(crate::clock::now_ms() - 30 * DAY_MS);
    let mut sql = format!(
        "SELECT e.event, CAST(sum(CASE WHEN e.timestamp_ms >= {since} THEN 1 ELSE 0 END) AS INTEGER), \
         CAST(min(e.timestamp_ms) AS INTEGER), CAST(max(e.timestamp_ms) AS INTEGER) \
         FROM events e WHERE e.project_id = ?1"
    );
    if let Some(search) = filters
        .search
        .as_deref()
        .filter(|search| !search.is_empty())
    {
        sql += &format!(
            " AND e.event LIKE {} ESCAPE '\\'",
            binds.text(&format!("%{}%", escape_like(search)))
        );
    }
    sql += &format!(
        " GROUP BY e.event ORDER BY 2 DESC, 1 LIMIT {} OFFSET {}",
        limit + 1,
        offset
    );
    let types = [Type::String, Type::I64, Type::I64, Type::I64];
    let rows = match binds.query(&state.db, &sql, &types).await {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let results = rows
        .iter()
        .take(limit)
        .map(|row| {
            let name = row.text(0);
            json!({
                "id": id(project.id, "event", &name),
                "name": name,
                "description": null,
                "tags": [],
                "volume_30_day": row.int(1),
                "query_usage_30_day": null,
                "created_at": iso(row.int(2)),
                "last_seen_at": iso(row.int(3)),
            })
        })
        .collect();
    respond(
        &project.id,
        "event_definitions",
        &filters,
        rows.len() > limit,
        results,
    )
}

/// Event (`type=event`, the default) or person (`type=person`) property names, alphabetically.
pub(super) async fn properties(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(filters): Query<Filters>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let kind = filters.kind.as_deref().unwrap_or("event");
    let newest = match kind {
        "event" => "FROM events WHERE project_id = ?1 ORDER BY timestamp_ms DESC",
        "person" => "FROM people WHERE project_id = ?1 ORDER BY created_at_ms DESC",
        _ => {
            return Json(json!({ "count": 0, "next": null, "previous": null, "results": [] }))
                .into_response();
        }
    };
    let sample = match sample_rows(&state, project.id, newest).await {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let source = format!("(SELECT properties {newest} LIMIT {sample})");
    let (limit, offset) = page(&filters);
    let mut binds = Binds::new(project.id);
    let mut sql = format!(
        "SELECT j.key, CAST(max(CASE WHEN j.type IN ('integer', 'real') THEN 1 ELSE 0 END) AS INTEGER), \
         CAST(max(CASE WHEN j.type IN ('true', 'false') THEN 1 ELSE 0 END) AS INTEGER) \
         FROM {source} s, json_each(s.properties) j \
         WHERE j.key NOT IN ('$set', '$set_once', '$unset')"
    );
    if let Some(search) = filters
        .search
        .as_deref()
        .filter(|search| !search.is_empty())
    {
        sql += &format!(
            " AND j.key LIKE {} ESCAPE '\\'",
            binds.text(&format!("%{}%", escape_like(search)))
        );
    }
    sql += &format!(
        " GROUP BY j.key ORDER BY 1 LIMIT {} OFFSET {}",
        limit + 1,
        offset
    );
    let rows = match binds
        .query(&state.db, &sql, &[Type::String, Type::I64, Type::I64])
        .await
    {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let results = rows
        .iter()
        .take(limit)
        .map(|row| {
            let name = row.text(0);
            let numeric = row.int(1) != 0;
            let property_type = if numeric {
                "Numeric"
            } else if row.int(2) != 0 {
                "Boolean"
            } else {
                "String"
            };
            json!({
                "id": id(project.id, kind, &name),
                "name": name,
                "description": null,
                "tags": [],
                "is_numerical": numeric,
                "property_type": property_type,
                "type": if kind == "person" { 2 } else { 1 },
            })
        })
        .collect();
    respond(
        &project.id,
        "property_definitions",
        &filters,
        rows.len() > limit,
        results,
    )
}

/// How many of the newest rows fit in [`SAMPLE`] and [`SAMPLE_CHARS`].
async fn sample_rows(state: &AppState, project: uuid::Uuid, newest: &str) -> toasty::Result<i64> {
    let sql = format!("SELECT CAST(length(properties) AS INTEGER) {newest} LIMIT {SAMPLE}");
    let sizes = Binds::new(project)
        .query(&state.db, &sql, &[Type::I64])
        .await?;
    let mut total = 0;
    let fitting = sizes
        .iter()
        .take_while(|row| {
            total += row.int(0);
            total <= SAMPLE_CHARS
        })
        .count();
    Ok(i64::try_from(fitting).unwrap_or(SAMPLE))
}

fn page(filters: &Filters) -> (usize, usize) {
    (
        filters.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
        filters.offset.unwrap_or(0).min(MAX_OFFSET),
    )
}

fn id(project: uuid::Uuid, kind: &str, name: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(&NAMESPACE, format!("{project}:{kind}:{name}").as_bytes())
}

/// PostHog's offset-paged list: `{count, next, previous, results}`.
fn respond(
    project: &uuid::Uuid,
    list: &str,
    filters: &Filters,
    more: bool,
    results: Vec<Value>,
) -> Response {
    let (limit, offset) = page(filters);
    let url = |offset: usize| {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.append_pair("limit", &limit.to_string());
        query.append_pair("offset", &offset.to_string());
        for (key, value) in [("search", &filters.search), ("type", &filters.kind)] {
            if let Some(value) = value {
                query.append_pair(key, value);
            }
        }
        format!("/api/projects/{project}/{list}/?{}", query.finish())
    };
    Json(json!({
        "count": offset + results.len() + usize::from(more),
        "next": more.then(|| url(offset + limit)),
        "previous": (offset > 0).then(|| url(offset.saturating_sub(limit))),
        "results": results,
    }))
    .into_response()
}
