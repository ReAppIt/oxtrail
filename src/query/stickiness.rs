//! Adapted from PostHog's stickiness runner (`products/product_analytics/backend/hogql_queries/stickiness/`, MIT).
//! `StickinessQuery`: how many actors were active in exactly 1, 2, … intervals of the range (docs/compat/query.md §15).

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range};
use super::filters::{ACTOR, Sql, group_key, pattern_tests, within_pattern_tests};
use super::lifecycle::{
    Entity, MAX_PAIRS, MAX_SERIES, PAIR_ACTOR, entity, no_sampling, period_sql, second_ms,
    within_pairs,
};
use super::trends::{CompareFilter, earliest};
use super::{Answer, Failure, QueryError, within_cells, within_rows};

/// The most intervals one stickiness chart counts, as trends' buckets.
const MAX_INTERVALS: usize = 50_000;
/// The most intervals one `intervalCount` groups.
const MAX_INTERVAL_COUNT: i64 = 365;
/// The largest `stickinessCriteria.value`.
const MAX_CRITERIA_VALUE: i64 = 1_000_000;
const LESS: &str = "Ask for a shorter date range, a longer interval, or fewer series.";

#[derive(Debug, Deserialize)]
pub struct StickinessQuery {
    #[serde(default)]
    pub series: Vec<Value>,
    #[serde(rename = "dateRange", default)]
    pub date_range: Option<StickinessRange>,
    #[serde(default)]
    pub interval: Option<String>,
    #[serde(rename = "intervalCount", default)]
    pub interval_count: Option<i64>,
    #[serde(default)]
    pub properties: Option<Value>,
    #[serde(rename = "filterTestAccounts", default)]
    pub filter_test_accounts: Option<bool>,
    #[serde(rename = "samplingFactor", default)]
    pub sampling_factor: Option<f64>,
    #[serde(rename = "compareFilter", default)]
    pub compare_filter: Option<CompareFilter>,
    #[serde(rename = "stickinessFilter", default)]
    pub stickiness_filter: Option<StickinessFilter>,
}

