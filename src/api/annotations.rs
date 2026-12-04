//! PostHog's annotations API, adapted from its products/annotations/backend (MIT), see THIRD_PARTY_NOTICES.md.

use std::collections::HashMap;

use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use toasty::stmt::Type;
use uuid::Uuid;

use super::insights::{user_basic, users};
use super::rows::{Binds, Row, escape_like};
use super::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{Annotation, Insight, Project, User};
use crate::{organization, projects};

/// `content` in characters, as PostHog bounds it.
pub const MAX_CONTENT_CHARS: usize = 8_192;
/// `emoji` in characters, as PostHog bounds it.
pub const MAX_EMOJI_CHARS: usize = 16;
/// Annotations a project holds that aren't deleted.
pub const MAX_LIVE: i64 = 10_000;
/// A list page: PostHog's default, and the most it answers (a larger `limit` is cut).
pub const MAX_LIMIT: usize = 1_000;
/// `search` in characters, and the words it is split into.
pub const MAX_SEARCH_CHARS: usize = 200;
pub const MAX_SEARCH_TERMS: usize = 16;

const INSIGHT: &str = "dashboard_item";
const DASHBOARD: &str = "dashboard";
const ORGANIZATION: &str = "organization";
const RECORDING: &str = "recording";
const SCOPES: [&str; 5] = [INSIGHT, DASHBOARD, "project", ORGANIZATION, RECORDING];
const CREATION_TYPES: [&str; 2] = ["USR", "GIT"];
const NOT_FOUND: &str = "No Annotation matches the given query.";
const DATETIME_FORMATS: &str = "Datetime has wrong format. Use one of these formats instead: YYYY-MM-DDThh:mm[:ss[.uuuuuu]][+HH:MM|-HH:MM|Z].";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project}/annotations/",
            get(list).post(create),
        )
        .route(
            "/api/projects/{project}/annotations/{id}/",
            get(retrieve)
                .patch(partial_update)
                .put(update)
                .delete(refuse_delete),
        )
}

/// PostHog soft-deletes by `PATCH {"deleted": true}` and refuses `DELETE` with an empty 405.
async fn refuse_delete() -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

/// A 400 in PostHog's shape: DRF's `code`, and the field it is about (`None` for the whole request).
#[derive(Debug, PartialEq)]
struct Invalid {
    code: &'static str,
    detail: String,
    attr: Option<&'static str>,
}

impl Invalid {
    fn new(attr: Option<&'static str>, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
            attr,
        }
    }

    fn field(attr: &'static str, detail: impl Into<String>) -> Self {
        Self::new(Some(attr), "invalid", detail)
    }
}

impl IntoResponse for Invalid {
    fn into_response(self) -> Response {
        let body = json!({ "type": "validation_error", "code": self.code, "detail": self.detail, "attr": self.attr });
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    }
}

fn not_found() -> Response {
    let body = json!({ "type": "invalid_request", "code": "not_found", "detail": NOT_FOUND, "attr": null });
    (StatusCode::NOT_FOUND, Json(body)).into_response()
}

/// A time as DRF writes it: UTC, `Z`, and microseconds only when there are any.
fn drf_time(ms: i64) -> Option<String> {
    let time = jiff::Timestamp::from_millisecond(ms).ok()?;
    let format = if time.subsec_millisecond() == 0 {
        "%Y-%m-%dT%H:%M:%SZ"
    } else {
        "%Y-%m-%dT%H:%M:%S.%6fZ"
    };
    Some(time.strftime(format).to_string())
}

/// An ISO 8601 time as Python's `fromisoformat` reads it: with an offset, or UTC without one; or a date alone.
fn parse_time(text: &str) -> Option<i64> {
    let text = text.trim().replacen(' ', "T", 1);
    let utc = jiff::tz::TimeZone::UTC;
    let time = if let Ok(time) = text.parse::<jiff::Timestamp>() {
        time
    } else if let Ok(time) = text.parse::<jiff::civil::DateTime>() {
        time.to_zoned_datetime(utc).ok()?.timestamp()
    } else {
        let date = text.parse::<jiff::civil::Date>().ok()?;
        date.to_zoned_datetime(utc).ok()?.timestamp()
    };
    Some(time.as_millisecond())
}

/// The query string as DRF's `query_params.get` reads it: the last value of each name.
fn params(query: Option<&str>) -> HashMap<String, String> {
    query
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect()
        })
        .unwrap_or_default()
}

/// DRF's `SearchFilter` terms: words and quoted phrases, split at whitespace and commas.
fn search_terms(search: &str) -> Vec<String> {
    let search = search.replace('\0', "");
    let mut terms = Vec::new();
    let mut chars = search.chars().peekable();
    while let Some(&first) = chars.peek() {
        if first.is_whitespace() {
            chars.next();
            continue;
        }
        if first == '"' || first == '\'' {
            chars.next();
            let phrase: String = chars.by_ref().take_while(|&c| c != first).collect();
            if !phrase.is_empty() {
                terms.push(phrase);
            }
            continue;
        }
        let mut word = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            word.push(c);
            chars.next();
        }
        terms.extend(
            word.split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned),
        );
    }
    terms
}

/// The query parameters that narrow every route, retrieve and update included (PostHog's `_filters`).
#[derive(Debug, Default)]
struct Filters {
    scope: Option<&'static str>,
    date_from: Option<i64>,
    date_to: Option<i64>,
    hidden: Option<bool>,
    terms: Vec<String>,
}

