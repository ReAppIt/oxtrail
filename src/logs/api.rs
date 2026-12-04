//! The logs REST endpoints the dashboard and PostHog's MCP server call, at `/api/projects/:id/logs/<action>/`
//! (docs/compat/logs.md §3). Times are UTC; ranges are exact, not rounded.

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::stmt::Type;

use super::Refusal;
use crate::api::rows::Row;
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::http::AppState;
use crate::query::dates::{DateRangeInput, Interval, Range};
use crate::query::filters::{OTHER_VALUE, Sql};

const DEFAULT_LIMIT: i64 = 1_000;
const MAX_LIMIT: i64 = 2_000;
/// The largest offset SQL takes; any beyond it is past every row anyway.
const MAX_OFFSET: usize = i64::MAX as usize;
/// The newest lines of a range that attribute names and values are read from.
const SAMPLE: i64 = 20_000;
/// The newest lines of a range, matching the request's filters, that attribute values are looked for in.
const WINDOW: i64 = if cfg!(test) { 30 } else { 200_000 };
/// A body search over a range longer than this, in µs, scans the table: past it, that's the cheaper read.
const SCAN_AFTER_US: i64 = 6 * 3_600_000_000;

/// A record's resource attributes: its own copy (rows from before `log_resources`), else its resource's.
macro_rules! resource_attributes {
    () => {
        "COALESCE(NULLIF(l.resource_attributes, ''), (SELECT r.attributes FROM log_resources r \
         WHERE r.project_id = l.project_id AND r.fingerprint = l.resource_fingerprint), '{}')"
    };
}
pub(crate) const RESOURCE_ATTRIBUTES: &str = resource_attributes!();
/// Where PostHog's SDKs put the session id.
const SESSION_KEYS: &[&str] = &[
    "session.id",
    "session_id",
    "sessionId",
    "sessionID",
    "$session_id",
    "posthogSessionId",
    "posthogSessionID",
    "posthog_session_id",
    "posthog.session.id",
    "posthog.session_id",
];
/// Bucket widths in seconds, as PostHog picks them for counts over time.
const WIDTHS: &[i64] = &[
    1, 5, 10, 60, 120, 300, 600, 900, 1_800, 3_600, 7_200, 14_400, 21_600, 43_200, 86_400,
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{project}/logs/query/", post(query))
        .route("/api/projects/{project}/logs/count/", post(count))
        .route(
            "/api/projects/{project}/logs/count-ranges/",
            post(count_ranges),
        )
        .route("/api/projects/{project}/logs/sparkline/", post(sparkline))
        .route("/api/projects/{project}/logs/attributes/", get(attributes))
        .route("/api/projects/{project}/logs/values/", get(values))
        .route("/api/projects/{project}/logs/has_logs/", get(has_logs))
}

fn bad_request(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": message.into() })),
    )
        .into_response()
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Filters {
    date_range: Option<DateRangeInput>,
    severity_levels: Option<Vec<String>>,
    service_names: Option<Vec<String>>,
    search_term: Option<String>,
    filter_group: Option<Value>,
    order_by: Option<String>,
    limit: Option<i64>,
    after: Option<String>,
    exclude_attributes: Option<bool>,
    live_logs_checkpoint: Option<String>,
    session_id: Option<String>,
    resource_fingerprint: Option<String>,
    target_buckets: Option<usize>,
    sparkline_breakdown_by: Option<String>,
}

#[derive(Deserialize)]
struct Body {
    query: Option<Value>,
}

fn filters(body: Body) -> Result<Filters, Refusal> {
    let query = body
        .query
        .ok_or_else(|| Refusal(StatusCode::BAD_REQUEST, "No query provided".to_owned()))?;
    serde_json::from_value(query).map_err(|problem| {
        Refusal(
            StatusCode::BAD_REQUEST,
            format!("The query isn't valid: {problem}"),
        )
    })
}

