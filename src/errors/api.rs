//! The issue queries PostHog's MCP server and the dashboard send (docs/compat/errors.md §4), with the filters and
//! order of PostHog's `products/error_tracking/backend/` (MIT, Copyright (c) 2023 PostHog).

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::issues::{
    ISSUE_COLUMNS, ISSUE_SELECT, Refusal, choice, issue_json, issue_not_found, python_type, text,
    within_fingerprint,
};
use super::store::FINGERPRINT_KEY;
use crate::api::rows::{Binds, Row, iso};
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::http::AppState;
use crate::query::QueryError;
use crate::query::dates::{DateRangeInput, Interval, Range};
use crate::query::filters::{
    ACTOR, MAX_FILTER_VALUES, Sql, filter_budget, pattern_tests, within_pattern_tests,
};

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
}

/// The longest `searchQuery`, `user` and `release`, in characters, as PostHog bounds them.
pub const MAX_SEARCH_CHARS: usize = 500;
/// The most words a `searchQuery` has: each is [`SEARCHED`]`.len()` pattern tests of every event read.
pub const MAX_SEARCH_WORDS: usize = 16;
/// The longest `url` and `filePath`, in characters, as PostHog bounds them.
pub const MAX_URL_CHARS: usize = 1_000;
/// The most whole days between a query's `date_from` and `date_to`.
pub const MAX_RANGE_DAYS: i64 = 400;
/// The most volume buckets, as PostHog bounds `volumeResolution`.
const MAX_RESOLUTION: i64 = 200;
const DAY_MS: i64 = 86_400_000;

/// Where PostHog looks for each search word: these event properties, then the person's email.
const SEARCHED: &[&str] = &[
    "$exception_types",
    "$exception_values",
    "$exception_sources",
    "$exception_functions",
    "email",
];
const STATUSES: &[&str] = &[
    "archived",
    "active",
    "resolved",
    "pending_release",
    "suppressed",
    "all",
];
const ORDERS: &[&str] = &[
    "last_seen",
    "first_seen",
    "occurrences",
    "users",
    "sessions",
    "severity",
];
const DIRECTIONS: &[&str] = &["ASC", "DESC"];
const SESSION: &str = "NULLIF(json_extract(e.properties, '$.\"$session_id\"'), '')";
/// The event index the issue queries read `$exception` events in range through.
const BY_EVENT: &str =
    "index_events_by_project_id_and_event_and_timestamp_ms_and_uuid_and_distinct_id";

/// A field of the body; null reads as left out.
fn field<'a>(body: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    body.get(key).filter(|value| !value.is_null())
}

/// DRF's `IntegerField` from `min` to `max`: a number or its text.
fn integer(
    body: &Map<String, Value>,
    key: &str,
    (min, max): (i64, i64),
    default: i64,
) -> Result<i64, Refusal> {
    let Some(value) = field(body, key) else {
        return Ok(default);
    };
    let number = match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|n| n.fract() == 0.0)
                .map(|n| n as i64)
        }),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    let Some(number) = number else {
        return Err(Refusal::new(
            "invalid",
            "A valid integer is required.",
            Some(key),
        ));
    };
    if number < min || number > max {
        let code = if number < min {
            "min_value"
        } else {
            "max_value"
        };
        let to = if max == i64::MAX {
            format!("at least {min}")
        } else {
            format!("from {min} to {max}")
        };
        return Err(Refusal::new(
            code,
            format!("{key} is {number}; it must be {to}."),
            Some(key),
        ));
    }
    Ok(number)
}

/// DRF's `BooleanField`, which takes `true`, `false` and their usual spellings.
fn boolean(body: &Map<String, Value>, key: &str, default: bool) -> Result<bool, Refusal> {
    match field(body, key) {
        None => Ok(default),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(Value::Number(number)) if number.as_i64() == Some(1) => Ok(true),
        Some(Value::Number(number)) if number.as_i64() == Some(0) => Ok(false),
        Some(Value::String(text)) => match text.to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "y" | "t" => Ok(true),
            "false" | "0" | "no" | "off" | "n" | "f" => Ok(false),
            _ => Err(Refusal::new(
                "invalid",
                "Must be a valid boolean.",
                Some(key),
            )),
        },
        Some(_) => Err(Refusal::new(
            "invalid",
            "Must be a valid boolean.",
            Some(key),
        )),
    }
}

/// A text field of at most `max` characters, trimmed; an empty one reads as left out.
fn short_text(body: &Map<String, Value>, key: &str, max: usize) -> Result<Option<String>, Refusal> {
    match field(body, key) {
        None => Ok(None),
        Some(value) => Ok(text(value, key, false, true, max)?.filter(|text| !text.is_empty())),
    }
}

/// PostHog's `StringOrStringListField`, with at most [`MAX_FILTER_VALUES`] values.
fn strings(body: &Map<String, Value>, key: &str) -> Result<Vec<String>, Refusal> {
    let values = match field(body, key) {
        None => return Ok(Vec::new()),
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(items)) if !items.is_empty() && items.iter().all(Value::is_string) => {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        }
        Some(_) => {
            return Err(Refusal::new(
                "invalid",
                "Expected a string or a non-empty list of strings.",
                Some(key),
            ));
        }
    };
    if values.len() > MAX_FILTER_VALUES {
        return Err(Refusal::new(
            "max_length",
            format!(
                "{key} has {} values; it can have at most {MAX_FILTER_VALUES}.",
                values.len()
            ),
            Some(key),
        ));
    }
    Ok(values)
}

fn uuid_field(body: &Map<String, Value>, key: &str) -> Result<Option<uuid::Uuid>, Refusal> {
    match field(body, key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .and_then(|text| uuid::Uuid::parse_str(text.trim()).ok())
            .map(Some)
            .ok_or_else(|| Refusal::new("invalid", "Must be a valid UUID.", Some(key))),
    }
}

