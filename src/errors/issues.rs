//! Managing issues, adapted from PostHog's `products/error_tracking/backend/` (MIT, Copyright (c) 2023 PostHog).
//! The issue answer, statuses, assignment, merge, split, bulk changes and fingerprints (docs/compat/errors.md §4).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::store::FINGERPRINT_KEY;
use super::symbol_sets::page;
use crate::api::rows::{Binds, Row, iso};
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{ErrorIssue, Project, User};

/// The most issues one merge or bulk change names, and the most fingerprints one split names (D9).
pub const MAX_IDS: usize = 1_000;
/// The longest fingerprint a request may name, in bytes.
pub const MAX_FINGERPRINT_BYTES: usize = 1_024;
/// The longest issue name a request may set, in characters.
pub const MAX_NAME_CHARS: usize = 1_000;
/// The longest issue description a request may set, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 10_000;
/// `GET issues/` and `fingerprints/`: rows a page has unless `limit` says otherwise, and at most.
const DEFAULT_PAGE: usize = 100;
const MAX_PAGE: usize = 1_000;
/// `issues/values/`: the most values it answers, and the longest `value` it matches, in characters.
const MAX_VALUES: usize = 100;
const MAX_VALUE_CHARS: usize = 1_000;
/// `issues/values/` draws its values from the project's newest issues, this many at most.
const VALUES_READ: usize = 10_000;
/// Ids sought in one statement of a merge or a bulk change, each by its own keyed select.
const CHUNK: usize = 50;
/// Indexes Turso 0.8.4 is told to use: unprompted it seeks another index of the table by `project_id` alone.
const ISSUE_KEY: (&str, &str) = ("sqlite_autoindex_error_issues_1", "id");
const BY_CREATED: &str = "index_error_issues_by_project_id_and_created_at_ms_and_id";
const BY_ISSUE: &str = "index_error_fingerprints_by_project_id_and_issue_id";
const BY_FINGERPRINT_ID: &str = "index_error_fingerprints_by_project_id_and_id";
const BY_FIRST_SEEN: &str = "index_error_fingerprints_by_project_id_and_first_seen_ms";
const ASSIGNMENT_KEY: &str = "sqlite_autoindex_error_issue_assignments_1";
const BY_USER: &str = "index_error_issue_assignments_by_project_id_and_user_id";

const STATUSES: &[&str] = &["active", "resolved", "suppressed"];
const SEVERITIES: &[&str] = &["low", "medium", "high", "critical"];
const RESOLVED_UNTIL: &[&str] = &["next_occurrence", "new_release"];

pub fn routes() -> Router<AppState> {
    let at = |path: &str| format!("/api/projects/{{project}}/error_tracking/{path}");
    Router::new()
        .route(&at("issues/"), get(list))
        .route(&at("issues/exists/"), get(exists))
        .route(&at("issues/values/"), get(values))
        .route(&at("issues/tag_definitions/"), get(tag_definitions))
        .route(&at("issues/bulk/"), post(bulk))
        .route(
            &at("issues/{issue}/"),
            get(retrieve).patch(update).put(update),
        )
        .route(&at("issues/{issue}/assign/"), patch(assign))
        .route(&at("issues/{issue}/merge/"), post(merge))
        .route(&at("issues/{issue}/split/"), post(split))
        .route(&at("issues/{issue}/tag/"), patch(tag))
        .route(&at("fingerprints/"), get(fingerprints))
        .route(&at("fingerprints/resolve/"), get(resolve_fingerprint))
        .route(&at("fingerprints/{id}/"), get(fingerprint))
}

/// A 400 in PostHog's shape, with DRF's `code` and the field it is about.
#[derive(Debug)]
pub(crate) struct Refusal {
    code: &'static str,
    detail: String,
    attr: Option<String>,
}

impl Refusal {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>, attr: Option<&str>) -> Self {
        Self {
            code,
            detail: detail.into(),
            attr: attr.map(str::to_owned),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let body = json!({ "type": "validation_error", "code": self.code, "detail": self.detail, "attr": self.attr });
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    }
}

fn not_found(detail: &str) -> Response {
    let body =
        json!({ "type": "invalid_request", "code": "not_found", "detail": detail, "attr": null });
    (StatusCode::NOT_FOUND, Json(body)).into_response()
}

pub(crate) fn issue_not_found() -> Response {
    not_found("Issue not found")
}

/// The name Python gives a JSON value's type, as DRF's messages show it.
pub(crate) fn python_type(value: &Value) -> &'static str {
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

fn required(attr: &str) -> Refusal {
    Refusal::new("required", "This field is required.", Some(attr))
}

fn null(attr: &str) -> Refusal {
    Refusal::new("null", "This field may not be null.", Some(attr))
}

/// DRF's `ChoiceField`: one of `choices`, or null when `nullable`.
pub(crate) fn choice(
    value: &Value,
    choices: &[&str],
    attr: &str,
    nullable: bool,
) -> Result<Option<String>, Refusal> {
    match value {
        Value::Null if nullable => Ok(None),
        Value::Null => Err(null(attr)),
        Value::String(text) if choices.contains(&text.as_str()) => Ok(Some(text.clone())),
        other => {
            let text = match other {
                Value::String(text) => text.clone(),
                Value::Bool(flag) => if *flag { "True" } else { "False" }.to_owned(),
                other => other.to_string(),
            };
            Err(Refusal::new(
                "invalid_choice",
                format!("\"{text}\" is not a valid choice."),
                Some(attr),
            ))
        }
    }
}