/// `[from, to]` in microseconds: exact, with `date_from` defaulting to `default_from`.
fn bounds(range: Option<&DateRangeInput>, default_from: &str) -> (i64, i64) {
    let mut input = range.cloned().unwrap_or_default();
    if input.date_from.is_none() {
        input.date_from = Some(default_from.to_owned());
    }
    input.explicit_date = Some(true);
    let now = jiff::ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
    let range = Range::new(&input, Interval::Minute, &now, None);
    (
        range.from.timestamp().as_microsecond(),
        range.to.timestamp().as_microsecond(),
    )
}

/// Whether the lines observed since a checkpoint are read through the uuid primary key.
fn by_uuid(since: Option<i64>, from: i64) -> bool {
    since.is_some_and(|since| since > from)
}

/// `WHERE …` for the filters, over `log_records l`; with `since`, only lines observed at or after it.
fn conditions(
    sql: &mut Sql,
    filters: &Filters,
    (from, to): (i64, i64),
    half_open: bool,
    since: Option<i64>,
) -> Result<String, Refusal> {
    // Lines since a checkpoint inside the range are found by uuid; `+` keeps the planner off the time index.
    let by_uuid = by_uuid(since, from);
    let plus = if by_uuid { "+" } else { "" };
    let mut parts = vec![
        format!("{plus}l.project_id = ?1"),
        format!("{plus}l.timestamp_us >= {}", sql.binds.int(from)),
        format!(
            "{plus}l.timestamp_us {} {}",
            if half_open { "<" } else { "<=" },
            sql.binds.int(to)
        ),
    ];
    if let Some(since) = since {
        parts.push(format!("l.observed_us >= {}", sql.binds.int(since)));
        if by_uuid {
            let first = sql.binds.uuid(super::first_uuid_at(since));
            parts.push(format!("l.uuid >= {first}"));
        }
    }
    for (what, values) in [
        ("severityLevels", &filters.severity_levels),
        ("serviceNames", &filters.service_names),
    ] {
        crate::query::filters::within_list(what, values.as_ref().map_or(0, Vec::len))
            .map_err(|problem| Refusal(StatusCode::BAD_REQUEST, problem.0))?;
    }
    let list = |sql: &mut Sql, values: &[String]| {
        values
            .iter()
            .map(|value| sql.binds.text(value))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(levels) = filters
        .severity_levels
        .as_ref()
        .filter(|levels| !levels.is_empty())
    {
        let lowered: Vec<String> = levels.iter().map(|level| level.to_lowercase()).collect();
        parts.push(format!("l.severity_text IN ({})", list(sql, &lowered)));
    }
    if let Some(services) = filters
        .service_names
        .as_ref()
        .filter(|services| !services.is_empty())
    {
        parts.push(format!("l.service_name IN ({})", list(sql, services)));
    }
    if let Some(term) = filters
        .search_term
        .as_deref()
        .filter(|term| !term.is_empty())
    {
        parts.push(format!(
            "instr(lower(l.body), lower({})) > 0",
            sql.binds.text(term)
        ));
    }
    if let Some(group) = &filters.filter_group
        && let Some(condition) = crate::query::filters::filter_budget([group])
            .and_then(|()| sql.condition(group))
            .map_err(|problem| Refusal(StatusCode::BAD_REQUEST, problem.0))?
    {
        parts.push(condition);
    }
    if let Some(session) = &filters.session_id {
        let value = sql.binds.text(session);
        let matches: Vec<String> = SESSION_KEYS
            .iter()
            .flat_map(|key| {
                ["l.attributes", RESOURCE_ATTRIBUTES]
                    .map(|json| format!("json_extract({json}, '$.\"{key}\"') = {value}"))
            })
            .collect();
        parts.push(format!("({})", matches.join(" OR ")));
    }
    if let Some(fingerprint) = &filters.resource_fingerprint {
        parts.push(format!(
            "l.resource_fingerprint = {}",
            sql.binds.text(fingerprint)
        ));
    }
    Ok(parts.join(" AND "))
}

fn iso(us: i64) -> String {
    jiff::Timestamp::from_microsecond(us)
        .map(|time| time.strftime("%Y-%m-%dT%H:%M:%S.%6fZ").to_string())
        .unwrap_or_default()
}

fn upper_hex(text: &str, size: usize) -> String {
    if text.is_empty() {
        "0".repeat(size * 2)
    } else {
        text.to_uppercase()
    }
}

const COLUMNS: &str = concat!(
    "l.uuid, CAST(l.timestamp_us AS INTEGER), CAST(l.observed_us AS INTEGER), l.body, l.severity_text, \
     CAST(l.severity_number AS INTEGER), l.attributes, ",
    resource_attributes!(),
    ", l.resource_fingerprint, l.instrumentation_scope, l.event_name, l.trace_id, l.span_id"
);

fn row_json(row: &Row, exclude_attributes: bool, checkpoint: &str) -> Value {
    let object = |index: usize| {
        if exclude_attributes {
            json!({})
        } else {
            Value::Object(row.object(index))
        }
    };
    json!({
        "uuid": row.uuid(0),
        "trace_id": upper_hex(&row.text(11), 16),
        "span_id": upper_hex(&row.text(12), 8),
        "body": row.text(3),
        "attributes": object(6),
        "timestamp": iso(row.int(1)),
        "observed_timestamp": iso(row.int(2)),
        "severity_text": row.text(4),
        "severity_number": row.int(5),
        "level": row.text(4),
        "resource_attributes": object(7),
        "resource_fingerprint": row.text(8),
        "instrumentation_scope": row.text(9),
        "event_name": row.text(10),
        "live_logs_checkpoint": checkpoint,
    })
}

async fn query(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Body>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let echo = body.query.clone();
    let filters = match filters(body) {
        Ok(filters) => filters,
        Err(refusal) => return refusal.into_response(),
    };
    let Some(range) = filters.date_range.as_ref() else {
        return bad_request("dateRange is required");
    };
    let limit = filters.limit.unwrap_or(DEFAULT_LIMIT);
    if limit < 1 {
        return bad_request("limit must be at least 1");
    }
    let limit = limit.min(MAX_LIMIT);
    let ascending = filters.order_by.as_deref() == Some("earliest");
    let since = match filters.live_logs_checkpoint.as_deref() {
        None | Some("") => None,
        Some(text) => match checkpoint_us(text) {
            Some(since) => Some(since),
            None => return bad_request("The liveLogsCheckpoint isn't valid."),
        },
    };
    // Before the read, so that the read sees every line observed before it.
    let checkpoint = iso(super::checkpoint(project.id));
    let mut sql = Sql::new(project.id);
    let span = bounds(Some(range), "-1h");
    let mut condition = match conditions(&mut sql, &filters, span, false, since) {
        Ok(condition) => condition,
        Err(refusal) => return refusal.into_response(),
    };
    if let Some(cursor) = &filters.after {
        let Some((at, uuid)) = decode_cursor(cursor) else {
            return bad_request("The cursor isn't valid.");
        };
        let (at, uuid) = (sql.binds.int(at), sql.binds.uuid(uuid));
        let sign = if ascending { ">" } else { "<" };
        condition += &format!(
            " AND (l.timestamp_us {sign} {at} OR (l.timestamp_us = {at} AND l.uuid {sign} {uuid}))"
        );
    }
    let direction = if ascending { "ASC" } else { "DESC" };
    // A body search over a long range reads the table in file order: walking the time index fetches every line.
    let searching = filters
        .search_term
        .as_deref()
        .is_some_and(|term| !term.is_empty());
    let table = if searching && span.1 - span.0 > SCAN_AFTER_US && !by_uuid(since, span.0) {
        "log_records l NOT INDEXED"
    } else {
        "log_records l"
    };
    let statement = format!(
        "SELECT {COLUMNS} FROM {table} WHERE {condition} ORDER BY l.timestamp_us {direction}, l.uuid {direction} LIMIT {}",
        limit + 1
    );
    let types = [
        Type::Bytes,
        Type::I64,
        Type::I64,
        Type::String,
        Type::String,
        Type::I64,
        Type::String,
        Type::String,
        Type::String,
        Type::String,
        Type::String,
        Type::String,
        Type::String,
    ];
    let rows = match sql.binds.query(&state.db, &statement, &types).await {
        Ok(rows) => rows,
        Err(problem) => return unavailable(problem),
    };
    let has_more = rows.len() as i64 > limit;
    let shown: Vec<&Row> = rows.iter().take(limit as usize).collect();
    let exclude = filters.exclude_attributes == Some(true);
    let next = has_more
        .then(|| {
            shown
                .last()
                .map(|row| encode_cursor(row.int(1), row.uuid(0)))
        })
        .flatten();
    Json(json!({
        "query": echo,
        "results": shown.iter().map(|row| row_json(row, exclude, &checkpoint)).collect::<Vec<_>>(),
        "hasMore": has_more,
        "nextCursor": next,
        "maxExportableLogs": 10_000,
        "columns": null,
    }))
    .into_response()
}

/// A `liveLogsCheckpoint` in microseconds: ISO 8601 as Python's `fromisoformat` reads it, naive meaning UTC.
fn checkpoint_us(text: &str) -> Option<i64> {
    let utc = jiff::tz::TimeZone::UTC;
    let time = if let Ok(time) = text.parse::<jiff::Timestamp>() {
        time
    } else if let Ok(time) = text.replacen(' ', "T", 1).parse::<jiff::civil::DateTime>() {
        time.to_zoned_datetime(utc).ok()?.timestamp()
    } else {
        let date = text.parse::<jiff::civil::Date>().ok()?;
        date.to_zoned_datetime(utc).ok()?.timestamp()
    };
    Some(time.as_microsecond())
}

/// base64 of `{"timestamp": "<iso>", "uuid": "<uuid>"}`, the row after which the next page starts.
fn encode_cursor(at: i64, uuid: uuid::Uuid) -> String {
    let timestamp = jiff::Timestamp::from_microsecond(at)
        .map(|time| time.strftime("%Y-%m-%dT%H:%M:%S.%6f+00:00").to_string())
        .unwrap_or_default();
    base64::engine::general_purpose::STANDARD
        .encode(json!({ "timestamp": timestamp, "uuid": uuid }).to_string())
}

fn decode_cursor(cursor: &str) -> Option<(i64, uuid::Uuid)> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cursor)
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let at = value
        .get("timestamp")?
        .as_str()?
        .parse::<jiff::Timestamp>()
        .ok()?
        .as_microsecond();
    Some((
        at,
        uuid::Uuid::parse_str(value.get("uuid")?.as_str()?).ok()?,
    ))
}