/// The range of `dateRange` (`-7d` when left out), at most [`MAX_RANGE_DAYS`] whole days long.
fn range(body: &Map<String, Value>) -> Result<Range, Refusal> {
    let input = match field(body, "dateRange") {
        None => DateRangeInput::default(),
        Some(value @ Value::Object(_)) => serde_json::from_value(value.clone()).map_err(|_| {
            Refusal::new(
                "invalid",
                "date_from and date_to are dates or relative dates such as -7d.",
                Some("dateRange"),
            )
        })?,
        Some(other) => {
            return Err(Refusal::new(
                "invalid",
                format!(
                    "Invalid data. Expected a dictionary, but got {}.",
                    python_type(other)
                ),
                Some("dateRange"),
            ));
        }
    };
    let input = DateRangeInput {
        date_from: input.date_from.or_else(|| Some("-7d".to_owned())),
        ..input
    };
    let now = jiff::ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
    let range = Range::new(&input, Interval::Day, &now, None);
    let (lower, upper) = range.millis();
    let days = upper.saturating_sub(lower) / DAY_MS;
    if days > MAX_RANGE_DAYS {
        return Err(Refusal::new(
            "max_value",
            format!("The date range is {days} days; it can be at most {MAX_RANGE_DAYS}."),
            Some("dateRange"),
        ));
    }
    Ok(range)
}

/// PostHog's `search_tokenizer`: words, or quoted phrases without their quotes.
pub fn search_words(query: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = query.trim_start();
    while let Some(first) = rest.chars().next() {
        let (word, after) = match first {
            '"' | '\'' => match rest[1..].find(first) {
                Some(end) => (&rest[..end + 2], &rest[end + 2..]),
                None => rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len())),
            },
            _ => rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len())),
        };
        words.push(word.trim_matches(['"', '\'']).to_owned());
        rest = after.trim_start();
    }
    words
}

/// `firstSeenAfter`: an ISO time, or a relative one PostHog's `relative_date_parse` reads, such as `-24h`.
fn first_seen_after(body: &Map<String, Value>) -> Result<Option<i64>, Refusal> {
    let Some(value) = field(body, "firstSeenAfter") else {
        return Ok(None);
    };
    let refuse = || {
        Refusal::new(
            "invalid",
            "Expected an ISO timestamp or relative date such as -24h or -7d.",
            Some("firstSeenAfter"),
        )
    };
    let text = value.as_str().ok_or_else(refuse)?.trim();
    let digits = text.strip_prefix('-').unwrap_or(text);
    let relative = digits.len() > 1
        && digits[..digits.len() - 1]
            .bytes()
            .all(|byte| byte.is_ascii_digit())
        && "hdwmqysM".contains(&digits[digits.len() - 1..]);
    let now = jiff::ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
    let parsed = crate::query::dates::parse(text, &now, false);
    match relative || parsed.delta.is_none() {
        true => Ok(Some(parsed.time.timestamp().as_millisecond())),
        false => Err(refuse()),
    }
}

/// An issue filter of `filterGroup` (`type: "error_tracking_issue"`).
#[derive(Debug, Clone)]
enum IssueFilter {
    Severity {
        operator: String,
        values: Vec<String>,
    },
}

/// What narrows the events an issue query reads, checked and counted against docs/compat/query.md §12.
#[derive(Debug, Clone, Default)]
struct Narrowing {
    words: Vec<String>,
    library: Vec<String>,
    release: Option<String>,
    fingerprints: Vec<String>,
    user: Option<String>,
    person: Option<uuid::Uuid>,
    url: Option<String>,
    file_path: Option<String>,
    events: Vec<Value>,
    issue: Vec<IssueFilter>,
}

/// `filterGroup`: a flat list; event, person and group filters as everywhere, issue filters on `severity`.
fn filter_group(
    body: &Map<String, Value>,
) -> Result<(Vec<Value>, Vec<IssueFilter>), Box<Response>> {
    let items = match field(body, "filterGroup") {
        None => return Ok((Vec::new(), Vec::new())),
        Some(Value::Array(items)) => items,
        Some(other) => {
            return Err(Refusal::new(
                "not_a_list",
                format!(
                    "Expected a list of items but got type \"{}\".",
                    python_type(other)
                ),
                Some("filterGroup"),
            )
            .into_response()
            .into());
        }
    };
    let invalid = |detail: String| {
        Box::new(crate::query::Failure::Invalid(QueryError(detail)).into_response())
    };
    if let Err(error) = filter_budget([&Value::Array(items.clone())]) {
        return Err(Box::new(
            crate::query::Failure::Invalid(error).into_response(),
        ));
    }
    let (mut events, mut issue) = (Vec::new(), Vec::new());
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("hogql") => {
                return Err(Refusal::new(
                    "invalid",
                    "HogQL property filters are not supported here.",
                    Some("filterGroup"),
                )
                .into_response()
                .into());
            }
            Some("error_tracking_issue") => issue.push(issue_filter(item).map_err(invalid)?),
            _ => events.push(item.clone()),
        }
    }
    Ok((events, issue))
}

fn issue_filter(filter: &Value) -> Result<IssueFilter, String> {
    let key = filter
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let operator = filter
        .get("operator")
        .and_then(Value::as_str)
        .unwrap_or("exact");
    if key != "severity" {
        return Err(format!(
            "Issues can be filtered by severity, not by {key:?}; use firstSeenAfter for when they were first seen."
        ));
    }
    let values: Vec<String> = match filter.get("value") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        Some(Value::String(text)) => vec![text.clone()],
        _ => Vec::new(),
    };
    match operator {
        "exact" | "is_set" | "is_not_set" => Ok(IssueFilter::Severity {
            operator: operator.to_owned(),
            values,
        }),
        other => Err(format!(
            "Severity is filtered with exact, is_set or is_not_set, not {other:?}."
        )),
    }
}

