//! `POST /api/projects/:id/query/`: PostHog's typed queries (docs/compat/query.md): trends, funnels, retention,
//! lifecycle, stickiness, web analytics and web vitals.

pub mod dates;
pub mod filters;
pub mod formula;
pub mod funnels;
pub mod lifecycle;
pub mod retention;
pub mod stickiness;
pub mod trends;
pub mod web;
pub mod web_vitals;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use jiff::{ToSpan, ZonedDateTime};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::api::find_project;
use crate::auth::CurrentUser;
use crate::http::AppState;
use dates::{Interval, iso};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{project}/query/", post(query))
        .route("/api/projects/{project}/query/{kind}/", post(query_kind))
}

/// A query PostHog would also refuse, or one Oxtrail can't run yet: 400 in PostHog's shape.
#[derive(Debug)]
pub struct QueryError(pub String);

impl QueryError {
    pub fn new(detail: impl Into<String>) -> Self {
        Self(detail.into())
    }
}

/// The most numbers one answer holds: its rows times their buckets, compare periods and formula rows included.
pub const MAX_ANSWER_CELLS: usize = 1_000_000;
/// The most rows one answer has: trends and formula rows, retention cohort rows, or funnel step objects.
pub const MAX_ANSWER_ROWS: usize = 100_000;
/// The largest `breakdown_limit`; PostHog's editor offers 1 to 1000.
pub const MAX_BREAKDOWN_LIMIT: usize = 10_000;

/// The most counts one retention answer holds.
pub const MAX_ANSWER_COUNTS: usize = 250_000;

/// Refuses an answer of more than [`MAX_ANSWER_CELLS`] numbers; `less` says how to ask for fewer.
pub fn within_cells(cells: usize, less: &str) -> Result<(), QueryError> {
    if cells > MAX_ANSWER_CELLS {
        return Err(QueryError::new(format!(
            "The answer would hold {cells} numbers; one answer can hold at most {MAX_ANSWER_CELLS}. {less}"
        )));
    }
    charge(Unit::Numbers, cells)
}

/// Refuses an answer of more than [`MAX_ANSWER_ROWS`] rows; `less` says how to ask for fewer.
pub fn within_rows(rows: usize, less: &str) -> Result<(), QueryError> {
    if rows > MAX_ANSWER_ROWS {
        return Err(QueryError::new(format!(
            "The answer would have {rows} rows; one answer can have at most {MAX_ANSWER_ROWS}. {less}"
        )));
    }
    charge(Unit::Rows, rows)
}

/// Refuses a retention answer of more than [`MAX_ANSWER_COUNTS`] counts; `less` says how to ask for fewer.
pub fn within_counts(counts: usize, less: &str) -> Result<(), QueryError> {
    if counts > MAX_ANSWER_COUNTS {
        return Err(QueryError::new(format!(
            "The answer would hold {counts} counts; one retention answer can hold at most {MAX_ANSWER_COUNTS}. {less}"
        )));
    }
    charge(Unit::Counts, counts)
}

/// What an answer's size is counted in: each has one answer's bound, which is also one request's.
#[derive(Clone, Copy)]
enum Unit {
    Numbers,
    Rows,
    Counts,
}

impl Unit {
    fn bound(self) -> usize {
        match self {
            Self::Numbers => MAX_ANSWER_CELLS,
            Self::Rows => MAX_ANSWER_ROWS,
            Self::Counts => MAX_ANSWER_COUNTS,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Numbers => "numbers",
            Self::Rows => "rows",
            Self::Counts => "retention counts",
        }
    }
}

/// One HTTP request's share: its answers so far (`done` by the queries that answered, `this` by the one running),
/// and its one wait for turns.
#[derive(Default)]
struct Share {
    done: [usize; 3],
    this: [usize; 3],
    /// When the request's wait for turns ends; set by its first query that waits.
    deadline: Option<tokio::time::Instant>,
    /// One of the request's queries found no turn, so the rest don't wait.
    busy: bool,
}

tokio::task_local! {
    static SHARE: std::sync::Mutex<Share>;
}

