//! Ported from PostHog's `rust/feature-flags` tests (`test_flag_matching.rs`, `flag_matching.rs`; MIT) and the
//! SDK-wide consistency vectors, see THIRD_PARTY_NOTICES.md.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::*;

/// `simple-flag` at 45%: character `i` is `distinct_id_<i>`, `1` enabled.
const SIMPLE: [&str; 10] = [
    "0110100101011010001101001011000111100000011011000110000101010110101011001001010010001101101111101100",
    "1111001011100000100111001010010000000011001001100101011100010000110110101101011101001101011001111011",
    "0010100110101000000010110010100010100010010110000100000000000001101011010100011110000011100110000010",
    "1111011100101001110100011010101111100101011101011011111000001010011000101111000011001101111011100110",
    "0100100000000001100100101001000000100000000011100010100010000000100000000101011100011101011000100001",
    "0101101000100110100000011001001110001000010100010110101010010010101010011110100000100100110000111001",
    "0011110001000100111100110101001101111001001101010010000111010010010000101011001011100001101000100001",
    "1100011110110111010010111101010100110010100001010001110001011000001010011011110010010101100010110001",
    "0101101001000111000001001111100000000111001101101010001001001111001011001001101001110000010100000110",
    "1110000111101101010100001111001011000000101011001111001011001110100110001001000111101010101001001011",
];

/// `multivariate-flag` at 55%: `1`–`5` the first to fifth variant, `-` disabled.
const MULTIVARIATE: [&str; 10] = [
    "221--21---13-121--41-3---1111113-321-3--12-112-1--11121-22321-124-111-12-3------15-212-33----3--11-3",
    "3-323--21--1----111---11-11---------111121112-2121-22-1---31--1----1-------11311--1--52-2-13153--4--",
    "--3--3-1222-1311-----1112---2--1-1--111131311233-21-21-1--151----112-233-13--1-31-311-1221---2--11-3",
    "-1-3-321--13125--1---3-21----3--3--13--1--4432135-15-111---252112--3-25-31--4--2--1412---133-111-1-1",
    "33--1--22111-51---231413-11-3113-4511---111-1121-121-12-11-1-1-1---331--2311---21-13-1---133----3441",
    "2-1-213-3-113---421--14-131--3-1-11324-1----212-1-11-1123111---3-111311215412-4---4--3---1332121-1--",
    "---11-2--1-211132--53--1---1233--1-31----41---3--21--2311-11--2323--1--1-2----1-3-1--2324111-1-2----",
    "-1-----1-2----2-1-3--13-3--2-121-----2--13-1-----12---115---1-3--2-----4212-2-2-1-11-2-1-5-11---1-13",
    "--11--5--3-31133-1-----1----2121-51--411--41-23311---111-333--11-2--2-312511-15---31124121---23--1--",
    "----11-3-1-3311-2-21---2-3-1511--1---141115---2---11--1121111131-2--323-13213--11---132111-323--31-1",
];

fn flag(id: i64, key: &str, filters: Value) -> Flag {
    Flag {
        id,
        key: key.into(),
        version: 1,
        active: true,
        filters: Flag::compile(serde_json::from_value(filters).unwrap()),
        ensure_experience_continuity: false,
        evaluation_runtime: None,
        bucketing_identifier: None,
        evaluation_contexts: Vec::new(),
        creation_context: None,
    }
}

fn build(flags: Vec<Flag>) -> Arc<Snapshot> {
    Arc::new(Snapshot::build(flags))
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-03-31T12:30:00Z")
        .unwrap()
        .into()
}

fn context(distinct_id: &str) -> Context {
    Context::new(
        distinct_id.into(),
        Properties::new(),
        HashMap::new(),
        HashMap::new(),
        now(),
    )
}

fn with_person(distinct_id: &str, properties: Value) -> Context {
    let properties = serde_json::from_value(properties).unwrap();
    Context::new(
        distinct_id.into(),
        properties,
        HashMap::new(),
        HashMap::new(),
        now(),
    )
}

/// Runs a request with no stored rows, answering each read it asks for with `stored`.
fn run(snapshot: &Arc<Snapshot>, ctx: &Context, stored: Option<Stored>) -> Evaluation {
    let mut matcher = Matcher::new(snapshot.clone(), ctx.clone(), &RequestFilter::default());
    if matcher.needs_group_types() {
        matcher.set_group_types(Ok(vec![(0, "company".into()), (1, "team".into())]));
    }
    if let Some(reads) = matcher.reads() {
        matcher.stored(stored.ok_or(()), &reads);
    }
    matcher.evaluate()
}

