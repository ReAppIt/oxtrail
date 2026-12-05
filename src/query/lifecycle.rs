//! Adapted from PostHog's lifecycle runner (`products/product_analytics/backend/hogql_queries/lifecycle/`, MIT).
//! `LifecycleQuery`: per period, the actors who are new, returning, resurrecting or dormant (docs/compat/query.md §14).

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range, align, shift};
use super::filters::{ACTOR, Sql, group_key, pattern_tests, within_pattern_tests};
use super::trends::earliest;
use super::{Answer, Failure, QueryError, within_cells, within_rows};

/// The most periods one lifecycle chart has, as trends' buckets.
const MAX_PERIODS: usize = 50_000;
/// The most series one lifecycle or stickiness query has.
pub(super) const MAX_SERIES: usize = 50;
/// The most (actor, period) pairs one statement holds, counted before they are walked.
pub(super) const MAX_PAIRS: i64 = 5_000_000;
const STATUSES: [&str; 4] = ["new", "returning", "resurrecting", "dormant"];
/// [`ACTOR`] of the `x` rows of a statement that joins each distinct ID to its person once.
pub(super) const PAIR_ACTOR: &str =
    "(CASE WHEN d.person_id IS NULL THEN 'd:' || x.did ELSE hex(d.person_id) END)";

#[derive(Debug, Deserialize)]
pub struct LifecycleQuery {
    #[serde(default)]
    pub series: Vec<Value>,
    #[serde(rename = "dateRange", default)]
    pub date_range: Option<DateRangeInput>,
    #[serde(default)]
    pub interval: Option<String>,
    #[serde(default)]
    pub properties: Option<Value>,
    #[serde(rename = "filterTestAccounts", default)]
    pub filter_test_accounts: Option<bool>,
    #[serde(rename = "samplingFactor", default)]
    pub sampling_factor: Option<f64>,
    #[serde(default)]
    pub aggregation_group_type_index: Option<i64>,
    #[serde(rename = "customAggregationTarget", default)]
    pub custom_aggregation_target: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct EntityInput {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    custom_name: Option<String>,
    #[serde(default)]
    properties: Option<Value>,
    #[serde(default)]
    math: Option<String>,
    #[serde(default)]
    math_group_type_index: Option<i64>,
    #[serde(default)]
    math_hogql: Option<String>,
}

/// One series of a lifecycle or stickiness query: the events it reads, its name and its math.
pub(super) struct Entity {
    /// The event, `None` for all events.
    pub event: Option<String>,
    pub label: String,
    pub custom_name: Option<String>,
    pub properties: Option<Value>,
    pub math: Option<String>,
    pub math_group_type_index: Option<i64>,
    pub math_hogql: Option<String>,
}

impl Entity {
    /// The condition on `e` that picks this series' events, if it picks any subset.
    pub fn condition(&self, sql: &mut Sql) -> Option<String> {
        let event = self.event.as_ref()?;
        Some(format!("e.event = {}", sql.binds.text(event)))
    }
}

/// Parses one series node; only `EventsNode` (or a node without `kind`) is supported yet.
pub(super) fn entity(value: &Value) -> Result<Entity, QueryError> {
    let input: EntityInput = serde_json::from_value(value.clone())
        .map_err(|error| QueryError::new(format!("A series isn't valid: {error}")))?;
    match input.kind.as_deref() {
        None | Some("EventsNode") => {}
        Some(other) => {
            return Err(QueryError::new(format!(
                "{other} series aren't supported yet: use EventsNode."
            )));
        }
    }
    Ok(Entity {
        label: input
            .event
            .clone()
            .unwrap_or_else(|| "All events".to_owned()),
        event: input.event,
        custom_name: input.custom_name,
        properties: input.properties,
        math: input.math,
        math_group_type_index: input.math_group_type_index,
        math_hogql: input.math_hogql,
    })
}

/// Refuses a `samplingFactor` other than 1: Oxtrail reads every event.
pub(super) fn no_sampling(factor: Option<f64>) -> Result<(), QueryError> {
    match factor {
        Some(factor) if factor != 1.0 => Err(QueryError::new(format!(
            "`samplingFactor` is {factor}; Oxtrail doesn't sample, so it can only be 1 or absent."
        ))),
        _ => Ok(()),
    }
}

/// A period's number: minutes, hours or days since 1970, weeks from Sunday 1970-01-04, or `year * 12 + month`.
pub(super) fn period(time: &ZonedDateTime, interval: Interval) -> i64 {
    let ms = time.timestamp().as_millisecond();
    match interval {
        Interval::Minute => ms.div_euclid(60_000),
        Interval::Hour => ms.div_euclid(3_600_000),
        Interval::Day => ms.div_euclid(86_400_000),
        Interval::Week => (ms.div_euclid(86_400_000) + 4).div_euclid(7),
        Interval::Month => {
            let utc = time.with_time_zone(jiff::tz::TimeZone::UTC);
            i64::from(utc.year()) * 12 + i64::from(utc.month())
        }
    }
}

/// [`period`] of the milliseconds `ms` in SQL.
pub(super) fn period_sql(interval: Interval, ms: &str) -> String {
    match interval {
        Interval::Minute => format!("({ms} / 60000)"),
        Interval::Hour => format!("({ms} / 3600000)"),
        Interval::Day => format!("({ms} / 86400000)"),
        Interval::Week => format!("(({ms} / 86400000 + 4) / 7)"),
        Interval::Month => format!(
            "(CAST(strftime('%Y', {ms} / 1000, 'unixepoch') AS INTEGER) * 12 \
             + CAST(strftime('%m', {ms} / 1000, 'unixepoch') AS INTEGER))"
        ),
    }
}

/// Whole seconds of `time` in milliseconds: PostHog compares with its range's ends at second precision.
pub(super) fn second_ms(time: &ZonedDateTime) -> i64 {
    time.timestamp().as_second() * 1000
}

/// Refuses a statement that held more than `most` (actor, period) pairs.
pub(super) fn within_pairs(pairs: i64, most: i64) -> Result<(), QueryError> {
    if pairs > most {
        return Err(QueryError::new(format!(
            "The query holds {pairs} actor and period pairs; one query can hold at most {most}. Ask for a \
             shorter date range, a longer interval, or fewer events."
        )));
    }
    Ok(())
}

/// A checked lifecycle query, ready to count once it has a turn.
pub struct Lifecycle<'a> {
    query: &'a LifecycleQuery,
    series: Vec<Entity>,
    interval: Interval,
    group: Option<i64>,
    /// The most (actor, period) pairs a statement holds: [`MAX_PAIRS`].
    most_pairs: i64,
}

