//! `WebOverviewQuery` and `WebStatsTableQuery`: visitors, views, sessions, duration and bounce, as PostHog's web
//! analytics counts them (docs/compat/query.md §10), from the `web_views` and `web_sessions` tables (`crate::web`).

use std::collections::BTreeMap;

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range};
use super::filters::Sql;
use super::trends::CompareFilter;
use super::{Answer, Failure, QueryError};
use crate::api::rows::Binds;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 50_000;

#[derive(Debug, Deserialize)]
pub struct WebQuery {
    #[serde(default)]
    pub properties: Option<Value>,
    #[serde(rename = "dateRange", default)]
    pub date_range: Option<DateRangeInput>,
    #[serde(default)]
    pub interval: Option<String>,
    #[serde(rename = "compareFilter", default)]
    pub compare_filter: Option<CompareFilter>,
    #[serde(rename = "conversionGoal", default)]
    pub conversion_goal: Option<Value>,
    #[serde(rename = "breakdownBy", default)]
    pub breakdown_by: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(rename = "includeBounceRate", default)]
    pub include_bounce_rate: Option<bool>,
    #[serde(rename = "includeTrafficMetrics", default)]
    pub include_traffic_metrics: Option<bool>,
    #[serde(rename = "orderBy", default)]
    pub order_by: Option<Vec<String>>,
}

/// A breakdown's value in SQL, whether it is the session's (`s`) rather than the view's (`v`), and whether a
/// missing value keeps its row.
fn breakdown(name: &str) -> Result<(&'static str, bool, bool), QueryError> {
    Ok(match name {
        "Page" => ("v.path", false, false),
        "InitialPage" => ("s.entry_path", true, false),
        "ExitPage" => ("s.exit_path", true, false),
        "ScreenName" => ("NULLIF(v.screen_name, '')", false, false),
        "InitialReferringDomain" => ("NULLIF(s.entry_referring_domain, '')", true, true),
        "InitialUTMSource" => ("NULLIF(s.entry_utm_source, '')", true, true),
        "InitialUTMMedium" => ("NULLIF(s.entry_utm_medium, '')", true, true),
        "InitialUTMCampaign" => ("NULLIF(s.entry_utm_campaign, '')", true, true),
        "InitialUTMTerm" => ("NULLIF(s.entry_utm_term, '')", true, true),
        "InitialUTMContent" => ("NULLIF(s.entry_utm_content, '')", true, true),
        "Browser" => ("NULLIF(v.browser, '')", false, true),
        "OS" => ("NULLIF(v.os, '')", false, true),
        "DeviceType" => ("NULLIF(v.device_type, '')", false, true),
        "Country" => ("NULLIF(v.country, '')", false, true),
        // The language before its first `-`.
        "Language" => (
            "(CASE WHEN instr(NULLIF(v.language, ''), '-') > 0 \
             THEN substr(v.language, 1, instr(v.language, '-') - 1) ELSE NULLIF(v.language, '') END)",
            false,
            true,
        ),
        other => {
            return Err(QueryError::new(format!(
                "Breaking web analytics down by {other} isn't supported yet."
            )));
        }
    })
}

/// The column of `web_views`, read as `alias`, that holds an event property as its stored text.
pub(super) fn view_column(alias: &str, key: &str) -> Option<String> {
    let column = match key {
        // A path taken from `$current_url` is not a `$pathname`.
        "$pathname" => {
            return Some(format!(
                "(CASE WHEN {alias}.path_from_url THEN NULL ELSE {alias}.path END)"
            ));
        }
        "$host" => "host",
        "$referring_domain" => "referring_domain",
        "utm_source" => "utm_source",
        "utm_medium" => "utm_medium",
        "utm_campaign" => "utm_campaign",
        "$browser" => "browser",
        "$os" => "os",
        "$device_type" => "device_type",
        "$geoip_country_code" => "country",
        "$browser_language" => "language",
        "$screen_name" => "screen_name",
        _ => return None,
    };
    Some(format!("{alias}.{column}"))
}

