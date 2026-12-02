//! `WebOverviewQuery` and `WebStatsTableQuery`: visitors, views, sessions, duration and bounce, as PostHog's web
//! analytics counts them (docs/compat/query.md §9). Sessions are rebuilt from their events by `$session_id`.

use std::collections::{BTreeMap, HashMap, HashSet};

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::{self, DateRangeInput, Interval, Range};
use super::filters::{ACTOR, Sql};
use super::trends::CompareFilter;
use super::{Answer, Failure, QueryError};

/// Sessions are read this far past each end of the range, so their start, end and entry are whole.
const SESSION_MARGIN_MS: i64 = 86_400_000;
/// A session lasting this long is never a bounce (PostHog's default).
const BOUNCE_SECONDS: i64 = 10;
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

/// Where a breakdown's value comes from.
#[derive(Clone, Copy, PartialEq)]
enum Source {
    /// The view event's own property.
    Event,
    /// The session's first event.
    Entry,
    /// The session's last event.
    Exit,
}

/// `(source, property, whether a missing value keeps its row, whether it's a path)`.
fn breakdown(name: &str) -> Result<(Source, &'static str, bool, bool), QueryError> {
    Ok(match name {
        "Page" => (Source::Event, "$pathname", false, true),
        "InitialPage" => (Source::Entry, "$pathname", false, true),
        "ExitPage" => (Source::Exit, "$pathname", false, true),
        "ScreenName" => (Source::Event, "$screen_name", false, false),
        "InitialReferringDomain" => (Source::Entry, "$referring_domain", true, false),
        "InitialUTMSource" => (Source::Entry, "utm_source", true, false),
        "InitialUTMMedium" => (Source::Entry, "utm_medium", true, false),
        "InitialUTMCampaign" => (Source::Entry, "utm_campaign", true, false),
        "InitialUTMTerm" => (Source::Entry, "utm_term", true, false),
        "InitialUTMContent" => (Source::Entry, "utm_content", true, false),
        "Browser" => (Source::Event, "$browser", true, false),
        "OS" => (Source::Event, "$os", true, false),
        "DeviceType" => (Source::Event, "$device_type", true, false),
        "Country" => (Source::Event, "$geoip_country_code", true, false),
        "Language" => (Source::Event, "$browser_language", true, false),
        other => {
            return Err(QueryError::new(format!(
                "Breaking web analytics down by {other} isn't supported yet."
            )));
        }
    })
}

/// One event of the fetched window.
struct Row {
    session: String,
    at: i64,
    event: String,
    actor: String,
    matches: bool,
    value: Option<String>,
}

#[derive(Default)]
struct Session {
    start: i64,
    end: i64,
    pageviews: u32,
    autocaptures: u32,
    entry: Option<String>,
    exit: Option<String>,
}

impl Session {
    fn duration(&self) -> i64 {
        (self.end - self.start) / 1000
    }

    /// No pageviews: neither bounce nor not. Otherwise one pageview, no clicks and under 10 seconds.
    fn bounce(&self) -> Option<bool> {
        (self.pageviews > 0).then(|| {
            !(self.pageviews > 1 || self.autocaptures > 0 || self.duration() >= BOUNCE_SECONDS)
        })
    }
}

/// A path from `$pathname`, else from `$current_url` without host, query or fragment.
fn path(pathname: Option<String>, url: Option<String>) -> Option<String> {
    if let Some(path) = pathname.filter(|path| !path.is_empty()) {
        return Some(path);
    }
    let url = url.filter(|url| !url.is_empty())?;
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
        None => url.as_str(),
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    Some(rest[..end].to_owned())
}

struct Window {
    sessions: HashMap<String, Session>,
    rows: Vec<Row>,
}