/// The periods a lifecycle answer shows, and the range they come from.
struct Periods {
    range: Range,
    /// The shown periods' starts, oldest first.
    starts: Vec<ZonedDateTime>,
    /// Events count from `read.0` (one period before the first) to before `read.1` (one after the last).
    read: (ZonedDateTime, ZonedDateTime),
}

impl<'a> Lifecycle<'a> {
    /// Checks `query`, its series, filters and, unless it starts at the first event, its periods.
    pub fn new(query: &'a LifecycleQuery, now: &ZonedDateTime) -> Result<Self, QueryError> {
        if query.series.is_empty() {
            return Err(QueryError::new(
                "Lifecycle insights require at least one series.",
            ));
        }
        if query.series.len() > MAX_SERIES {
            return Err(QueryError::new(format!(
                "A lifecycle query has {} series; it can have at most {MAX_SERIES}.",
                query.series.len()
            )));
        }
        if query.custom_aggregation_target == Some(true) {
            return Err(QueryError::new(
                "Custom entity aggregation target is not supported for lifecycle insights without a data warehouse \
                 series.",
            ));
        }
        no_sampling(query.sampling_factor)?;
        let group = query.aggregation_group_type_index;
        if let Some(index) = group
            && !(0..crate::groups::MAX_GROUP_TYPES).contains(&index)
        {
            return Err(QueryError::new(format!(
                "aggregation_group_type_index {index} isn't one of 0 to 4."
            )));
        }
        let series = query
            .series
            .iter()
            .map(entity)
            .collect::<Result<Vec<_>, _>>()?;
        let tests = pattern_tests(query.properties.as_ref())
            + series
                .iter()
                .map(|series| pattern_tests(series.properties.as_ref()))
                .sum::<usize>();
        within_pattern_tests(tests)?;
        let lifecycle = Self {
            query,
            series,
            interval: Interval::parse(query.interval.as_deref())?,
            group,
            most_pairs: MAX_PAIRS,
        };
        let input = query.date_range.clone().unwrap_or_default();
        let periods = lifecycle.periods(now, None)?;
        if input.date_from.as_deref() != Some("all") {
            within_cells(STATUSES.len() * periods.starts.len(), LESS)?;
        }
        lifecycle.statement(uuid::Uuid::nil(), &periods)?;
        Ok(lifecycle)
    }

