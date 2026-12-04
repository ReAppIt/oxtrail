//! Ported from PostHog's `rust/feature-flags` (`property_matching.rs`, `relative_date.rs`; MIT), see
//! THIRD_PARTY_NOTICES.md. Legacy `exact` matching, `null` counts as set, dates in UTC (docs/compat/flags.md §2).

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock};

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, Utc};
use semver::{Version, VersionReq};
use serde_json::Value;

use super::model::{CompiledRegex, Operator, Property, PropertyKind, REGEX_BACKTRACK_LIMIT};

/// Where a person metadata filter's value is kept among the person properties.
const PERSON_METADATA_PREFIX: &str = "__posthog_person_metadata__";
/// Work every filter costs before it reads a value.
const FILTER_WORK: u64 = 100;
/// Work per byte of a value a plain regex scans.
const REGEX_WORK_PER_BYTE: u64 = 4;
/// Work per byte of a value read as a date.
const DATE_WORK_PER_BYTE: u64 = 50;

#[derive(Debug, PartialEq, Eq)]
pub enum MatchError {
    Validation,
    MissingProperty,
    InvalidRegex,
    /// The request's [`Work`] ran out before this filter.
    Exhausted,
}

/// The work one request may do matching filters, in units of about a nanosecond.
#[derive(Debug)]
pub struct Work {
    spent: Cell<u64>,
    limit: u64,
}

impl Work {
    pub fn new(limit: u64) -> Self {
        Self {
            spent: Cell::new(0),
            limit,
        }
    }

    pub fn unbounded() -> Self {
        Self::new(u64::MAX)
    }

    /// Counts `units`; `Err` when that would pass the limit, and from then on.
    pub fn charge(&self, units: u64) -> Result<(), MatchError> {
        let spent = self.spent.get().saturating_add(units);
        self.spent.set(spent);
        if spent > self.limit {
            Err(MatchError::Exhausted)
        } else {
            Ok(())
        }
    }

    pub fn spent(&self) -> u64 {
        self.spent.get()
    }

    pub fn exhausted(&self) -> bool {
        self.spent.get() > self.limit
    }
}

/// A filter's value as matching reads it, worked out once.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The key a person metadata filter reads.
    metadata_key: Option<String>,
    value: PreparedValue,
}

#[derive(Debug, Clone)]
enum PreparedValue {
    /// `exact`: the truthiness of a boolean-like value, else the texts lowercased.
    Exact {
        truth: Option<bool>,
        empty_list: bool,
        texts: Vec<String>,
    },
    /// `icontains`, `starts_with`, `ends_with` and their negations: the ASCII-lowercased text.
    Ascii(String),
    /// `icontains_multi`: each needle ASCII-lowercased.
    Needles(Vec<String>),
    Regex(CompiledRegex),
    Number(Option<f64>),
    Between(Option<(f64, f64)>),
    Version(Option<Version>),
    Requirement(Option<VersionReq>),
    Date(FilterDate),
    Unused,
}

#[derive(Debug, Clone)]
enum FilterDate {
    Relative(i64, char),
    Fixed(Option<DateTime<Utc>>),
}

impl Prepared {
    pub fn new(property: &Property) -> Self {
        let metadata_key = (property.kind == PropertyKind::PersonMetadata)
            .then(|| format!("{PERSON_METADATA_PREFIX}{}", property.key));
        let operator = property.operator.unwrap_or(Operator::Exact);
        let value = match property.value.as_ref() {
            None => PreparedValue::Unused,
            Some(value) => prepare(operator, value),
        };
        Self {
            metadata_key,
            value,
        }
    }

    /// The compiled pattern of a regex filter.
    pub fn regex(&self) -> Option<&CompiledRegex> {
        match &self.value {
            PreparedValue::Regex(regex) => Some(regex),
            _ => None,
        }
    }

    /// Bytes it holds beyond its own size.
    pub fn heap_bytes(&self) -> usize {
        let texts = |texts: &[String]| {
            texts
                .iter()
                .map(|text| text.capacity() + std::mem::size_of::<String>())
                .sum::<usize>()
        };
        self.metadata_key.as_ref().map_or(0, String::capacity)
            + match &self.value {
                PreparedValue::Exact { texts: all, .. } | PreparedValue::Needles(all) => texts(all),
                PreparedValue::Ascii(text) => text.capacity(),
                PreparedValue::Regex(regex) => regex.weight(),
                PreparedValue::Version(Some(_)) => 64,
                PreparedValue::Requirement(Some(requirement)) => requirement.comparators.len() * 64,
                _ => 0,
            }
    }
}