/// A view's person, or its distinct ID without one (`d` joined on `v`).
const VIEW_ACTOR: &str =
    "(CASE WHEN d.person_id IS NULL THEN 'd:' || v.distinct_id ELSE hex(d.person_id) END)";
/// The same for the grouped views `x` (`pd` joined on `x.did`).
const GROUP_ACTOR: &str =
    "(CASE WHEN pd.person_id IS NULL THEN 'd:' || x.did ELSE hex(pd.person_id) END)";
/// 1 for a bounced session, 0 for one that didn't, NULL without pageviews (PostHog's 10-second default).
const VERDICT: &str = "(CASE WHEN s.pageviews = 0 THEN NULL \
     WHEN s.pageviews > 1 OR s.autocaptures > 0 OR s.end_ms - s.start_ms >= 10000 THEN 0 ELSE 1 END)";
/// Each view's session by its key: without `INDEXED BY` Turso reads the project's sessions by start for each row.
const SESSION_BY_KEY: &str = " CROSS JOIN web_sessions s INDEXED BY sqlite_autoindex_web_sessions_1 ON s.project_id = ?1 AND s.session_id = ";

/// A statement over the views of one period that match `properties`: its binds, the joins after `web_views v`,
/// and the `WHERE` conditions.
struct Views {
    sql: Sql,
    joins: String,
    conditions: String,
    from: String,
    to: String,
}

impl Views {
    /// `persons`: join each view's person as `d` even when no filter reads it.
    fn new(
        project: uuid::Uuid,
        query: &WebQuery,
        (from, to): (i64, i64),
        persons: bool,
    ) -> Result<Self, QueryError> {
        let mut sql = Sql::new(project);
        let (from, to) = (sql.binds.int(from), sql.binds.int(to));
        sql.columns = Some(|key| view_column("v", key));
        sql.values_from = Some((
            |key| view_column("x", key),
            format!(
                "web_views x WHERE x.project_id = ?1 AND x.timestamp_ms >= {from} AND x.timestamp_ms <= {to}"
            ),
        ));
        let filters = match &query.properties {
            Some(filters) => sql.condition(filters)?,
            None => None,
        };
        let mut joins = String::new();
        // CROSS JOIN keeps Turso from scanning events first.
        if sql.events {
            joins += " CROSS JOIN events e ON e.uuid = v.uuid";
        }
        if persons || sql.person {
            joins += " LEFT JOIN person_distinct_ids d ON d.project_id = ?1 AND d.distinct_id = v.distinct_id";
        }
        if sql.person {
            joins += " LEFT JOIN people p ON p.id = d.person_id";
        }
        joins += &sql.group_joins("e");
        let conditions = format!(
            "v.project_id = ?1 AND v.timestamp_ms >= {from} AND v.timestamp_ms <= {to} \
             AND v.session_id IS NOT NULL AND ({})",
            filters.as_deref().unwrap_or("1")
        );
        Ok(Self {
            sql,
            joins,
            conditions,
            from,
            to,
        })
    }

    /// `s` began in the period.
    fn started(&self) -> String {
        format!("s.start_ms >= {} AND s.start_ms <= {}", self.from, self.to)
    }
}

