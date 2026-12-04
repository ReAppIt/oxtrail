//! Adapted from PostHog's `posthog/session_recordings/queries` (MIT), see THIRD_PARTY_NOTICES.md. A
//! `RecordingsQuery`'s event, property and console filters as conditions on `recordings r` (docs/compat/replay.md §4.1).

use serde_json::{Map, Value};

use crate::query::QueryError;
use crate::query::filters::Sql;

/// The session of an event of `events e`.
const EVENT_SESSION: &str = "CAST(json_extract(e.properties, '$.\"$session_id\"') AS TEXT)";
/// Events count this far around a recording when `event_match_scope` is `recording`.
const RECORDING_MARGIN_MS: i64 = 60_000;
/// The most `events` and `actions`, and the most event property filters, one query has: each is a subquery over the
/// window's events.
pub const MAX_EVENTS: usize = 32;

/// How many of `properties` are event or group property filters, each a subquery over the window's events.
pub fn event_filters(properties: Option<&Value>) -> usize {
    let Some(Value::Array(items)) = properties else {
        return 0;
    };
    items
        .iter()
        .filter(|item| {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("event");
            let key = item.get("key").and_then(Value::as_str);
            kind == "group" || (kind == "event" && key != Some("$lib"))
        })
        .count()
}

/// The filters of one query, as PostHog's list reads them.
pub struct Filters<'a> {
    pub events: &'a [Value],
    pub actions: &'a [Value],
    pub properties: Option<&'a Value>,
    pub console_logs: &'a [Value],
    /// `match any` (`OR`) instead of all.
    pub any: bool,
    /// `event_match_scope: "recording"`: events count only within the recording, give or take a minute.
    pub within_recording: bool,
    /// Events and console lines count within these Unix milliseconds.
    pub window: (i64, i64),
    pub sessions: Option<&'a [String]>,
}

/// Where the events of a session are looked for; bound on first use, as unused parameters are refused.
struct Scope<'a> {
    window: (i64, i64),
    within_recording: bool,
    sessions: Option<&'a [String]>,
    bound: Option<Bound>,
}

/// The window's bounds and the sessions, as parameters.
#[derive(Clone)]
struct Bound {
    lower: String,
    upper: String,
    sessions: Option<String>,
}

impl Scope<'_> {
    fn bound(&mut self, sql: &mut Sql) -> Bound {
        if self.bound.is_none() {
            self.bound = Some(Bound {
                lower: sql.binds.int(self.window.0),
                upper: sql.binds.int(self.window.1),
                sessions: self.sessions.map(|ids| {
                    ids.iter()
                        .map(|id| sql.binds.text(id))
                        .collect::<Vec<_>>()
                        .join(", ")
                }),
            });
        }
        self.bound.clone().expect("bound above")
    }
}