fn prepare(operator: Operator, value: &Value) -> PreparedValue {
    match operator {
        Operator::Exact | Operator::IsNot => {
            if truthy_or_falsy(value) {
                return PreparedValue::Exact {
                    truth: Some(truthy(value)),
                    empty_list: false,
                    texts: Vec::new(),
                };
            }
            let texts = match value {
                Value::Array(values) => values
                    .iter()
                    .map(|value| text(value).to_lowercase())
                    .collect(),
                single => vec![text(single).to_lowercase()],
            };
            PreparedValue::Exact {
                truth: None,
                empty_list: matches!(value, Value::Array(values) if values.is_empty()),
                texts,
            }
        }
        Operator::Icontains
        | Operator::NotIcontains
        | Operator::StartsWith
        | Operator::NotStartsWith
        | Operator::EndsWith
        | Operator::NotEndsWith => PreparedValue::Ascii(text(value).to_ascii_lowercase()),
        Operator::IcontainsMulti | Operator::NotIcontainsMulti => {
            let needles = match value {
                Value::Array(needles) => needles.iter().collect(),
                single => vec![single],
            };
            PreparedValue::Needles(
                needles
                    .into_iter()
                    .map(|needle| text(needle).to_ascii_lowercase())
                    .collect(),
            )
        }
        Operator::Regex | Operator::NotRegex => {
            PreparedValue::Regex(CompiledRegex::new(&text(value)))
        }
        Operator::Gt | Operator::Gte | Operator::Lt | Operator::Lte => {
            PreparedValue::Number(number(value))
        }
        Operator::Between | Operator::NotBetween => {
            let bounds = value
                .as_array()
                .map(Vec::as_slice)
                .and_then(|bounds| <&[Value; 2]>::try_from(bounds).ok())
                .and_then(|[low, high]| Some((number(low)?, number(high)?)))
                .filter(|(low, high)| !low.is_nan() && !high.is_nan() && low <= high);
            PreparedValue::Between(bounds)
        }
        Operator::SemverGt
        | Operator::SemverGte
        | Operator::SemverLt
        | Operator::SemverLte
        | Operator::SemverEq
        | Operator::SemverNeq => PreparedValue::Version(semver(value)),
        Operator::SemverTilde | Operator::SemverCaret | Operator::SemverWildcard => {
            PreparedValue::Requirement(requirement(operator, value))
        }
        Operator::IsDateExact | Operator::IsDateAfter | Operator::IsDateBefore => {
            PreparedValue::Date(match value.as_str() {
                Some(text) => match relative_parts(text) {
                    Some((number, unit)) => FilterDate::Relative(number, unit),
                    None => FilterDate::Fixed(parse_date(text, Utc::now())),
                },
                None => FilterDate::Fixed(None),
            })
        }
        Operator::IsSet
        | Operator::IsNotSet
        | Operator::In
        | Operator::NotIn
        | Operator::FlagEvaluatesTo => PreparedValue::Unused,
    }
}

/// What filters read from one request value, each worked out once per request.
#[derive(Debug, Default)]
pub struct Derived {
    text: OnceLock<String>,
    lower: OnceLock<String>,
    ascii_lower: OnceLock<String>,
    truthy: OnceLock<bool>,
    number: OnceLock<Option<f64>>,
    version: OnceLock<Option<Version>>,
    date: OnceLock<Option<DateTime<Utc>>>,
}

/// A request value and its [`Derived`] forms.
#[derive(Clone, Copy)]
pub struct Actual<'v> {
    pub value: &'v Value,
    pub derived: &'v Derived,
}