/// Visitors, views, sessions, summed duration, sessions with a bounce verdict, and bounces, of the sessions that
/// began in the period and had a matching view in it.
fn overview_statement(
    project: uuid::Uuid,
    query: &WebQuery,
    span: (i64, i64),
) -> Result<(Binds, String), QueryError> {
    let views = Views::new(project, query, span, false)?;
    let statement = format!(
        "SELECT CAST(count(DISTINCT {GROUP_ACTOR}) AS INTEGER), CAST(total(x.views) AS REAL), \
         CAST(count(*) AS INTEGER), CAST(total((s.end_ms - s.start_ms) / 1000) AS REAL), \
         CAST(count({VERDICT}) AS INTEGER), CAST(total({VERDICT}) AS INTEGER) \
         FROM (SELECT v.session_id AS sid, count(*) AS views, \
         substr(min(printf('%015d', v.timestamp_ms) || hex(v.uuid) || v.distinct_id), 48) AS did \
         FROM web_views v{} WHERE {} GROUP BY v.session_id) x{SESSION_BY_KEY}x.sid \
         LEFT JOIN person_distinct_ids pd ON pd.project_id = ?1 AND pd.distinct_id = x.did WHERE {}",
        views.joins,
        views.conditions,
        views.started()
    );
    Ok((views.sql.binds, statement))
}

/// Per breakdown value: visitors, views, sessions, sessions with a bounce verdict and bounces (both 0 unless
/// `bounce`). `comparing` counts only the views of sessions that began in the period.
fn table_statement(
    project: uuid::Uuid,
    query: &WebQuery,
    name: &str,
    span: (i64, i64),
    comparing: bool,
    bounce: bool,
) -> Result<(Binds, String), QueryError> {
    let (value, of_session, keep_missing) = breakdown(name)?;
    let mut outer = Vec::new();
    if !keep_missing {
        outer.push(format!("{value} IS NOT NULL"));
    }
    if of_session {
        let views = Views::new(project, query, span, false)?;
        if comparing {
            outer.push(views.started());
        }
        let verdicts = verdict_columns(&views.started(), "x.sid", bounce);
        let statement = format!(
            "SELECT CAST({value} AS TEXT), CAST(count(DISTINCT {GROUP_ACTOR}) AS INTEGER), \
             CAST(total(x.views) AS INTEGER), CAST(count(DISTINCT x.sid) AS INTEGER){verdicts} \
             FROM (SELECT v.session_id AS sid, v.distinct_id AS did, count(*) AS views \
             FROM web_views v{} WHERE {} GROUP BY v.session_id, v.distinct_id) x{SESSION_BY_KEY}x.sid \
             LEFT JOIN person_distinct_ids pd ON pd.project_id = ?1 AND pd.distinct_id = x.did \
             WHERE {} GROUP BY 1",
            views.joins,
            views.conditions,
            if outer.is_empty() {
                "1".to_owned()
            } else {
                outer.join(" AND ")
            }
        );
        return Ok((views.sql.binds, statement));
    }
    let views = Views::new(project, query, span, true)?;
    let mut conditions = vec![views.conditions.clone()];
    conditions.extend(outer);
    if !comparing && !bounce {
        let statement = format!(
            "SELECT CAST({value} AS TEXT), CAST(count(DISTINCT {VIEW_ACTOR}) AS INTEGER), CAST(count(*) AS INTEGER), \
             CAST(count(DISTINCT v.session_id) AS INTEGER), 0, 0 FROM web_views v{} WHERE {} GROUP BY 1",
            views.joins,
            conditions.join(" AND ")
        );
        return Ok((views.sql.binds, statement));
    }
    // Sessions join the views grouped first: joined per view, Turso builds a regex filter's set again for each row.
    let started = if comparing {
        format!(" WHERE {}", views.started())
    } else {
        String::new()
    };
    let verdicts = verdict_columns(&views.started(), "x.sid", bounce);
    let statement = format!(
        "SELECT CAST(x.value AS TEXT), CAST(count(DISTINCT x.actor) AS INTEGER), CAST(total(x.views) AS INTEGER), \
         CAST(count(DISTINCT x.sid) AS INTEGER){verdicts} FROM (SELECT {value} AS value, {VIEW_ACTOR} AS actor, \
         v.session_id AS sid, count(*) AS views FROM web_views v{} WHERE {} GROUP BY 1, 2, 3) \
         x{SESSION_BY_KEY}x.sid{started} GROUP BY 1",
        views.joins,
        conditions.join(" AND ")
    );
    Ok((views.sql.binds, statement))
}

