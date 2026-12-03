//! The web analytics tables, `web_views` and `web_sessions`: the writer adds the events it stores, and a fill adds
//! the events stored without them (docs/compat/query.md §10). Code that deletes events must also rebuild the
//! sessions those events belonged to.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Instant;

use serde::Deserialize;
use serde_json::value::RawValue;
use toasty::stmt::{Type, Value};

use crate::models::Backfill;

/// The most bytes of text a column keeps, cut at a character boundary.
pub const MAX_TEXT: usize = 2048;
/// A longer `$session_id` counts as no session.
pub const MAX_SESSION_ID: usize = 200;
/// The most a session row can take, counted against the writer's transaction bound once per session.
pub const SESSION_BYTES: usize = 8 * MAX_TEXT + MAX_SESSION_ID + 128;
const ROWS_PER_STATEMENT: usize = 100;

/// The properties the web tables keep, left unparsed.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Properties<'a> {
    #[serde(rename = "$session_id", borrow)]
    session_id: Option<&'a RawValue>,
    #[serde(rename = "$pathname", borrow)]
    pathname: Option<&'a RawValue>,
    #[serde(rename = "$current_url", borrow)]
    current_url: Option<&'a RawValue>,
    #[serde(rename = "$host", borrow)]
    host: Option<&'a RawValue>,
    #[serde(rename = "$referring_domain", borrow)]
    referring_domain: Option<&'a RawValue>,
    #[serde(borrow)]
    utm_source: Option<&'a RawValue>,
    #[serde(borrow)]
    utm_medium: Option<&'a RawValue>,
    #[serde(borrow)]
    utm_campaign: Option<&'a RawValue>,
    #[serde(borrow)]
    utm_term: Option<&'a RawValue>,
    #[serde(borrow)]
    utm_content: Option<&'a RawValue>,
    #[serde(rename = "$browser", borrow)]
    browser: Option<&'a RawValue>,
    #[serde(rename = "$os", borrow)]
    os: Option<&'a RawValue>,
    #[serde(rename = "$device_type", borrow)]
    device_type: Option<&'a RawValue>,
    #[serde(rename = "$geoip_country_code", borrow)]
    country: Option<&'a RawValue>,
    #[serde(rename = "$browser_language", borrow)]
    language: Option<&'a RawValue>,
    #[serde(rename = "$screen_name", borrow)]
    screen_name: Option<&'a RawValue>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Pageview,
    Screen,
    Autocapture,
    Other,
}

/// What the web tables keep of one stored event.
pub struct WebEvent {
    project: uuid::Uuid,
    uuid: uuid::Uuid,
    at: i64,
    distinct_id: String,
    kind: Kind,
    session: Option<String>,
    path: Option<String>,
    path_from_url: bool,
    /// `$referring_domain`, then `utm_source`, `utm_medium`, `utm_campaign`, `utm_term` and `utm_content`.
    entry: [Option<String>; 6],
    /// `$host`, `$browser`, `$os`, `$device_type`, `$geoip_country_code`, `$browser_language`, `$screen_name`.
    view: [Option<String>; 7],
}

impl WebEvent {
    /// The event's web facts; `None` for an event that is neither a view nor in a session.
    pub fn read(
        project: uuid::Uuid,
        uuid: uuid::Uuid,
        event: &str,
        distinct_id: &str,
        at: i64,
        properties: &str,
    ) -> Option<Self> {
        let kind = match event {
            "$pageview" => Kind::Pageview,
            "$screen" => Kind::Screen,
            "$autocapture" => Kind::Autocapture,
            _ => Kind::Other,
        };
        let view = matches!(kind, Kind::Pageview | Kind::Screen);
        if !view && !properties.contains("\"$session_id\"") {
            return None;
        }
        let raw: Properties = serde_json::from_str(properties).unwrap_or_default();
        let session = raw
            .session_id
            .and_then(session_text)
            .filter(|id| !id.is_empty() && id.len() <= MAX_SESSION_ID);
        if !view && session.is_none() {
            return None;
        }
        let read = |value: Option<&RawValue>| value.and_then(text).map(cap);
        let pathname = read(raw.pathname).filter(|path| !path.is_empty());
        let path_from_url = pathname.is_none();
        let path = match pathname {
            Some(path) => Some(path),
            None => raw
                .current_url
                .and_then(text)
                .filter(|url| !url.is_empty())
                .map(|url| cap(url_path(&url).to_owned())),
        };
        let (view_texts, entry) = (
            if view {
                [
                    raw.host,
                    raw.browser,
                    raw.os,
                    raw.device_type,
                    raw.country,
                    raw.language,
                    raw.screen_name,
                ]
                .map(read)
            } else {
                Default::default()
            },
            [
                raw.referring_domain,
                raw.utm_source,
                raw.utm_medium,
                raw.utm_campaign,
                raw.utm_term,
                raw.utm_content,
            ]
            .map(read),
        );
        Some(Self {
            project,
            uuid,
            at,
            distinct_id: distinct_id.to_owned(),
            kind,
            session,
            path,
            path_from_url,
            entry,
            view: view_texts,
        })
    }

    fn is_view(&self) -> bool {
        matches!(self.kind, Kind::Pageview | Kind::Screen)
    }

    fn order(&self) -> (i64, uuid::Uuid) {
        (self.at, self.uuid)
    }
}

/// The path of a URL without host, query or fragment: `https://a.example/p?q` is `/p`.
fn url_path(url: &str) -> &str {
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
        None => url,
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    &rest[..end]
}

/// A property as `Property::text()` reads it in SQL: strings as they are, `true` and `false`, numbers and JSON as
/// SQLite prints them; JSON null is none.
fn text(raw: &RawValue) -> Option<String> {
    let json = raw.get();
    match json.as_bytes().first()? {
        b'"' => serde_json::from_str(json).ok(),
        b't' => Some("true".to_owned()),
        b'f' => Some("false".to_owned()),
        b'n' => None,
        b'{' | b'[' => Some(minified(json)),
        _ => Some(number_text(json)),
    }
}

/// `$session_id` as `CAST(json_extract(…) AS TEXT)` reads it: booleans are `1` and `0`.
fn session_text(raw: &RawValue) -> Option<String> {
    match raw.get().as_bytes().first()? {
        b't' => Some("1".to_owned()),
        b'f' => Some("0".to_owned()),
        _ => text(raw),
    }
}