    fn periods(
        &self,
        now: &ZonedDateTime,
        earliest: Option<ZonedDateTime>,
    ) -> Result<Periods, QueryError> {
        let interval = self.interval;
        let input = self.query.date_range.clone().unwrap_or_default();
        let range = Range::new(&input, interval, now, earliest);
        let (first, last) = (align(&range.from, interval), align(&range.to, interval));
        let mut starts = Vec::new();
        let mut at = first.clone();
        while at <= last {
            if starts.len() == MAX_PERIODS {
                return Err(QueryError::new(format!(
                    "This range has more than {MAX_PERIODS} {}s: pick a longer interval or a shorter range.",
                    interval.as_str()
                )));
            }
            let next = shift(&at, interval, 1);
            starts.push(at);
            at = next;
        }
        // With exact dates PostHog shows only the periods that start within them.
        if range.explicit {
            let (from, to) = (second_ms(&range.from), second_ms(&range.to));
            starts.retain(|start| {
                let ms = start.timestamp().as_millisecond();
                ms >= from && ms <= to
            });
        }
        let read = (shift(&first, interval, -1), shift(&last, interval, 1));
        Ok(Periods {
            range,
            starts,
            read,
        })
    }

    pub async fn run(
        &self,
        db: &toasty::Db,
        project: uuid::Uuid,
        now: &ZonedDateTime,
    ) -> Result<Answer, Failure> {
        let input = self.query.date_range.clone().unwrap_or_default();
        let earliest = if input.date_from.as_deref() == Some("all") {
            let events: Vec<Option<String>> = (self.series.iter())
                .map(|series| series.event.clone())
                .collect();
            earliest(db, project, &events).await?
        } else {
            None
        };
        let periods = self.periods(now, earliest)?;
        let width = periods.starts.len();
        within_cells(STATUSES.len() * width, LESS)?;
        within_rows(STATUSES.len(), LESS)?;
        let interval = self.interval;
        let index: std::collections::HashMap<i64, usize> = (periods.starts.iter())
            .enumerate()
            .map(|(at, start)| (period(start, interval), at))
            .collect();
        let mut data = vec![vec![0.0; width]; STATUSES.len()];
        if width > 0 {
            let (sql, statement) = self.statement(project, &periods)?;
            let rows = (sql.binds)
                .query(
                    db,
                    &statement,
                    &[Type::I64, Type::I64, Type::I64, Type::I64],
                )
                .await?;
            within_pairs(rows.first().map_or(0, |row| row.int(0)), self.most_pairs)?;
            for row in &rows {
                let (Some(at), Some(status)) = (
                    row.optional_int(1).and_then(|period| index.get(&period)),
                    row.optional_int(2)
                        .and_then(|status| usize::try_from(status).ok()),
                ) else {
                    continue;
                };
                if let Some(cells) = data.get_mut(status) {
                    let actors = row.int(3) as f64;
                    cells[*at] = if status == 3 { -actors } else { actors };
                }
            }
        }

        let range = &periods.range;
        let labels: Vec<String> = (periods.starts.iter())
            .map(|start| dates::label(start, range))
            .collect();
        // PostHog adds the time of day to hours only, not to minutes.
        let days: Vec<String> = (periods.starts.iter())
            .map(|start| match interval {
                Interval::Hour => start.strftime("%Y-%m-%d %H:%M:%S").to_string(),
                _ => start.strftime("%Y-%m-%d").to_string(),
            })
            .collect();
        let first = &self.series[0];
        let results: Vec<Value> = STATUSES
            .iter()
            .zip(data)
            .map(|(status, data)| {
                json!({
                    "count": data.iter().sum::<f64>(),
                    "data": data,
                    "days": days,
                    "labels": labels,
                    "label": format!("{} - {status}", first.label),
                    "order": 0,
                    "custom_name": first.custom_name,
                    "status": status,
                })
            })
            .collect();
        let mut extra = Map::new();
        extra.insert("action_names".into(), json!({}));
        extra.insert(
            "resolved_date_range".into(),
            json!({
                "date_from": dates::iso(&range.from),
                "date_to": dates::iso(&range.to),
                "read_from": dates::iso(&periods.read.0),
            }),
        );
        Ok(Answer {
            results: Value::Array(results),
            interval,
            resolved: (range.from.clone(), range.to.clone()),
            compare: None,
            extra,
        })
    }