/// The two bounce columns: sessions of the cell that began in the period with a verdict, and those that bounced.
fn verdict_columns(started: &str, session: &str, bounce: bool) -> String {
    if !bounce {
        return ", 0, 0".to_owned();
    }
    format!(
        ", CAST(count(DISTINCT CASE WHEN {started} AND {VERDICT} IS NOT NULL THEN {session} END) AS INTEGER), \
         CAST(count(DISTINCT CASE WHEN {started} AND {VERDICT} = 1 THEN {session} END) AS INTEGER)"
    )
}

/// A page's bounce: of the sessions that began in the period, by entry path, whatever the filters.
fn page_bounce_statement(project: uuid::Uuid, (from, to): (i64, i64)) -> (Binds, String) {
    let mut binds = Binds::new(project);
    let (from, to) = (binds.int(from), binds.int(to));
    let statement = format!(
        "SELECT CAST(s.entry_path AS TEXT), CAST(count(*) AS INTEGER), CAST(total({VERDICT}) AS INTEGER) \
         FROM web_sessions s INDEXED BY index_web_sessions_by_project_id_and_start_ms \
         WHERE s.project_id = ?1 AND s.start_ms >= {from} AND s.start_ms <= {to} AND s.pageviews > 0 GROUP BY 1"
    );
    (binds, statement)
}