fn payload(value: Value) -> Option<Payload> {
    Payload::new(&value)
}

fn only<'e>(evaluation: &'e Evaluation, key: &str) -> &'e Result<Match, EvalError> {
    evaluation
        .iter()
        .find(|(flag, _)| flag.key == key)
        .unwrap_or_else(|| panic!("{key} not evaluated"))
        .1
}

fn answer(evaluation: &Evaluation, key: &str) -> (bool, Option<String>, Reason, Option<usize>) {
    let found = only(evaluation, key)
        .as_ref()
        .unwrap_or_else(|error| panic!("{key} failed: {error:?}"));
    (
        found.enabled,
        found.variant.clone(),
        found.reason,
        found.condition_index,
    )
}

#[test]
fn the_1000_user_consistency_vectors() {
    // PostHog `test_flag_consistency` (SDK-wide), encoded as in the contract §1.1.
    let simple: String = SIMPLE.concat();
    let multivariate: String = MULTIVARIATE.concat();
    assert_eq!((simple.len(), multivariate.len()), (1000, 1000));
    let snapshot = build(vec![
        flag(
            1,
            "simple-flag",
            json!({"groups": [{"properties": [], "rollout_percentage": 45}]}),
        ),
        flag(
            2,
            "multivariate-flag",
            json!({
                "groups": [{"properties": [], "rollout_percentage": 55}],
                "multivariate": {"variants": [
                    {"key": "first-variant", "rollout_percentage": 50},
                    {"key": "second-variant", "rollout_percentage": 20},
                    {"key": "third-variant", "rollout_percentage": 20},
                    {"key": "fourth-variant", "rollout_percentage": 5},
                    {"key": "fifth-variant", "rollout_percentage": 5}]},
            }),
        ),
    ]);
    let variants = [
        "first-variant",
        "second-variant",
        "third-variant",
        "fourth-variant",
        "fifth-variant",
    ];
    for (user, (simple, multivariate)) in simple.chars().zip(multivariate.chars()).enumerate() {
        let ctx = context(&format!("distinct_id_{user}"));
        let evaluation = run(&snapshot, &ctx, None);
        let expected = match simple {
            '1' => (true, None, Reason::ConditionMatch, Some(0)),
            _ => (false, None, Reason::OutOfRolloutBound, Some(0)),
        };
        assert_eq!(
            answer(&evaluation, "simple-flag"),
            expected,
            "simple-flag, user {user}"
        );
        let expected = match multivariate {
            '-' => (false, None, Reason::OutOfRolloutBound, Some(0)),
            digit => {
                let variant = variants[digit.to_digit(10).unwrap() as usize - 1];
                (
                    true,
                    Some(variant.to_string()),
                    Reason::ConditionMatch,
                    Some(0),
                )
            }
        };
        assert_eq!(
            answer(&evaluation, "multivariate-flag"),
            expected,
            "multivariate-flag, user {user}"
        );
    }
}

#[test]
fn reasons_take_the_highest_score_and_ties_go_to_the_later_condition() {
    let snapshot = build(vec![flag(
        1,
        "f",
        json!({"groups": [
            {"properties": [{"key": "plan", "value": "pro", "type": "person"}], "rollout_percentage": 100},
            {"properties": [], "rollout_percentage": 0},
            {"properties": [{"key": "plan", "value": "team", "type": "person"}], "rollout_percentage": 100},
        ]}),
    )]);
    let ctx = with_person("user", json!({"plan": "free"}));
    let evaluation = run(&snapshot, &ctx, None);
    assert_eq!(
        answer(&evaluation, "f"),
        (false, None, Reason::OutOfRolloutBound, Some(1))
    );
    let ctx = with_person("user", json!({"plan": "team"}));
    let evaluation = run(&snapshot, &ctx, None);
    assert_eq!(
        answer(&evaluation, "f"),
        (true, None, Reason::ConditionMatch, Some(2))
    );
    let found = only(&evaluation, "f").as_ref().unwrap();
    assert_eq!(
        found.reason.description(found.condition_index),
        "Matched condition set 3"
    );
}

