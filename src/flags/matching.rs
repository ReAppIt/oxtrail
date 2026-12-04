//! Ported from PostHog's `rust/feature-flags` (`property_matching.rs`, `relative_date.rs`; MIT), see
//! THIRD_PARTY_NOTICES.md. Legacy `exact` matching, `null` counts as set, dates in UTC (docs/compat/flags.md §2).

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, Utc};
use semver::{Version, VersionReq};
use serde_json::Value;

use super::model::{CompiledRegex, Operator, Property, PropertyKind};

/// Where a person metadata filter's value is kept among the person properties.
const PERSON_METADATA_PREFIX: &str = "__posthog_person_metadata__";

#[derive(Debug, PartialEq, Eq)]
pub enum MatchError {
    Validation,
    MissingProperty,
    InvalidRegex,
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
    let metadata_key;
    let key = if property.kind == PropertyKind::PersonMetadata {
        metadata_key = format!("{PERSON_METADATA_PREFIX}{}", property.key);
        metadata_key.as_str()
    } else {
        property.key.as_str()
    };
    if partial && !values.contains_key(key) {
        return Err(MatchError::MissingProperty);
    }
    let operator = property.operator.unwrap_or(Operator::Exact);
    let actual = values.get(key);
    if matches!(operator, Operator::IsSet | Operator::IsNotSet) {
        return Ok(actual.is_some() == (operator == Operator::IsSet));
    }
    let Some(value) = property.value.as_ref() else {
        return Ok(false);
    };

    match operator {
        Operator::Exact | Operator::IsNot => Ok(match actual {
            Some(actual) => exact(value, actual) == (operator == Operator::Exact),
            None => operator == Operator::IsNot,
        }),
        Operator::Icontains | Operator::NotIcontains => Ok(match actual {
            Some(actual) => {
                let found = text(actual)
                    .to_ascii_lowercase()
                    .contains(&text(value).to_ascii_lowercase());
                found == (operator == Operator::Icontains)
            }
            None => operator == Operator::NotIcontains,
        }),
        Operator::StartsWith | Operator::NotStartsWith => Ok(match actual {
            Some(actual) => {
                let found = text(actual)
                    .to_ascii_lowercase()
                    .starts_with(&text(value).to_ascii_lowercase());
                found == (operator == Operator::StartsWith)
            }
            None => operator == Operator::NotStartsWith,
        }),
        Operator::EndsWith | Operator::NotEndsWith => Ok(match actual {
            Some(actual) => {
                let found = text(actual)
                    .to_ascii_lowercase()
                    .ends_with(&text(value).to_ascii_lowercase());
                found == (operator == Operator::EndsWith)
            }
            None => operator == Operator::NotEndsWith,
        }),
        Operator::IcontainsMulti | Operator::NotIcontainsMulti => Ok(match actual {
            Some(actual) => {
                let haystack = text(actual).to_ascii_lowercase();
                let contains =
                    |needle: &Value| haystack.contains(&text(needle).to_ascii_lowercase());
                let found = match value {
                    Value::Array(needles) => needles.iter().any(contains),
                    single => contains(single),
                };
                found == (operator == Operator::IcontainsMulti)
            }
            None => operator == Operator::NotIcontainsMulti,
        }),
        Operator::Regex | Operator::NotRegex => {
            let Some(actual) = actual else {
                return Ok(operator == Operator::NotRegex);
            };
            let compiled;
            let regex = match &property.regex {
                Some(regex) => regex,
                None => {
                    compiled = CompiledRegex::new(&text(value));
                    &compiled
                }
            };
            let CompiledRegex::Compiled(regex) = regex else {
                return Ok(false);
            };
            let found = regex
                .is_match(&text(actual))
                .map_err(|_| MatchError::InvalidRegex)?;
            Ok(found == (operator == Operator::Regex))
        }
        Operator::Gt | Operator::Gte | Operator::Lt | Operator::Lte => {
            let Some(actual) = actual else {
                return Ok(false);
            };
            let actual = number(actual).ok_or(MatchError::Validation)?;
            let expected = number(value).ok_or(MatchError::Validation)?;
            Ok(match operator {
                Operator::Gt => actual > expected,
                Operator::Gte => actual >= expected,
                Operator::Lt => actual < expected,
                _ => actual <= expected,
            })
        }
        Operator::Between | Operator::NotBetween => {
            let Some([low, high]) = value
                .as_array()
                .map(Vec::as_slice)
                .and_then(|b| <&[Value; 2]>::try_from(b).ok())
            else {
                return Err(MatchError::Validation);
            };
            let (Some(low), Some(high)) = (number(low), number(high)) else {
                return Err(MatchError::Validation);
            };
            if low.is_nan() || high.is_nan() || low > high {
                return Err(MatchError::Validation);
            }
            let Some(actual) = actual.and_then(number) else {
                return Ok(operator == Operator::NotBetween);
            };
            if actual.is_nan() {
                return Ok(false);
            }
            Ok((actual >= low && actual <= high) == (operator == Operator::Between))
        }
        Operator::SemverGt
        | Operator::SemverGte
        | Operator::SemverLt
        | Operator::SemverLte
        | Operator::SemverEq
        | Operator::SemverNeq => {
            let Some(actual) = actual.and_then(semver) else {
                return Ok(false);
            };
            let expected = semver(value).ok_or(MatchError::Validation)?;
            Ok(match operator {
                Operator::SemverGt => actual > expected,
                Operator::SemverGte => actual >= expected,
                Operator::SemverLt => actual < expected,
                Operator::SemverLte => actual <= expected,
                Operator::SemverEq => actual == expected,
                _ => actual != expected,
            })
        }
        Operator::SemverTilde | Operator::SemverCaret | Operator::SemverWildcard => {
            let Some(actual) = actual.and_then(semver) else {
                return Ok(false);
            };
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
            let requirement =
                VersionReq::parse(&requirement).map_err(|_| MatchError::Validation)?;
            Ok(requirement.matches(&actual))
        }
        Operator::IsDateExact | Operator::IsDateAfter | Operator::IsDateBefore => {
            let Some(actual) = actual.and_then(|actual| actual_date(actual, now)) else {
                return Ok(false);
            };
            let Some(expected) = value.as_str().and_then(|text| parse_date(text, now)) else {
                return Ok(false);
            };
            Ok(match operator {
                Operator::IsDateBefore => actual < expected,
                Operator::IsDateAfter => actual > expected,
                _ => actual == expected,
            })
        }
        Operator::In | Operator::NotIn | Operator::FlagEvaluatesTo => Err(MatchError::Validation),
        Operator::IsSet | Operator::IsNotSet => unreachable!("answered above"),
    }
}

