// Test vectors ported from PostHog's `rust/feature-flags/src/properties/property_matching.rs` tests (MIT).

use chrono::TimeZone;
use serde_json::json;

use super::*;

fn property(operator: Option<Operator>, value: Option<Value>) -> Property {
    let property = Property {
        key: "key".into(),
        value,
        operator,
        kind: PropertyKind::Person,
        group_type_index: None,
        prepared: Default::default(),
    };
    property.prepared();
    property
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 31, 12, 30, 0).unwrap()
}

/// `actual: None` means the key is absent.
fn check(operator: Operator, value: Value, actual: Option<Value>) -> Result<bool, MatchError> {
    let values: HashMap<String, Value> = actual
        .map(|actual| ("key".to_owned(), actual))
        .into_iter()
        .collect();
    match_property(
        &property(Some(operator), Some(value)),
        &values,
        false,
        now(),
    )
}

fn table(operator: Operator, value: Value, cases: &[(Option<Value>, bool)]) {
    for (actual, expected) in cases {
        assert_eq!(
            check(operator, value.clone(), actual.clone()),
            Ok(*expected),
            "{operator:?} {value} against {actual:?}"
        );
    }
}

#[test]
fn exact_with_partial_props() {
    let one = property(None, Some(json!("value")));
    let values = |actual: Value| HashMap::from([("key".to_owned(), actual)]);
    assert_eq!(
        match_property(&one, &values(json!("value")), true, now()),
        Ok(true)
    );
    assert_eq!(
        match_property(&one, &values(json!("value2")), true, now()),
        Ok(false)
    );
    assert_eq!(
        match_property(&one, &values(json!("")), true, now()),
        Ok(false)
    );
    assert_eq!(
        match_property(&one, &values(json!(null)), true, now()),
        Ok(false)
    );
    let other = HashMap::from([("key2".to_owned(), json!("value"))]);
    assert_eq!(
        match_property(&one, &other, true, now()),
        Err(MatchError::MissingProperty)
    );
    let list = property(
        Some(Operator::Exact),
        Some(json!(["value1", "value2", "value3"])),
    );
    assert_eq!(
        match_property(&list, &values(json!("value2")), true, now()),
        Ok(true)
    );
    assert_eq!(
        match_property(&list, &values(json!("value4")), true, now()),
        Ok(false)
    );
}

#[test]
fn exact_lists_ignore_case() {
    table(
        Operator::Exact,
        json!(["US", "CA", "Uk"]),
        &[
            (Some(json!("us")), true),
            (Some(json!("Us")), true),
            (Some(json!("US")), true),
            (Some(json!("ca")), true),
            (Some(json!("uk")), true),
            (Some(json!("UK")), true),
            (Some(json!("de")), false),
        ],
    );
    table(
        Operator::Exact,
        json!("Ünïcode"),
        &[(Some(json!("üNÏCODE")), true)],
    );
}

#[test]
fn legacy_exact_compares_truthiness() {
    // test_match_properties_exact_legacy_behavior_without_rollout and the boolean tables, in legacy mode.
    for (value, actual, expected) in [
        (json!(false), json!(false), true),
        (json!(false), json!("FALSE"), true),
        (json!("FaLsE"), json!(false), true),
        (json!(true), json!(true), true),
        (json!(true), json!("TRUE"), true),
        (json!("TrUe"), json!(true), true),
        (json!(false), json!(true), false),
        (json!(false), json!("true"), false),
        (json!(false), json!(0), true),
        (json!(false), json!(null), true),
        (json!(false), json!(""), true),
        (json!(false), json!("banana"), true),
        (json!(true), json!(1), false),
        (json!(true), json!("banana"), false),
        (json!(true), json!([true]), true),
        (json!(true), json!([]), true),
        (json!(["false"]), json!("banana"), true),
        (json!(["true", "false"]), json!("pro"), true),
        (json!(["FREE", "PRO"]), json!("pro"), true),
    ] {
        assert_eq!(
            check(Operator::Exact, value.clone(), Some(actual.clone())),
            Ok(expected),
            "{value} {actual}"
        );
        assert_eq!(
            check(Operator::IsNot, value.clone(), Some(actual.clone())),
            Ok(!expected),
            "{value} {actual}"
        );
    }
}