/// DRF's `CharField`: a string, or a number as its text, trimmed; null when `nullable`; at most `max` characters.
pub(crate) fn text(
    value: &Value,
    attr: &str,
    nullable: bool,
    blank: bool,
    max: usize,
) -> Result<Option<String>, Refusal> {
    let raw = match value {
        Value::Null if nullable => return Ok(None),
        Value::Null => return Err(null(attr)),
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => return Err(Refusal::new("invalid", "Not a valid string.", Some(attr))),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() && !blank {
        return Err(Refusal::new(
            "blank",
            "This field may not be blank.",
            Some(attr),
        ));
    }
    let chars = trimmed.chars().count();
    if chars > max {
        return Err(Refusal::new(
            "max_length",
            format!("{attr} is {chars} characters; it can be at most {max}."),
            Some(attr),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// DRF's `ListField` of `UUIDField`s, non-empty, at most [`MAX_IDS`] of them.
fn uuid_list(value: Option<&Value>, attr: &str, what: &str) -> Result<Vec<uuid::Uuid>, Refusal> {
    let items = match value {
        None => return Err(required(attr)),
        Some(Value::Null) => return Err(null(attr)),
        Some(Value::Array(items)) => items,
        Some(other) => {
            return Err(Refusal::new(
                "not_a_list",
                format!(
                    "Expected a list of items but got type \"{}\".",
                    python_type(other)
                ),
                Some(attr),
            ));
        }
    };
    if items.is_empty() {
        return Err(Refusal::new(
            "empty",
            "This list may not be empty.",
            Some(attr),
        ));
    }
    within_ids(items.len(), attr, what)?;
    items
        .iter()
        .enumerate()
        .map(|(at, item)| {
            item.as_str()
                .and_then(|text| uuid::Uuid::parse_str(text).ok())
                .ok_or_else(|| {
                    Refusal::new(
                        "invalid",
                        "Must be a valid UUID.",
                        Some(&format!("{attr}__{at}")),
                    )
                })
        })
        .collect()
}

fn within_ids(count: usize, attr: &str, what: &str) -> Result<(), Refusal> {
    match count > MAX_IDS {
        true => Err(Refusal::new(
            "max_length",
            format!("`{attr}` has {count} items; {what} takes at most {MAX_IDS}."),
            Some(attr),
        )),
        false => Ok(()),
    }
}

/// Refuses a fingerprint longer than [`MAX_FINGERPRINT_BYTES`].
pub(crate) fn within_fingerprint(fingerprint: &str, attr: &str) -> Result<(), Refusal> {
    match fingerprint.len() > MAX_FINGERPRINT_BYTES {
        true => Err(Refusal::new(
            "max_length",
            format!(
                "The fingerprint is {} bytes; it can be at most {MAX_FINGERPRINT_BYTES}.",
                fingerprint.len()
            ),
            Some(attr),
        )),
        false => Ok(()),
    }
}

/// Who an issue is assigned to: a user by Oxtrail's user UUID (D1), or a role, which Oxtrail has none of (D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Assignee {
    User(uuid::Uuid),
    Role(uuid::Uuid),
}

/// PostHog's assignee `{id, type}`, or null (`None`), checked as its write serializer does.
pub(crate) fn assignee(value: Option<&Value>, attr: &str) -> Result<Option<Assignee>, Refusal> {
    let object = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(object)) => object,
        Some(other) => {
            return Err(Refusal::new(
                "invalid",
                format!(
                    "Invalid data. Expected a dictionary, but got {}.",
                    python_type(other)
                ),
                Some(attr),
            ));
        }
    };
    let id_attr = format!("{attr}__id");
    let id = match object.get("id") {
        None => return Err(required(&id_attr)),
        Some(Value::Null) => return Err(null(&id_attr)),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) if !number.is_f64() => number.to_string(),
        Some(_) => {
            return Err(Refusal::new(
                "invalid",
                "Expected a user ID or role UUID.",
                Some(&id_attr),
            ));
        }
    };
    let type_attr = format!("{attr}__type");
    let kind = match object.get("type") {
        None => return Err(required(&type_attr)),
        Some(kind) => choice(kind, &["user", "role"], &type_attr, false)?,
    };
    let parsed = uuid::Uuid::parse_str(&id).ok();
    match (kind.as_deref(), parsed) {
        (Some("user"), Some(id)) => Ok(Some(Assignee::User(id))),
        (Some("user"), None) => Err(Refusal::new(
            "invalid",
            "Provide a user ID.",
            Some(&id_attr),
        )),
        (_, Some(id)) => Ok(Some(Assignee::Role(id))),
        (_, None) => Err(Refusal::new(
            "invalid",
            "Provide a valid role UUID.",
            Some(&id_attr),
        )),
    }
}

/// The user to assign, or PostHog's refusal for an assignee that isn't one of Oxtrail's users.
async fn assignee_user(db: &toasty::Db, assignee: Assignee) -> Result<uuid::Uuid, Response> {
    match assignee {
        Assignee::Role(_) => Err(Refusal::new(
            "invalid_input",
            "Assignee role does not belong to this organization.",
            None,
        )
        .into_response()),
        Assignee::User(id) => match User::filter_by_id(id).first().exec(&mut db.clone()).await {
            Ok(Some(user)) => Ok(user.id),
            Ok(None) => Err(Refusal::new(
                "invalid_input",
                "Assignee user does not belong to this organization.",
                None,
            )
            .into_response()),
            Err(error) => Err(unavailable(error)),
        },
    }
}

/// `{"id": "<user uuid>", "type": "user"}`, or null.
pub(crate) fn assignee_json(user: Option<uuid::Uuid>) -> Value {
    user.map_or(
        Value::Null,
        |user| json!({ "id": user.to_string(), "type": "user" }),
    )
}

/// The columns of [`ISSUE_SELECT`]: the issue, its assignee and its latest release.
pub(crate) const ISSUE_COLUMNS: &[Type] = &[
    Type::Bytes,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::I64,
    Type::I64,
    Type::String,
    Type::Bytes,
    Type::Bytes,
    Type::String,
    Type::String,
    Type::I64,
];

/// The issues of project `?1` with what their answer shows; conditions on `i` follow.
pub(crate) const ISSUE_SELECT: &str = "SELECT i.id, i.name, i.description, i.status, i.severity, \
    CAST(i.first_seen_ms AS INTEGER), CAST(i.resolved_at_ms AS INTEGER), i.resolved_until, a.user_id, \
    r.id, r.version, r.name, CAST(r.created_at_ms AS INTEGER) \
    FROM error_issues i \
    LEFT JOIN error_issue_assignments a INDEXED BY sqlite_autoindex_error_issue_assignments_1 \
    ON a.project_id = i.project_id AND a.issue_id = i.id \
    LEFT JOIN error_releases r ON r.id = i.latest_release_id \
    WHERE i.project_id = ?1";

/// A row of [`ISSUE_SELECT`] in PostHog's `ErrorTrackingIssue` shape.
pub(crate) fn issue_json(row: &Row) -> Value {
    let release = row.optional_uuid(9).map(|id| {
        json!({
            "id": id,
            "version": row.text(10),
            "project": row.text(11),
            "created_at": iso(row.int(12)),
        })
    });
    json!({
        "id": row.uuid(0),
        "status": row.text(3),
        "severity": row.optional_text(4),
        "name": row.optional_text(1),
        "description": row.optional_text(2),
        "first_seen": row.optional_int(5).map(iso),
        "assignee": assignee_json(row.optional_uuid(8)),
        "external_issues": [],
        "cohort": null,
        "resolved_at": row.optional_int(6).map(iso),
        "resolved_until": row.optional_text(7),
        "latest_release": release,
    })
}

/// The issue `id` of `project` in its answer shape; `None` when it isn't the project's.
pub(crate) async fn read_issue(
    db: &toasty::Db,
    project: uuid::Uuid,
    id: uuid::Uuid,
) -> toasty::Result<Option<Value>> {
    let mut binds = Binds::new(project);
    let sql = format!("{ISSUE_SELECT} AND i.id = {}", binds.uuid(id));
    let rows = binds.query(db, &sql, ISSUE_COLUMNS).await?;
    Ok(rows.first().map(issue_json))
}

async fn issue_answer(state: &AppState, project: &Project, id: uuid::Uuid) -> Response {
    match read_issue(&state.db, project.id, id).await {
        Ok(Some(issue)) => Json(issue).into_response(),
        Ok(None) => issue_not_found(),
        Err(error) => unavailable(error),
    }
}

/// `limit` and `offset` as DRF's `LimitOffsetPagination` reads them, `limit` cut to [`MAX_PAGE`].
fn page_bounds(query: &HashMap<String, String>) -> (usize, usize) {
    let limit = query
        .get("limit")
        .and_then(|limit| limit.parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .map_or(DEFAULT_PAGE, |limit| limit.min(MAX_PAGE));
    let offset = query
        .get("offset")
        .and_then(|offset| offset.parse::<usize>().ok())
        .unwrap_or(0);
    (limit, offset)
}

fn count_of(rows: &[Row]) -> usize {
    rows.first().map_or(0, |row| row.int(0).max(0) as usize)
}

/// `GET issues/`: the project's issues, newest first.
async fn list(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let (limit, offset) = page_bounds(&query);
    let count = Binds::new(project.id)
        .query(
            &state.db,
            "SELECT CAST(count(*) AS INTEGER) FROM error_issues WHERE project_id = ?1",
            &[Type::I64],
        )
        .await;
    let mut binds = Binds::new(project.id);
    let sql = format!(
        "{ISSUE_SELECT} ORDER BY i.created_at_ms DESC, i.id DESC LIMIT {} OFFSET {}",
        binds.int(limit as i64),
        binds.int(offset.min(i64::MAX as usize) as i64)
    );
    let rows = binds.query(&state.db, &sql, ISSUE_COLUMNS).await;
    match (count, rows) {
        (Ok(count), Ok(rows)) => {
            let base = format!("/api/projects/{}/error_tracking/issues/", project.number);
            let results = rows.iter().map(issue_json).collect();
            Json(page(&base, &[], count_of(&count), limit, offset, results)).into_response()
        }
        (Err(error), _) | (_, Err(error)) => unavailable(error),
    }
}

/// `GET issues/exists/`: whether the project has any issue.
async fn exists(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let rows = Binds::new(project.id)
        .query(
            &state.db,
            "SELECT 1 FROM error_issues WHERE project_id = ?1 LIMIT 1",
            &[Type::I64],
        )
        .await;
    match rows {
        Ok(rows) => Json(json!({ "exists": !rows.is_empty() })).into_response(),
        Err(error) => unavailable(error),
    }
}

/// `GET issues/values/?key=&value=`: severities, names or descriptions containing `value`, for a filter's picker.
async fn values(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let value = query.get("value").map(|value| value.to_lowercase());
    if let Some(value) = &value
        && value.chars().count() > MAX_VALUE_CHARS
    {
        return Refusal::new(
            "max_length",
            format!(
                "value is {} characters; it can be at most {MAX_VALUE_CHARS}.",
                value.chars().count()
            ),
            Some("value"),
        )
        .into_response();
    }
    let value = value.filter(|value| !value.is_empty());
    let column = match query.get("key").map(String::as_str) {
        Some("severity") => {
            let found: Vec<Value> = SEVERITIES
                .iter()
                .filter(|severity| value.as_ref().is_none_or(|value| severity.contains(value)))
                .map(|severity| json!({ "name": severity }))
                .collect();
            return Json(json!({ "results": found, "refreshing": false })).into_response();
        }
        Some("name") => "name",
        Some("issue_description") => "description",
        _ => return Json(json!({ "results": [], "refreshing": false })).into_response(),
    };
    let mut binds = Binds::new(project.id);
    let sql = values_sql(&mut binds, column, value.as_deref(), VALUES_READ);
    match binds.query(&state.db, &sql, &[Type::String]).await {
        Ok(rows) => {
            let found: Vec<Value> = rows
                .iter()
                .map(|row| json!({ "name": row.text(0) }))
                .collect();
            Json(json!({ "results": found, "refreshing": false })).into_response()
        }
        Err(error) => unavailable(error),
    }
}

/// The distinct `column` values containing `value` among the `read` newest issues of project `?1`, in order.
fn values_sql(binds: &mut Binds, column: &str, value: Option<&str>, read: usize) -> String {
    let matching = value.map_or_else(String::new, |value| {
        format!(" AND instr(lower({column}), {}) > 0", binds.text(value))
    });
    format!(
        "SELECT DISTINCT {column} FROM (SELECT {column} FROM error_issues INDEXED BY {BY_CREATED} \
         WHERE project_id = ?1 ORDER BY created_at_ms DESC, id DESC LIMIT {read}) \
         WHERE {column} IS NOT NULL{matching} ORDER BY {column} LIMIT {MAX_VALUES}"
    )
}

/// `GET issues/tag_definitions/`: PostHog's answer while issue tags are off, as they are in Oxtrail.
async fn tag_definitions(_: CurrentUser) -> Response {
    Json(json!({ "results": [] })).into_response()
}

/// `PATCH issues/:id/tag/`: PostHog's 404 while issue tags are off, after its body is checked.
async fn tag(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, _)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(response) = find_project(&state, &project).await {
        return response;
    }
    let key = match body.get("key") {
        None => Err(required("key")),
        Some(key) => text(key, "key", false, false, 64),
    };
    let applied = match body.get("applied") {
        None => Err(required("applied")),
        Some(Value::Bool(_)) => Ok(()),
        Some(Value::Null) => Err(null("applied")),
        Some(_) => Err(Refusal::new(
            "invalid",
            "Must be a valid boolean.",
            Some("applied"),
        )),
    };
    if let Err(refusal) = key.and(applied) {
        return refusal.into_response();
    }
    not_found("Issue tags are off for this project.")
}

/// `GET issues/:id/`; with `?fingerprint=` that another issue now owns, 308 `{"issue_id": <that issue>}`.
async fn retrieve(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, issue)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(id) = uuid::Uuid::parse_str(&issue) else {
        return issue_not_found();
    };
    if let Some(fingerprint) = query.get("fingerprint").filter(|text| !text.is_empty()) {
        if let Err(refusal) = within_fingerprint(fingerprint, "fingerprint") {
            return refusal.into_response();
        }
        match owner(&state.db, project.id, fingerprint).await {
            Ok(Some(owner)) if owner != id => {
                return (
                    StatusCode::PERMANENT_REDIRECT,
                    Json(json!({ "issue_id": owner })),
                )
                    .into_response();
            }
            Ok(_) => {}
            Err(error) => return unavailable(error),
        }
    }
    issue_answer(&state, &project, id).await
}