impl Narrowing {
    /// The search fields of a list body: `searchQuery`, the typed filters and `filterGroup`.
    fn read(body: &Map<String, Value>) -> Result<Self, Box<Response>> {
        let fields = (|| {
            let search = short_text(body, "searchQuery", MAX_SEARCH_CHARS)?;
            let words: Vec<String> = search
                .as_deref()
                .map(search_words)
                .unwrap_or_default()
                .into_iter()
                .filter(|word| !word.is_empty())
                .collect();
            if words.len() > MAX_SEARCH_WORDS {
                return Err(Refusal::new(
                    "max_length",
                    format!(
                        "searchQuery has {} words; it can have at most {MAX_SEARCH_WORDS}.",
                        words.len()
                    ),
                    Some("searchQuery"),
                ));
            }
            let fingerprints = strings(body, "fingerprint")?;
            for fingerprint in &fingerprints {
                within_fingerprint(fingerprint, "fingerprint")?;
            }
            Ok(Self {
                words,
                library: strings(body, "library")?,
                release: short_text(body, "release", MAX_SEARCH_CHARS)?,
                fingerprints,
                user: short_text(body, "user", MAX_SEARCH_CHARS)?,
                person: uuid_field(body, "personId")?,
                url: short_text(body, "url", MAX_URL_CHARS)?,
                file_path: short_text(body, "filePath", MAX_URL_CHARS)?,
                ..Self::default()
            })
        })();
        let mut narrowing = fields.map_err(|refusal| Box::new(refusal.into_response()))?;
        (narrowing.events, narrowing.issue) = filter_group(body)?;
        let tests = narrowing.words.len() * (SEARCHED.len() + 1)
            + usize::from(narrowing.user.is_some()) * 2
            + usize::from(narrowing.url.is_some())
            + usize::from(narrowing.file_path.is_some())
            + pattern_tests(Some(&Value::Array(narrowing.events.clone())));
        within_pattern_tests(tests)
            .map_err(|error| Box::new(crate::query::Failure::Invalid(error).into_response()))?;
        Ok(narrowing)
    }

    /// `FROM` and `WHERE` of the `$exception` events of project `?1` in `bounds`, joined to their fingerprint `f`
    /// and issue `i`; `actors` joins `d` for [`ACTOR`].
    fn from(
        &self,
        sql: &mut Sql,
        bounds: (i64, i64),
        issues: &IssueSide,
        actors: bool,
    ) -> Result<String, QueryError> {
        let lower = sql.binds.int(bounds.0);
        let upper = sql.binds.int(bounds.1);
        let mut terms = vec![
            "e.project_id = ?1".to_owned(),
            "e.event = '$exception'".to_owned(),
            format!("e.timestamp_ms >= {lower}"),
            format!("e.timestamp_ms <= {upper}"),
        ];
        let mut person = false;
        let mut distinct = actors;
        if let Some(condition) = sql.condition(&Value::Array(self.events.clone()))? {
            terms.push(condition);
        }
        let event = |key: &str| format!("json_extract(e.properties, '$.\"{key}\"')");
        let contains = |haystack: String, needle: &str| {
            format!("instr(lower(CAST({haystack} AS TEXT)), {needle}) > 0")
        };
        for word in &self.words {
            let word = sql.binds.text(&word.to_lowercase());
            let mut fields: Vec<String> = SEARCHED
                .iter()
                .map(|key| contains(event(key), &word))
                .collect();
            fields.push(contains(
                "json_extract(p.properties, '$.email')".to_owned(),
                &word,
            ));
            terms.push(format!("({})", fields.join(" OR ")));
            person = true;
        }
        if !self.library.is_empty() {
            let values: Vec<String> = self
                .library
                .iter()
                .map(|value| sql.binds.text(value))
                .collect();
            terms.push(format!("{} IN ({})", event("$lib"), values.join(", ")));
        }
        if let Some(release) = &self.release {
            let release = sql.binds.text(release);
            terms.push(format!(
                "{release} IN (json_extract(e.properties, '$.\"$exception_release\".id'), \
                 json_extract(e.properties, '$.\"$exception_release\".version'), \
                 json_extract(e.properties, '$.\"$exception_release\".metadata.git.commit_id'))"
            ));
        }
        if !self.fingerprints.is_empty() {
            let values: Vec<String> = self
                .fingerprints
                .iter()
                .map(|value| sql.binds.text(value))
                .collect();
            terms.push(format!("f.fingerprint IN ({})", values.join(", ")));
        }
        if let Some(user) = &self.user {
            let user = sql.binds.text(&user.to_lowercase());
            terms.push(format!(
                "({} OR {})",
                contains("json_extract(p.properties, '$.email')".to_owned(), &user),
                contains("e.distinct_id".to_owned(), &user)
            ));
            person = true;
        }
        if let Some(id) = self.person {
            terms.push(format!("d.person_id = {}", sql.binds.uuid(id)));
            distinct = true;
        }
        if let Some(url) = &self.url {
            let url = sql.binds.text(&url.to_lowercase());
            terms.push(contains(event("$current_url"), &url));
        }
        if let Some(path) = &self.file_path {
            let path = sql.binds.text(&path.to_lowercase());
            terms.push(contains(event("$exception_sources"), &path));
        }
        for IssueFilter::Severity { operator, values } in &self.issue {
            terms.push(match operator.as_str() {
                "is_set" => "i.severity IS NOT NULL".to_owned(),
                "is_not_set" => "i.severity IS NULL".to_owned(),
                _ if values.is_empty() => "0".to_owned(),
                _ => {
                    let values: Vec<String> =
                        values.iter().map(|value| sql.binds.text(value)).collect();
                    format!("i.severity IN ({})", values.join(", "))
                }
            });
        }
        let mut joins = String::new();
        match issues {
            IssueSide::One(id) => terms.push(format!("f.issue_id = {}", sql.binds.uuid(*id))),
            IssueSide::Page(ids) => {
                let ids: Vec<String> = ids.iter().map(|id| sql.binds.uuid(*id)).collect();
                terms.push(format!("f.issue_id IN ({})", ids.join(", ")));
            }
            IssueSide::Listed(list) => {
                if let Some(status) = list.status.as_deref() {
                    terms.push(format!("i.status = {}", sql.binds.text(status)));
                }
                if let Some(after) = list.first_seen_after {
                    terms.push(format!("i.first_seen_ms > {}", sql.binds.int(after)));
                }
                match list.assignee {
                    None => {}
                    Some(None) => terms.push("0".to_owned()),
                    Some(Some(user)) => {
                        joins += " CROSS JOIN error_issue_assignments a INDEXED BY sqlite_autoindex_error_issue_assignments_1 ON a.project_id = f.project_id \
                                  AND a.issue_id = f.issue_id";
                        terms.push(format!("a.user_id = {}", sql.binds.uuid(user)));
                    }
                }
            }
        }
        person |= sql.person;
        if distinct || person {
            joins += " LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id";
        }
        if person {
            joins += " LEFT JOIN people p ON p.id = d.person_id";
        }
        joins += &sql.group_joins("e");
        Ok(format!(
            "FROM events e INDEXED BY {BY_EVENT} \
             CROSS JOIN error_fingerprints f INDEXED BY {FINGERPRINT_KEY} ON f.project_id = e.project_id \
             AND f.fingerprint = json_extract(e.properties, '$.\"$exception_fingerprint\"') \
             CROSS JOIN error_issues i ON i.id = f.issue_id{joins} WHERE {}",
            terms.join(" AND ")
        ))
    }
}