/// JSON text without the whitespace between tokens, as `json_extract` returns an object or array.
fn minified(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let (mut quoted, mut escaped) = (false, false);
    for character in json.chars() {
        if quoted {
            out.push(character);
            match (escaped, character) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => quoted = false,
                _ => {}
            }
        } else if !character.is_whitespace() {
            quoted = character == '"';
            out.push(character);
        }
    }
    out
}

/// A JSON number as SQLite prints it: integers as they are, reals as `%!.15g`.
fn number_text(json: &str) -> String {
    if !json.contains(['.', 'e', 'E'])
        && let Ok(integer) = json.parse::<i64>()
    {
        return integer.to_string();
    }
    match json.parse::<f64>() {
        Ok(real) if real.is_finite() => real_text(real),
        _ => json.to_owned(),
    }
}

/// A finite real as Turso 0.8.4's `CAST(… AS TEXT)` prints it, SQLite's `%!.15g`: `1.5`, `1000.0`, `0.1`,
/// `1.0e-07`, `1.23456789012346e+19`; `-0.0` is `0.0`.
fn real_text(real: f64) -> String {
    if real == 0.0 {
        return "0.0".to_owned();
    }
    let (digits, exponent) = decimal_digits(real.abs());
    let sign = if real < 0.0 { "-" } else { "" };
    if !(-4..=14).contains(&exponent) {
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() { "0" } else { rest };
        let exponent_sign = if exponent > 0 { '+' } else { '-' };
        return format!("{sign}{first}.{rest}e{exponent_sign}{:02}", exponent.abs());
    }
    let point = exponent + 1;
    let (whole, fraction) = match usize::try_from(point) {
        Ok(point) if point > 0 => match digits.get(point..) {
            Some(fraction) => (digits[..point].to_owned(), fraction.to_owned()),
            None => (format!("{digits:0<point$}"), String::new()),
        },
        _ => (
            "0".to_owned(),
            format!("{}{digits}", "0".repeat(point.unsigned_abs() as usize)),
        ),
    };
    let fraction = if fraction.is_empty() { "0" } else { &fraction };
    format!("{sign}{whole}.{fraction}")
}

/// A double-double: the value is `.0 + .1`, with `.1` below half a unit of `.0`.
#[derive(Clone, Copy)]
struct Dekker(f64, f64);

impl Dekker {
    /// Dekker's product, as SQLite's `dekkerMul2`.
    fn times(self, other: Self) -> Self {
        let split = |x: f64| {
            let high = f64::from_bits(x.to_bits() & (u64::MAX << 26));
            (high, x - high)
        };
        let ((hx, tx), (hy, ty)) = (split(self.0), split(other.0));
        let p = hx * hy;
        let q = hx * ty + tx * hy;
        let c = p + q;
        let cc = p - c + q + tx * ty;
        let cc = self.0 * other.1 + self.1 * other.0 + cc;
        let r = c + cc;
        Self(r, (c - r) + cc)
    }
}

/// The first 15 significant digits of a positive real, rounded half up and without trailing zeros, and the decimal
/// exponent of the first: SQLite's `sqlite3FpDecode`, with Turso's constants.
fn decimal_digits(real: f64) -> (String, i32) {
    let mut d = Dekker(real, 0.0);
    let mut exponent = 0;
    if d.0 > 9.223_372_036_854_775e18 {
        while d.0 > 9.223_372_036_854_774e118 {
            exponent += 100;
            d = d.times(Dekker(1.0e-100, -1.999_189_980_260_288_3e-117));
        }
        while d.0 > 9.223_372_036_854_774e28 {
            exponent += 10;
            d = d.times(Dekker(1.0e-10, -3.643_219_731_549_774e-27));
        }
        while d.0 > 9.223_372_036_854_775e18 {
            exponent += 1;
            d = d.times(Dekker(1.0e-01, -5.551_115_123_125_783e-18));
        }
    } else {
        while d.0 < 9.223_372_036_854_775e-83 {
            exponent -= 100;
            d = d.times(Dekker(1.0e100, -1.590_289_110_975_991_8e83));
        }
        while d.0 < 9.223_372_036_854_775e7 {
            exponent -= 10;
            d = d.times(Dekker(1.0e10, 0.0));
        }
        while d.0 < 9.223_372_036_854_775e17 {
            exponent -= 1;
            d = d.times(Dekker(1.0e1, 0.0));
        }
    }
    let whole = if d.1 < 0.0 {
        (d.0 as u64).wrapping_sub(d.1.abs() as u64)
    } else {
        (d.0 as u64).wrapping_add(d.1 as u64)
    };
    let mut digits = whole.to_string().into_bytes();
    let mut point = digits.len() as i32 + exponent;
    if digits.len() > 15 {
        let up = digits[15] >= b'5';
        digits.truncate(15);
        if up {
            match digits.iter().rposition(|digit| *digit < b'9') {
                Some(at) => {
                    digits[at] += 1;
                    digits[at + 1..].fill(b'0');
                }
                None => {
                    digits.fill(b'0');
                    digits.insert(0, b'1');
                    point += 1;
                }
            }
        }
    }
    while digits.len() > 1 && digits.last() == Some(&b'0') {
        digits.pop();
    }
    (String::from_utf8(digits).unwrap_or_default(), point - 1)
}

