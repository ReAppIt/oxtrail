//! `RetentionQuery`: of the actors who did the start event in a period, how many came back in each
//! later one, as PostHog's retention runner counts them (docs/compat/query.md §9).

use std::collections::{BTreeMap, HashMap, HashSet};

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range, align, bucket_sql, shift};
use super::filters::{ACTOR, OTHER_VALUE, Sql, group_key};
use super::trends::{BreakdownFilter, earliest};
use super::{Answer, Failure, QueryError, within_rows};

/// One breakdown value's counts: per cohort with a start, per offset.
type Block = BTreeMap<usize, Vec<f64>>;

const DEFAULT_INTERVALS: usize = 8;
const MAX_INTERVALS: usize = 100;
const MAX_COHORTS: usize = 10_000;
/// The most counts one answer holds: each is an object of three fields, about 1.4 KB while the answer is built.
const MAX_COUNTS: usize = 250_000;
const DEFAULT_BREAKDOWN_LIMIT: usize = 25;

#[derive(Debug, Deserialize)]
pub struct RetentionQuery {
    #[serde(rename = "retentionFilter")]
    pub retention_filter: RetentionFilter,
    #[serde(rename = "dateRange", default)]
    pub date_range: Option<DateRangeInput>,
    #[serde(default)]
    pub properties: Option<Value>,
    #[serde(rename = "breakdownFilter", default)]
    pub breakdown_filter: Option<BreakdownFilter>,
    #[serde(default)]
    pub aggregation_group_type_index: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct RetentionFilter {
    #[serde(rename = "targetEntity", default)]
    target: Option<Value>,
    #[serde(rename = "returningEntity", default)]
    returning: Option<Value>,
    #[serde(rename = "retentionType", default)]
    kind: Option<String>,
    #[serde(rename = "totalIntervals", default)]
    total: Option<usize>,
    #[serde(default)]
    period: Option<String>,
    #[serde(default)]
    cumulative: Option<bool>,
    #[serde(rename = "aggregationType", default)]
    aggregation: Option<String>,
    #[serde(rename = "minimumOccurrences", default)]
    minimum_occurrences: Option<i64>,
    #[serde(rename = "timeWindowMode", default)]
    time_window_mode: Option<String>,
    #[serde(rename = "retentionCustomBrackets", default)]
    custom_brackets: Option<Vec<Value>>,
}

/// A start or return entity: `id` is the event (null for all events), with its own filters.
struct Entity {
    event: Option<String>,
    properties: Option<Value>,
}

fn entity(value: Option<&Value>) -> Result<Entity, QueryError> {
    let Some(value) = value else {
        return Ok(Entity {
            event: Some("$pageview".to_owned()),
            properties: None,
        });
    };
    if value.get("type").and_then(Value::as_str) == Some("actions") {
        return Err(QueryError::new(
            "Retention by action isn't supported yet: use events.",
        ));
    }
    let event = match value.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(event)) => Some(event.clone()),
        Some(other) => Some(other.to_string()),
    };
    Ok(Entity {
        event,
        properties: value.get("properties").cloned(),
    })
}