impl Filters {
    fn parse(params: &HashMap<String, String>) -> Result<Self, Invalid> {
        let scope = match params.get("scope").map(String::as_str) {
            None | Some("") => None,
            Some(scope) => {
                let scope = if scope == "insight" { INSIGHT } else { scope };
                let known = SCOPES.into_iter().find(|known| *known == scope);
                Some(known.ok_or_else(|| {
                    Invalid::new(None, "invalid", format!("Invalid scope: {scope}"))
                })?)
            }
        };
        let date = |name: &'static str| -> Result<Option<i64>, Invalid> {
            match params.get(name).map(String::as_str) {
                None | Some("") => Ok(None),
                Some(text) => parse_time(text).map(Some).ok_or_else(|| {
                    Invalid::new(
                        None,
                        "invalid",
                        format!("Invalid date range: {name} must be a valid ISO 8601 date"),
                    )
                }),
            }
        };
        let (date_from, date_to) = (date("date_from")?, date("date_to")?);
        if let (Some(from), Some(to)) = (date_from, date_to)
            && from > to
        {
            return Err(Invalid::new(
                None,
                "invalid",
                "Invalid date range: date_from must be before date_to",
            ));
        }
        let hidden = params
            .get("hidden_in_user_interface")
            .map(|value| matches!(value.to_lowercase().as_str(), "true" | "1" | "yes"));
        let search = params.get("search").map(String::as_str).unwrap_or_default();
        let chars = search.chars().count();
        if chars > MAX_SEARCH_CHARS {
            return Err(Invalid::new(
                Some("search"),
                "max_length",
                format!("search is {chars} characters; it can be at most {MAX_SEARCH_CHARS}."),
            ));
        }
        let terms = search_terms(search);
        if terms.len() > MAX_SEARCH_TERMS {
            return Err(Invalid::new(
                Some("search"),
                "max_length",
                format!(
                    "search has {} words; it can have at most {MAX_SEARCH_TERMS}.",
                    terms.len()
                ),
            ));
        }
        Ok(Self {
            scope,
            date_from,
            date_to,
            hidden,
            terms,
        })
    }

    /// The filters' conditions, each `AND …`, bound into `binds`.
    fn sql(&self, binds: &mut Binds) -> String {
        let mut sql = String::new();
        if let Some(scope) = self.scope {
            sql.push_str(&format!(" AND a.scope = {}", binds.text(scope)));
        }
        if let Some(from) = self.date_from {
            sql.push_str(&format!(" AND a.date_marker_ms >= {}", binds.int(from)));
        }
        if let Some(to) = self.date_to {
            sql.push_str(&format!(" AND a.date_marker_ms <= {}", binds.int(to)));
        }
        match self.hidden {
            Some(true) => sql.push_str(" AND a.hidden_in_user_interface = 1"),
            Some(false) => sql.push_str(" AND coalesce(a.hidden_in_user_interface, 0) = 0"),
            None => {}
        }
        for term in &self.terms {
            let pattern = binds.text(&format!("%{}%", escape_like(term)));
            sql.push_str(&format!(" AND a.content LIKE {pattern} ESCAPE '\\'"));
        }
        sql
    }

    /// Whether other projects' `organization` annotations can match.
    fn takes_organization(&self) -> bool {
        self.scope.is_none_or(|scope| scope == ORGANIZATION)
    }

    /// Whether annotations without a date can match.
    fn takes_undated(&self) -> bool {
        self.date_from.is_none() && self.date_to.is_none()
    }
}

/// `id, content, date_marker_ms, creation_type, insight_id, dashboard_id, dashboard name, insight short id, name and
/// derived name, created_by, created_at_ms, updated_at_ms, deleted, scope, emoji, hidden, project_id`.
const COLUMNS: &str = "a.id, a.content, a.date_marker_ms, a.creation_type, a.insight_id, a.dashboard_id, d.name, \
    i.short_id, i.name, i.derived_name, a.created_by, a.created_at_ms, a.updated_at_ms, a.deleted, a.scope, a.emoji, \
    a.hidden_in_user_interface, a.project_id";
const COLUMN_TYPES: &[Type] = &[
    Type::I64,
    Type::String,
    Type::I64,
    Type::String,
    Type::I64,
    Type::I64,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::Bytes,
    Type::I64,
    Type::I64,
    Type::Bool,
    Type::String,
    Type::String,
    Type::Bool,
    Type::Bytes,
];
const FROM: &str = "FROM annotations a LEFT JOIN insights i ON i.id = a.insight_id \
    LEFT JOIN dashboards d ON d.id = a.dashboard_id";
/// An annotation scoped to a soft-deleted insight or dashboard is hidden until its parent is restored.
const PARENT_LIVE: &str = "(a.scope <> 'dashboard_item' OR coalesce(i.deleted, 0) = 0) \
    AND (a.scope <> 'dashboard' OR coalesce(d.deleted, 0) = 0)";
const NEWEST_FIRST: &str = "a.date_marker_ms DESC, a.id DESC";
const BY_ID: &str = "a.id DESC";
const LIVE_COUNT: &str =
    "SELECT CAST(count(*) AS INTEGER) FROM annotations a WHERE a.project_id = ?1 AND a.deleted = 0";

fn annotation_json(row: &Row, users: &HashMap<Uuid, User>) -> Value {
    json!({
        "id": row.int(0),
        "content": row.optional_text(1),
        "date_marker": row.optional_int(2).and_then(drf_time),
        "creation_type": row.text(3),
        "dashboard_item": row.optional_int(4),
        "dashboard_id": row.optional_int(5),
        "dashboard_name": row.optional_text(6),
        "insight_short_id": row.optional_text(7),
        "insight_name": row.optional_text(8),
        "insight_derived_name": row.optional_text(9),
        "created_by": user_basic(users, row.optional_uuid(10)),
        "created_at": drf_time(row.int(11)),
        "updated_at": drf_time(row.int(12)),
        "deleted": row.flag(13),
        "scope": row.text(14),
        "emoji": row.optional_text(15),
        "hidden_in_user_interface": row.optional_flag(16),
    })
}