/// Every event with a `$session_id` around the periods, its sessions, and which views match the filters.
async fn fetch(
    db: &toasty::Db,
    project: uuid::Uuid,
    query: &WebQuery,
    periods: &[(i64, i64)],
    property: Option<(&str, bool)>,
) -> Result<Window, Failure> {
    let lower = periods.iter().map(|period| period.0).min().unwrap_or(0) - SESSION_MARGIN_MS;
    let upper = periods.iter().map(|period| period.1).max().unwrap_or(0) + SESSION_MARGIN_MS;
    let mut sql = Sql::new(project);
    let filters = match &query.properties {
        Some(filters) => sql.condition(filters)?,
        None => None,
    };
    let session = "CAST(json_extract(e.properties, '$.\"$session_id\"') AS TEXT)";
    let (value, url) = match property {
        Some((key, is_path)) => {
            let value = sql.property("event", key)?.text();
            let url = if is_path {
                sql.property("event", "$current_url")?.text()
            } else {
                "NULL".to_owned()
            };
            (value, url)
        }
        None => ("NULL".to_owned(), "NULL".to_owned()),
    };
    let lower_bind = sql.binds.int(lower);
    let upper_bind = sql.binds.int(upper);
    let person_join = if sql.person {
        " LEFT JOIN people p ON p.id = d.person_id"
    } else {
        ""
    };
    let group_joins = sql.group_joins("e");
    let statement = format!(
        "SELECT {session}, CAST(e.timestamp_ms AS INTEGER), e.event, {ACTOR}, \
         CAST(CASE WHEN {} THEN 1 ELSE 0 END AS INTEGER), CAST({value} AS TEXT), CAST({url} AS TEXT) \
         FROM events e LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id\
         {person_join}{group_joins} WHERE e.project_id = ?1 AND e.timestamp_ms >= {lower_bind} AND e.timestamp_ms <= {upper_bind} \
         AND {session} IS NOT NULL AND {session} <> '' ORDER BY 1, 2",
        filters.as_deref().unwrap_or("1"),
    );
    let types = [
        Type::String,
        Type::I64,
        Type::String,
        Type::String,
        Type::I64,
        Type::String,
        Type::String,
    ];
    let fetched = sql.binds.query(db, &statement, &types).await?;
    let mut sessions: HashMap<String, Session> = HashMap::new();
    let mut rows = Vec::with_capacity(fetched.len());
    for row in &fetched {
        let text = |index: usize| Some(row.text(index)).filter(|text| !text.is_empty());
        let value = match property {
            Some((_, true)) => path(text(5), text(6)),
            Some(_) => text(5),
            None => None,
        };
        let id = row.text(0);
        let at = row.int(1);
        let event = row.text(2);
        let session = sessions.entry(id.clone()).or_insert_with(|| Session {
            start: at,
            end: at,
            entry: value.clone(),
            ..Session::default()
        });
        session.end = at;
        session.exit = value.clone();
        match event.as_str() {
            "$pageview" => session.pageviews += 1,
            "$autocapture" => session.autocaptures += 1,
            _ => {}
        }
        rows.push(Row {
            session: id,
            at,
            event,
            actor: row.text(3),
            matches: row.int(4) != 0,
            value,
        });
    }
    Ok(Window { sessions, rows })
}