#[test]
fn an_empty_list_matches_truthy_values() {
    for (actual, expected) in [
        (json!(true), true),
        (json!("true"), true),
        (json!(false), false),
        (json!("banana"), false),
        (json!([]), true),
        (json!([true]), true),
    ] {
        assert_eq!(
            check(Operator::Exact, json!([]), Some(actual.clone())),
            Ok(expected),
            "{actual}"
        );
    }
}

#[test]
fn is_not() {
    table(
        Operator::IsNot,
        json!("value"),
        &[
            (Some(json!("value2")), true),
            (Some(json!("")), true),
            (Some(json!(null)), true),
            (None, true),
        ],
    );
    table(
        Operator::IsNot,
        json!(["value1", "value2", "value3"]),
        &[
            (Some(json!("value4")), true),
            (Some(json!("")), true),
            (Some(json!(null)), true),
            (Some(json!("value2")), false),
            (Some(json!("value1")), false),
        ],
    );
}

#[test]
fn is_set_counts_null_as_set() {
    table(
        Operator::IsSet,
        json!("is_set"),
        &[
            (Some(json!("value")), true),
            (Some(json!("")), true),
            (Some(json!(null)), true),
            (None, false),
        ],
    );
    table(
        Operator::IsNotSet,
        json!("is_not_set"),
        &[(Some(json!(null)), false), (None, true)],
    );
    let values = HashMap::from([("key2".to_owned(), json!(1))]);
    let set = property(Some(Operator::IsSet), Some(json!("is_set")));
    assert_eq!(
        match_property(&set, &values, true, now()),
        Err(MatchError::MissingProperty)
    );
    let no_value = property(Some(Operator::IsNotSet), None);
    assert_eq!(
        match_property(&no_value, &HashMap::new(), false, now()),
        Ok(true)
    );
}

#[test]
fn contains_prefix_and_suffix_ignore_ascii_case() {
    table(
        Operator::Icontains,
        json!("valUe"),
        &[
            (Some(json!("value")), true),
            (Some(json!("vaLue4")), true),
            (Some(json!("343tfvalue5")), true),
            (Some(json!("Alakazam")), false),
            (Some(json!(123)), false),
            (None, false),
        ],
    );
    table(
        Operator::Icontains,
        json!("3"),
        &[(Some(json!(323)), true), (Some(json!("three")), false)],
    );
    table(
        Operator::NotIcontains,
        json!("valUe"),
        &[(Some(json!("VALUE")), false), (None, true)],
    );
    table(
        Operator::StartsWith,
        json!("Val"),
        &[
            (Some(json!("VALUE")), true),
            (Some(json!("prevalue")), false),
            (None, false),
        ],
    );
    table(
        Operator::StartsWith,
        json!("3"),
        &[(Some(json!(323)), true), (Some(json!(123)), false)],
    );
    table(
        Operator::NotStartsWith,
        json!("Val"),
        &[(Some(json!("value")), false), (None, true)],
    );
    table(
        Operator::EndsWith,
        json!("Lue"),
        &[
            (Some(json!("VALUE")), true),
            (Some(json!("valueish")), false),
            (None, false),
        ],
    );
    table(
        Operator::EndsWith,
        json!("3"),
        &[(Some(json!(323)), true), (Some(json!(321)), false)],
    );
    table(
        Operator::NotEndsWith,
        json!("Lue"),
        &[(Some(json!("Alakazam")), true), (None, true)],
    );
}

#[test]
fn contains_any_of_a_list() {
    table(
        Operator::IcontainsMulti,
        json!(["Chrome", "firefox"]),
        &[
            (Some(json!("chrome 120")), true),
            (Some(json!("FireFox")), true),
            (Some(json!("safari")), false),
            (None, false),
        ],
    );
    table(
        Operator::IcontainsMulti,
        json!([]),
        &[(Some(json!("anything")), false)],
    );
    table(
        Operator::NotIcontainsMulti,
        json!([]),
        &[(Some(json!("anything")), true)],
    );
    table(
        Operator::NotIcontainsMulti,
        json!(["Chrome", "firefox"]),
        &[
            (Some(json!("chrome")), false),
            (Some(json!("safari")), true),
            (None, true),
        ],
    );
}