/// The issue `fingerprint` belongs to in `project`.
async fn owner(
    db: &toasty::Db,
    project: uuid::Uuid,
    fingerprint: &str,
) -> toasty::Result<Option<uuid::Uuid>> {
    let mut binds = Binds::new(project);
    let sql = format!(
        "SELECT issue_id FROM error_fingerprints INDEXED BY {FINGERPRINT_KEY} WHERE project_id = ?1 AND fingerprint = {}",
        binds.text(fingerprint)
    );
    let rows = binds.query(db, &sql, &[Type::Bytes]).await?;
    Ok(rows.first().map(|row| row.uuid(0)))
}

/// What `PATCH`/`PUT issues/:id/` changes: each field `Some` when sent.
#[derive(Debug, Default)]
struct Changes {
    status: Option<String>,
    severity: Option<Option<String>>,
    name: Option<Option<String>>,
    description: Option<Option<String>>,
    resolved_until: Option<String>,
}

/// PostHog's write serializer: each field as DRF checks it, then `resolved_until` only with `status: "resolved"`.
fn changes(body: &Value) -> Result<Changes, Refusal> {
    let Value::Object(fields) = body else {
        return Err(Refusal::new(
            "invalid",
            format!(
                "Invalid data. Expected a dictionary, but got {}.",
                python_type(body)
            ),
            None,
        ));
    };
    let mut changes = Changes::default();
    if let Some(status) = fields.get("status") {
        changes.status = choice(status, STATUSES, "status", false)?;
    }
    if let Some(severity) = fields.get("severity") {
        changes.severity = Some(choice(severity, SEVERITIES, "severity", true)?);
    }
    if let Some(name) = fields.get("name") {
        changes.name = Some(text(name, "name", true, true, MAX_NAME_CHARS)?);
    }
    if let Some(description) = fields.get("description") {
        changes.description = Some(text(
            description,
            "description",
            true,
            true,
            MAX_DESCRIPTION_CHARS,
        )?);
    }
    if let Some(until) = fields.get("resolved_until") {
        changes.resolved_until = choice(until, RESOLVED_UNTIL, "resolved_until", true)?;
    }
    if changes.resolved_until.is_some() && changes.status.as_deref() != Some("resolved") {
        return Err(Refusal::new(
            "invalid",
            "Send it together with status resolved.",
            Some("resolved_until"),
        ));
    }
    Ok(changes)
}

/// PostHog's `_resolved_until_after`: the mode of an issue that ends `resolved`, `None` for any other.
pub(crate) fn resolved_until_after(
    status_before: &str,
    status_after: &str,
    before: Option<&str>,
    requested: Option<&str>,
) -> Option<String> {
    if status_after != "resolved" {
        return None;
    }
    if let Some(requested) = requested {
        return Some(requested.to_owned());
    }
    match status_before {
        "resolved" => before.map(str::to_owned),
        _ => Some("next_occurrence".to_owned()),
    }
}

/// An issue's status columns as a status write leaves them.
struct Status {
    status: String,
    resolved_at_ms: Option<i64>,
    resolved_until: Option<String>,
}

/// The status columns after setting `status` (unchanged when `None`) with `requested` mode, at `now`.
fn status_after(
    before: &str,
    resolved_at_ms: Option<i64>,
    until_before: Option<&str>,
    status: Option<&str>,
    requested: Option<&str>,
    now: i64,
) -> Status {
    let after = status.unwrap_or(before);
    let resolved_at_ms = match after != before {
        true => (after == "resolved").then_some(now),
        false => resolved_at_ms,
    };
    Status {
        status: after.to_owned(),
        resolved_at_ms,
        resolved_until: resolved_until_after(before, after, until_before, requested),
    }
}