impl<'v> Actual<'v> {
    fn text(&self) -> &'v str {
        match self.value {
            Value::String(text) => text,
            other => self.derived.text.get_or_init(|| other.to_string()),
        }
    }

    fn size(&self) -> u64 {
        match self.value {
            Value::String(text) => text.len() as u64,
            other => crate::intake::json_len(other) as u64,
        }
    }

    fn lower(&self, work: &Work) -> Result<&'v str, MatchError> {
        if let Some(lower) = self.derived.lower.get() {
            return Ok(lower);
        }
        work.charge(self.size())?;
        Ok(self
            .derived
            .lower
            .get_or_init(|| self.text().to_lowercase()))
    }

    fn ascii_lower(&self, work: &Work) -> Result<&'v str, MatchError> {
        if let Some(lower) = self.derived.ascii_lower.get() {
            return Ok(lower);
        }
        work.charge(self.size())?;
        Ok(self
            .derived
            .ascii_lower
            .get_or_init(|| self.text().to_ascii_lowercase()))
    }

    fn truthy(&self, work: &Work) -> Result<bool, MatchError> {
        if let Some(truthy) = self.derived.truthy.get() {
            return Ok(*truthy);
        }
        work.charge(self.size())?;
        Ok(*self.derived.truthy.get_or_init(|| truthy(self.value)))
    }

    fn number(&self, work: &Work) -> Result<Option<f64>, MatchError> {
        if let Some(number) = self.derived.number.get() {
            return Ok(*number);
        }
        work.charge(self.size())?;
        Ok(*self.derived.number.get_or_init(|| number(self.value)))
    }

    fn version(&self, work: &Work) -> Result<Option<&'v Version>, MatchError> {
        if let Some(version) = self.derived.version.get() {
            return Ok(version.as_ref());
        }
        work.charge(self.size())?;
        Ok(self
            .derived
            .version
            .get_or_init(|| semver(self.value))
            .as_ref())
    }

    fn date(&self, now: DateTime<Utc>, work: &Work) -> Result<Option<DateTime<Utc>>, MatchError> {
        if let Some(date) = self.derived.date.get() {
            return Ok(*date);
        }
        work.charge(self.size().saturating_mul(DATE_WORK_PER_BYTE))?;
        Ok(*self
            .derived
            .date
            .get_or_init(|| actual_date(self.value, now)))
    }
}

/// A value as text: a string's contents, else its JSON.
pub fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        other => text(other).parse().ok(),
    }
}

/// Whether `property` matches `values`; with `partial`, a missing key is an error rather than "not set".
pub fn match_property(
    property: &Property,
    values: &HashMap<String, Value>,
    partial: bool,
    now: DateTime<Utc>,
) -> Result<bool, MatchError> {
    let prepared = property.prepared();
    let key = lookup_key(property, prepared);
    if partial && !values.contains_key(key) {
        return Err(MatchError::MissingProperty);
    }
    let derived = Derived::default();
    let actual = values.get(key).map(|value| Actual {
        value,
        derived: &derived,
    });
    match_actual(property, actual, now, &Work::unbounded())
}

/// The key `property` reads among the values.
pub fn lookup_key<'p>(property: &'p Property, prepared: &'p Prepared) -> &'p str {
    prepared.metadata_key.as_deref().unwrap_or(&property.key)
}

