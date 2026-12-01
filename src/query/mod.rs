//! `POST /api/projects/:id/query/`: PostHog's typed queries (docs/compat/query.md). Trends only, for now.

pub mod dates;
pub mod filters;
pub mod trends;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use jiff::{ToSpan, ZonedDateTime};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::api::find_project;
use crate::auth::CurrentUser;
use crate::http::AppState;
use dates::{Interval, Range, iso};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{project}/query/", post(query))
        .route("/api/projects/{project}/query/{kind}/", post(query_kind))
        // PostHog's MCP server still calls the older `environments` paths.
        .route("/api/environments/{project}/query/", post(query))
        .route(
            "/api/environments/{project}/query/{kind}/",
            post(query_kind),
        )
}

/// A query PostHog would also refuse, or one Oxtrail can't run yet: 400 in PostHog's shape.
#[derive(Debug)]
pub struct QueryError(String);

impl QueryError {
    pub fn new(detail: impl Into<String>) -> Self {
        Self(detail.into())
    }
}

pub enum Failure {
    Invalid(QueryError),
    Database(toasty::Error),
}

impl From<QueryError> for Failure {
    fn from(error: QueryError) -> Self {
        Self::Invalid(error)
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
            Self::Invalid(QueryError(detail)) => (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "type": "validation_error",
                    "code": "invalid_input",
                    "detail": detail,
                    "attr": null,
                })),
            )
                .into_response(),
            Self::Database(error) => crate::auth::unavailable(error),
        }
    }
}

async fn query_kind(
    user: CurrentUser,
    state: State<AppState>,
    Path((project, kind)): Path<(String, String)>,
    body: Json<Value>,
) -> Response {
    let named = body
        .get("query")
        .and_then(|query| query.get("kind"))
        .and_then(Value::as_str);
    if named != Some(kind.as_str()) {
        return Failure::from(QueryError::new("Query kind mismatch")).into_response();
    }
    query(user, state, Path(project), body).await
}

async fn query(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Some(query) = body.get("query") else {
        return Failure::from(QueryError::new("The body needs a `query`.")).into_response();
    };
    match run(&state.db, project.id, query).await {
        Ok(response) => Json(response).into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// Runs one query and wraps its rows in PostHog's response envelope.
pub async fn run(db: &toasty::Db, project: uuid::Uuid, query: &Value) -> Result<Value, Failure> {
    let source = match query.get("kind").and_then(Value::as_str) {
        Some("InsightVizNode") => query
            .get("source")
            .ok_or_else(|| QueryError::new("An InsightVizNode needs a `source`."))?,
        _ => query,
    };
    match source.get("kind").and_then(Value::as_str) {
        Some("TrendsQuery") => {}
        Some("HogQLQuery") => {
            return Err(QueryError::new(
                "Oxtrail doesn't run HogQL: use a typed query such as TrendsQuery.",
            )
            .into());
        }
        Some(kind) => {
            return Err(QueryError::new(format!("{kind} queries aren't supported yet.")).into());
        }
        None => return Err(QueryError::new("The query needs a `kind`.").into()),
    }
    let trends: trends::TrendsQuery = serde_json::from_value(source.clone())
        .map_err(|error| QueryError::new(format!("The TrendsQuery isn't valid: {error}")))?;
    let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
    let outcome = trends::run(db, project, &trends, &now).await?;
    Ok(envelope(project, source, &outcome, &now))
}

fn envelope(
    project: uuid::Uuid,
    query: &Value,
    outcome: &trends::Outcome,
    now: &ZonedDateTime,
) -> Value {
    let range = &outcome.range;
    let days = range.from.duration_until(&range.to).as_secs_f64() / 86_400.0;
    let refresh = match range.interval {
        Interval::Minute => 1.minute(),
        _ if range.interval == Interval::Hour || days.ceil() <= 7.0 => 3.minutes(),
        _ => 15.minutes(),
    };
    let stale = match range.interval {
        Interval::Minute => 5.minutes(),
        Interval::Hour => 1.hour(),
        Interval::Day => 6.hours(),
        Interval::Week | Interval::Month => 1.day(),
    };
    let later = |span| now.checked_add(span).map(|time| iso(&time)).ok();
    let digest = Sha256::digest(query.to_string().as_bytes());
    let resolved = |range: &Range| json!({ "date_from": iso(&range.from), "date_to": iso(&range.to), "read_from": null });
    json!({
        "results": outcome.results,
        "is_cached": false,
        "last_refresh": iso(now),
        "next_allowed_client_refresh": later(refresh),
        "cache_target_age": later(stale),
        "cache_key": format!("cache_{}_{}", project.simple(), hex(&digest)),
        "timezone": "UTC",
        "hasMore": outcome.has_more,
        "hogql": null,
        "error": "",
        "timings": [],
        "modifiers": {},
        "resolved_date_range": resolved(range),
        "resolved_compare_date_range": outcome.previous.as_ref().map(resolved),
        "action_names": {},
        "query_metadata": null,
        "query_status": null,
        "calculation_trigger": null,
        "query_scan": null,
        "boxplot_data": null,
        "warnings": null,
        "used_data_warehouse_sources": null,
        "warehouse_suggestions": null,
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
