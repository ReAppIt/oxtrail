//! `FunnelsQuery`: how many actors got through the steps, as PostHog's funnel runner counts them
//! (docs/compat/query.md §7).

use std::collections::BTreeMap;

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{DateRangeInput, Interval, Range};
use super::filters::{ACTOR, Sql, group_key};
use super::trends::{BreakdownFilter, earliest};
use super::{Answer, Failure, QueryError};

const MAX_STEPS: usize = 32;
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

pub async fn run(
    db: &toasty::Db,
    project: uuid::Uuid,
    query: &FunnelsQuery,
    now: &ZonedDateTime,
) -> Result<Answer, Failure> {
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
        return Err(
            QueryError::new("Funnels require at least two steps before calculating.").into(),
        );
    }
    if steps.len() > MAX_STEPS {
        return Err(QueryError::new(format!("Funnels have at most {MAX_STEPS} steps.")).into());
    }
    for step in &steps {
        if let Some(kind) = step.kind.as_deref().filter(|kind| *kind != "EventsNode") {
            return Err(QueryError::new(format!(
                "{kind} funnel steps aren't supported yet: use EventsNode."
            ))
            .into());
        }
    }
    let group = match query.aggregation_group_type_index {
        Some(index) if !(0..crate::groups::MAX_GROUP_TYPES).contains(&index) => {
            return Err(QueryError::new(format!(
                "aggregation_group_type_index {index} isn't one of 0 to 4."
            ))
            .into());
        }
        index => index,
    };
    let order = match filter.and_then(|filter| filter.order.as_deref()) {
        None | Some("ordered") => Order::Ordered,
        Some("strict") => Order::Strict,
        Some("unordered") => Order::Unordered,
        Some(other) => {
            return Err(
                QueryError::new(format!("The {other:?} funnel order isn't supported.")).into(),
            );
        }
    };
    let viz = filter
        .and_then(|filter| filter.viz.as_deref())
        .unwrap_or("steps");
    if !matches!(viz, "steps" | "flow" | "time_to_convert") {
        return Err(QueryError::new(format!("The {viz} funnel view isn't supported yet.")).into());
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
    let last = steps.len() - 1;
    let mut exclusions = Vec::new();
    for exclusion in &exclusion_inputs {
        let from = exclusion.from_step.unwrap_or(0);
        let to = exclusion.to_step.unwrap_or(last);
        if from >= to || to > last {
            return Err(QueryError::new(
                "Exclusion event range is invalid. End of range should be greater than start.",
            )
            .into());
        }
        if order == Order::Unordered && (from != 0 || to != last) {
            return Err(QueryError::new(
                "Partial exclusions are not allowed in unordered funnels.",
            )
            .into());
        }
        if steps[from..=to]
            .iter()
            .any(|step| step.event.is_some() && step.event == exclusion.event)
        {
            return Err(QueryError::new(
                "Exclusion steps cannot contain an event that's part of funnel steps.",
            )
            .into());
        }
        exclusions.push(Exclusion { from, to });
    }
    let by_session = match filter.and_then(|filter| filter.aggregate_by.as_deref()) {
        None | Some("person_id") => false,
        Some("properties.$session_id") => true,
        Some(other) => {
            return Err(QueryError::new(format!(
                "Funnels can count persons or sessions, not {other:?}."
            ))
            .into());
        }
    };
    let attribution = filter
        .and_then(|filter| filter.attribution.as_deref())
        .unwrap_or("first_touch");
    if !matches!(attribution, "first_touch" | "last_touch") {
        return Err(QueryError::new(format!(
            "The {attribution} breakdown attribution isn't supported yet."
        ))
        .into());
    }
    let breakdown = breakdown_properties(query.breakdown_filter.as_ref())?;
    let limit = query
        .breakdown_filter
        .as_ref()
        .and_then(|filter| filter.breakdown_limit)
        .unwrap_or(DEFAULT_BREAKDOWN_LIMIT)
        .max(1);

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
    let mut sql = Sql::new(project);
    let (lower, upper) = range.millis();
    let in_range = format!(
        "e.timestamp_ms >= {} AND e.timestamp_ms <= {}",
        sql.binds.int(lower),
        sql.binds.int(upper)
    );
    let mut conditions = Vec::new();
    if let Some(filters) = &query.properties
        && let Some(condition) = sql.condition(filters)?
    {
        conditions.push(format!("({condition})"));
    }
    let mut matches = Vec::new();
    for entity in steps.iter().chain(&exclusion_inputs) {
        let mut parts = Vec::new();
        if let Some(event) = &entity.event {
            parts.push(format!("e.event = {}", sql.binds.text(event)));
        }
        if let Some(filters) = &entity.properties
            && let Some(condition) = sql.condition(filters)?
        {
            parts.push(format!("({condition})"));
        }
        matches.push(if parts.is_empty() {
            "1".to_owned()
        } else {
            parts.join(" AND ")
        });
    }
    if order != Order::Strict {
        conditions.push(format!(
            "({})",
            matches
                .iter()
                .map(|part| format!("({part})"))
                .collect::<Vec<_>>()
                .join(" OR ")
        ));
    }
    // A group type's groups take precedence over sessions, as in PostHog.
    let actor = match group {
        Some(index) => group_key("e", index),
        None if by_session => {
            "CAST(json_extract(e.properties, '$.\"$session_id\"') AS TEXT)".to_owned()
        }
        None => ACTOR.to_owned(),
    };
    if by_session || group.is_some() {
        conditions.push(format!("{actor} IS NOT NULL AND {actor} <> ''"));
    }
    let breakdown_columns = breakdown
        .iter()
        .map(|(kind, key, index)| {
            let property = match index {
                Some(index) => sql.group_property(*index, key),
                None => sql.property(kind, key),
            };
            property.map(|property| format!("COALESCE({}, '')", property.text()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut columns = vec![actor, "CAST(e.timestamp_ms AS INTEGER)".to_owned()];
    columns.extend(
        matches
            .iter()
            .map(|part| format!("CAST(CASE WHEN {part} THEN 1 ELSE 0 END AS INTEGER)")),
    );
    columns.extend(breakdown_columns);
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
    let named: Option<Vec<&str>> = steps
        .iter()
        .chain(&exclusion_inputs)
        .map(|entity| entity.event.as_deref())
        .collect();
    let events = match named.filter(|_| order != Order::Strict) {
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
    let mut types = vec![Type::String, Type::I64];
    types.extend(std::iter::repeat_n(Type::I64, matches.len()));
    types.extend(std::iter::repeat_n(Type::String, breakdown.len()));
    let rows = sql.binds.query(db, &statement, &types).await?;

    // Walk each actor's stream.
    let step_count = steps.len();
    let mut groups: BTreeMap<Vec<String>, Vec<Path>> = BTreeMap::new();
    let mut at = 0;
    while at < rows.len() {
        let actor = rows[at].text(0);
        let mut stream = Vec::new();
        while at < rows.len() && rows[at].text(0) == actor {
            let row = &rows[at];
            let flags: Vec<bool> = (0..matches.len())
                .map(|index| row.int(2 + index) != 0)
                .collect();
            stream.push(StreamEvent {
                at: row.int(1),
                steps: flags[..step_count].to_vec(),
                exclusions: flags[step_count..].to_vec(),
                breakdown: (0..breakdown.len())
                    .map(|index| row.text(2 + matches.len() + index))
                    .collect(),
            });
            at += 1;
        }
        let path = match order {
            Order::Unordered => unordered(&stream, step_count, window_ms),
            _ => ordered(
                &stream,
                step_count,
                &exclusions,
                window_ms,
                order == Order::Strict,
            ),
        };
        let Some(path) = path else {
            continue;
        };
        let value = if breakdown.is_empty() {
            Vec::new()
        } else {
            attribute(&stream, attribution == "last_touch", breakdown.len())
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

    let results = if viz == "time_to_convert" {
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
    } else if breakdown.is_empty() {
        Value::Array(step_objects(&steps, order, &groups[&Vec::new()], None))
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
        if ranked.len() > limit {
            let folded: Vec<Path> = ranked
                .split_off(limit)
                .into_iter()
                .flat_map(|(_, paths)| paths)
                .collect();
            ranked.push((vec!["Other".to_owned()], folded));
            ranked.sort_by(|(a_value, a), (b_value, b)| {
                key(a).cmp(&key(b)).then(a_value.cmp(b_value))
            });
        }
        Value::Array(
            ranked
                .iter()
                .map(|(value, paths)| Value::Array(step_objects(&steps, order, paths, Some(value))))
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
}