/// Whether `property` matches `actual` (`None`: not set), counting the work against `work` before doing it.
pub fn match_actual(
    property: &Property,
    actual: Option<Actual<'_>>,
    now: DateTime<Utc>,
    work: &Work,
) -> Result<bool, MatchError> {
    work.charge(FILTER_WORK)?;
    let operator = property.operator.unwrap_or(Operator::Exact);
    if matches!(operator, Operator::IsSet | Operator::IsNotSet) {
        return Ok(actual.is_some() == (operator == Operator::IsSet));
    }
    if property.value.is_none() {
        return Ok(false);
    }
    let prepared = &property.prepared().value;

    match (operator, prepared) {
        (
            Operator::Exact | Operator::IsNot,
            PreparedValue::Exact {
                truth,
                empty_list,
                texts,
            },
        ) => Ok(match actual {
            Some(actual) => {
                let equal = match truth {
                    Some(truth) => actual.truthy(work)? == *truth,
                    None if *empty_list => actual.truthy(work)?,
                    None => {
                        let target = actual.lower(work)?;
                        work.charge(texts.iter().map(|text| text.len() as u64).sum())?;
                        texts.iter().any(|text| text == target)
                    }
                };
                equal == (operator == Operator::Exact)
            }
            None => operator == Operator::IsNot,
        }),
        (Operator::Icontains | Operator::NotIcontains, PreparedValue::Ascii(needle)) => {
            Ok(match actual {
                Some(actual) => {
                    let haystack = actual.ascii_lower(work)?;
                    work.charge(haystack.len() as u64 + needle.len() as u64)?;
                    haystack.contains(needle.as_str()) == (operator == Operator::Icontains)
                }
                None => operator == Operator::NotIcontains,
            })
        }
        (Operator::StartsWith | Operator::NotStartsWith, PreparedValue::Ascii(prefix)) => {
            Ok(match actual {
                Some(actual) => {
                    let haystack = actual.ascii_lower(work)?;
                    work.charge(prefix.len() as u64)?;
                    haystack.starts_with(prefix.as_str()) == (operator == Operator::StartsWith)
                }
                None => operator == Operator::NotStartsWith,
            })
        }
        (Operator::EndsWith | Operator::NotEndsWith, PreparedValue::Ascii(suffix)) => {
            Ok(match actual {
                Some(actual) => {
                    let haystack = actual.ascii_lower(work)?;
                    work.charge(suffix.len() as u64)?;
                    haystack.ends_with(suffix.as_str()) == (operator == Operator::EndsWith)
                }
                None => operator == Operator::NotEndsWith,
            })
        }
        (
            Operator::IcontainsMulti | Operator::NotIcontainsMulti,
            PreparedValue::Needles(needles),
        ) => Ok(match actual {
            Some(actual) => {
                let haystack = actual.ascii_lower(work)?;
                let mut found = false;
                for needle in needles {
                    work.charge(haystack.len() as u64 + needle.len() as u64)?;
                    if haystack.contains(needle.as_str()) {
                        found = true;
                        break;
                    }
                }
                found == (operator == Operator::IcontainsMulti)
            }
            None => operator == Operator::NotIcontainsMulti,
        }),
        (Operator::Regex | Operator::NotRegex, PreparedValue::Regex(regex)) => {
            let Some(actual) = actual else {
                return Ok(operator == Operator::NotRegex);
            };
            let CompiledRegex::Compiled {
                regex, hard, parts, ..
            } = regex
            else {
                return Ok(false);
            };
            let haystack = actual.text();
            work.charge(regex_work(haystack.len(), *hard, *parts))?;
            let found = regex
                .is_match(haystack)
                .map_err(|_| MatchError::InvalidRegex)?;
            Ok(found == (operator == Operator::Regex))
        }
        (
            Operator::Gt | Operator::Gte | Operator::Lt | Operator::Lte,
            PreparedValue::Number(expected),
        ) => {
            let Some(actual) = actual else {
                return Ok(false);
            };
            let actual = actual.number(work)?.ok_or(MatchError::Validation)?;
            let expected = expected.ok_or(MatchError::Validation)?;
            Ok(match operator {
                Operator::Gt => actual > expected,
                Operator::Gte => actual >= expected,
                Operator::Lt => actual < expected,
                _ => actual <= expected,
            })
        }
        (Operator::Between | Operator::NotBetween, PreparedValue::Between(bounds)) => {
            let Some((low, high)) = *bounds else {
                return Err(MatchError::Validation);
            };
            let actual = match actual {
                Some(actual) => actual.number(work)?,
                None => None,
            };
            let Some(actual) = actual else {
                return Ok(operator == Operator::NotBetween);
            };
            if actual.is_nan() {
                return Ok(false);
            }
            Ok((actual >= low && actual <= high) == (operator == Operator::Between))
        }
        (
            Operator::SemverGt
            | Operator::SemverGte
            | Operator::SemverLt
            | Operator::SemverLte
            | Operator::SemverEq
            | Operator::SemverNeq,
            PreparedValue::Version(expected),
        ) => {
            let actual = match actual {
                Some(actual) => actual.version(work)?,
                None => None,
            };
            let Some(actual) = actual else {
                return Ok(false);
            };
            let expected = expected.as_ref().ok_or(MatchError::Validation)?;
            Ok(match operator {
                Operator::SemverGt => actual > expected,
                Operator::SemverGte => actual >= expected,
                Operator::SemverLt => actual < expected,
                Operator::SemverLte => actual <= expected,
                Operator::SemverEq => actual == expected,
                _ => actual != expected,
            })
        }
        (
            Operator::SemverTilde | Operator::SemverCaret | Operator::SemverWildcard,
            PreparedValue::Requirement(requirement),
        ) => {
            let actual = match actual {
                Some(actual) => actual.version(work)?,
                None => None,
            };
            let Some(actual) = actual else {
                return Ok(false);
            };
            let requirement = requirement.as_ref().ok_or(MatchError::Validation)?;
            Ok(requirement.matches(actual))
        }
        (
            Operator::IsDateExact | Operator::IsDateAfter | Operator::IsDateBefore,
            PreparedValue::Date(expected),
        ) => {
            let actual = match actual {
                Some(actual) => actual.date(now, work)?,
                None => None,
            };
            let Some(actual) = actual else {
                return Ok(false);
            };
            let expected = match expected {
                FilterDate::Relative(number, unit) => {
                    relative(*number, *unit, now.naive_utc()).map(|naive| naive.and_utc())
                }
                FilterDate::Fixed(date) => *date,
            };
            let Some(expected) = expected else {
                return Ok(false);
            };
            Ok(match operator {
                Operator::IsDateBefore => actual < expected,
                Operator::IsDateAfter => actual > expected,
                _ => actual == expected,
            })
        }
        (Operator::In | Operator::NotIn | Operator::FlagEvaluatesTo, _) => {
            Err(MatchError::Validation)
        }
        _ => unreachable!("a filter is prepared for its own operator"),
    }
}