/// Which issues a statement counts the events of.
enum IssueSide<'a> {
    /// The issues the list's own conditions pick.
    Listed(&'a Listing),
    /// The page's issues.
    Page(&'a [uuid::Uuid]),
    One(uuid::Uuid),
}

/// The list's conditions on issues and its order.
#[derive(Debug, Clone)]
struct Listing {
    /// Unset for `all`.
    status: Option<String>,
    /// `Some(None)` for an assignee no issue has: a role, or a user id that isn't a UUID.
    assignee: Option<Option<uuid::Uuid>>,
    first_seen_after: Option<i64>,
    order: String,
    ascending: bool,
    limit: usize,
    offset: usize,
    resolution: usize,
}

impl Listing {
    fn read(body: &Map<String, Value>) -> Result<Self, Refusal> {
        let status = match field(body, "status") {
            None => "active".to_owned(),
            Some(value) => choice(value, STATUSES, "status", false)?.unwrap_or_default(),
        };
        let order = match field(body, "orderBy") {
            None => "occurrences".to_owned(),
            Some(value) => choice(value, ORDERS, "orderBy", false)?.unwrap_or_default(),
        };
        let direction = match field(body, "orderDirection") {
            None => "DESC".to_owned(),
            Some(value) => choice(value, DIRECTIONS, "orderDirection", false)?.unwrap_or_default(),
        };
        boolean(body, "filterTestAccounts", true)?;
        Ok(Self {
            status: (status != "all").then_some(status),
            assignee: assignee_filter(field(body, "assignee"))?,
            first_seen_after: first_seen_after(body)?,
            order,
            ascending: direction == "ASC",
            limit: integer(body, "limit", (1, 100), 10)? as usize,
            offset: integer(body, "offset", (0, i64::MAX), 0)? as usize,
            resolution: integer(body, "volumeResolution", (0, MAX_RESOLUTION), 0)? as usize,
        })
    }

    /// The aggregate the list is ordered by.
    fn key(&self) -> String {
        match self.order.as_str() {
            "last_seen" => "max(e.timestamp_ms)".to_owned(),
            "first_seen" => "min(i.first_seen_ms)".to_owned(),
            "users" => format!("count(DISTINCT {ACTOR})"),
            "sessions" => format!("count(DISTINCT {SESSION})"),
            "severity" => {
                "min(CASE i.severity WHEN 'low' THEN 1 WHEN 'medium' THEN 2 WHEN 'high' THEN 3 \
                 WHEN 'critical' THEN 4 ELSE 0 END)"
                    .to_owned()
            }
            _ => "count(*)".to_owned(),
        }
    }
}

/// PostHog's assignee filter `{id, type}`: a user by Oxtrail's user UUID (D1); a role matches nothing (D2).
fn assignee_filter(value: Option<&Value>) -> Result<Option<Option<uuid::Uuid>>, Refusal> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Value::Object(object) = value else {
        return Err(Refusal::new(
            "invalid",
            format!(
                "Invalid data. Expected a dictionary, but got {}.",
                python_type(value)
            ),
            Some("assignee"),
        ));
    };
    let id = match object.get("id") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => number.to_string(),
        None => {
            return Err(Refusal::new(
                "required",
                "This field is required.",
                Some("assignee__id"),
            ));
        }
        Some(_) => {
            return Err(Refusal::new(
                "invalid",
                "Expected a string or integer.",
                Some("assignee__id"),
            ));
        }
    };
    let kind = match object.get("type") {
        None => {
            return Err(Refusal::new(
                "required",
                "This field is required.",
                Some("assignee__type"),
            ));
        }
        Some(kind) => choice(kind, &["user", "role"], "assignee__type", false)?,
    };
    Ok(Some(match kind.as_deref() {
        Some("user") => uuid::Uuid::parse_str(&id).ok(),
        _ => None,
    }))
}