#[test]
fn payloads_follow_the_served_value() {
    let snapshot = build(vec![
        flag(
            1,
            "bool",
            json!({"groups": [{"rollout_percentage": 100}], "payloads": {"true": "{\"a\": 1}"}}),
        ),
        flag(
            2,
            "split",
            json!({
                "groups": [{"rollout_percentage": 100, "variant": "b"}],
                "multivariate": {"variants": [{"key": "a", "rollout_percentage": 50}, {"key": "b", "rollout_percentage": 50}]},
                "payloads": {"a": "\"A\"", "b": "\"B\""},
            }),
        ),
        flag(
            3,
            "short",
            json!({
                "groups": [{"rollout_percentage": 100}],
                "multivariate": {"variants": [{"key": "a", "rollout_percentage": 0}]},
                "payloads": {"true": "1"},
            }),
        ),
    ]);
    let ctx = context("user");
    let evaluation = run(&snapshot, &ctx, None);
    assert_eq!(
        only(&evaluation, "bool").as_ref().unwrap().payload,
        payload(json!("{\"a\": 1}"))
    );
    let split = only(&evaluation, "split").as_ref().unwrap();
    assert_eq!(
        (split.variant.as_deref(), split.payload.clone()),
        (Some("b"), payload(json!("\"B\"")))
    );
    let short = only(&evaluation, "short").as_ref().unwrap();
    assert_eq!(
        (
            short.enabled,
            short.variant.as_deref(),
            short.payload.clone()
        ),
        (true, None, payload(json!("1")))
    );
}

#[test]
fn device_id_bucketing_skips_conditions_the_hash_decides() {
    let mut bucketed = flag(
        1,
        "f",
        json!({"groups": [{"rollout_percentage": 50}, {"rollout_percentage": 100}]}),
    );
    bucketed.bucketing_identifier = Some("device_id".into());
    let snapshot = build(vec![bucketed]);
    let ctx = context("user");
    let evaluation = run(&snapshot, &ctx, None);
    assert_eq!(
        answer(&evaluation, "f"),
        (true, None, Reason::ConditionMatch, Some(1))
    );
    let mut device = context("user");
    device.device_id = Some("device-1".into());
    let expected = hash::flag("f", "device-1", "") <= 0.5;
    let evaluation = run(&snapshot, &device, None);
    assert!(answer(&evaluation, "f").0);
    assert_eq!(
        answer(&evaluation, "f").3,
        Some(if expected { 0 } else { 1 })
    );
}

#[test]
fn person_properties_merge_overrides_known_absent_os_and_initial() {
    let snapshot = build(vec![
        flag(
            1,
            "initial",
            json!({"groups": [{"properties": [
            {"key": "$initial_browser", "value": "Chrome", "type": "person"}]}]}),
        ),
        flag(
            2,
            "os-name",
            json!({"groups": [{"properties": [
            {"key": "$os_name", "value": "iOS", "type": "person"}]}]}),
        ),
        flag(
            3,
            "absent",
            json!({"groups": [{"properties": [
            {"key": "plan", "operator": "is_not_set", "type": "person"}]}]}),
        ),
        flag(
            4,
            "distinct",
            json!({"groups": [{"properties": [
            {"key": "distinct_id", "value": "user", "type": "person"}]}]}),
        ),
    ]);
    let mut ctx = with_person(
        "user",
        json!({"$browser": "Chrome", "$os": "iOS", "plan": "pro"}),
    );
    ctx.known_absent.person.insert("plan".into());
    let evaluation = run(&snapshot, &ctx, Some(Stored::default()));
    for key in ["initial", "os-name", "absent", "distinct"] {
        assert!(answer(&evaluation, key).0, "{key}");
    }
}

#[test]
fn a_stored_person_is_read_only_when_needed_and_overrides_win() {
    let snapshot = build(vec![flag(
        1,
        "f",
        json!({"groups": [{"properties": [
        {"key": "plan", "value": "pro", "type": "person"},
        {"key": "country", "value": "DE", "type": "person"}]}]}),
    )]);
    let ctx = with_person("user", json!({"plan": "pro"}));
    let mut matcher = Matcher::new(snapshot.clone(), ctx.clone(), &RequestFilter::default());
    let reads = matcher.reads().expect("country is not supplied");
    assert!(reads.groups.is_empty());
    let stored = Stored {
        person: serde_json::from_value(json!({"plan": "free", "country": "DE"})).unwrap(),
        groups: HashMap::new(),
    };
    matcher.stored(Ok(stored), &reads);
    assert!(answer(&matcher.evaluate(), "f").0);
}