/// The work of matching a regex against `len` bytes: linear without a lookaround, else up to
/// [`REGEX_BACKTRACK_LIMIT`] backtracks from each start, each part scanning the rest of the value.
pub fn regex_work(len: usize, hard: bool, parts: usize) -> u64 {
    let len = len as u64;
    if !hard {
        return len.saturating_mul(REGEX_WORK_PER_BYTE).max(1);
    }
    let starts = len.saturating_add(1);
    starts
        .saturating_mul(starts.min(REGEX_BACKTRACK_LIMIT as u64 + 1))
        .saturating_mul(parts.max(1) as u64)
}

fn truthy_or_falsy(value: &Value) -> bool {
    match value {
        Value::Bool(_) => true,
        Value::String(text) => {
            text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false")
        }
        Value::Array(values) => values.iter().all(truthy_or_falsy),
        _ => false,
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::String(text) => text.eq_ignore_ascii_case("true"),
        Value::Array(values) => values.iter().all(truthy),
        _ => false,
    }
}

fn strip_v(version: &str) -> &str {
    version.strip_prefix('v').unwrap_or(version).trim()
}

fn strip_leading_zeros(part: &str) -> &str {
    if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return part;
    }
    let trimmed = part.trim_start_matches('0');
    if trimmed.is_empty() { "0" } else { trimmed }
}

/// `3.08` → `3.8.0`: leading zeros stripped and missing parts padded, any `-pre`/`+build` kept.
fn canonical_version(version: &str) -> String {
    let (core, suffix) = version
        .find(['-', '+'])
        .map_or((version, ""), |at| version.split_at(at));
    let mut parts: Vec<&str> = core.split('.').map(strip_leading_zeros).collect();
    while parts.len() < 3 {
        parts.push("0");
    }
    format!("{}{suffix}", parts.join("."))
}

/// A value read as a semantic version, after [`canonical_version`].
pub fn semver(value: &Value) -> Option<Version> {
    Version::parse(&canonical_version(strip_v(&text(value)))).ok()
}

/// Whether a semver filter value is one PostHog's matcher can read.
pub fn semver_filter_valid(operator: Operator, value: &Value) -> bool {
    match operator {
        Operator::SemverTilde | Operator::SemverCaret | Operator::SemverWildcard => {
            requirement(operator, value).is_some()
        }
        _ => semver(value).is_some(),
    }
}