/// An issue's counts in a range.
#[derive(Debug, Clone, Copy, Default)]
struct Counts {
    occurrences: i64,
    users: i64,
    sessions: i64,
    last_seen: i64,
}

/// Occurrences of each of `issues` per equal slice of `bounds`, `resolution` slices.
async fn volume(
    db: &toasty::Db,
    project: uuid::Uuid,
    narrowing: &Narrowing,
    bounds: (i64, i64),
    issues: &IssueSide<'_>,
    resolution: usize,
) -> Result<HashMap<uuid::Uuid, Vec<i64>>, crate::query::Failure> {
    let width = ((bounds.1 - bounds.0 + 1) / resolution as i64).max(1);
    let mut sql = Sql::new(project);
    let from = narrowing.from(&mut sql, bounds, issues, false)?;
    let lower = sql.binds.int(bounds.0);
    let width = sql.binds.int(width);
    let statement = format!(
        "SELECT f.issue_id, CAST((e.timestamp_ms - {lower}) / {width} AS INTEGER), CAST(count(*) AS INTEGER) \
         {from} GROUP BY 1, 2"
    );
    let rows = sql
        .binds
        .query(db, &statement, &[Type::Bytes, Type::I64, Type::I64])
        .await
        .map_err(crate::query::Failure::Database)?;
    let mut volumes: HashMap<uuid::Uuid, Vec<i64>> = HashMap::new();
    for row in &rows {
        let slot = (row.int(1).max(0) as usize).min(resolution - 1);
        volumes
            .entry(row.uuid(0))
            .or_insert_with(|| vec![0; resolution])[slot] += row.int(2);
    }
    Ok(volumes)
}

/// `{volumeRange, volume_buckets}` of `counts` over `bounds`.
fn volume_json(counts: &[i64], bounds: (i64, i64)) -> (Value, Value) {
    let width = (bounds.1 - bounds.0 + 1) / counts.len().max(1) as i64;
    let buckets: Vec<Value> = counts
        .iter()
        .enumerate()
        .map(|(at, value)| json!({ "label": iso(bounds.0 + at as i64 * width), "value": value }))
        .collect();
    (json!(counts), json!(buckets))
}

/// The issue's event at `at`, its newest, by one seek of the event index; at the same millisecond the lowest uuid.
async fn newest_at(
    db: &toasty::Db,
    project: uuid::Uuid,
    issue: uuid::Uuid,
    at: i64,
) -> toasty::Result<Value> {
    let mut binds = Binds::new(project);
    let statement = format!(
        "SELECT e.properties FROM events e INDEXED BY {BY_EVENT} \
         CROSS JOIN error_fingerprints f INDEXED BY {FINGERPRINT_KEY} ON f.project_id = e.project_id \
         AND f.fingerprint = json_extract(e.properties, '$.\"$exception_fingerprint\"') \
         WHERE e.project_id = ?1 AND e.event = '$exception' AND e.timestamp_ms = {} AND f.issue_id = {} \
         ORDER BY e.uuid LIMIT 1",
        binds.int(at),
        binds.uuid(issue)
    );
    let rows = binds.query(db, &statement, &[Type::String]).await?;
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

/// The issues of `ids` in their answer shape, by id.
async fn issues_by_id(
    db: &toasty::Db,
    project: uuid::Uuid,
    ids: &[uuid::Uuid],
) -> toasty::Result<HashMap<uuid::Uuid, Value>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut binds = Binds::new(project);
    let sql = page_sql(&mut binds, ids);
    let rows = binds.query(db, &sql, ISSUE_COLUMNS).await?;
    Ok(rows
        .iter()
        .map(|row| (row.uuid(0), issue_json(row)))
        .collect())
}

/// [`ISSUE_SELECT`] of a page's `ids`, sought on the issues' key: a page has at most 100.
fn page_sql(binds: &mut Binds, ids: &[uuid::Uuid]) -> String {
    let list: Vec<String> = ids.iter().map(|id| binds.uuid(*id)).collect();
    format!("{ISSUE_SELECT} AND i.id IN ({})", list.join(", "))
}