#[test]
fn a_failed_read_fails_the_flags_that_needed_it_and_fails_closed_elsewhere() {
    let snapshot = build(vec![
        flag(
            1,
            "needs",
            json!({"groups": [{"properties": [{"key": "plan", "value": "pro", "type": "person"}]}]}),
        ),
        flag(
            2,
            "zero",
            json!({"groups": [{"properties": [
            {"key": "plan", "operator": "is_not_set", "type": "person"}], "rollout_percentage": 0}]}),
        ),
        flag(3, "plain", json!({"groups": [{"rollout_percentage": 100}]})),
        flag(
            4,
            "dependent",
            json!({"groups": [{"properties": [
            {"key": "1", "type": "flag", "value": true, "operator": "flag_evaluates_to"}]}]}),
        ),
    ]);
    let ctx = context("user");
    let evaluation = run(&snapshot, &ctx, None);
    assert!(evaluation.errors);
    assert_eq!(only(&evaluation, "needs"), &Err(EvalError::Database));
    assert_eq!(
        answer(&evaluation, "zero"),
        (false, None, Reason::NoConditionMatch, Some(0)),
        "pending person: is_not_set fails closed"
    );
    assert!(answer(&evaluation, "plain").0);
    assert_eq!(
        only(&evaluation, "dependent"),
        &Err(EvalError::DependencyFailed)
    );
}

fn depends(id: i64, value: Value) -> Value {
    json!({"key": id.to_string(), "type": "flag", "value": value, "operator": "flag_evaluates_to"})
}

#[test]
fn flag_dependencies_read_values_and_variants() {
    let snapshot = build(vec![
        flag(
            1,
            "base",
            json!({
                "groups": [{"rollout_percentage": 100, "variant": "blue"}],
                "multivariate": {"variants": [{"key": "blue", "rollout_percentage": 50}, {"key": "red", "rollout_percentage": 50}]},
            }),
        ),
        flag(
            2,
            "on-true",
            json!({"groups": [{"properties": [depends(1, json!(true))]}]}),
        ),
        flag(
            3,
            "on-blue",
            json!({"groups": [{"properties": [depends(1, json!("blue"))]}]}),
        ),
        flag(
            4,
            "on-red",
            json!({"groups": [{"properties": [depends(1, json!("red"))]}]}),
        ),
        flag(
            5,
            "on-false",
            json!({"groups": [{"properties": [depends(1, json!(false))]}]}),
        ),
        flag(
            6,
            "on-gone",
            json!({"groups": [{"properties": [depends(99, json!(true))]}]}),
        ),
    ]);
    let ctx = context("user");
    let evaluation = run(&snapshot, &ctx, None);
    assert!(!evaluation.errors);
    assert_eq!(
        evaluation.iter().next().unwrap().0.key,
        "base",
        "dependencies come first"
    );
    assert!(answer(&evaluation, "on-true").0);
    assert!(answer(&evaluation, "on-blue").0);
    assert!(!answer(&evaluation, "on-red").0);
    assert!(!answer(&evaluation, "on-false").0);
    assert_eq!(
        answer(&evaluation, "on-gone"),
        (false, None, Reason::MissingDependency, None)
    );
    let missing = only(&evaluation, "on-gone").as_ref().unwrap();
    assert_eq!(
        missing.reason.description(None),
        "Flag cannot be evaluated due to missing dependency"
    );
}

#[test]
fn a_failed_dependency_fails_only_dependents_it_could_change() {
    let snapshot = build(vec![
        flag(
            1,
            "needs",
            json!({"groups": [{"properties": [{"key": "plan", "value": "pro", "type": "person"}]}]}),
        ),
        flag(
            2,
            "settled",
            json!({"groups": [
            {"properties": [depends(1, json!(true))]},
            {"rollout_percentage": 100}]}),
        ),
        flag(
            3,
            "conflict",
            json!({"groups": [{"properties": [depends(1, json!(true)), depends(1, json!(false))]}]}),
        ),
    ]);
    let ctx = context("user");
    let evaluation = run(&snapshot, &ctx, None);
    assert_eq!(
        answer(&evaluation, "settled"),
        (true, None, Reason::ConditionMatch, Some(1))
    );
    assert_eq!(
        answer(&evaluation, "conflict"),
        (false, None, Reason::NoConditionMatch, Some(0))
    );
}