async fn count(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Body>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let filters = match filters(body) {
        Ok(filters) => filters,
        Err(refusal) => return refusal.into_response(),
    };
    let mut sql = Sql::new(project.id);
    let condition = match conditions(
        &mut sql,
        &filters,
        bounds(filters.date_range.as_ref(), "-1h"),
        true,
        None,
    ) {
        Ok(condition) => condition,
        Err(refusal) => return refusal.into_response(),
    };
    let statement =
        format!("SELECT CAST(count(*) AS INTEGER) FROM log_records l WHERE {condition}");
    match sql.binds.query(&state.db, &statement, &[Type::I64]).await {
        Ok(rows) => {
            Json(json!({ "count": rows.first().map_or(0, |row| row.int(0)) })).into_response()
        }
        Err(problem) => unavailable(problem),
    }
}

/// The width nearest to the range over `target` buckets, and its name (`5m`, `1h`, `10s`, `1d`).
fn width((from, to): (i64, i64), target: usize) -> (i64, String) {
    let wanted = (to - from) as f64 / 1_000_000.0 / target.max(1) as f64;
    let seconds = *WIDTHS
        .iter()
        .min_by(|a, b| {
            ((**a as f64) - wanted)
                .abs()
                .total_cmp(&((**b as f64) - wanted).abs())
        })
        .expect("widths");
    let name = match seconds {
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3_600 == 0 => format!("{}h", s / 3_600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    };
    (seconds, name)
}

async fn count_ranges(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Body>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let filters = match filters(body) {
        Ok(filters) => filters,
        Err(refusal) => return refusal.into_response(),
    };
    let span = bounds(filters.date_range.as_ref(), "-1h");
    let (seconds, name) = width(span, filters.target_buckets.unwrap_or(10).clamp(1, 100));
    let mut sql = Sql::new(project.id);
    let condition = match conditions(&mut sql, &filters, span, true, None) {
        Ok(condition) => condition,
        Err(refusal) => return refusal.into_response(),
    };
    let width_us = seconds * 1_000_000;
    let statement = format!(
        "SELECT CAST(l.timestamp_us / {width_us} AS INTEGER), CAST(count(*) AS INTEGER) FROM log_records l \
         WHERE {condition} GROUP BY 1 ORDER BY 1"
    );
    match sql
        .binds
        .query(&state.db, &statement, &[Type::I64, Type::I64])
        .await
    {
        Ok(rows) => {
            let ranges: Vec<Value> = rows
                .iter()
                .map(|row| {
                    let start = row.int(0) * width_us;
                    json!({ "date_from": seconds_iso(start), "date_to": seconds_iso(start + width_us), "count": row.int(1) })
                })
                .collect();
            Json(json!({ "ranges": ranges, "interval": name })).into_response()
        }
        Err(problem) => unavailable(problem),
    }
}

fn seconds_iso(us: i64) -> String {
    jiff::Timestamp::from_microsecond(us)
        .map(|time| time.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

/// Counts over ~50 buckets by severity (or service): the top 10 values, the rest as Other.
async fn sparkline(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Body>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let filters = match filters(body) {
        Ok(filters) => filters,
        Err(refusal) => return refusal.into_response(),
    };
    let (column, key) = match filters.sparkline_breakdown_by.as_deref() {
        Some("service") => ("l.service_name", "service"),
        _ => ("l.severity_text", "severity"),
    };
    let span = bounds(filters.date_range.as_ref(), "-1h");
    let (seconds, _) = width(span, 50);
    let width_us = seconds * 1_000_000;
    let mut sql = Sql::new(project.id);
    let condition = match conditions(&mut sql, &filters, span, true, None) {
        Ok(condition) => condition,
        Err(refusal) => return refusal.into_response(),
    };
    let statement = format!(
        "SELECT CAST(l.timestamp_us / {width_us} AS INTEGER), {column}, CAST(count(*) AS INTEGER) \
         FROM log_records l WHERE {condition} GROUP BY 1, 2"
    );
    let rows = match sql
        .binds
        .query(&state.db, &statement, &[Type::I64, Type::String, Type::I64])
        .await
    {
        Ok(rows) => rows,
        Err(problem) => return unavailable(problem),
    };
    let mut totals: HashMap<String, i64> = HashMap::new();
    for row in &rows {
        *totals.entry(row.text(1)).or_default() += row.int(2);
    }
    let mut ranked: Vec<(String, i64)> = totals.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let top: Vec<String> = ranked
        .iter()
        .take(10)
        .map(|(value, _)| value.clone())
        .collect();
    let mut cells: BTreeMap<(i64, String), i64> = BTreeMap::new();
    for row in &rows {
        let value = row.text(1);
        let value = if top.contains(&value) {
            value
        } else {
            OTHER_VALUE.to_owned()
        };
        *cells.entry((row.int(0), value)).or_default() += row.int(2);
    }
    let first = span.0 / width_us;
    let last = span.1 / width_us;
    let mut points = Vec::new();
    for bucket in first..=last {
        let found: Vec<(&String, &i64)> = cells
            .range((bucket, String::new())..(bucket + 1, String::new()))
            .map(|((_, value), count)| (value, count))
            .collect();
        if found.is_empty() {
            points.push(
                json!({ "time": seconds_iso(bucket * width_us), key: "(no value)", "count": 0 }),
            );
        }
        for (value, count) in found {
            points.push(
                json!({ "time": seconds_iso(bucket * width_us), key: value, "count": count }),
            );
        }
    }
    Json(Value::Array(points)).into_response()
}

#[derive(Deserialize)]
struct ListParams {
    attribute_type: Option<String>,
    search: Option<String>,
    key: Option<String>,
    value: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    #[serde(rename = "dateRange")]
    date_range: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    #[serde(rename = "serviceNames")]
    service_names: Option<String>,
}

impl ListParams {
    /// Filters from query parameters, where objects and lists come as JSON text.
    fn filters(&self) -> Filters {
        let range = self
            .date_range
            .as_deref()
            .and_then(|text| serde_json::from_str::<DateRangeInput>(text).ok())
            .or_else(|| {
                self.date_from.as_ref().map(|from| DateRangeInput {
                    date_from: Some(from.clone()),
                    date_to: self.date_to.clone(),
                    ..DateRangeInput::default()
                })
            });
        Filters {
            date_range: range,
            service_names: self
                .service_names
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok()),
            ..Filters::default()
        }
    }

    fn column(&self) -> (&'static str, &'static str) {
        match self.attribute_type.as_deref() {
            Some("resource") => (RESOURCE_ATTRIBUTES, "log_resource_attribute"),
            _ => ("l.attributes", "log_attribute"),
        }
    }
}

/// Attribute names in the newest [`SAMPLE`] lines of the range, `?search=` narrowing them.
async fn attributes(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(params): Query<ListParams>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let filters = params.filters();
    let (column, kind) = params.column();
    let mut sql = Sql::new(project.id);
    let condition = match conditions(
        &mut sql,
        &filters,
        bounds(filters.date_range.as_ref(), "-1h"),
        true,
        None,
    ) {
        Ok(condition) => condition,
        Err(refusal) => return refusal.into_response(),
    };
    let search = match params.search.as_deref().filter(|search| !search.is_empty()) {
        Some(search) => format!(
            " WHERE instr(lower(j.key), lower({})) > 0",
            sql.binds.text(search)
        ),
        None => String::new(),
    };
    let limit = params.limit.unwrap_or(100).clamp(1, 1_000);
    let offset = params.offset.unwrap_or(0).min(MAX_OFFSET);
    let keys = format!(
        "SELECT DISTINCT j.key FROM ({}) s, json_each(s.a) j{search}",
        sample(&format!("{column} AS a"), &condition)
    );
    let count = format!("SELECT CAST(count(*) AS INTEGER) FROM ({keys})");
    let page = format!("{keys} ORDER BY 1 LIMIT {limit} OFFSET {offset}");
    let rows = match sql
        .binds
        .clone()
        .query(&state.db, &page, &[Type::String])
        .await
    {
        Ok(rows) => rows,
        Err(problem) => return unavailable(problem),
    };
    // A first page that isn't full already counts them all.
    let count = if offset == 0 && rows.len() < limit {
        rows.len() as i64
    } else {
        match sql.binds.query(&state.db, &count, &[Type::I64]).await {
            Ok(count) => count.first().map_or(0, |row| row.int(0)),
            Err(problem) => return unavailable(problem),
        }
    };
    let results: Vec<Value> = rows
        .iter()
        .map(|row| json!({ "name": row.text(0), "propertyFilterType": kind, "matchedOn": "key" }))
        .collect();
    Json(json!({ "results": results, "count": count })).into_response()
}

/// The newest [`SAMPLE`] lines matching `condition`, with the `columns` of `log_records l`.
fn sample(columns: &str, condition: &str) -> String {
    format!(
        "SELECT {columns} FROM log_records l WHERE {condition} \
         ORDER BY l.timestamp_us DESC, l.uuid DESC LIMIT {SAMPLE}"
    )
}

/// An attribute's values in the newest [`SAMPLE`] lines that have one matching `?value=`, among the newest
/// [`WINDOW`] lines of the range, most frequent first. The resource's `service.name` in a range without
/// an end: every service seen since it began, newest first.
async fn values(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(params): Query<ListParams>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Some(key) = params.key.clone() else {
        return bad_request("key is required");
    };
    match value_counts(&state.db, project.id, &params, &key).await {
        Ok(rows) => {
            let results: Vec<Value> = rows
                .iter()
                .map(|row| json!({ "id": row.text(0), "name": row.text(0), "count": row.int(1) }))
                .collect();
            Json(json!({ "results": results, "refreshing": false })).into_response()
        }
        Err(response) => response,
    }
}

/// [`values`]' rows: each value and its count; a refused or failed read as its response.
async fn value_counts(
    db: &toasty::Db,
    project: uuid::Uuid,
    params: &ListParams,
    key: &str,
) -> Result<Vec<Row>, Response> {
    let filters = params.filters();
    let (_, kind) = params.column();
    let mut sql = Sql::new(project);
    let span = bounds(filters.date_range.as_ref(), "-1h");
    let limit = params.limit.unwrap_or(100).clamp(1, 1_000);
    let offset = params.offset.unwrap_or(0).min(MAX_OFFSET);
    let search = |sql: &mut Sql, text: &str| match params.value.as_deref() {
        Some(value) if !value.is_empty() => format!(
            " AND instr(lower({text}), lower({})) > 0",
            sql.binds.text(value)
        ),
        _ => String::new(),
    };
    let services = key == "service.name" && kind == "log_resource_attribute";
    let ends = filters
        .date_range
        .as_ref()
        .is_some_and(|range| range.date_to.as_deref().is_some_and(|to| !to.is_empty()));
    let statement = if services && !ends {
        let name = "CAST(json_extract(r.attributes, '$.\"service.name\"') AS TEXT)";
        let since = sql.binds.int(span.0);
        let mut narrow = search(&mut sql, "s.name");
        if let Some(names) = filters
            .service_names
            .as_ref()
            .filter(|names| !names.is_empty())
        {
            let names: Vec<String> = names.iter().map(|name| sql.binds.text(name)).collect();
            narrow += &format!(" AND s.name IN ({})", names.join(", "));
        }
        format!(
            "SELECT s.name, CAST(0 AS INTEGER) FROM (SELECT {name} AS name, max(r.last_seen_us) AS seen \
             FROM log_resources r WHERE r.project_id = ?1 AND r.last_seen_us >= {since} GROUP BY 1) s \
             WHERE s.name IS NOT NULL{narrow} ORDER BY s.seen DESC, 1 LIMIT {limit} OFFSET {offset}"
        )
    } else if services {
        // `log_resources` can't bound the end of a range: count the lines, by the indexed column.
        let condition = conditions(&mut sql, &filters, span, true, None)
            .map_err(IntoResponse::into_response)?;
        let search = search(&mut sql, "l.service_name");
        format!(
            "SELECT l.service_name, CAST(count(*) AS INTEGER) FROM log_records l \
             WHERE {condition} AND l.service_name <> ''{search} \
             GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT {limit} OFFSET {offset}"
        )
    } else {
        let property = sql
            .property(kind, key)
            .map_err(|problem| bad_request(problem.0))?;
        let text = property.text();
        let mut first = Sql::new(project);
        let condition = conditions(&mut first, &filters, span, true, None)
            .map_err(IntoResponse::into_response)?;
        let from = first
            .binds
            .query(db, &window_start(&condition), &[Type::I64])
            .await
            .map_err(unavailable)?
            .first()
            .map_or(span.0, |row| row.int(0));
        let condition = conditions(&mut sql, &filters, (from, span.1), true, None)
            .map_err(IntoResponse::into_response)?;
        let search = search(&mut sql, &text);
        let lines = sample(
            &format!("{text} AS v"),
            &format!("{condition} AND {text} IS NOT NULL{search}"),
        );
        format!(
            "SELECT s.v, CAST(count(*) AS INTEGER) FROM ({lines}) s \
             GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT {limit} OFFSET {offset}"
        )
    };
    sql.binds
        .query(db, &statement, &[Type::String, Type::I64])
        .await
        .map_err(unavailable)
}

/// The time of the [`WINDOW`]th newest line matching `condition`, read from the time index alone; no row
/// when the range holds fewer.
fn window_start(condition: &str) -> String {
    format!(
        "SELECT l.timestamp_us FROM log_records l WHERE {condition} \
         ORDER BY l.timestamp_us DESC, l.uuid DESC LIMIT 1 OFFSET {}",
        WINDOW - 1
    )
}

async fn has_logs(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let sql = Sql::new(project.id);
    let statement = "SELECT CAST(count(*) AS INTEGER) FROM (SELECT 1 FROM log_records l WHERE l.project_id = ?1 LIMIT 1)";
    match sql.binds.query(&state.db, statement, &[Type::I64]).await {
        Ok(rows) => Json(json!({ "hasLogs": rows.first().is_some_and(|row| row.int(0) > 0) }))
            .into_response(),
        Err(problem) => unavailable(problem),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = "COVERING INDEX index_log_records_by_project_id_and_timestamp_us_and_uuid_and_severity_text_and_service_name";

    fn params(key: &str, date_range: Value, services: &[&str], value: &str) -> ListParams {
        ListParams {
            attribute_type: None,
            search: None,
            key: Some(key.to_owned()),
            value: Some(value.to_owned()),
            limit: None,
            offset: None,
            date_range: Some(date_range.to_string()),
            date_from: None,
            date_to: None,
            service_names: Some(json!(services).to_string()),
        }
    }

    /// The window's start is read from the time index alone, in its order.
    #[tokio::test]
    async fn the_window_starts_by_the_index_alone() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let mut sql = Sql::new(uuid::Uuid::nil());
        let filters = Filters {
            service_names: Some(vec!["checkout".to_owned()]),
            ..Filters::default()
        };
        let condition = conditions(&mut sql, &filters, (0, 1), true, None).unwrap();
        let plan = sql.binds.plan(&db, &window_start(&condition)).await;
        assert!(plan.iter().any(|step| step.contains(INDEX)), "{plan:?}");
        assert!(!plan.iter().any(|step| step.contains("B-TREE")), "{plan:?}");
    }

    /// Values come from the newest [`WINDOW`] lines of the range at the request's services, never older.
    #[tokio::test]
    async fn values_are_looked_for_in_the_newest_lines_of_the_range() {
        let mut db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let now = jiff::Timestamp::now().as_microsecond();
        let minute = 60_000_000;
        let lines = (0..10)
            .map(|at| ("a", now - 50 * minute + at, json!({ "k": "old" })))
            .chain((0..30).map(|at| {
                let k = if at < 5 {
                    json!({ "k": "new" })
                } else {
                    json!({})
                };
                ("a", now - 40 * minute + at, k)
            }))
            .chain((0..30).map(|at| ("b", now - 30 * minute + at, json!({ "k": "b" }))));
        for (service, at, attributes) in lines {
            toasty::sql::statement(
                "INSERT INTO log_records (uuid, project_id, timestamp_us, observed_us, body, severity_text, \
                 severity_number, service_name, attributes, resource_attributes, resource_fingerprint, \
                 instrumentation_scope, event_name, trace_id, span_id) \
                 VALUES (?1, ?2, ?3, ?3, '', 'info', 9, ?4, ?5, '{}', '', '', '', '', '')",
            )
            .bind(uuid::Uuid::now_v7().as_bytes().to_vec())
            .bind(project.as_bytes().to_vec())
            .bind(at)
            .bind(service.to_owned())
            .bind(attributes.to_string())
            .exec(&mut db)
            .await
            .unwrap();
        }
        let iso = |ago: i64| iso(now - ago * minute);
        let hour = json!({ "date_from": "-1h" });
        let cases = [
            (params("k", hour.clone(), &[], ""), vec![("b", 30)]),
            (params("k", hour.clone(), &["a"], ""), vec![("new", 5)]),
            (params("k", hour.clone(), &["a"], "OLD"), vec![]),
            (
                params(
                    "k",
                    json!({ "date_from": "-1h", "date_to": iso(35) }),
                    &[],
                    "",
                ),
                vec![("new", 5)],
            ),
            (
                params(
                    "k",
                    json!({ "date_from": "-1h", "date_to": iso(45) }),
                    &[],
                    "",
                ),
                vec![("old", 10)],
            ),
        ];
        for (at, (params, expected)) in cases.iter().enumerate() {
            let rows = value_counts(&db, project, params, "k").await.unwrap();
            let counts: Vec<(String, i64)> =
                rows.iter().map(|row| (row.text(0), row.int(1))).collect();
            let expected: Vec<(String, i64)> = expected
                .iter()
                .map(|(value, count)| (value.to_string(), *count))
                .collect();
            assert_eq!(counts, expected, "case {at}");
        }
    }
}
