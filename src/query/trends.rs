//! `TrendsQuery` over Turso, answering as PostHog's trends runner does (docs/compat/query.md).

use std::collections::{BTreeMap, HashMap};

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range, bucket_sql};
use super::filters::{ACTOR, NULL_VALUE, OTHER_VALUE, Sql, group_key, number_of_json, read_once};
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
        let mut quantile_values: HashMap<usize, Values> = HashMap::new();
        for group in quantile_groups(&series) {
            let members: Vec<&Series> = group.iter().map(|&at| &series[at]).collect();
            let width = (!total_value).then_some(buckets.as_slice());
            let answers =
                quantiles(db, project, query, &members, &breakdowns, period, width).await?;
            quantile_values.extend(group.into_iter().zip(answers));
        }
        for (order, one) in series.iter().enumerate() {
            let mut values = if let Some(values) = quantile_values.remove(&order) {
                values
            } else if total_value {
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
        let columns = source.columns.len();
        let named = |first: [String; 2], keys: &[String]| -> String {
            let keys = keys
                .iter()
                .enumerate()
                .map(|(at, key)| format!("{key} AS k{at}"));
            let [day, actor] = first;
            [format!("{day} AS a"), format!("{actor} AS who")]
                .into_iter()
                .chain(keys)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let active = if series.counts_persons() && !source.person {
            let (from, keys) = source.pairs(&[[day].as_slice(), &source.columns].concat());
            let select = named([keys[0].clone(), PAIR_ACTOR.to_owned()], &keys[1..]);
            format!("SELECT DISTINCT {select} {from}")
        } else {
            let select = named([day, series.actor()], &source.columns);
            format!(
                "SELECT DISTINCT {select} {}",
                source.from(series.counts_persons())
            )
        };
        let keys: Vec<String> = (0..columns).map(|at| format!("k{at}")).collect();
        let partition = std::iter::once("who".to_owned())
            .chain(keys.iter().cloned())
            .collect::<Vec<_>>()
            .join(", ");
        let read_keys: String = keys
            .iter()
            .map(|key| format!(", CAST(y.{key} AS TEXT)"))
            .collect();
        let group_keys: String = (4..4 + columns).map(|at| format!(", {at}")).collect();
        let window_bind = sql.binds.int(window);
        // Each active day a covers buckets [a, a + window), cut where the actor's next active day begins.
        let statement = format!(
            "SELECT CAST(y.a AS INTEGER), CAST(CASE WHEN y.n IS NOT NULL AND y.n < y.a + {window_bind} \
             THEN y.n ELSE y.a + {window_bind} END AS INTEGER), CAST(count(*) AS INTEGER){read_keys} \
             FROM (SELECT t.*, lead(t.a) OVER (PARTITION BY {partition} ORDER BY t.a) AS n FROM ({active}) t) y \
             GROUP BY 1, 2{group_keys}"
        );
        let rows = sql
            .binds
            .query(
                db,
                &statement,
                &types(&[Type::I64, Type::I64, Type::I64], columns),
            )
            .await?;
        let starts: Vec<i64> = buckets
            .iter()
            .map(|bucket| bucket.timestamp().as_millisecond())
            .collect();
        let mut changes: HashMap<Vec<String>, Vec<i64>> = HashMap::new();
        for row in &rows {
            let (first, end) = (
                starts.partition_point(|start| *start < row.int(0)),
                starts.partition_point(|start| *start < row.int(1)),
            );
            if first < end {
                let change = changes
                    .entry(key_of(row, 3, columns))
                    .or_insert_with(|| vec![0; starts.len() + 1]);
                change[first] += row.int(2);
                change[end] -= row.int(2);
            }
        }
        for (key, change) in changes {
            let data = change[..starts.len()]
                .iter()
                .scan(0, |active, change| {
                    *active += change;
                    Some(*active as f64)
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

/// The quantile series, grouped when they read the same events: event, filters, math property kind and group.
fn quantile_groups(series: &[Series]) -> Vec<Vec<usize>> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (at, one) in series.iter().enumerate() {
        if !matches!(one.math, Math::Quantile(_)) {
            continue;
        }
        let kind = one.math_property.as_ref().map(|(kind, _)| kind);
        let reads = json!([one.event, one.properties, kind, one.group]).to_string();
        match groups.iter_mut().find(|(other, _)| *other == reads) {
            Some((_, members)) => members.push(at),
            None => groups.push((reads, vec![at])),
        }
    }
    groups.into_iter().map(|(_, members)| members).collect()
}

/// Values of quantile series that read the same events, from one statement: per bucket, or one total
/// without `buckets`. Each series' samples are its own non-NULL values.
async fn quantiles(
    db: &toasty::Db,
    project: uuid::Uuid,
    query: &TrendsQuery,
    group: &[&Series],
    breakdowns: &Breakdowns,
    range: &Range,
    buckets: Option<&[ZonedDateTime]>,
) -> Result<Vec<Values>, Failure> {
    let mut sql = Sql::new(project);
    let mut properties = Vec::new();
    for series in group {
        let Some((kind, key)) = &series.math_property else {
            return Err(QueryError::new("A quantile needs a property.").into());
        };
        properties.push(sql.property(kind, key)?);
    }
    let read = read_once(&properties.iter().collect::<Vec<_>>());
    let source = source(&mut sql, query, group[0], breakdowns, range.millis())?;
    let columns = &source.columns;
    let mut inner = read.inner;
    let mut middle = Vec::new();
    let mut values = Vec::new();
    for (at, (value, json)) in read.outer.iter().enumerate() {
        middle.push(format!("{value} AS j{at}"));
        values.push(if *json {
            number_of_json(&format!("t.j{at}"))
        } else {
            format!("t.j{at}")
        });
    }
    if buckets.is_some() {
        inner.push(format!("{} AS b", bucket_sql(range.interval)));
        middle.push("u.b AS b".to_owned());
    }
    for (at, column) in columns.iter().enumerate() {
        inner.push(format!("{column} AS k{at}"));
        middle.push(format!("u.k{at} AS k{at}"));
    }
    let mut first: Vec<String> = buckets
        .map(|_| "CAST(t.b AS INTEGER)".to_owned())
        .into_iter()
        .collect();
    first.extend(values.iter().map(|value| format!("CAST({value} AS REAL)")));
    let keys: Vec<String> = (0..columns.len()).map(|at| format!("t.k{at}")).collect();
    let any = values
        .iter()
        .map(|value| format!("{value} IS NOT NULL"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let statement = format!(
        "SELECT {} FROM (SELECT {} FROM (SELECT {} {}) u) t WHERE {any}",
        select_list(&first, &keys),
        middle.join(", "),
        inner.join(", "),
        source.from(false)
    );
    let offset = usize::from(buckets.is_some());
    let mut kinds = vec![Type::I64; offset];
    kinds.extend(std::iter::repeat_n(Type::F64, group.len()));
    let rows = sql
        .binds
        .query(db, &statement, &types(&kinds, columns.len()))
        .await?;
    let index: HashMap<i64, usize> = buckets
        .unwrap_or_default()
        .iter()
        .enumerate()
        .map(|(index, bucket)| (bucket.timestamp().as_millisecond(), index))
        .collect();
    let width = buckets.map_or(1, <[ZonedDateTime]>::len);
    let mut samples: Vec<HashMap<Vec<String>, Vec<Vec<f64>>>> = vec![HashMap::new(); group.len()];
    for row in &rows {
        let at = match buckets {
            Some(_) => match index.get(&row.int(0)) {
                Some(&at) => at,
                None => continue,
            },
            None => 0,
        };
        let key = key_of(row, offset + group.len(), columns.len());
        for (column, samples) in samples.iter_mut().enumerate() {
            if let Some(value) = row.float(offset + column) {
                samples
                    .entry(key.clone())
                    .or_insert_with(|| vec![Vec::new(); width])[at]
                    .push(value);
            }
        }
    }
    group
        .iter()
        .zip(samples)
        .map(|(series, samples)| {
            let q = match series.math {
                Math::Quantile(q) => q,
                _ => 0.5,
            };
            let values = samples
                .into_iter()
                .map(|(key, per_bucket)| {
                    let data = per_bucket
                        .into_iter()
                        .map(|samples| quantile(samples, q))
                        .collect();
                    (key, data)
                })
                .collect();
            finish(values, breakdowns, width)
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intake::writer::{EventWriter, NewEvent};

    /// 2026-01-01T00:00:00Z.
    const T0: i64 = 1_767_225_600_000;
    const HOUR: i64 = 3_600_000;

    /// Weekly and monthly actives match the rule they replace: per bucket start t, the actors with an event in
    /// (t - window, t], by day, hour or minute, with persons merged or groups counted, per breakdown value and period.
    #[tokio::test]
    async fn active_users_count_each_window_as_before() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let mut seed: u64 = 7;
        let mut next = |below: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % below
        };
        let actor = |id: &str| match id.strip_prefix("anon-") {
            Some(n) if n.parse::<u32>().unwrap() < 3 => format!("user-{n}"),
            _ => id.to_owned(),
        };
        let browsers = [Some("Chrome"), Some("Safari"), None];
        let groups = [Some("g0"), Some("g1"), Some("g2"), None];
        // (distinct ID, browser, `$group_0`, ms)
        let mut views: Vec<(String, Option<&str>, Option<&str>, i64)> = Vec::new();
        for _ in 0..400 {
            let id = if next(3) == 0 {
                format!("anon-{}", next(5))
            } else {
                format!("user-{}", next(10))
            };
            let at = T0 + (next(45 * 24) as i64 - 35 * 24) * HOUR + next(HOUR as u64) as i64;
            let (browser, group) = (browsers[next(3) as usize], groups[next(4) as usize]);
            views.push((id, browser, group, at));
        }
        let mut sent: Vec<(String, String, Value, i64)> = views
            .iter()
            .map(|(id, browser, group, at)| {
                let mut properties = json!({});
                if let Some(browser) = browser {
                    properties["$browser"] = json!(browser);
                }
                if let Some(group) = group {
                    properties["$group_0"] = json!(group);
                }
                ("$pageview".to_owned(), id.clone(), properties, *at)
            })
            .collect();
        for n in 0..3 {
            sent.push((
                "$identify".to_owned(),
                format!("user-{n}"),
                json!({ "$anon_distinct_id": format!("anon-{n}") }),
                T0 - 40 * 24 * HOUR,
            ));
        }
        let (writer, task) = EventWriter::start(db.clone(), 10_000);
        let batch = sent
            .into_iter()
            .map(|(event, distinct_id, properties, at)| {
                let mut properties = properties.as_object().cloned().unwrap_or_default();
                let person = crate::persons::prepare(&event, &mut properties);
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: project,
                    event,
                    distinct_id,
                    timestamp_ms: at,
                    received_at_ms: at,
                    properties: Value::Object(properties).to_string(),
                    ip: None,
                    person,
                    exception: None,
                }
            })
            .collect();
        writer.try_send_all(batch).unwrap();
        drop(writer);
        task.await.unwrap();

        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let (day, minute) = (
            ("2026-01-01", "2026-01-10"),
            ("2026-01-05T10:00:00Z", "2026-01-05T10:30:00Z"),
        );
        let cases = [
            ("weekly_active", 7, "day", day, None, false),
            ("monthly_active", 30, "day", day, None, false),
            (
                "weekly_active",
                7,
                "hour",
                ("2026-01-05", "2026-01-05"),
                None,
                false,
            ),
            ("weekly_active", 7, "day", day, Some(0), true),
            ("monthly_active", 30, "minute", minute, Some(0), false),
            ("weekly_active", 7, "minute", minute, None, true),
        ];
        for (math, days, interval, (from, to), group, compare) in cases {
            for breakdown in [false, true] {
                let case = format!(
                    "{math} {interval} group {group:?} compare {compare} breakdown {breakdown}"
                );
                let mut query = json!({
                    "kind": "TrendsQuery",
                    "series": [{ "kind": "EventsNode", "event": "$pageview", "math": math,
                                 "math_group_type_index": group }],
                    "dateRange": { "date_from": from, "date_to": to },
                    "interval": interval,
                });
                if breakdown {
                    query["breakdownFilter"] = json!({ "breakdown": "$browser" });
                }
                if compare {
                    query["compareFilter"] = json!({ "compare": true });
                }
                let query: TrendsQuery = serde_json::from_value(query).unwrap();
                let Ok(answer) = run(&db, project, &query, &now).await else {
                    panic!("{case}");
                };
                // Per (period, breakdown value): the data, and per period its buckets' starts.
                let mut got: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
                let mut periods: BTreeMap<String, Vec<i64>> = BTreeMap::new();
                for row in answer.results.as_array().unwrap() {
                    let period = row["compare_label"]
                        .as_str()
                        .unwrap_or("current")
                        .to_owned();
                    let key = row["breakdown_value"].as_str().unwrap_or("").to_owned();
                    let data = row["data"].as_array().unwrap().iter();
                    got.insert(
                        (period.clone(), key),
                        data.map(|value| value.as_f64().unwrap()).collect(),
                    );
                    let starts = row["days"].as_array().unwrap().iter().map(|day| {
                        let day = day.as_str().unwrap();
                        match day.split_once(' ') {
                            Some((date, time)) => format!("{date}T{time}Z"),
                            None => format!("{day}T00:00:00Z"),
                        }
                        .parse::<jiff::Timestamp>()
                        .unwrap()
                        .as_millisecond()
                    });
                    periods.insert(period, starts.collect());
                }

                let unit = match interval {
                    "minute" => 60_000,
                    "hour" => HOUR,
                    _ => DAY_MS,
                };
                let key_of = |browser: &Option<&str>| {
                    if breakdown {
                        browser.unwrap_or(NULL_VALUE)
                    } else {
                        ""
                    }
                    .to_owned()
                };
                let mut expected: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
                for (period, starts) in &periods {
                    for (_, browser, _, _) in &views {
                        let key = key_of(browser);
                        let data = starts
                            .iter()
                            .map(|end| {
                                let active: std::collections::HashSet<String> = views
                                    .iter()
                                    .filter(|(_, other, _, _)| key_of(other) == key)
                                    .filter(|(_, _, _, at)| {
                                        let truncated = at.div_euclid(unit) * unit;
                                        truncated > end - days * DAY_MS && truncated <= *end
                                    })
                                    .filter_map(|(id, _, view_group, _)| match group {
                                        Some(_) => view_group.map(str::to_owned),
                                        None => Some(actor(id)),
                                    })
                                    .collect();
                                active.len() as f64
                            })
                            .collect();
                        expected.insert((period.clone(), key), data);
                    }
                }
                expected.retain(|_, data: &mut Vec<f64>| data.iter().any(|value| *value > 0.0));
                assert_eq!(periods.len(), if compare { 2 } else { 1 }, "{case}");
                assert_eq!(got, expected, "{case}");
            }
        }
    }

    /// Quantiles of person properties read together, through one parse of each person's properties, give what
    /// each gives alone, per day and as one total.
    #[tokio::test]
    async fn quantiles_of_person_properties_read_together_as_alone() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        // (distinct ID, `$set`, views)
        let people = [
            ("ann", json!({ "age": 20, "height": 150 }), 1),
            ("bob", json!({ "age": "30", "height": 171.5 }), 3),
            ("cy", json!({ "age": 40 }), 2),
            ("dee", json!({ "height": true }), 1),
        ];
        let mut sent = Vec::new();
        for (distinct_id, set, count) in &people {
            sent.push(("$set", *distinct_id, json!({ "$set": set }), 0));
            sent.extend((0..*count).map(|n| ("$pageview", *distinct_id, json!({}), n * 24 * HOUR)));
        }
        sent.push((
            "$pageview",
            "anon",
            json!({ "$process_person_profile": false }),
            0,
        ));
        let (writer, task) = EventWriter::start(db.clone(), 1_000);
        let batch = sent
            .into_iter()
            .map(|(event, distinct_id, properties, after)| {
                let mut properties = properties.as_object().cloned().unwrap_or_default();
                let person = crate::persons::prepare(event, &mut properties);
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: project,
                    event: event.to_owned(),
                    distinct_id: distinct_id.to_owned(),
                    timestamp_ms: T0 + HOUR + after,
                    received_at_ms: T0,
                    properties: Value::Object(properties).to_string(),
                    ip: None,
                    person,
                    exception: None,
                }
            })
            .collect();
        writer.try_send_all(batch).unwrap();
        drop(writer);
        task.await.unwrap();

        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let series = |math: &str, key: &str| {
            json!({ "kind": "EventsNode", "event": "$pageview", "math": math, "math_property": key,
                    "math_property_type": "person_properties" })
        };
        let all = [
            series("median", "age"),
            series("p90", "height"),
            series("p99", "age"),
        ];
        let answers = |series: Vec<Value>, total: bool| {
            let mut query = json!({
                "kind": "TrendsQuery",
                "series": series,
                "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-04" },
                "interval": "day",
            });
            if total {
                query["trendsFilter"] = json!({ "display": "BoldNumber" });
            }
            let query: TrendsQuery = serde_json::from_value(query).unwrap();
            let (db, now) = (db.clone(), now.clone());
            async move {
                let Ok(answer) = run(&db, project, &query, &now).await else {
                    panic!("{series:?}");
                };
                let figure = if total { "aggregated_value" } else { "data" };
                let rows = answer.results.as_array().unwrap().iter();
                rows.map(|row| row[figure].clone()).collect::<Vec<Value>>()
            }
        };
        for total in [false, true] {
            let together = answers(all.to_vec(), total).await;
            let mut alone = Vec::new();
            for one in &all {
                alone.extend(answers(vec![one.clone()], total).await);
            }
            assert_eq!(together, alone, "total {total}");
        }
        // Ages 20, 30, 30, 30, 40, 40; heights 150, 171.5, 171.5, 171.5.
        let totals = answers(all[..2].to_vec(), true).await;
        assert_eq!(totals, [json!(30.0), json!(171.5)]);
    }
}