/// `PATCH`/`PUT issues/:id/`: status (with `resolved_until`), severity, name and description, in one transaction.
async fn update(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, issue)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let changes = match changes(&body) {
        Ok(changes) => changes,
        Err(refusal) => return refusal.into_response(),
    };
    let Ok(id) = uuid::Uuid::parse_str(&issue) else {
        return issue_not_found();
    };
    let mut db = state.db.clone();
    let project_id = project.id;
    let updated = crate::db::detached(async move {
        let mut tx = db.transaction().await?;
        let Some(issue) = locked(&mut tx, project_id, id).await? else {
            return Ok(false);
        };
        let status = status_after(
            &issue.status,
            issue.resolved_at_ms,
            issue.resolved_until.as_deref(),
            changes.status.as_deref(),
            changes.resolved_until.as_deref(),
            now_ms(),
        );
        let severity = changes.severity.unwrap_or(issue.severity.clone());
        let name = changes.name.unwrap_or(issue.name.clone());
        let description = changes.description.unwrap_or(issue.description.clone());
        let mut issue = issue;
        toasty::update!(issue {
            status: status.status,
            resolved_at_ms: status.resolved_at_ms,
            resolved_until: status.resolved_until,
            severity: severity,
            name: name,
            description: description,
        })
        .exec(&mut tx)
        .await?;
        tx.commit().await?;
        Ok::<_, toasty::Error>(true)
    })
    .await;
    match updated {
        Ok(true) => issue_answer(&state, &project, id).await,
        Ok(false) => issue_not_found(),
        Err(error) => unavailable(error),
    }
}

/// Issue `id` of `project`, read in the transaction that writes it.
async fn locked(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    id: uuid::Uuid,
) -> toasty::Result<Option<ErrorIssue>> {
    Ok(ErrorIssue::filter_by_id(id)
        .first()
        .exec(tx)
        .await?
        .filter(|issue| issue.project_id == project))
}

/// Assigns issue `id` of `project` to `user`, or unassigns it; nothing changes when it already is.
async fn set_assignee(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    id: uuid::Uuid,
    user: Option<uuid::Uuid>,
) -> toasty::Result<()> {
    let mut binds = Binds::new(project);
    let issue = binds.uuid(id);
    match user {
        Some(user) => {
            let user = binds.uuid(user);
            let now = binds.int(now_ms());
            let sql = format!(
                "INSERT INTO error_issue_assignments (project_id, issue_id, user_id, created_at_ms) \
                 VALUES (?1, {issue}, {user}, {now}) \
                 ON CONFLICT (project_id, issue_id) DO UPDATE SET user_id = excluded.user_id, \
                 created_at_ms = excluded.created_at_ms WHERE user_id <> excluded.user_id"
            );
            binds.execute_on(tx, &sql).await?;
        }
        None => {
            let sql = format!(
                "DELETE FROM error_issue_assignments INDEXED BY {ASSIGNMENT_KEY} WHERE project_id = ?1 AND issue_id = {issue}"
            );
            binds.execute_on(tx, &sql).await?;
        }
    }
    Ok(())
}

/// `PATCH issues/:id/assign/ {"assignee": {"id", "type"} | null}`: `{"success": true}`.
async fn assign(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, issue)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let assignee = match assignee(body.get("assignee"), "assignee") {
        Ok(assignee) => assignee,
        Err(refusal) => return refusal.into_response(),
    };
    let Ok(id) = uuid::Uuid::parse_str(&issue) else {
        return issue_not_found();
    };
    let user = match assignee {
        None => None,
        Some(assignee) => match read_issue(&state.db, project.id, id).await {
            Ok(None) => return issue_not_found(),
            Err(error) => return unavailable(error),
            Ok(Some(_)) => match assignee_user(&state.db, assignee).await {
                Ok(user) => Some(user),
                Err(response) => return response,
            },
        },
    };
    let mut db = state.db.clone();
    let project_id = project.id;
    let assigned = crate::db::detached(async move {
        let mut tx = db.transaction().await?;
        if locked(&mut tx, project_id, id).await?.is_none() {
            return Ok(false);
        }
        set_assignee(&mut tx, project_id, id, user).await?;
        tx.commit().await?;
        Ok::<_, toasty::Error>(true)
    })
    .await;
    match assigned {
        Ok(true) => Json(json!({ "success": true })).into_response(),
        Ok(false) => issue_not_found(),
        Err(error) => unavailable(error),
    }
}

/// An issue as a merge reads it.
#[derive(Debug, Clone)]
struct Merged {
    id: uuid::Uuid,
    status: String,
    resolved_until: Option<String>,
    latest_release_id: Option<uuid::Uuid>,
    latest_release_ms: Option<i64>,
    first_seen_ms: Option<i64>,
}

/// The issues of `ids` that are `project`'s, read in the transaction.
async fn merged_rows(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    ids: &[uuid::Uuid],
) -> toasty::Result<Vec<Merged>> {
    let mut found = Vec::new();
    for chunk in ids.chunks(CHUNK) {
        let mut binds = Binds::new(project);
        let sql = keyed(
            &mut binds,
            "id, status, resolved_until, latest_release_id, CAST(latest_release_created_at_ms AS INTEGER), \
             CAST(first_seen_ms AS INTEGER)",
            "error_issues",
            ISSUE_KEY,
            chunk,
        );
        let columns = [
            Type::Bytes,
            Type::String,
            Type::String,
            Type::Bytes,
            Type::I64,
            Type::I64,
        ];
        for row in binds.query_on(tx, &sql, &columns).await? {
            found.push(Merged {
                id: row.uuid(0),
                status: row.text(1),
                resolved_until: row.optional_text(2),
                latest_release_id: row.optional_uuid(3),
                latest_release_ms: row.optional_int(4),
                first_seen_ms: row.optional_int(5),
            });
        }
    }
    Ok(found)
}

/// `SELECT {what}` of the rows of project `?1` in `table` whose `key` is each of `ids`, one keyed select each joined
/// by `UNION ALL`: Turso seeks an `IN` list on `project_id` alone, or scans when told the index.
fn keyed(
    binds: &mut Binds,
    what: &str,
    table: &str,
    (index, column): (&str, &str),
    ids: &[uuid::Uuid],
) -> String {
    let branches: Vec<String> = ids
        .iter()
        .map(|id| {
            let mark = binds.uuid(*id);
            format!("SELECT {what} FROM {table} INDEXED BY {index} WHERE project_id = ?1 AND {column} = {mark}")
        })
        .collect();
    branches.join(" UNION ALL ")
}

/// `rowid IN (…)` of the rows of project `?1` in `table` whose `key` is each of `ids`, each sought by [`keyed`].
fn rows_in(binds: &mut Binds, (table, key): (&str, (&str, &str)), ids: &[uuid::Uuid]) -> String {
    format!("rowid IN ({})", keyed(binds, "rowid", table, key, ids))
}

/// Runs `sql(binds, rows)` for each [`CHUNK`] of `ids`, `rows` being their [`rows_in`] `target`; rows changed.
async fn each_chunk(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    ids: &[uuid::Uuid],
    target: (&str, (&str, &str)),
    sql: impl Fn(&mut Binds, &str) -> String,
) -> toasty::Result<u64> {
    let mut changed = 0;
    for chunk in ids.chunks(CHUNK) {
        let mut binds = Binds::new(project);
        let rows = rows_in(&mut binds, target, chunk);
        let statement = sql(&mut binds, &rows);
        changed += binds.execute_on(tx, &statement).await?;
    }
    Ok(changed)
}

/// PostHog's `_target_reopens_on_merge`: an active source reopens a resolved target, unless the target waits for
/// a new release and each active source was seen only in that release or older ones.
fn reopens_on_merge(target: &Merged, sources: &[Merged]) -> bool {
    let active = sources.iter().filter(|source| source.status == "active");
    match (
        target.status.as_str(),
        target.resolved_until.as_deref(),
        target.latest_release_ms,
    ) {
        ("active" | "suppressed", _, _) => false,
        ("resolved", Some("new_release"), Some(latest)) => active
            .clone()
            .any(|source| source.latest_release_ms.is_none_or(|ms| ms > latest)),
        _ => active.clone().next().is_some(),
    }
}