/// One run of the list in index order: a project's own annotations, or another's `organization` ones, either
/// those without a date (by id) or those with one (newest first).
struct Stream {
    binds: Binds,
    conditions: String,
    order: &'static str,
}

impl Stream {
    fn keys_sql(&self, binds: &mut Binds, rows: i64) -> String {
        format!(
            "SELECT a.id, a.date_marker_ms {FROM} WHERE {} ORDER BY {} LIMIT {}",
            self.conditions,
            self.order,
            binds.int(rows)
        )
    }

    fn page_sql(&self, binds: &mut Binds, rows: i64, skip: i64) -> String {
        format!(
            "SELECT {COLUMNS} {FROM} WHERE {} ORDER BY {} LIMIT {} OFFSET {}",
            self.conditions,
            self.order,
            binds.int(rows),
            binds.int(skip)
        )
    }
}

/// The conditions of `project`'s own live annotations (`own`) or its `organization` ones, under `filters`.
fn branch(project: Uuid, own: bool, filters: &Filters) -> (Binds, String) {
    let mut binds = Binds::new(project);
    let mut conditions = String::from("a.project_id = ?1");
    if !own {
        conditions.push_str(&format!(
            " AND a.scope = 'organization' AND a.organization_id = {}",
            binds.uuid(organization::ID)
        ));
    }
    conditions.push_str(" AND a.deleted = 0 AND ");
    conditions.push_str(PARENT_LIVE);
    conditions.push_str(&filters.sql(&mut binds));
    (binds, conditions)
}

/// The streams of one branch: undated annotations first, as PostgreSQL sorts NULL first in descending order.
fn streams(binds: &Binds, conditions: &str, filters: &Filters) -> Vec<Stream> {
    let mut streams = Vec::new();
    if filters.takes_undated() {
        streams.push(Stream {
            binds: binds.clone(),
            conditions: format!("{conditions} AND a.date_marker_ms IS NULL"),
            order: BY_ID,
        });
    }
    streams.push(Stream {
        binds: binds.clone(),
        conditions: format!("{conditions} AND a.date_marker_ms IS NOT NULL"),
        order: NEWEST_FIRST,
    });
    streams
}

/// `limit` and `offset` as DRF's `LimitOffsetPagination` reads them, `limit` cut to [`MAX_LIMIT`].
fn page_bounds(params: &HashMap<String, String>) -> (usize, usize) {
    let limit = params
        .get("limit")
        .and_then(|limit| limit.trim().parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .map_or(MAX_LIMIT, |limit| limit.min(MAX_LIMIT));
    let offset = params
        .get("offset")
        .and_then(|offset| offset.trim().parse::<usize>().ok())
        .unwrap_or(0);
    (limit, offset)
}

/// DRF's `next` and `previous`: the request's parameters, sorted, with `limit` and `offset` replaced.
fn page_link(
    base: &str,
    params: &HashMap<String, String>,
    limit: usize,
    offset: Option<usize>,
) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .filter(|(key, _)| key.as_str() != "limit" && key.as_str() != "offset")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    pairs.push(("limit".into(), limit.to_string()));
    if let Some(offset) = offset {
        pairs.push(("offset".into(), offset.to_string()));
    }
    pairs.sort();
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    format!("{base}?{query}")
}

/// Merges the streams' keys in the list's order: undated by id, then newest first; returns each row's stream and
/// position.
fn merge(keys: &[Vec<(i64, Option<i64>)>]) -> Vec<(usize, usize)> {
    let mut all: Vec<(bool, i64, i64, usize, usize)> = keys
        .iter()
        .enumerate()
        .flat_map(|(stream, rows)| {
            rows.iter()
                .enumerate()
                .map(move |(at, (id, date))| (date.is_some(), -date.unwrap_or(0), -id, stream, at))
        })
        .collect();
    all.sort_unstable();
    all.into_iter()
        .map(|(_, _, _, stream, at)| (stream, at))
        .collect()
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
    let filters = match Filters::parse(&params) {
        Ok(filters) => filters,
        Err(invalid) => return invalid.into_response(),
    };
    let (limit, offset) = page_bounds(&params);
    match read_page(&state, &project, &filters, limit, offset).await {
        Ok((count, rows)) => {
            let mut db = state.db.clone();
            let users = match users(&mut db).await {
                Ok(users) => users,
                Err(error) => return unavailable(error),
            };
            let base = format!("/api/projects/{}/annotations/", project.number);
            let next = offset.saturating_add(limit);
            let previous = (offset > 0).then(|| {
                let back = offset.saturating_sub(limit);
                page_link(&base, &params, limit, (back > 0).then_some(back))
            });
            Json(json!({
                "count": count,
                "next": (next < count).then(|| page_link(&base, &params, limit, Some(next))),
                "previous": previous,
                "results": rows.iter().map(|row| annotation_json(row, &users)).collect::<Vec<_>>(),
            }))
            .into_response()
        }
        Err(error) => unavailable(error),
    }
}

