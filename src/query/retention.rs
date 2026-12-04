//! `RetentionQuery`: of the actors who did the start event in a period, how many came back in each
//! later one, as PostHog's retention runner counts them (docs/compat/query.md §9).

use std::collections::BTreeMap;

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range, align, shift};
use super::filters::{OTHER_VALUE, Sql, group_key, pattern_tests, within_pattern_tests};
use super::trends::{BreakdownFilter, earliest, stored_filter};
use super::web::view_column;
use super::{
    Answer, Failure, MAX_ANSWER_COUNTS, MAX_ANSWER_ROWS, QueryError, within_counts, within_rows,
};

#[cfg(test)]
mod before;

const DEFAULT_INTERVALS: usize = 8;
const MAX_INTERVALS: usize = 100;
const MAX_COHORTS: usize = 10_000;
const DEFAULT_BREAKDOWN_LIMIT: usize = 25;
/// An event's actor without a group: its person, or its distinct ID when it has none.
const WHO: &str = "COALESCE(d.person_id, 'd:' || e.distinct_id)";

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

/// A checked retention query, ready to count once it has a turn.
pub struct Retention<'a> {
    query: &'a RetentionQuery,
    group: Option<i64>,
    /// First-time retention; `Some(true)` when the first event ever must match the start's filters.
    first_time: Option<bool>,
    interval: Interval,
    period: &'static str,
    total: usize,
    cumulative: bool,
    target: Entity,
    returning: Entity,
    breakdown: Option<(String, String, Option<i64>)>,
    limit: usize,
}