/// Merges the `sources` of `project` into `target` in `tx`, as PostHog's `ErrorTrackingIssue.merge`: their
/// fingerprints move to it and they go. `None` when the target isn't the project's; `Some(false)` with no source.
pub async fn merge_issues(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    target: uuid::Uuid,
    sources: &[uuid::Uuid],
) -> toasty::Result<Option<bool>> {
    let Some(target) = merged_rows(tx, project, &[target]).await?.pop() else {
        return Ok(None);
    };
    let mut seen = HashSet::from([target.id]);
    let ids: Vec<uuid::Uuid> = sources
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect();
    let sources = merged_rows(tx, project, &ids).await?;
    if sources.is_empty() {
        return Ok(Some(false));
    }
    let ids: Vec<uuid::Uuid> = sources.iter().map(|source| source.id).collect();
    let reopen = reopens_on_merge(&target, &sources);
    let ends_active = reopen || target.status == "active";
    let latest = std::iter::once(&target)
        .chain(&sources)
        .filter(|issue| issue.latest_release_ms.is_some())
        .max_by_key(|issue| issue.latest_release_ms);
    let first_seen = std::iter::once(&target)
        .chain(&sources)
        .filter_map(|issue| issue.first_seen_ms)
        .min();
    let target_id = target.id;
    let fingerprints = ("error_fingerprints", (BY_ISSUE, "issue_id"));
    each_chunk(tx, project, &ids, fingerprints, |binds, rows| {
        format!(
            "UPDATE error_fingerprints SET issue_id = {} WHERE {rows}",
            binds.uuid(target_id)
        )
    })
    .await?;
    adopt_assignee(tx, project, target_id, &ids).await?;
    let assignments = ("error_issue_assignments", (ASSIGNMENT_KEY, "issue_id"));
    each_chunk(tx, project, &ids, assignments, |_, rows| {
        format!("DELETE FROM error_issue_assignments WHERE {rows}")
    })
    .await?;
    each_chunk(tx, project, &ids, ("error_issues", ISSUE_KEY), |_, rows| {
        format!("DELETE FROM error_issues WHERE {rows}")
    })
    .await?;
    let mut binds = Binds::new(project);
    let mut sets = vec![format!(
        "first_seen_ms = {}",
        first_seen.map_or("NULL".to_owned(), |ms| binds.int(ms))
    )];
    if reopen {
        sets.push("status = 'active', resolved_at_ms = NULL, resolved_until = NULL".to_owned());
    }
    if let Some(latest) = latest.filter(|latest| ends_active && latest.id != target_id) {
        let id = latest.latest_release_id.unwrap_or_default();
        let ms = latest.latest_release_ms.unwrap_or_default();
        sets.push(format!(
            "latest_release_id = {}, latest_release_created_at_ms = {}",
            binds.uuid(id),
            binds.int(ms)
        ));
    }
    let sql = format!(
        "UPDATE error_issues SET {} WHERE project_id = ?1 AND id = {}",
        sets.join(", "),
        binds.uuid(target_id)
    );
    binds.execute_on(tx, &sql).await?;
    Ok(Some(true))
}

/// PostHog's `_adopt_source_assignee_on_merge`: an unassigned target takes its sources' one distinct assignee.
async fn adopt_assignee(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    target: uuid::Uuid,
    sources: &[uuid::Uuid],
) -> toasty::Result<()> {
    let mut binds = Binds::new(project);
    let sql = format!(
        "SELECT user_id FROM error_issue_assignments INDEXED BY {ASSIGNMENT_KEY} WHERE project_id = ?1 AND issue_id = {}",
        binds.uuid(target)
    );
    if !binds.query_on(tx, &sql, &[Type::Bytes]).await?.is_empty() {
        return Ok(());
    }
    let mut users = HashSet::new();
    for chunk in sources.chunks(CHUNK) {
        let mut binds = Binds::new(project);
        let key = (ASSIGNMENT_KEY, "issue_id");
        let sql = keyed(&mut binds, "user_id", "error_issue_assignments", key, chunk);
        for row in binds.query_on(tx, &sql, &[Type::Bytes]).await? {
            users.insert(row.uuid(0));
        }
    }
    match users.len() {
        1 => set_assignee(tx, project, target, users.into_iter().next()).await,
        _ => Ok(()),
    }
}

/// `POST issues/:id/merge/ {"ids": [...]}`: `{"success": true}`, or `false` when no source was left to merge.
async fn merge(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, issue)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let ids = match uuid_list(body.get("ids"), "ids", "a merge") {
        Ok(ids) => ids,
        Err(refusal) => return refusal.into_response(),
    };
    let Ok(target) = uuid::Uuid::parse_str(&issue) else {
        return issue_not_found();
    };
    let mut db = state.db.clone();
    let project_id = project.id;
    let merged = crate::db::detached(async move {
        let mut tx = db.transaction().await?;
        let merged = merge_issues(&mut tx, project_id, target, &ids).await?;
        match merged {
            Some(true) => tx.commit().await?,
            _ => tx.rollback().await?,
        }
        Ok::<_, toasty::Error>(merged)
    })
    .await;
    match merged {
        Ok(Some(success)) => Json(json!({ "success": success })).into_response(),
        Ok(None) => issue_not_found(),
        Err(error) => unavailable(error),
    }
}

/// One entry of a split: the fingerprint, and the new issue's name and description.
#[derive(Debug, Clone)]
struct SplitEntry {
    fingerprint: String,
    name: Option<String>,
    description: Option<String>,
}

/// The `fingerprints` of a split body, checked as PostHog's split serializer does, within Oxtrail's bounds.
fn split_entries(body: &Value) -> Result<Vec<SplitEntry>, Refusal> {
    let attr = "fingerprints";
    let items = match body.get(attr) {
        None => return Ok(Vec::new()),
        Some(Value::Null) => return Err(null(attr)),
        Some(Value::Array(items)) => items,
        Some(other) => {
            return Err(Refusal::new(
                "not_a_list",
                format!(
                    "Expected a list of items but got type \"{}\".",
                    python_type(other)
                ),
                Some(attr),
            ));
        }
    };
    within_ids(items.len(), attr, "a split")?;
    let mut entries = Vec::with_capacity(items.len());
    for (at, item) in items.iter().enumerate() {
        let here = format!("{attr}__{at}");
        let Value::Object(fields) = item else {
            return Err(Refusal::new(
                "invalid",
                format!(
                    "Invalid data. Expected a dictionary, but got {}.",
                    python_type(item)
                ),
                Some(&here),
            ));
        };
        let field = |key: &str| format!("{here}__{key}");
        let fingerprint = match fields.get("fingerprint") {
            None => return Err(required(&field("fingerprint"))),
            Some(value) => text(
                value,
                &field("fingerprint"),
                false,
                false,
                MAX_FINGERPRINT_BYTES,
            )?
            .unwrap_or_default(),
        };
        within_fingerprint(&fingerprint, &field("fingerprint"))?;
        let optional = |key: &str, max: usize| match fields.get(key) {
            None => Ok(None),
            Some(value) => text(value, &field(key), false, true, max),
        };
        entries.push(SplitEntry {
            fingerprint,
            name: optional("name", MAX_NAME_CHARS)?,
            description: optional("description", MAX_DESCRIPTION_CHARS)?,
        });
    }
    Ok(entries)
}