/// The page of the visible annotations `filters` keep, and how many they keep: each branch is read in index order,
/// first its keys up to the page's end, then only the page's rows.
async fn read_page(
    state: &AppState,
    project: &Project,
    filters: &Filters,
    limit: usize,
    offset: usize,
) -> toasty::Result<(usize, Vec<Row>)> {
    let mut branches = vec![branch(project.id, true, filters)];
    if filters.takes_organization() {
        let mut db = state.db.clone();
        let others = projects::list(&mut db)
            .await
            .map_err(|error| toasty::Error::from_args(format_args!("{error}")))?;
        branches.extend(
            others
                .iter()
                .filter(|other| other.id != project.id)
                .map(|other| branch(other.id, false, filters)),
        );
    }
    let mut count = 0;
    let mut all = Vec::new();
    for (binds, conditions) in &branches {
        let rows = binds
            .clone()
            .query(
                &state.db,
                &format!("SELECT CAST(count(*) AS INTEGER) {FROM} WHERE {conditions}"),
                &[Type::I64],
            )
            .await?;
        count += rows.first().map_or(0, |row| row.int(0).max(0) as usize);
        all.extend(streams(binds, conditions, filters));
    }
    let end = i64::try_from(offset.saturating_add(limit)).unwrap_or(i64::MAX);
    let mut keys = Vec::with_capacity(all.len());
    for stream in &all {
        let mut binds = stream.binds.clone();
        let sql = stream.keys_sql(&mut binds, end);
        let rows = binds
            .query(&state.db, &sql, &[Type::I64, Type::I64])
            .await?;
        keys.push(
            rows.iter()
                .map(|row| (row.int(0), row.optional_int(1)))
                .collect::<Vec<_>>(),
        );
    }
    let page: Vec<(usize, usize)> = merge(&keys).into_iter().skip(offset).take(limit).collect();
    let mut fetched: Vec<HashMap<usize, Row>> = Vec::with_capacity(all.len());
    for (index, stream) in all.iter().enumerate() {
        let positions: Vec<usize> = page
            .iter()
            .filter(|(of, _)| *of == index)
            .map(|(_, at)| *at)
            .collect();
        let (Some(first), Some(last)) = (positions.iter().min(), positions.iter().max()) else {
            fetched.push(HashMap::new());
            continue;
        };
        let mut binds = stream.binds.clone();
        let sql = stream.page_sql(&mut binds, (last - first + 1) as i64, *first as i64);
        let rows = binds.query(&state.db, &sql, COLUMN_TYPES).await?;
        fetched.push(
            rows.into_iter()
                .enumerate()
                .map(|(at, row)| (first + at, row))
                .collect(),
        );
    }
    let rows = page
        .iter()
        .filter_map(|(stream, at)| fetched[*stream].remove(at))
        .collect();
    Ok((count, rows))
}

/// Reads annotation `id` as the project of `binds` sees it: its own, or an `organization` one, under `filters`.
fn visible_sql(binds: &mut Binds, id: i64, filters: &Filters, include_deleted: bool) -> String {
    let id = binds.int(id);
    let organization = binds.uuid(organization::ID);
    let deleted = if include_deleted {
        ""
    } else {
        " AND a.deleted = 0"
    };
    format!(
        "SELECT {COLUMNS} {FROM} WHERE a.id = {id} AND (a.project_id = ?1 OR (a.scope = 'organization' \
         AND a.organization_id = {organization})){deleted} AND {PARENT_LIVE}{}",
        filters.sql(binds)
    )
}

/// Reads annotation `id` of the project of `binds`, deleted or not, as a write left it.
fn stored_sql(binds: &mut Binds, id: i64) -> String {
    format!(
        "SELECT {COLUMNS} {FROM} WHERE a.id = {} AND a.project_id = ?1",
        binds.int(id)
    )
}

async fn respond(state: &AppState, project: Uuid, id: i64, status: StatusCode) -> Response {
    let mut binds = Binds::new(project);
    let sql = stored_sql(&mut binds, id);
    let rows = binds.query(&state.db, &sql, COLUMN_TYPES).await;
    let mut db = state.db.clone();
    match (rows, users(&mut db).await) {
        (Ok(rows), Ok(users)) => match rows.first() {
            Some(row) => (status, Json(annotation_json(row, &users))).into_response(),
            None => not_found(),
        },
        (Err(error), _) | (_, Err(error)) => unavailable(error),
    }
}

async fn retrieve(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let filters = match Filters::parse(&params(query.as_deref())) {
        Ok(filters) => filters,
        Err(invalid) => return invalid.into_response(),
    };
    let Ok(id) = id.parse::<i64>() else {
        return not_found();
    };
    let mut binds = Binds::new(project.id);
    let sql = visible_sql(&mut binds, id, &filters, false);
    let rows = binds.query(&state.db, &sql, COLUMN_TYPES).await;
    let mut db = state.db.clone();
    match (rows, users(&mut db).await) {
        (Ok(rows), Ok(users)) => match rows.first() {
            Some(row) => Json(annotation_json(row, &users)).into_response(),
            None => not_found(),
        },
        (Err(error), _) | (_, Err(error)) => unavailable(error),
    }
}

/// The fields a create or change sends, each `None` when absent; `Some(None)` is an explicit null.
#[derive(Debug, Default)]
struct Write {
    content: Option<Option<String>>,
    date_marker: Option<Option<i64>>,
    creation_type: Option<String>,
    insight: Option<Option<i64>>,
    dashboard: Option<Option<i64>>,
    deleted: Option<bool>,
    scope: Option<String>,
    emoji: Option<Option<String>>,
    hidden: Option<Option<bool>>,
}

/// The name Python gives a JSON value's type, as DRF's messages show it.
fn python_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// A value as Python's `str()` writes it in DRF's messages.
fn python_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

fn null_refused(attr: &'static str) -> Invalid {
    Invalid::new(Some(attr), "null", "This field may not be null.")
}