/// `POST query/issues/`: the issues with events in range that the filters keep, counted, ordered and paged in one
/// statement; volume and the newest event's frame are read for the page's issues only.
async fn list_issues(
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
    let body = body.as_object().unwrap_or(&empty);
    let (listing, range) = match Listing::read(body).and_then(|listing| Ok((listing, range(body)?)))
    {
        Ok(read) => read,
        Err(refusal) => return refusal.into_response(),
    };
    let narrowing = match Narrowing::read(body) {
        Ok(narrowing) => narrowing,
        Err(response) => return *response,
    };
    match list(&state.db, project.id, &listing, &narrowing, range.millis()).await {
        Ok(answer) => Json(answer).into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// The page's issues with occurrences, last sighting, users and sessions: one pass over the range's events.
fn list_statement(
    sql: &mut Sql,
    listing: &Listing,
    narrowing: &Narrowing,
    bounds: (i64, i64),
) -> Result<String, crate::query::Failure> {
    let key = listing.key();
    let from = narrowing.from(sql, bounds, &IssueSide::Listed(listing), true)?;
    let people = format!(
        ", CAST(count(DISTINCT {ACTOR}) AS INTEGER), CAST(count(DISTINCT {SESSION}) AS INTEGER)"
    );
    let tiebreak = match listing.order.as_str() {
        "last_seen" => "",
        _ => ", max(e.timestamp_ms) DESC",
    };
    let limit = sql.binds.int(listing.limit as i64 + 1);
    let offset = sql.binds.int(listing.offset.min(i64::MAX as usize) as i64);
    Ok(format!(
        "SELECT f.issue_id, CAST(count(*) AS INTEGER), CAST(max(e.timestamp_ms) AS INTEGER){people} {from} \
         GROUP BY f.issue_id ORDER BY {key} {}{tiebreak}, f.issue_id DESC LIMIT {limit} OFFSET {offset}",
        if listing.ascending { "ASC" } else { "DESC" },
    ))
}

async fn list(
    db: &toasty::Db,
    project: uuid::Uuid,
    listing: &Listing,
    narrowing: &Narrowing,
    bounds: (i64, i64),
) -> Result<Value, crate::query::Failure> {
    let mut sql = Sql::new(project);
    let statement = list_statement(&mut sql, listing, narrowing, bounds)?;
    let rows = sql
        .binds
        .query(
            db,
            &statement,
            &[Type::Bytes, Type::I64, Type::I64, Type::I64, Type::I64],
        )
        .await
        .map_err(crate::query::Failure::Database)?;
    let has_more = rows.len() > listing.limit;
    let page: Vec<(uuid::Uuid, Counts)> = rows
        .iter()
        .take(listing.limit)
        .map(|row| {
            let counts = Counts {
                occurrences: row.int(1),
                last_seen: row.int(2),
                users: row.int(3),
                sessions: row.int(4),
            };
            (row.uuid(0), counts)
        })
        .collect();
    let ids: Vec<uuid::Uuid> = page.iter().map(|(id, _)| *id).collect();
    let volumes = match listing.resolution {
        0 => HashMap::new(),
        resolution => {
            let side = IssueSide::Page(&ids);
            volume(db, project, narrowing, bounds, &side, resolution).await?
        }
    };
    let issues = issues_by_id(db, project, &ids)
        .await
        .map_err(crate::query::Failure::Database)?;
    let mut results = Vec::new();
    for (id, counts) in page {
        let properties = newest_at(db, project, id, counts.last_seen)
            .await
            .map_err(crate::query::Failure::Database)?;
        let issue = issues.get(&id).cloned().unwrap_or(Value::Null);
        let mut aggregations = json!({
            "occurrences": counts.occurrences,
            "users": counts.users.min(counts.occurrences),
            "sessions": counts.sessions.min(counts.occurrences),
        });
        if listing.resolution > 0 {
            let counts = volumes
                .get(&id)
                .cloned()
                .unwrap_or_else(|| vec![0; listing.resolution]);
            let (range, buckets) = volume_json(&counts, bounds);
            aggregations["volumeRange"] = range;
            aggregations["volume_buckets"] = buckets;
        }
        let description = issue
            .get("description")
            .and_then(Value::as_str)
            .map(|text| text.chars().take(300).collect::<String>());
        results.push(json!({
            "id": id,
            "name": issue.get("name"),
            "description": description,
            "status": issue.get("status"),
            "severity": issue.get("severity"),
            "first_seen": issue.get("first_seen"),
            "last_seen": iso(counts.last_seen),
            "library": properties.get("$lib").cloned().unwrap_or(Value::Null),
            "function": last_of(&properties, "$exception_functions"),
            "source": last_of(&properties, "$exception_sources"),
            "assignee": issue.get("assignee"),
            "cohort": null,
            "external_issues": [],
            "aggregations": aggregations,
        }));
    }
    Ok(json!({
        "results": results,
        "hasMore": has_more,
        "limit": listing.limit,
        "offset": listing.offset,
        "nextOffset": has_more.then_some(listing.offset.saturating_add(listing.limit)),
    }))
}

/// An issue's counts in `bounds`, from all its events.
async fn counts_of(
    db: &toasty::Db,
    project: uuid::Uuid,
    bounds: (i64, i64),
    issue: uuid::Uuid,
) -> Result<Option<Counts>, crate::query::Failure> {
    let mut sql = Sql::new(project);
    let from = Narrowing::default().from(&mut sql, bounds, &IssueSide::One(issue), true)?;
    let statement = format!(
        "SELECT CAST(count(*) AS INTEGER), CAST(count(DISTINCT {ACTOR}) AS INTEGER), \
         CAST(count(DISTINCT {SESSION}) AS INTEGER), CAST(max(e.timestamp_ms) AS INTEGER) {from}"
    );
    let rows = sql
        .binds
        .query(
            db,
            &statement,
            &[Type::I64, Type::I64, Type::I64, Type::I64],
        )
        .await
        .map_err(crate::query::Failure::Database)?;
    Ok(rows.first().filter(|row| row.int(0) > 0).map(|row| Counts {
        occurrences: row.int(0),
        users: row.int(1),
        sessions: row.int(2),
        last_seen: row.int(3),
    }))
}

/// The properties of the issue's earliest event in `bounds`, `Null` without one.
async fn earliest(
    db: &toasty::Db,
    project: uuid::Uuid,
    bounds: (i64, i64),
    issue: uuid::Uuid,
) -> Result<Value, crate::query::Failure> {
    let events = events_of(
        db,
        project,
        &Narrowing::default(),
        bounds,
        issue,
        (0, 1),
        true,
    )
    .await?;
    Ok(events
        .into_iter()
        .next()
        .map_or(Value::Null, |event| event.3))
}

/// PostHog's `extract_release`: the release an event came from, `{}` without one.
fn release_of(properties: &Value) -> Value {
    let Some(release) = properties
        .get("$exception_release")
        .filter(|release| release.is_object())
    else {
        return json!({});
    };
    let git = release.pointer("/metadata/git");
    let mut found = Map::new();
    for (key, value) in [
        ("version", release.get("version")),
        ("project", release.get("project")),
        ("timestamp", release.get("timestamp")),
        ("commit_id", git.and_then(|git| git.get("commit_id"))),
        ("branch", git.and_then(|git| git.get("branch"))),
        ("repo_name", git.and_then(|git| git.get("repo_name"))),
    ] {
        if let Some(value) = value.filter(|value| !value.is_null()) {
            found.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(found)
}

/// How long before an issue's first sighting its first event is looked for, as PostHog's `first_event_window`.
const FIRST_EVENT_LOOKBACK_MS: i64 = DAY_MS;

/// `POST query/issue/`: one issue with its impact, the frame it happens in, its releases and its trend.
async fn one_issue(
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
    let body = body.as_object().unwrap_or(&empty);
    let read: Result<_, Refusal> = (|| {
        let id = uuid_field(body, "issueId")?
            .ok_or_else(|| Refusal::new("required", "This field is required.", Some("issueId")))?;
        boolean(body, "filterTestAccounts", true)?;
        boolean(body, "includeBreakdown", false)?;
        let sparkline = boolean(body, "includeSparkline", false)?;
        let resolution = integer(body, "volumeResolution", (0, MAX_RESOLUTION), 0)? as usize;
        let resolution = match (resolution, sparkline) {
            (0, true) => 12,
            (resolution, _) => resolution,
        };
        Ok((id, range(body)?, sparkline.then_some(resolution)))
    })();
    let (id, range, sparkline) = match read {
        Ok(read) => read,
        Err(refusal) => return refusal.into_response(),
    };
    let issue = match super::issues::read_issue(&state.db, project.id, id).await {
        Ok(Some(issue)) => issue,
        Ok(None) => return issue_not_found(),
        Err(error) => return unavailable(error),
    };
    match issue_answer(&state.db, project.id, issue, &range, sparkline).await {
        Ok(answer) => Json(answer).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn issue_answer(
    db: &toasty::Db,
    project: uuid::Uuid,
    mut issue: Value,
    range: &Range,
    sparkline: Option<usize>,
) -> Result<Value, crate::query::Failure> {
    let id = issue
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .unwrap_or_default();
    let bounds = range.millis();
    let now = counts_of(db, project, bounds, id).await?;
    let before = counts_of(db, project, range.previous().millis(), id).await?;
    let occurrences = now.map_or(0, |counts| counts.occurrences);
    let earlier = before.map_or(0, |counts| counts.occurrences);
    let properties = match now {
        Some(counts) => newest_at(db, project, id, counts.last_seen)
            .await
            .map_err(crate::query::Failure::Database)?,
        None => Value::Null,
    };
    let first_seen_ms = issue
        .get("first_seen")
        .and_then(Value::as_str)
        .and_then(|text| text.parse::<jiff::Timestamp>().ok())
        .map(|time| time.as_millisecond());
    let first = match (first_seen_ms, now) {
        (Some(first), Some(_)) => {
            let window = (
                first.saturating_sub(FIRST_EVENT_LOOKBACK_MS),
                first.saturating_add(1_000),
            );
            earliest(db, project, window, id).await?
        }
        _ => Value::Null,
    };
    let direction = if first_seen_ms.is_some_and(|first| first >= bounds.0) {
        "new"
    } else if occurrences > earlier {
        "increasing"
    } else if occurrences < earlier {
        "decreasing"
    } else {
        "stable"
    };
    let object = issue.as_object_mut().expect("an issue is an object");
    object.insert(
        "last_seen".into(),
        json!(now.map(|counts| iso(counts.last_seen))),
    );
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
        json!({
            "occurrences": occurrences,
            "users": now.map_or(0, |counts| counts.users),
            "sessions": now.map_or(0, |counts| counts.sessions),
        }),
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
    let (latest, first) = match now {
        Some(_) => (release_of(&properties), release_of(&first)),
        None => (Value::Null, Value::Null),
    };
    object.insert("latest_release".into(), latest);
    object.insert("first_release".into(), first);
    if let Some(resolution) = sparkline {
        let counts = match now {
            Some(_) => {
                let side = IssueSide::One(id);
                let volumes = volume(
                    db,
                    project,
                    &Narrowing::default(),
                    bounds,
                    &side,
                    resolution,
                )
                .await?;
                volumes
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| vec![0; resolution])
            }
            None => Vec::new(),
        };
        object.insert("sparkline".into(), json!(counts));
    }
    object.insert("summary_status".into(), json!("unavailable"));
    Ok(issue)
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

/// The issue's events in `bounds` that `narrowing` keeps: `(uuid, timestamp, distinct_id, properties)`.
async fn events_of(
    db: &toasty::Db,
    project: uuid::Uuid,
    narrowing: &Narrowing,
    bounds: (i64, i64),
    issue: uuid::Uuid,
    (offset, limit): (usize, usize),
    ascending: bool,
) -> Result<Vec<(uuid::Uuid, i64, String, Value)>, crate::query::Failure> {
    let mut sql = Sql::new(project);
    let from = narrowing.from(&mut sql, bounds, &IssueSide::One(issue), false)?;
    let limit = sql.binds.int(limit as i64);
    let offset = sql.binds.int(offset.min(i64::MAX as usize) as i64);
    let direction = if ascending { "ASC" } else { "DESC" };
    let statement = format!(
        "SELECT e.uuid, CAST(e.timestamp_ms AS INTEGER), e.distinct_id, e.properties {from} \
         ORDER BY e.timestamp_ms {direction}, e.uuid LIMIT {limit} OFFSET {offset}"
    );
    let rows = sql
        .binds
        .query(
            db,
            &statement,
            &[Type::Bytes, Type::I64, Type::String, Type::String],
        )
        .await
        .map_err(crate::query::Failure::Database)?;
    Ok(rows
        .iter()
        .map(|row: &Row| {
            (
                row.uuid(0),
                row.int(1),
                row.text(2),
                serde_json::from_str(&row.text(3)).unwrap_or(Value::Null),
            )
        })
        .collect())
}

/// `POST query/issue_events/`: the issue's events in range, newest first unless `orderDirection` is `ASC`.
async fn issue_events(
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
    let body = body.as_object().unwrap_or(&empty);
    let read: Result<_, Refusal> = (|| {
        let id = uuid_field(body, "issueId")?
            .ok_or_else(|| Refusal::new("required", "This field is required.", Some("issueId")))?;
        boolean(body, "filterTestAccounts", true)?;
        let direction = match field(body, "orderDirection") {
            None => "DESC".to_owned(),
            Some(value) => choice(value, DIRECTIONS, "orderDirection", false)?.unwrap_or_default(),
        };
        let limit = integer(body, "limit", (1, 20), 1)? as usize;
        let offset = integer(body, "offset", (0, i64::MAX), 0)? as usize;
        Ok((id, range(body)?, direction == "ASC", limit, offset))
    })();
    let (id, range, ascending, limit, offset) = match read {
        Ok(read) => read,
        Err(refusal) => return refusal.into_response(),
    };
    let mut narrowing = Narrowing::default();
    match filter_group(body) {
        Ok((events, issue)) if issue.is_empty() => narrowing.events = events,
        Ok(_) => {
            return crate::query::Failure::Invalid(QueryError::new(
                "An issue's events are filtered by event, person and group properties, not by the issue's.",
            ))
            .into_response();
        }
        Err(response) => return *response,
    }
    if let Err(error) =
        within_pattern_tests(pattern_tests(Some(&Value::Array(narrowing.events.clone()))))
    {
        return crate::query::Failure::Invalid(error).into_response();
    }
    match super::issues::read_issue(&state.db, project.id, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return issue_not_found(),
        Err(error) => return unavailable(error),
    }
    let events = events_of(
        &state.db,
        project.id,
        &narrowing,
        range.millis(),
        id,
        (offset, limit + 1),
        ascending,
    )
    .await;
    match events {
        Ok(events) => {
            let has_more = events.len() > limit;
            let results: Vec<Value> = events
                .into_iter()
                .take(limit)
                .map(|(uuid, timestamp, distinct_id, properties)| {
                    json!({ "uuid": uuid, "timestamp": iso(timestamp), "distinct_id": distinct_id, "properties": properties })
                })
                .collect();
            Json(json!({ "results": results, "hasMore": has_more, "limit": limit, "offset": offset }))
                .into_response()
        }
        Err(failure) => failure.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PostHog's `search_tokenizer`: `"[^"]*"|'[^']*'|\S+`, each stripped of quotes.
    #[test]
    fn search_words_split_as_posthogs_tokenizer() {
        assert_eq!(search_words("  TypeError  cart "), ["TypeError", "cart"]);
        assert_eq!(
            search_words("\"cannot read\" 'x y' z"),
            ["cannot read", "x y", "z"]
        );
        assert_eq!(search_words("\"open quote"), ["open", "quote"]);
        assert_eq!(search_words("a\"b\"c"), ["a\"b\"c"]);
        assert_eq!(search_words("\"\""), [""]);
        assert!(search_words("   ").is_empty());
    }

    /// The page's issues are sought by id, each with its assignment by key.
    #[tokio::test]
    async fn the_page_seeks_each_issue() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let mut binds = Binds::new(uuid::Uuid::nil());
        let sql = page_sql(&mut binds, &[uuid::Uuid::now_v7(), uuid::Uuid::now_v7()]);
        let plan = binds.plan(&db, &sql).await;
        let seeks = |table: &str, key: &str| {
            plan.iter()
                .any(|step| step.starts_with(&format!("SEARCH {table} ")) && step.contains(key))
        };
        assert!(seeks("i", "(id=?)"), "{plan:?}");
        assert!(seeks("a", "project_id=? AND issue_id=?"), "{plan:?}");
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN")),
            "{plan:?}"
        );
    }

    async fn list_plan(body: Value) -> Vec<String> {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let listing = Listing::read(body.as_object().unwrap()).unwrap();
        let mut sql = Sql::new(uuid::Uuid::nil());
        let statement = list_statement(&mut sql, &listing, &Narrowing::default(), (0, 1))
            .unwrap_or_else(|_| panic!("{body}"));
        sql.binds.plan(&db, &statement).await
    }

    /// The list reads `$exception` events by time and seeks each one's fingerprint, person and assignment by key.
    #[tokio::test]
    async fn the_list_seeks_each_events_fingerprint_by_its_key() {
        let user = uuid::Uuid::now_v7().to_string();
        for body in [
            json!({}),
            json!({"orderBy": "users"}),
            json!({"orderBy": "severity", "assignee": {"type": "user", "id": user}}),
        ] {
            let plan = list_plan(body.clone()).await;
            let seeks = |table: &str, index: &str, key: &str| {
                plan.iter().any(|step| {
                    step.starts_with(&format!("SEARCH {table} "))
                        && step.contains(index)
                        && step.contains(key)
                })
            };
            assert!(
                seeks("e", BY_EVENT, "project_id=? AND event=?"),
                "{body} {plan:?}"
            );
            assert!(
                seeks("f", FINGERPRINT_KEY, "project_id=? AND fingerprint=?"),
                "{body} {plan:?}"
            );
            assert!(
                seeks("d", "person_distinct_ids", "project_id=? AND distinct_id=?"),
                "users and sessions come from the same pass: {body} {plan:?}"
            );
            assert!(
                !plan.iter().any(|step| step.starts_with("SCAN")),
                "{body} {plan:?}"
            );
            if body.get("assignee").is_some() {
                assert!(
                    seeks(
                        "a",
                        "sqlite_autoindex_error_issue_assignments_1",
                        "project_id=? AND issue_id=?"
                    ),
                    "{plan:?}"
                );
            }
        }
    }
}
