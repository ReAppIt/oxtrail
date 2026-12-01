//! Date ranges, intervals and buckets as PostHog resolves them (docs/compat/query.md §2).
//! Everything is in UTC: projects have no timezone setting yet.

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, ToSpan, Unit, ZonedDateTime};
use serde::Deserialize;

use super::QueryError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interval {
    Minute,
    Hour,
    Day,
    Week,
    Month,
}

impl Interval {
    pub fn parse(text: Option<&str>) -> Result<Self, QueryError> {
        Ok(match text.unwrap_or("day") {
            "minute" => Self::Minute,
            "hour" => Self::Hour,
            "day" => Self::Day,
            "week" => Self::Week,
            "month" => Self::Month,
            other => {
                return Err(QueryError::new(format!(
                    "Interval \"{other}\" isn't supported yet: use minute, hour, day, week or month."
                )));
            }
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
        }
    }

    /// Hour and minute charts keep the time of day; the others work in whole days.
    fn is_sub_day(self) -> bool {
        matches!(self, Self::Minute | Self::Hour)
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct DateRangeInput {
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    #[serde(rename = "explicitDate", default)]
    pub explicit_date: Option<bool>,
    /// Drop the bucket still in progress, so `-7d` means the last 7 whole days.
    #[serde(rename = "excludeIncompletePeriods", default)]
    pub exclude_incomplete: Option<bool>,
}

/// What a relative date moved by: PostHog adjusts ranges by it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Delta {
    pub hours: bool,
    pub days: Option<i64>,
    /// No amount and no `Start`/`End`: `H`, `-Q`, or text that only looked relative.
    pub empty: bool,
}

/// A parsed `date_from` or `date_to`: the time, and the delta when it was relative.
#[derive(Debug, Clone)]
pub struct Parsed {
    pub time: ZonedDateTime,
    pub delta: Option<Delta>,
}

/// Parses an absolute date (ISO 8601, naive means UTC) or a relative one (`-7d`, `-1dStart`, `mStart`, `-24h`…),
/// like PostHog's `relative_date_parse_with_delta_mapping`. Text that matches neither means `now`.
pub fn parse(text: &str, now: &ZonedDateTime, truncate: bool) -> Parsed {
    if let Some(time) = parse_absolute(text) {
        return Parsed { time, delta: None };
    }
    let Some((number, kind, position)) = relative_parts(text) else {
        return Parsed {
            time: now.clone(),
            delta: Some(Delta {
                empty: true,
                ..Delta::default()
            }),
        };
    };
    let mut time = now.clone();
    let mut delta = Delta {
        empty: kind.is_ascii_uppercase() && kind != 'M'
            || number.is_none() && (position.is_none() || !"hdmy".contains(kind)),
        ..Delta::default()
    };
    let amount = number.unwrap_or(0);
    // Absolute parts (`Start`, `End`) apply before the relative amount, as with dateutil's relativedelta.
    match (kind, position) {
        ('h', Some(start)) => {
            time = set_time(&time, time.hour(), if start { 0 } else { 59 }, start)
        }
        ('d', Some(start)) => {
            time = if start {
                day_start(&time)
            } else {
                day_end(&time)
            };
        }
        ('w', Some(start)) => {
            let back = i64::from(time.weekday().to_sunday_zero_offset());
            time = if start {
                add(&time, (-back).days())
            } else {
                add(&time, (6 - back).days())
            };
        }
        ('m', Some(start)) => time = with_day(&time, if start { 1 } else { 31 }),
        ('y', Some(true)) => time = time.with().month(1).day(1).build().unwrap_or(time.clone()),
        ('y', Some(false)) => time = with_day(&time, 31),
        _ => {}
    }
    let span = match kind {
        'h' => {
            delta.hours = number.is_some();
            amount.hours()
        }
        'd' => {
            delta.days = number;
            amount.days()
        }
        'w' => amount.weeks(),
        'm' => amount.months(),
        'M' => amount.minutes(),
        's' => amount.seconds(),
        'q' => (amount * 3).months(),
        'y' => amount.years(),
        _ => Span::new(),
    };
    time = add(&time, span.negate());
    if kind == 'q'
        && let Some(start) = position
    {
        let first = ((i64::from(time.month()) - 1) / 3) * 3 + 1;
        let month = if start { first } else { first + 2 };
        let shifted = time
            .with()
            .month(month as i8)
            .day(1)
            .build()
            .unwrap_or(time.clone());
        time = if start {
            shifted
        } else {
            with_day(&shifted, 31)
        };
    }
    if truncate {
        time = if delta.hours {
            set_time(&time, time.hour(), 0, true)
        } else {
            day_start(&time)
        };
    }
    Parsed {
        time,
        delta: Some(delta),
    }
}

/// `-?(number)?(kind)(Start|End)?`, found anywhere in the text as PostHog's unanchored regex does.
fn relative_parts(text: &str) -> Option<(Option<i64>, char, Option<bool>)> {
    let chars: Vec<char> = text.chars().collect();
    for start in 0..chars.len() {
        let mut index = start;
        if chars[index] == '-' {
            index += 1;
        }
        let digits_start = index;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        let number = (index > digits_start)
            .then(|| {
                chars[digits_start..index]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .ok()
            })
            .flatten();
        let Some(&kind) = chars.get(index) else {
            continue;
        };
        if !"hdwmqysHDWMQY".contains(kind) {
            continue;
        }
        let rest: String = chars[index + 1..].iter().collect();
        let position = if rest.starts_with("Start") {
            Some(true)
        } else if rest.starts_with("End") {
            Some(false)
        } else {
            None
        };
        return Some((number, kind, position));
    }
    None
}

fn parse_absolute(text: &str) -> Option<ZonedDateTime> {
    let text = text.trim();
    if let Ok(timestamp) = text.parse::<Timestamp>() {
        return Some(timestamp.to_zoned_datetime(TimeZone::UTC));
    }
    if let Ok(datetime) = text.replace(' ', "T").parse::<DateTime>() {
        return datetime.to_zoned_datetime(TimeZone::UTC).ok();
    }
    if let Ok(date) = text.parse::<Date>() {
        return date.to_zoned_datetime(TimeZone::UTC).ok();
    }
    // `2026-1-5`: dates without zero padding.
    let mut parts = text.splitn(3, '-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    let date = Date::new(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?).ok()?;
    date.to_zoned_datetime(TimeZone::UTC).ok()
}

fn add(time: &ZonedDateTime, span: Span) -> ZonedDateTime {
    time.checked_add(span).unwrap_or_else(|_| time.clone())
}

fn with_day(time: &ZonedDateTime, day: i8) -> ZonedDateTime {
    let day = day.min(time.date().last_of_month().day());
    time.with()
        .day(day)
        .build()
        .unwrap_or_else(|_| time.clone())
}

fn set_time(time: &ZonedDateTime, hour: i8, minute: i8, start: bool) -> ZonedDateTime {
    let (second, nanos) = if start { (0, 0) } else { (59, 999_999_000) };
    time.with()
        .hour(hour)
        .minute(minute)
        .second(second)
        .subsec_nanosecond(nanos)
        .build()
        .unwrap_or_else(|_| time.clone())
}

pub fn day_start(time: &ZonedDateTime) -> ZonedDateTime {
    time.start_of_day().unwrap_or_else(|_| time.clone())
}

fn day_end(time: &ZonedDateTime) -> ZonedDateTime {
    set_time(time, 23, 59, false)
}

/// The resolved range of one query period, and its buckets.
#[derive(Debug, Clone)]
pub struct Range {
    pub interval: Interval,
    /// `date_from` as resolved, before alignment: `resolved_date_range` reports it.
    pub from: ZonedDateTime,
    pub to: ZonedDateTime,
    /// Events count from here: the first bucket's start, or `from` itself (see [`Range::new`]).
    pub lower: ZonedDateTime,
    pub from_delta: Option<Delta>,
    pub to_delta: Option<Delta>,
    pub explicit: bool,
}

impl Range {
    /// Resolves a query's `dateRange`. `earliest` answers `date_from: "all"`: the first matching event's time.
    pub fn new(
        input: &DateRangeInput,
        interval: Interval,
        now: &ZonedDateTime,
        earliest: Option<ZonedDateTime>,
    ) -> Self {
        let explicit = input.explicit_date.unwrap_or(false);
        // PostHog keeps a delta only for a relative `date_from` other than `all`.
        let (from, from_delta) = match input.date_from.as_deref() {
            Some("all") => (earliest.unwrap_or_else(|| add(now, (-1).weeks())), None),
            Some(text) => {
                let parsed = parse(text, now, interval != Interval::Minute && !explicit);
                (parsed.time, parsed.delta)
            }
            None => (add(&day_start(now), (-7).days()), None),
        };
        let (mut to, to_delta, to_relative) = match input.date_to.as_deref() {
            Some(text) => {
                let parsed = parse(text, now, false);
                let relative = parsed.delta.is_some();
                (parsed.time, parsed.delta, relative)
            }
            None => (now.clone(), None, true),
        };
        if !explicit {
            to = match interval {
                Interval::Day | Interval::Week | Interval::Month => day_end(&to),
                Interval::Hour if to_relative => set_time(&to, to.hour(), 59, false),
                Interval::Minute if to_relative => set_time(&to, to.hour(), to.minute(), false),
                _ => to,
            };
        }
        let mut from = from;
        if input.exclude_incomplete == Some(true) {
            // `date_to` ends with the last whole bucket; `date_from` starts with a whole one.
            let current = align(now, interval);
            if to >= current {
                to = current
                    .checked_sub(jiff::SignedDuration::from_micros(1))
                    .unwrap_or(current);
            }
            if align(&from, interval) != from {
                from = step(&align(&from, interval), interval);
            }
        }
        let exact_lower = explicit
            || (interval.is_sub_day() && from_delta.is_some())
            || (interval == Interval::Day && from_delta.as_ref().is_some_and(|delta| delta.hours));
        let lower = if exact_lower {
            from.clone()
        } else if matches!(interval, Interval::Week | Interval::Month) {
            day_start(&from)
        } else {
            align(&from, interval)
        };
        Self {
            interval,
            from,
            to,
            lower,
            from_delta,
            to_delta,
            explicit,
        }
    }

    /// The previous period of the same length, as PostHog's `get_compare_period_dates` computes it.
    pub fn previous(&self) -> Self {
        let diff = self.from.duration_until(&self.to);
        let mut from = self
            .from
            .checked_sub(diff)
            .unwrap_or_else(|_| self.from.clone());
        let to;
        match self.interval {
            Interval::Minute => to = self.from.clone(),
            Interval::Hour => {
                from = with_time_of(&from, &self.from);
                let end = from.checked_add(diff).unwrap_or_else(|_| from.clone());
                to = end
                    .with()
                    .minute(self.to.minute())
                    .second(self.to.second())
                    .subsec_nanosecond(self.to.subsec_nanosecond())
                    .build()
                    .unwrap_or(end);
            }
            _ => {
                from = with_time_of(&from, &self.from);
                // PostHog's kludge: `-7d` spans 8 days, so a week-on-week comparison shifts by one.
                let weekly = self.interval == Interval::Day
                    && self
                        .from_delta
                        .as_ref()
                        .and_then(|delta| delta.days)
                        .is_some_and(|days| days != 0 && days % 7 == 0)
                    && self.to_delta.as_ref().is_none_or(|delta| delta.empty);
                if weekly {
                    from = add(&from, 1.days());
                }
                let end = from.checked_add(diff).unwrap_or_else(|_| from.clone());
                to = with_time_of(&end, &self.to);
            }
        }
        let lower = if self.explicit || self.interval.is_sub_day() {
            from.clone()
        } else if matches!(self.interval, Interval::Week | Interval::Month) {
            day_start(&from)
        } else {
            align(&from, self.interval)
        };
        Self {
            interval: self.interval,
            from,
            to,
            lower,
            from_delta: None,
            to_delta: None,
            explicit: self.explicit,
        }
    }

    /// Bucket starts, from the aligned `from` to the aligned `to`, at most `limit` of them.
    pub fn buckets(&self, limit: usize) -> Result<Vec<ZonedDateTime>, QueryError> {
        let last = align(&self.to, self.interval);
        let mut bucket = align(&self.from, self.interval);
        let mut buckets = Vec::new();
        while bucket <= last {
            if buckets.len() == limit {
                return Err(QueryError::new(format!(
                    "This range has more than {limit} {}s: pick a longer interval or a shorter range.",
                    self.interval.as_str()
                )));
            }
            let next = step(&bucket, self.interval);
            buckets.push(bucket);
            bucket = next;
        }
        Ok(buckets)
    }

    /// The SQL bounds in Unix milliseconds, both inclusive.
    pub fn millis(&self) -> (i64, i64) {
        let lower = self.lower.timestamp().as_microsecond();
        let upper = self.to.timestamp().as_microsecond();
        (
            lower.div_euclid(1000) + i64::from(lower.rem_euclid(1000) != 0),
            upper.div_euclid(1000),
        )
    }
}

fn with_time_of(date: &ZonedDateTime, time_of: &ZonedDateTime) -> ZonedDateTime {
    let time: Time = time_of.time();
    date.date()
        .to_datetime(time)
        .to_zoned_datetime(TimeZone::UTC)
        .unwrap_or_else(|_| date.clone())
}

/// The start of the bucket holding `time`. Weeks start on Sunday.
pub fn align(time: &ZonedDateTime, interval: Interval) -> ZonedDateTime {
    let trunc = |unit| {
        time.round(
            jiff::ZonedDateTimeRound::new()
                .smallest(unit)
                .mode(jiff::RoundMode::Trunc),
        )
        .unwrap_or_else(|_| time.clone())
    };
    match interval {
        Interval::Minute => trunc(Unit::Minute),
        Interval::Hour => trunc(Unit::Hour),
        Interval::Day => day_start(time),
        Interval::Week => {
            let back = i64::from(time.weekday().to_sunday_zero_offset());
            day_start(&add(time, (-back).days()))
        }
        Interval::Month => day_start(&with_day(time, 1)),
    }
}

fn step(time: &ZonedDateTime, interval: Interval) -> ZonedDateTime {
    shift(time, interval, 1)
}

/// `count` intervals later (earlier when negative).
pub fn shift(time: &ZonedDateTime, interval: Interval, count: i64) -> ZonedDateTime {
    add(
        time,
        match interval {
            Interval::Minute => count.minutes(),
            Interval::Hour => count.hours(),
            Interval::Day => count.days(),
            Interval::Week => count.weeks(),
            Interval::Month => count.months(),
        },
    )
}

/// The SQL expression bucketing `e.timestamp_ms` into the bucket start's milliseconds.
pub fn bucket_sql(interval: Interval) -> &'static str {
    match interval {
        Interval::Minute => "(e.timestamp_ms / 60000) * 60000",
        Interval::Hour => "(e.timestamp_ms / 3600000) * 3600000",
        Interval::Day => "(e.timestamp_ms / 86400000) * 86400000",
        // 1970-01-01 was a Thursday, four days after a Sunday.
        Interval::Week => {
            "((e.timestamp_ms / 86400000) - ((e.timestamp_ms / 86400000) + 4) % 7) * 86400000"
        }
        Interval::Month => {
            "CAST(unixepoch(strftime('%Y-%m-01', e.timestamp_ms / 1000, 'unixepoch')) AS INTEGER) * 1000"
        }
    }
}

/// `days`: `2026-12-01`, or `2026-12-01 14:00:00` for hours and minutes.
pub fn day_text(bucket: &ZonedDateTime, interval: Interval) -> String {
    if interval.is_sub_day() {
        bucket.strftime("%Y-%m-%d %H:%M:%S").to_string()
    } else {
        bucket.strftime("%Y-%m-%d").to_string()
    }
}

/// `labels`: `1-Dec-2026`, `1-Dec 14:00`, `Dec 2026`, or a week such as `1–7 Dec`.
pub fn label(bucket: &ZonedDateTime, range: &Range) -> String {
    match range.interval {
        Interval::Minute | Interval::Hour => bucket.strftime("%-d-%b %H:%M").to_string(),
        Interval::Day => bucket.strftime("%-d-%b-%Y").to_string(),
        Interval::Month => bucket.strftime("%b %Y").to_string(),
        Interval::Week => {
            let start = day_start(bucket).max(day_start(&range.from)).date();
            let end = add(bucket, 6.days()).date().min(range.to.date());
            if start == end {
                start.strftime("%-d-%b-%Y").to_string()
            } else if start.year() != end.year() {
                format!(
                    "{} – {}",
                    start.strftime("%-d-%b-%Y"),
                    end.strftime("%-d-%b-%Y")
                )
            } else if start.month() != end.month() {
                format!("{} – {}", start.strftime("%-d-%b"), end.strftime("%-d-%b"))
            } else {
                format!("{}–{}", start.day(), end.strftime("%-d %b"))
            }
        }
    }
}

/// ISO 8601 in UTC with `Z`, and microseconds only when there are any.
pub fn iso(time: &ZonedDateTime) -> String {
    let timestamp = time.timestamp();
    if timestamp.subsec_microsecond() == 0 {
        timestamp.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        timestamp.strftime("%Y-%m-%dT%H:%M:%S.%6fZ").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> ZonedDateTime {
        "2026-12-01T10:15:30Z"
            .parse::<Timestamp>()
            .unwrap()
            .to_zoned_datetime(TimeZone::UTC)
    }

    fn at(text: &str) -> String {
        iso(&parse(text, &now(), false).time)
    }

    #[test]
    fn relative_dates() {
        assert_eq!(at("-7d"), "2026-11-24T10:15:30Z");
        assert_eq!(
            iso(&parse("-7d", &now(), true).time),
            "2026-11-24T00:00:00Z"
        );
        assert_eq!(
            iso(&parse("-24h", &now(), true).time),
            "2026-11-30T10:00:00Z"
        );
        assert_eq!(at("-1dStart"), "2026-11-30T00:00:00Z");
        assert_eq!(at("dStart"), "2026-12-01T00:00:00Z");
        assert_eq!(at("-1dEnd"), "2026-11-30T23:59:59.999999Z");
        assert_eq!(at("mStart"), "2026-12-01T10:15:30Z");
        assert_eq!(at("-1mStart"), "2026-11-01T10:15:30Z");
        assert_eq!(at("-3m"), "2026-09-01T10:15:30Z");
        assert_eq!(at("yStart"), "2026-01-01T10:15:30Z");
        assert_eq!(at("-1w"), "2026-11-24T10:15:30Z");
        // 2026-12-01 is a Tuesday.
        assert_eq!(at("wStart"), "2026-11-29T10:15:30Z");
        assert_eq!(at("-1qStart"), "2026-07-01T10:15:30Z");
        assert_eq!(at("2026-11-05"), "2026-11-05T00:00:00Z");
        assert_eq!(at("2026-11-05T08:30"), "2026-11-05T08:30:00Z");
        assert_eq!(at("2026-11-05T08:30:00+02:00"), "2026-11-05T06:30:00Z");
        assert_eq!(at("2026-1-5"), "2026-01-05T00:00:00Z");
        assert_eq!(at("nonsense?"), "2026-12-01T10:15:30Z");
    }

    #[test]
    fn last_seven_days_has_eight_buckets() {
        let input = DateRangeInput {
            date_from: Some("-7d".into()),
            ..Default::default()
        };
        let range = Range::new(&input, Interval::Day, &now(), None);
        assert_eq!(iso(&range.from), "2026-11-24T00:00:00Z");
        assert_eq!(iso(&range.to), "2026-12-01T23:59:59.999999Z");
        let buckets = range.buckets(1000).unwrap();
        assert_eq!(buckets.len(), 8);
        assert_eq!(label(&buckets[7], &range), "1-Dec-2026");
        assert_eq!(day_text(&buckets[0], Interval::Day), "2026-11-24");

        let previous = range.previous();
        assert_eq!(iso(&previous.from), "2026-11-17T00:00:00Z");
        assert_eq!(iso(&previous.to), "2026-11-24T23:59:59.999999Z");
    }

    #[test]
    fn hours_and_weeks() {
        let input = DateRangeInput {
            date_from: Some("-24h".into()),
            ..Default::default()
        };
        let range = Range::new(&input, Interval::Hour, &now(), None);
        assert_eq!(range.buckets(1000).unwrap().len(), 25);
        assert_eq!(
            label(&range.buckets(1000).unwrap()[0], &range),
            "30-Nov 10:00"
        );
        assert_eq!(range.millis().0, range.from.timestamp().as_millisecond());

        let input = DateRangeInput {
            date_from: Some("2026-11-25".into()),
            date_to: Some("2026-12-10".into()),
            ..Default::default()
        };
        let range = Range::new(&input, Interval::Week, &now(), None);
        let labels: Vec<String> = range
            .buckets(1000)
            .unwrap()
            .iter()
            .map(|bucket| label(bucket, &range))
            .collect();
        assert_eq!(labels, ["25–28 Nov", "29-Nov – 5-Dec", "6–10 Dec"]);

        let input = DateRangeInput {
            date_from: Some("2025-12-28".into()),
            date_to: Some("2026-01-03".into()),
            ..Default::default()
        };
        let range = Range::new(&input, Interval::Week, &now(), None);
        assert_eq!(
            label(&range.buckets(10).unwrap()[0], &range),
            "28-Dec-2025 – 3-Jan-2026"
        );
    }
}
