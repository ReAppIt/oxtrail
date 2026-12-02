//! `TrendsQuery` over Turso, answering as PostHog's trends runner does (docs/compat/query.md).

use std::collections::{BTreeMap, HashMap, HashSet};

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range, bucket_sql};
use super::filters::{ACTOR, NULL_VALUE, OTHER_VALUE, Sql, group_key};
use super::{Answer, Failure, QueryError};
use crate::api::rows::Row;

/// Most buckets one chart may have.
const MAX_BUCKETS: usize = 50_000;
const DEFAULT_BREAKDOWN_LIMIT: usize = 25;
const DAY_MS: i64 = 86_400_000;
/// `date_from: "all"` never reaches before this (PostHog's 1980 floor).
const EARLIEST_MS: i64 = 315_532_800_000;

#[derive(Debug, Deserialize)]
pub struct TrendsQuery {
    pub series: Vec<Value>,
    #[serde(rename = "dateRange", default)]
    pub date_range: Option<DateRangeInput>,
    #[serde(default)]
    pub interval: Option<String>,
    #[serde(default)]
    pub properties: Option<Value>,
    #[serde(rename = "breakdownFilter", default)]
    pub breakdown_filter: Option<BreakdownFilter>,
    #[serde(rename = "trendsFilter", default)]
    pub trends_filter: Option<TrendsFilter>,
    #[serde(rename = "compareFilter", default)]
    pub compare_filter: Option<CompareFilter>,
}