/// `text` cut to [`MAX_TEXT`] bytes at a character boundary.
fn cap(mut text: String) -> String {
    if text.len() > MAX_TEXT {
        let mut end = MAX_TEXT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// The web facts of the events one transaction stores.
#[derive(Default)]
pub struct Batch {
    events: Vec<WebEvent>,
    sessions: HashSet<(uuid::Uuid, String)>,
}

impl Batch {
    /// Adds a stored event; returns the bytes its session row may take, counted once per session.
    pub fn add(&mut self, event: WebEvent) -> usize {
        let bytes = match &event.session {
            Some(id) if self.sessions.insert((event.project, id.clone())) => SESSION_BYTES,
            _ => 0,
        };
        self.events.push(event);
        bytes
    }
}

/// One session's events in a batch.
struct Fold<'a> {
    first: &'a WebEvent,
    last: &'a WebEvent,
    pageviews: i64,
    autocaptures: i64,
}

/// Stores the views and folds each session once. `fresh`: every event was stored just now, so no view is stored
/// yet; otherwise views already stored are skipped and their pageviews not counted again.
async fn store(
    executor: &mut dyn toasty::Executor,
    events: &[WebEvent],
    fresh: bool,
) -> toasty::Result<()> {
    let mut stored: HashSet<uuid::Uuid> = HashSet::new();
    let views: Vec<&WebEvent> = events.iter().filter(|event| event.is_view()).collect();
    if !fresh {
        for chunk in views.chunks(ROWS_PER_STATEMENT) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let mut query = toasty::sql::query(format!(
                "SELECT uuid FROM web_views WHERE uuid IN ({marks})"
            ))
            .column_types([Type::Bytes]);
            for view in chunk {
                query = query.bind(view.uuid.as_bytes().to_vec());
            }
            for row in query.exec(executor).await? {
                if let Value::Record(record) = row
                    && let [Value::Bytes(id)] = record.fields.as_slice()
                    && let Ok(id) = uuid::Uuid::from_slice(id)
                {
                    stored.insert(id);
                }
            }
        }
    }
    let mut new = HashSet::new();
    let views: Vec<&WebEvent> = views
        .into_iter()
        .filter(|view| !stored.contains(&view.uuid) && new.insert(view.uuid))
        .collect();
    for chunk in views.chunks(ROWS_PER_STATEMENT) {
        insert_views(executor, chunk).await?;
    }

    let mut folds: BTreeMap<(uuid::Uuid, &str), Fold> = BTreeMap::new();
    for event in events {
        let Some(session) = event.session.as_deref() else {
            continue;
        };
        let fold = folds.entry((event.project, session)).or_insert(Fold {
            first: event,
            last: event,
            pageviews: 0,
            autocaptures: 0,
        });
        if event.order() < fold.first.order() {
            fold.first = event;
        }
        if event.order() > fold.last.order() {
            fold.last = event;
        }
        if event.kind == Kind::Pageview && new.contains(&event.uuid) {
            fold.pageviews += 1;
        }
        if event.kind == Kind::Autocapture {
            fold.autocaptures = 1;
        }
    }
    let folds: Vec<_> = folds.into_iter().collect();
    for chunk in folds.chunks(ROWS_PER_STATEMENT) {
        upsert_sessions(executor, chunk).await?;
    }
    Ok(())
}