impl<'a> Retention<'a> {
    /// Checks `query`, its filters and, unless it starts at the first event, its range: all it can be refused for
    /// before it reads.
    pub fn new(query: &'a RetentionQuery, now: &ZonedDateTime) -> Result<Self, QueryError> {
        let filter = &query.retention_filter;
        let group = query.aggregation_group_type_index;
        if let Some(index) = group
            && !(0..crate::groups::MAX_GROUP_TYPES).contains(&index)
        {
            return Err(QueryError::new(format!(
                "aggregation_group_type_index {index} isn't one of 0 to 4."
            )));
        }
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
            ));
        }
        let first_time = match filter.kind.as_deref() {
            None | Some("retention_recurring") => None,
            Some("retention_first_time") => Some(false),
            Some("retention_first_ever_occurrence") => Some(true),
            Some(other) => {
                return Err(QueryError::new(format!(
                    "The {other:?} retention type isn't supported."
                )));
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
                )));
            }
        };
        let total = filter.total.unwrap_or(DEFAULT_INTERVALS);
        if total == 0 || total > MAX_INTERVALS {
            return Err(QueryError::new(format!(
                "Retention has 1 to {MAX_INTERVALS} intervals."
            )));
        }
        let retention = Self {
            query,
            group,
            first_time,
            interval,
            period,
            total,
            cumulative: filter.cumulative == Some(true),
            target: entity(filter.target.as_ref())?,
            returning: entity(filter.returning.as_ref())?,
            breakdown: first_breakdown(query.breakdown_filter.as_ref())?,
            limit: super::breakdown_limit(
                (query.breakdown_filter.as_ref()).and_then(|filter| filter.breakdown_limit),
                DEFAULT_BREAKDOWN_LIMIT,
            )?,
        };
        // The query's filters apply to the range's events and, for first-time starts, to every start event too.
        let tests = 2 * pattern_tests(query.properties.as_ref())
            + pattern_tests(retention.target.properties.as_ref())
            + pattern_tests(retention.returning.properties.as_ref());
        within_pattern_tests(tests)?;
        let input = query.date_range.clone().unwrap_or_default();
        if input.date_from.as_deref() != Some("all") {
            retention.cohorts(now, None)?;
        }
        let probe = Counting {
            retention: &retention,
            project: uuid::Uuid::nil(),
            millis: (0, 1),
            first: 0,
            cohorts: 1,
            views: true,
        };
        probe.statement()?;
        Ok(retention)
    }

    /// The same entity starts and returns: one condition, so Turso seeks the event index once.
    fn same(&self) -> bool {
        self.target.event.is_some()
            && self.target.event == self.returning.event
            && self.target.properties == self.returning.properties
    }

    /// The cohorts' first period, the end of the last, and how many there are: whole periods from `date_from` up to
    /// the end of the period holding `date_to`.
    fn cohorts(
        &self,
        now: &ZonedDateTime,
        earliest: Option<ZonedDateTime>,
    ) -> Result<(ZonedDateTime, ZonedDateTime, usize), QueryError> {
        let interval = self.interval;
        let input = self.query.date_range.clone().unwrap_or_default();
        let range = Range::new(&input, interval, now, earliest);
        let end = shift(&align(&range.to, interval), interval, 1);
        let start = if input.date_from.is_some() {
            align(&range.from, interval)
        } else {
            align(&shift(&end, interval, -(self.total as i64)), interval)
        };
        let count = (period(&end, interval) - period(&start, interval)).max(0);
        if count > MAX_COHORTS as i64 {
            return Err(QueryError::new(format!(
                "This range has {count} retention cohorts; it can have at most {MAX_COHORTS}."
            )));
        }
        Ok((start, end, count as usize))
    }

    pub async fn run(
        &self,
        db: &toasty::Db,
        web: &crate::web::Fill,
        project: uuid::Uuid,
        now: &ZonedDateTime,
    ) -> Result<Answer, Failure> {
        let input = self.query.date_range.clone().unwrap_or_default();
        let earliest = if input.date_from.as_deref() == Some("all") {
            earliest(db, project, std::slice::from_ref(&self.target.event)).await?
        } else {
            None
        };
        let (start, end, cohorts) = self.cohorts(now, earliest)?;
        let (total, limit) = (self.total, self.limit);
        let less = "Ask for a shorter date range, a longer period, fewer intervals or a lower `breakdown_limit`.";
        if self.breakdown.is_none() {
            within_counts(cohorts * total, less)?;
            within_rows(cohorts, less)?;
        }
        let counting = Counting {
            retention: self,
            project,
            millis: (
                start.timestamp().as_millisecond(),
                end.timestamp().as_millisecond(),
            ),
            first: period(&start, self.interval),
            cohorts,
            views: web.rebuilding().is_none(),
        };
        let (sql, statement) = counting.statement()?;
        let types = [Type::I64, Type::I64, Type::I64, Type::I64, Type::String];
        let rows = sql.binds.query(db, &statement, &types).await?;

        // The blocks: the kept values in rank order, then Other when a value was left out.
        let ranked: BTreeMap<i64, String> = rows
            .iter()
            .filter(|row| row.int(1) < 0)
            .map(|row| (row.int(0), row.text(4)))
            .collect();
        let mut blocks: Vec<String> = ranked
            .range(1..=limit as i64)
            .map(|(_, value)| value.clone())
            .collect();
        if ranked.contains_key(&(limit as i64 + 1)) {
            blocks.push(OTHER_VALUE.to_owned());
        }
        if self.breakdown.is_none() {
            blocks = vec![String::new()];
        }
        within_counts(blocks.len() * cohorts * total, less)?;
        within_rows(blocks.len() * cohorts, less)?;
        let mut counts = vec![vec![0.0; total]; blocks.len() * cohorts];
        for row in rows.iter().filter(|row| row.int(1) >= 0) {
            let (Ok(block), Ok(cohort), Ok(offset)) = (
                usize::try_from(row.int(0) - 1),
                usize::try_from(row.int(1)),
                usize::try_from(row.int(2)),
            ) else {
                continue;
            };
            if block >= blocks.len() || cohort >= cohorts || offset >= total {
                continue;
            }
            let cells = &mut counts[block * cohorts + cohort];
            let actors = row.int(3) as f64;
            if self.cumulative {
                cells[..=offset].iter_mut().for_each(|cell| *cell += actors);
            } else {
                cells[offset] += actors;
            }
        }

        let period_name = self.period;
        let has_breakdown = self.breakdown.is_some();
        let mut dates = Vec::with_capacity(cohorts);
        let mut cohort = start.clone();
        for _ in 0..cohorts {
            dates.push(dates::iso(&cohort));
            cohort = shift(&cohort, self.interval, 1);
        }
        let results: Vec<Value> = blocks
            .iter()
            .enumerate()
            .flat_map(|(block, value)| {
                let (counts, dates) = (&counts, &dates);
                (0..cohorts).map(move |at| {
                    json!({
                        "breakdown_value": if has_breakdown { json!(value) } else { Value::Null },
                        "date": dates[at],
                        "label": format!("{period_name} {at}"),
                        "values": counts[block * cohorts + at].iter().enumerate().map(|(offset, count)| json!({
                            "aggregation_value": null,
                            "count": count,
                            "label": format!("{period_name} {offset}"),
                        })).collect::<Vec<_>>(),
                    })
                })
            })
            .collect();
        let mut extra = Map::new();
        extra.insert("error".into(), Value::Null);
        Ok(Answer {
            results: Value::Array(results),
            interval: self.interval,
            resolved: (start, end),
            compare: None,
            extra,
        })
    }
}