#[derive(Debug, Default, Deserialize)]
pub struct BreakdownFilter {
    #[serde(default)]
    pub breakdown: Option<Value>,
    #[serde(default)]
    pub breakdown_type: Option<String>,
    #[serde(default)]
    pub breakdowns: Option<Vec<BreakdownItem>>,
    #[serde(default)]
    pub breakdown_limit: Option<usize>,
    #[serde(default)]
    pub breakdown_hide_other_aggregation: Option<bool>,
    #[serde(default)]
    pub breakdown_group_type_index: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct BreakdownItem {
    pub property: Value,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub group_type_index: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TrendsFilter {
    #[serde(default)]
    pub display: Option<String>,
    #[serde(rename = "smoothingIntervals", default)]
    pub smoothing_intervals: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CompareFilter {
    #[serde(default)]
    pub compare: Option<bool>,
    #[serde(default)]
    pub compare_to: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SeriesInput {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    custom_name: Option<String>,
    #[serde(default)]
    math: Option<String>,
    #[serde(default)]
    math_property: Option<String>,
    #[serde(default)]
    math_property_type: Option<String>,
    #[serde(default)]
    math_group_type_index: Option<i64>,
    #[serde(default)]
    properties: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Math {
    Total,
    Dau,
    WeeklyActive,
    MonthlyActive,
    UniqueSession,
    UniqueGroup,
    Sum,
    Avg,
    Min,
    Max,
    Quantile(f64),
}

impl Math {
    fn parse(text: Option<&str>) -> Result<Self, QueryError> {
        Ok(match text.unwrap_or("total") {
            "total" => Self::Total,
            "dau" => Self::Dau,
            "weekly_active" => Self::WeeklyActive,
            "monthly_active" => Self::MonthlyActive,
            "unique_session" => Self::UniqueSession,
            "unique_group" => Self::UniqueGroup,
            "sum" => Self::Sum,
            "avg" => Self::Avg,
            "min" => Self::Min,
            "max" => Self::Max,
            "median" => Self::Quantile(0.5),
            "p75" => Self::Quantile(0.75),
            "p90" => Self::Quantile(0.9),
            "p95" => Self::Quantile(0.95),
            "p99" => Self::Quantile(0.99),
            other => {
                return Err(QueryError::new(format!(
                    "The {other:?} math isn't supported yet."
                )));
            }
        })
    }

    fn needs_property(self) -> bool {
        matches!(
            self,
            Self::Sum | Self::Avg | Self::Min | Self::Max | Self::Quantile(_)
        )
    }

    /// Counts are whole numbers; property maths are floats, as PostHog returns them.
    fn is_count(self) -> bool {
        !self.needs_property()
    }

    fn window_days(self) -> Option<i64> {
        match self {
            Self::WeeklyActive => Some(7),
            Self::MonthlyActive => Some(30),
            _ => None,
        }
    }
}

struct Series {
    event: Option<String>,
    label: String,
    custom_name: Option<String>,
    math: Math,
    /// `(kind, key)` of the math property.
    math_property: Option<(String, String)>,
    /// `math_group_type_index`: unique groups and active groups count `$group_<index>`, not persons.
    group: Option<i64>,
    properties: Option<Value>,
}

impl Series {
    /// Who the math counts: the event's group at `group` for group maths, else its person.
    fn actor(&self) -> String {
        match self.group {
            Some(index) => group_key("e", index),
            None => ACTOR.to_owned(),
        }
    }

    /// The math counts persons, so the statement needs each event's person.
    fn counts_persons(&self) -> bool {
        self.group.is_none()
            && matches!(
                self.math,
                Math::Dau | Math::WeeklyActive | Math::MonthlyActive
            )
    }
}

/// [`ACTOR`] of the `x` rows of [`Source::pairs`].
const PAIR_ACTOR: &str =
    "(CASE WHEN d.person_id IS NULL THEN 'd:' || x.distinct_id ELSE hex(d.person_id) END)";

struct Breakdowns {
    /// `(kind, key, group type index)` per breakdown.
    items: Vec<(String, String, Option<i64>)>,
    /// The `breakdowns` list form, whose values are arrays.
    multi: bool,
    limit: usize,
    hide_other: bool,
}

/// Displays that answer one total per series instead of a time series.
const TOTAL_DISPLAYS: &[&str] = &[
    "BoldNumber",
    "ActionsPie",
    "ActionsDonut",
    "ActionsProportionBar",
    "ActionsBarValue",
    "WorldMap",
    "CalendarHeatmap",
    "ActionsTable",
];

pub async fn run(
    db: &toasty::Db,
    project: uuid::Uuid,
    query: &TrendsQuery,
    now: &ZonedDateTime,
) -> Result<Answer, Failure> {
    if query.series.is_empty() {
        return Err(QueryError::new("A trends query needs at least one series.").into());
    }
    let series = query
        .series
        .iter()
        .map(parse_series)
        .collect::<Result<Vec<_>, _>>()?;
    let display = query
        .trends_filter
        .as_ref()
        .and_then(|filter| filter.display.as_deref())
        .unwrap_or("ActionsLineGraph");
    let total_value = TOTAL_DISPLAYS.contains(&display);
    let cumulative = display == "ActionsLineGraphCumulative";
    let smoothing = query
        .trends_filter
        .as_ref()
        .and_then(|filter| filter.smoothing_intervals)
        .unwrap_or(1)
        .max(1);
    let interval = if total_value {
        Interval::Day
    } else {
        Interval::parse(query.interval.as_deref())?
    };
    let breakdowns = parse_breakdowns(query.breakdown_filter.as_ref())?;
    let input = query.date_range.clone().unwrap_or_default();
    let earliest = if input.date_from.as_deref() == Some("all") {
        let events: Vec<Option<String>> =
            series.iter().map(|series| series.event.clone()).collect();
        earliest(db, project, &events).await?
    } else {
        None
    };
    let range = Range::new(&input, interval, now, earliest);
    let compare = query.compare_filter.as_ref();
    let previous = match compare {
        Some(filter) if filter.compare == Some(true) => Some(match &filter.compare_to {
            Some(offset) => {
                let from = dates::parse(offset, &range.from, false).time;
                let length = range.from.duration_until(&range.to);
                let to = from.checked_add(length).unwrap_or_else(|_| from.clone());
                Range {
                    from: from.clone(),
                    lower: from,
                    to,
                    from_delta: None,
                    to_delta: None,
                    ..range.clone()
                }
            }
            None => range.previous(),
        }),
        _ => None,
    };

    let mut results = Vec::new();
    let mut has_more = false;
    let periods: Vec<(&Range, Option<&str>)> = match &previous {
        Some(previous) => vec![(&range, Some("current")), (previous, Some("previous"))],
        None => vec![(&range, None)],
    };
    for (period, compare_label) in periods {
        let buckets = if total_value {
            Vec::new()
        } else {
            period.buckets(MAX_BUCKETS)?
        };
        for (order, one) in series.iter().enumerate() {
            let mut values = if total_value {
                totals(db, project, query, one, &breakdowns, period).await?
            } else {
                series_values(db, project, query, one, &breakdowns, period, &buckets).await?
            };
            let (kept, other) = rank(&mut values, &breakdowns, one.math);
            has_more |= other;
            for (key, data) in kept {
                let mut row = Map::new();
                if total_value {
                    let total = data.first().copied().unwrap_or(0.0);
                    row.insert("data".into(), json!([]));
                    row.insert("days".into(), json!([]));
                    row.insert("count".into(), json!(0));
                    row.insert("aggregated_value".into(), number(total, one.math));
                } else {
                    let mut data = data;
                    if smoothing > 1 {
                        data = smooth(&data, smoothing);
                    }
                    let count = if cumulative {
                        let mut sum = 0.0;
                        for value in &mut data {
                            sum += *value;
                            *value = sum;
                        }
                        sum
                    } else {
                        data.iter().sum()
                    };
                    row.insert(
                        "data".into(),
                        Value::Array(data.iter().map(|value| number(*value, one.math)).collect()),
                    );
                    row.insert(
                        "labels".into(),
                        json!(
                            buckets
                                .iter()
                                .map(|bucket| dates::label(bucket, period))
                                .collect::<Vec<_>>()
                        ),
                    );
                    row.insert(
                        "days".into(),
                        json!(
                            buckets
                                .iter()
                                .map(|bucket| dates::day_text(bucket, interval))
                                .collect::<Vec<_>>()
                        ),
                    );
                    row.insert("count".into(), json!(count));
                }
                let label = match &key {
                    None => one.label.clone(),
                    Some(parts) => {
                        let breakdown_label = parts.join("::");
                        if series.len() == 1 {
                            breakdown_label
                        } else {
                            format!("{} - {breakdown_label}", one.label)
                        }
                    }
                };
                row.insert("label".into(), json!(label));
                if let Some(compare_label) = compare_label {
                    row.insert("compare".into(), json!(true));
                    row.insert("compare_label".into(), json!(compare_label));
                }
                if let Some(parts) = &key {
                    let value = if breakdowns.multi {
                        json!(parts)
                    } else {
                        json!(parts.first())
                    };
                    row.insert("breakdown_value".into(), value);
                }
                row.insert("order".into(), json!(order));
                row.insert("custom_name".into(), json!(one.custom_name));
                results.push(Value::Object(row));
            }
        }
    }
    let mut extra = Map::new();
    extra.insert("hasMore".into(), json!(has_more));
    extra.insert("action_names".into(), json!({}));
    extra.insert("boxplot_data".into(), Value::Null);
    extra.insert("error".into(), json!(""));
    Ok(Answer {
        results: Value::Array(results),
        interval: range.interval,
        resolved: (range.from.clone(), range.to.clone()),
        compare: previous.map(|previous| (previous.from, previous.to)),
        extra,
    })
}

fn parse_series(value: &Value) -> Result<Series, QueryError> {
    let input: SeriesInput = serde_json::from_value(value.clone())
        .map_err(|error| QueryError::new(format!("A series isn't valid: {error}")))?;
    match input.kind.as_deref() {
        None | Some("EventsNode") => {}
        Some(other) => {
            return Err(QueryError::new(format!(
                "{other} series aren't supported yet: use EventsNode."
            )));
        }
    }
    let math = Math::parse(input.math.as_deref())?;
    let math_property = match (&input.math_property, math.needs_property()) {
        (Some(key), true) => {
            let kind = match input.math_property_type.as_deref() {
                Some("person_properties") => "person",
                _ => "event",
            };
            Some((kind.to_owned(), key.clone()))
        }
        (None, true) => {
            return Err(QueryError::new(format!(
                "The {} math type needs a property.",
                input.math.as_deref().unwrap_or_default()
            )));
        }
        _ => None,
    };
    let actors = matches!(
        math,
        Math::UniqueGroup | Math::Dau | Math::WeeklyActive | Math::MonthlyActive
    );
    let group = match input.math_group_type_index.filter(|_| actors) {
        Some(index) if (0..crate::groups::MAX_GROUP_TYPES).contains(&index) => Some(index),
        Some(index) => {
            return Err(QueryError::new(format!(
                "math_group_type_index {index} isn't one of 0 to 4."
            )));
        }
        None if math == Math::UniqueGroup => {
            return Err(QueryError::new(
                "The unique_group math needs a math_group_type_index.",
            ));
        }
        None => None,
    };
    let label = input
        .event
        .clone()
        .unwrap_or_else(|| "All events".to_owned());
    let custom_name = input.custom_name.clone().or_else(|| {
        input
            .name
            .clone()
            .filter(|name| Some(name) != input.event.as_ref())
    });
    Ok(Series {
        event: input.event,
        label,
        custom_name,
        math,
        math_property,
        group,
        properties: input.properties,
    })
}

fn parse_breakdowns(filter: Option<&BreakdownFilter>) -> Result<Breakdowns, QueryError> {
    let mut breakdowns = Breakdowns {
        items: Vec::new(),
        multi: false,
        limit: DEFAULT_BREAKDOWN_LIMIT,
        hide_other: false,
    };
    let Some(filter) = filter else {
        return Ok(breakdowns);
    };
    breakdowns.limit = filter
        .breakdown_limit
        .unwrap_or(DEFAULT_BREAKDOWN_LIMIT)
        .max(1);
    breakdowns.hide_other = filter.breakdown_hide_other_aggregation == Some(true);
    let property_name = |value: &Value| match value {
        Value::String(name) => Ok(name.clone()),
        _ => Err(QueryError::new(
            "Breakdowns by cohort aren't supported yet.",
        )),
    };
    if let Some(items) = filter.breakdowns.as_ref().filter(|items| !items.is_empty()) {
        if items.len() > 3 {
            return Err(QueryError::new(
                "A query can break down by at most 3 properties.",
            ));
        }
        breakdowns.multi = true;
        for item in items {
            let kind = item.kind.clone().unwrap_or_else(|| "event".to_owned());
            breakdowns
                .items
                .push((kind, property_name(&item.property)?, item.group_type_index));
        }
    } else if let Some(breakdown) = filter.breakdown.as_ref().filter(|value| !value.is_null()) {
        let kind = filter
            .breakdown_type
            .clone()
            .unwrap_or_else(|| "event".to_owned());
        breakdowns.items.push((
            kind,
            property_name(breakdown)?,
            filter.breakdown_group_type_index,
        ));
    }
    for (kind, _, index) in &breakdowns.items {
        if kind == "group" && index.is_none() {
            return Err(QueryError::new(
                "A group breakdown needs a group type index.",
            ));
        }
        if !["event", "person", "group"].contains(&kind.as_str()) {
            return Err(QueryError::new(format!(
                "Breakdowns by {kind} aren't supported yet: use event, person or group properties."
            )));
        }
    }
    Ok(breakdowns)
}

/// One series' events: what they must match, the group joins that needs, and the breakdown columns.
struct Source {
    conditions: String,
    group_joins: String,
    columns: Vec<String>,
    /// A filter, breakdown or math property reads person properties (`p`).
    person: bool,
}

impl Source {
    /// `FROM … WHERE …`; each event's person is joined when `persons` or a person property asks for it.
    fn from(&self, persons: bool) -> String {
        let mut joins = String::new();
        if persons || self.person {
            joins += " LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id \
                      AND d.distinct_id = e.distinct_id";
        }
        if self.person {
            joins += " LEFT JOIN people p ON p.id = d.person_id";
        }
        format!(
            "FROM events e{joins}{} WHERE {}",
            self.group_joins, self.conditions
        )
    }

    /// `FROM` the distinct `(keys…, distinct ID)` of the events, each joined to its person once, and the keys
    /// as read from it; count persons with [`PAIR_ACTOR`]. Only without person properties.
    fn pairs(&self, keys: &[String]) -> (String, Vec<String>) {
        let mut inner: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(at, key)| format!("{key} AS k{at}"))
            .collect();
        inner.push("e.distinct_id AS distinct_id".to_owned());
        let from = format!(
            "FROM (SELECT DISTINCT {} {}) x \
             LEFT JOIN person_distinct_ids d ON d.project_id = ?1 AND d.distinct_id = x.distinct_id",
            inner.join(", "),
            self.from(false)
        );
        (from, (0..keys.len()).map(|at| format!("x.k{at}")).collect())
    }
}

/// One series' events over `[lower, upper]` milliseconds, with the breakdown columns' SQL.
fn source(
    sql: &mut Sql,
    query: &TrendsQuery,
    series: &Series,
    breakdowns: &Breakdowns,
    (lower, upper): (i64, i64),
) -> Result<Source, QueryError> {
    let mut conditions = vec![
        "e.project_id = ?1".to_owned(),
        format!("e.timestamp_ms >= {}", sql.binds.int(lower)),
        format!("e.timestamp_ms <= {}", sql.binds.int(upper)),
    ];
    if let Some(event) = &series.event {
        conditions.push(format!("e.event = {}", sql.binds.text(event)));
    }
    // Group maths leave out events without a group of that type.
    if series.group.is_some() {
        conditions.push(format!("NULLIF({}, '') IS NOT NULL", series.actor()));
    }
    for filters in [query.properties.as_ref(), series.properties.as_ref()]
        .into_iter()
        .flatten()
    {
        if let Some(condition) = sql.condition(filters)? {
            conditions.push(format!("({condition})"));
        }
    }
    let columns = breakdowns
        .items
        .iter()
        .map(
            |(kind, key, index)| match index.filter(|_| kind == "group") {
                Some(index) => sql.group_property(index, key),
                None => sql.property(kind, key),
            },
        )
        .map(|property| property.map(|property| property.breakdown()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Source {
        conditions: conditions.join(" AND "),
        group_joins: sql.group_joins("e"),
        columns,
        person: sql.person,
    })
}

type Key = Option<Vec<String>>;

/// Values per breakdown key: one per bucket, or one total.
type Values = BTreeMap<Vec<String>, Vec<f64>>;

fn aggregate_sql(sql: &mut Sql, series: &Series) -> Result<String, QueryError> {
    let value = match &series.math_property {
        Some((kind, key)) => Some(sql.property(kind, key)?.number()),
        None => None,
    };
    let value = value.unwrap_or_default();
    Ok(match series.math {
        Math::Total => "count(*)".to_owned(),
        Math::Dau | Math::WeeklyActive | Math::MonthlyActive | Math::UniqueGroup => {
            format!("count(DISTINCT {})", series.actor())
        }
        Math::UniqueSession => {
            "count(DISTINCT json_extract(e.properties, '$.\"$session_id\"'))".to_owned()
        }
        Math::Sum => format!("COALESCE(sum({value}), 0)"),
        Math::Avg => format!("COALESCE(avg({value}), 0)"),
        Math::Min => format!("COALESCE(min({value}), 0)"),
        Math::Max => format!("COALESCE(max({value}), 0)"),
        Math::Quantile(_) => value,
    })
}

async fn series_values(
    db: &toasty::Db,
    project: uuid::Uuid,
    query: &TrendsQuery,
    series: &Series,
    breakdowns: &Breakdowns,
    range: &Range,
    buckets: &[ZonedDateTime],
) -> Result<Values, Failure> {
    let index: HashMap<i64, usize> = buckets
        .iter()
        .enumerate()
        .map(|(index, bucket)| (bucket.timestamp().as_millisecond(), index))
        .collect();
    let (lower, upper) = range.millis();
    let math = active_math(series.math, range.interval);
    let mut values = Values::new();
    let mut sql = Sql::new(project);

    if let Some(days) = math.window_days() {
        // Per bucket start t: distinct actors active in (t - window, t], by day (hour, minute).
        let window = days * DAY_MS;
        let truncate = match range.interval {
            Interval::Minute | Interval::Hour => bucket_sql(range.interval),
            _ => bucket_sql(Interval::Day),
        };
        let source = source(&mut sql, query, series, breakdowns, (lower - window, upper))?;
        let day = format!("CAST({truncate} AS INTEGER)");
        let statement = if series.counts_persons() && !source.person {
            let (from, keys) = source.pairs(&[[day].as_slice(), &source.columns].concat());
            let select = select_list(&[keys[0].clone(), PAIR_ACTOR.to_owned()], &keys[1..]);
            format!("SELECT DISTINCT {select} {from}")
        } else {
            let select = select_list(&[day, series.actor()], &source.columns);
            format!(
                "SELECT DISTINCT {select} {}",
                source.from(series.counts_persons())
            )
        };
        let columns = source.columns;
        let types = types(&[Type::I64, Type::String], columns.len());
        let rows = sql.binds.query(db, &statement, &types).await?;
        let mut seen: HashMap<Vec<String>, Vec<(i64, String)>> = HashMap::new();
        for row in &rows {
            seen.entry(key_of(row, 2, columns.len()))
                .or_default()
                .push((row.int(0), row.text(1)));
        }
        for (key, active) in seen {
            let data = buckets
                .iter()
                .map(|bucket| {
                    let end = bucket.timestamp().as_millisecond();
                    active
                        .iter()
                        .filter(|(at, _)| *at > end - window && *at <= end)
                        .map(|(_, actor)| actor.as_str())
                        .collect::<HashSet<_>>()
                        .len() as f64
                })
                .collect();
            values.insert(key, data);
        }
        drop_empty(&mut values);
        return finish(values, breakdowns, buckets.len());
    }

    let bucket = format!("CAST({} AS INTEGER)", bucket_sql(range.interval));
    let aggregate = aggregate_sql(&mut sql, series)?;
    let source = source(&mut sql, query, series, breakdowns, (lower, upper))?;
    let from = source.from(series.counts_persons());
    let columns = &source.columns;
    if let Math::Quantile(q) = math {
        let select = select_list(&[bucket, format!("CAST({aggregate} AS REAL)")], columns);
        let statement = format!("SELECT {select} {from} AND {aggregate} IS NOT NULL");
        let rows = sql
            .binds
            .query(
                db,
                &statement,
                &types(&[Type::I64, Type::F64], columns.len()),
            )
            .await?;
        let mut samples: HashMap<Vec<String>, Vec<Vec<f64>>> = HashMap::new();
        for row in &rows {
            let Some(&at) = index.get(&row.int(0)) else {
                continue;
            };
            let per_bucket = samples
                .entry(key_of(row, 2, columns.len()))
                .or_insert_with(|| vec![Vec::new(); buckets.len()]);
            per_bucket[at].extend(row.float(1));
        }
        for (key, per_bucket) in samples {
            values.insert(
                key,
                per_bucket
                    .into_iter()
                    .map(|samples| quantile(samples, q))
                    .collect(),
            );
        }
        return finish(values, breakdowns, buckets.len());
    }

    let group: Vec<String> = std::iter::once(1)
        .chain(3..3 + columns.len())
        .map(|n| n.to_string())
        .collect();
    let statement = if series.counts_persons() && !source.person {
        let (from, keys) = source.pairs(&[[bucket].as_slice(), columns].concat());
        let count = format!("CAST(count(DISTINCT {PAIR_ACTOR}) AS REAL)");
        let select = select_list(&[keys[0].clone(), count], &keys[1..]);
        format!("SELECT {select} {from} GROUP BY {}", group.join(", "))
    } else {
        let select = select_list(&[bucket, format!("CAST({aggregate} AS REAL)")], columns);
        format!("SELECT {select} {from} GROUP BY {}", group.join(", "))
    };
    let rows = sql
        .binds
        .query(
            db,
            &statement,
            &types(&[Type::I64, Type::F64], columns.len()),
        )
        .await?;
    for row in &rows {
        let Some(&at) = index.get(&row.int(0)) else {
            continue;
        };
        let data = values
            .entry(key_of(row, 2, columns.len()))
            .or_insert_with(|| vec![0.0; buckets.len()]);
        data[at] += row.float(1).unwrap_or(0.0);
    }
    finish(values, breakdowns, buckets.len())
}

/// Weekly and monthly actives over buckets at least that long are plain unique users.
fn active_math(math: Math, interval: Interval) -> Math {
    match (math, interval) {
        (Math::WeeklyActive, Interval::Week | Interval::Month) => Math::Dau,
        (Math::MonthlyActive, Interval::Month) => Math::Dau,
        _ => math,
    }
}

async fn totals(
    db: &toasty::Db,
    project: uuid::Uuid,
    query: &TrendsQuery,
    series: &Series,
    breakdowns: &Breakdowns,
    range: &Range,
) -> Result<Values, Failure> {
    let (mut lower, upper) = range.millis();
    if let Some(days) = series.math.window_days() {
        // PostHog counts weekly and monthly actives over the window ending at `date_to`.
        lower = upper - days * DAY_MS;
    }
    let mut sql = Sql::new(project);
    let aggregate = aggregate_sql(&mut sql, series)?;
    let source = source(&mut sql, query, series, breakdowns, (lower, upper))?;
    let from = source.from(series.counts_persons());
    let columns = &source.columns;
    let mut values = Values::new();
    if let Math::Quantile(q) = series.math {
        let select = select_list(&[format!("CAST({aggregate} AS REAL)")], columns);
        let statement = format!("SELECT {select} {from} AND {aggregate} IS NOT NULL");
        let rows = sql
            .binds
            .query(db, &statement, &types(&[Type::F64], columns.len()))
            .await?;
        let mut samples: HashMap<Vec<String>, Vec<f64>> = HashMap::new();
        for row in &rows {
            samples
                .entry(key_of(row, 1, columns.len()))
                .or_default()
                .extend(row.float(0));
        }
        for (key, samples) in samples {
            values.insert(key, vec![quantile(samples, q)]);
        }
        return finish(values, breakdowns, 1);
    }
    let mut statement = if series.counts_persons() && !source.person {
        let (from, keys) = source.pairs(columns);
        let select = select_list(
            &[format!("CAST(count(DISTINCT {PAIR_ACTOR}) AS REAL)")],
            &keys,
        );
        format!("SELECT {select} {from}")
    } else {
        let select = select_list(&[format!("CAST({aggregate} AS REAL)")], columns);
        format!("SELECT {select} {from}")
    };
    if !columns.is_empty() {
        let group: Vec<String> = (2..=columns.len() + 1).map(|n| n.to_string()).collect();
        statement += &format!(" GROUP BY {}", group.join(", "));
    }
    let rows = sql
        .binds
        .query(db, &statement, &types(&[Type::F64], columns.len()))
        .await?;
    for row in &rows {
        values.insert(
            key_of(row, 1, columns.len()),
            vec![row.float(0).unwrap_or(0.0)],
        );
    }
    finish(values, breakdowns, 1)
}

/// Without a breakdown there is always exactly one row, zeros included.
fn finish(mut values: Values, breakdowns: &Breakdowns, width: usize) -> Result<Values, Failure> {
    if breakdowns.items.is_empty() {
        let data = values
            .remove(&Vec::new())
            .unwrap_or_else(|| vec![0.0; width]);
        values.clear();
        values.insert(Vec::new(), data);
    } else {
        drop_empty(&mut values);
    }
    Ok(values)
}

/// A breakdown value gets a row only when it had matching events.
fn drop_empty(values: &mut Values) {
    values.retain(|key, data| key.is_empty() || data.iter().any(|value| *value != 0.0));
}

/// Orders breakdown values as PostHog does (real values by total, then none, then Other), keeping
/// `limit` of them and merging the rest into one Other row. Returns the rows and whether Other exists.
fn rank(values: &mut Values, breakdowns: &Breakdowns, math: Math) -> (Vec<(Key, Vec<f64>)>, bool) {
    if breakdowns.items.is_empty() {
        let data = values.remove(&Vec::new()).unwrap_or_default();
        return (vec![(None, data)], false);
    }
    let mut entries: Vec<(Vec<String>, Vec<f64>)> = std::mem::take(values).into_iter().collect();
    let class = |key: &[String]| u8::from(key.iter().any(|part| part == NULL_VALUE));
    entries.sort_by(|(a_key, a), (b_key, b)| {
        let (a_total, b_total): (f64, f64) = (a.iter().sum(), b.iter().sum());
        class(a_key)
            .cmp(&class(b_key))
            .then(b_total.total_cmp(&a_total))
            .then(a_key.cmp(b_key))
    });
    let rest = if entries.len() > breakdowns.limit {
        entries.split_off(breakdowns.limit)
    } else {
        Vec::new()
    };
    let mut rows: Vec<(Key, Vec<f64>)> = entries
        .into_iter()
        .map(|(key, data)| (Some(key), data))
        .collect();
    let has_other = !rest.is_empty();
    if has_other && !breakdowns.hide_other {
        let width = rest[0].1.len();
        let data = (0..width)
            .map(|at| {
                let column = rest.iter().map(|(_, data)| data[at]);
                match math {
                    Math::Min => column.fold(f64::INFINITY, f64::min),
                    Math::Max => column.fold(f64::NEG_INFINITY, f64::max),
                    Math::Avg | Math::Quantile(_) => column.sum::<f64>() / rest.len() as f64,
                    _ => column.sum(),
                }
            })
            .collect();
        rows.push((
            Some(vec![OTHER_VALUE.to_owned(); breakdowns.items.len()]),
            data,
        ));
    }
    (rows, has_other)
}

fn select_list(first: &[String], columns: &[String]) -> String {
    first
        .iter()
        .cloned()
        .chain(columns.iter().cloned())
        .collect::<Vec<_>>()
        .join(", ")
}

fn types(first: &[Type], breakdowns: usize) -> Vec<Type> {
    first
        .iter()
        .cloned()
        .chain(std::iter::repeat_n(Type::String, breakdowns))
        .collect()
}

fn key_of(row: &Row, start: usize, count: usize) -> Vec<String> {
    (start..start + count)
        .map(|index| row.text(index))
        .collect()
}

/// Linear interpolation between the closest ranks; 0 without samples.
pub(super) fn quantile(mut samples: Vec<f64>, q: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(f64::total_cmp);
    let position = q * (samples.len() - 1) as f64;
    let (below, above) = (position.floor() as usize, position.ceil() as usize);
    samples[below] + (samples[above] - samples[below]) * (position - below as f64)
}

/// `floor(avg(data[i-n+1..=i]))`, PostHog's `smoothingIntervals`.
fn smooth(data: &[f64], intervals: usize) -> Vec<f64> {
    (0..data.len())
        .map(|at| {
            let window = &data[at.saturating_sub(intervals - 1)..=at];
            (window.iter().sum::<f64>() / window.len() as f64).floor()
        })
        .collect()
}

/// Counts as JSON integers, property maths as floats.
fn number(value: f64, math: Math) -> Value {
    if math.is_count() && value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// The first time any of `events` happened (`None` means any event), for `date_from: "all"`.
pub(super) async fn earliest(
    db: &toasty::Db,
    project: uuid::Uuid,
    events: &[Option<String>],
) -> Result<Option<ZonedDateTime>, Failure> {
    let mut sql = Sql::new(project);
    let mut statement = format!(
        "SELECT CAST(min(e.timestamp_ms) AS INTEGER) FROM events e WHERE e.project_id = ?1 AND e.timestamp_ms >= {}",
        sql.binds.int(EARLIEST_MS)
    );
    if events.iter().all(Option::is_some) {
        let names: Vec<String> = events
            .iter()
            .flatten()
            .map(|event| sql.binds.text(event))
            .collect();
        statement += &format!(" AND e.event IN ({})", names.join(", "));
    }
    let rows = sql.binds.query(db, &statement, &[Type::I64]).await?;
    let first = rows.first().map(|row| row.int(0)).filter(|ms| *ms > 0);
    Ok(first.and_then(|ms| {
        jiff::Timestamp::from_millisecond(ms)
            .ok()
            .map(|timestamp| timestamp.to_zoned_datetime(jiff::tz::TimeZone::UTC))
    }))
}