/// `(?1, …, ?width), (…)`: `rows` rows of numbered parameters.
fn placeholders(rows: usize, width: usize) -> String {
    (0..rows)
        .map(|row| {
            let marks: Vec<String> = (1..=width)
                .map(|column| format!("?{}", row * width + column))
                .collect();
            format!("({})", marks.join(", "))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn insert_views(
    executor: &mut dyn toasty::Executor,
    views: &[&WebEvent],
) -> toasty::Result<()> {
    let mut statement = toasty::sql::statement(format!(
        "INSERT INTO web_views (uuid, project_id, timestamp_ms, session_id, distinct_id, screen, path, \
         path_from_url, host, referring_domain, utm_source, utm_medium, utm_campaign, browser, os, device_type, \
         country, language, screen_name) VALUES {} ON CONFLICT (uuid) DO NOTHING",
        placeholders(views.len(), 19)
    ));
    for view in views {
        let [
            host,
            browser,
            os,
            device_type,
            country,
            language,
            screen_name,
        ] = &view.view;
        let [referring_domain, utm_source, utm_medium, utm_campaign, _, _] = &view.entry;
        statement = statement
            .bind(view.uuid.as_bytes().to_vec())
            .bind(view.project.as_bytes().to_vec())
            .bind(view.at)
            .bind_text(&view.session)
            .bind(view.distinct_id.clone())
            .bind(view.kind == Kind::Screen)
            .bind_text(&view.path)
            .bind(view.path_from_url)
            .bind_text(host)
            .bind_text(referring_domain)
            .bind_text(utm_source)
            .bind_text(utm_medium)
            .bind_text(utm_campaign)
            .bind_text(browser)
            .bind_text(os)
            .bind_text(device_type)
            .bind_text(country)
            .bind_text(language)
            .bind_text(screen_name);
    }
    statement.exec(executor).await.map(drop)
}

trait BindText {
    /// Binds text, or NULL typed as text, which Toasty can't infer.
    fn bind_text(self, value: &Option<String>) -> Self;
}

impl BindText for toasty::sql::Statement {
    fn bind_text(self, value: &Option<String>) -> Self {
        match value {
            Some(value) => self.bind(value.clone()),
            None => self.bind_typed(Value::Null, toasty_core::schema::db::Type::Text),
        }
    }
}

/// The new event comes before the stored entry by (time, uuid).
const EARLIER_ENTRY: &str = "(excluded.start_ms < start_ms OR (excluded.start_ms = start_ms AND excluded.entry_uuid < entry_uuid))";
/// The new event comes after the stored exit by (time, uuid).
const LATER_EXIT: &str =
    "(excluded.end_ms > end_ms OR (excluded.end_ms = end_ms AND excluded.exit_uuid > exit_uuid))";

async fn upsert_sessions(
    executor: &mut dyn toasty::Executor,
    folds: &[((uuid::Uuid, &str), Fold<'_>)],
) -> toasty::Result<()> {
    let entries = [
        "entry_path",
        "entry_referring_domain",
        "entry_utm_source",
        "entry_utm_medium",
        "entry_utm_campaign",
        "entry_utm_term",
        "entry_utm_content",
        "entry_uuid",
    ];
    // Each `CASE` reads columns assigned after it, so the stored row decides whatever order Turso assigns in.
    let mut sets: Vec<String> = entries
        .iter()
        .map(|column| {
            format!("{column} = CASE WHEN {EARLIER_ENTRY} THEN excluded.{column} ELSE {column} END")
        })
        .collect();
    sets.extend(["exit_path", "exit_uuid"].iter().map(|column| {
        format!("{column} = CASE WHEN {LATER_EXIT} THEN excluded.{column} ELSE {column} END")
    }));
    sets.extend([
        "start_ms = min(start_ms, excluded.start_ms)".to_owned(),
        "end_ms = max(end_ms, excluded.end_ms)".to_owned(),
        "pageviews = pageviews + excluded.pageviews".to_owned(),
        "autocaptures = max(autocaptures, excluded.autocaptures)".to_owned(),
    ]);
    let mut statement = toasty::sql::statement(format!(
        "INSERT INTO web_sessions (project_id, session_id, start_ms, end_ms, entry_uuid, exit_uuid, pageviews, \
         autocaptures, entry_path, exit_path, entry_referring_domain, entry_utm_source, entry_utm_medium, \
         entry_utm_campaign, entry_utm_term, entry_utm_content) VALUES {} \
         ON CONFLICT (project_id, session_id) DO UPDATE SET {}",
        placeholders(folds.len(), 16),
        sets.join(", ")
    ));
    for ((project, session), fold) in folds {
        let (first, last) = (fold.first, fold.last);
        statement = statement
            .bind(project.as_bytes().to_vec())
            .bind((*session).to_owned())
            .bind(first.at)
            .bind(last.at)
            .bind(first.uuid.as_bytes().to_vec())
            .bind(last.uuid.as_bytes().to_vec())
            .bind(fold.pageviews)
            .bind(fold.autocaptures)
            .bind_text(&first.path)
            .bind_text(&last.path);
        for value in &first.entry {
            statement = statement.bind_text(value);
        }
    }
    statement.exec(executor).await.map(drop)
}

/// The highest `events` rowid; 0 without events.
pub async fn last_rowid(executor: &mut dyn toasty::Executor) -> toasty::Result<i64> {
    let rows = toasty::sql::query("SELECT max(rowid) FROM events")
        .column_types([Type::I64])
        .exec(executor)
        .await?;
    Ok(match rows.first() {
        Some(Value::Record(record)) => match record.fields.first() {
            Some(Value::I64(rowid)) => *rowid,
            _ => 0,
        },
        _ => 0,
    })
}

/// A writer transaction's web rows: `batch`, of the events it stored after rowid `before`, and the fill's mark moved
/// past them when every event up to `before` already had its rows.
pub async fn store_new(
    executor: &mut dyn toasty::Executor,
    batch: &Batch,
    before: i64,
) -> toasty::Result<()> {
    store(executor, &batch.events, true).await?;
    let after = last_rowid(executor).await?;
    toasty::sql::statement(format!(
        "UPDATE backfills SET mark = ?1 WHERE name = '{FILL}' AND mark >= ?2 AND mark < ?1"
    ))
    .bind(after)
    .bind(before)
    .exec(executor)
    .await
    .map(drop)
}

/// The fill's progress row.
const FILL: &str = "web";
/// Most bytes of properties one fill step reads, of at most 2,000 events ([`SIZES`]).
const FILL_BYTES: i64 = 16 * 1024 * 1024;

/// How far the fill is; web queries answer that they are being rebuilt until it is done.
#[derive(Default)]
pub struct Fill {
    behind: AtomicBool,
    /// The fill's mark, and the last rowid when it began.
    mark: AtomicI64,
    last: AtomicI64,
}

impl Fill {
    /// The percent of stored events with their web rows while some lack them; `None` once none do.
    pub fn rebuilding(&self) -> Option<u8> {
        if !self.behind.load(Ordering::Acquire) {
            return None;
        }
        let last = self.last.load(Ordering::Relaxed).max(1);
        let mark = self.mark.load(Ordering::Relaxed).clamp(0, last);
        Some(u8::try_from(mark * 99 / last).unwrap_or(99))
    }

    /// Some stored events lack their web rows until a fill adds them.
    pub fn fall_behind(&self) {
        self.behind.store(true, Ordering::Release);
    }

    /// [`Fill::fall_behind`] before the transaction that stores events without their web rows commits; the guard
    /// puts the state back when dropped unless [`Behind::committed`] says the transaction committed.
    pub fn falling_behind(&self) -> Behind<'_> {
        let was = self.behind.swap(true, Ordering::AcqRel);
        Behind {
            fill: self,
            was,
            committed: false,
        }
    }

    fn begin(&self, mark: i64, last: i64) {
        self.mark.store(mark, Ordering::Relaxed);
        self.last.store(last, Ordering::Relaxed);
        self.behind.store(true, Ordering::Release);
    }
}

/// [`Fill::falling_behind`]'s guard; only the writer, the one task that changes the fill, holds one.
pub struct Behind<'a> {
    fill: &'a Fill,
    was: bool,
    committed: bool,
}

impl Behind<'_> {
    /// The events without web rows are stored: the fill stays behind.
    pub fn committed(mut self) {
        self.committed = true;
    }
}

impl Drop for Behind<'_> {
    fn drop(&mut self) {
        if !self.committed && !self.was {
            self.fill.behind.store(false, Ordering::Release);
        }
    }
}

/// Before serving: marks `fill` behind when stored events lack their web rows.
pub async fn check(db: &mut toasty::Db, fill: &Fill) -> toasty::Result<()> {
    let mark = mark(db).await?;
    let last = last_rowid(db).await?;
    if last > mark {
        fill.begin(mark, last);
    }
    Ok(())
}

async fn mark(db: &mut toasty::Db) -> toasty::Result<i64> {
    let progress = Backfill::filter_by_name(FILL).first().exec(db).await?;
    Ok(progress.and_then(|progress| progress.mark).unwrap_or(0))
}

/// The rowids and property bytes of the next 2,000 events past `?1`.
const SIZES: &str = "SELECT rowid, CAST(octet_length(properties) AS INTEGER) FROM events WHERE rowid > ?1 \
     ORDER BY rowid LIMIT 2000";
/// The events with rowids in `(?1, ?2]`.
const EVENTS: &str = "SELECT uuid, project_id, CAST(event AS TEXT), CAST(distinct_id AS TEXT), \
     CAST(timestamp_ms AS INTEGER), CAST(properties AS TEXT) FROM events WHERE rowid > ?1 AND rowid <= ?2 ORDER BY rowid";

/// A fill from its first step on.
pub struct Run {
    began: Instant,
    from: i64,
    to: i64,
    read: u64,
    /// The last tenth of the way logged.
    logged: i64,
}

/// Adds the web rows of the next events past the mark, by rowid, and moves the mark, in one transaction; only the
/// writer calls it. `Some(events read)` once no event is left.
pub async fn fill_step(
    db: &mut toasty::Db,
    run: &mut Option<Run>,
    fill: &Fill,
) -> toasty::Result<Option<u64>> {
    let mark = mark(db).await?;
    if run.is_none() {
        let to = last_rowid(db).await?;
        if to > mark {
            tracing::info!(
                events = to - mark,
                "web analytics: filling its tables from stored events"
            );
            fill.begin(mark, to);
        }
        *run = Some(Run {
            began: Instant::now(),
            from: mark,
            to,
            read: 0,
            logged: 0,
        });
    }
    let Some(run) = run.as_mut() else {
        return Ok(Some(0));
    };
    let sizes = toasty::sql::query(SIZES)
        .column_types([Type::I64, Type::I64])
        .bind(mark)
        .exec(db)
        .await?;
    let (mut total, mut last) = (0, None);
    for row in sizes {
        let Value::Record(record) = row else { continue };
        let [Value::I64(rowid), Value::I64(bytes)] = record.fields.as_slice() else {
            continue;
        };
        if last.is_some() && total + bytes > FILL_BYTES {
            break;
        }
        total += bytes;
        last = Some(*rowid);
    }
    let Some(last) = last else {
        save(db, mark, true).await?;
        if run.to > run.from {
            let sessions = count(db, "web_sessions").await?;
            let views = count(db, "web_views").await?;
            tracing::info!(
                events = run.read,
                sessions,
                views,
                seconds = run.began.elapsed().as_secs(),
                "web analytics: its tables are filled"
            );
        }
        fill.behind.store(false, Ordering::Release);
        return Ok(Some(run.read));
    };
    let rows = toasty::sql::query(EVENTS)
        .column_types([
            Type::Bytes,
            Type::Bytes,
            Type::String,
            Type::String,
            Type::I64,
            Type::String,
        ])
        .bind(mark)
        .bind(last)
        .exec(db)
        .await?;
    let read = rows.len() as u64;
    let mut events = Vec::new();
    for row in &rows {
        let Value::Record(record) = row else { continue };
        if let [
            Value::Bytes(id),
            Value::Bytes(project),
            Value::String(event),
            Value::String(distinct_id),
            Value::I64(at),
            Value::String(properties),
        ] = record.fields.as_slice()
            && let (Ok(id), Ok(project)) =
                (uuid::Uuid::from_slice(id), uuid::Uuid::from_slice(project))
            && let Some(facts) = WebEvent::read(project, id, event, distinct_id, *at, properties)
        {
            events.push(facts);
        }
    }
    drop(rows);
    let mut tx = db.transaction().await?;
    store(&mut tx, &events, false).await?;
    save(&mut tx, last, false).await?;
    tx.commit().await?;
    run.read += read;
    let span = (run.to - run.from).max(1);
    fill.mark.store(last, Ordering::Relaxed);
    let tenth = ((last - run.from) * 10 / span).min(10);
    if tenth > run.logged && tenth < 10 {
        run.logged = tenth;
        tracing::info!(
            percent = tenth * 10,
            events = run.read,
            seconds = run.began.elapsed().as_secs(),
            "web analytics: filling its tables"
        );
    }
    Ok(None)
}

async fn save(executor: &mut dyn toasty::Executor, mark: i64, done: bool) -> toasty::Result<()> {
    toasty::sql::statement(format!(
        "INSERT INTO backfills (name, after, done, mark) VALUES ('{FILL}', NULL, ?1, ?2) \
         ON CONFLICT (name) DO UPDATE SET done = excluded.done, mark = excluded.mark"
    ))
    .bind(done)
    .bind(mark)
    .exec(executor)
    .await
    .map(drop)
}

async fn count(db: &mut toasty::Db, table: &str) -> toasty::Result<i64> {
    let rows = toasty::sql::query(format!("SELECT CAST(count(*) AS INTEGER) FROM {table}"))
        .column_types([Type::I64])
        .exec(db)
        .await?;
    Ok(match rows.first() {
        Some(Value::Record(record)) => match record.fields.first() {
            Some(Value::I64(count)) => *count,
            _ => 0,
        },
        _ => 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::rows::Binds;
    use crate::intake::writer::{EventWriter, NewEvent};
    use serde_json::{Value as Json, json};

    /// 2026-01-01T00:00:00Z.
    const T0: i64 = 1_767_225_600_000;

    /// `(uuid, event, distinct ID, seconds after T0, properties)`.
    type Sent = (uuid::Uuid, &'static str, &'static str, i64, Json);

    const SESSIONS: &str = "session_id, start_ms, end_ms, hex(entry_uuid), hex(exit_uuid), pageviews, autocaptures, \
         entry_path, exit_path, entry_referring_domain, entry_utm_source, entry_utm_medium, entry_utm_campaign, \
         entry_utm_term, entry_utm_content";
    const VIEWS: &str = "hex(uuid), timestamp_ms, session_id, distinct_id, screen, path, path_from_url, host, \
         referring_domain, utm_source, utm_medium, utm_campaign, browser, os, device_type, country, language, \
         screen_name";

    fn id(n: u128) -> uuid::Uuid {
        uuid::Uuid::from_u128(n)
    }

    async fn open() -> (toasty::Db, uuid::Uuid) {
        (
            crate::db::open("turso::memory:").await.unwrap(),
            uuid::Uuid::now_v7(),
        )
    }

    /// Writes `events` through the writer, as one request.
    async fn write(db: &toasty::Db, project: uuid::Uuid, events: &[Sent]) {
        let (writer, task) = EventWriter::start(db.clone(), 10_000);
        let batch = events
            .iter()
            .map(|(uuid, event, distinct_id, seconds, properties)| {
                let mut properties = properties.as_object().cloned().unwrap_or_default();
                let person = crate::persons::prepare(event, &mut properties);
                let exception = crate::errors::prepare(event, &mut properties);
                NewEvent {
                    uuid: *uuid,
                    project_id: project,
                    event: (*event).to_owned(),
                    distinct_id: (*distinct_id).to_owned(),
                    timestamp_ms: T0 + seconds * 1000,
                    received_at_ms: T0,
                    properties: Json::Object(properties).to_string(),
                    ip: None,
                    person,
                    exception,
                }
            })
            .collect();
        writer.try_send_all(batch).unwrap();
        drop(writer);
        task.await.unwrap();
    }

    /// A table's rows as text, in `columns`' first column's order.
    async fn dump(
        db: &toasty::Db,
        project: uuid::Uuid,
        table: &str,
        columns: &str,
    ) -> Vec<Vec<Option<String>>> {
        let list: Vec<String> = columns
            .split(", ")
            .map(|column| format!("CAST({} AS TEXT)", column.trim()))
            .collect();
        let types = vec![Type::String; list.len()];
        let statement = format!(
            "SELECT {} FROM {table} WHERE project_id = ?1 ORDER BY 1",
            list.join(", ")
        );
        Binds::new(project)
            .query(db, &statement, &types)
            .await
            .unwrap()
            .iter()
            .map(|row| (0..list.len()).map(|at| row.optional_text(at)).collect())
            .collect()
    }

    async fn tables(db: &toasty::Db, project: uuid::Uuid) -> [Vec<Vec<Option<String>>>; 2] {
        [
            dump(db, project, "web_sessions", SESSIONS).await,
            dump(db, project, "web_views", VIEWS).await,
        ]
    }

    async fn sql(db: &toasty::Db, statement: &str) {
        toasty::sql::statement(statement)
            .exec(&mut db.clone())
            .await
            .unwrap();
    }

    /// Empties the web tables and forgets the fill, as before the first start with them.
    async fn forget(db: &toasty::Db) {
        sql(db, "DELETE FROM web_views").await;
        sql(db, "DELETE FROM web_sessions").await;
        sql(db, "DELETE FROM backfills WHERE name = 'web'").await;
    }

    /// Runs a fill to its end, as a start does.
    async fn fill(db: &toasty::Db) -> Fill {
        let (fill, mut db) = (Fill::default(), db.clone());
        check(&mut db, &fill).await.unwrap();
        let mut run = None;
        while fill_step(&mut db, &mut run, &fill).await.unwrap().is_none() {}
        assert_eq!(fill.rebuilding(), None);
        fill
    }

    /// One session told in every order: `signed_up` and the first view tie at 10 s, the smaller uuid entering.
    fn session() -> Vec<Sent> {
        vec![
            (
                id(2),
                "$pageview",
                "a",
                10,
                json!({ "$session_id": "s1", "$pathname": "/a", "$referring_domain": "google.com",
                        "utm_source": "news", "$browser": "Chrome", "$host": "shop.example" }),
            ),
            (
                id(1),
                "signed_up",
                "a",
                10,
                json!({ "$session_id": "s1", "$pathname": "/signup", "utm_source": "mail" }),
            ),
            (
                id(5),
                "$autocapture",
                "a",
                15,
                json!({ "$session_id": "s1", "$pathname": "/a" }),
            ),
            (
                id(3),
                "$pageview",
                "a",
                30,
                json!({ "$session_id": "s1", "$pathname": "/b", "$referring_domain": "x.example" }),
            ),
            (
                id(4),
                "$pageview",
                "a",
                30,
                json!({ "$session_id": "s1", "$current_url": "https://shop.example/c?q=1#top" }),
            ),
            (
                id(6),
                "$screen",
                "a",
                20,
                json!({ "$session_id": "s1", "$screen_name": "Cart" }),
            ),
            (
                id(7),
                "$pageview",
                "b",
                40,
                json!({ "$pathname": "/no-session" }),
            ),
        ]
    }

    #[tokio::test]
    async fn a_session_is_the_same_whatever_the_batches() {
        let (db, project) = open().await;
        write(&db, project, &session()).await;
        let expected = tables(&db, project).await;
        let [sessions, views] = &expected;
        assert_eq!(views.len(), 5, "{views:?}");
        let text = |value: &str| Some(value.to_owned());
        assert_eq!(
            sessions[0],
            [
                text("s1"),
                text(&(T0 + 10_000).to_string()),
                text(&(T0 + 30_000).to_string()),
                text(&hex(id(1))),
                text(&hex(id(4))),
                text("3"),
                text("1"),
                text("/signup"),
                text("/c"),
                None,
                text("mail"),
                None,
                None,
                None,
                None,
            ]
        );
        // The view without a session keeps NULL, never ''; the path from the URL says so.
        let lone = views
            .iter()
            .find(|view| view[0] == text(&hex(id(7))))
            .unwrap();
        assert_eq!(lone[2], None);
        let from_url = views
            .iter()
            .find(|view| view[0] == text(&hex(id(4))))
            .unwrap();
        assert_eq!(
            (from_url[5].clone(), from_url[6].clone()),
            (text("/c"), text("1"))
        );

        // Reversed across two batches.
        let events = session();
        let (db, project) = open().await;
        write(&db, project, &events[3..]).await;
        write(&db, project, &events[..3]).await;
        assert_eq!(tables(&db, project).await, expected);

        // The same batch twice, and a uuid twice in one batch.
        let (db, project) = open().await;
        write(&db, project, &events).await;
        write(&db, project, &events).await;
        let mut twice = events.clone();
        twice.push(events[0].clone());
        write(&db, project, &twice).await;
        assert_eq!(tables(&db, project).await, expected);

        // A stored click sent again later changes nothing.
        let mut later = events[2].clone();
        later.3 = 100;
        write(&db, project, &[later]).await;
        assert_eq!(tables(&db, project).await, expected);

        // A fill over the same events, from nothing and over rows already there, gives the writer's rows.
        forget(&db).await;
        fill(&db).await;
        assert_eq!(tables(&db, project).await, expected);
        sql(&db, "UPDATE backfills SET mark = 0 WHERE name = 'web'").await;
        fill(&db).await;
        assert_eq!(tables(&db, project).await, expected);
    }

    fn hex(id: uuid::Uuid) -> String {
        id.simple().to_string().to_uppercase()
    }

    /// A fill over views, screens and clicks with mean values in every column, the session and the URL gives the
    /// writer's rows.
    #[tokio::test]
    async fn a_fill_over_mean_values_gives_the_writers_rows() {
        let values = crate::query::trends::tests::mean_values();
        let mut keys = crate::query::trends::tests::VIEW_KEYS.to_vec();
        keys.extend(["utm_term", "utm_content", "$current_url", "$session_id"]);
        let events: Vec<Sent> = (0..values.len() * 4)
            .map(|n| {
                let mut properties = serde_json::Map::new();
                for (at, key) in keys.iter().enumerate() {
                    if let Some(value) = &values[(n + at * 7) % values.len()] {
                        properties.insert((*key).to_owned(), value.clone());
                    }
                }
                let kind = ["$pageview", "$screen", "$autocapture"][n % 3];
                let at = (n * 37 % 500) as i64;
                (
                    id(1 + n as u128),
                    kind,
                    ["a", "b"][n % 2],
                    at,
                    Json::Object(properties),
                )
            })
            .collect();
        let (db, project) = open().await;
        write(&db, project, &events).await;
        let expected = tables(&db, project).await;
        assert!(expected[0].len() > 10 && expected[1].len() > 50);
        forget(&db).await;
        fill(&db).await;
        assert_eq!(tables(&db, project).await, expected);
    }

    #[tokio::test]
    async fn a_fill_resumes_where_it_stopped_and_the_writer_moves_its_mark() {
        let (db, project) = open().await;
        let events: Vec<Sent> = (0..2_500)
            .map(|n| {
                let session = format!("s{}", n % 50);
                let kind = if n % 7 == 0 {
                    "$autocapture"
                } else {
                    "$pageview"
                };
                let properties =
                    json!({ "$session_id": session, "$pathname": format!("/p{}", n % 9) });
                (id(1_000 + n as u128), kind, "a", (n * 3) as i64, properties)
            })
            .collect();
        write(&db, project, &events).await;
        let expected = tables(&db, project).await;
        forget(&db).await;

        let (progress, mut handle) = (Fill::default(), db.clone());
        check(&mut handle, &progress).await.unwrap();
        assert_eq!(progress.rebuilding(), Some(0));
        let mut run = None;
        assert_eq!(
            fill_step(&mut handle, &mut run, &progress).await.unwrap(),
            None
        );
        assert!(progress.rebuilding().is_some_and(|percent| percent > 0));
        // A restart drops the run; the next start goes on from the mark, as far along as it was.
        assert!(mark(&mut handle).await.unwrap() > 0);
        let resumed = Fill::default();
        check(&mut handle, &resumed).await.unwrap();
        assert_eq!(resumed.rebuilding(), progress.rebuilding());
        fill(&db).await;
        assert_eq!(tables(&db, project).await, expected);
        let last = last_rowid(&mut handle).await.unwrap();
        assert_eq!(mark(&mut handle).await.unwrap(), last);

        write(
            &db,
            project,
            &[(id(9), "$pageview", "a", 1, json!({ "$session_id": "s1" }))],
        )
        .await;
        assert_eq!(mark(&mut handle).await.unwrap(), last + 1);

        // Rows missing below the mark's gap stop it, and the next start's fill adds them.
        sql(&db, "UPDATE backfills SET mark = 3 WHERE name = 'web'").await;
        sql(
            &db,
            "DELETE FROM web_views WHERE timestamp_ms < 1767225630000",
        )
        .await;
        write(
            &db,
            project,
            &[(id(10), "$pageview", "a", 2, json!({ "$session_id": "s2" }))],
        )
        .await;
        assert_eq!(mark(&mut handle).await.unwrap(), 3);
        let views = dump(&db, project, "web_views", VIEWS).await.len();
        fill(&db).await;
        assert_eq!(mark(&mut handle).await.unwrap(), last + 2);
        assert_eq!(
            dump(&db, project, "web_views", VIEWS).await.len(),
            views + 7
        );
    }

    /// The start's path after an upgrade, with the writer storing events of the sessions the fill reads between two
    /// of its steps: the rows are those the writer alone gives.
    #[tokio::test(flavor = "multi_thread")]
    async fn events_stored_during_a_fill_give_the_writers_rows() {
        let old: Vec<Sent> = (0..8_000)
            .map(|n| {
                let properties = json!({ "$session_id": format!("s{}", n % 40), "$pathname": format!("/p{}", n % 7),
                    "utm_source": format!("u{n}") });
                let kind = if n % 5 == 0 {
                    "$autocapture"
                } else {
                    "$pageview"
                };
                (id(100_000 + n as u128), kind, "a", 1_000 + n as i64, properties)
            })
            .collect();
        // Per session: a view before every other, one after, and a click.
        let new: Vec<Sent> = (0..40)
            .flat_map(|n| {
                let session = format!("s{n}");
                [
                    (
                        id(1 + n),
                        "$pageview",
                        "b",
                        n as i64,
                        json!({ "$session_id": session, "$pathname": "/first" }),
                    ),
                    (
                        id(100 + n),
                        "$pageview",
                        "b",
                        20_000,
                        json!({ "$session_id": session, "$pathname": "/last" }),
                    ),
                    (
                        id(200 + n),
                        "$autocapture",
                        "b",
                        500,
                        json!({ "$session_id": session }),
                    ),
                ]
            })
            .collect();
        let (db, project) = open().await;
        write(&db, project, &old).await;
        write(&db, project, &new).await;
        let expected = tables(&db, project).await;

        let (db, project) = open().await;
        write(&db, project, &old).await;
        forget(&db).await;
        let (writer, task) = EventWriter::start(db.clone(), 10_000);
        check(&mut db.clone(), writer.web()).await.unwrap();
        let fill = tokio::spawn({
            let writer = writer.clone();
            async move { writer.fill_web().await }
        });
        while writer.web().rebuilding() == Some(0) {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let batch: Vec<NewEvent> = new
            .iter()
            .map(|(uuid, event, distinct_id, seconds, properties)| NewEvent {
                uuid: *uuid,
                project_id: project,
                event: (*event).to_owned(),
                distinct_id: (*distinct_id).to_owned(),
                timestamp_ms: T0 + seconds * 1000,
                received_at_ms: T0,
                properties: properties.to_string(),
                ip: None,
                person: crate::persons::PersonStep::Personless,
                exception: None,
            })
            .collect();
        writer.try_send_all(batch).unwrap();
        while count(&mut db.clone(), "events").await.unwrap() < 8_120 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert!(
            writer.web().rebuilding().is_some(),
            "the events went in after the fill"
        );
        assert!(fill.await.unwrap().is_ok());
        drop(writer);
        task.await.unwrap();
        assert_eq!(tables(&db, project).await, expected);
    }

    #[test]
    fn a_long_path_from_the_url_is_that_pathname() {
        let path = format!("/{}", "é".repeat(1_500));
        let read = |properties: Json| {
            WebEvent::read(id(1), id(1), "$pageview", "a", 0, &properties.to_string())
                .unwrap()
                .path
                .unwrap()
        };
        let pathname = read(json!({ "$pathname": path }));
        let from_url = read(json!({ "$current_url": format!("https://shop.example{path}?q=1") }));
        assert_eq!(from_url, pathname);
        assert_eq!(pathname.len(), MAX_TEXT - 1);
    }

    #[tokio::test]
    async fn long_text_is_capped_and_a_long_session_id_is_no_session() {
        let (db, project) = open().await;
        let long = "é".repeat(5_000);
        let id_200 = "s".repeat(200);
        let properties = json!({
            "$session_id": id_200, "$pathname": long, "$referring_domain": long, "utm_source": long,
            "utm_medium": long, "utm_campaign": long, "utm_term": long, "utm_content": long, "$browser": long,
        });
        write(
            &db,
            project,
            &[
                (id(1), "$pageview", "a", 1, properties),
                (
                    id(2),
                    "$pageview",
                    "a",
                    2,
                    json!({ "$session_id": "s".repeat(201) }),
                ),
            ],
        )
        .await;
        let [sessions, views] = tables(&db, project).await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(views[1][2], None, "201 bytes is no session");
        for text in sessions[0].iter().chain(&views[0]).flatten() {
            assert!(text.len() <= MAX_TEXT, "{}", text.len());
        }
        let row: usize = sessions[0].iter().flatten().map(String::len).sum();
        assert!(row <= SESSION_BYTES, "{row} > {SESSION_BYTES}");

        let mut batch = Batch::default();
        let event = |n: u128, session: &str| {
            WebEvent::read(
                project,
                id(n),
                "$pageview",
                "a",
                0,
                &json!({ "$session_id": session }).to_string(),
            )
            .unwrap()
        };
        assert_eq!(batch.add(event(1, "s1")), SESSION_BYTES);
        assert_eq!(batch.add(event(2, "s1")), 0);
        assert_eq!(batch.add(event(3, "s2")), SESSION_BYTES);
    }

    /// Stored text reads as `Property::text()` reads the JSON, and `$session_id` as `CAST(json_extract(…))`.
    #[tokio::test]
    async fn text_is_what_sql_reads() {
        let (db, project) = open().await;
        let values = [
            r#""plain""#,
            r#""""#,
            r#""ü \" \\ \n tab""#,
            "true",
            "false",
            "null",
            "0",
            "-0",
            "12",
            "-7",
            "1.5",
            "1000.0",
            "1E3",
            "1e20",
            "1.0e-7",
            "0.1",
            "-0.0",
            "123456789.123456789",
            "12345678901234567890",
            r#"{ "b" : 1, "a": [1, 2.5, "x y"] }"#,
            "[ 1 , true, null ]",
        ];
        for value in values {
            let json = format!(r#"{{"x": {value}}}"#);
            let mut binds = Binds::new(project);
            let bound = binds.text(&json);
            let statement = format!(
                "SELECT (CASE json_type({bound}, '$.x') WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' \
                 ELSE CAST(json_extract({bound}, '$.x') AS TEXT) END), CAST(json_extract({bound}, '$.x') AS TEXT) \
                 WHERE ?1 IS NOT NULL"
            );
            let rows = binds
                .query(&db, &statement, &[Type::String, Type::String])
                .await
                .unwrap();
            let raw: Box<RawValue> = serde_json::from_str(value).unwrap();
            assert_eq!(text(&raw), rows[0].optional_text(0), "text of {value}");
            assert_eq!(
                session_text(&raw),
                rows[0].optional_text(1),
                "session of {value}"
            );
        }
    }

    /// A real's text is Turso's `CAST(? AS TEXT)`: every exponent, the 1e14 to 1e15 band, 15-digit ties and their
    /// neighbours, 16 and 17 digits, subnormals, and each of them negative.
    #[tokio::test]
    async fn real_text_is_what_turso_casts() {
        let (db, project) = open().await;
        let mut reals: Vec<f64> = Vec::new();
        let mantissas = [
            "1",
            "1.5",
            "9.99999999999999",
            "1.23456789012345",
            "1.234567890123456789",
            "9.999999999999995",
        ];
        for exponent in -324..=308 {
            for mantissa in mantissas {
                reals.push(format!("{mantissa}e{exponent}").parse().unwrap());
            }
        }
        for text in [
            "1e14",
            "1.5e14",
            "999999999999999",
            "123456789012345",
            "100000000000000.5",
            "999999999999999.5",
        ] {
            reals.push(text.parse().unwrap());
        }
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..4_000 {
            reals.push(1e14 + (next() % 9_000_000_000_000_000) as f64 / 10.0);
            let digits = next() % 900_000_000_000_000 + 100_000_000_000_000;
            let tie: f64 = format!("{digits}5e{}", (next() % 60) as i64 - 30)
                .parse()
                .unwrap();
            reals.extend([
                tie,
                f64::from_bits(tie.to_bits() + 1),
                f64::from_bits(tie.to_bits() - 1),
            ]);
            reals.push(f64::from_bits(next() >> 1));
            reals.push(f64::from_bits(next() % (1 << 52)));
        }
        reals.extend([f64::MIN_POSITIVE, f64::MAX, f64::EPSILON, 5e-324]);
        reals.retain(|real| real.is_finite());
        let negatives: Vec<f64> = reals.iter().map(|real| -real).collect();
        reals.extend(negatives);
        assert!(reals.len() > 50_000);
        for chunk in reals.chunks(100) {
            let mut binds = Binds::new(project);
            let columns: Vec<String> = chunk
                .iter()
                .map(|real| format!("CAST({} AS TEXT)", binds.real(*real)))
                .collect();
            let statement = format!("SELECT {} WHERE ?1 IS NOT NULL", columns.join(", "));
            let rows = binds
                .query(&db, &statement, &vec![Type::String; chunk.len()])
                .await
                .unwrap();
            for (at, real) in chunk.iter().enumerate() {
                assert_eq!(real_text(*real), rows[0].text(at), "{real:e}");
            }
        }
    }

    /// The fill seeks events by rowid and views by uuid; it never scans or sorts.
    #[tokio::test]
    async fn the_fill_reads_by_key() {
        let (db, project) = open().await;
        for statement in [
            SIZES.to_owned(),
            EVENTS.replace("?2", "?1 + 10"),
            "SELECT uuid FROM web_views WHERE uuid IN (?1, ?1)".to_owned(),
        ] {
            let plan = Binds::new(project).plan(&db, &statement).await;
            assert!(
                plan.iter().all(|step| step.starts_with("SEARCH")),
                "{statement}: {plan:?}"
            );
        }
    }

    /// A transaction that stores events without their web rows keeps the fill behind once it commits; one that fails
    /// leaves the fill as it found it.
    #[test]
    fn falling_behind_lasts_only_if_its_transaction_commits() {
        let fill = Fill::default();
        fill.falling_behind().committed();
        assert!(fill.rebuilding().is_some());

        let fill = Fill::default();
        let behind = fill.falling_behind();
        assert!(fill.rebuilding().is_some());
        drop(behind);
        assert_eq!(fill.rebuilding(), None);

        fill.fall_behind();
        drop(fill.falling_behind());
        assert!(fill.rebuilding().is_some());
    }
}