/// DRF's `CharField(allow_null, allow_blank)`: trimmed, at most `max` characters, no NUL.
fn char_field(value: &Value, attr: &'static str, max: usize) -> Result<Option<String>, Invalid> {
    let text = match value {
        Value::Null => return Ok(None),
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => return Err(Invalid::new(Some(attr), "invalid", "Not a valid string.")),
    };
    let chars = text.chars().count();
    if chars > max {
        return Err(Invalid::new(
            Some(attr),
            "max_length",
            format!("Ensure this field has no more than {max} characters; it has {chars}."),
        ));
    }
    if text.contains('\0') {
        return Err(Invalid::new(
            Some(attr),
            "null_characters_not_allowed",
            "Null characters are not allowed.",
        ));
    }
    Ok(Some(text))
}

/// DRF's `BooleanField`: `true`, `false`, and the strings and numbers it reads as them.
fn boolean(value: &Value, attr: &'static str) -> Result<bool, Invalid> {
    let read = match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(1.0) => Some(true),
            Some(0.0) => Some(false),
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
    };
    read.ok_or_else(|| Invalid::new(Some(attr), "invalid", "Must be a valid boolean."))
}

/// DRF's `ChoiceField`: one of `choices`.
fn choice(value: &Value, attr: &'static str, choices: &[&str]) -> Result<String, Invalid> {
    match value {
        Value::Null => Err(null_refused(attr)),
        Value::String(text) if choices.contains(&text.as_str()) => Ok(text.clone()),
        other => Err(Invalid::new(
            Some(attr),
            "invalid_choice",
            format!("\"{}\" is not a valid choice.", python_text(other)),
        )),
    }
}

/// An insight id as PostHog's `InsightReferenceField` casts it: Python's `int()`, an empty string as null.
fn insight_reference(value: &Value) -> Result<Option<i64>, Invalid> {
    let incorrect = || {
        Invalid::new(
            Some("dashboard_item"),
            "incorrect_type",
            format!(
                "Incorrect type. Expected pk value, received {}.",
                python_type(value)
            ),
        )
    };
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text.is_empty() => Ok(None),
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| incorrect()),
        Value::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(id), _) => Ok(Some(id)),
            (None, Some(real)) if real.is_finite() => Ok(Some(real.trunc() as i64)),
            _ => Err(incorrect()),
        },
        _ => Err(incorrect()),
    }
}

/// DRF's `IntegerField(allow_null)`: an integer, or its text with an optional `.0`.
fn integer(value: &Value, attr: &'static str) -> Result<Option<i64>, Invalid> {
    let invalid = || Invalid::new(Some(attr), "invalid", "A valid integer is required.");
    let text = match value {
        Value::Null => return Ok(None),
        Value::String(text) if text.chars().count() > 1_000 => {
            return Err(Invalid::new(
                Some(attr),
                "max_string_length",
                "String value too large.",
            ));
        }
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => return Err(invalid()),
    };
    let trimmed = text.trim_end();
    let digits = match trimmed.rfind('.') {
        Some(dot) if trimmed[dot + 1..].bytes().all(|byte| byte == b'0') => &trimmed[..dot],
        _ => trimmed,
    };
    match digits.trim().parse::<i128>() {
        Ok(number) => Ok(Some(i64::try_from(number).unwrap_or(i64::MAX))),
        Err(_) => Err(invalid()),
    }
}

/// DRF's refusal of a body that isn't an object, naming its Python type.
fn object(body: &Value) -> Result<&Map<String, Value>, Invalid> {
    body.as_object().ok_or_else(|| {
        Invalid::new(
            None,
            "invalid",
            format!(
                "Invalid data. Expected a dictionary, but got {}.",
                python_type(body)
            ),
        )
    })
}

impl Write {
    /// The fields of `body`, each checked as `AnnotationSerializer` checks it; the first refusal in its field order.
    fn parse(body: &Map<String, Value>) -> Result<Self, Invalid> {
        let mut write = Self::default();
        if let Some(value) = body.get("content") {
            write.content = Some(char_field(value, "content", MAX_CONTENT_CHARS)?);
        }
        if let Some(value) = body.get("date_marker") {
            write.date_marker = Some(match value {
                Value::Null => None,
                Value::String(text) => Some(
                    parse_time(text)
                        .ok_or_else(|| Invalid::field("date_marker", DATETIME_FORMATS))?,
                ),
                _ => return Err(Invalid::field("date_marker", DATETIME_FORMATS)),
            });
        }
        if let Some(value) = body.get("creation_type") {
            write.creation_type = Some(choice(value, "creation_type", &CREATION_TYPES)?);
        }
        if let Some(value) = body.get("dashboard_item") {
            write.insight = Some(insight_reference(value)?);
        }
        if let Some(value) = body.get("dashboard_id") {
            write.dashboard = Some(integer(value, "dashboard_id")?);
        }
        if let Some(value) = body.get("deleted") {
            if value.is_null() {
                return Err(null_refused("deleted"));
            }
            write.deleted = Some(boolean(value, "deleted")?);
        }
        if let Some(value) = body.get("scope") {
            write.scope = Some(choice(value, "scope", &SCOPES)?);
        }
        if let Some(value) = body.get("emoji") {
            write.emoji = Some(
                char_field(value, "emoji", MAX_EMOJI_CHARS)?.filter(|emoji| !emoji.is_empty()),
            );
        }
        if let Some(value) = body.get("hidden_in_user_interface") {
            write.hidden = Some(match value {
                Value::Null => None,
                value => Some(boolean(value, "hidden_in_user_interface")?),
            });
        }
        Ok(write)
    }
}

/// An insight or dashboard an annotation points at.
#[derive(Clone, Copy, Debug)]
struct Parent {
    id: i64,
    deleted: bool,
}

/// What a change needs of the stored annotation.
struct Current {
    id: i64,
    project_id: Uuid,
    scope: String,
    insight_id: Option<i64>,
    dashboard_id: Option<i64>,
    deleted: bool,
}