#[test]
fn filtered_out_flags_read_as_false_for_dependents() {
    let mut server = flag(
        1,
        "server",
        json!({"groups": [{"rollout_percentage": 100}]}),
    );
    server.evaluation_runtime = Some("server".into());
    let snapshot = build(vec![
        server,
        flag(
            2,
            "not-server",
            json!({"groups": [{"properties": [depends(1, json!(false))]}]}),
        ),
    ]);
    let ctx = context("user");
    let filter = RequestFilter {
        runtime: Some(super::super::runtime::Runtime::Client),
        ..RequestFilter::default()
    };
    let mut matcher = Matcher::new(snapshot.clone(), ctx.clone(), &filter);
    assert_eq!(matcher.reads(), None);
    let evaluation = matcher.evaluate();
    assert_eq!(evaluation.flags.len(), 1);
    assert!(answer(&evaluation, "not-server").0);
}

#[test]
fn group_conditions_hash_the_group_key_and_skip_without_one() {
    let snapshot = build(vec![
        flag(
            1,
            "company",
            json!({"aggregation_group_type_index": 0, "groups": [{"rollout_percentage": 50}]}),
        ),
        flag(
            2,
            "mixed",
            json!({"groups": [
            {"aggregation_group_type_index": 0, "rollout_percentage": 100},
            {"aggregation_group_type_index": null, "properties": [{"key": "plan", "value": "pro", "type": "person"}]}]}),
        ),
    ]);
    let ctx = with_person("user", json!({"plan": "free"}));
    let evaluation = run(&snapshot, &ctx, Some(Stored::default()));
    assert_eq!(
        answer(&evaluation, "company"),
        (false, None, Reason::NoGroupType, Some(0))
    );
    let mixed = only(&evaluation, "mixed").as_ref().unwrap();
    assert_eq!(
        (mixed.reason, mixed.condition_index),
        (Reason::GroupsNotEvaluated, Some(1))
    );
    assert_eq!(mixed.reason.code(), "no_condition_match");

    let groups = HashMap::from([("company".to_string(), json!(42))]);
    let ctx = Context::new(
        "user".into(),
        Properties::new(),
        groups,
        HashMap::new(),
        now(),
    );
    let evaluation = run(&snapshot, &ctx, Some(Stored::default()));
    let expected = hash::flag("company", "42", "") <= 0.5;
    assert_eq!(
        answer(&evaluation, "company").0,
        expected,
        "a number key hashes as its decimal"
    );
    assert!(answer(&evaluation, "mixed").0);
}

#[test]
fn group_properties_merge_stored_overrides_and_known_absent() {
    let snapshot = build(vec![flag(
        1,
        "f",
        json!({"aggregation_group_type_index": 0, "groups": [{"properties": [
        {"key": "tier", "value": "gold", "type": "group", "group_type_index": 0},
        {"key": "region", "operator": "is_not_set", "type": "group", "group_type_index": 0},
        {"key": "$group_key", "value": "acme", "type": "group", "group_type_index": 0}]}]}),
    )]);
    let groups = HashMap::from([("company".to_string(), json!("acme"))]);
    let mut ctx = Context::new(
        "user".into(),
        Properties::new(),
        groups,
        HashMap::new(),
        now(),
    );
    ctx.known_absent
        .groups
        .insert("company".into(), HashSet::from(["region".to_string()]));
    let mut matcher = Matcher::new(snapshot.clone(), ctx.clone(), &RequestFilter::default());
    assert!(matcher.needs_group_types());
    matcher.set_group_types(Ok(vec![(0, "company".into())]));
    let reads = matcher.reads().expect("tier is not supplied");
    assert_eq!(reads.groups, [(0, "acme".to_string())]);
    let stored = Stored {
        person: Properties::new(),
        groups: HashMap::from([(
            0,
            serde_json::from_value(json!({"tier": "gold", "region": "eu"})).unwrap(),
        )]),
    };
    matcher.stored(Ok(stored), &reads);
    assert!(answer(&matcher.evaluate(), "f").0);
}