/// A `dateRange` with the days of the week stickiness counts (ISO, 1 Monday to 7 Sunday).
#[derive(Debug, Default, Clone, Deserialize)]
pub struct StickinessRange {
    #[serde(flatten)]
    pub range: DateRangeInput,
    #[serde(rename = "daysOfWeek", default)]
    pub days_of_week: Option<Vec<i64>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct StickinessFilter {
    #[serde(rename = "computedAs", default)]
    pub computed_as: Option<String>,
    #[serde(rename = "stickinessCriteria", default)]
    pub stickiness_criteria: Option<Criteria>,
}

/// Which (actor, interval) pairs count: those with at least, at most or exactly `value` events.
#[derive(Debug, Deserialize)]
pub struct Criteria {
    pub operator: String,
    pub value: i64,
}

/// A checked stickiness query, ready to count once it has a turn.
pub struct Stickiness<'a> {
    query: &'a StickinessQuery,
    series: Vec<Entity>,
    interval: Interval,
    /// `HAVING` operator and value, `> 0` without criteria.
    criteria: (&'static str, i64),
    /// ISO days to keep, or `None` for every day.
    days: Option<Vec<i64>>,
    cumulative: bool,
    /// The most (actor, interval) pairs a statement holds: [`MAX_PAIRS`].
    most_pairs: i64,
}

impl<'a> Stickiness<'a> {
    /// Checks `query`, its series, filters and, unless it starts at the first event, its intervals.
    pub fn new(query: &'a StickinessQuery, now: &ZonedDateTime) -> Result<Self, QueryError> {
        if query.series.is_empty() {
            return Err(QueryError::new(
                "Stickiness insights require at least one series.",
            ));
        }
        if query.series.len() > MAX_SERIES {
            return Err(QueryError::new(format!(
                "A stickiness query has {} series; it can have at most {MAX_SERIES}.",
                query.series.len()
            )));
        }
        no_sampling(query.sampling_factor)?;
        if let Some(count) = query.interval_count
            && !(1..=MAX_INTERVAL_COUNT).contains(&count)
        {
            return Err(QueryError::new(format!(
                "`intervalCount` is {count}; it can be 1 to {MAX_INTERVAL_COUNT}."
            )));
        }
        let filter = query.stickiness_filter.as_ref();
        let criteria = match filter.and_then(|filter| filter.stickiness_criteria.as_ref()) {
            None => (">", 0),
            Some(criteria) => {
                let operator = match criteria.operator.as_str() {
                    "gte" => ">=",
                    "lte" => "<=",
                    "exact" => "=",
                    other => {
                        return Err(QueryError::new(format!(
                            "The stickiness criteria's operator `{other}` isn't one of gte, lte or exact."
                        )));
                    }
                };
                if !(1..=MAX_CRITERIA_VALUE).contains(&criteria.value) {
                    return Err(QueryError::new(format!(
                        "The stickiness criteria's value is {}; it can be 1 to {MAX_CRITERIA_VALUE}.",
                        criteria.value
                    )));
                }
                (operator, criteria.value)
            }
        };
        let days = match query
            .date_range
            .as_ref()
            .and_then(|range| range.days_of_week.as_ref())
        {
            None => None,
            Some(days) => {
                if let Some(day) = days.iter().find(|day| !(1..=7).contains(*day)) {
                    return Err(QueryError::new(format!(
                        "`daysOfWeek` holds {day}; days are 1 (Monday) to 7 (Sunday)."
                    )));
                }
                let mut days = days.clone();
                days.sort_unstable();
                days.dedup();
                // No day, or all seven, keeps every day.
                (!days.is_empty() && days.len() < 7).then_some(days)
            }
        };
        let series = query
            .series
            .iter()
            .map(entity)
            .collect::<Result<Vec<_>, _>>()?;
        for series in &series {
            if series.math.as_deref() == Some("hogql") && series.math_hogql.is_some() {
                return Err(QueryError::new(
                    "`math_hogql` isn't supported: Oxtrail doesn't run HogQL.",
                ));
            }
            if let Some(index) = group_of(series)
                && !(0..crate::groups::MAX_GROUP_TYPES).contains(&index)
            {
                return Err(QueryError::new(format!(
                    "math_group_type_index {index} isn't one of 0 to 4."
                )));
            }
        }
        let tests = series
            .iter()
            .map(|series| {
                pattern_tests(query.properties.as_ref()) + pattern_tests(series.properties.as_ref())
            })
            .sum::<usize>();
        within_pattern_tests(tests)?;
        let stickiness = Self {
            query,
            series,
            interval: Interval::parse(query.interval.as_deref())?,
            criteria,
            days,
            cumulative: filter.and_then(|filter| filter.computed_as.as_deref())
                == Some("cumulative"),
            most_pairs: MAX_PAIRS,
        };
        let input = stickiness.input();
        if input.date_from.as_deref() != Some("all") {
            let ranges = stickiness.ranges(now, None);
            let mut cells = 0;
            for range in &ranges {
                cells += stickiness.intervals(range)?;
            }
            within_cells(cells.saturating_mul(stickiness.series.len()), LESS)?;
        }
        let range = Range::new(&input, stickiness.interval, now, None);
        for series in &stickiness.series {
            stickiness.statement(uuid::Uuid::nil(), series, &range)?;
        }
        Ok(stickiness)
    }

    fn input(&self) -> DateRangeInput {
        (self.query.date_range.as_ref())
            .map(|range| range.range.clone())
            .unwrap_or_default()
    }

    /// The range, then the previous one when compared.
    fn ranges(&self, now: &ZonedDateTime, earliest: Option<ZonedDateTime>) -> Vec<Range> {
        let range = Range::new(&self.input(), self.interval, now, earliest);
        let compare = self.query.compare_filter.as_ref();
        if compare.and_then(|filter| filter.compare) != Some(true) {
            return vec![range];
        }
        let previous = match compare.and_then(|filter| filter.compare_to.as_ref()) {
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
        };
        vec![range, previous]
    }

    /// How many intervals (of `intervalCount` periods) the range spans: the answer shows at least this many.
    fn intervals(&self, range: &Range) -> Result<usize, QueryError> {
        let periods = range.buckets(MAX_INTERVALS)?.len();
        let count = self.query.interval_count.unwrap_or(1) as usize;
        Ok(periods.div_ceil(count))
    }

