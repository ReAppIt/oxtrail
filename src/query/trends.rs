//! `TrendsQuery` over Turso, answering as PostHog's trends runner does (docs/compat/query.md).

use std::collections::{BTreeMap, HashMap};

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range, bucket_sql};
use super::filters::{ACTOR, NULL_VALUE, OTHER_VALUE, Sql, group_key, number_of_json, read_once};
use super::web::view_column;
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

/// Runs `query`; counts of `$pageview` and `$screen` read `web_views` unless `web`'s fill is adding views.
pub async fn run(
    db: &toasty::Db,
    web: &crate::web::Fill,
    project: uuid::Uuid,
    query: &TrendsQuery,
    now: &ZonedDateTime,
) -> Result<Answer, Failure> {
    let reader = Reader { db, project, web };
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
                totals(&reader, query, one, &breakdowns, period).await?
            } else {
                series_values(&reader, query, one, &breakdowns, period, &buckets).await?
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

/// Where a trends query reads: the database, the project, and the fill that says whether `web_views` holds every view.
struct Reader<'a> {
    db: &'a toasty::Db,
    project: uuid::Uuid,
    web: &'a crate::web::Fill,
}

impl Reader<'_> {
    /// `build`'s statement over `web_views` when [`views_statement`] gives one and no fill is adding views to it;
    /// otherwise over `events`.
    fn statement(
        &self,
        series: &Series,
        build: impl Fn(Table) -> Result<(Sql, String), QueryError>,
    ) -> Result<(Sql, String), QueryError> {
        let events = build(Table::Events)?;
        if self.web.rebuilding().is_none()
            && let Some(views) = views_statement(series, &events.1, build)
        {
            return Ok(views);
        }
        Ok(events)
    }
}

/// `build`'s statement over `web_views` when `series` reads only what it holds and `events`, its statement over
/// `events`, reads their JSON; one the event index answers alone is faster there.
fn views_statement(
    series: &Series,
    events: &str,
    build: impl Fn(Table) -> Result<(Sql, String), QueryError>,
) -> Option<(Sql, String)> {
    if !events.contains("e.properties") {
        return None;
    }
    let (sql, statement) = build(Table::views(series)?).ok()?;
    (!sql.events).then_some((sql, statement))
}

/// What a series' statement reads: `events`, or the `web_views` rows of its `$pageview`s or `$screen`s.
#[derive(Clone, Copy, PartialEq)]
enum Table {
    Events,
    Views { screen: bool },
}

impl Table {
    /// `web_views` can count the views of `series`, its users and its sessions; its filters and breakdowns decide.
    fn views(series: &Series) -> Option<Self> {
        let counts = matches!(
            series.math,
            Math::Total
                | Math::Dau
                | Math::WeeklyActive
                | Math::MonthlyActive
                | Math::UniqueSession
        );
        if !counts || series.group.is_some() {
            return None;
        }
        match series.event.as_deref()? {
            "$pageview" => Some(Self::Views { screen: false }),
            "$screen" => Some(Self::Views { screen: true }),
            _ => None,
        }
    }
}

/// Whether a `web_views` column answers a filter as the event's JSON does: it keeps reals to 15 digits, and its
/// `$pathname` holds `''` as not set.
fn stored_filter(key: &str, operator: &str, values: &[String]) -> bool {
    let empty = values.iter().any(String::is_empty);
    match operator {
        "gt" | "gte" | "lt" | "lte" => false,
        _ if key != "$pathname" => true,
        "is_set" | "is_not_set" => false,
        "exact" | "in" | "is_not" | "not_in" => !values.is_empty() && !empty,
        "regex" | "not_regex" => !values
            .iter()
            .any(|pattern| regex::Regex::new(pattern).is_ok_and(|regex| regex.is_match(""))),
        _ => !empty,
    }
}

/// One series' events: what they must match, the group joins that needs, and the breakdown columns.
struct Source {
    /// `events`, or `web_views`, whose rows have the event's `project_id`, `timestamp_ms` and `distinct_id`.
    table: &'static str,
    conditions: String,
    group_joins: String,
    columns: Vec<String>,
    /// A filter, breakdown or math property reads person properties (`p`).
    person: bool,
}