/// A period's number: hours, days or months since 1970, or weeks from Sunday 1970-01-04.
fn period(time: &ZonedDateTime, interval: Interval) -> i64 {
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
fn period_sql(interval: Interval, ms: &str) -> String {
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

/// Where a branch reads its events: `events`, or `web_views` (its `$screen` rows when `true`).
#[derive(Clone, Copy)]
enum Table {
    Events,
    Views(bool),
}

/// The parts of a branch's `SELECT`: its actor, value and period expressions, and its `FROM … WHERE …`.
struct Branch {
    who: String,
    value: String,
    period: String,
    starts: String,
    returns: String,
    from: String,
}

/// One run's counting statement over the cohorts from `millis.0` to `millis.1`, the first numbered `first`.
struct Counting<'a> {
    retention: &'a Retention<'a>,
    project: uuid::Uuid,
    millis: (i64, i64),
    first: i64,
    cohorts: usize,
    /// No fill runs, so `web_views` holds every pageview and screen.
    views: bool,
}

impl Counting<'_> {
    fn actor(&self) -> String {
        match self.retention.group {
            Some(index) => group_key("e", index),
            None => WHO.to_owned(),
        }
    }

    /// The breakdown value of an event, `''` without a breakdown.
    fn value(&self, sql: &mut Sql) -> Result<String, QueryError> {
        Ok(match &self.retention.breakdown {
            None => "''".to_owned(),
            Some((_, key, Some(index))) => {
                format!("COALESCE({}, '')", sql.group_property(*index, key)?.text())
            }
            Some((kind, key, None)) => format!("COALESCE({}, '')", sql.whole_text(kind, key)?),
        })
    }

    /// The range's events named `name` (every event when `None`), from `table`: per event its actor, value, period
    /// from the first cohort, and whether it starts and returns.
    fn rows(
        &self,
        sql: &mut Sql,
        name: Option<&str>,
        table: Table,
        (from, end): (&str, &str),
    ) -> Result<Branch, QueryError> {
        let retention = self.retention;
        let range = format!(" AND x.timestamp_ms >= {from} AND x.timestamp_ms < {end}");
        let (source, which) = point(sql, table, name, &range);
        let mut conditions = vec!["e.project_id = ?1".to_owned()];
        conditions.extend(which);
        conditions.push(format!(
            "e.timestamp_ms >= {from} AND e.timestamp_ms < {end}"
        ));
        let flag = |condition: &str| format!("(CASE WHEN {condition} THEN 1 ELSE 0 END)");
        let (starts, returns) = if retention.first_time.is_some() {
            let back = matches(sql, &retention.returning, name)?;
            conditions.push(format!("({back})"));
            ("0".to_owned(), "1".to_owned())
        } else if retention.same() {
            let start = matches(sql, &retention.target, name)?;
            conditions.push(format!("({start})"));
            ("1".to_owned(), "1".to_owned())
        } else {
            let start = matches(sql, &retention.target, name)?;
            let back = matches(sql, &retention.returning, name)?;
            conditions.push(format!("(({start}) OR ({back}))"));
            (flag(&start), flag(&back))
        };
        if let Some(filters) = &retention.query.properties
            && let Some(global) = sql.condition(filters)?
        {
            conditions.push(format!("({global})"));
        }
        let who = self.actor();
        if retention.group.is_some() {
            conditions.push(format!("NULLIF({who}, '') IS NOT NULL"));
        }
        let value = self.value(sql)?;
        Ok(Branch {
            period: format!(
                "({} - {})",
                period_sql(retention.interval, "e.timestamp_ms"),
                self.first
            ),
            from: format!(
                "FROM {source} e {} WHERE {}",
                joins(sql),
                conditions.join(" AND ")
            ),
            who,
            value,
            starts,
            returns,
        })
    }

    /// First-time starts in the range, from `table`: each actor's first start event ever (matching the start's
    /// filters unless they must match it), kept when it matches them.
    fn firsts(
        &self,
        sql: &mut Sql,
        table: Table,
        (from, end): (&str, &str),
    ) -> Result<String, QueryError> {
        let retention = self.retention;
        let (source, which) = point(sql, table, retention.target.event.as_deref(), "");
        let who = self.actor();
        let mut conditions = vec!["e.project_id = ?1".to_owned()];
        if retention.group.is_some() {
            conditions.push(format!("NULLIF({who}, '') IS NOT NULL"));
        }
        conditions.extend(which);
        let matching = match &retention.target.properties {
            Some(filters) => sql.condition(filters)?,
            None => None,
        };
        if let Some(filters) = &retention.query.properties
            && let Some(global) = sql.condition(filters)?
        {
            conditions.push(format!("({global})"));
        }
        let keep = match (retention.first_time, matching) {
            (Some(true), Some(matching)) => {
                format!("min(CASE WHEN {matching} THEN e.timestamp_ms END)")
            }
            (_, matching) => {
                conditions.extend(matching.map(|matching| format!("({matching})")));
                "min(e.timestamp_ms)".to_owned()
            }
        };
        let value = self.value(sql)?;
        Ok(format!(
            "SELECT who, v, ({} - {}) AS p, 1 AS s, 0 AS r FROM (SELECT {who} AS who, {value} AS v, \
             min(e.timestamp_ms) AS anchor, {keep} AS keep FROM {source} e {} WHERE {} GROUP BY 1, 2) \
             WHERE keep = anchor AND anchor >= {from} AND anchor < {end}",
            period_sql(retention.interval, "anchor"),
            self.first,
            joins(sql),
            conditions.join(" AND "),
        ))
    }

    /// Where the events named `name` are read: `web_views` for `$pageview` and `$screen` when no fill runs and no
    /// group is the actor, if `build` reads event JSON from `events` and none from `web_views`.
    fn table(
        &self,
        name: Option<&str>,
        build: impl Fn(&mut Sql, Table) -> Result<String, QueryError>,
    ) -> Result<Table, QueryError> {
        let reads_json = |table| {
            let mut probe = Sql::new(self.project);
            let statement = build(&mut probe, table)?;
            Ok::<_, QueryError>(probe.events || statement.contains("e.properties"))
        };
        let on_events = reads_json(Table::Events)?;
        let screen = match name {
            Some("$pageview") => false,
            Some("$screen") => true,
            _ => return Ok(Table::Events),
        };
        if !self.views || self.retention.group.is_some() || !on_events {
            return Ok(Table::Events);
        }
        Ok(match reads_json(Table::Views(screen)) {
            Ok(false) => Table::Views(screen),
            _ => Table::Events,
        })
    }

    /// The counting statement. Its rows are (rank, cohort, offset, actors, ''), the rank one past the kept values for
    /// Other, or the furthest offset when cumulative; then (rank, -1, -1, 0, value) per ranked value.
    fn statement(&self) -> Result<(Sql, String), QueryError> {
        let retention = self.retention;
        let mut sql = Sql::new(self.project);
        let (from, end) = (sql.binds.int(self.millis.0), sql.binds.int(self.millis.1));
        let range = (from.as_str(), end.as_str());
        let names: Vec<Option<&str>> = match (
            retention.target.event.as_deref(),
            retention.returning.event.as_deref(),
        ) {
            _ if retention.first_time.is_some() => vec![retention.returning.event.as_deref()],
            (Some(start), Some(back)) if start != back => vec![Some(start), Some(back)],
            (Some(start), Some(_)) => vec![Some(start)],
            _ => vec![None],
        };
        let mut branches = Vec::new();
        for name in names {
            let table = self.table(name, |sql, table| {
                let branch = self.rows(sql, name, table, ("0", "0"))?;
                Ok(format!("{} {} {}", branch.who, branch.value, branch.from))
            })?;
            branches.push(self.rows(&mut sql, name, table, range)?);
        }
        // Per actor and value: how many periods it starts in, and its periods as p * 4 + starts * 2 + returns.
        let per_actor = if retention.first_time.is_none() && retention.same() {
            let Branch {
                who,
                value,
                period,
                from,
                ..
            } = &branches[0];
            format!(
                "SELECT {who} AS who, {value} AS v, count(DISTINCT {period}) AS n, \
                 json_group_array(DISTINCT {period} * 4 + 3) AS ps {from} GROUP BY 1, 2"
            )
        } else {
            let mut union: Vec<String> = branches
                .iter()
                .map(|branch| {
                    format!(
                        "SELECT {} AS who, {} AS v, {} AS p, {} AS s, {} AS r {}",
                        branch.who,
                        branch.value,
                        branch.period,
                        branch.starts,
                        branch.returns,
                        branch.from
                    )
                })
                .collect();
            if retention.first_time.is_some() {
                let name = retention.target.event.as_deref();
                let table = self.table(name, |sql, table| self.firsts(sql, table, ("0", "0")))?;
                union.push(self.firsts(&mut sql, table, range)?);
            }
            format!(
                "SELECT who, v, sum(s) AS n, json_group_array(p * 4 + s * 2 + r) AS ps FROM \
                 (SELECT who, v, p, max(s) AS s, max(r) AS r FROM ({}) GROUP BY 1, 2, 3) GROUP BY 1, 2",
                union.join(" UNION ALL ")
            )
        };
        let (limit, total) = (retention.limit, retention.total);
        let cells = self.cohorts * total;
        let most_blocks = MAX_ANSWER_COUNTS
            .checked_div(cells)
            .map_or(limit + 1, |most| most.min(MAX_ANSWER_ROWS / self.cohorts));
        let (who, by_start) = if retention.cumulative {
            ("who, v, ", "")
        } else {
            ("", ", b.value / 4 - a.value / 4")
        };
        let pairs = format!(
            "FROM x, json_each(x.ps) a, json_each(x.ps) b WHERE a.value / 2 % 2 = 1 AND (b.value = a.value \
             OR (b.value % 2 = 1 AND b.value / 4 > a.value / 4 AND b.value / 4 < a.value / 4 + {total}))"
        );
        let counts = if retention.cumulative {
            format!(
                "SELECT k, c, m, count(*), '' FROM (SELECT x.k AS k, a.value / 4 AS c, \
                 max(b.value / 4 - a.value / 4) AS m {pairs} GROUP BY x.who, x.v, a.value) GROUP BY 1, 2, 3"
            )
        } else {
            format!("SELECT x.k, a.value / 4{by_start}, count(*), '' {pairs} GROUP BY 1, 2, 3")
        };
        // Past the bounds `x` is empty; the ranks join inside `q`, since an outer `UNION ALL` arm computes `g` again.
        let statement = format!(
            "WITH g AS MATERIALIZED ({per_actor}), \
             top AS MATERIALIZED (SELECT v, row_number() OVER (ORDER BY sum(n) DESC, v) AS rank FROM g \
             GROUP BY v HAVING sum(n) > 0 ORDER BY 2 LIMIT {other}), \
             x AS MATERIALIZED (SELECT {who}COALESCE((SELECT rank FROM top WHERE top.v = g.v \
             AND top.rank <= {limit}), {other}) AS k, ps FROM g \
             WHERE n > 0 AND (SELECT count(*) FROM top) <= {most_blocks}), \
             q AS MATERIALIZED ({counts} UNION ALL SELECT rank, -1, -1, 0, v FROM top) SELECT * FROM q",
            other = limit + 1,
        );
        Ok((sql, statement))
    }
}