/// Splits each listed fingerprint that issue `id` of `project` owns into a new active issue, as PostHog's
/// `ErrorTrackingIssue.split`; a fingerprint listed twice counts once. `None` when the issue isn't the project's.
async fn split_issue(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    id: uuid::Uuid,
    entries: &[SplitEntry],
) -> toasty::Result<Option<Vec<uuid::Uuid>>> {
    if locked(tx, project, id).await?.is_none() {
        return Ok(None);
    }
    let mut new_issues = Vec::new();
    let mut seen = HashSet::new();
    let now = now_ms();
    for entry in entries {
        if !seen.insert(entry.fingerprint.as_str()) {
            continue;
        }
        let mut binds = Binds::new(project);
        let sql = format!(
            "SELECT CAST(first_seen_ms AS INTEGER) FROM error_fingerprints INDEXED BY {FINGERPRINT_KEY} \
             WHERE project_id = ?1 AND fingerprint = {} AND issue_id = {}",
            binds.text(&entry.fingerprint),
            binds.uuid(id)
        );
        let Some(first_seen) = binds
            .query_on(tx, &sql, &[Type::I64])
            .await?
            .first()
            .map(|row| row.int(0))
        else {
            continue;
        };
        let name = entry
            .name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Untitled issue".to_owned());
        let issue = toasty::create!(ErrorIssue {
            project_id: project,
            name: Some(name),
            description: entry.description.clone(),
            status: "active".to_owned(),
            created_at_ms: now,
            first_seen_ms: Some(first_seen),
        })
        .exec(tx)
        .await?;
        let mut binds = Binds::new(project);
        let sql = format!(
            "UPDATE error_fingerprints INDEXED BY {FINGERPRINT_KEY} SET issue_id = {} WHERE project_id = ?1 AND fingerprint = {}",
            binds.uuid(issue.id),
            binds.text(&entry.fingerprint)
        );
        binds.execute_on(tx, &sql).await?;
        new_issues.push(issue.id);
    }
    if !new_issues.is_empty() {
        let mut binds = Binds::new(project);
        let issue = binds.uuid(id);
        let sql = format!(
            "UPDATE error_issues SET first_seen_ms = (SELECT min(f.first_seen_ms) FROM error_fingerprints f INDEXED BY {BY_ISSUE} \
             WHERE f.project_id = ?1 AND f.issue_id = {issue}) WHERE project_id = ?1 AND id = {issue}"
        );
        binds.execute_on(tx, &sql).await?;
    }
    Ok(Some(new_issues))
}

/// `POST issues/:id/split/ {"fingerprints": [{"fingerprint", "name"?, "description"?}]}`:
/// `{"success": true, "new_issue_ids": [...]}`.
async fn split(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, issue)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let entries = match split_entries(&body) {
        Ok(entries) => entries,
        Err(refusal) => return refusal.into_response(),
    };
    let Ok(id) = uuid::Uuid::parse_str(&issue) else {
        return issue_not_found();
    };
    let mut db = state.db.clone();
    let project_id = project.id;
    let split = crate::db::detached(async move {
        let mut tx = db.transaction().await?;
        let split = split_issue(&mut tx, project_id, id, &entries).await?;
        match split {
            Some(_) => tx.commit().await?,
            None => tx.rollback().await?,
        }
        Ok::<_, toasty::Error>(split)
    })
    .await;
    match split {
        Ok(Some(new_issues)) => {
            Json(json!({ "success": true, "new_issue_ids": new_issues })).into_response()
        }
        Ok(None) => issue_not_found(),
        Err(error) => unavailable(error),
    }
}

/// What `issues/bulk/` does to each issue.
enum BulkAction {
    Status {
        status: String,
        resolved_until: Option<String>,
    },
    Assign(Option<uuid::Uuid>),
    Nothing,
}

/// The ids and action of a bulk body, with PostHog's 400s in its order (`ids`, `resolved_until`, `status`,
/// then the assignee, which Oxtrail checks as `assign/` does).
async fn bulk_request(
    db: &toasty::Db,
    body: &Map<String, Value>,
) -> Result<(Vec<uuid::Uuid>, BulkAction), Response> {
    let refuse = |detail: &str, attr: Option<&str>| {
        Refusal::new("invalid_input", detail, attr).into_response()
    };
    let ids_error = || refuse("Provide a list of valid issue UUIDs.", Some("ids"));
    let ids = match body.get("ids") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            within_ids(items.len(), "ids", "a bulk change").map_err(IntoResponse::into_response)?;
            items
                .iter()
                .map(|item| item.as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(ids_error)?
        }
        Some(_) => return Err(ids_error()),
    };
    let action = body.get("action").and_then(Value::as_str);
    let status = body.get("status").and_then(Value::as_str);
    let resolved_until = match body.get("resolved_until") {
        None | Some(Value::Null) => None,
        Some(Value::String(until)) if RESOLVED_UNTIL.contains(&until.as_str()) => {
            Some(until.clone())
        }
        Some(_) => return Err(refuse("Invalid resolved_until", None)),
    };
    if resolved_until.is_some() && (action != Some("set_status") || status != Some("resolved")) {
        return Err(refuse(
            "Send resolved_until only with action set_status and status resolved.",
            None,
        ));
    }
    let action = match action {
        Some("set_status") => match status.filter(|status| STATUSES.contains(status)) {
            Some(status) => BulkAction::Status {
                status: status.to_owned(),
                resolved_until,
            },
            None => return Err(refuse("Invalid status", None)),
        },
        Some("assign") => {
            match assignee(body.get("assignee"), "assignee").map_err(IntoResponse::into_response)? {
                Some(assignee) => BulkAction::Assign(Some(assignee_user(db, assignee).await?)),
                None => BulkAction::Assign(None),
            }
        }
        _ => BulkAction::Nothing,
    };
    Ok((ids, action))
}

/// `POST issues/bulk/ {"action": "set_status"|"assign", "ids", "status"?, "resolved_until"?, "assignee"?}`: each
/// of the project's issues among `ids` changed in one transaction; `{"success": true}`.
async fn bulk(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let empty = Map::new();
    let (ids, action) = match bulk_request(&state.db, body.as_object().unwrap_or(&empty)).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    if ids.is_empty() || matches!(action, BulkAction::Nothing) {
        return Json(json!({ "success": true })).into_response();
    }
    let mut db = state.db.clone();
    let project_id = project.id;
    let changed = crate::db::detached(async move {
        let mut tx = db.transaction().await?;
        bulk_change(&mut tx, project_id, &ids, &action).await?;
        tx.commit().await?;
        Ok::<_, toasty::Error>(())
    })
    .await;
    match changed {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err(error) => unavailable(error),
    }
}

/// Applies `action` to each of the issues of `ids` that are `project`'s, as PostHog's `bulk_update_issues`.
async fn bulk_change(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    ids: &[uuid::Uuid],
    action: &BulkAction,
) -> toasty::Result<()> {
    let mut seen = HashSet::new();
    let ids: Vec<uuid::Uuid> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
    match action {
        BulkAction::Nothing => {}
        BulkAction::Assign(user) => {
            for issue in merged_rows(tx, project, &ids).await? {
                set_assignee(tx, project, issue.id, *user).await?;
            }
        }
        BulkAction::Status {
            status,
            resolved_until,
        } => {
            let now = now_ms();
            let mut groups: HashMap<(Option<i64>, Option<String>), Vec<uuid::Uuid>> =
                HashMap::new();
            for issue in issue_statuses(tx, project, &ids).await? {
                let after = status_after(
                    &issue.1,
                    issue.2,
                    issue.3.as_deref(),
                    Some(status),
                    resolved_until.as_deref(),
                    now,
                );
                if after.status == issue.1 && after.resolved_until == issue.3 {
                    continue;
                }
                groups
                    .entry((after.resolved_at_ms, after.resolved_until))
                    .or_default()
                    .push(issue.0);
            }
            for ((resolved_at, until), ids) in groups {
                each_chunk(tx, project, &ids, ("error_issues", ISSUE_KEY), |binds, rows| {
                    format!(
                        "UPDATE error_issues SET status = {}, resolved_at_ms = {}, resolved_until = {} \
                         WHERE {rows}",
                        binds.text(status),
                        resolved_at.map_or("NULL".to_owned(), |ms| binds.int(ms)),
                        until.as_deref().map_or("NULL".to_owned(), |until| binds.text(until)),
                    )
                })
                .await?;
            }
        }
    }
    Ok(())
}