/// Ranges for the current period and, when comparing, the previous one, with `excludeIncompletePeriods` applied.
pub(super) fn periods(
    query: &WebQuery,
    now: &ZonedDateTime,
) -> Result<(Range, Option<Range>), QueryError> {
    let interval = Interval::parse(query.interval.as_deref())?;
    let input = query.date_range.clone().unwrap_or_default();
    let range = Range::new(&input, interval, now, None);
    let previous = match &query.compare_filter {
        Some(filter) if filter.compare == Some(true) => Some(match &filter.compare_to {
            Some(offset) => {
                let from = dates::parse(offset, &range.from, false).time;
                let to = from
                    .checked_add(range.from.duration_until(&range.to))
                    .unwrap_or_else(|_| from.clone());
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
    Ok((range, previous))
}

pub(super) fn bounds(range: &Range) -> (i64, i64) {
    let from = range.from.timestamp().as_microsecond();
    let to = range.to.timestamp().as_microsecond();
    (
        from.div_euclid(1000) + i64::from(from.rem_euclid(1000) != 0),
        to.div_euclid(1000),
    )
}

pub(super) fn web_answer(
    range: &Range,
    previous: Option<&Range>,
    results: Value,
    mut extra: Map<String, Value>,
) -> Answer {
    extra.insert(
        "dateFrom".into(),
        json!(range.from.strftime("%Y-%m-%d %H:%M:%S").to_string()),
    );
    extra.insert(
        "dateTo".into(),
        json!(range.to.strftime("%Y-%m-%d %H:%M:%S").to_string()),
    );
    extra.insert("samplingRate".into(), Value::Null);
    extra.insert("preComputeStrategy".into(), json!("live"));
    extra.insert("preComputeIneligibleReason".into(), Value::Null);
    extra.insert("preComputeStale".into(), Value::Null);
    extra.insert("preComputedAt".into(), Value::Null);
    extra.insert("error".into(), Value::Null);
    Answer {
        results,
        interval: range.interval,
        resolved: (range.from.clone(), range.to.clone()),
        compare: previous.map(|previous| (previous.from.clone(), previous.to.clone())),
        extra,
    }
}

/// Refuses before a turn what [`overview`] (`table`: false) or [`stats`] refuses before it reads.
pub fn check(
    project: uuid::Uuid,
    query: &WebQuery,
    now: &ZonedDateTime,
    table: bool,
) -> Result<(), QueryError> {
    if query.conversion_goal.is_some() {
        return Err(QueryError::new(
            "Web analytics conversion goals aren't supported yet.",
        ));
    }
    let (range, previous) = periods(query, now)?;
    let comparing = previous.is_some();
    for span in std::iter::once(&range).chain(&previous).map(bounds) {
        if !table {
            overview_statement(project, query, span)?;
            continue;
        }
        let name = query
            .breakdown_by
            .as_deref()
            .ok_or_else(|| QueryError::new("A WebStatsTableQuery needs `breakdownBy`."))?;
        breakdown(name)?;
        let with_bounce = query.include_bounce_rate == Some(true) && name != "Page";
        table_statement(project, query, name, span, comparing, with_bounce)?;
    }
    Ok(())
}

/// The overview; `web`'s fill answers 503 for a valid query while it runs.
pub async fn overview(
    db: &toasty::Db,
    web: &crate::web::Fill,
    project: uuid::Uuid,
    query: &WebQuery,
    now: &ZonedDateTime,
) -> Result<Answer, Failure> {
    if query.conversion_goal.is_some() {
        return Err(QueryError::new("Web analytics conversion goals aren't supported yet.").into());
    }
    let (range, previous) = periods(query, now)?;
    let mut spans = vec![bounds(&range)];
    spans.extend(previous.as_ref().map(bounds));
    let statements = spans
        .iter()
        .map(|span| overview_statement(project, query, *span))
        .collect::<Result<Vec<_>, _>>()?;
    rebuilt(web)?;
    let mut figures: Vec<[Option<f64>; 5]> = Vec::new();
    for (binds, statement) in statements {
        let types = [
            Type::I64,
            Type::F64,
            Type::I64,
            Type::F64,
            Type::I64,
            Type::I64,
        ];
        let rows = binds.query(db, &statement, &types).await?;
        let Some(row) = rows.first() else {
            return Err(QueryError::new("The overview answered no row.").into());
        };
        let sessions = row.int(2) as f64;
        let (judged, bounced) = (row.int(4), row.int(5));
        figures.push([
            Some(row.int(0) as f64),
            Some(row.float(1).unwrap_or(0.0)),
            Some(sessions),
            (sessions > 0.0).then(|| row.float(3).unwrap_or(0.0) / sessions),
            (judged > 0).then(|| 100.0 * bounced as f64 / judged as f64),
        ]);
    }
    let keys = [
        ("visitors", "unit"),
        ("views", "unit"),
        ("sessions", "unit"),
        ("session duration", "duration_s"),
        ("bounce rate", "percentage"),
    ];
    let results: Vec<Value> = keys
        .iter()
        .enumerate()
        .map(|(index, (key, kind))| {
            let value = figures[0][index];
            let before = figures.get(1).and_then(|figures| figures[index]);
            json!({
                "key": key,
                "kind": kind,
                "isIncreaseBad": (*key == "bounce rate").then_some(true),
                "value": value,
                "previous": before,
                "changeFromPreviousPct": change(value, before),
            })
        })
        .collect();
    Ok(web_answer(
        &range,
        previous.as_ref(),
        Value::Array(results),
        Map::new(),
    ))
}

/// [`Failure::Rebuilding`] while stored events lack their web rows.
fn rebuilt(web: &crate::web::Fill) -> Result<(), Failure> {
    match web.rebuilding() {
        Some(percent) => Err(Failure::Rebuilding(percent)),
        None => Ok(()),
    }
}

/// `round(100 × (value − previous) / previous)`, rounding halves to even as Python does.
fn change(value: Option<f64>, previous: Option<f64>) -> Option<i64> {
    let (value, previous) = (value?, previous?);
    (previous != 0.0).then(|| (100.0 * (value - previous) / previous).round_ties_even() as i64)
}

/// One breakdown value's figures in one period.
#[derive(Clone, Copy, Default)]
struct Cell {
    visitors: f64,
    views: f64,
    sessions: f64,
    /// Sessions with a bounce verdict, and of those the bounces.
    judged: i64,
    bounced: i64,
}

impl Cell {
    fn bounce(&self) -> Option<f64> {
        (self.judged > 0).then(|| self.bounced as f64 / self.judged as f64)
    }
}

/// The table of one breakdown; `web`'s fill answers 503 for a valid query while it runs.
pub async fn stats(
    db: &toasty::Db,
    web: &crate::web::Fill,
    project: uuid::Uuid,
    query: &WebQuery,
    now: &ZonedDateTime,
) -> Result<Answer, Failure> {
    if query.conversion_goal.is_some() {
        return Err(QueryError::new("Web analytics conversion goals aren't supported yet.").into());
    }
    let name = query
        .breakdown_by
        .as_deref()
        .ok_or_else(|| QueryError::new("A WebStatsTableQuery needs `breakdownBy`."))?;
    breakdown(name)?;
    let (range, previous) = periods(query, now)?;
    let comparing = previous.is_some();
    let mut spans = vec![bounds(&range)];
    spans.extend(previous.as_ref().map(bounds));
    let with_bounce = query.include_bounce_rate == Some(true);
    let page = name == "Page";
    let types = [
        Type::String,
        Type::I64,
        Type::I64,
        Type::I64,
        Type::I64,
        Type::I64,
    ];

    let statements = spans
        .iter()
        .map(|span| table_statement(project, query, name, *span, comparing, with_bounce && !page))
        .collect::<Result<Vec<_>, _>>()?;
    rebuilt(web)?;
    let mut tables: Vec<BTreeMap<Option<String>, Cell>> = Vec::new();
    // A page's bounce is that of the sessions entering on it.
    let mut entries: Vec<BTreeMap<Option<String>, Cell>> = Vec::new();
    for (span, (binds, statement)) in spans.iter().zip(statements) {
        let rows = binds.query(db, &statement, &types).await?;
        tables.push(
            rows.iter()
                .map(|row| {
                    let cell = Cell {
                        visitors: row.int(1) as f64,
                        views: row.int(2) as f64,
                        sessions: row.int(3) as f64,
                        judged: row.int(4),
                        bounced: row.int(5),
                    };
                    (row.optional_text(0), cell)
                })
                .collect(),
        );
        if with_bounce && page {
            let (binds, statement) = page_bounce_statement(project, *span);
            let types = [Type::String, Type::I64, Type::I64];
            let rows = binds.query(db, &statement, &types).await?;
            entries.push(
                rows.iter()
                    .map(|row| {
                        let cell = Cell {
                            judged: row.int(1),
                            bounced: row.int(2),
                            ..Cell::default()
                        };
                        (row.optional_text(0), cell)
                    })
                    .collect(),
            );
        }
    }
    let bounce = |period: usize, value: &Option<String>, cell: Option<&Cell>| -> Option<f64> {
        if page {
            entries.get(period)?.get(value)?.bounce()
        } else {
            cell?.bounce()
        }
    };

    let with_sessions = query.include_traffic_metrics == Some(true);
    let (order_field, ascending) = match query.order_by.as_deref() {
        Some([field, direction, ..]) => (field.as_str(), direction == "ASC"),
        Some([field]) => (field.as_str(), false),
        _ => ("Visitors", false),
    };
    struct Line {
        value: Option<String>,
        visitors: [f64; 2],
        views: [f64; 2],
        sessions: [f64; 2],
        bounce: [Option<f64>; 2],
    }
    let current = &tables[0];
    let mut lines: Vec<Line> = current
        .iter()
        .map(|(value, cell)| {
            let before = tables.get(1).and_then(|table| table.get(value));
            Line {
                value: value.clone(),
                visitors: [cell.visitors, before.map_or(0.0, |cell| cell.visitors)],
                views: [cell.views, before.map_or(0.0, |cell| cell.views)],
                sessions: [cell.sessions, before.map_or(0.0, |cell| cell.sessions)],
                bounce: [
                    if with_bounce {
                        bounce(0, value, Some(cell))
                    } else {
                        None
                    },
                    if with_bounce && comparing {
                        bounce(1, value, before)
                    } else {
                        None
                    },
                ],
            }
        })
        .collect();
    let sort_key = |line: &Line| -> f64 {
        match order_field {
            "Views" => line.views[0],
            "BounceRate" => line.bounce[0].unwrap_or(0.0),
            _ => line.visitors[0],
        }
    };
    lines.sort_by(|a, b| {
        let primary = sort_key(a).total_cmp(&sort_key(b));
        let rest = a.visitors[0]
            .total_cmp(&b.visitors[0])
            .then(a.views[0].total_cmp(&b.views[0]));
        let ordered = primary.then(rest);
        (if ascending {
            ordered
        } else {
            ordered.reverse()
        })
        .then(a.value.cmp(&b.value))
    });
    let total: f64 = lines.iter().map(sort_key).sum();
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = query.offset.unwrap_or(0);
    let has_more = lines.len() > offset.saturating_add(limit);
    let pair = |values: [f64; 2]| {
        json!([
            values[0],
            if comparing {
                json!(values[1])
            } else {
                Value::Null
            }
        ])
    };

    let mut columns = vec!["breakdown_value", "visitors"];
    if with_sessions {
        columns.push("sessions");
    }
    columns.push("views");
    if with_bounce {
        columns.push("bounce_rate");
    }
    columns.extend(["ui_fill_fraction", "cross_sell"]);
    let results: Vec<Value> = lines
        .iter()
        .skip(offset)
        .take(limit)
        .map(|line| {
            let mut cells = vec![json!(line.value), pair(line.visitors)];
            if with_sessions {
                cells.push(pair(line.sessions));
            }
            cells.push(pair(line.views));
            if with_bounce {
                cells.push(json!([line.bounce[0], line.bounce[1]]));
            }
            let fill = if order_field == "BounceRate" {
                line.bounce[0].unwrap_or(0.0)
            } else if total > 0.0 {
                sort_key(line) / total
            } else {
                0.0
            };
            cells.push(json!(fill));
            cells.push(json!(""));
            Value::Array(cells)
        })
        .collect();
    super::within_rows(results.len(), "Ask for a lower `limit`.")?;
    let named: Vec<String> = columns
        .iter()
        .map(|column| format!("context.columns.{column}"))
        .collect();
    let types: Vec<Value> = named
        .iter()
        .filter(|column| !column.ends_with("cross_sell"))
        .map(|column| {
            let kind = if column.ends_with("breakdown_value") {
                "Nullable(String)"
            } else if column.ends_with("ui_fill_fraction") {
                "Float64"
            } else {
                "Tuple(Float64, Nullable(Float64))"
            };
            json!([column, kind])
        })
        .collect();
    let mut extra = Map::new();
    extra.insert("columns".into(), json!(named));
    extra.insert("types".into(), json!(types));
    extra.insert("hasMore".into(), json!(has_more));
    extra.insert("limit".into(), json!(limit));
    extra.insert("offset".into(), json!(offset));
    Ok(web_answer(
        &range,
        previous.as_ref(),
        Value::Array(results),
        extra,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(properties: Value) -> WebQuery {
        serde_json::from_value(json!({ "properties": properties })).unwrap()
    }

    /// Views are read by their time index and each session by its key, never by when it began; only a page's
    /// bounce reads sessions by start.
    #[tokio::test]
    async fn views_reach_sessions_by_key() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let span = (0, 1);
        let filters = [
            json!([]),
            json!([{ "key": "$browser", "value": "Chrome", "operator": "exact", "type": "event" }]),
            json!([{ "key": "plan", "value": "pro", "operator": "exact", "type": "event" }]),
            json!([{ "key": "plan", "value": "pro", "operator": "is_not", "type": "person" }]),
        ];
        let mut statements = Vec::new();
        for filters in &filters {
            let query = query(filters.clone());
            statements.push(overview_statement(project, &query, span).unwrap());
            for name in ["InitialPage", "ExitPage", "InitialReferringDomain"] {
                for (comparing, bounce) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    statements.push(
                        table_statement(project, &query, name, span, comparing, bounce).unwrap(),
                    );
                }
            }
            for name in ["Page", "Browser", "Language"] {
                for (comparing, bounce) in [(true, false), (false, true), (true, true)] {
                    statements.push(
                        table_statement(project, &query, name, span, comparing, bounce).unwrap(),
                    );
                }
            }
        }
        for (binds, statement) in statements {
            let plan = binds.plan(&db, &statement).await;
            let steps = plan.join("\n");
            assert!(
                steps.contains("index_web_views_by_project_id_and_timestamp_ms"),
                "{statement}\n{steps}"
            );
            assert!(
                plan.iter()
                    .any(|step| step.contains(" s USING") && step.contains("session_id=?")),
                "{statement}\n{steps}"
            );
            assert!(
                !steps.contains("index_web_sessions_by_project_id_and_start_ms"),
                "{statement}\n{steps}"
            );
            assert!(
                !steps.contains("SCAN e") && !steps.contains("SCAN s"),
                "{statement}\n{steps}"
            );
        }

        // Without comparing or bounce, an event-level table reads no session.
        let (binds, statement) =
            table_statement(project, &query(json!([])), "Page", span, false, false).unwrap();
        assert!(!statement.contains("web_sessions"), "{statement}");
        let steps = binds.plan(&db, &statement).await.join("\n");
        assert!(
            steps.contains("index_web_views_by_project_id_and_timestamp_ms"),
            "{steps}"
        );

        let (binds, statement) = page_bounce_statement(project, span);
        let steps = binds.plan(&db, &statement).await.join("\n");
        assert!(
            steps.contains("index_web_sessions_by_project_id_and_start_ms"),
            "{steps}"
        );
    }

    /// A regex filter's set of matching values is built once and sought per row, in the overview and in the table
    /// for every breakdown, comparing or not, with bounce or not: never scanned again for each view.
    #[tokio::test]
    async fn regex_sets_are_built_once() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let names = [
            "Page",
            "InitialPage",
            "ExitPage",
            "ScreenName",
            "InitialReferringDomain",
            "InitialUTMSource",
            "InitialUTMMedium",
            "InitialUTMCampaign",
            "InitialUTMTerm",
            "InitialUTMContent",
            "Browser",
            "OS",
            "DeviceType",
            "Country",
            "Language",
        ];
        let others = [
            json!([]),
            json!([
                { "key": "plan", "value": "pro", "operator": "exact", "type": "person" },
                { "key": "coupon", "value": "x", "operator": "is_not", "type": "event" },
                { "key": "$device_type", "value": "Mobile", "operator": "exact", "type": "event" },
            ]),
        ];
        for (operator, others) in ["regex", "not_regex"]
            .into_iter()
            .flat_map(|op| others.iter().map(move |o| (op, o)))
        {
            let mut filters =
                vec![json!({ "key": "$pathname", "value": "^/p/", "operator": operator })];
            filters.extend(others.as_array().unwrap().iter().cloned());
            let query = query(Value::Array(filters));
            let mut statements = vec![overview_statement(project, &query, (0, 1)).unwrap()];
            for name in names {
                for (comparing, bounce) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    statements.push(
                        table_statement(project, &query, name, (0, 1), comparing, bounce).unwrap(),
                    );
                }
            }
            for (binds, statement) in statements {
                assert!(statement.contains("EXISTS"), "{statement}");
                let steps = binds.plan(&db, &statement).await.join("\n");
                assert!(
                    steps.contains("SEARCH m USING INDEX ephemeral_subquery"),
                    "{statement}\n{steps}"
                );
                assert!(!steps.contains("SCAN m"), "{statement}\n{steps}");
            }
        }
    }
}