#[test]
fn regex() {
    table(
        Operator::Regex,
        json!(r"\.com$"),
        &[
            (Some(json!("value.com")), true),
            (Some(json!(".com343tfvalue5")), false),
            (Some(json!(123)), false),
            (None, false),
        ],
    );
    table(
        Operator::Regex,
        json!("3"),
        &[(Some(json!(323)), true), (Some(json!("three")), false)],
    );
    table(
        Operator::Regex,
        json!(4),
        &[(Some(json!("4")), true), (Some(json!(4)), true)],
    );
    // An invalid pattern matches nothing, also for not_regex.
    table(
        Operator::Regex,
        json!("?*"),
        &[(Some(json!("value")), false)],
    );
    table(
        Operator::NotRegex,
        json!("?*"),
        &[(Some(json!("value")), false)],
    );
    table(
        Operator::NotRegex,
        json!(r"\.com$"),
        &[(Some(json!("value.org")), true), (None, true)],
    );
    // fancy-regex features: lookahead, lookbehind and backreferences.
    table(
        Operator::Regex,
        json!(r"^(?=.*admin).*$"),
        &[
            (Some(json!("superadmin")), true),
            (Some(json!("user")), false),
        ],
    );
    table(
        Operator::Regex,
        json!(r"(?<=@)example\.com"),
        &[(Some(json!("a@example.com")), true)],
    );
    table(
        Operator::Regex,
        json!(r"(\w)\1"),
        &[(Some(json!("hello")), true), (Some(json!("helo")), false)],
    );
}

#[test]
fn regex_backtracking_stops_at_the_limit() {
    table(
        Operator::Regex,
        json!(r"^(a+)+\1$"),
        &[(Some(json!("aaaa")), true)],
    );
    let catastrophic = json!(r"^(a+)+\1$");
    let haystack = json!(format!("{}!", "a".repeat(30)));
    assert_eq!(
        check(
            Operator::Regex,
            catastrophic.clone(),
            Some(haystack.clone())
        ),
        Err(MatchError::InvalidRegex)
    );
    assert_eq!(
        check(Operator::NotRegex, catastrophic, Some(haystack)),
        Err(MatchError::InvalidRegex)
    );
}

#[test]
fn numbers() {
    table(
        Operator::Gt,
        json!(1),
        &[
            (Some(json!(2)), true),
            (Some(json!(3)), true),
            (Some(json!(0)), false),
            (Some(json!(-1)), false),
            (Some(json!("23")), true),
            (None, false),
        ],
    );
    table(
        Operator::Lt,
        json!(1),
        &[
            (Some(json!(0)), true),
            (Some(json!(-3)), true),
            (Some(json!(1)), false),
            (Some(json!("1")), false),
            (Some(json!("3")), false),
        ],
    );
    table(
        Operator::Gte,
        json!(1),
        &[
            (Some(json!(1)), true),
            (Some(json!(0)), false),
            (Some(json!("3")), true),
        ],
    );
    table(
        Operator::Lt,
        json!("43"),
        &[
            (Some(json!("41")), true),
            (Some(json!(42)), true),
            (Some(json!("43")), false),
            (Some(json!(44)), false),
        ],
    );
    table(
        Operator::Lt,
        json!("30"),
        &[(Some(json!("29")), true), (Some(json!(100)), false)],
    );
    table(Operator::Lte, json!("1e3"), &[(Some(json!(1000)), true)]);
    assert_eq!(
        check(Operator::Gt, json!(1), Some(json!("abc"))),
        Err(MatchError::Validation)
    );
    assert_eq!(
        check(Operator::Gt, json!("abc"), Some(json!(1))),
        Err(MatchError::Validation)
    );
}

#[test]
fn between() {
    for (actual, expected) in [
        (json!(70000), true),
        (json!(80000), true),
        (json!(75000), true),
        (json!("75000"), true),
        (json!(69999), false),
        (json!(80001), false),
    ] {
        table(
            Operator::Between,
            json!([70000, 80000]),
            &[(Some(actual.clone()), expected)],
        );
        table(
            Operator::NotBetween,
            json!([70000, 80000]),
            &[(Some(actual), !expected)],
        );
    }
    table(
        Operator::Between,
        json!(["70000", "80000"]),
        &[(Some(json!(75000)), true)],
    );
    for (actual, between, not_between) in [
        (None, false, true),
        (Some(json!(null)), false, true),
        (Some(json!("abc")), false, true),
        (Some(json!("50")), true, false),
        (Some(json!("NaN")), false, false),
        (Some(json!(500)), false, true),
    ] {
        table(
            Operator::Between,
            json!([0, 100]),
            &[(actual.clone(), between)],
        );
        table(
            Operator::NotBetween,
            json!([0, 100]),
            &[(actual, not_between)],
        );
    }
    for malformed in [json!([1]), json!("1,2"), json!(["a", 2]), json!([5, 1])] {
        assert_eq!(
            check(Operator::Between, malformed, Some(json!(1))),
            Err(MatchError::Validation)
        );
    }
}