/// Points `sql` at `table` for the events named `name`: the table and the condition its rows meet; `range` narrows
/// the `web_views x` rows a filter reads its values from.
fn point(
    sql: &mut Sql,
    table: Table,
    name: Option<&str>,
    range: &str,
) -> (&'static str, Option<String>) {
    sql.person = false;
    sql.groups.clear();
    sql.events = false;
    match table {
        Table::Views(screen) => {
            let screen = i64::from(screen);
            sql.columns = Some(|key| view_column("e", key));
            sql.stored_filter = Some(stored_filter);
            sql.values_from = Some((
                |key| view_column("x", key),
                format!("web_views x WHERE x.project_id = ?1 AND x.screen = {screen}{range}"),
            ));
            ("web_views", Some(format!("e.screen = {screen}")))
        }
        Table::Events => {
            sql.columns = None;
            sql.stored_filter = None;
            sql.values_from = None;
            let which = name.map(|name| format!("e.event = {}", sql.binds.text(name)));
            ("events", which)
        }
    }
}

fn joins(sql: &Sql) -> String {
    let person = if sql.person {
        " LEFT JOIN people p ON p.id = d.person_id"
    } else {
        ""
    };
    format!(
        "LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id{person}{}",
        sql.group_joins("e")
    )
}

/// The condition an entity's events meet on the branch of the events named `branch` (every event when `None`).
fn matches(sql: &mut Sql, entity: &Entity, branch: Option<&str>) -> Result<String, QueryError> {
    let mut parts = Vec::new();
    match (&entity.event, branch) {
        (Some(event), None) => parts.push(format!("e.event = {}", sql.binds.text(event))),
        (Some(event), Some(branch)) if event != branch => return Ok("0".to_owned()),
        _ => {}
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::trends::tests::{
        Dice, HOUR, T0, VIEW_KEYS, behind, filter, mean_values, operations, store,
    };
    use crate::web::Fill;

    /// The answer of `query`: by the statement with `fill`, or as retention was counted before when `None`.
    async fn answer(
        db: &toasty::Db,
        fill: Option<&Fill>,
        project: uuid::Uuid,
        query: &Value,
    ) -> Value {
        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let parsed: RetentionQuery = serde_json::from_value(query.clone()).unwrap();
        let answer = match fill {
            Some(fill) => match Retention::new(&parsed, &now) {
                Ok(retention) => retention.run(db, fill, project, &now).await,
                Err(error) => Err(error.into()),
            },
            None => before::run(db, project, &parsed, &now).await,
        };
        match answer {
            Ok(answer) => json!({ "results": answer.results, "extra": answer.extra }),
            Err(Failure::Invalid(_)) => json!({ "invalid": true }),
            Err(Failure::Database(error)) => json!({ "database": error.to_string() }),
            Err(Failure::Rebuilding(percent)) => json!({ "rebuilding": percent }),
            Err(Failure::Busy) => json!({ "busy": true }),
        }
    }

    /// Whether `query`'s statement reads `web_views` when no fill runs.
    fn routed(query: &Value) -> bool {
        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let parsed: RetentionQuery = serde_json::from_value(query.clone()).unwrap();
        let Ok(retention) = Retention::new(&parsed, &now) else {
            return false;
        };
        let counting = Counting {
            retention: &retention,
            project: uuid::Uuid::nil(),
            millis: (0, 1),
            first: 0,
            cohorts: 1,
            views: true,
        };
        counting
            .statement()
            .is_ok_and(|(_, statement)| statement.contains("FROM web_views e"))
    }

    fn counted(results: &Value) -> bool {
        results.as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["values"].as_array().is_some_and(|values| {
                    values[1..]
                        .iter()
                        .any(|value| value["count"].as_f64() > Some(0.0))
                })
            })
        })
    }

    /// Retention answers as it was counted before values were ranked in SQL, from `events` and from `web_views`: over
    /// generated events with mean property values, merged persons and groups, for every column key as a breakdown,
    /// every period and type, cumulative or not, with filters on either entity or the whole query and small limits.
    #[tokio::test]
    async fn retention_answers_as_before_from_events_and_from_views() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let mut dice = Dice(31);
        let mut values = mean_values();
        values.extend([
            Some(json!("x".repeat(2_046))),
            Some(json!(format!("z{}", "é".repeat(1_024)))),
            Some(json!("w".repeat(2_050))),
        ]);
        let ids = [
            "u0", "u1", "u2", "u3", "u4", "a0", "a1", "a2", "solo", "ghost", "g",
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
        for _ in 0..700 {
            let event = match dice.below(20) {
                0..=9 => "$pageview",
                10..=12 => "$screen",
                13..=15 => "signup",
                16..=17 => "purchase",
                _ => "$autocapture",
            };
            let id = *dice.pick(&ids);
            // Mostly a few weeks around T0, some months before and after.
            let at = if dice.below(8) == 0 {
                T0 + (dice.below(200 * 24) as i64 - 100 * 24) * HOUR
            } else {
                T0 + (dice.below(40 * 24) as i64 - 20 * 24) * HOUR
            } + dice.below(60) as i64 * 60_000;
            let mut properties = Map::new();
            for key in VIEW_KEYS {
                if dice.below(3) > 0
                    && let Some(value) = dice.pick(&values)
                {
                    properties.insert(key.to_owned(), value.clone());
                }
            }
            if dice.below(2) == 0 {
                properties.insert(
                    "$pathname".to_owned(),
                    json!(dice.pick(&["/", "/a", "/b", "/pricing"])),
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

        let entity = |event: Option<&str>, properties: Value| {
            let mut entity = json!({ "id": event, "type": "events" });
            if !properties.is_null() {
                entity["properties"] = properties;
            }
            entity
        };
        let ranges = [
            (
                "Hour",
                json!({ "date_from": "2025-12-30", "date_to": "2026-01-03" }),
            ),
            (
                "Day",
                json!({ "date_from": "2025-12-10", "date_to": "2026-01-25" }),
            ),
            (
                "Week",
                json!({ "date_from": "2025-11-01", "date_to": "2026-02-15" }),
            ),
            (
                "Month",
                json!({ "date_from": "2025-08-01", "date_to": "2026-04-30" }),
            ),
        ];
        let retention = |period: &str, range: &Value, target: Value, returning: Value| {
            json!({
                "kind": "RetentionQuery",
                "dateRange": range,
                "retentionFilter": {
                    "period": period,
                    "totalIntervals": 6,
                    "targetEntity": target,
                    "returningEntity": returning,
                },
            })
        };
        let mut cases = Vec::new();
        // Every key as the breakdown of `$pageview` (`$screen` for every third), each period, some limits.
        for (n, key) in VIEW_KEYS.iter().enumerate() {
            let event = if n % 3 == 2 { "$screen" } else { "$pageview" };
            let (period, range) = &ranges[n % 4];
            let mut case = retention(
                period,
                range,
                entity(Some(event), Value::Null),
                entity(Some(event), Value::Null),
            );
            case["breakdownFilter"] = json!({ "breakdown": key, "breakdown_limit": 1 + n % 5 });
            if n % 2 == 1 {
                case["retentionFilter"]["cumulative"] = json!(true);
            }
            cases.push(case);
        }
        // Every operation on `$pathname` and `$browser`, as the start's filter or the query's.
        for key in ["$pathname", "$browser"] {
            for (m, (operator, value)) in operations().iter().enumerate() {
                let condition = json!([filter(key, operator, value)]);
                let (period, range) = &ranges[1 + m % 2];
                let mut case = if m % 2 == 0 {
                    let start = entity(Some("$pageview"), condition.clone());
                    retention(period, range, start.clone(), start)
                } else {
                    let start = entity(Some("$pageview"), Value::Null);
                    let mut case = retention(period, range, start.clone(), start);
                    case["properties"] = condition;
                    case
                };
                if m % 3 == 0 {
                    case["breakdownFilter"] = json!({ "breakdown": key, "breakdown_limit": 2 });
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
            Some("$pageview"),
            Some("$screen"),
            Some("signup"),
            Some("purchase"),
            None,
        ];
        for _ in 0..120 {
            let side = |dice: &mut Dice| {
                let properties = match dice.below(6) {
                    0 | 1 => json!([filters(dice)]),
                    2 => json!([person.clone()]),
                    _ => Value::Null,
                };
                entity(*dice.pick(&events), properties)
            };
            let target = side(&mut dice);
            let returning = if dice.below(2) == 0 {
                target.clone()
            } else {
                side(&mut dice)
            };
            let (period, range) = dice.pick(&ranges).clone();
            let range = match dice.below(8) {
                0 => json!({ "date_from": "all" }),
                1 => Value::Null,
                _ => range,
            };
            let mut case = retention(period, &range, target, returning);
            let options = &mut case["retentionFilter"];
            options["totalIntervals"] = json!(1 + dice.below(10));
            options["retentionType"] = json!(dice.pick(&[
                "retention_recurring",
                "retention_recurring",
                "retention_first_time",
                "retention_first_ever_occurrence",
            ]));
            if dice.below(3) == 0 {
                options["cumulative"] = json!(true);
            }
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
                2 => json!({ "breakdown": column }),
                3 => json!({ "breakdown": "plan", "breakdown_type": "person" }),
                4 => {
                    json!({ "breakdown": "name", "breakdown_type": "group", "breakdown_group_type_index": 0 })
                }
                _ => Value::Null,
            };
            if dice.below(8) == 0 {
                case["aggregation_group_type_index"] = json!(0);
            }
            cases.push(case);
        }

        let (stale, current) = (behind(), Fill::default());
        let (mut views, mut nonzero) = (0, 0);
        for case in &cases {
            let before = answer(&db, None, project, case).await;
            assert_eq!(
                answer(&db, Some(&stale), project, case).await,
                before,
                "{case}"
            );
            let from_views = answer(&db, Some(&current), project, case).await;
            assert_eq!(from_views, before, "{case}");
            if counted(&from_views["results"]) {
                nonzero += 1;
            }
            if routed(case) {
                views += 1;
            }
        }
        // A good share reads `web_views`, and most answers count someone returning.
        assert!(views * 4 > cases.len(), "{views} of {}", cases.len());
        assert!(nonzero * 2 > cases.len(), "{nonzero} of {}", cases.len());
    }

    /// The statement returns the kept values' counts and Other's, not every value's: 300 paths, 3 kept.
    #[tokio::test]
    async fn the_statement_returns_only_what_the_answer_keeps() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let sent = (0..900)
            .map(|n| {
                let properties = json!({ "$pathname": format!("/p{}", n % 300) });
                let at = T0 + (n % 5) as i64 * 24 * HOUR;
                (
                    "$pageview".to_owned(),
                    format!("u{}", n % 40),
                    properties,
                    at,
                )
            })
            .collect();
        store(&db, project, sent).await;
        let query: RetentionQuery = serde_json::from_value(json!({
            "kind": "RetentionQuery",
            "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-05" },
            "retentionFilter": { "period": "Day", "totalIntervals": 5 },
            "breakdownFilter": { "breakdown": "$pathname", "breakdown_limit": 3 },
        }))
        .unwrap();
        let now = ZonedDateTime::now().with_time_zone(jiff::tz::TimeZone::UTC);
        let retention = Retention::new(&query, &now).unwrap();
        for views in [false, true] {
            let counting = Counting {
                retention: &retention,
                project,
                millis: (T0, T0 + 5 * 24 * HOUR),
                first: T0 / (24 * HOUR),
                cohorts: 5,
                views,
            };
            let (sql, statement) = counting.statement().unwrap();
            let types = [Type::I64, Type::I64, Type::I64, Type::I64, Type::String];
            let rows = sql.binds.query(&db, &statement, &types).await.unwrap();
            let ranks = rows.iter().filter(|row| row.int(1) < 0).count();
            assert_eq!(ranks, 4, "3 kept and one for Other");
            assert!(rows.len() <= ranks + 4 * 5 * 5, "{}", rows.len());
            let fill = if views { Fill::default() } else { behind() };
            let Ok(answer) = retention.run(&db, &fill, project, &now).await else {
                panic!("refused");
            };
            let blocks: Vec<&Value> = answer
                .results
                .as_array()
                .unwrap()
                .iter()
                .step_by(5)
                .collect();
            let values: Vec<&str> = blocks
                .iter()
                .map(|row| row["breakdown_value"].as_str().unwrap())
                .collect();
            assert_eq!(values.len(), 4, "{values:?}");
            assert_eq!(values[3], OTHER_VALUE);
        }
    }
}
