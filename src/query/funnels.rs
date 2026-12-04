//! `FunnelsQuery`: how many actors got through the steps, as PostHog's funnel runner counts them
//! (docs/compat/query.md §8).

use std::collections::BTreeMap;

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{DateRangeInput, Interval, Range};
use super::filters::{ACTOR, Sql, balanced, group_key, pattern_tests, within_pattern_tests};
use super::trends::{BreakdownFilter, earliest, stored_filter};
use super::web::view_column;
use super::{Answer, Failure, QueryError};

const MAX_STEPS: usize = 32;
/// The most exclusions one funnel has; each is a branch of the stream statement when it names its own event.
const MAX_EXCLUSIONS: usize = 32;
/// The most properties one breakdown lists.
const MAX_BREAKDOWNS: usize = 3;
const DEFAULT_BREAKDOWN_LIMIT: usize = 25;

#[derive(Debug, Deserialize)]
pub struct FunnelsQuery {
    pub series: Vec<Value>,
    #[serde(rename = "dateRange", default)]
    pub date_range: Option<DateRangeInput>,
    #[serde(default)]
    pub interval: Option<String>,
    #[serde(default)]
    pub properties: Option<Value>,
    #[serde(rename = "breakdownFilter", default)]
    pub breakdown_filter: Option<BreakdownFilter>,
    #[serde(rename = "funnelsFilter", default)]
    pub funnels_filter: Option<FunnelsFilter>,
    #[serde(default)]
    pub aggregation_group_type_index: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct FunnelsFilter {
    #[serde(rename = "funnelVizType", default)]
    viz: Option<String>,
    #[serde(rename = "funnelOrderType", default)]
    order: Option<String>,
    #[serde(rename = "funnelWindowInterval", default)]
    window_interval: Option<i64>,
    #[serde(rename = "funnelWindowIntervalUnit", default)]
    window_unit: Option<String>,
    #[serde(rename = "breakdownAttributionType", default)]
    attribution: Option<String>,
    #[serde(default)]
    exclusions: Option<Vec<Value>>,
    #[serde(rename = "funnelAggregateByHogQL", default)]
    aggregate_by: Option<String>,
    #[serde(rename = "funnelFromStep", default)]
    from_step: Option<usize>,
    #[serde(rename = "funnelToStep", default)]
    to_step: Option<usize>,
    #[serde(rename = "binCount", default)]
    bin_count: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct StepInput {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    custom_name: Option<String>,
    #[serde(default)]
    properties: Option<Value>,
    #[serde(rename = "funnelFromStep", default)]
    from_step: Option<usize>,
    #[serde(rename = "funnelToStep", default)]
    to_step: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Order {
    Ordered,
    Strict,
    Unordered,
}

/// One actor's way through the funnel: the timestamps of the steps it reached, in milliseconds.
#[derive(Debug, Clone)]
struct Path {
    times: Vec<i64>,
}

impl Path {
    fn reached(&self) -> usize {
        self.times.len() - 1
    }
}

/// One event of an actor's stream: when, the steps and exclusions it matches, and its breakdown value.
struct StreamEvent {
    at: i64,
    steps: Vec<bool>,
    exclusions: Vec<bool>,
    breakdown: Vec<String>,
}

struct Exclusion {
    from: usize,
    to: usize,
}

/// A valid funnel: its steps, exclusions and options.
struct Funnel {
    steps: Vec<StepInput>,
    exclusion_inputs: Vec<StepInput>,
    exclusions: Vec<Exclusion>,
    order: Order,
    viz: String,
    window_ms: i64,
    group: Option<i64>,
    by_session: bool,
    last_touch: bool,
    breakdown: Vec<(String, String, Option<i64>)>,
    limit: usize,
}

impl Funnel {
    fn parse(query: &FunnelsQuery) -> Result<Self, QueryError> {
        let filter = query.funnels_filter.as_ref();
        let steps: Vec<StepInput> = query
            .series
            .iter()
            .map(|step| {
                serde_json::from_value(step.clone())
                    .map_err(|error| QueryError::new(format!("A funnel step isn't valid: {error}")))
            })
            .collect::<Result<_, _>>()?;
        if steps.len() < 2 {
            return Err(QueryError::new(
                "Funnels require at least two steps before calculating.",
            ));
        }
        if steps.len() > MAX_STEPS {
            return Err(QueryError::new(format!(
                "Funnels have at most {MAX_STEPS} steps."
            )));
        }
        for step in &steps {
            if let Some(kind) = step.kind.as_deref().filter(|kind| *kind != "EventsNode") {
                return Err(QueryError::new(format!(
                    "{kind} funnel steps aren't supported yet: use EventsNode."
                )));
            }
        }
        let group = match query.aggregation_group_type_index {
            Some(index) if !(0..crate::groups::MAX_GROUP_TYPES).contains(&index) => {
                return Err(QueryError::new(format!(
                    "aggregation_group_type_index {index} isn't one of 0 to 4."
                )));
            }
            index => index,
        };
        let order = match filter.and_then(|filter| filter.order.as_deref()) {
            None | Some("ordered") => Order::Ordered,
            Some("strict") => Order::Strict,
            Some("unordered") => Order::Unordered,
            Some(other) => {
                return Err(QueryError::new(format!(
                    "The {other:?} funnel order isn't supported."
                )));
            }
        };
        let viz = filter
            .and_then(|filter| filter.viz.as_deref())
            .unwrap_or("steps");
        if !matches!(viz, "steps" | "flow" | "time_to_convert") {
            return Err(QueryError::new(format!(
                "The {viz} funnel view isn't supported yet."
            )));
        }
        let window_ms = window_ms(filter)?;
        let exclusion_inputs: Vec<StepInput> = filter
            .and_then(|filter| filter.exclusions.as_ref())
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        serde_json::from_value(item.clone()).map_err(|error| {
                            QueryError::new(format!("A funnel exclusion isn't valid: {error}"))
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        if exclusion_inputs.len() > MAX_EXCLUSIONS {
            return Err(QueryError::new(format!(
                "Funnels have {} exclusions; they can have at most {MAX_EXCLUSIONS}.",
                exclusion_inputs.len()
            )));
        }
        let last = steps.len() - 1;
        let mut exclusions = Vec::new();
        for exclusion in &exclusion_inputs {
            let from = exclusion.from_step.unwrap_or(0);
            let to = exclusion.to_step.unwrap_or(last);
            if from >= to || to > last {
                return Err(QueryError::new(
                    "Exclusion event range is invalid. End of range should be greater than start.",
                ));
            }
            if order == Order::Unordered && (from != 0 || to != last) {
                return Err(QueryError::new(
                    "Partial exclusions are not allowed in unordered funnels.",
                ));
            }
            if steps[from..=to]
                .iter()
                .any(|step| step.event.is_some() && step.event == exclusion.event)
            {
                return Err(QueryError::new(
                    "Exclusion steps cannot contain an event that's part of funnel steps.",
                ));
            }
            exclusions.push(Exclusion { from, to });
        }
        let by_session = match filter.and_then(|filter| filter.aggregate_by.as_deref()) {
            None | Some("person_id") => false,
            Some("properties.$session_id") => true,
            Some(other) => {
                return Err(QueryError::new(format!(
                    "Funnels can count persons or sessions, not {other:?}."
                )));
            }
        };
        let attribution = filter
            .and_then(|filter| filter.attribution.as_deref())
            .unwrap_or("first_touch");
        if !matches!(attribution, "first_touch" | "last_touch") {
            return Err(QueryError::new(format!(
                "The {attribution} breakdown attribution isn't supported yet."
            )));
        }
        let breakdown = breakdown_properties(query.breakdown_filter.as_ref())?;
        let limit = super::breakdown_limit(
            (query.breakdown_filter.as_ref()).and_then(|filter| filter.breakdown_limit),
            DEFAULT_BREAKDOWN_LIMIT,
        )?;
        Ok(Self {
            steps,
            exclusion_inputs,
            exclusions,
            order,
            viz: viz.to_owned(),
            window_ms,
            group,
            by_session,
            last_touch: attribution == "last_touch",
            breakdown,
            limit,
        })
    }
}

/// Refuses before a turn what [`run`] refuses before it reads: the funnel's steps and options, its interval, its pattern
/// tests per row, and the filters and breakdowns of its stream.
pub fn check(project: uuid::Uuid, query: &FunnelsQuery) -> Result<(), QueryError> {
    let funnel = Funnel::parse(query)?;
    Interval::parse(query.interval.as_deref())?;
    let steps = (funnel.steps.iter().chain(&funnel.exclusion_inputs))
        .map(|step| pattern_tests(step.properties.as_ref()))
        .sum::<usize>();
    within_pattern_tests(pattern_tests(query.properties.as_ref()) + steps)?;
    let stream = Stream {
        query,
        funnel: &funnel,
        millis: (0, 1),
    };
    stream.events_statement(project)?;
    Ok(())
}

pub async fn run(
    db: &toasty::Db,
    web: &crate::web::Fill,
    project: uuid::Uuid,
    query: &FunnelsQuery,
    now: &ZonedDateTime,
) -> Result<Answer, Failure> {
    let funnel = Funnel::parse(query)?;
    let filter = query.funnels_filter.as_ref();
    let steps = &funnel.steps;
    let interval = Interval::parse(query.interval.as_deref())?;
    let input = query.date_range.clone().unwrap_or_default();
    let earliest = if input.date_from.as_deref() == Some("all") {
        let events: Vec<Option<String>> = steps.iter().map(|step| step.event.clone()).collect();
        earliest(db, project, &events).await?
    } else {
        None
    };
    let range = Range::new(&input, interval, now, earliest);

    // The event stream: per actor, in time order.
    let stream = Stream {
        query,
        funnel: &funnel,
        millis: range.millis(),
    };
    let mut built = stream.events_statement(project)?;
    if web.rebuilding().is_none()
        && let Some(mixed) = stream.mixed_statement(project)
    {
        built = mixed;
    }
    let (sql, statement) = built;
    let mut types = vec![Type::String, Type::I64, Type::I64, Type::I64];
    types.extend(std::iter::repeat_n(Type::String, funnel.breakdown.len()));
    let rows = sql.binds.query(db, &statement, &types).await?;

    // Walk each actor's stream.
    let step_count = steps.len();
    let last = step_count - 1;
    let mut groups: BTreeMap<Vec<String>, Vec<Path>> = BTreeMap::new();
    let mut at = 0;
    while at < rows.len() {
        let actor = rows[at].text(0);
        let mut stream = Vec::new();
        while at < rows.len() && rows[at].text(0) == actor {
            let row = &rows[at];
            let bits =
                |mask: i64, count: usize| (0..count).map(|bit| mask >> bit & 1 == 1).collect();
            stream.push(StreamEvent {
                at: row.int(1),
                steps: bits(row.int(2), step_count),
                exclusions: bits(row.int(3), funnel.exclusions.len()),
                breakdown: (0..funnel.breakdown.len())
                    .map(|index| row.text(4 + index))
                    .collect(),
            });
            at += 1;
        }
        let path = match funnel.order {
            Order::Unordered => unordered(&stream, step_count, funnel.window_ms),
            _ => ordered(
                &stream,
                step_count,
                &funnel.exclusions,
                funnel.window_ms,
                funnel.order == Order::Strict,
            ),
        };
        let Some(path) = path else {
            continue;
        };
        let value = if funnel.breakdown.is_empty() {
            Vec::new()
        } else {
            attribute(&stream, funnel.last_touch, funnel.breakdown.len())
        };
        groups.entry(value).or_default().push(path);
    }

    let completers: Vec<f64> = groups
        .values()
        .flatten()
        .filter(|path| path.reached() == last)
        .map(|path| seconds(path.times[last] - path.times[0]))
        .collect();
    let mut extra = Map::new();
    extra.insert(
        "total_median_conversion_time".into(),
        json!(median(completers)),
    );
    extra.insert("error".into(), Value::Null);

    let order = funnel.order;
    let results = if funnel.viz == "time_to_convert" {
        let from = filter
            .and_then(|filter| filter.from_step)
            .unwrap_or(0)
            .min(last);
        let to = filter
            .and_then(|filter| filter.to_step)
            .unwrap_or(last)
            .clamp(from, last);
        let times: Vec<f64> = groups
            .values()
            .flatten()
            .filter(|path| path.reached() >= to)
            .map(|path| seconds(path.times[to] - path.times[from]))
            .collect();
        time_to_convert(&times, filter.and_then(|filter| filter.bin_count))
    } else if groups.is_empty() {
        json!([])
    } else if funnel.breakdown.is_empty() {
        Value::Array(step_objects(steps, order, &groups[&Vec::new()], None))
    } else {
        let mut ranked: Vec<(Vec<String>, Vec<Path>)> = groups.into_iter().collect();
        let key = |paths: &[Path]| -> Vec<std::cmp::Reverse<usize>> {
            (0..step_count)
                .rev()
                .map(|step| {
                    std::cmp::Reverse(paths.iter().filter(|path| path.reached() >= step).count())
                })
                .collect()
        };
        ranked.sort_by(|(a_value, a), (b_value, b)| key(a).cmp(&key(b)).then(a_value.cmp(b_value)));
        if ranked.len() > funnel.limit {
            let folded: Vec<Path> = ranked
                .split_off(funnel.limit)
                .into_iter()
                .flat_map(|(_, paths)| paths)
                .collect();
            ranked.push((vec!["Other".to_owned()], folded));
            ranked.sort_by(|(a_value, a), (b_value, b)| {
                key(a).cmp(&key(b)).then(a_value.cmp(b_value))
            });
        }
        super::within_rows(
            ranked.len() * step_count,
            "Ask for a lower `breakdown_limit` or fewer steps.",
        )?;
        Value::Array(
            ranked
                .iter()
                .map(|(value, paths)| Value::Array(step_objects(steps, order, paths, Some(value))))
                .collect(),
        )
    };
    Ok(Answer {
        results,
        interval,
        resolved: (range.from.clone(), range.to.clone()),
        compare: None,
        extra,
    })
}

/// The funnel's event stream over `millis`: per actor and time, the steps and the exclusions each event matches
/// (bit `k` of a mask for step or exclusion `k`), and its breakdown values.
struct Stream<'a> {
    query: &'a FunnelsQuery,
    funnel: &'a Funnel,
    millis: (i64, i64),
}

/// A stream statement's columns on `e`, the joins they need, and the conditions its events meet.
struct Parts {
    columns: Vec<String>,
    joins: String,
    conditions: Vec<String>,
}

impl Stream<'_> {
    /// The steps, then the exclusions.
    fn entities(&self) -> impl Iterator<Item = &StepInput> {
        self.funnel
            .steps
            .iter()
            .chain(&self.funnel.exclusion_inputs)
    }

    /// A group type's groups take precedence over sessions, as in PostHog.
    fn actor(&self) -> String {
        match self.funnel.group {
            Some(index) => group_key("e", index),
            None if self.funnel.by_session => {
                "CAST(json_extract(e.properties, '$.\"$session_id\"') AS TEXT)".to_owned()
            }
            None => ACTOR.to_owned(),
        }
    }

    /// The stream's columns, joins and conditions; on the branch of event `branch`, only its steps are tested.
    fn parts(&self, sql: &mut Sql, branch: Option<&str>) -> Result<Parts, QueryError> {
        let funnel = self.funnel;
        let mut conditions = Vec::new();
        if let Some(filters) = &self.query.properties
            && let Some(condition) = sql.condition(filters)?
        {
            conditions.push(condition);
        }
        let mut matches = Vec::new();
        // One term per entity the branch tests, its bit set when the event matches it: steps', then exclusions'.
        let mut masks = [Vec::new(), Vec::new()];
        for (index, entity) in self.entities().enumerate() {
            if branch.is_some() && entity.event.as_deref() != branch {
                continue;
            }
            let mut parts = Vec::new();
            if let Some(event) = entity.event.as_ref().filter(|_| branch.is_none()) {
                parts.push(format!("e.event = {}", sql.binds.text(event)));
            }
            if let Some(filters) = &entity.properties
                && let Some(condition) = sql.condition(filters)?
            {
                parts.push(condition);
            }
            let part = if parts.is_empty() {
                "1".to_owned()
            } else {
                parts.join(" AND ")
            };
            let (mask, bit) = match index.checked_sub(funnel.steps.len()) {
                None => (0, index),
                Some(exclusion) => (1, exclusion),
            };
            masks[mask].push(format!(
                "(CASE WHEN {part} THEN {} ELSE 0 END)",
                1_i64 << bit
            ));
            matches.push(format!("({part})"));
        }
        if funnel.order != Order::Strict {
            conditions.push(balanced(&matches, " OR "));
        }
        let actor = self.actor();
        if funnel.by_session || funnel.group.is_some() {
            conditions.push(format!("{actor} IS NOT NULL AND {actor} <> ''"));
        }
        let breakdown = funnel
            .breakdown
            .iter()
            .map(|(kind, key, index)| {
                let text = match index {
                    Some(index) => sql.group_property(*index, key)?.text(),
                    None => sql.whole_text(kind, key)?,
                };
                Ok(format!("COALESCE({text}, '')"))
            })
            .collect::<Result<Vec<_>, QueryError>>()?;
        let mut columns = vec![actor, "CAST(e.timestamp_ms AS INTEGER)".to_owned()];
        columns.extend(masks.iter().map(|terms| match terms.as_slice() {
            [] => "CAST(0 AS INTEGER)".to_owned(),
            terms => format!("CAST({} AS INTEGER)", balanced(terms, " + ")),
        }));
        columns.extend(breakdown);
        let person_join = if sql.person {
            " LEFT JOIN people p ON p.id = d.person_id"
        } else {
            ""
        };
        let joins = format!(
            "LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id\
             {person_join}{}",
            sql.group_joins("e")
        );
        Ok(Parts {
            columns,
            joins,
            conditions,
        })
    }

    /// The stream from `events`: a [`union`] of the step events, or every event of the range for strict funnels and
    /// steps without an event.
    fn events_statement(&self, project: uuid::Uuid) -> Result<(Sql, String), QueryError> {
        let mut sql = Sql::new(project);
        let (lower, upper) = self.millis;
        let in_range = format!(
            "e.timestamp_ms >= {} AND e.timestamp_ms <= {}",
            sql.binds.int(lower),
            sql.binds.int(upper)
        );
        let Parts {
            columns,
            joins,
            mut conditions,
        } = self.parts(&mut sql, None)?;
        let named: Option<Vec<&str>> = self
            .entities()
            .map(|entity| entity.event.as_deref())
            .collect();
        let events = match named.filter(|_| self.funnel.order != Order::Strict) {
            Some(names) => {
                let outside = format!("{} {joins} {}", columns.join(", "), conditions.join(" "));
                let read = event_columns(&outside, true);
                union(&mut sql, &names, &read, &in_range)
            }
            None => {
                conditions.splice(0..0, ["e.project_id = ?1".to_owned(), in_range]);
                "events e".to_owned()
            }
        };
        let filtered = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        let statement = format!(
            "SELECT {} FROM {events} {joins}{filtered} ORDER BY 1, 2, e.uuid",
            columns.join(", "),
        );
        Ok((sql, statement))
    }

    /// The stream as one branch per step event; a `$pageview` or `$screen` branch reads `web_views` where it would
    /// read JSON that its columns hold exactly. `None` when no branch reads `web_views`.
    fn mixed_statement(&self, project: uuid::Uuid) -> Option<(Sql, String)> {
        let funnel = self.funnel;
        if funnel.order == Order::Strict || funnel.group.is_some() || funnel.by_session {
            return None;
        }
        let mut names: Vec<&str> = Vec::new();
        for entity in self.entities() {
            let name = entity.event.as_deref()?;
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let reads_json = |name: &str, screen: Option<bool>| {
            let mut probe = Sql::new(project);
            let branch = self.branch(&mut probe, name, screen, ("0", "0")).ok()?;
            Some(probe.events || branch.contains("e.properties"))
        };
        let tables: Vec<(&str, Option<bool>)> = names
            .into_iter()
            .map(|name| {
                let screen = match name {
                    "$pageview" => Some(false),
                    "$screen" => Some(true),
                    _ => None,
                };
                let views = screen.filter(|screen| {
                    reads_json(name, None) == Some(true)
                        && reads_json(name, Some(*screen)) == Some(false)
                });
                (name, views)
            })
            .collect();
        if tables.iter().all(|(_, screen)| screen.is_none()) {
            return None;
        }
        let mut sql = Sql::new(project);
        let (lower, upper) = self.millis;
        let (from, to) = (sql.binds.int(lower), sql.binds.int(upper));
        let branches = tables
            .iter()
            .map(|(name, screen)| self.branch(&mut sql, name, *screen, (&from, &to)))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let width = 4 + funnel.breakdown.len();
        let columns: Vec<String> = (0..width).map(|at| format!("c{at}")).collect();
        let statement = format!(
            "SELECT {} FROM ({}) ORDER BY 1, 2, u",
            columns.join(", "),
            branches.join(" UNION ALL ")
        );
        Some((sql, statement))
    }

    /// The events named `name` from `from` to `to` (placeholders), from `web_views` (its `$screen` rows when `screen` is
    /// `Some(true)`) or from `events`, with the stream's columns as `c0…` and the event's uuid as `u`.
    fn branch(
        &self,
        sql: &mut Sql,
        name: &str,
        screen: Option<bool>,
        (from, to): (&str, &str),
    ) -> Result<String, QueryError> {
        sql.person = false;
        sql.groups.clear();
        sql.events = false;
        let in_range = format!("e.timestamp_ms >= {from} AND e.timestamp_ms <= {to}");
        let (table, which) = match screen {
            Some(screen) => {
                let screen = i64::from(screen);
                sql.columns = Some(|key| view_column("e", key));
                sql.stored_filter = Some(stored_filter);
                sql.values_from = Some((
                    |key| view_column("x", key),
                    format!(
                        "web_views x WHERE x.project_id = ?1 AND x.screen = {screen} \
                         AND x.timestamp_ms >= {from} AND x.timestamp_ms <= {to}"
                    ),
                ));
                ("web_views", format!("e.screen = {screen}"))
            }
            None => {
                sql.columns = None;
                sql.stored_filter = None;
                sql.values_from = None;
                ("events", format!("e.event = {}", sql.binds.text(name)))
            }
        };
        let Parts {
            columns,
            joins,
            conditions,
        } = self.parts(sql, Some(name))?;
        let columns: Vec<String> = columns
            .iter()
            .enumerate()
            .map(|(at, column)| format!("{column} AS c{at}"))
            .collect();
        let conditions: String = conditions
            .iter()
            .map(|condition| format!(" AND {condition}"))
            .collect();
        Ok(format!(
            "SELECT {}, e.uuid AS u FROM {table} e {joins} WHERE e.project_id = ?1 AND {which} AND {in_range}{conditions}",
            columns.join(", ")
        ))
    }
}

/// The `events` columns a statement over a [`union`] reads: those `outside` (the SQL around it) names, and
/// `e.uuid` when `uuid`. It reads only the event index unless `outside` names a column the index lacks.
pub(super) fn event_columns(outside: &str, uuid: bool) -> String {
    let mut read = String::from("e.project_id, e.event, e.distinct_id, e.timestamp_ms");
    for column in ["uuid", "received_at_ms", "properties", "ip"] {
        if (uuid && column == "uuid") || outside.contains(&format!("e.{column}")) {
            read += &format!(", e.{column}");
        }
    }
    read
}

/// `(… UNION ALL …) e`: the events of each name in `names`, once each, in `in_range` (on `e`), with
/// the `read` columns; Turso seeks the event index for each branch, not for an `OR` or `IN` of names.
pub(super) fn union(sql: &mut Sql, names: &[&str], read: &str, in_range: &str) -> String {
    let mut seen = std::collections::BTreeSet::new();
    let branches: Vec<String> = names
        .iter()
        .filter(|name| seen.insert(**name))
        .map(|name| {
            format!(
                "SELECT {read} FROM events e WHERE e.project_id = ?1 AND e.event = {} AND {in_range}",
                sql.binds.text(name)
            )
        })
        .collect();
    format!("({}) e", branches.join(" UNION ALL "))
}

fn window_ms(filter: Option<&FunnelsFilter>) -> Result<i64, QueryError> {
    let count = filter
        .and_then(|filter| filter.window_interval)
        .filter(|count| *count > 0)
        .unwrap_or(14);
    let unit_ms: i64 = match filter
        .and_then(|filter| filter.window_unit.as_deref())
        .unwrap_or("day")
    {
        "second" => 1_000,
        "minute" => 60_000,
        "hour" => 3_600_000,
        "day" => 86_400_000,
        "week" => 7 * 86_400_000,
        // PostHog counts a month as 31 days here.
        "month" => 31 * 86_400_000,
        other => {
            return Err(QueryError::new(format!(
                "The {other:?} window unit isn't supported."
            )));
        }
    };
    Ok(count.saturating_mul(unit_ms))
}

/// The breakdown's `(kind, property, group type index)` parts: the single form only, as PostHog's funnels read it.
fn breakdown_properties(
    filter: Option<&BreakdownFilter>,
) -> Result<Vec<(String, String, Option<i64>)>, QueryError> {
    let Some(filter) = filter else {
        return Ok(Vec::new());
    };
    let kind = filter
        .breakdown_type
        .clone()
        .unwrap_or_else(|| "event".to_owned());
    let names: Vec<String> = match &filter.breakdown {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::String(name)) => vec![name.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| QueryError::new("Breakdowns by cohort aren't supported yet."))?,
        Some(_) => {
            return Err(QueryError::new(
                "Breakdowns by cohort aren't supported yet.",
            ));
        }
    };
    let index = match kind.as_str() {
        "event" | "person" => None,
        "group" => Some(
            filter
                .breakdown_group_type_index
                .ok_or_else(|| QueryError::new("A group breakdown needs a group type index."))?,
        ),
        _ => {
            return Err(QueryError::new(format!(
                "{kind} is not a supported breakdown type for funnels yet: use event, person or group."
            )));
        }
    };
    if names.len() > MAX_BREAKDOWNS {
        return Err(QueryError::new(format!(
            "The funnel breaks down by {} properties; it can break down by at most {MAX_BREAKDOWNS}.",
            names.len()
        )));
    }
    Ok(names
        .into_iter()
        .map(|name| (kind.clone(), name, index))
        .collect())
}

/// Ordered and strict funnels, after PostHog's `funnel-udf` (MIT): each step-1 event opens an attempt,
/// later steps advance the newest attempt within the window, and exclusions spoil the attempts they fall in.
/// `None` when the actor never entered, or its furthest attempt was excluded.
fn ordered(
    stream: &[StreamEvent],
    steps: usize,
    exclusions: &[Exclusion],
    window_ms: i64,
    strict: bool,
) -> Option<Path> {
    #[derive(Clone)]
    struct Attempt {
        times: Vec<i64>,
        excluded: bool,
    }
    let mut entered: Vec<Option<Attempt>> = vec![None; steps];
    // Every step an attempt reached, in order; an exclusion strikes the ones it spoils.
    let mut reached: Vec<Attempt> = Vec::new();
    for event in stream {
        for (index, exclusion) in exclusions.iter().enumerate() {
            if !event.exclusions[index] {
                continue;
            }
            for attempt in entered[exclusion.from..exclusion.to].iter_mut().flatten() {
                if event.at - attempt.times[0] > window_ms {
                    continue;
                }
                attempt.excluded = true;
                for record in &mut reached {
                    if record.times == attempt.times {
                        record.excluded = true;
                    }
                }
            }
        }
        for step in (0..steps).rev().filter(|step| event.steps[*step]) {
            let next = if step == 0 {
                (entered[0].as_ref().map(|attempt| attempt.times[0]) != Some(event.at)).then(|| {
                    Attempt {
                        times: vec![event.at],
                        excluded: false,
                    }
                })
            } else {
                entered[step - 1]
                    .clone()
                    .filter(|previous| {
                        let same = entered[step]
                            .as_ref()
                            .is_some_and(|attempt| attempt.times[0] == previous.times[0]);
                        !previous.excluded && event.at - previous.times[0] <= window_ms && !same
                    })
                    .map(|mut previous| {
                        previous.times.push(event.at);
                        previous
                    })
            };
            if let Some(next) = next {
                reached.push(next.clone());
                entered[step] = Some(next);
            }
        }
        if strict {
            for (step, attempt) in entered.iter_mut().enumerate() {
                if !event.steps[step] {
                    *attempt = None;
                }
            }
        }
        if entered[steps - 1].is_some() {
            break;
        }
    }
    let furthest = |excluded: bool| {
        reached
            .iter()
            .filter(|record| record.excluded == excluded)
            .map(|record| record.times.len() - 1)
            .max()
    };
    let (clean, spoiled) = (furthest(false)?, furthest(true));
    if spoiled.is_some_and(|spoiled| spoiled > clean) {
        return None;
    }
    // The timings come from the attempt that first got that far.
    reached
        .into_iter()
        .find(|record| !record.excluded && record.times.len() - 1 == clean)
        .map(|record| Path {
            times: record.times,
        })
}

/// Unordered funnels: the most distinct steps seen within one window, with no exclusion in between.
fn unordered(stream: &[StreamEvent], steps: usize, window_ms: i64) -> Option<Path> {
    let mut best: Option<Vec<i64>> = None;
    for (start, first) in stream.iter().enumerate() {
        if !first.steps.iter().any(|matched| *matched) {
            continue;
        }
        let mut seen = vec![false; steps];
        let mut times = Vec::new();
        for event in &stream[start..] {
            if event.at - first.at > window_ms || event.exclusions.iter().any(|matched| *matched) {
                break;
            }
            if let Some(step) = (0..steps).find(|step| event.steps[*step] && !seen[*step]) {
                seen[step] = true;
                times.push(event.at);
            }
        }
        if best.as_ref().is_none_or(|best| best.len() < times.len()) {
            best = Some(times);
        }
        if best.as_ref().is_some_and(|best| best.len() == steps) {
            break;
        }
    }
    best.map(|times| Path { times })
}

/// The actor's breakdown value: from its first (or last) event carrying any part of it, else empty.
fn attribute(stream: &[StreamEvent], last: bool, parts: usize) -> Vec<String> {
    let carrying = |event: &&StreamEvent| event.breakdown.iter().any(|part| !part.is_empty());
    let found = if last {
        stream.iter().rev().find(carrying)
    } else {
        stream.iter().find(carrying)
    };
    found.map_or_else(
        || vec![String::new(); parts],
        |event| event.breakdown.clone(),
    )
}

fn step_objects(
    steps: &[StepInput],
    order: Order,
    paths: &[Path],
    breakdown: Option<&Vec<String>>,
) -> Vec<Value> {
    (0..steps.len())
        .map(|step| {
            let reached: Vec<&Path> = paths.iter().filter(|path| path.reached() >= step).collect();
            let times: Vec<f64> = if step == 0 {
                Vec::new()
            } else {
                reached
                    .iter()
                    .map(|path| seconds(path.times[step] - path.times[step - 1]))
                    .filter(|seconds| *seconds > 0.0)
                    .collect()
            };
            let (name, custom_name) = if order == Order::Unordered {
                let plural = if step == 0 { "" } else { "s" };
                (
                    json!(format!("Completed {} step{plural}", step + 1)),
                    Value::Null,
                )
            } else {
                (json!(steps[step].event), json!(steps[step].custom_name))
            };
            let mut object = Map::new();
            object.insert("name".into(), name);
            object.insert("custom_name".into(), custom_name);
            object.insert("order".into(), json!(step));
            object.insert("people".into(), json!([]));
            object.insert("count".into(), json!(reached.len()));
            object.insert("average_conversion_time".into(), json!(mean(&times)));
            object.insert("median_conversion_time".into(), json!(median(times)));
            if let Some(value) = breakdown {
                object.insert("breakdown".into(), json!(value));
                object.insert("breakdown_value".into(), json!(value));
            }
            Value::Object(object)
        })
        .collect()
}

/// PostHog's `time_to_convert` histogram: `bin_count + 1` bins of whole seconds.
fn time_to_convert(times: &[f64], bins: Option<usize>) -> Value {
    if times.is_empty() {
        return json!({ "average_conversion_time": null, "bins": [[0, 0], [60, 0]], "median_conversion_time": null });
    }
    let count = bins
        .map(|bins| bins.clamp(1, 90))
        .unwrap_or_else(|| ((times.len() as f64).cbrt().ceil() as usize).clamp(1, 60));
    let low = times.iter().copied().fold(f64::INFINITY, f64::min).floor();
    let high = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut width = ((high - low) / count as f64).ceil();
    if width == 0.0 {
        width = 60.0;
    }
    let mut counts = vec![0_u64; count + 1];
    for time in times {
        let bin = (((time - low) / width).floor() as usize).min(count);
        counts[bin] += 1;
    }
    let bins: Vec<Value> = counts
        .iter()
        .enumerate()
        .map(|(index, count)| json!([(low + index as f64 * width).round() as i64, count]))
        .collect();
    json!({
        "average_conversion_time": mean(times),
        "bins": bins,
        "median_conversion_time": median(times.to_vec()),
    })
}

fn seconds(ms: i64) -> f64 {
    ms as f64 / 1000.0
}

fn mean(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

/// Linear interpolation between the middle values; `None` without any.
fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let position = 0.5 * (values.len() - 1) as f64;
    let (below, above) = (position.floor() as usize, position.ceil() as usize);
    Some(values[below] + (values[above] - values[below]) * (position - below as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each step event is one seek of the event index that reads no row: an `OR` of events walks the range.
    #[tokio::test]
    async fn steps_read_only_the_event_index() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let mut sql = Sql::new(uuid::Uuid::now_v7());
        let in_range = format!(
            "e.timestamp_ms >= {} AND e.timestamp_ms <= {}",
            sql.binds.int(0),
            sql.binds.int(1)
        );
        let joins = "LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id \
                     AND d.distinct_id = e.distinct_id";
        let read = event_columns(joins, true);
        let names = ["product_viewed", "order_completed", "product_viewed"];
        let events = union(&mut sql, &names, &read, &in_range);
        let plan = sql
            .binds
            .plan(
                &db,
                &format!(
                    "SELECT {ACTOR}, e.timestamp_ms FROM {events} {joins} ORDER BY 1, 2, e.uuid"
                ),
            )
            .await;
        let seeks = plan
            .iter()
            .filter(|step| {
                step.contains(
                    "COVERING INDEX index_events_by_project_id_and_event_and_timestamp_ms_and_uuid_and_distinct_id",
                )
            })
            .count();
        assert_eq!(seeks, 2, "one per distinct name: {plan:?}");
    }

    /// A statement over the union may name any `events` column: one the branches miss fails here.
    #[tokio::test]
    async fn the_union_has_every_column_a_statement_names() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let schema = Sql::new(uuid::Uuid::nil())
            .binds
            .query(
                &db,
                "SELECT sql FROM sqlite_schema WHERE name = 'events' AND ?1 IS NOT NULL",
                &[Type::String],
            )
            .await
            .unwrap();
        let schema = schema[0].text(0);
        let (_, list) = schema.split_once('(').unwrap();
        let columns: Vec<&str> = list
            .split(',')
            .filter_map(|part| part.trim().strip_prefix('"')?.split('"').next())
            .collect();
        assert!(columns.len() >= 8, "{schema}");
        for column in columns {
            let mut sql = Sql::new(uuid::Uuid::nil());
            let in_range = format!("e.timestamp_ms >= {}", sql.binds.int(0));
            let outside = format!("e.{column}");
            let events = union(&mut sql, &["a"], &event_columns(&outside, false), &in_range);
            let statement = format!("EXPLAIN QUERY PLAN SELECT {outside} FROM {events}");
            let types = [Type::I64, Type::I64, Type::I64, Type::String];
            if let Err(error) = sql.binds.query(&db, &statement, &types).await {
                panic!("{column}: {error}");
            }
        }
    }

    use crate::query::trends::tests::{
        Dice, HOUR, SCREEN_SEEK, T0, VIEW_KEYS, behind, filter, mean_values, operations, store,
    };
    use crate::web::Fill;

    /// `query`'s results and extra fields, or its error, as JSON.
    async fn answer(db: &toasty::Db, fill: &Fill, project: uuid::Uuid, query: &Value) -> Value {
        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let parsed: FunnelsQuery = serde_json::from_value(query.clone()).unwrap();
        match run(db, fill, project, &parsed, &now).await {
            Ok(answer) => json!({ "results": answer.results, "extra": answer.extra }),
            Err(Failure::Invalid(error)) => json!({ "invalid": error.0 }),
            Err(Failure::Database(error)) => json!({ "database": error.to_string() }),
            Err(Failure::Rebuilding(percent)) => json!({ "rebuilding": percent }),
            Err(Failure::Busy) => json!({ "busy": true }),
        }
    }

    /// `query`'s stream statement when no fill runs, if it reads `web_views`.
    fn mixed(project: uuid::Uuid, query: &Value) -> Option<(Sql, String)> {
        let query: FunnelsQuery = serde_json::from_value(query.clone()).unwrap();
        let funnel = Funnel::parse(&query).ok()?;
        let stream = Stream {
            query: &query,
            funnel: &funnel,
            millis: (0, 1),
        };
        stream.events_statement(project).ok()?;
        stream.mixed_statement(project)
    }

    fn funnel(steps: Value) -> Value {
        json!({ "kind": "FunnelsQuery", "series": steps,
                "dateRange": { "date_from": "2025-12-01", "date_to": "2026-02-15" } })
    }

    fn step(event: Option<&str>, properties: Value) -> Value {
        json!({ "kind": "EventsNode", "event": event, "properties": properties })
    }

    /// Whether `results` get someone through a step, or have a conversion time.
    fn reached(results: &Value) -> bool {
        match results {
            Value::Array(items) => items.iter().any(reached),
            Value::Object(object) => {
                object
                    .get("count")
                    .and_then(Value::as_u64)
                    .is_some_and(|count| count > 0)
                    || object
                        .get("average_conversion_time")
                        .is_some_and(|time| !time.is_null())
            }
            _ => false,
        }
    }

    /// A funnel whose `$pageview` or `$screen` branch reads `web_views` answers as it does from `events`: over
    /// generated events with mean property values, merged persons and ties, for every column key as a breakdown and
    /// under every operator, and mixed funnels with every order, exclusions, windows, attributions and views.
    #[tokio::test]
    async fn funnels_answer_the_same_from_views_as_from_events() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let mut dice = Dice(23);
        let mut values = mean_values();
        // Around the 2 KiB a column keeps: uncut, and cut inside a character.
        values.extend([
            Some(json!("x".repeat(2_046))),
            Some(json!(format!("z{}", "é".repeat(1_024)))),
            Some(json!("w".repeat(2_050))),
        ]);
        let ids = [
            "u0", "u1", "u2", "u3", "a0", "a1", "a2", "solo", "ghost", "g",
        ];
        let mut sent: Vec<(String, String, Value, i64)> = [
            (
                "u0",
                json!({ "$anon_distinct_id": "a0", "$set": { "plan": "pro" } }),
            ),
            ("u0", json!({ "$anon_distinct_id": "a1" })),
            (
                "u1",
                json!({ "$anon_distinct_id": "a2", "$set": { "plan": "free" } }),
            ),
        ]
        .into_iter()
        .map(|(id, properties)| {
            (
                "$identify".to_owned(),
                id.to_owned(),
                properties,
                T0 - 90 * 24 * HOUR,
            )
        })
        .collect();
        let mut last: BTreeMap<&str, i64> = BTreeMap::new();
        for _ in 0..400 {
            let event = match dice.below(20) {
                0..=8 => "$pageview",
                9..=11 => "$screen",
                12..=14 => "signup",
                15..=17 => "purchase",
                _ => "$autocapture",
            };
            let id = *dice.pick(&ids);
            // Some events at the same millisecond as the actor's last one, ordered by uuid.
            let at = match last.get(id) {
                Some(at) if dice.below(5) == 0 => *at,
                _ => {
                    T0 + (dice.below(40 * 24) as i64 - 20 * 24) * HOUR
                        + dice.below(60) as i64 * 60_000
                }
            };
            last.insert(id, at);
            let mut properties = Map::new();
            for key in VIEW_KEYS {
                if let Some(value) = dice.pick(&values) {
                    properties.insert(key.to_owned(), value.clone());
                }
            }
            properties.insert(
                "$session_id".to_owned(),
                json!(format!("s{}", dice.below(30))),
            );
            if dice.below(2) == 0 {
                properties.insert(
                    "$current_url".to_owned(),
                    json!("https://shop.example/u?q=1"),
                );
            }
            if dice.below(3) == 0 {
                properties.insert("$lib".to_owned(), json!(dice.pick(&["web", "ios"])));
                properties.insert("$group_0".to_owned(), json!(dice.pick(&["c1", "c2"])));
            }
            if id == "ghost" {
                properties.insert("$process_person_profile".to_owned(), json!(false));
            }
            sent.push((
                event.to_owned(),
                id.to_owned(),
                Value::Object(properties),
                at,
            ));
        }
        store(&db, project, sent).await;

        let mut cases = Vec::new();
        // Every key as a breakdown; every operation on `$pathname` and `$browser`, every sixth on the other keys.
        for (n, key) in VIEW_KEYS.iter().enumerate() {
            let first = if n % 3 == 0 { "$screen" } else { "$pageview" };
            let mut case = funnel(json!([
                step(Some(first), Value::Null),
                step(Some("signup"), Value::Null),
                step(Some("purchase"), Value::Null),
            ]));
            case["breakdownFilter"] = json!({ "breakdown": key, "breakdown_type": "event" });
            if n % 2 == 1 {
                case["funnelsFilter"] = json!({ "breakdownAttributionType": "last_touch" });
            }
            cases.push(case);
            let every = n == 0 || *key == "$browser";
            for (m, (operator, value)) in operations().iter().enumerate() {
                if !every && m % 6 != n % 6 {
                    continue;
                }
                let first = if (n + m) % 4 == 0 {
                    "$screen"
                } else {
                    "$pageview"
                };
                let condition = json!([filter(key, operator, value)]);
                let mut case = if m % 2 == 0 {
                    funnel(json!([
                        step(Some(first), condition),
                        step(Some("purchase"), Value::Null)
                    ]))
                } else {
                    let mut case = funnel(json!([
                        step(Some(first), Value::Null),
                        step(Some("signup"), Value::Null),
                    ]));
                    case["properties"] = condition;
                    case
                };
                if m % 3 == 0 {
                    case["breakdownFilter"] = json!({ "breakdown": key });
                }
                cases.push(case);
            }
        }
        let filters = |dice: &mut Dice| {
            let (operator, value) = dice.pick(&operations()).clone();
            filter(dice.pick(&VIEW_KEYS), operator, &value)
        };
        let person =
            json!({ "key": "plan", "value": ["pro"], "operator": "exact", "type": "person" });
        let events = [
            Some("$pageview"),
            Some("$screen"),
            Some("signup"),
            Some("purchase"),
        ];
        for _ in 0..50 {
            let mut steps = Vec::new();
            for _ in 0..2 + dice.below(3) {
                let event = if dice.below(15) == 0 {
                    None
                } else {
                    *dice.pick(&events)
                };
                let properties = match dice.below(6) {
                    0 | 1 => json!([filters(&mut dice)]),
                    2 => json!([person.clone()]),
                    _ => Value::Null,
                };
                steps.push(step(event, properties));
            }
            let mut case = funnel(json!(steps));
            case["properties"] = match dice.below(6) {
                0 => json!([filters(&mut dice)]),
                1 => json!({ "type": "OR", "values": [filters(&mut dice), person.clone()] }),
                2 => {
                    json!([{ "key": "$lib", "value": "web", "operator": "exact", "type": "event" }])
                }
                _ => Value::Null,
            };
            let column = *dice.pick(&VIEW_KEYS);
            case["breakdownFilter"] = match dice.below(7) {
                0 | 1 => json!({ "breakdown": column, "breakdown_limit": 1 + dice.below(4) }),
                2 => json!({ "breakdown": "plan", "breakdown_type": "person" }),
                3 => json!({ "breakdown": [column, "$lib"], "breakdown_type": "event" }),
                4 => {
                    json!({ "breakdown": "name", "breakdown_type": "group", "breakdown_group_type_index": 0 })
                }
                _ => Value::Null,
            };
            let order = *dice.pick(&["ordered", "ordered", "unordered", "strict"]);
            let mut options = json!({
                "funnelOrderType": order,
                "breakdownAttributionType": dice.pick(&["first_touch", "last_touch"]),
                "funnelVizType": dice.pick(&["steps", "steps", "time_to_convert", "flow"]),
            });
            if dice.below(2) == 0 {
                let (count, unit) =
                    *dice.pick(&[(1, "hour"), (2, "day"), (30, "minute"), (1, "week")]);
                options["funnelWindowInterval"] = json!(count);
                options["funnelWindowIntervalUnit"] = json!(unit);
            }
            if dice.below(3) == 0 {
                let excluded = dice.pick(&["$autocapture", "$screen", "$pageview"]);
                let properties = if dice.below(2) == 0 {
                    json!([filters(&mut dice)])
                } else {
                    Value::Null
                };
                options["exclusions"] =
                    json!([{ "kind": "EventsNode", "event": excluded, "properties": properties }]);
            }
            match dice.below(10) {
                0 => options["funnelAggregateByHogQL"] = json!("properties.$session_id"),
                1 => case["aggregation_group_type_index"] = json!(0),
                _ => {}
            }
            case["funnelsFilter"] = options;
            cases.push(case);
        }

        let (stale, current) = (behind(), Fill::default());
        let (mut views, mut counted) = (0, 0);
        for case in &cases {
            let from_events = answer(&db, &stale, project, case).await;
            let from_views = answer(&db, &current, project, case).await;
            assert_eq!(from_views, from_events, "{case}");
            if mixed(project, case).is_some() {
                views += 1;
                if reached(&from_views["results"]) {
                    counted += 1;
                }
            }
        }
        // Most funnels read `web_views`, and most of those get someone through a step.
        assert!(views * 2 > cases.len(), "{views} of {}", cases.len());
        assert!(counted * 10 > views * 8, "{counted} of {views}");
    }

    /// Which funnels read `web_views`: those whose `$pageview` or `$screen` branch reads event properties, all of
    /// them columns its filters answer exactly; strict funnels, steps without an event and session or group actors
    /// read `events`, as do funnels whose branches read no JSON.
    #[test]
    fn funnels_read_views_only_where_their_columns_answer() {
        let project = uuid::Uuid::now_v7();
        let none = Value::Null;
        let of = |steps: Value, properties: Value, breakdown: Value, options: Value| {
            let mut query = funnel(steps);
            query["properties"] = properties;
            query["breakdownFilter"] = breakdown;
            query["funnelsFilter"] = options;
            query
        };
        let three = json!([
            step(Some("$pageview"), none.clone()),
            step(Some("signup"), none.clone()),
            step(Some("purchase"), none.clone()),
        ]);
        let by = |key: &str| json!({ "breakdown": key });
        let on = |key: &str, operator: &str, value: Value| json!([filter(key, operator, &value)]);
        let routes = [
            of(three.clone(), none.clone(), by("$browser"), none.clone()),
            of(
                json!([
                    step(Some("$screen"), none.clone()),
                    step(Some("purchase"), none.clone())
                ]),
                none.clone(),
                by("$screen_name"),
                none.clone(),
            ),
            of(
                json!([
                    step(
                        Some("$pageview"),
                        on("$pathname", "exact", json!("/pricing"))
                    ),
                    step(Some("signup"), none.clone()),
                ]),
                none.clone(),
                none.clone(),
                none.clone(),
            ),
            of(
                three.clone(),
                on("$device_type", "is_not", json!("Mobile")),
                json!({ "breakdown": "plan", "breakdown_type": "person" }),
                none.clone(),
            ),
            of(
                three.clone(),
                none.clone(),
                json!({ "breakdown": ["$os", "$browser"], "breakdown_limit": 2 }),
                json!({ "funnelOrderType": "unordered", "breakdownAttributionType": "last_touch",
                        "funnelWindowInterval": 2, "funnelWindowIntervalUnit": "hour" }),
            ),
            of(
                three.clone(),
                none.clone(),
                by("utm_source"),
                json!({ "funnelVizType": "time_to_convert", "exclusions": [
                    { "kind": "EventsNode", "event": "$autocapture" }] }),
            ),
            of(
                json!([
                    step(Some("signup"), none.clone()),
                    step(Some("purchase"), none.clone())
                ]),
                none.clone(),
                none.clone(),
                json!({ "exclusions": [{ "kind": "EventsNode", "event": "$pageview",
                                         "properties": on("$pathname", "starts_with", json!("/help")) }] }),
            ),
        ];
        for query in &routes {
            assert!(mixed(project, query).is_some(), "{query}");
        }
        let reads_events = [
            // No branch reads JSON: the event index answers alone.
            of(three.clone(), none.clone(), none.clone(), none.clone()),
            of(
                three.clone(),
                none.clone(),
                json!({ "breakdown": "plan", "breakdown_type": "person" }),
                none.clone(),
            ),
            of(
                json!([
                    step(Some("$pageview"), none.clone()),
                    step(Some("purchase"), on("$lib", "exact", json!("web"))),
                ]),
                none.clone(),
                none.clone(),
                none.clone(),
            ),
            of(
                json!([
                    step(Some("signup"), none.clone()),
                    step(Some("purchase"), none.clone())
                ]),
                none.clone(),
                by("$browser"),
                none.clone(),
            ),
            of(
                three.clone(),
                none.clone(),
                by("$browser"),
                json!({ "funnelOrderType": "strict" }),
            ),
            of(
                json!([
                    step(Some("$pageview"), none.clone()),
                    step(None, none.clone())
                ]),
                none.clone(),
                by("$browser"),
                none.clone(),
            ),
            of(three.clone(), none.clone(), by("$lib"), none.clone()),
            of(
                three.clone(),
                none.clone(),
                json!({ "breakdown": "name", "breakdown_type": "group", "breakdown_group_type_index": 0 }),
                none.clone(),
            ),
            of(
                three.clone(),
                on("$browser", "gt", json!(1)),
                none.clone(),
                none.clone(),
            ),
            of(
                three.clone(),
                on("$pathname", "is_set", none.clone()),
                none.clone(),
                none.clone(),
            ),
            of(
                three.clone(),
                on("$pathname", "regex", json!("^/?$")),
                none.clone(),
                none.clone(),
            ),
            of(
                three.clone(),
                none.clone(),
                by("$browser"),
                json!({ "funnelAggregateByHogQL": "properties.$session_id" }),
            ),
        ];
        for query in &reads_events {
            assert!(mixed(project, query).is_none(), "{query}");
        }
        let mut groups = of(three, none.clone(), by("$browser"), none);
        groups["aggregation_group_type_index"] = json!(0);
        assert!(mixed(project, &groups).is_none());
    }

    /// A funnel's `web_views` branch seeks its `(project_id, screen, timestamp_ms)` index and reads no pageview's
    /// JSON, but a value long enough to have been cut, by the event's key; the other branches seek the event index.
    #[tokio::test]
    async fn funnel_branches_on_views_seek_their_screen_index() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let person = json!([{ "key": "plan", "value": "pro", "type": "person" }]);
        let patterns = json!([
            filter("$pathname", "regex", &json!("^/p/")),
            filter("$browser", "not_regex", &json!("^S")),
            filter("$device_type", "exact", &json!("Mobile")),
        ]);
        let cases = [
            (json!({ "breakdown": "$browser" }), Value::Null, Value::Null),
            (json!({ "breakdown": "$os" }), patterns.clone(), Value::Null),
            (
                json!({ "breakdown": "plan", "breakdown_type": "person" }),
                patterns.clone(),
                json!({ "funnelOrderType": "unordered" }),
            ),
            (
                json!({ "breakdown": ["$pathname", "$os"] }),
                person.clone(),
                json!({ "funnelOrderType": "unordered" }),
            ),
            (
                json!({ "breakdown": "plan", "breakdown_type": "person" }),
                json!([filter("$device_type", "exact", &json!("Mobile"))]),
                json!({ "exclusions": [{ "kind": "EventsNode", "event": "$autocapture" }] }),
            ),
        ];
        for (breakdown, properties, options) in cases {
            let mut query = funnel(json!([
                step(Some("$pageview"), Value::Null),
                step(Some("signup"), person.clone()),
                step(Some("purchase"), Value::Null),
            ]));
            query["breakdownFilter"] = breakdown;
            query["properties"] = properties;
            query["funnelsFilter"] = options;
            let (sql, statement) = mixed(project, &query).unwrap();
            let views: Vec<&str> = statement
                .split(" UNION ALL ")
                .filter(|branch| branch.contains("FROM web_views e"))
                .collect();
            assert_eq!(views.len(), 1, "{statement}");
            // The only JSON read is the lookup of a value that may have been cut, two reads of `x` each.
            let lookups = views[0].matches("FROM events x WHERE ").count();
            assert!(!views[0].contains("e.properties"), "{statement}");
            assert_eq!(views[0].matches("x.properties").count(), 2 * lookups);
            // Turso runs a scalar subquery on every row, so its own WHERE skips the seek for a short value.
            let guarded = format!(") > {} AND x.uuid = e.uuid)", crate::web::MAX_TEXT - 4);
            assert_eq!(views[0].matches(&guarded).count(), lookups, "{statement}");
            let steps = sql.binds.plan(&db, &statement).await;
            let plan = steps.join("\n");
            assert!(plan.contains(SCREEN_SEEK), "{statement}\n{plan}");
            for step in steps.iter().filter(|step| step.contains("events")) {
                assert!(
                    step.contains("index_events_by_project_id_and_event_and_timestamp_ms")
                        || step
                            .starts_with("SEARCH x USING INDEX sqlite_autoindex_events_1 (uuid=?)"),
                    "{step}\n{plan}"
                );
            }
            assert!(!plan.contains("SCAN e "), "{plan}");
            // A regex's set is built once and sought per row, in the WHERE and in each step's column.
            assert!(!plan.contains("SCAN m"), "{statement}\n{plan}");
            assert_eq!(
                plan.matches("SEARCH m USING INDEX ephemeral_").count(),
                views[0].matches("REGEXP").count(),
                "{statement}\n{plan}"
            );
        }
    }
    /// A funnel of `$pageview` then `purchase` with `exclusions` distinct exclusion events.
    fn excluding(exclusions: usize) -> Value {
        let mut query = funnel(json!([
            step(Some("$pageview"), Value::Null),
            step(Some("purchase"), Value::Null)
        ]));
        let items: Vec<Value> = (0..exclusions)
            .map(|n| json!({ "kind": "EventsNode", "event": format!("e{n}"), "funnelFromStep": 0, "funnelToStep": 1 }))
            .collect();
        query["funnelsFilter"] = json!({ "exclusions": items });
        query
    }

    /// Past 32 exclusions, 3 breakdown properties or a `breakdown_limit` of 10,000, a funnel answers 400.
    #[test]
    fn funnel_lists_past_their_caps_are_refused() {
        let refusal = |exclusions: usize, breakdown: Value| {
            let mut query = excluding(exclusions);
            query["breakdownFilter"] = breakdown;
            let query: FunnelsQuery = serde_json::from_value(query).unwrap();
            Funnel::parse(&query).err().map(|error| error.0)
        };
        assert_eq!(refusal(MAX_EXCLUSIONS, Value::Null), None);
        assert_eq!(
            refusal(MAX_EXCLUSIONS + 1, Value::Null).as_deref(),
            Some("Funnels have 33 exclusions; they can have at most 32.")
        );
        let three = json!(["$os", "$browser", "$device_type"]);
        assert_eq!(refusal(0, json!({ "breakdown": three })), None);
        let four = json!(["$os", "$browser", "$device_type", "$pathname"]);
        assert_eq!(
            refusal(0, json!({ "breakdown": four })).as_deref(),
            Some("The funnel breaks down by 4 properties; it can break down by at most 3.")
        );
        let limit =
            |limit: usize| refusal(0, json!({ "breakdown": "$os", "breakdown_limit": limit }));
        assert_eq!(limit(crate::query::MAX_BREAKDOWN_LIMIT), None);
        assert_eq!(
            limit(crate::query::MAX_BREAKDOWN_LIMIT + 1).as_deref(),
            Some("`breakdown_limit` is 10001; it can be at most 10000.")
        );
    }

    /// Every branch of the stream statement has the same columns however many exclusions there are, so the statement
    /// grows linearly with them, and the most a funnel may have runs.
    #[tokio::test]
    async fn the_stream_statement_grows_linearly_with_exclusions() {
        let project = uuid::Uuid::now_v7();
        let by_browser = |exclusions: usize| {
            let mut query = excluding(exclusions);
            query["breakdownFilter"] = json!({ "breakdown": "$browser" });
            query
        };
        let (_, half) = mixed(project, &by_browser(MAX_EXCLUSIONS / 2)).unwrap();
        let (_, full) = mixed(project, &by_browser(MAX_EXCLUSIONS)).unwrap();
        assert!(
            full.len() * 10 < half.len() * 22,
            "{} bytes for {} exclusions, {} for {MAX_EXCLUSIONS}",
            half.len(),
            MAX_EXCLUSIONS / 2,
            full.len()
        );
        let db = crate::db::open("turso::memory:").await.unwrap();
        for order in ["ordered", "unordered", "strict"] {
            let mut query = by_browser(MAX_EXCLUSIONS);
            query["funnelsFilter"]["funnelOrderType"] = json!(order);
            let answer = answer(&db, &Fill::default(), project, &query).await;
            assert!(answer.get("results").is_some(), "{order}: {answer}");
        }
    }

    /// The review's request that aborted a debug build on a 2 MiB thread: a step whose properties nest OR groups two
    /// levels deep, with a `not_regex`.
    #[tokio::test]
    async fn a_step_with_groups_nested_two_deep_runs() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let groups = json!({ "type": "OR", "values": [{ "type": "OR", "values": [
            { "key": "plan", "operator": "is_set", "type": "person" },
            { "key": "$Browser", "operator": "not_regex", "type": "event", "value": "[0-9]" },
        ] }] });
        let mut query = funnel(json!([
            step(Some("$screen"), Value::Null),
            step(Some("$screen"), groups)
        ]));
        query["breakdownFilter"] =
            json!({ "breakdown": "$browser_language", "breakdown_type": "event" });
        query["interval"] = json!("week");
        for fill in [Fill::default(), behind()] {
            let answer = answer(&db, &fill, uuid::Uuid::now_v7(), &query).await;
            assert!(answer.get("results").is_some(), "{answer}");
        }
    }
}