/// Runs a request's `handler` with one budget and one wait for all the queries it runs: their answers together hold
/// at most what one answer may, and they wait for turns at most [`crate::db::READ_WAIT`] in all.
pub async fn budgeted<F: std::future::Future>(handler: F) -> F::Output {
    SHARE.scope(Default::default(), handler).await
}

fn share<T>(change: impl FnOnce(&mut Share) -> T) -> Option<T> {
    SHARE
        .try_with(|share| {
            change(
                &mut share
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        })
        .ok()
}

/// Counts `amount` of `unit` as the running query's answer so far, refused past what the request has left.
fn charge(unit: Unit, amount: usize) -> Result<(), QueryError> {
    let refused = share(|share| {
        let total = share.done[unit as usize].saturating_add(amount);
        if total > unit.bound() {
            return Some(total);
        }
        share.this[unit as usize] = share.this[unit as usize].max(amount);
        None
    });
    match refused {
        Some(Some(total)) => Err(QueryError::new(format!(
            "This request's answers would hold {total} {} in all; one request can hold at most {}. Compute fewer \
             insights at once, or open this one on its own.",
            unit.name(),
            unit.bound()
        ))),
        _ => Ok(()),
    }
}

/// Ends the running query's count: an answer that is kept counts against the request's budget, a refused one doesn't.
fn settle(kept: bool) {
    share(|share| {
        let this = std::mem::take(&mut share.this);
        if kept {
            for (done, this) in share.done.iter_mut().zip(this) {
                *done = done.saturating_add(this);
            }
        }
    });
}

/// Runs `read` in a turn of `reads`. A request's queries wait until one deadline, [`crate::db::READ_WAIT`] after the
/// first waits; past it they take only a turn that is free at once, and after one finds none the rest don't try.
async fn in_turn<F: std::future::Future>(
    reads: &crate::db::Reads,
    read: F,
) -> Result<F::Output, crate::db::Busy> {
    let now = tokio::time::Instant::now();
    let wait = share(|share| {
        let deadline = *share.deadline.get_or_insert(now + crate::db::READ_WAIT);
        (!share.busy).then(|| deadline.saturating_duration_since(now))
    });
    let wait = match wait {
        None => return reads.run(read).await,
        Some(None) => return Err(crate::db::Busy),
        Some(Some(wait)) => wait,
    };
    let started = std::sync::atomic::AtomicBool::new(false);
    let run = reads.run(async {
        started.store(true, std::sync::atomic::Ordering::Relaxed);
        read.await
    });
    tokio::pin!(run);
    let answer = match tokio::time::timeout(wait, &mut run).await {
        Ok(answer) => answer,
        // Past the deadline a read that has its turn runs on; one still waiting gives up.
        Err(_) if started.load(std::sync::atomic::Ordering::Relaxed) => run.await,
        Err(_) => Err(crate::db::Busy),
    };
    if answer.is_err() {
        share(|share| share.busy = true);
    }
    answer
}

/// `breakdown_limit`, or `default` without one; refused past [`MAX_BREAKDOWN_LIMIT`].
pub fn breakdown_limit(limit: Option<usize>, default: usize) -> Result<usize, QueryError> {
    let limit = limit.unwrap_or(default).max(1);
    if limit > MAX_BREAKDOWN_LIMIT {
        return Err(QueryError::new(format!(
            "`breakdown_limit` is {limit}; it can be at most {MAX_BREAKDOWN_LIMIT}."
        )));
    }
    Ok(limit)
}

pub enum Failure {
    Invalid(QueryError),
    Database(toasty::Error),
    /// Web analytics is being rebuilt from stored events; the percent of them read so far.
    Rebuilding(u8),
    /// No turn among the heavy reads came free within [`crate::db::READ_WAIT`].
    Busy,
}

/// Seconds a client waits before asking again when too many queries run, as PostHog answers.
pub const BUSY_RETRY_SECONDS: u64 = 5;

/// PostHog's text for a query over its concurrency limit, with what DRF adds for `Retry-After`.
pub const BUSY_DETAIL: &str = "Too many queries are running right now — please try again in a moment. \
    Expected available in 5 seconds.";

/// Seconds a client waits before asking again while web analytics is being rebuilt.
pub const REBUILDING_RETRY_SECONDS: u64 = 10;

impl Failure {
    /// What the dashboard shows while web analytics is being rebuilt.
    pub fn rebuilding_detail(percent: u8) -> String {
        format!(
            "Web analytics is being rebuilt: {percent}% of stored events read. It answers again when that is done."
        )
    }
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

impl From<crate::db::Busy> for Failure {
    fn from(_: crate::db::Busy) -> Self {
        Self::Busy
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
            Self::Database(error) => crate::api::unavailable(error),
            Self::Rebuilding(percent) => (
                StatusCode::SERVICE_UNAVAILABLE,
                [(
                    axum::http::header::RETRY_AFTER,
                    REBUILDING_RETRY_SECONDS.to_string(),
                )],
                Json(json!({
                    "type": "server_error",
                    "code": "web_analytics_rebuilding",
                    "detail": Self::rebuilding_detail(percent),
                    "attr": null,
                })),
            )
                .into_response(),
            Self::Busy => (
                StatusCode::TOO_MANY_REQUESTS,
                [(
                    axum::http::header::RETRY_AFTER,
                    BUSY_RETRY_SECONDS.to_string(),
                )],
                Json(json!({
                    "type": "throttled_error",
                    "code": "throttled",
                    "detail": BUSY_DETAIL,
                    "attr": null,
                })),
            )
                .into_response(),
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
    match run(
        &state.db,
        &state.reads,
        state.events.web(),
        project.id,
        query,
    )
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// One query's results, and what the envelope reports about them.
pub struct Answer {
    pub results: Value,
    pub interval: Interval,
    /// `resolved_date_range`: the period the results cover.
    pub resolved: (ZonedDateTime, ZonedDateTime),
    pub compare: Option<(ZonedDateTime, ZonedDateTime)>,
    /// Fields only this kind has, such as trends' `hasMore` or funnels' `total_median_conversion_time`.
    pub extra: Map<String, Value>,
}

/// Runs one query in PostHog's response envelope; a valid web analytics query answers 503 while `web_fill` runs.
/// Every kind but recordings takes a turn of `reads` before its statements run; the answer counts against the
/// request's [`budgeted`] budget.
pub async fn run(
    db: &toasty::Db,
    reads: &crate::db::Reads,
    web_fill: &crate::web::Fill,
    project: uuid::Uuid,
    query: &Value,
) -> Result<Value, Failure> {
    settle(false);
    let answer = run_one(db, reads, web_fill, project, query).await;
    settle(answer.is_ok());
    answer
}

async fn run_one(
    db: &toasty::Db,
    reads: &crate::db::Reads,
    web_fill: &crate::web::Fill,
    project: uuid::Uuid,
    query: &Value,
) -> Result<Value, Failure> {
    filters::filter_budget([query])?;
    let source = match query.get("kind").and_then(Value::as_str) {
        Some("InsightVizNode") => query
            .get("source")
            .ok_or_else(|| QueryError::new("An InsightVizNode needs a `source`."))?,
        _ => query,
    };
    let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
    let kind = source.get("kind").and_then(Value::as_str);
    let answer = match kind {
        Some("TrendsQuery") => {
            let query = parse(source)?;
            trends::check(project, &query, &now)?;
            in_turn(reads, trends::run(db, web_fill, project, &query, &now)).await??
        }
        Some("FunnelsQuery") => {
            let query = parse(source)?;
            funnels::check(project, &query)?;
            in_turn(reads, funnels::run(db, web_fill, project, &query, &now)).await??
        }
        Some("RetentionQuery") => {
            let query = parse(source)?;
            let retention = retention::Retention::new(&query, &now)?;
            in_turn(reads, retention.run(db, web_fill, project, &now)).await??
        }
        Some("LifecycleQuery") => {
            let query = parse(source)?;
            let lifecycle = lifecycle::Lifecycle::new(&query, &now)?;
            in_turn(reads, lifecycle.run(db, project, &now)).await??
        }
        Some("StickinessQuery") => {
            let query = parse(source)?;
            let stickiness = stickiness::Stickiness::new(&query, &now)?;
            in_turn(reads, stickiness.run(db, project, &now)).await??
        }
        Some("WebOverviewQuery") => {
            let query = parse(source)?;
            web::check(project, &query, &now, false)?;
            in_turn(reads, web::overview(db, web_fill, project, &query, &now)).await??
        }
        Some("WebStatsTableQuery") => {
            let query = parse(source)?;
            web::check(project, &query, &now, true)?;
            in_turn(reads, web::stats(db, web_fill, project, &query, &now)).await??
        }
        Some("WebVitalsPathBreakdownQuery") => {
            let breakdown = web_vitals::PathBreakdown::new(project, source, &now)?;
            in_turn(reads, breakdown.run(db)).await??
        }
        // PostHog runs its `source` and answers with that TrendsQuery's response.
        Some("WebVitalsQuery") => {
            let trends = source
                .get("source")
                .filter(|inner| inner.get("kind") == Some(&json!("TrendsQuery")))
                .ok_or_else(|| QueryError::new("A WebVitalsQuery needs a TrendsQuery `source`."))?;
            let query = parse(trends)?;
            trends::check(project, &query, &now)?;
            let answer = in_turn(reads, trends::run(db, web_fill, project, &query, &now)).await??;
            return Ok(envelope(project, trends, answer, &now));
        }
        Some("RecordingsQuery") => {
            let query = parse(source)?;
            let Some(project) = crate::models::Project::filter_by_id(project)
                .first()
                .exec(&mut db.clone())
                .await?
            else {
                return Err(QueryError::new("There is no such project.").into());
            };
            let mut answer = crate::replay::api::run(db, &project, &query, None).await?;
            answer["next_cursor"] = answer.get("next_cursor").cloned().unwrap_or(Value::Null);
            answer["query"] = source.clone();
            answer["is_cached"] = json!(false);
            answer["last_refresh"] = json!(now.timestamp().to_string());
            answer["timezone"] = json!("UTC");
            return Ok(answer);
        }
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
    };
    Ok(envelope(project, source, answer, &now))
}

fn parse<T: serde::de::DeserializeOwned>(source: &Value) -> Result<T, QueryError> {
    let kind = source
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    serde_json::from_value(source.clone())
        .map_err(|error| QueryError::new(format!("The {kind} isn't valid: {error}")))
}

fn envelope(project: uuid::Uuid, query: &Value, answer: Answer, now: &ZonedDateTime) -> Value {
    let (from, to) = &answer.resolved;
    let days = from.duration_until(to).as_secs_f64() / 86_400.0;
    let refresh = match answer.interval {
        Interval::Minute => 1.minute(),
        _ if answer.interval == Interval::Hour || days.ceil() <= 7.0 => 3.minutes(),
        _ => 15.minutes(),
    };
    let stale = match answer.interval {
        Interval::Minute => 5.minutes(),
        Interval::Hour => 1.hour(),
        Interval::Day => 6.hours(),
        Interval::Week | Interval::Month => 1.day(),
    };
    let later = |span| now.checked_add(span).map(|time| iso(&time)).ok();
    let digest = Sha256::digest(query.to_string().as_bytes());
    let resolved = |(from, to): &(ZonedDateTime, ZonedDateTime)| json!({ "date_from": iso(from), "date_to": iso(to), "read_from": null });
    let mut body = json!({
        "results": answer.results,
        "is_cached": false,
        "last_refresh": iso(now),
        "next_allowed_client_refresh": later(refresh),
        "cache_target_age": later(stale),
        "cache_key": format!("cache_{}_{}", project.simple(), hex(&digest)),
        "timezone": "UTC",
        "hogql": null,
        "timings": [],
        "modifiers": {},
        "resolved_date_range": resolved(&answer.resolved),
        "resolved_compare_date_range": answer.compare.as_ref().map(resolved),
        "query_metadata": null,
        "query_status": null,
        "calculation_trigger": null,
        "query_scan": null,
        "warnings": null,
        "used_data_warehouse_sources": null,
        "warehouse_suggestions": null,
    });
    if let Some(object) = body.as_object_mut() {
        object.extend(answer.extra);
    }
    body
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