impl Source {
    /// `FROM … WHERE …`, the table read as `e`; each event's person is joined when `persons` or a person property
    /// asks for it.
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
            "FROM {} e{joins}{} WHERE {}",
            self.table, self.group_joins, self.conditions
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

/// One series' events in `table` over `[lower, upper]` milliseconds, with the breakdown columns' SQL. On
/// `web_views`, `sql.events` says that a filter or breakdown read a property only `events` holds.
fn source(
    sql: &mut Sql,
    query: &TrendsQuery,
    series: &Series,
    breakdowns: &Breakdowns,
    (lower, upper): (i64, i64),
    table: Table,
) -> Result<Source, QueryError> {
    let mut conditions = vec![
        "e.project_id = ?1".to_owned(),
        format!("e.timestamp_ms >= {}", sql.binds.int(lower)),
        format!("e.timestamp_ms <= {}", sql.binds.int(upper)),
    ];
    match table {
        Table::Events => {
            if let Some(event) = &series.event {
                conditions.push(format!("e.event = {}", sql.binds.text(event)));
            }
        }
        Table::Views { screen } => {
            sql.columns = Some(|key| view_column("e", key));
            sql.stored_filter = Some(stored_filter);
            conditions.push(format!("e.screen = {}", i64::from(screen)));
        }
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
        table: match table {
            Table::Events => "events",
            Table::Views { .. } => "web_views",
        },
        conditions: conditions.join(" AND "),
        group_joins: sql.group_joins("e"),
        columns,
        person: sql.person,
    })
}

type Key = Option<Vec<String>>;

/// Values per breakdown key: one per bucket, or one total.
type Values = BTreeMap<Vec<String>, Vec<f64>>;