    /// Per shown period and status (0 new, 1 returning, 2 resurrecting, 3 dormant), its actors: `pairs, period,
    /// status, actors`; one row of `pairs` alone when there are none or they pass `most_pairs`.
    fn statement(
        &self,
        project: uuid::Uuid,
        periods: &Periods,
    ) -> Result<(Sql, String), QueryError> {
        let interval = self.interval;
        let mut sql = Sql::new(project);
        let (lower, upper) = (
            sql.binds.int(periods.read.0.timestamp().as_millisecond()),
            sql.binds.int(periods.read.1.timestamp().as_millisecond()),
        );
        let mut conditions = vec![
            "e.project_id = ?1".to_owned(),
            format!("e.timestamp_ms >= {lower}"),
            format!("e.timestamp_ms < {upper}"),
        ];
        // PostHog ANDs every series' event and filters, though it names the answer after the first.
        for series in &self.series {
            conditions.extend(series.condition(&mut sql));
        }
        // Personless events don't count: the key is looked for before the JSON is read.
        let key = sql.binds.text("\"$process_person_profile\"");
        let flag = sql.property("event", "$process_person_profile")?.text();
        conditions.push(format!(
            "(instr(e.properties, {key}) = 0 OR COALESCE({flag}, '') <> 'false')"
        ));
        let filters = std::iter::once(self.query.properties.as_ref())
            .chain(self.series.iter().map(|series| series.properties.as_ref()));
        for filters in filters.flatten() {
            conditions.extend(sql.condition(filters)?);
        }
        if let Some(index) = self.group {
            conditions.push(format!("NULLIF({}, '') IS NOT NULL", group_key("e", index)));
        }
        let bucket = period_sql(interval, "e.timestamp_ms");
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
        let created = |ms: &str| period_sql(interval, ms);
        let pairs = match (self.group, sql.person) {
            (Some(index), _) => format!(
                "x AS MATERIALIZED (SELECT {} AS who, {bucket} AS b {from} GROUP BY 1, 2), \
                 a AS MATERIALIZED (SELECT x.who AS who, {} AS cp, x.b AS b FROM x LEFT JOIN \"groups\" gc \
                 ON gc.project_id = ?1 AND gc.group_type_index = {index} AND gc.group_key = x.who GROUP BY 1, 3)",
                group_key("e", index),
                created("min(gc.created_at_ms)"),
            ),
            (None, true) => format!(
                "a AS MATERIALIZED (SELECT {ACTOR} AS who, {} AS cp, {bucket} AS b {from} GROUP BY 1, 3)",
                created("min(p.created_at_ms)"),
            ),
            (None, false) => format!(
                "x AS MATERIALIZED (SELECT e.distinct_id AS did, {bucket} AS b {from} GROUP BY 1, 2), \
                 a AS MATERIALIZED (SELECT {PAIR_ACTOR} AS who, {} AS cp, x.b AS b FROM x \
                 LEFT JOIN person_distinct_ids d ON d.project_id = ?1 AND d.distinct_id = x.did \
                 LEFT JOIN people p ON p.id = d.person_id GROUP BY 1, 3)",
                created("min(p.created_at_ms)"),
            ),
        };
        let shown =
            |start: Option<&ZonedDateTime>| start.map_or(0, |start| period(start, interval));
        let (first, last) = (
            sql.binds.int(shown(periods.starts.first())),
            sql.binds.int(shown(periods.starts.last())),
        );
        let most = sql.binds.int(self.most_pairs);
        // An actor's first active period is new when it is the one it was created in; each active period not
        // followed by another makes it dormant in the next.
        let statement = format!(
            "WITH {pairs}, v AS MATERIALIZED (SELECT count(*) AS n FROM a), \
             s AS MATERIALIZED (SELECT a.b AS b, a.cp AS cp, \
             lag(a.b) OVER (PARTITION BY a.who ORDER BY a.b) AS prev, \
             lead(a.b) OVER (PARTITION BY a.who ORDER BY a.b) AS next FROM v JOIN a ON v.n <= {most}), \
             c AS (SELECT t.p AS p, t.status AS status, count(*) AS k FROM (\
             SELECT s.b AS p, CASE WHEN s.prev IS NULL THEN (CASE WHEN s.cp = s.b THEN 0 ELSE 2 END) \
             WHEN s.prev = s.b - 1 THEN 1 ELSE 2 END AS status FROM s \
             UNION ALL SELECT s.b + 1 AS p, 3 AS status FROM s WHERE s.next IS NULL OR s.next <> s.b + 1\
             ) t WHERE t.p >= {first} AND t.p <= {last} GROUP BY 1, 2) \
             SELECT CAST(v.n AS INTEGER), CAST(c.p AS INTEGER), CAST(c.status AS INTEGER), CAST(c.k AS INTEGER) \
             FROM v LEFT JOIN c ON 1 = 1"
        );
        Ok((sql, statement))
    }
}