impl Current {
    fn of(row: &Row) -> Self {
        Self {
            id: row.int(0),
            project_id: row.uuid(17),
            scope: row.text(14),
            insight_id: row.optional_int(4),
            dashboard_id: row.optional_int(5),
            deleted: row.flag(13),
        }
    }
}

/// Reads insight or dashboard (`table`) `id` of the project of `binds`, deleted or not.
fn parent_sql(binds: &mut Binds, table: &str, id: i64) -> String {
    format!(
        "SELECT id, deleted FROM {table} WHERE id = {} AND project_id = ?1",
        binds.int(id)
    )
}

async fn parent_in(
    executor: &mut dyn toasty::Executor,
    table: &str,
    project: Uuid,
    id: i64,
) -> toasty::Result<Option<Parent>> {
    let mut binds = Binds::new(project);
    let sql = parent_sql(&mut binds, table, id);
    let rows = binds
        .query_on(executor, &sql, &[Type::I64, Type::Bool])
        .await?;
    Ok(rows.first().map(|row| Parent {
        id: row.int(0),
        deleted: row.flag(1),
    }))
}

/// A refusal, or a database failure that answers 503.
enum Failure {
    Invalid(Invalid),
    Database(toasty::Error),
}

impl From<Invalid> for Failure {
    fn from(invalid: Invalid) -> Self {
        Self::Invalid(invalid)
    }
}

impl From<toasty::Error> for Failure {
    fn from(error: toasty::Error) -> Self {
        Self::Database(error)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Self::Invalid(invalid) => invalid.into_response(),
            Self::Database(error) => unavailable(error),
        }
    }
}

/// The insight and dashboard the annotation has after `write`, checked as PostHog's serializer and facade check
/// them: a new pointer names a live parent of the project; the stored one may name a deleted one.
async fn parents_after(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    current: Option<&Current>,
    write: &Write,
) -> Result<(Option<Parent>, Option<Parent>), Failure> {
    let stored_insight_id = current.and_then(|current| current.insight_id);
    let stored_dashboard_id = current.and_then(|current| current.dashboard_id);
    let insight = match write.insight {
        Some(Some(id)) => {
            let found = parent_in(executor, "insights", project, id).await?;
            match found {
                Some(parent) if !parent.deleted || Some(parent.id) == stored_insight_id => {
                    Some(parent)
                }
                _ => {
                    return Err(Invalid::new(
                        Some("dashboard_item"),
                        "does_not_exist",
                        format!("Invalid pk \"{id}\" - object does not exist."),
                    )
                    .into());
                }
            }
        }
        Some(None) => None,
        None => match stored_insight_id {
            Some(id) => Insight::filter_by_id(id)
                .first()
                .exec(executor)
                .await?
                .map(|insight| Parent {
                    id: insight.id,
                    deleted: insight.deleted,
                }),
            None => None,
        },
    };
    if write.scope.as_deref() == Some(RECORDING) {
        return Err(Invalid::new(None, "invalid", "Recording scope is deprecated").into());
    }
    let stored_dashboard = match stored_dashboard_id {
        Some(id) => parent_in(executor, "dashboards", project, id).await?,
        None => None,
    };
    let dashboard = match write.dashboard {
        Some(Some(id)) => match parent_in(executor, "dashboards", project, id).await? {
            Some(parent)
                if !parent.deleted
                    || stored_dashboard.is_some_and(|stored| stored.id == parent.id) =>
            {
                Some(parent)
            }
            _ => return Err(Invalid::field("dashboard_id", "Dashboard not found.").into()),
        },
        Some(None) => None,
        None => stored_dashboard,
    };
    Ok((insight, dashboard))
}

/// PostHog's scope rules (`_check_write`): a create checks only an explicit scope; a change checks the scope the
/// annotation will have, except on a stored row that already lacks that parent.
fn check_scope(
    current: Option<&Current>,
    write: &Write,
    insight: Option<Parent>,
    dashboard: Option<Parent>,
) -> Result<(), Invalid> {
    let scope = write.scope.as_deref();
    let checked = match current {
        None => scope,
        Some(current) => Some(scope.unwrap_or(&current.scope)),
    };
    let stored_without = |kind: &str, pointer: fn(&Current) -> Option<i64>| {
        current.is_some_and(|current| current.scope == kind && pointer(current).is_none())
    };
    if checked == Some(INSIGHT)
        && insight.is_none()
        && !stored_without(INSIGHT, |current| current.insight_id)
    {
        return Err(Invalid::field(
            "dashboard_item",
            "Set `dashboard_item` to the insight ID when the scope is `dashboard_item`.",
        ));
    }
    if checked == Some(DASHBOARD)
        && dashboard.is_none()
        && !stored_without(DASHBOARD, |current| current.dashboard_id)
    {
        return Err(Invalid::field(
            "dashboard_id",
            "Set `dashboard_id` to the dashboard ID when the scope is `dashboard`.",
        ));
    }
    let effective = scope.unwrap_or(current.map_or(INSIGHT, |current| current.scope.as_str()));
    if effective == INSIGHT && insight.is_some_and(|parent| parent.deleted) {
        return Err(Invalid::field(
            "dashboard_item",
            "This insight is deleted. Restore it, or pick a different scope.",
        ));
    }
    if effective == DASHBOARD && dashboard.is_some_and(|parent| parent.deleted) {
        return Err(Invalid::field(
            "dashboard_id",
            "This dashboard is deleted. Restore it, or pick a different scope.",
        ));
    }
    Ok(())
}