fn is_view(row: &Row) -> bool {
    matches!(row.event.as_str(), "$pageview" | "$screen")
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

pub async fn overview(
    db: &toasty::Db,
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
    let window = fetch(db, project, query, &spans, None).await?;
    let figures: Vec<[Option<f64>; 5]> = spans
        .iter()
        .map(|span| overview_figures(&window, *span))
        .collect();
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

/// Visitors, views, sessions, average duration and bounce rate (×100) of the sessions that began in `span`.
fn overview_figures(window: &Window, (from, to): (i64, i64)) -> [Option<f64>; 5] {
    let mut views: HashMap<&str, (&str, u64)> = HashMap::new();
    for row in window
        .rows
        .iter()
        .filter(|row| is_view(row) && row.matches && row.at >= from && row.at <= to)
    {
        views.entry(&row.session).or_insert((&row.actor, 0)).1 += 1;
    }
    let started: Vec<(&Session, &str, u64)> = views
        .iter()
        .filter_map(|(id, (actor, count))| {
            let session = window.sessions.get(*id)?;
            (session.start >= from && session.start <= to).then_some((session, *actor, *count))
        })
        .collect();
    let visitors: HashSet<&str> = started.iter().map(|(_, actor, _)| *actor).collect();
    let bounces: Vec<bool> = started
        .iter()
        .filter_map(|(session, _, _)| session.bounce())
        .collect();
    let sessions = started.len() as f64;
    [
        Some(visitors.len() as f64),
        Some(started.iter().map(|(_, _, count)| *count as f64).sum()),
        Some(sessions),
        (!started.is_empty()).then(|| {
            started
                .iter()
                .map(|(session, _, _)| session.duration() as f64)
                .sum::<f64>()
                / sessions
        }),
        (!bounces.is_empty()).then(|| {
            100.0 * bounces.iter().filter(|bounce| **bounce).count() as f64 / bounces.len() as f64
        }),
    ]
}

/// `round(100 × (value − previous) / previous)`, rounding halves to even as Python does.
fn change(value: Option<f64>, previous: Option<f64>) -> Option<i64> {
    let (value, previous) = (value?, previous?);
    (previous != 0.0).then(|| (100.0 * (value - previous) / previous).round_ties_even() as i64)
}

#[derive(Default)]
struct Cell {
    visitors: HashSet<String>,
    views: u64,
    sessions: HashSet<String>,
}

pub async fn stats(
    db: &toasty::Db,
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
    let (source, property, keep_missing, is_path) = breakdown(name)?;
    let (range, previous) = periods(query, now)?;
    let comparing = previous.is_some();
    let mut spans = vec![bounds(&range)];
    spans.extend(previous.as_ref().map(bounds));
    let window = fetch(db, project, query, &spans, Some((property, is_path))).await?;
    let language = name == "Language";
    let value_of = |row: &Row| -> Option<Option<String>> {
        let value = match source {
            Source::Event => row.value.clone(),
            Source::Entry => window
                .sessions
                .get(&row.session)
                .and_then(|session| session.entry.clone()),
            Source::Exit => window
                .sessions
                .get(&row.session)
                .and_then(|session| session.exit.clone()),
        };
        let value = if language {
            value.map(|value| value.split('-').next().unwrap_or_default().to_owned())
        } else {
            value
        };
        match value {
            Some(value) => Some(Some(value)),
            None if keep_missing => Some(None),
            None => None,
        }
    };

    // Per period: cells by value.
    let mut tables: Vec<BTreeMap<Option<String>, Cell>> = Vec::new();
    for &(from, to) in &spans {
        let mut cells: BTreeMap<Option<String>, Cell> = BTreeMap::new();
        for row in window
            .rows
            .iter()
            .filter(|row| is_view(row) && row.matches && row.at >= from && row.at <= to)
        {
            // Comparing splits by when each session began; otherwise every view in the period counts.
            if comparing
                && !window
                    .sessions
                    .get(&row.session)
                    .is_some_and(|session| session.start >= from && session.start <= to)
            {
                continue;
            }
            let Some(value) = value_of(row) else {
                continue;
            };
            let cell = cells.entry(value).or_default();
            cell.visitors.insert(row.actor.clone());
            cell.views += 1;
            cell.sessions.insert(row.session.clone());
        }
        tables.push(cells);
    }

    // Bounce per value: of the sessions that began in the period, by entry page for pages.
    let bounce = |span: (i64, i64), value: &Option<String>, cell: Option<&Cell>| -> Option<f64> {
        let verdicts: Vec<bool> = if name == "Page" {
            window
                .sessions
                .values()
                .filter(|session| {
                    session.start >= span.0 && session.start <= span.1 && &session.entry == value
                })
                .filter_map(Session::bounce)
                .collect()
        } else {
            cell?
                .sessions
                .iter()
                .filter_map(|id| window.sessions.get(id))
                .filter(|session| session.start >= span.0 && session.start <= span.1)
                .filter_map(Session::bounce)
                .collect()
        };
        (!verdicts.is_empty()).then(|| {
            verdicts.iter().filter(|bounce| **bounce).count() as f64 / verdicts.len() as f64
        })
    };

    let with_bounce = query.include_bounce_rate == Some(true);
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
                visitors: [
                    cell.visitors.len() as f64,
                    before.map_or(0.0, |cell| cell.visitors.len() as f64),
                ],
                views: [
                    cell.views as f64,
                    before.map_or(0.0, |cell| cell.views as f64),
                ],
                sessions: [
                    cell.sessions.len() as f64,
                    before.map_or(0.0, |cell| cell.sessions.len() as f64),
                ],
                bounce: [
                    if with_bounce {
                        bounce(spans[0], value, Some(cell))
                    } else {
                        None
                    },
                    if with_bounce && comparing {
                        bounce(spans[1], value, before)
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
    let has_more = lines.len() > offset + limit;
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