/// The requirement a `semver_tilde`, `semver_caret` or `semver_wildcard` filter's value makes.
fn requirement(operator: Operator, value: &Value) -> Option<VersionReq> {
    let written = text(value);
    let normalized = strip_v(&written);
    let requirement = match operator {
        Operator::SemverTilde => format!("~{}", canonical_version(normalized)),
        Operator::SemverCaret => format!("^{}", canonical_version(normalized)),
        _ => normalized
            .split('.')
            .map(strip_leading_zeros)
            .collect::<Vec<_>>()
            .join(".")
            .replace('*', "x"),
    };
    VersionReq::parse(&requirement).ok()
}

static RELATIVE_DATE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^-?(?P<number>[0-9]+)(?P<interval>[hdwmy])$").expect("valid pattern")
});

const NAIVE_FORMATS: [&str; 4] = [
    "%Y-%m-%d %H:%M:%S%.f",
    "%Y-%m-%dT%H:%M:%S%.f",
    "%Y-%m-%d %H:%M",
    "%Y-%m-%dT%H:%M",
];

/// A filter's date: relative (`7d`, `-2w`), RFC 3339, a naive date or time (UTC), or what dateparser reads (UTC).
pub fn parse_date(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if RELATIVE_DATE.is_match(text) {
        return relative_date(text, now.naive_utc()).map(|naive| naive.and_utc());
    }
    if let Ok(date) = DateTime::parse_from_rfc3339(text) {
        return Some(date.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc());
    }
    for format in NAIVE_FORMATS {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(naive.and_utc());
        }
    }
    dateparser::parse_with_timezone(text, &Utc).ok()
}

fn actual_date(value: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match value {
        Value::String(text) => match text.parse::<f64>() {
            Ok(seconds) => from_seconds(seconds),
            Err(_) => parse_date(text, now),
        },
        Value::Number(number) => from_seconds(number.as_f64()?),
        _ => None,
    }
}

fn from_seconds(seconds: f64) -> Option<DateTime<Utc>> {
    let whole = seconds.floor() as i64;
    let nanos = ((seconds % 1.0) * 1_000_000_000.0).round() as u32;
    DateTime::from_timestamp(whole, nanos)
}

/// A relative date's number and unit (`h`, `d`, `w`, `m`, `y`); `None` when it isn't one or is 10,000 or more.
fn relative_parts(text: &str) -> Option<(i64, char)> {
    let captures = RELATIVE_DATE.captures(text)?;
    let number: i64 = captures.name("number")?.as_str().parse().ok()?;
    if number >= 10_000 {
        return None;
    }
    let unit = captures.name("interval")?.as_str().chars().next()?;
    Some((number, unit))
}

fn relative_date(text: &str, now: NaiveDateTime) -> Option<NaiveDateTime> {
    let (number, unit) = relative_parts(text)?;
    relative(number, unit, now)
}

/// `now` moved back `number` units, as PostHog's month and year loops step it, in at most 48 steps.
fn relative(number: i64, unit: char, now: NaiveDateTime) -> Option<NaiveDateTime> {
    match unit {
        'h' => Some(now - Duration::hours(number)),
        'd' => Some(now - Duration::days(number)),
        'w' => Some(now - Duration::weeks(number)),
        'm' => {
            let months = i64::from(now.year()) * 12 + i64::from(now.month0()) - number;
            let year = i32::try_from(months.div_euclid(12)).ok()?;
            let month = u32::try_from(months.rem_euclid(12)).ok()? + 1;
            let mut day = now.day();
            let mut back = (i64::from(now.year()) * 12 + i64::from(now.month0()), 0);
            while back.1 < number.min(48) && day > 28 {
                back = (back.0 - 1, back.1 + 1);
                let year = i32::try_from(back.0.div_euclid(12)).ok()?;
                let month = u32::try_from(back.0.rem_euclid(12)).ok()? + 1;
                day = day.min(last_day(year, month));
            }
            Some(NaiveDate::from_ymd_opt(year, month, day)?.and_time(now.time()))
        }
        'y' => {
            let year = i32::try_from(i64::from(now.year()) - number).ok()?;
            // The year before a leap day's year has no 29 February, and the loop kept the 28th from then on.
            let day = if now.month() == 2 && number > 0 {
                now.day().min(28)
            } else {
                now.day()
            };
            Some(NaiveDate::from_ymd_opt(year, now.month(), day)?.and_time(now.time()))
        }
        _ => None,
    }
}

fn last_day(year: i32, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

#[cfg(test)]
mod tests;