/// Refuses a write that would give `project` more than [`MAX_LIVE`] annotations that aren't deleted.
async fn within_bound(executor: &mut dyn toasty::Executor, project: Uuid) -> Result<(), Failure> {
    let rows = Binds::new(project)
        .query_on(executor, LIVE_COUNT, &[Type::I64])
        .await?;
    let live = rows.first().map_or(0, |row| row.int(0));
    if live >= MAX_LIVE {
        return Err(Invalid::new(
            None,
            "max_annotations",
            format!(
                "This project would have {} annotations; a project can have at most {}. Delete one first.",
                grouped(live + 1),
                grouped(MAX_LIVE)
            ),
        )
        .into());
    }
    Ok(())
}

/// `10000` as `10,000`.
fn grouped(number: i64) -> String {
    let digits = number.unsigned_abs().to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if number < 0 { format!("-{out}") } else { out }
}

/// Runs `work` in one write transaction: it holds the write turn until the commit.
async fn in_transaction<F>(state: &AppState, work: F) -> Result<i64, Failure>
where
    F: AsyncFnOnce(&mut toasty::Transaction<'_>) -> Result<i64, Failure>,
{
    let mut db = state.db.clone();
    let mut tx = db.transaction().await?;
    let id = work(&mut tx).await?;
    tx.commit().await?;
    Ok(id)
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
    let write = match object(&body).and_then(Write::parse) {
        Ok(write) => write,
        Err(invalid) => return invalid.into_response(),
    };
    let created = in_transaction(&state, async |tx| {
        let (insight, dashboard) = parents_after(tx, project.id, None, &write).await?;
        check_scope(None, &write, insight, dashboard)?;
        if write.deleted != Some(true) {
            within_bound(tx, project.id).await?;
        }
        let now = now_ms();
        let created = toasty::create!(Annotation {
            project_id: project.id,
            organization_id: organization::ID,
            content: write.content.clone().flatten(),
            date_marker_ms: write.date_marker.flatten(),
            scope: write.scope.clone().unwrap_or_else(|| INSIGHT.to_owned()),
            insight_id: insight.map(|parent| parent.id),
            dashboard_id: dashboard.map(|parent| parent.id),
            emoji: write.emoji.clone().flatten(),
            creation_type: write
                .creation_type
                .clone()
                .unwrap_or_else(|| "USR".to_owned()),
            hidden_in_user_interface: write.hidden.flatten(),
            deleted: write.deleted.unwrap_or(false),
            created_by: Some(user.id),
            created_at_ms: now,
            updated_at_ms: now,
        })
        .exec(tx)
        .await?;
        Ok(created.id)
    })
    .await;
    match created {
        Ok(id) => respond(&state, project.id, id, StatusCode::CREATED).await,
        Err(failure) => failure.into_response(),
    }
}

async fn partial_update(
    user: CurrentUser,
    state: State<AppState>,
    path: Path<(String, String)>,
    query: RawQuery,
    body: Json<Value>,
) -> Response {
    change(user, state, path, query, body, true).await
}

async fn update(
    user: CurrentUser,
    state: State<AppState>,
    path: Path<(String, String)>,
    query: RawQuery,
    body: Json<Value>,
) -> Response {
    change(user, state, path, query, body, false).await
}

/// `PATCH` (`partial`) reaches a deleted annotation, to restore it; `PUT` doesn't. The project the change comes from
/// takes the annotation over, so an `organization` one narrowed to a project stays where it was edited.
async fn change(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    Json(body): Json<Value>,
    partial: bool,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let filters = match Filters::parse(&params(query.as_deref())) {
        Ok(filters) => filters,
        Err(invalid) => return invalid.into_response(),
    };
    let Ok(id) = id.parse::<i64>() else {
        return not_found();
    };
    let changed = in_transaction(&state, async |tx| {
        let mut binds = Binds::new(project.id);
        let sql = visible_sql(&mut binds, id, &filters, partial);
        let Some(row) = binds
            .query_on(tx, &sql, COLUMN_TYPES)
            .await?
            .into_iter()
            .next()
        else {
            return Ok(0);
        };
        let current = Current::of(&row);
        let write = object(&body).and_then(Write::parse)?;
        let (insight, dashboard) = parents_after(tx, project.id, Some(&current), &write).await?;
        check_scope(Some(&current), &write, insight, dashboard)?;
        let deleted = write.deleted.unwrap_or(current.deleted);
        if !deleted && (current.deleted || current.project_id != project.id) {
            within_bound(tx, project.id).await?;
        }
        let Some(mut stored) = Annotation::filter_by_id(current.id)
            .first()
            .exec(tx)
            .await?
        else {
            return Ok(0);
        };
        let insight_id = match write.insight {
            Some(_) => insight.map(|parent| parent.id),
            None => stored.insight_id,
        };
        let dashboard_id = match write.dashboard {
            Some(_) => dashboard.map(|parent| parent.id),
            None => stored.dashboard_id,
        };
        toasty::update!(stored {
            project_id: project.id,
            content: write
                .content
                .clone()
                .unwrap_or_else(|| stored.content.clone()),
            date_marker_ms: write.date_marker.unwrap_or(stored.date_marker_ms),
            scope: write.scope.clone().unwrap_or_else(|| stored.scope.clone()),
            insight_id: insight_id,
            dashboard_id: dashboard_id,
            emoji: write.emoji.clone().unwrap_or_else(|| stored.emoji.clone()),
            creation_type: write
                .creation_type
                .clone()
                .unwrap_or_else(|| stored.creation_type.clone()),
            hidden_in_user_interface: write.hidden.unwrap_or(stored.hidden_in_user_interface),
            deleted: deleted,
            updated_at_ms: now_ms(),
        })
        .exec(tx)
        .await?;
        Ok(stored.id)
    })
    .await;
    match changed {
        Ok(0) => not_found(),
        Ok(id) => respond(&state, project.id, id, StatusCode::OK).await,
        Err(failure) => failure.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_splits_as_drf_does() {
        assert_eq!(search_terms("  deploy  v2 "), ["deploy", "v2"]);
        assert_eq!(search_terms("a,b , c"), ["a", "b", "c"]);
        assert_eq!(
            search_terms("\"new checkout\" flag"),
            ["new checkout", "flag"]
        );
        assert!(search_terms(" , ").is_empty());
    }

    #[test]
    fn times_read_as_python_reads_them() {
        assert_eq!(
            parse_time("2020-01-01T00:00:00.000000Z"),
            Some(1_577_836_800_000)
        );
        assert_eq!(
            parse_time("2020-01-01T01:00:00+01:00"),
            Some(1_577_836_800_000)
        );
        assert_eq!(parse_time("2020-01-01T00:00:00"), Some(1_577_836_800_000));
        assert_eq!(parse_time("2020-01-01"), Some(1_577_836_800_000));
        assert_eq!(parse_time("yesterday"), None);
        assert_eq!(
            drf_time(1_704_164_645_000).as_deref(),
            Some("2024-01-02T03:04:05Z")
        );
        assert_eq!(
            drf_time(1_704_164_645_120).as_deref(),
            Some("2024-01-02T03:04:05.120000Z")
        );
    }

    #[test]
    fn undated_rows_come_first_then_newest() {
        let undated = vec![(9, None), (4, None)];
        let dated = vec![(2, Some(300)), (7, Some(200)), (3, Some(200))];
        let other = vec![(8, Some(250)), (5, None)];
        let order: Vec<(usize, usize)> = merge(&[undated, dated, other]);
        assert_eq!(
            order,
            [(0, 0), (2, 1), (0, 1), (1, 0), (2, 0), (1, 1), (1, 2)]
        );
    }

    #[test]
    fn integers_read_as_drf_reads_them() {
        assert_eq!(integer(&json!("12.000"), "dashboard_id"), Ok(Some(12)));
        assert_eq!(integer(&json!(12.0), "dashboard_id"), Ok(Some(12)));
        assert!(integer(&json!(12.5), "dashboard_id").is_err());
        assert!(integer(&json!(true), "dashboard_id").is_err());
        assert_eq!(insight_reference(&json!("")), Ok(None));
        assert_eq!(
            insight_reference(&json!(true)).unwrap_err().detail,
            "Incorrect type. Expected pk value, received bool."
        );
    }

    fn has(plan: &[String], text: &str) -> bool {
        plan.iter().any(|step| step.contains(text))
    }

    /// Each read walks an index of the project in the list's order: no table scan, no sort.
    #[tokio::test]
    async fn reads_walk_the_project_indexes_in_order() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = Uuid::now_v7();
        let narrowed = [
            "",
            "scope=project",
            "scope=organization",
            "date_from=2026-01-01&date_to=2026-02-01",
            "hidden_in_user_interface=false&search=deploy%20v2",
        ];
        for (query, own) in narrowed
            .iter()
            .flat_map(|query| [(query, true), (query, false)])
        {
            let filters = Filters::parse(&params(Some(query))).unwrap();
            let (binds, conditions) = branch(project, own, &filters);
            for stream in streams(&binds, &conditions, &filters) {
                let mut keys = stream.binds.clone();
                let sql = stream.keys_sql(&mut keys, 1_000);
                let plan = keys.plan(&db, &sql).await;
                assert!(
                    has(&plan, "USING INDEX index_annotations_by_project_id"),
                    "{plan:?}"
                );
                assert!(!has(&plan, "SORTER"), "{sql}: {plan:?}");
                assert!(!has(&plan, "SCAN a"), "{plan:?}");
                let mut page = stream.binds.clone();
                let sql = stream.page_sql(&mut page, 100, 0);
                let plan = page.plan(&db, &sql).await;
                assert!(!has(&plan, "SORTER") && !has(&plan, "SCAN a"), "{plan:?}");
            }
            let count = binds
                .clone()
                .plan(
                    &db,
                    &format!("SELECT CAST(count(*) AS INTEGER) {FROM} WHERE {conditions}"),
                )
                .await;
            assert!(!has(&count, "SCAN a"), "{count:?}");
        }
        for query in narrowed {
            let filters = Filters::parse(&params(Some(query))).unwrap();
            for include_deleted in [true, false] {
                let mut binds = Binds::new(project);
                let sql = visible_sql(&mut binds, 1, &filters, include_deleted);
                let plan = binds.plan(&db, &sql).await;
                assert!(has(&plan, "SEARCH a USING INTEGER PRIMARY KEY"), "{plan:?}");
                assert!(!has(&plan, "SCAN"), "{plan:?}");
            }
        }
        let mut binds = Binds::new(project);
        let sql = stored_sql(&mut binds, 1);
        let plan = binds.plan(&db, &sql).await;
        assert!(
            has(&plan, "SEARCH a USING INTEGER PRIMARY KEY") && !has(&plan, "SCAN"),
            "{plan:?}"
        );
        let plan = Binds::new(project).plan(&db, LIVE_COUNT).await;
        assert!(
            has(&plan, "USING COVERING INDEX") || has(&plan, "USING INDEX"),
            "{plan:?}"
        );
        assert!(!has(&plan, "SCAN"), "{plan:?}");
        for table in ["insights", "dashboards"] {
            let mut binds = Binds::new(project);
            let sql = parent_sql(&mut binds, table, 1);
            let plan = binds.plan(&db, &sql).await;
            assert!(
                has(&plan, "USING INTEGER PRIMARY KEY") && !has(&plan, "SCAN"),
                "{plan:?}"
            );
        }
    }
}