#[test]
fn semver_comparisons_canonicalize() {
    table(
        Operator::SemverEq,
        json!("3.8.0"),
        &[(Some(json!("3.08")), true), (Some(json!("v3.8")), true)],
    );
    table(
        Operator::SemverEq,
        json!("1.2.3"),
        &[
            (Some(json!("01.02.03")), true),
            (Some(json!(" v1.2.3 ")), false),
        ],
    );
    table(
        Operator::SemverGt,
        json!("3.9"),
        &[(Some(json!("3.10")), true), (Some(json!("3.9.0")), false)],
    );
    table(
        Operator::SemverGte,
        json!("1.0.0"),
        &[
            (Some(json!("3.07")), true),
            (Some(json!("1.0.0-rc.1")), false),
        ],
    );
    table(
        Operator::SemverLt,
        json!("1.0.0"),
        &[(Some(json!("1.0.0-alpha")), true)],
    );
    table(
        Operator::SemverNeq,
        json!("1.0.0"),
        &[(Some(json!("1.0.1")), true)],
    );
    table(
        Operator::SemverLte,
        json!("2.0.0"),
        &[(Some(json!("not a version")), false), (None, false)],
    );
    assert_eq!(
        check(Operator::SemverGt, json!("x.y"), Some(json!("1.0.0"))),
        Err(MatchError::Validation)
    );
}

#[test]
fn semver_ranges() {
    table(
        Operator::SemverTilde,
        json!("3.08"),
        &[(Some(json!("3.8.5")), true), (Some(json!("3.9.0")), false)],
    );
    table(
        Operator::SemverTilde,
        json!("1.2.3"),
        &[(Some(json!("1.2.9")), true), (Some(json!("1.3.0")), false)],
    );
    table(
        Operator::SemverCaret,
        json!("1.2.3"),
        &[(Some(json!("1.9.0")), true), (Some(json!("2.0.0")), false)],
    );
    table(
        Operator::SemverCaret,
        json!("0.2.3"),
        &[(Some(json!("0.2.9")), true), (Some(json!("0.3.0")), false)],
    );
    table(
        Operator::SemverWildcard,
        json!("1.2.*"),
        &[(Some(json!("1.2.7")), true), (Some(json!("1.3.0")), false)],
    );
    table(
        Operator::SemverWildcard,
        json!("3.08.*"),
        &[(Some(json!("3.8.1")), true)],
    );
    table(
        Operator::SemverWildcard,
        json!("1.*"),
        &[(Some(json!("1.9.9")), true), (Some(json!("2.0.0")), false)],
    );
    assert_eq!(
        check(
            Operator::SemverWildcard,
            json!("1.*.3"),
            Some(json!("1.0.3"))
        ),
        Err(MatchError::Validation)
    );
}

#[test]
fn dates() {
    let exact = json!("2024-03-21T00:00:00Z");
    table(
        Operator::IsDateExact,
        exact.clone(),
        &[
            (Some(exact.clone()), true),
            (Some(json!("2024-03-22T00:00:00Z")), false),
            (Some(json!(1710979200)), true),
            (Some(json!("1710979200")), true),
            (Some(json!(1710979200.0)), true),
            (Some(json!("invalid-date")), false),
            (None, false),
        ],
    );
    for (actual, expected) in [
        (json!(1836277747), true),
        (json!("1836277747"), true),
        (json!(1747793088), false),
        (json!("1747793088"), false),
    ] {
        table(
            Operator::IsDateAfter,
            json!("2027-03-21T00:00:00Z"),
            &[(Some(actual), expected)],
        );
    }
    table(
        Operator::IsDateAfter,
        json!("2024-03-21T02:00:00+02:00"),
        &[(Some(json!("2024-03-21T00:00:01Z")), true)],
    );
    table(
        Operator::IsDateExact,
        json!("2024-03-21"),
        &[(Some(json!("2024-03-21 00:00:00")), true)],
    );
    table(
        Operator::IsDateExact,
        json!("2025-12-19T00:00:00.5"),
        &[(Some(json!("2025-12-19 00:00:00.500")), true)],
    );
    table(
        Operator::IsDateBefore,
        json!("2024-03-21 10:30"),
        &[(Some(json!("2024-03-21T10:29")), true)],
    );
}