fn aggregate_sql(sql: &mut Sql, series: &Series, table: Table) -> Result<String, QueryError> {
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
        Math::UniqueSession if table != Table::Events => "count(DISTINCT e.session_id)".to_owned(),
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

/// One series' statement over `table`: per bucket its aggregate (`bucket, value, keys…`), or for weekly and monthly
/// actives the actors per active day and the end of its reach (`day, end, actors, keys…`).
fn series_statement(
    project: uuid::Uuid,
    query: &TrendsQuery,
    series: &Series,
    breakdowns: &Breakdowns,
    range: &Range,
    table: Table,
) -> Result<(Sql, String), QueryError> {
    let (lower, upper) = range.millis();
    let mut sql = Sql::new(project);

    if let Some(days) = active_math(series.math, range.interval).window_days() {
        // Per bucket start t: distinct actors active in (t - window, t], by day (hour, minute).
        let window = days * DAY_MS;
        let truncate = match range.interval {
            Interval::Minute | Interval::Hour => bucket_sql(range.interval),
            _ => bucket_sql(Interval::Day),
        };
        let source = source(
            &mut sql,
            query,
            series,
            breakdowns,
            (lower - window, upper),
            table,
        )?;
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
        return Ok((sql, statement));
    }

    let bucket = format!("CAST({} AS INTEGER)", bucket_sql(range.interval));
    let aggregate = aggregate_sql(&mut sql, series, table)?;
    let source = source(&mut sql, query, series, breakdowns, (lower, upper), table)?;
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
    Ok((sql, statement))
}

async fn series_values(
    reader: &Reader<'_>,
    query: &TrendsQuery,
    series: &Series,
    breakdowns: &Breakdowns,
    range: &Range,
    buckets: &[ZonedDateTime],
) -> Result<Values, Failure> {
    let (sql, statement) = reader.statement(series, |table| {
        series_statement(reader.project, query, series, breakdowns, range, table)
    })?;
    let columns = breakdowns.items.len();
    let mut values = Values::new();

    if active_math(series.math, range.interval)
        .window_days()
        .is_some()
    {
        let rows = sql
            .binds
            .query(
                reader.db,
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

    let index: HashMap<i64, usize> = buckets
        .iter()
        .enumerate()
        .map(|(index, bucket)| (bucket.timestamp().as_millisecond(), index))
        .collect();
    let rows = sql
        .binds
        .query(
            reader.db,
            &statement,
            &types(&[Type::I64, Type::F64], columns),
        )
        .await?;
    for row in &rows {
        let Some(&at) = index.get(&row.int(0)) else {
            continue;
        };
        let data = values
            .entry(key_of(row, 2, columns))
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
    let source = source(
        &mut sql,
        query,
        group[0],
        breakdowns,
        range.millis(),
        Table::Events,
    )?;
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

/// One series' total over `table`: a row per breakdown value (`value, keys…`).
fn totals_statement(
    project: uuid::Uuid,
    query: &TrendsQuery,
    series: &Series,
    breakdowns: &Breakdowns,
    range: &Range,
    table: Table,
) -> Result<(Sql, String), QueryError> {
    let (mut lower, upper) = range.millis();
    if let Some(days) = series.math.window_days() {
        // PostHog counts weekly and monthly actives over the window ending at `date_to`.
        lower = upper - days * DAY_MS;
    }
    let mut sql = Sql::new(project);
    let aggregate = aggregate_sql(&mut sql, series, table)?;
    let source = source(&mut sql, query, series, breakdowns, (lower, upper), table)?;
    let from = source.from(series.counts_persons());
    let columns = &source.columns;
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
    Ok((sql, statement))
}

async fn totals(
    reader: &Reader<'_>,
    query: &TrendsQuery,
    series: &Series,
    breakdowns: &Breakdowns,
    range: &Range,
) -> Result<Values, Failure> {
    let (sql, statement) = reader.statement(series, |table| {
        totals_statement(reader.project, query, series, breakdowns, range, table)
    })?;
    let columns = breakdowns.items.len();
    let rows = sql
        .binds
        .query(reader.db, &statement, &types(&[Type::F64], columns))
        .await?;
    let mut values = Values::new();
    for row in &rows {
        values.insert(key_of(row, 1, columns), vec![row.float(0).unwrap_or(0.0)]);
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
    use crate::web::Fill;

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
                let Ok(answer) = run(&db, &Fill::default(), project, &query, &now).await else {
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
                let Ok(answer) = run(&db, &Fill::default(), project, &query, &now).await else {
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

    /// Stores `events` (name, distinct ID, properties, ms) through the writer, which adds their web rows.
    async fn store(
        db: &toasty::Db,
        project: uuid::Uuid,
        events: Vec<(String, String, Value, i64)>,
    ) {
        let (writer, task) = EventWriter::start(db.clone(), events.len().max(1));
        let batch = events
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
    }

    /// `query`'s results and extra fields, or its error, as JSON.
    async fn answer(db: &toasty::Db, fill: &Fill, project: uuid::Uuid, query: &Value) -> Value {
        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let parsed: TrendsQuery = serde_json::from_value(query.clone()).unwrap();
        match run(db, fill, project, &parsed, &now).await {
            Ok(answer) => json!({ "results": answer.results, "extra": answer.extra }),
            Err(Failure::Invalid(error)) => json!({ "invalid": error.0 }),
            Err(Failure::Database(error)) => json!({ "database": error.to_string() }),
            Err(Failure::Rebuilding(percent)) => json!({ "rebuilding": percent }),
        }
    }

    /// A fill that says stored views lack their rows, so every series reads `events`.
    fn behind() -> Fill {
        let fill = Fill::default();
        fill.fall_behind();
        fill
    }

    /// Whether some series of `query` reads `web_views` when no fill runs.
    fn routed(project: uuid::Uuid, query: &Value) -> bool {
        let query: TrendsQuery = serde_json::from_value(query.clone()).unwrap();
        let Ok(breakdowns) = parse_breakdowns(query.breakdown_filter.as_ref()) else {
            return false;
        };
        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let range = Range::new(&DateRangeInput::default(), Interval::Day, &now, None);
        query.series.iter().any(|series| {
            let Ok(series) = parse_series(series) else {
                return false;
            };
            let build =
                |table| series_statement(project, &query, &series, &breakdowns, &range, table);
            build(Table::Events)
                .is_ok_and(|(_, events)| views_statement(&series, &events, build).is_some())
        })
    }

    /// A seeded generator, so a failing case can be run again.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) % n as u64) as usize
        }

        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[self.below(items.len())]
        }
    }

    /// The event properties `web_views` has a column for.
    const VIEW_KEYS: [&str; 12] = [
        "$pathname",
        "$host",
        "$referring_domain",
        "utm_source",
        "utm_medium",
        "utm_campaign",
        "$browser",
        "$os",
        "$device_type",
        "$geoip_country_code",
        "$browser_language",
        "$screen_name",
    ];
    const COUNTS: [&str; 5] = [
        "total",
        "dau",
        "weekly_active",
        "monthly_active",
        "unique_session",
    ];

    /// Property values whose text a view must keep as the event's JSON reads it; `None` leaves the key out.
    fn mean_values() -> Vec<Option<Value>> {
        let mut values: Vec<Option<Value>> = [
            json!(null),
            json!(""),
            json!("Chrome"),
            json!("chrome"),
            json!("Safari 17"),
            json!("Mobile"),
            json!(12),
            json!(-7),
            json!(1.5),
            json!(0.1),
            json!(1e21),
            json!(-0.0),
            json!(5e-324),
            json!(12_345_678_901_234_567_890_u64),
            json!(true),
            json!(false),
            json!({ "a": [1, "é", null, 2.50], "b": {} }),
            json!([]),
            json!("日本語 ü"),
            json!("a\"b\\c\nd\u{1}"),
            json!("12"),
            json!(" 7.5 "),
            json!("null"),
            json!("true"),
            json!("/pricing"),
            json!("/blog/a?b#c"),
            json!(format!("/{}", "é".repeat(1_200))),
        ]
        .into_iter()
        .map(Some)
        .collect();
        values.push(None);
        values
    }

    /// Filters on `key`, every operator with values that match some events, none, `''` and lists.
    fn operations() -> Vec<(&'static str, Value)> {
        vec![
            ("exact", json!("Chrome")),
            ("exact", json!(["", "12"])),
            ("exact", Value::Null),
            ("is_not", json!("Chrome")),
            ("is_not", json!("")),
            ("in", json!(["true", "1.5"])),
            ("not_in", json!(["/pricing", "chrome"])),
            ("icontains", json!("CH")),
            ("icontains", json!("")),
            ("not_icontains", json!("é")),
            ("regex", json!("^/")),
            ("regex", json!("^$")),
            ("not_regex", json!("[0-9]")),
            ("starts_with", json!("/b")),
            ("ends_with", json!("e")),
            ("not_starts_with", json!("C")),
            ("not_ends_with", json!("")),
            ("gt", json!(1)),
            ("gte", json!("1.5")),
            ("lt", json!(0)),
            ("lte", json!(1e21)),
            ("is_set", Value::Null),
            ("is_not_set", Value::Null),
        ]
    }

    fn filter(key: &str, operator: &str, value: &Value) -> Value {
        let mut filter = json!({ "key": key, "operator": operator, "type": "event" });
        if !value.is_null() {
            filter["value"] = value.clone();
        }
        filter
    }

    /// A series that reads `web_views` answers as it does from `events`, value for value: over generated events with
    /// mean property values, merged persons, sessions with and without IDs and times at bucket edges, for every column
    /// key under every operator and as a breakdown, every math it reads there, and mixed queries.
    #[tokio::test]
    async fn series_answer_the_same_from_views_as_from_events() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let mut dice = Dice(11);
        let values = mean_values();
        let mut sessions: Vec<Option<Value>> =
            (1..=24).map(|n| Some(json!(format!("s{n}")))).collect();
        sessions.extend([
            Some(json!(7)),
            Some(json!(8.5)),
            Some(json!(true)),
            Some(json!({ "x": 1 })),
            Some(json!(null)),
            None,
            None,
        ]);
        let urls = [
            json!("https://shop.example/from-url?q=1#top"),
            json!("https://shop.example"),
            json!(""),
            json!(12),
        ];
        let ids = ["u0", "u1", "u2", "u3", "a0", "a1", "a2", "solo", "ghost"];
        let day = DAY_MS;
        let mut sent: Vec<(String, String, Value, i64)> = [
            (
                "$identify",
                "u0",
                json!({ "$anon_distinct_id": "a0", "$set": { "plan": "pro" } }),
            ),
            ("$identify", "u0", json!({ "$anon_distinct_id": "a1" })),
            (
                "$identify",
                "u1",
                json!({ "$anon_distinct_id": "a2", "$set": { "plan": "free" } }),
            ),
            ("$set", "u2", json!({ "$set": { "plan": 3 } })),
        ]
        .into_iter()
        .map(|(event, id, properties)| (event.to_owned(), id.to_owned(), properties, T0 - 90 * day))
        .collect();
        // Bucket and range edges: days, a Sunday, months, the queries' first and last milliseconds, minutes.
        let edges = [
            T0,
            T0 + day,
            T0 + 3 * day,
            T0 - 12 * day,
            T0 + 31 * day,
            T0 - 31 * day,
            T0 + 4 * day + 10 * HOUR,
            T0 + 4 * day + 10 * HOUR + 60_000,
            T0 + 4 * day + 10 * HOUR + 30 * 60_000,
        ];
        for _ in 0..700 {
            let event = match dice.below(10) {
                0..=6 => "$pageview",
                7 | 8 => "$screen",
                _ => "$autocapture",
            };
            let at = if dice.below(3) == 0 {
                dice.pick(&edges) + *dice.pick(&[-1, 0, 1])
            } else {
                T0 + (dice.below(85 * 24) as i64 - 50 * 24) * HOUR
                    + dice.below(HOUR as usize) as i64
            };
            let mut properties = Map::new();
            for key in VIEW_KEYS {
                if let Some(value) = dice.pick(&values) {
                    properties.insert(key.to_owned(), value.clone());
                }
            }
            if let Some(session) = dice.pick(&sessions) {
                properties.insert("$session_id".to_owned(), session.clone());
            }
            if dice.below(2) == 0 {
                properties.insert("$current_url".to_owned(), dice.pick(&urls).clone());
            }
            let id = *dice.pick(&ids);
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

        let ranges = [
            ("2025-12-20", "2026-01-31", "day"),
            ("2025-12-20", "2026-01-31", "week"),
            ("2025-11-01", "2026-02-28", "month"),
            ("2026-01-01", "2026-01-03", "hour"),
            ("2026-01-05T10:00:00Z", "2026-01-05T10:30:00Z", "minute"),
        ];
        let query = |series: Value, (from, to, interval): (&str, &str, &str)| {
            json!({ "kind": "TrendsQuery", "series": series, "interval": interval,
                    "dateRange": { "date_from": from, "date_to": to } })
        };
        // Every operation on `$pathname` and `$browser`, every sixth on the other keys; every key as a breakdown.
        let mut cases = Vec::new();
        let operations = operations();
        for (n, key) in VIEW_KEYS.iter().enumerate() {
            let every = n == 0 || *key == "$browser";
            for (m, (operator, value)) in operations.iter().enumerate() {
                if !every && m % 6 != n % 6 {
                    continue;
                }
                let event = if (n + m) % 4 == 0 {
                    "$screen"
                } else {
                    "$pageview"
                };
                let series =
                    json!([{ "kind": "EventsNode", "event": event, "math": COUNTS[(n + m) % 5] }]);
                let mut case = query(series, ranges[0]);
                case["properties"] = json!([filter(key, operator, value)]);
                cases.push(case);
            }
            let maths: &[&str] = if every {
                &COUNTS
            } else {
                &COUNTS[n % 5..=n % 5]
            };
            for math in maths {
                let series = json!([{ "kind": "EventsNode", "event": "$pageview", "math": math }]);
                let mut case = query(series, ranges[0]);
                case["breakdownFilter"] = json!({ "breakdown": key, "breakdown_type": "event" });
                cases.push(case);
            }
        }
        let filters = |dice: &mut Dice| {
            let (operator, value) = dice.pick(&operations).clone();
            filter(dice.pick(&VIEW_KEYS), operator, &value)
        };
        let person =
            json!({ "key": "plan", "value": ["pro", "3"], "operator": "exact", "type": "person" });
        for _ in 0..80 {
            let mut series = Vec::new();
            for _ in 0..1 + dice.below(3) {
                let mut one = match dice.below(8) {
                    0 => json!({ "kind": "EventsNode", "event": null }),
                    1 => json!({ "kind": "EventsNode", "event": "$autocapture" }),
                    2 => json!({ "kind": "EventsNode", "event": "$pageview", "math": "dau",
                                 "math_group_type_index": 0 }),
                    3 => {
                        json!({ "kind": "EventsNode", "event": "$screen", "math": dice.pick(&COUNTS) })
                    }
                    _ => {
                        json!({ "kind": "EventsNode", "event": "$pageview", "math": dice.pick(&COUNTS) })
                    }
                };
                if dice.below(3) == 0 {
                    one["properties"] = json!([filters(&mut dice)]);
                }
                series.push(one);
            }
            let mut case = query(json!(series), *dice.pick(&ranges));
            case["properties"] = match dice.below(5) {
                0 => json!([]),
                1 => json!([filters(&mut dice)]),
                2 => json!({ "type": "OR", "values": [
                    { "type": "AND", "values": [filters(&mut dice), filters(&mut dice)] },
                    filters(&mut dice),
                ] }),
                3 => json!([person.clone(), filters(&mut dice)]),
                _ => Value::Null,
            };
            let column = *dice.pick(&VIEW_KEYS);
            case["breakdownFilter"] = match dice.below(7) {
                0 => Value::Null,
                1 => json!({ "breakdown": column, "breakdown_type": "event" }),
                2 => json!({ "breakdown": "plan", "breakdown_type": "person" }),
                3 => json!({ "breakdowns": [
                    { "property": column, "type": "event" },
                    { "property": "plan", "type": "person" },
                    { "property": dice.pick(&VIEW_KEYS), "type": "event" },
                ] }),
                4 => json!({ "breakdown": column, "breakdown_limit": 1 + dice.below(4),
                             "breakdown_hide_other_aggregation": dice.below(2) == 0 }),
                5 => {
                    json!({ "breakdowns": [{ "property": column }, { "property": dice.pick(&VIEW_KEYS) }],
                             "breakdown_limit": 3 })
                }
                _ => json!({ "breakdown": "$lib" }),
            };
            let display = *dice.pick(&[
                "ActionsLineGraph",
                "ActionsLineGraphCumulative",
                "BoldNumber",
                "ActionsTable",
                "ActionsPie",
            ]);
            case["trendsFilter"] =
                json!({ "display": display, "smoothingIntervals": 1 + dice.below(2) });
            if dice.below(3) == 0 {
                case["compareFilter"] = json!({ "compare": true });
            }
            cases.push(case);
        }

        let (stale, current) = (behind(), Fill::default());
        let (mut views, mut counted) = (0, 0);
        for case in &cases {
            let from_events = answer(&db, &stale, project, case).await;
            let from_views = answer(&db, &current, project, case).await;
            assert_eq!(from_views, from_events, "{case}");
            if routed(project, case) {
                views += 1;
                let rows = from_views["results"].as_array().into_iter().flatten();
                let mut figures = rows.flat_map(|row| {
                    let data = row["data"].as_array().into_iter().flatten();
                    data.chain([&row["aggregated_value"]])
                });
                if figures.any(|figure| figure.as_f64().is_some_and(|figure| figure != 0.0)) {
                    counted += 1;
                }
            }
        }
        // Most cases read `web_views`, and most of those count something.
        assert!(views * 10 > cases.len() * 6, "{views} of {}", cases.len());
        assert!(counted * 10 > views * 8, "{counted} of {views}");
    }

    /// Which series read `web_views`: counts, users and sessions of `$pageview` and `$screen` that read event
    /// properties, all of them filters and breakdowns its columns answer exactly; everything else reads `events`.
    #[test]
    fn series_read_views_only_where_their_columns_answer() {
        let project = uuid::Uuid::now_v7();
        let case = |series: Value, properties: Value, breakdown: Value| {
            json!({ "kind": "TrendsQuery", "series": [series], "properties": properties,
                    "breakdownFilter": breakdown })
        };
        let pageviews =
            |math: &str| json!({ "kind": "EventsNode", "event": "$pageview", "math": math });
        let none = Value::Null;
        let by = |key: &str, kind: &str| json!({ "breakdown": key, "breakdown_type": kind });
        let person = json!([{ "key": "plan", "value": "pro", "type": "person" }]);
        let routes = [
            case(pageviews("unique_session"), none.clone(), none.clone()),
            case(
                json!({ "event": "$screen", "math": "weekly_active" }),
                none.clone(),
                by("$screen_name", "event"),
            ),
            case(
                pageviews("unique_session"),
                none.clone(),
                by("$browser", "event"),
            ),
            case(
                pageviews("monthly_active"),
                json!([filter("$os", "exact", &json!("iOS"))]),
                by("plan", "person"),
            ),
            case(
                pageviews("dau"),
                person.clone(),
                by("$device_type", "event"),
            ),
            case(
                pageviews("total"),
                json!([filter("$pathname", "exact", &json!("/pricing"))]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$pathname", "regex", &json!("^/b"))]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$pathname", "is_not", &json!(["/a", "/b"]))]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$browser", "is_set", &none)]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$browser", "exact", &json!(""))]),
                by("$pathname", "event"),
            ),
        ];
        for query in &routes {
            assert!(routed(project, query), "{query}");
        }
        let reads_events = [
            // The event index answers these alone, faster than `web_views`' rows.
            case(pageviews("total"), none.clone(), none.clone()),
            case(
                json!({ "event": "$screen", "math": "weekly_active" }),
                none.clone(),
                none.clone(),
            ),
            case(
                pageviews("monthly_active"),
                none.clone(),
                by("plan", "person"),
            ),
            case(pageviews("dau"), person, none.clone()),
            case(json!({ "event": null }), none.clone(), none.clone()),
            case(
                json!({ "event": "$autocapture" }),
                none.clone(),
                none.clone(),
            ),
            case(pageviews("total"), none.clone(), by("$lib", "event")),
            case(
                pageviews("total"),
                none.clone(),
                json!({ "breakdown": "name", "breakdown_type": "group",
                                                          "breakdown_group_type_index": 0 }),
            ),
            case(
                json!({ "event": "$pageview", "math": "dau", "math_group_type_index": 0 }),
                none.clone(),
                none.clone(),
            ),
            case(
                json!({ "event": "$pageview", "math": "sum", "math_property": "$screen_name" }),
                none.clone(),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("utm_term", "exact", &json!("x"))]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$browser", "gt", &json!(1))]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$pathname", "exact", &json!(["/a", ""]))]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$pathname", "is_set", &none)]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$pathname", "regex", &json!("^/?$"))]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([filter("$pathname", "starts_with", &json!(""))]),
                none.clone(),
            ),
            case(
                pageviews("total"),
                json!([{ "key": "name", "value": "x", "type": "group", "group_type_index": 0 }]),
                none.clone(),
            ),
        ];
        for query in &reads_events {
            assert!(!routed(project, query), "{query}");
        }
    }

    /// Where `web_views` holds something else than the event, a series read there answers so (docs/compat/query.md
    /// §3): a `$session_id` that is `''` or over 200 bytes is no session, and is its text; a filter reads 2 KiB.
    #[tokio::test]
    async fn views_answer_their_documented_differences() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let long = format!("{}END", "é".repeat(1_100));
        let views = [
            json!({ "$session_id": "" }),
            json!({ "$session_id": "x".repeat(201) }),
            json!({ "$session_id": 5 }),
            json!({ "$session_id": "5" }),
            json!({ "$session_id": "s1", "$browser": long }),
            json!({ "$browser": "Chrome" }),
        ];
        let sent = views
            .into_iter()
            .map(|properties| {
                (
                    "$pageview".to_owned(),
                    "a".to_owned(),
                    properties,
                    T0 + HOUR,
                )
            })
            .collect();
        store(&db, project, sent).await;
        let query = |math: &str, properties: Value, breakdown: Value| {
            json!({ "kind": "TrendsQuery", "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-01" },
                    "series": [{ "kind": "EventsNode", "event": "$pageview", "math": math }],
                    "properties": properties, "breakdownFilter": breakdown,
                    "trendsFilter": { "display": "BoldNumber" } })
        };
        let totals = |answer: Value| -> Vec<(Value, Value)> {
            answer["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row["breakdown_value"].clone(),
                        row["aggregated_value"].clone(),
                    )
                })
                .collect()
        };
        let (stale, current) = (behind(), Fill::default());
        let both = |query: Value| {
            let (db, stale, current) = (db.clone(), &stale, &current);
            async move {
                let events = totals(answer(&db, stale, project, &query).await);
                let views = totals(answer(&db, current, project, &query).await);
                (events, views)
            }
        };
        let sessions = both(query("unique_session", Value::Null, Value::Null)).await;
        assert_eq!(
            sessions,
            (vec![(Value::Null, json!(5))], vec![(Value::Null, json!(2))])
        );
        let cut = both(query(
            "total",
            json!([filter("$browser", "ends_with", &json!("END"))]),
            Value::Null,
        ))
        .await;
        assert_eq!(
            cut,
            (vec![(Value::Null, json!(1))], vec![(Value::Null, json!(0))])
        );
        // A breakdown shows the first 400 characters either way.
        let (events, views) = both(query(
            "total",
            Value::Null,
            json!({ "breakdown": "$browser" }),
        ))
        .await;
        assert_eq!(events, views);
        assert!(
            events.contains(&(json!("é".repeat(400)), json!(1))),
            "{events:?}"
        );
    }

    /// Every statement of a series that reads `web_views` reads it by its `(project_id, timestamp_ms)` index, and
    /// never `events`.
    #[tokio::test]
    async fn series_on_views_read_their_time_index() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let person = json!([{ "key": "plan", "value": "pro", "type": "person" }]);
        let column = json!([
            filter("$device_type", "exact", &json!("Mobile")),
            filter("$pathname", "icontains", &json!("/b")),
        ]);
        let cases = [
            ("unique_session", "day", Value::Null, Value::Null),
            (
                "dau",
                "day",
                Value::Null,
                json!({ "breakdown": "$browser" }),
            ),
            (
                "dau",
                "week",
                person.clone(),
                json!({ "breakdown": "$screen_name" }),
            ),
            (
                "weekly_active",
                "day",
                Value::Null,
                json!({ "breakdown": "$browser" }),
            ),
            (
                "monthly_active",
                "hour",
                person.clone(),
                json!({ "breakdown": "$os" }),
            ),
            ("weekly_active", "day", column.clone(), Value::Null),
            (
                "unique_session",
                "month",
                column.clone(),
                json!({ "breakdowns": [
                { "property": "$pathname" }, { "property": "plan", "type": "person" }] }),
            ),
            (
                "total",
                "day",
                column,
                json!({ "breakdown": "plan", "breakdown_type": "person" }),
            ),
        ];
        let mut statements = Vec::new();
        for (math, interval, properties, breakdown) in cases {
            let query = json!({
                "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview", "math": math }],
                "interval": interval, "properties": properties, "breakdownFilter": breakdown,
            });
            assert!(routed(project, &query), "{query}");
            let query: TrendsQuery = serde_json::from_value(query).unwrap();
            let series = parse_series(&query.series[0]).unwrap();
            let breakdowns = parse_breakdowns(query.breakdown_filter.as_ref()).unwrap();
            let range = Range::new(
                &DateRangeInput::default(),
                Interval::parse(Some(interval)).unwrap(),
                &now,
                None,
            );
            let table = Table::views(&series).unwrap();
            statements.push(
                series_statement(project, &query, &series, &breakdowns, &range, table).unwrap(),
            );
            statements.push(
                totals_statement(project, &query, &series, &breakdowns, &range, table).unwrap(),
            );
        }
        for (sql, statement) in statements {
            assert!(!sql.events, "{statement}");
            assert!(statement.contains("FROM web_views e"), "{statement}");
            assert!(!statement.contains("events e"), "{statement}");
            let steps = sql.binds.plan(&db, &statement).await.join("\n");
            assert!(
                steps.contains("index_web_views_by_project_id_and_timestamp_ms"),
                "{statement}\n{steps}"
            );
            assert!(
                !steps.contains("events") && !steps.contains("SCAN e"),
                "{statement}\n{steps}"
            );
        }
    }

    /// While stored events lack their web rows, after a failed web savepoint or before the first fill, a series that
    /// could read `web_views` reads `events`, and reads `web_views` again once a fill added them.
    #[tokio::test(flavor = "multi_thread")]
    async fn series_read_events_while_views_are_missing() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let view = |n: i64, browser: &str| {
            (
                "$pageview".to_owned(),
                format!("u{n}"),
                json!({ "$session_id": format!("s{n}"), "$browser": browser }),
                T0 + n * HOUR,
            )
        };
        store(&db, project, vec![view(1, "Chrome"), view(2, "Safari")]).await;
        let statement = |sql: &str| {
            let (db, sql) = (db.clone(), sql.to_owned());
            async move {
                toasty::sql::statement(sql)
                    .exec(&mut db.clone())
                    .await
                    .unwrap()
            }
        };
        statement("CREATE TRIGGER no_views BEFORE INSERT ON web_views BEGIN SELECT RAISE(ABORT, 'no views'); END")
            .await;
        let (writer, task) = EventWriter::start(db.clone(), 100);
        writer
            .try_send_all(
                [view(3, "Chrome"), view(4, "Chrome"), view(5, "Firefox")]
                    .into_iter()
                    .map(|(event, distinct_id, properties, at)| NewEvent {
                        uuid: uuid::Uuid::now_v7(),
                        project_id: project,
                        event,
                        distinct_id,
                        timestamp_ms: at,
                        received_at_ms: at,
                        properties: properties.to_string(),
                        ip: None,
                        person: crate::persons::prepare("$pageview", &mut Map::new()),
                        exception: None,
                    })
                    .collect(),
            )
            .unwrap();
        let stored = async {
            loop {
                let binds = crate::api::rows::Binds::new(project);
                let rows = binds
                    .query(
                        &db,
                        "SELECT CAST(count(*) AS INTEGER) FROM events WHERE project_id = ?1",
                        &[Type::I64],
                    )
                    .await
                    .unwrap();
                if rows[0].int(0) == 5 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), stored)
            .await
            .unwrap();
        assert!(writer.web().rebuilding().is_some());

        let queries: Vec<Value> = COUNTS
            .iter()
            .flat_map(|math| {
                let series = json!([{ "kind": "EventsNode", "event": "$pageview", "math": math }]);
                let query = json!({ "kind": "TrendsQuery", "series": series,
                                    "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-02" },
                                    "properties": [filter("$browser", "is_set", &Value::Null)] });
                let mut broken = query.clone();
                broken["properties"] = Value::Null;
                broken["breakdownFilter"] = json!({ "breakdown": "$browser" });
                let mut total = query.clone();
                total["trendsFilter"] = json!({ "display": "BoldNumber" });
                [query, broken, total]
            })
            .collect();
        let mut expected = Vec::new();
        for query in &queries {
            let during = answer(&db, writer.web(), project, query).await;
            assert_eq!(
                during,
                answer(&db, &behind(), project, query).await,
                "{query}"
            );
            assert_ne!(
                during,
                answer(&db, &Fill::default(), project, query).await,
                "{query}"
            );
            expected.push(during);
        }
        assert!(
            expected[0]["results"][0]["data"]
                .to_string()
                .starts_with("[5,")
        );

        // As at a start before the first fill: `check` finds the events without rows.
        drop(writer);
        task.await.unwrap();
        statement("DROP TRIGGER no_views").await;
        let (writer, task) = EventWriter::start(db.clone(), 100);
        crate::web::check(&mut db.clone(), writer.web())
            .await
            .unwrap();
        assert!(writer.web().rebuilding().is_some());
        for (query, expected) in queries.iter().zip(&expected) {
            assert_eq!(
                &answer(&db, writer.web(), project, query).await,
                expected,
                "{query}"
            );
        }
        // The fill reads every event past its mark, the two that had their rows too.
        assert_eq!(writer.fill_web().await.unwrap(), 5);
        assert_eq!(writer.web().rebuilding(), None);
        for (query, expected) in queries.iter().zip(&expected) {
            assert_eq!(
                &answer(&db, writer.web(), project, query).await,
                expected,
                "{query}"
            );
        }
        drop(writer);
        task.await.unwrap();
    }
}