    pub async fn run(
        &self,
        db: &toasty::Db,
        project: uuid::Uuid,
        now: &ZonedDateTime,
    ) -> Result<Answer, Failure> {
        let earliest = match self.input().date_from.as_deref() {
            Some("all") => earliest(db, project, &[None]).await?,
            _ => None,
        };
        let ranges = self.ranges(now, earliest);
        let mut widths = Vec::new();
        for range in &ranges {
            widths.push(self.intervals(range)?);
        }
        let cells: usize = widths.iter().sum();
        within_cells(cells.saturating_mul(self.series.len()), LESS)?;
        within_rows(ranges.len() * self.series.len(), LESS)?;
        let compared = ranges.len() == 2;
        let mut results = Vec::new();
        for (order, series) in self.series.iter().enumerate() {
            for (at, (range, width)) in ranges.iter().zip(&widths).enumerate() {
                let (sql, statement) = self.statement(project, series, range)?;
                let rows = (sql.binds)
                    .query(db, &statement, &[Type::I64, Type::I64, Type::I64])
                    .await?;
                within_pairs(rows.first().map_or(0, |row| row.int(0)), self.most_pairs)?;
                let mut counts: std::collections::BTreeMap<i64, i64> =
                    (1..=*width as i64).map(|n| (n, 0)).collect();
                for row in &rows {
                    if let Some(n) = row.optional_int(1) {
                        *counts.entry(n).or_default() += row.int(2);
                    }
                }
                within_cells(counts.len().saturating_mul(self.series.len()), LESS)?;
                let mut row = self.row(series, order, counts);
                if compared {
                    row.insert("compare".into(), json!(true));
                    let label = if at == 0 { "current" } else { "previous" };
                    row.insert("compare_label".into(), json!(label));
                }
                results.push(Value::Object(row));
            }
        }
        let range = &ranges[0];
        let mut extra = Map::new();
        extra.insert("action_names".into(), json!({}));
        Ok(Answer {
            results: Value::Array(results),
            interval: self.interval,
            resolved: (range.from.clone(), range.to.clone()),
            compare: None,
            extra,
        })
    }

    /// One series' answer row from its actors per number of intervals.
    fn row(
        &self,
        series: &Entity,
        order: usize,
        counts: std::collections::BTreeMap<i64, i64>,
    ) -> Map<String, Value> {
        let interval = self.interval.as_str();
        let days: Vec<i64> = counts.keys().copied().collect();
        let mut data: Vec<i64> = counts.values().copied().collect();
        let count: i64 = data.iter().sum();
        if self.cumulative {
            let mut total = 0;
            for value in data.iter_mut().rev() {
                total += *value;
                *value = total;
            }
        }
        let more = if self.cumulative { " or more" } else { "" };
        let labels: Vec<String> = (days.iter())
            .map(|day| format!("{day} {interval}{}{more}", if *day == 1 { "" } else { "s" }))
            .collect();
        let mut row = Map::new();
        row.insert("count".into(), json!(count));
        row.insert("data".into(), json!(data));
        row.insert("days".into(), json!(days));
        row.insert("order".into(), json!(order));
        row.insert("custom_name".into(), json!(series.custom_name));
        row.insert("label".into(), json!(series.label));
        row.insert("labels".into(), json!(labels));
        row
    }