/// How a lifecycle or stickiness query that would answer too many numbers asks for fewer.
const LESS: &str = "Ask for a shorter date range or a longer interval.";

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::intake::writer::{EventWriter, NewEvent};

    /// The events index a named event's statement seeks, and the one (a prefix of two) all events seek.
    pub(in crate::query) const BY_EVENT: &str =
        "index_events_by_project_id_and_event_and_timestamp_ms_and_uuid_and_distinct_id";
    pub(in crate::query) const BY_TIME: &str = "index_events_by_project_id_and_timestamp_ms";

    /// Stores one `$pageview` per (distinct ID, ms) in `project` through the writer.
    pub(in crate::query) async fn store(
        db: &toasty::Db,
        project: uuid::Uuid,
        views: &[(&str, i64)],
    ) {
        let (writer, task) = EventWriter::start(db.clone(), 10_000);
        let batch = views
            .iter()
            .map(|(id, at)| {
                let mut properties = Map::new();
                let person = crate::persons::prepare("$pageview", &mut properties);
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: project,
                    event: "$pageview".to_owned(),
                    distinct_id: (*id).to_owned(),
                    timestamp_ms: *at,
                    received_at_ms: *at,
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

    fn at(text: &str) -> ZonedDateTime {
        text.parse::<jiff::Timestamp>()
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
    }

    /// The period numbers SQL computes are the ones Rust computes, and neighbours differ by one.
    #[tokio::test]
    async fn periods_in_sql_and_rust_agree() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let times = [
            "2019-12-31T23:59:59.999Z",
            "2020-01-01T00:00:00Z",
            "2020-02-29T13:30:00Z",
            "2020-03-01T00:00:00Z",
            "2026-12-05T08:15:00Z",
            "2026-12-06T00:00:00Z",
        ];
        for interval in [
            Interval::Minute,
            Interval::Hour,
            Interval::Day,
            Interval::Week,
            Interval::Month,
        ] {
            for text in times {
                let time = at(text);
                let rows = toasty::sql::query(format!(
                    "SELECT CAST({} AS INTEGER)",
                    period_sql(interval, "?1")
                ))
                .bind(time.timestamp().as_millisecond())
                .column_types([Type::I64])
                .exec(&mut db.clone())
                .await
                .unwrap();
                let toasty::stmt::Value::Record(record) = &rows[0] else {
                    panic!("no row")
                };
                assert_eq!(
                    record.fields[0],
                    toasty::stmt::Value::I64(period(&time, interval)),
                    "{interval:?} {text}"
                );
                let next = shift(&align(&time, interval), interval, 1);
                assert_eq!(
                    period(&next, interval),
                    period(&time, interval) + 1,
                    "{interval:?} {text}"
                );
            }
        }
        // Weeks start on Sunday: Saturday 2026-12-05 and Sunday 2026-12-06 are in different weeks.
        assert_eq!(
            period(&at("2026-12-06T00:00:00Z"), Interval::Week),
            period(&at("2026-12-05T23:59:59Z"), Interval::Week) + 1
        );
    }

    /// A statement holding exactly the bound's pairs answers; one past it is refused, naming both numbers.
    #[tokio::test]
    async fn pairs_bound_at_value_and_one_past() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let noon = at("2026-01-01T12:00:00Z").timestamp().as_millisecond();
        store(
            &db,
            project,
            &[("a", noon), ("b", noon), ("c", noon), ("c", noon + 1)],
        )
        .await;
        let query: LifecycleQuery = serde_json::from_value(json!({
            "kind": "LifecycleQuery",
            "series": [{ "kind": "EventsNode", "event": "$pageview" }],
            "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-01" },
        }))
        .unwrap();
        let now = at("2026-01-02T00:00:00Z");
        let mut lifecycle = Lifecycle::new(&query, &now).unwrap();
        lifecycle.most_pairs = 3;
        let answer = lifecycle.run(&db, project, &now).await.ok().unwrap();
        assert_eq!(answer.results[0]["data"], json!([3.0]));
        lifecycle.most_pairs = 2;
        match lifecycle.run(&db, project, &now).await {
            Err(Failure::Invalid(QueryError(detail))) => assert_eq!(
                detail,
                "The query holds 3 actor and period pairs; one query can hold at most 2. Ask for a shorter date \
                 range, a longer interval, or fewer events."
            ),
            _ => panic!("3 pairs past a bound of 2 answered"),
        }
        // Past the bound the statement answers the count alone: the pairs are never walked.
        let periods = lifecycle.periods(&now, None).unwrap();
        let (sql, statement) = lifecycle.statement(project, &periods).unwrap();
        let types = [Type::I64, Type::I64, Type::I64, Type::I64];
        let rows = sql.binds.query(&db, &statement, &types).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].int(0), rows[0].optional_int(1)), (3, None));
    }

    /// A named event's statement seeks its events by project, event and time; all events by project and time.
    #[tokio::test]
    async fn statements_seek_the_events_of_the_range() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let now = at("2026-12-05T00:00:00Z");
        let person =
            json!([{ "key": "plan", "value": ["pro"], "operator": "exact", "type": "person" }]);
        let browser = json!([{ "key": "$browser", "value": ["Chrome"], "operator": "exact" }]);
        for (event, properties, index) in [
            (json!("$pageview"), Value::Null, BY_EVENT),
            (json!("$pageview"), person, BY_EVENT),
            (json!("$pageview"), browser, BY_EVENT),
            (Value::Null, Value::Null, BY_TIME),
        ] {
            let query: LifecycleQuery = serde_json::from_value(json!({
                "series": [{ "kind": "EventsNode", "event": event }],
                "dateRange": { "date_from": "-30d" },
                "properties": properties,
            }))
            .unwrap();
            let lifecycle = Lifecycle::new(&query, &now).unwrap();
            let periods = lifecycle.periods(&now, None).unwrap();
            let (sql, statement) = lifecycle.statement(uuid::Uuid::now_v7(), &periods).unwrap();
            let plan = sql.binds.plan(&db, &statement).await;
            let seeks =
                (plan.iter()).any(|step| step.starts_with("SEARCH e ") && step.contains(index));
            assert!(seeks, "{statement}\n{plan:#?}");
        }
    }
}