#[test]
fn relative_dates_with_and_without_minus() {
    let four_days_ago = (now() - Duration::days(4)).to_rfc3339();
    let two_days_ago = (now() - Duration::days(2)).to_rfc3339();
    for filter in [json!("-3d"), json!("3d")] {
        table(
            Operator::IsDateBefore,
            filter,
            &[
                (Some(json!(four_days_ago)), true),
                (Some(json!(two_days_ago)), false),
                (
                    Some(json!((now() - Duration::days(4)).timestamp() as f64)),
                    true,
                ),
                (Some(json!(null)), false),
            ],
        );
    }
    assert_eq!(
        parse_date("1m", now()),
        Some(Utc.with_ymd_and_hms(2026, 2, 28, 12, 30, 0).unwrap())
    );
    assert_eq!(
        parse_date("-2y", now()),
        Some(Utc.with_ymd_and_hms(2024, 3, 31, 12, 30, 0).unwrap())
    );
    let leap = Utc.with_ymd_and_hms(2024, 2, 29, 0, 0, 0).unwrap();
    assert_eq!(
        parse_date("1y", leap),
        Some(Utc.with_ymd_and_hms(2023, 2, 28, 0, 0, 0).unwrap())
    );
    assert_eq!(parse_date("2w", now()), Some(now() - Duration::weeks(2)));
    assert_eq!(parse_date("5h", now()), Some(now() - Duration::hours(5)));
    assert_eq!(parse_date("10000d", now()), None);
    assert!(parse_date("9999d", now()).is_some());
}

/// The month and year loops `relative` replaced, kept as its oracle.
fn stepped(number: i64, unit: char, now: NaiveDateTime) -> Option<NaiveDateTime> {
    let mut result = now;
    for _ in 0..number {
        let (year, month) = match (unit, result.month()) {
            ('m', 1) => (result.year() - 1, 12),
            ('m', month) => (result.year(), month - 1),
            (_, month) => (result.year() - 1, month),
        };
        let day = if unit == 'm' || month == 2 {
            result.day().min(last_day(year, month))
        } else {
            result.day()
        };
        result = NaiveDate::from_ymd_opt(year, month, day)?.and_time(result.time());
    }
    Some(result)
}

#[test]
fn relative_months_and_years_equal_the_loops_they_replaced() {
    let starts = [
        (2024, 2, 29),
        (2024, 3, 31),
        (2025, 1, 31),
        (2025, 8, 31),
        (2025, 12, 31),
        (2026, 3, 30),
        (2026, 5, 29),
        (2000, 2, 29),
    ];
    for (year, month, day) in starts {
        let now = NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(12, 30, 0)
            .unwrap();
        for unit in ['m', 'y'] {
            for number in (0..400).chain([1_000, 2_023, 9_999]) {
                assert_eq!(
                    relative(number, unit, now),
                    stepped(number, unit, now),
                    "{number}{unit} from {now}"
                );
            }
        }
    }
}

#[test]
fn epoch_seconds_keep_their_fraction() {
    let expected = DateTime::parse_from_rfc3339("2028-03-10T05:09:07.867530107Z")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(actual_date(&json!(1836277747.86753), now()), Some(expected));
    assert_eq!(
        actual_date(&json!("1836277747.86753"), now()),
        Some(expected)
    );
}

#[test]
fn every_value_operator_misses_an_absent_value() {
    // test_none_property_value_with_all_operators: a filter without a value matches nothing but is_not_set.
    for operator in [
        Operator::Exact,
        Operator::IsNot,
        Operator::Icontains,
        Operator::NotIcontains,
        Operator::Regex,
        Operator::NotRegex,
        Operator::Gt,
        Operator::IsDateBefore,
        Operator::SemverEq,
    ] {
        let filter = property(Some(operator), None);
        let values = HashMap::from([("key".to_owned(), json!("x"))]);
        assert_eq!(
            match_property(&filter, &values, false, now()),
            Ok(false),
            "{operator:?}"
        );
    }
}

#[test]
fn cohort_and_flag_operators_are_not_property_operators() {
    for operator in [Operator::In, Operator::NotIn, Operator::FlagEvaluatesTo] {
        assert_eq!(
            check(operator, json!(1), Some(json!(1))),
            Err(MatchError::Validation)
        );
    }
}