pub async fn run(
    db: &toasty::Db,
    project: uuid::Uuid,
    query: &RetentionQuery,
    now: &ZonedDateTime,
) -> Result<Answer, Failure> {
    let filter = &query.retention_filter;
    // The actor: a person, or the group of a type the event names, events without one left out.
    let actor = match query.aggregation_group_type_index {
        Some(index) if !(0..crate::groups::MAX_GROUP_TYPES).contains(&index) => {
            return Err(QueryError::new(format!(
                "aggregation_group_type_index {index} isn't one of 0 to 4."
            ))
            .into());
        }
        Some(index) => group_key("e", index),
        None => ACTOR.to_owned(),
    };
    let grouped = query.aggregation_group_type_index.is_some();
    if filter
        .aggregation
        .as_deref()
        .is_some_and(|kind| kind != "count")
        || filter.minimum_occurrences.is_some_and(|count| count > 1)
        || filter.time_window_mode.as_deref() == Some("24_hour_windows")
        || filter
            .custom_brackets
            .as_ref()
            .is_some_and(|brackets| !brackets.is_empty())
    {
        return Err(QueryError::new(
            "Only counting returning actors is supported yet: no aggregation, minimum occurrences, 24-hour windows or custom brackets.",
        )
        .into());
    }
    let first_time = match filter.kind.as_deref() {
        None | Some("retention_recurring") => None,
        Some("retention_first_time") => Some(false),
        Some("retention_first_ever_occurrence") => Some(true),
        Some(other) => {
            return Err(
                QueryError::new(format!("The {other:?} retention type isn't supported.")).into(),
            );
        }
    };
    let (interval, period) = match filter.period.as_deref().unwrap_or("Day") {
        "Hour" => (Interval::Hour, "Hour"),
        "Day" => (Interval::Day, "Day"),
        "Week" => (Interval::Week, "Week"),
        "Month" => (Interval::Month, "Month"),
        other => {
            return Err(QueryError::new(format!(
                "The {other:?} retention period isn't supported."
            ))
            .into());
        }
    };
    let total = filter.total.unwrap_or(DEFAULT_INTERVALS);
    if total == 0 || total > MAX_INTERVALS {
        return Err(
            QueryError::new(format!("Retention has 1 to {MAX_INTERVALS} intervals.")).into(),
        );
    }
    let target = entity(filter.target.as_ref())?;
    let returning = entity(filter.returning.as_ref())?;
    let breakdown = first_breakdown(query.breakdown_filter.as_ref())?;
    let limit = super::breakdown_limit(
        (query.breakdown_filter.as_ref()).and_then(|filter| filter.breakdown_limit),
        DEFAULT_BREAKDOWN_LIMIT,
    )?;

    // Cohorts: whole periods from `date_from` up to the end of the period holding `date_to`.
    let input = query.date_range.clone().unwrap_or_default();
    let earliest = if input.date_from.as_deref() == Some("all") {
        earliest(db, project, std::slice::from_ref(&target.event)).await?
    } else {
        None
    };
    let range = Range::new(&input, interval, now, earliest);
    let end = shift(&align(&range.to, interval), interval, 1);
    let start = if input.date_from.is_some() {
        align(&range.from, interval)
    } else {
        align(&shift(&end, interval, -(total as i64)), interval)
    };
    let mut cohorts = Vec::new();
    let mut cohort = start.clone();
    while cohort < end {
        if cohorts.len() == MAX_COHORTS {
            return Err(QueryError::new("This range has too many retention cohorts.").into());
        }
        let next = shift(&cohort, interval, 1);
        cohorts.push(cohort);
        cohort = next;
    }
    let index: HashMap<i64, usize> = cohorts
        .iter()
        .enumerate()
        .map(|(at, cohort)| (cohort.timestamp().as_millisecond(), at))
        .collect();
    let (from_ms, end_ms) = (
        start.timestamp().as_millisecond(),
        end.timestamp().as_millisecond(),
    );

    // Per (actor, breakdown value): the periods with a start event, and those with a return event.
    let mut sql = Sql::new(project);
    // The same entity twice (`$pageview` by default): one condition, so Turso seeks the event index.
    let same = target.event.is_some()
        && target.event == returning.event
        && target.properties == returning.properties;
    let target_sql = matches(&mut sql, &target)?;
    let returning_sql = if same {
        target_sql.clone()
    } else {
        matches(&mut sql, &returning)?
    };
    let global = match &query.properties {
        Some(filters) => sql.condition(filters)?,
        None => None,
    };
    let breakdown_sql = match &breakdown {
        Some(breakdown) => Some(format!(
            "COALESCE({}, '')",
            read(&mut sql, breakdown)?.text()
        )),
        None => None,
    };
    let bucket = format!("CAST({} AS INTEGER)", bucket_sql(interval));
    let value_column = breakdown_sql.clone().unwrap_or_else(|| "''".to_owned());
    let in_range = format!(
        "e.timestamp_ms >= {} AND e.timestamp_ms < {}",
        sql.binds.int(from_ms),
        sql.binds.int(end_ms)
    );
    let (flags, mut conditions) = if same {
        ("1, 1".to_owned(), vec![format!("({target_sql})")])
    } else {
        let flag =
            |condition: &str| format!("CAST(CASE WHEN {condition} THEN 1 ELSE 0 END AS INTEGER)");
        (
            format!("{}, {}", flag(&target_sql), flag(&returning_sql)),
            vec![format!("(({target_sql}) OR ({returning_sql}))")],
        )
    };
    if let Some(global) = &global {
        conditions.push(format!("({global})"));
    }
    if grouped {
        conditions.push(format!("NULLIF({actor}, '') IS NOT NULL"));
    }
    let person_join = |sql: &Sql| {
        if sql.person {
            " LEFT JOIN people p ON p.id = d.person_id"
        } else {
            ""
        }
    };
    let joins = |sql: &Sql| {
        format!(
            "LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id{}{}",
            person_join(sql),
            sql.group_joins("e")
        )
    };
    let from_clause = |sql: &Sql| format!("FROM events e {}", joins(sql));
    let events = match (&target.event, &returning.event) {
        (Some(start), Some(back)) if !same => {
            let outside = format!(
                "{actor} {value_column} {} {}",
                joins(&sql),
                conditions.join(" ")
            );
            let read = super::funnels::event_columns(&outside, false);
            super::funnels::union(&mut sql, &[start.as_str(), back.as_str()], &read, &in_range)
        }
        _ => {
            conditions.splice(0..0, ["e.project_id = ?1".to_owned(), in_range]);
            "events e".to_owned()
        }
    };
    let statement = format!(
        "SELECT DISTINCT {actor}, {bucket}, {flags}, {value_column} FROM {events} {} WHERE {}",
        joins(&sql),
        conditions.join(" AND "),
    );
    let types = [Type::String, Type::I64, Type::I64, Type::I64, Type::String];
    let rows = sql.binds.query(db, &statement, &types).await?;
    type Key = (String, String);
    let mut starts: HashMap<Key, HashSet<usize>> = HashMap::new();
    let mut returns: HashMap<Key, HashSet<usize>> = HashMap::new();
    for row in &rows {
        let Some(&at) = index.get(&row.int(1)) else {
            continue;
        };
        let key = (row.text(0), row.text(4));
        if row.int(2) != 0 {
            starts.entry(key.clone()).or_default().insert(at);
        }
        if row.int(3) != 0 {
            returns.entry(key).or_default().insert(at);
        }
    }

    if let Some(ignore_properties) = first_time {
        // First time: each actor's first start event ever decides its one cohort.
        let mut sql = Sql::new(project);
        let event = target
            .event
            .as_ref()
            .map(|event| format!("e.event = {}", sql.binds.text(event)));
        let properties = match &target.properties {
            Some(filters) => sql.condition(filters)?,
            None => None,
        };
        let global = match &query.properties {
            Some(filters) => sql.condition(filters)?,
            None => None,
        };
        let value_column = match &breakdown {
            Some(breakdown) => format!("COALESCE({}, '')", read(&mut sql, breakdown)?.text()),
            None => "''".to_owned(),
        };
        let mut conditions = vec!["e.project_id = ?1".to_owned()];
        if grouped {
            conditions.push(format!("NULLIF({actor}, '') IS NOT NULL"));
        }
        conditions.extend(event);
        conditions.extend(global.map(|global| format!("({global})")));
        let matching = properties.clone().unwrap_or_else(|| "1".to_owned());
        let (anchor, keep) = if ignore_properties {
            (
                "min(e.timestamp_ms)".to_owned(),
                format!("min(CASE WHEN {matching} THEN e.timestamp_ms END)"),
            )
        } else {
            conditions.extend(properties.map(|properties| format!("({properties})")));
            (
                "min(e.timestamp_ms)".to_owned(),
                "min(e.timestamp_ms)".to_owned(),
            )
        };
        let statement = format!(
            "SELECT {actor}, {value_column}, CAST({anchor} AS INTEGER), CAST({keep} AS INTEGER) {} WHERE {} GROUP BY 1, 2",
            from_clause(&sql),
            conditions.join(" AND "),
        );
        let rows = sql
            .binds
            .query(
                db,
                &statement,
                &[Type::String, Type::String, Type::I64, Type::I64],
            )
            .await?;
        starts.clear();
        for row in &rows {
            let (anchor, kept) = (row.int(2), row.float(3).map(|value| value as i64));
            if kept != Some(anchor) || anchor < from_ms || anchor >= end_ms {
                continue;
            }
            let Ok(time) = jiff::Timestamp::from_millisecond(anchor) else {
                continue;
            };
            let cohort = align(&time.to_zoned_datetime(jiff::tz::TimeZone::UTC), interval);
            if let Some(&at) = index.get(&cohort.timestamp().as_millisecond()) {
                starts.insert((row.text(0), row.text(1)), HashSet::from([at]));
            }
        }
    }

    // counts[value][cohort][offset]: a cohort has a row once one of its actors started in it.
    let cumulative = filter.cumulative == Some(true);
    let mut counts: BTreeMap<String, Block> = BTreeMap::new();
    for (key, cohorts_started) in &starts {
        let back = returns.get(key);
        let cells = counts.entry(key.1.clone()).or_default();
        for &cohort in cohorts_started {
            let returned: Vec<usize> = (1..total)
                .filter(|offset| back.is_some_and(|back| back.contains(&(cohort + offset))))
                .collect();
            let row = cells.entry(cohort).or_insert_with(|| vec![0.0; total]);
            row[0] += 1.0;
            if cumulative {
                let furthest = returned.last().copied().unwrap_or(0);
                for cell in row.iter_mut().take(furthest + 1).skip(1) {
                    *cell += 1.0;
                }
            } else {
                for offset in returned {
                    row[offset] += 1.0;
                }
            }
        }
    }
    if breakdown.is_none() && counts.is_empty() {
        counts.insert(String::new(), Block::new());
    }

    let mut blocks: Vec<(String, Block)> = counts.into_iter().collect();
    if breakdown.is_some() {
        let size = |cells: &Block| cells.values().map(|row| row[0]).sum::<f64>();
        blocks.sort_by(|(a_value, a), (b_value, b)| {
            size(b).total_cmp(&size(a)).then(a_value.cmp(b_value))
        });
        if blocks.len() > limit {
            let rest = blocks.split_off(limit);
            let mut other = Block::new();
            for (_, cells) in rest {
                for (cohort, cells) in cells {
                    let row = other.entry(cohort).or_insert_with(|| vec![0.0; total]);
                    for (cell, value) in row.iter_mut().zip(cells) {
                        *cell += value;
                    }
                }
            }
            blocks.push((OTHER_VALUE.to_owned(), other));
        }
    }
    let less = "Ask for a shorter date range, a longer period, fewer intervals or a lower `breakdown_limit`.";
    let counts = blocks.len() * cohorts.len() * total;
    if counts > MAX_COUNTS {
        return Err(QueryError::new(format!(
            "The answer would hold {counts} counts; one retention answer can hold at most {MAX_COUNTS}. {less}"
        ))
        .into());
    }
    within_rows(blocks.len() * cohorts.len(), less)?;
    let (cohorts, has_breakdown, empty) = (&cohorts, breakdown.is_some(), vec![0.0; total]);
    let results: Vec<Value> = blocks
        .iter()
        .flat_map(|(value, cells)| {
            let empty = &empty;
            (0..cohorts.len()).map(move |at| {
                let row = cells.get(&at).unwrap_or(empty);
                json!({
                    "breakdown_value": if has_breakdown { json!(value) } else { Value::Null },
                    "date": dates::iso(&cohorts[at]),
                    "label": format!("{period} {at}"),
                    "values": row.iter().enumerate().map(|(offset, count)| json!({
                        "aggregation_value": null,
                        "count": count,
                        "label": format!("{period} {offset}"),
                    })).collect::<Vec<_>>(),
                })
            })
        })
        .collect();
    let mut extra = Map::new();
    extra.insert("error".into(), Value::Null);
    Ok(Answer {
        results: Value::Array(results),
        interval,
        resolved: (start, end),
        compare: None,
        extra,
    })
}