/// Legacy `exact`: a boolean-like filter compares truthiness, else case-insensitive text (any of a list).
fn exact(value: &Value, actual: &Value) -> bool {
    if truthy_or_falsy(value) {
        return truthy(value) == truthy(actual);
    }
    match value {
        Value::Array(values) if values.is_empty() => truthy(actual),
        Value::Array(values) => {
            let target = text(actual).to_lowercase();
            values
                .iter()
                .any(|value| text(value).to_lowercase() == target)
        }
        single => text(single).to_lowercase() == text(actual).to_lowercase(),
    }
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
            let property = Property {
                key: String::new(),
                value: Some(value.clone()),
                operator: Some(operator),
                kind: PropertyKind::Person,
                group_type_index: None,
                regex: None,
            };
            let probe = HashMap::from([(String::new(), Value::from("1.0.0"))]);
            match_property(&property, &probe, false, Utc::now()).is_ok()
        }
        _ => semver(value).is_some(),
    }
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

fn relative_date(text: &str, now: NaiveDateTime) -> Option<NaiveDateTime> {
    let captures = RELATIVE_DATE.captures(text)?;
    let number: i64 = captures.name("number")?.as_str().parse().ok()?;
    if number >= 10_000 {
        return None;
    }
    match captures.name("interval")?.as_str() {
        "h" => Some(now - Duration::hours(number)),
        "d" => Some(now - Duration::days(number)),
        "w" => Some(now - Duration::weeks(number)),
        "m" => {
            let mut result = now;
            for _ in 0..number {
                let (year, month) = match result.month() {
                    1 => (result.year() - 1, 12),
                    month => (result.year(), month - 1),
                };
                let day = result.day().min(last_day(year, month));
                result = NaiveDate::from_ymd_opt(year, month, day)?.and_time(result.time());
            }
            Some(result)
        }
        "y" => {
            let mut result = now;
            for _ in 0..number {
                let year = result.year() - 1;
                let month = result.month();
                let day = if month == 2 {
                    result.day().min(last_day(year, month))
                } else {
                    result.day()
                };
                result = NaiveDate::from_ymd_opt(year, month, day)?.and_time(result.time());
            }
            Some(result)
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