/// `(id, status, resolved_at_ms, resolved_until)` of the issues of `ids` that are `project`'s.
async fn issue_statuses(
    tx: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    ids: &[uuid::Uuid],
) -> toasty::Result<Vec<(uuid::Uuid, String, Option<i64>, Option<String>)>> {
    let mut found = Vec::new();
    for chunk in ids.chunks(CHUNK) {
        let mut binds = Binds::new(project);
        let what = "id, status, CAST(resolved_at_ms AS INTEGER), resolved_until";
        let sql = keyed(&mut binds, what, "error_issues", ISSUE_KEY, chunk);
        let columns = [Type::Bytes, Type::String, Type::I64, Type::String];
        for row in binds.query_on(tx, &sql, &columns).await? {
            found.push((
                row.uuid(0),
                row.text(1),
                row.optional_int(2),
                row.optional_text(3),
            ));
        }
    }
    Ok(found)
}

/// Deletes `user`'s assignments in every project, with the user (D11).
pub async fn forget_user(tx: &mut dyn toasty::Executor, user: uuid::Uuid) -> toasty::Result<()> {
    for project in Project::all().exec(tx).await? {
        let mut binds = Binds::new(project.id);
        let sql = format!(
            "DELETE FROM error_issue_assignments INDEXED BY {BY_USER} WHERE project_id = ?1 AND user_id = {}",
            binds.uuid(user)
        );
        binds.execute_on(tx, &sql).await?;
    }
    Ok(())
}

const FINGERPRINT_COLUMNS: &[Type] = &[Type::Bytes, Type::String, Type::Bytes, Type::I64];

/// The fingerprints of project `?1` as their answer shows them, read through `index`; conditions follow.
fn fingerprint_select(index: &str) -> String {
    format!(
        "SELECT id, fingerprint, issue_id, CAST(first_seen_ms AS INTEGER) FROM error_fingerprints INDEXED BY {index} \
         WHERE project_id = ?1"
    )
}

fn fingerprint_json(row: &Row) -> Value {
    json!({
        "id": row.optional_uuid(0),
        "fingerprint": row.text(1),
        "issue_id": row.uuid(2),
        "created_at": iso(row.int(3)),
    })
}

/// `GET fingerprints/?issue_id=`: the project's fingerprints, or one issue's, oldest first.
async fn fingerprints(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let issue = match query.get("issue_id").filter(|id| !id.is_empty()) {
        None => None,
        Some(id) => match uuid::Uuid::parse_str(id) {
            Ok(id) => Some(id),
            Err(_) => {
                return Refusal::new("invalid_input", "issue_id must be a valid UUID", None)
                    .into_response();
            }
        },
    };
    let (limit, offset) = page_bounds(&query);
    let mut count_binds = Binds::new(project.id);
    let mut binds = Binds::new(project.id);
    let index = match issue {
        Some(_) => BY_ISSUE,
        None => BY_FIRST_SEEN,
    };
    let (mut count_sql, mut sql) = (
        format!(
            "SELECT CAST(count(*) AS INTEGER) FROM error_fingerprints INDEXED BY {index} WHERE project_id = ?1"
        ),
        fingerprint_select(index),
    );
    if let Some(issue) = issue {
        count_sql += &format!(" AND issue_id = {}", count_binds.uuid(issue));
        sql += &format!(" AND issue_id = {}", binds.uuid(issue));
    }
    sql += &format!(
        " ORDER BY first_seen_ms, id LIMIT {} OFFSET {}",
        binds.int(limit as i64),
        binds.int(offset.min(i64::MAX as usize) as i64)
    );
    let count = count_binds.query(&state.db, &count_sql, &[Type::I64]).await;
    let rows = binds.query(&state.db, &sql, FINGERPRINT_COLUMNS).await;
    match (count, rows) {
        (Ok(count), Ok(rows)) => {
            let base = format!(
                "/api/projects/{}/error_tracking/fingerprints/",
                project.number
            );
            let filters: Vec<(&str, String)> = issue
                .map(|issue| ("issue_id", issue.to_string()))
                .into_iter()
                .collect();
            let results = rows.iter().map(fingerprint_json).collect();
            Json(page(
                &base,
                &filters,
                count_of(&count),
                limit,
                offset,
                results,
            ))
            .into_response()
        }
        (Err(error), _) | (_, Err(error)) => unavailable(error),
    }
}

async fn one_fingerprint(
    state: &AppState,
    project: &Project,
    (index, condition): (&str, &str),
    bind: impl FnOnce(&mut Binds) -> String,
) -> Response {
    let mut binds = Binds::new(project.id);
    let value = bind(&mut binds);
    let sql = format!("{} AND {condition} = {value}", fingerprint_select(index));
    match binds.query(&state.db, &sql, FINGERPRINT_COLUMNS).await {
        Ok(rows) => match rows.first() {
            Some(row) => Json(fingerprint_json(row)).into_response(),
            None => not_found("Fingerprint not found"),
        },
        Err(error) => unavailable(error),
    }
}

/// `GET fingerprints/:id/`.
async fn fingerprint(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return Refusal::new("invalid_input", "Invalid fingerprint id", None).into_response();
    };
    one_fingerprint(&state, &project, (BY_FINGERPRINT_ID, "id"), |binds| {
        binds.uuid(id)
    })
    .await
}