#[test]
fn a_failed_group_type_read_fails_group_flags_only_with_group_context() {
    let snapshot = build(vec![
        flag(
            1,
            "company",
            json!({"aggregation_group_type_index": 0, "groups": [{"rollout_percentage": 100}]}),
        ),
        flag(
            2,
            "person",
            json!({"groups": [{"rollout_percentage": 100}]}),
        ),
    ]);
    let groups = HashMap::from([("company".to_string(), json!("acme"))]);
    let with_group = Context::new(
        "user".into(),
        Properties::new(),
        groups,
        HashMap::new(),
        now(),
    );
    let without = context("user");
    for (ctx, expected) in [
        (&with_group, Err(EvalError::Database)),
        (&without, Ok(Reason::NoGroupType)),
    ] {
        let mut matcher = Matcher::new(snapshot.clone(), ctx.clone(), &RequestFilter::default());
        matcher.set_group_types(Err(()));
        if let Some(reads) = matcher.reads() {
            matcher.stored(Ok(Stored::default()), &reads);
        }
        let evaluation = matcher.evaluate();
        assert!(
            evaluation.errors,
            "a failed group type read always reports errors"
        );
        let result = only(&evaluation, "company")
            .as_ref()
            .map(|found| found.reason)
            .map_err(|error| *error);
        assert_eq!(result, expected);
        assert!(answer(&evaluation, "person").0);
    }
}

#[test]
fn early_access_enrollment_and_holdouts_come_first() {
    let snapshot = build(vec![
        flag(
            1,
            "beta",
            json!({"feature_enrollment": true, "groups": [{"rollout_percentage": 0}], "payloads": {"true": "1"}}),
        ),
        flag(
            2,
            "held",
            json!({"holdout": {"id": 7, "exclusion_percentage": 100}, "groups": [{"rollout_percentage": 100}],
            "payloads": {"holdout-7": "\"h\""}}),
        ),
    ]);
    let ctx = with_person("user", json!({"$feature_enrollment/beta": "true"}));
    let evaluation = run(&snapshot, &ctx, None);
    let beta = only(&evaluation, "beta").as_ref().unwrap();
    assert_eq!(
        (beta.enabled, beta.reason, beta.condition_index),
        (true, Reason::SuperConditionValue, Some(0))
    );
    assert_eq!(beta.payload, payload(json!("1")));
    let held = only(&evaluation, "held").as_ref().unwrap();
    assert_eq!(
        (held.variant.as_deref(), held.reason, held.condition_index),
        (Some("holdout-7"), Reason::HoldoutConditionValue, None)
    );
    assert_eq!(held.payload, payload(json!("\"h\"")));
    let ctx = with_person("user", json!({"$feature_enrollment/beta": false}));
    let beta = run(&snapshot, &ctx, None);
    let beta = only(&beta, "beta").as_ref().unwrap();
    assert_eq!(
        (beta.enabled, beta.reason),
        (false, Reason::SuperConditionValue)
    );
}

#[test]
fn early_exit_stops_at_the_first_rollout_miss() {
    let filters = |early_exit: bool| {
        json!({"early_exit": early_exit, "groups": [
            {"properties": [{"key": "plan", "value": "pro", "type": "person"}], "rollout_percentage": 0},
            {"rollout_percentage": 100}]})
    };
    let snapshot = build(vec![
        flag(1, "exit", filters(true)),
        flag(2, "go-on", filters(false)),
    ]);
    let ctx = with_person("user", json!({"plan": "pro"}));
    let evaluation = run(&snapshot, &ctx, None);
    assert_eq!(
        answer(&evaluation, "exit"),
        (false, None, Reason::OutOfRolloutBound, Some(0))
    );
    assert_eq!(
        answer(&evaluation, "go-on"),
        (true, None, Reason::ConditionMatch, Some(1))
    );
}

#[test]
fn continuity_flags_hash_the_anonymous_id() {
    let mut continuity = flag(
        1,
        "experience-flag-test",
        json!({"groups": [{"rollout_percentage": 50}]}),
    );
    continuity.ensure_experience_continuity = true;
    let snapshot = build(vec![continuity]);
    let mut ctx = context("false_eval_user");
    let evaluation = run(&snapshot, &ctx, None);
    assert!(!answer(&evaluation, "experience-flag-test").0);
    ctx.anon_distinct_id = Some("true_eval_user".into());
    let evaluation = run(&snapshot, &ctx, None);
    assert!(answer(&evaluation, "experience-flag-test").0);
}