/// The SQL condition matching an entity's events.
fn matches(sql: &mut Sql, entity: &Entity) -> Result<String, QueryError> {
    let mut parts = Vec::new();
    if let Some(event) = &entity.event {
        parts.push(format!("e.event = {}", sql.binds.text(event)));
    }
    if let Some(filters) = &entity.properties
        && let Some(condition) = sql.condition(filters)?
    {
        parts.push(condition);
    }
    Ok(if parts.is_empty() {
        "1".to_owned()
    } else {
        parts.join(" AND ")
    })
}

/// A breakdown's property read: an event's, its person's, or its group's.
fn read(
    sql: &mut Sql,
    (kind, key, index): &(String, String, Option<i64>),
) -> Result<super::filters::Property, QueryError> {
    match index {
        Some(index) => sql.group_property(*index, key),
        None => sql.property(kind, key),
    }
}

/// The first breakdown only, from either form, as PostHog's retention reads it.
fn first_breakdown(
    filter: Option<&BreakdownFilter>,
) -> Result<Option<(String, String, Option<i64>)>, QueryError> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let (kind, property, index) = match (&filter.breakdowns, &filter.breakdown) {
        (Some(items), _) if !items.is_empty() => (
            items[0].kind.clone().unwrap_or_else(|| "event".to_owned()),
            items[0].property.clone(),
            items[0].group_type_index,
        ),
        (_, Some(breakdown)) if !breakdown.is_null() => (
            filter
                .breakdown_type
                .clone()
                .unwrap_or_else(|| "event".to_owned()),
            breakdown.clone(),
            filter.breakdown_group_type_index,
        ),
        _ => return Ok(None),
    };
    let Value::String(property) = property else {
        return Err(QueryError::new(
            "Breakdowns by cohort aren't supported yet.",
        ));
    };
    match kind.as_str() {
        "event" | "person" => Ok(Some((kind, property, None))),
        "group" => match index {
            Some(index) => Ok(Some((kind, property, Some(index)))),
            None => Err(QueryError::new(
                "A group breakdown needs a group type index.",
            )),
        },
        _ => Err(QueryError::new(format!(
            "Retention breakdowns by {kind} aren't supported yet: use event, person or group properties."
        ))),
    }
}