/// `GET fingerprints/resolve/?fingerprint=`: the fingerprint, with the issue it belongs to now.
async fn resolve_fingerprint(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Some(fingerprint) = query.get("fingerprint").filter(|text| !text.is_empty()) else {
        return Refusal::new(
            "invalid_input",
            "fingerprint query parameter is required",
            None,
        )
        .into_response();
    };
    if let Err(refusal) = within_fingerprint(fingerprint, "fingerprint") {
        return refusal.into_response();
    }
    one_fingerprint(
        &state,
        &project,
        (FINGERPRINT_KEY, "fingerprint"),
        |binds| binds.text(fingerprint),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each lookup seeks its whole key; Turso 0.8.4 seeks another index on project_id alone when it may choose.
    #[tokio::test]
    async fn lookups_seek_their_whole_key() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let id = uuid::Uuid::now_v7();
        let mut cases = Vec::new();
        let mut binds = Binds::new(id);
        let sql = super::super::store::issue_of_sql(&mut binds, "fp");
        cases.push((
            binds,
            sql,
            FINGERPRINT_KEY,
            "project_id=? AND fingerprint=?",
        ));
        let mut binds = Binds::new(id);
        let sql = format!("{ISSUE_SELECT} AND i.id = {}", binds.uuid(id));
        cases.push((binds, sql, ASSIGNMENT_KEY, "project_id=? AND issue_id=?"));
        let mut binds = Binds::new(id);
        let sql = format!(
            "{} AND issue_id = {}",
            fingerprint_select(BY_ISSUE),
            binds.uuid(id)
        );
        cases.push((binds, sql, BY_ISSUE, "project_id=? AND issue_id=?"));
        let mut binds = Binds::new(id);
        let sql = format!(
            "{} AND id = {}",
            fingerprint_select(BY_FINGERPRINT_ID),
            binds.uuid(id)
        );
        cases.push((binds, sql, BY_FINGERPRINT_ID, "project_id=? AND id=?"));
        for (binds, sql, index, key) in cases {
            let plan = binds.plan(&db, &sql).await;
            let seeks = plan.iter().any(|step| {
                step.starts_with("SEARCH") && step.contains(index) && step.contains(key)
            });
            assert!(seeks, "{sql}\n{plan:?}");
        }
    }

    /// A merge's and a bulk change's statements seek each id on its key and scan nothing.
    #[tokio::test]
    async fn merges_and_bulk_changes_seek_each_id() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let ids = [uuid::Uuid::now_v7(), uuid::Uuid::now_v7()];
        let fingerprints = ("error_fingerprints", (BY_ISSUE, "issue_id"));
        let assignments = ("error_issue_assignments", (ASSIGNMENT_KEY, "issue_id"));
        let issues = ("error_issues", ISSUE_KEY);
        let mut cases = Vec::new();
        for (table, key) in [issues, assignments] {
            let mut binds = Binds::new(project);
            let sql = keyed(&mut binds, "rowid", table, key, &ids);
            cases.push((binds, sql, key));
        }
        for (target, statement) in [
            (
                fingerprints,
                "UPDATE error_fingerprints SET issue_id = ?1 WHERE ",
            ),
            (assignments, "DELETE FROM error_issue_assignments WHERE "),
            (issues, "DELETE FROM error_issues WHERE "),
            (issues, "UPDATE error_issues SET status = 'resolved' WHERE "),
        ] {
            let mut binds = Binds::new(project);
            let sql = format!("{statement}{}", rows_in(&mut binds, target, &ids));
            cases.push((binds, sql, target.1));
        }
        for (binds, sql, (index, column)) in cases {
            let plan = binds.plan(&db, &sql).await;
            let key = format!("{column}=?)");
            let seeks = plan
                .iter()
                .filter(|step| {
                    step.starts_with("SEARCH") && step.contains(index) && step.contains(&key)
                })
                .count();
            assert_eq!(seeks, ids.len(), "{sql}\n{plan:?}");
            assert!(
                !plan.iter().any(|step| step.starts_with("SCAN")),
                "{sql}\n{plan:?}"
            );
        }
    }

    /// `issues/values/` reads the newest issues by its index, at most `read` of them.
    #[tokio::test]
    async fn values_come_from_the_newest_issues() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        for (created, name) in [
            (1, Some("b-1")),
            (2, Some("a-2")),
            (3, None),
            (4, Some("c-4")),
            (5, Some("a-2")),
        ] {
            toasty::create!(ErrorIssue {
                project_id: project,
                name: name.map(str::to_owned),
                status: "active".to_owned(),
                created_at_ms: created,
            })
            .exec(&mut db.clone())
            .await
            .unwrap();
        }
        let values = |value: Option<&'static str>, read: usize| {
            let db = db.clone();
            async move {
                let mut binds = Binds::new(project);
                let sql = values_sql(&mut binds, "name", value, read);
                let rows = binds.query(&db, &sql, &[Type::String]).await.unwrap();
                rows.iter().map(|row| row.text(0)).collect::<Vec<_>>()
            }
        };
        assert_eq!(values(None, 10).await, ["a-2", "b-1", "c-4"]);
        assert_eq!(values(None, 3).await, ["a-2", "c-4"]);
        assert_eq!(values(Some("2"), 10).await, ["a-2"]);
        assert_eq!(values(Some("b"), 4).await, Vec::<String>::new());
        let mut binds = Binds::new(project);
        let sql = values_sql(&mut binds, "name", Some("x"), VALUES_READ);
        let plan = binds.plan(&db, &sql).await;
        let reads = |step: &String| step.starts_with("SEARCH") && step.contains(BY_CREATED);
        assert!(plan.iter().any(reads), "{plan:?}");
        let scans = |step: &String| step.starts_with("SCAN") && !step.starts_with("SCAN (subquery");
        assert!(!plan.iter().any(scans), "{plan:?}");
        let sorts = plan
            .iter()
            .filter(|step| step.starts_with("USE SORTER"))
            .count();
        assert_eq!(
            sorts, 1,
            "only the values are sorted, not the issues read: {plan:?}"
        );
    }

    /// PostHog's `_resolved_until_after` over every status before, after and requested mode.
    #[test]
    fn resolved_until_follows_posthog() {
        let modes = [None, Some("next_occurrence"), Some("new_release")];
        for before in STATUSES {
            for after in STATUSES {
                for until_before in modes {
                    for requested in modes {
                        let got = resolved_until_after(before, after, until_before, requested);
                        let want = match (*after, requested, *before) {
                            ("resolved", Some(requested), _) => Some(requested),
                            ("resolved", None, "resolved") => until_before,
                            ("resolved", None, _) => Some("next_occurrence"),
                            _ => None,
                        };
                        assert_eq!(
                            got.as_deref(),
                            want,
                            "{before} → {after}, {until_before:?}, {requested:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_status_write_sets_resolved_at_only_when_the_status_changes() {
        let resolved = status_after("active", None, None, Some("resolved"), None, 7);
        assert_eq!(resolved.resolved_at_ms, Some(7));
        let again = status_after(
            "resolved",
            Some(7),
            Some("new_release"),
            Some("resolved"),
            None,
            9,
        );
        assert_eq!(again.resolved_at_ms, Some(7));
        assert_eq!(again.resolved_until.as_deref(), Some("new_release"));
        let reopened = status_after(
            "resolved",
            Some(7),
            Some("new_release"),
            Some("active"),
            None,
            9,
        );
        assert_eq!(
            (reopened.resolved_at_ms, reopened.resolved_until),
            (None, None)
        );
    }

    fn issue(status: &str, until: Option<&str>, latest: Option<i64>) -> Merged {
        Merged {
            id: uuid::Uuid::now_v7(),
            status: status.to_owned(),
            resolved_until: until.map(str::to_owned),
            latest_release_id: latest.map(|_| uuid::Uuid::now_v7()),
            latest_release_ms: latest,
            first_seen_ms: None,
        }
    }

    /// MOD 386-408.
    #[test]
    fn a_merge_reopens_a_resolved_target_as_posthog_does() {
        let active = issue("active", None, None);
        let resolved = issue("resolved", None, None);
        for target in ["active", "suppressed"] {
            assert!(!reopens_on_merge(
                &issue(target, None, None),
                std::slice::from_ref(&active)
            ));
        }
        assert!(reopens_on_merge(&resolved, std::slice::from_ref(&active)));
        assert!(!reopens_on_merge(
            &resolved,
            &[issue("resolved", None, None)]
        ));
        assert!(!reopens_on_merge(
            &resolved,
            &[issue("suppressed", None, None)]
        ));
        let waiting = issue("resolved", Some("new_release"), Some(10));
        assert!(!reopens_on_merge(
            &waiting,
            &[issue("active", None, Some(10))]
        ));
        assert!(!reopens_on_merge(
            &waiting,
            &[issue("active", None, Some(9))]
        ));
        assert!(reopens_on_merge(
            &waiting,
            &[issue("active", None, Some(11))]
        ));
        assert!(reopens_on_merge(&waiting, &[issue("active", None, None)]));
        assert!(!reopens_on_merge(
            &waiting,
            &[issue("resolved", None, Some(11))]
        ));
        let without_release = issue("resolved", Some("new_release"), None);
        assert!(reopens_on_merge(
            &without_release,
            &[issue("active", None, Some(1))]
        ));
    }

    #[test]
    fn assignees_are_checked_as_posthogs_write_serializer_does() {
        let user = uuid::Uuid::now_v7();
        let check = |value: Value| {
            assignee(Some(&value), "assignee")
                .map_err(|refusal| (refusal.code, refusal.detail, refusal.attr))
        };
        assert_eq!(
            check(json!({ "id": user.to_string(), "type": "user" })),
            Ok(Some(Assignee::User(user)))
        );
        assert_eq!(check(Value::Null), Ok(None));
        assert_eq!(
            check(json!({ "id": user.to_string(), "type": "role" })),
            Ok(Some(Assignee::Role(user)))
        );
        let refused = |code: &'static str, detail: &str, attr: &str| {
            Err((code, detail.to_owned(), Some(attr.to_owned())))
        };
        assert_eq!(
            check(json!({ "id": 7, "type": "user" })),
            refused("invalid", "Provide a user ID.", "assignee__id")
        );
        assert_eq!(
            check(json!({ "id": "x", "type": "role" })),
            refused("invalid", "Provide a valid role UUID.", "assignee__id")
        );
        assert_eq!(
            check(json!({ "id": true, "type": "user" })),
            refused(
                "invalid",
                "Expected a user ID or role UUID.",
                "assignee__id"
            )
        );
        assert_eq!(
            check(json!({ "type": "user" })),
            refused("required", "This field is required.", "assignee__id")
        );
        assert_eq!(
            check(json!({ "id": "x", "type": "team" })),
            refused(
                "invalid_choice",
                "\"team\" is not a valid choice.",
                "assignee__type"
            )
        );
        assert_eq!(
            check(json!("me")),
            refused(
                "invalid",
                "Invalid data. Expected a dictionary, but got str.",
                "assignee"
            )
        );
    }
}