#[test]
fn geoip_fills_only_missing_or_null_keys() {
    let mut ctx = with_person(
        "user",
        json!({"$geoip_country_code": "FR", "$geoip_city_name": null}),
    );
    ctx.add_geoip([
        ("$geoip_country_code", "DE".to_string()),
        ("$geoip_city_name", "Berlin".to_string()),
        ("$geoip_continent_code", "EU".to_string()),
    ]);
    assert_eq!(ctx.person_overrides["$geoip_country_code"], json!("FR"));
    assert_eq!(ctx.person_overrides["$geoip_city_name"], json!("Berlin"));
    assert_eq!(ctx.person_overrides["$geoip_continent_code"], json!("EU"));
    assert_eq!(ctx.person_overrides["distinct_id"], json!("user"));
}

#[test]
fn no_selected_flag_means_no_read_and_no_errors() {
    let mut cyclic = flag(
        1,
        "x",
        json!({"groups": [{"properties": [depends(1, json!(true))]}]}),
    );
    cyclic.evaluation_runtime = Some("server".into());
    let snapshot = build(vec![cyclic]);
    let ctx = context("user");
    let mut matcher = Matcher::new(snapshot.clone(), ctx.clone(), &RequestFilter::default());
    assert!(matcher.is_empty());
    assert!(!matcher.needs_group_types());
    assert_eq!(matcher.reads(), None);
    let evaluation = matcher.evaluate();
    assert!(evaluation.flags.is_empty() && !evaluation.errors);
}

#[test]
fn supplied_and_known_absent_keys_need_no_read() {
    let snapshot = build(vec![flag(
        1,
        "f",
        json!({"groups": [{"properties": [
        {"key": "plan", "operator": "is_not_set", "type": "person"},
        {"key": "distinct_id", "value": "user", "type": "person"},
        {"key": "$browser", "value": "Chrome", "type": "person"}]}]}),
    )]);
    let mut ctx = with_person("user", json!({"$browser": "Chrome", "plan": "pro"}));
    ctx.known_absent.person.insert("plan".into());
    let mut matcher = Matcher::new(snapshot.clone(), ctx.clone(), &RequestFilter::default());
    assert_eq!(matcher.reads(), None);
    assert!(answer(&matcher.evaluate(), "f").0);
}

#[test]
fn a_request_does_at_most_its_work_and_derives_a_value_once() {
    let filter = |id: i64| {
        flag(
            id,
            &format!("f{id}"),
            json!({"groups": [{"properties": [
                {"key": "bio", "type": "person", "operator": "icontains", "value": "zzz"}
            ], "rollout_percentage": 100}]}),
        )
    };
    const BIO: u64 = 1000;
    let mut flags: Vec<Flag> = (1..=4).map(filter).collect();
    flags.push(flag(
        5,
        "plain",
        json!({"groups": [{"rollout_percentage": 100}]}),
    ));
    flags.push(filter(6));
    let snapshot = build(flags);
    let ctx = with_person("ann", json!({"bio": "a".repeat(BIO as usize)}));
    // Each filter: 100, then `contains` over the value and the needle; the lowered value once for all.
    let five = BIO + 5 * (100 + BIO + 3);
    let run = |work: u64| {
        let matcher = Matcher::with_work(
            snapshot.clone(),
            ctx.clone(),
            &RequestFilter::default(),
            work,
        );
        matcher.evaluate()
    };
    let evaluation = run(five - 1);
    for key in ["f1", "f2", "f3", "f4"] {
        assert_eq!(
            answer(&evaluation, key).2,
            Reason::NoConditionMatch,
            "{key} is within the bound"
        );
    }
    assert!(
        answer(&evaluation, "plain").0,
        "a flag that reads no value is still answered"
    );
    assert_eq!(only(&evaluation, "f6"), &Err(EvalError::Exhausted));
    assert!(evaluation.errors);
    assert_eq!(EvalError::Exhausted.code(), "timeout");
    let evaluation = run(five);
    assert_eq!(answer(&evaluation, "f6").2, Reason::NoConditionMatch);
    assert!(!evaluation.errors);
}