    /// Per number of intervals, the actors active in that many: `pairs, intervals, actors`; one row of `pairs`
    /// alone when there are none or they pass `most_pairs`.
    fn statement(
        &self,
        project: uuid::Uuid,
        series: &Entity,
        range: &Range,
    ) -> Result<(Sql, String), QueryError> {
        let interval = self.interval;
        let mut sql = Sql::new(project);
        let (lower, _) = range.millis();
        // PostHog compares with `date_to` at whole seconds, and counts intervals back from it.
        let to = second_ms(&range.to);
        let (lower, upper) = (sql.binds.int(lower), sql.binds.int(to));
        let mut conditions = vec![
            "e.project_id = ?1".to_owned(),
            format!("e.timestamp_ms >= {lower}"),
            format!("e.timestamp_ms <= {upper}"),
        ];
        if let Some(days) = &self.days {
            let days: Vec<String> = days.iter().map(|day| sql.binds.int(*day)).collect();
            conditions.push(format!(
                "((e.timestamp_ms / 86400000 + 3) % 7 + 1) IN ({})",
                days.join(", ")
            ));
        }
        conditions.extend(series.condition(&mut sql));
        for filters in [self.query.properties.as_ref(), series.properties.as_ref()]
            .into_iter()
            .flatten()
        {
            conditions.extend(sql.condition(filters)?);
        }
        let group = group_of(series);
        if let Some(index) = group {
            conditions.push(format!("NULLIF({}, '') IS NOT NULL", group_key("e", index)));
        }
        let bucket = match self.query.interval_count {
            None => period_sql(interval, "e.timestamp_ms"),
            Some(count) => {
                let age = age_sql(interval, &mut sql, &range.to, upper);
                match count {
                    1 => age,
                    count => format!("({age} / {})", sql.binds.int(count)),
                }
            }
        };
        let persons = match sql.person {
            true => {
                " LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id \
                      AND d.distinct_id = e.distinct_id LEFT JOIN people p ON p.id = d.person_id"
            }
            false => "",
        };
        let from = format!(
            "FROM events e{persons}{} WHERE {}",
            sql.group_joins("e"),
            conditions.join(" AND ")
        );
        let (operator, value) = self.criteria;
        let value = sql.binds.int(value);
        let pairs = match (group, sql.person) {
            (Some(index), _) => format!(
                "a AS MATERIALIZED (SELECT {} AS who, {bucket} AS b {from} GROUP BY 1, 2 \
                 HAVING count(*) {operator} {value})",
                group_key("e", index)
            ),
            (None, true) => format!(
                "a AS MATERIALIZED (SELECT {ACTOR} AS who, {bucket} AS b {from} GROUP BY 1, 2 \
                 HAVING count(*) {operator} {value})"
            ),
            (None, false) => format!(
                "x AS MATERIALIZED (SELECT e.distinct_id AS did, {bucket} AS b, count(*) AS k {from} GROUP BY 1, 2), \
                 a AS MATERIALIZED (SELECT {PAIR_ACTOR} AS who, x.b AS b FROM x \
                 LEFT JOIN person_distinct_ids d ON d.project_id = ?1 AND d.distinct_id = x.did \
                 GROUP BY 1, 2 HAVING sum(x.k) {operator} {value})"
            ),
        };
        let most = sql.binds.int(self.most_pairs);
        let statement = format!(
            "WITH {pairs}, v AS MATERIALIZED (SELECT count(*) AS n FROM a), \
             c AS (SELECT t.m AS m, count(*) AS k FROM (SELECT a.who AS who, count(*) AS m FROM v JOIN a \
             ON v.n <= {most} GROUP BY a.who) t GROUP BY 1) \
             SELECT CAST(v.n AS INTEGER), CAST(c.m AS INTEGER), CAST(c.k AS INTEGER) FROM v LEFT JOIN c ON 1 = 1"
        );
        Ok((sql, statement))
    }
}

/// The group a series counts (`math: unique_group` with an index), as PostHog reads it.
fn group_of(series: &Entity) -> Option<i64> {
    match series.math.as_deref() {
        Some("unique_group") => series.math_group_type_index,
        _ => None,
    }
}

/// ClickHouse's `age(interval, e.timestamp, date_to)`: whole intervals from the event to `to` (bound as `upper`).
fn age_sql(interval: Interval, sql: &mut Sql, to: &ZonedDateTime, upper: String) -> String {
    match interval {
        Interval::Minute => format!("(({upper} - e.timestamp_ms) / 60000)"),
        Interval::Hour => format!("(({upper} - e.timestamp_ms) / 3600000)"),
        Interval::Day => format!("(({upper} - e.timestamp_ms) / 86400000)"),
        Interval::Week => format!("(({upper} - e.timestamp_ms) / 604800000)"),
        Interval::Month => {
            // Months between, less one when the event's day and time of month are later than `to`'s.
            let utc = to.with_time_zone(jiff::tz::TimeZone::UTC);
            let months = sql
                .binds
                .int(i64::from(utc.year()) * 12 + i64::from(utc.month()));
            let within =
                (i64::from(utc.day()) - 1) * 86_400_000 + second_ms(to).rem_euclid(86_400_000);
            let within = sql.binds.int(within);
            let event_month = period_sql(Interval::Month, "e.timestamp_ms");
            format!(
                "({months} - {event_month} - (CASE WHEN (CAST(strftime('%d', e.timestamp_ms / 1000, 'unixepoch') \
                 AS INTEGER) - 1) * 86400000 + e.timestamp_ms % 86400000 > {within} THEN 1 ELSE 0 END))"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::lifecycle::tests::{BY_EVENT, BY_TIME, store};

    /// A statement holding exactly the bound's pairs answers; one past it is refused, naming both numbers.
    #[tokio::test]
    async fn pairs_bound_at_value_and_one_past() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let day = 86_400_000;
        let noon = 1_767_268_800_000;
        store(&db, project, &[("a", noon), ("a", noon + day), ("b", noon)]).await;
        let query: StickinessQuery = serde_json::from_value(json!({
            "kind": "StickinessQuery",
            "series": [{ "kind": "EventsNode", "event": "$pageview" }],
            "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-02" },
        }))
        .unwrap();
        let now = "2026-01-03T00:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC);
        let mut stickiness = Stickiness::new(&query, &now).unwrap();
        stickiness.most_pairs = 3;
        let answer = stickiness.run(&db, project, &now).await.ok().unwrap();
        assert_eq!(answer.results[0]["data"], json!([1, 1]));
        stickiness.most_pairs = 2;
        match stickiness.run(&db, project, &now).await {
            Err(Failure::Invalid(QueryError(detail))) => {
                assert!(detail.starts_with(
                    "The query holds 3 actor and period pairs; one query can hold at most 2."
                ))
            }
            _ => panic!("3 pairs past a bound of 2 answered"),
        }
        // Past the bound the statement answers the count alone: the pairs are never counted per actor.
        let range = Range::new(&stickiness.input(), stickiness.interval, &now, None);
        let series = &stickiness.series[0];
        let (sql, statement) = stickiness.statement(project, series, &range).unwrap();
        let types = [Type::I64, Type::I64, Type::I64];
        let rows = sql.binds.query(&db, &statement, &types).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].int(0), rows[0].optional_int(1)), (3, None));
    }

    /// A named event's statement seeks its events by project, event and time; all events by project and time.
    #[tokio::test]
    async fn statements_seek_the_events_of_the_range() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let now = "2026-12-05T00:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC);
        let person =
            json!([{ "key": "plan", "value": ["pro"], "operator": "exact", "type": "person" }]);
        let browser = json!([{ "key": "$browser", "value": ["Chrome"], "operator": "exact" }]);
        for (event, properties, index) in [
            (json!("$pageview"), Value::Null, BY_EVENT),
            (json!("$pageview"), person, BY_EVENT),
            (json!("$pageview"), browser, BY_EVENT),
            (Value::Null, Value::Null, BY_TIME),
        ] {
            let query: StickinessQuery = serde_json::from_value(json!({
                "series": [{ "kind": "EventsNode", "event": event }],
                "dateRange": { "date_from": "-30d" },
                "properties": properties,
            }))
            .unwrap();
            let stickiness = Stickiness::new(&query, &now).unwrap();
            let range = Range::new(&stickiness.input(), stickiness.interval, &now, None);
            let series = &stickiness.series[0];
            let (sql, statement) =
                (stickiness.statement(uuid::Uuid::now_v7(), series, &range)).unwrap();
            let plan = sql.binds.plan(&db, &statement).await;
            let seeks =
                (plan.iter()).any(|step| step.starts_with("SEARCH e ") && step.contains(index));
            assert!(seeks, "{statement}\n{plan:#?}");
        }
    }

    /// `age` by month: whole months, less one when the event's day and time of month come after `to`'s.
    #[tokio::test]
    async fn months_back_as_clickhouse_counts_them() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let to: ZonedDateTime = "2020-04-20T10:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC);
        for (event, months) in [
            ("2020-04-20T10:00:00Z", 0),
            ("2020-04-01T00:00:00Z", 0),
            ("2020-03-20T10:00:01Z", 0),
            ("2020-03-20T10:00:00Z", 1),
            ("2020-03-20T09:59:59Z", 1),
            ("2020-01-31T00:00:00Z", 2),
            ("2019-04-20T10:00:00Z", 12),
        ] {
            let mut sql = Sql::new(uuid::Uuid::nil());
            let ms = event.parse::<jiff::Timestamp>().unwrap().as_millisecond();
            let ms = sql.binds.int(ms);
            let upper = sql.binds.int(second_ms(&to));
            let age = age_sql(Interval::Month, &mut sql, &to, upper.clone());
            let statement = format!(
                "SELECT CAST({age} AS INTEGER) FROM (SELECT {ms} AS timestamp_ms, {upper} AS u) e WHERE ?1 IS NOT NULL"
            );
            let rows = sql
                .binds
                .query(&db, &statement, &[Type::I64])
                .await
                .unwrap();
            assert_eq!(rows[0].int(0), months, "{event}");
        }
    }
}