/// The conditions on `r` these filters add, each to be ANDed with the rest of the query.
pub fn conditions(sql: &mut Sql, filters: &Filters) -> Result<Vec<String>, QueryError> {
    if let Some(action) = filters.actions.first() {
        return Err(no_action(action));
    }
    let mut scope = Scope {
        window: filters.window,
        within_recording: filters.within_recording,
        sessions: filters.sessions,
        bound: None,
    };
    // Joined by the operand: PostHog's WHERE group, and its HAVING group of recording properties.
    let mut optional = Vec::new();
    let mut recording = Vec::new();
    // Always ANDed: sessions with any event matching these are left out.
    let mut excluded = Vec::new();

    for entity in filters.events {
        if entity.get("type").and_then(Value::as_str) == Some("actions") {
            return Err(no_action(entity));
        }
        let mut parts = Vec::new();
        if !entity.get("id").is_none_or(Value::is_null) {
            let name = match entity.get("name").filter(|name| !name.is_null()) {
                Some(name) => name,
                None => &entity["id"],
            };
            let name = match name {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            parts.push(format!("e.event = {}", sql.binds.text(&name)));
        }
        if let Some(properties) = entity.get("properties")
            && let Some(condition) = event_condition(sql, properties)?
        {
            parts.push(condition);
        }
        let condition = (!parts.is_empty()).then(|| parts.join(" AND "));
        if entity.get("negation") == Some(&Value::Bool(true)) {
            excluded.push(matching(sql, &mut scope, condition.as_deref(), true));
        } else {
            optional.push(matching(sql, &mut scope, condition.as_deref(), false));
        }
    }

    match filters.properties {
        Some(Value::Array(items)) => {
            for item in items {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("event");
                let key = item.get("key").and_then(Value::as_str);
                match kind {
                    "recording" => recording.extend(sql.condition(item)?),
                    "event" if key == Some("$lib") => {
                        let mut item = item.clone();
                        item["type"] = "recording".into();
                        item["key"] = "snapshot_library".into();
                        recording.extend(sql.condition(&item)?);
                    }
                    "event" | "group" => match inverted(item).filter(|_| !filters.any) {
                        Some(positive) => {
                            let condition = event_condition(sql, &positive)?;
                            excluded.push(matching(sql, &mut scope, condition.as_deref(), true));
                        }
                        None => {
                            let condition = event_condition(sql, item)?;
                            optional.push(matching(sql, &mut scope, condition.as_deref(), false));
                        }
                    },
                    _ => optional.extend(sql.condition(item)?),
                }
            }
        }
        Some(properties) => optional.extend(sql.condition(properties)?),
        None => {}
    }

    if let Some(condition) = console_condition(sql, filters.console_logs, filters.any)? {
        let bound = scope.bound(sql);
        let mut parts = vec![
            "c.project_id = ?1".to_owned(),
            format!("c.timestamp_ms >= {}", bound.lower),
            format!("c.timestamp_ms <= {}", bound.upper),
            condition,
        ];
        if let Some(sessions) = &bound.sessions {
            parts.push(format!("c.session_id IN ({sessions})"));
        }
        optional.push(format!(
            "r.session_id IN (SELECT c.session_id FROM recording_console_logs c WHERE {})",
            parts.join(" AND ")
        ));
    }

    let join = if filters.any { " OR " } else { " AND " };
    let mut conditions = Vec::new();
    for group in [optional, recording] {
        if !group.is_empty() {
            let parts: Vec<String> = group.iter().map(|part| format!("({part})")).collect();
            conditions.push(format!(
                "({})",
                crate::query::filters::balanced(&parts, join)
            ));
        }
    }
    conditions.extend(excluded);
    Ok(conditions)
}

/// PostHog's answer for an action, of which Oxtrail has none.
fn no_action(action: &Value) -> QueryError {
    let id = match action.get("id") {
        Some(Value::String(id)) => id.clone(),
        None | Some(Value::Null) => "None".to_owned(),
        Some(other) => other.to_string(),
    };
    QueryError::new(format!("Action ID {id} does not exist!"))
}

/// Event, person and group filters on one event of `events e`.
fn event_condition(sql: &mut Sql, filters: &Value) -> Result<Option<String>, QueryError> {
    let no_events = sql.no_events.take();
    let condition = sql.condition(filters);
    sql.no_events = no_events;
    condition
}

/// `r`'s session has an event (`excluded`: none) of `condition` in the scope.
fn matching(sql: &mut Sql, scope: &mut Scope, condition: Option<&str>, excluded: bool) -> String {
    let bound = scope.bound(sql);
    let mut parts = vec![
        "e.project_id = ?1".to_owned(),
        format!("e.timestamp_ms >= {}", bound.lower),
        format!("e.timestamp_ms <= {}", bound.upper),
        format!("{EVENT_SESSION} <> ''"),
    ];
    if let Some(sessions) = &bound.sessions {
        parts.push(format!("{EVENT_SESSION} IN ({sessions})"));
    }
    if let Some(condition) = condition {
        parts.push(format!("({condition})"));
    }
    let from = format!(
        "events e LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id \
         LEFT JOIN people p ON p.id = d.person_id{}",
        sql.group_joins("e")
    );
    if scope.within_recording {
        let margin = sql.binds.int(RECORDING_MARGIN_MS);
        parts.push(format!("{EVENT_SESSION} = r.session_id"));
        parts.push(format!(
            "e.timestamp_ms >= r.start_ms - {margin} AND e.timestamp_ms <= r.end_ms + {margin}"
        ));
        let exists = format!(
            "EXISTS (SELECT 1 FROM {from} WHERE {})",
            parts.join(" AND ")
        );
        return if excluded {
            format!("NOT {exists}")
        } else {
            exists
        };
    }
    let not = if excluded { "NOT " } else { "" };
    format!(
        "r.session_id {not}IN (SELECT {EVENT_SESSION} FROM {from} WHERE {})",
        parts.join(" AND ")
    )
}

/// A negative filter as its positive twin, which PostHog's AND list excludes sessions by; `None` otherwise.
fn inverted(filter: &Value) -> Option<Value> {
    let positive = match filter.get("operator").and_then(Value::as_str)? {
        "is_not" => "exact",
        "is_not_set" => "is_set",
        "not_icontains" => "icontains",
        "not_regex" => "regex",
        "not_starts_with" => "starts_with",
        "not_ends_with" => "ends_with",
        "is_cleaned_path_not_exact" => "is_cleaned_path_exact",
        _ => return None,
    };
    let mut filter: Map<String, Value> = filter.as_object()?.clone();
    filter.insert("operator".into(), positive.into());
    Some(Value::Object(filter))
}

/// `console_log_filters` on one line of `recording_console_logs c`, joined by the operand.
fn console_condition(
    sql: &mut Sql,
    filters: &[Value],
    any: bool,
) -> Result<Option<String>, QueryError> {
    let items: Vec<Value> = filters
        .iter()
        .map(|filter| {
            let mut filter = filter.clone();
            if let Some(object) = filter.as_object_mut() {
                object.insert("type".into(), "log_entry".into());
            }
            filter
        })
        .collect();
    if items.is_empty() {
        return Ok(None);
    }
    sql.condition(&serde_json::json!({
        "type": if any { "OR" } else { "AND" },
        "values": items,
    }))
}
