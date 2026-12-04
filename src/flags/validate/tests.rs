// Messages and codes from PostHog's `filters_schema.py`, `filters_validation.py` and their tests (MIT).
use serde_json::json;

use super::*;

fn create(raw: Value) -> Result<Map<String, Value>, Invalid> {
    create_with(raw, &HashMap::new(), Rules::All)
}

fn create_with(
    raw: Value,
    others: &HashMap<i64, Known>,
    rules: Rules,
) -> Result<Map<String, Value>, Invalid> {
    filters(
        &raw,
        &Write {
            id: None,
            key: "new-flag",
            stored: None,
            others,
            rules,
        },
    )
}

fn update(stored: Value, raw: Value) -> Result<Map<String, Value>, Invalid> {
    let stored = stored.as_object().cloned().unwrap();
    filters(
        &raw,
        &Write {
            id: Some(1),
            key: "stored-flag",
            stored: Some(&stored),
            others: &HashMap::new(),
            rules: Rules::All,
        },
    )
}

fn refused(result: Result<Map<String, Value>, Invalid>) -> (String, String) {
    let invalid = result.expect_err("the write should be refused");
    (invalid.code, invalid.detail)
}

fn person(key: &str, operator: &str, value: Value) -> Value {
    json!({"key": key, "type": "person", "operator": operator, "value": value})
}

fn one_condition(properties: Vec<Value>) -> Value {
    json!({"groups": [{"properties": properties, "rollout_percentage": 100}]})
}

#[test]
fn shape_errors_name_the_path_and_drf_message() {
    let cases = [
        (
            json!({"groups": [{"rollout_percentage": 120}]}),
            "structural.groups[].rollout_percentage.max_value",
            "groups[0].rollout_percentage: Ensure this value is less than or equal to 100.",
        ),
        (
            json!({"groups": [{"rollout_percentage": "50"}]}),
            "structural.groups[].rollout_percentage.invalid",
            "groups[0].rollout_percentage: A valid number is required.",
        ),
        (
            json!({"groups": [{"variant": 5}]}),
            "structural.groups[].variant.invalid",
            "groups[0].variant: Not a valid string.",
        ),
        (
            json!({"groups": [{"properties": [{"key": "a", "value": 1}]}]}),
            "structural.groups[].properties[].type.required",
            "groups[0].properties[0].type: This field is required.",
        ),
        (
            json!({"groups": [{"properties": [{"key": "a", "type": "event"}]}]}),
            "structural.groups[].properties[].type.invalid_choice",
            "groups[0].properties[0].type: \"event\" is not a valid choice.",
        ),
        (
            json!({"groups": [{"properties": [{"key": "a", "type": "person", "operator": "nope"}]}]}),
            "structural.groups[].properties[].operator.invalid_choice",
            "groups[0].properties[0].operator: \"nope\" is not a valid choice.",
        ),
        (
            json!({"groups": [{}], "aggregation_group_type_index": "0"}),
            "structural.aggregation_group_type_index.invalid",
            "aggregation_group_type_index: A valid integer is required.",
        ),
        (
            json!({"groups": [{}], "multivariate": {"variants": []}}),
            "structural.multivariate.variants.empty",
            "multivariate.variants: This list may not be empty.",
        ),
        (
            json!({"groups": [{}], "early_exit": "true"}),
            "structural.early_exit.invalid",
            "early_exit: Must be a valid boolean.",
        ),
        (
            json!({"groups": "all"}),
            "structural.groups.not_a_list",
            "groups: Expected a list of items but got type \"str\".",
        ),
        (
            json!({"groups": [[]]}),
            "structural.groups[].invalid",
            "groups[0]: Invalid data. Expected a dictionary, but got list.",
        ),
        (
            json!({"groups": [{}], "payloads": {"true": "{not json"}}),
            "structural.payloads.invalid_payload_json",
            "payloads: Payload for key 'true' is not valid JSON.",
        ),
    ];
    for (raw, code, detail) in cases {
        assert_eq!(
            refused(create(raw.clone())),
            (code.to_owned(), detail.to_owned()),
            "{raw}"
        );
    }
}

#[test]
fn the_shape_is_normalised() {
    let stored = create(json!({
        "groups": [{
            "properties": [{"key": 42, "type": "person", "operator": "min", "value": 3, "label": "Age"}],
            "rollout_percentage": 50.0,
            "description": "adults",
        }],
        "payloads": {"true": {"limit": 5}},
        "super_groups": [],
        "unknown": 1,
    }))
    .unwrap();
    assert_eq!(
        Value::Object(stored),
        json!({
            "aggregation_group_type_index": null,
            "groups": [{
                "aggregation_group_type_index": null,
                "description": "adults",
                "properties": [{"key": "42", "type": "person", "operator": "gte", "value": 3, "label": "Age"}],
                "rollout_percentage": 50,
            }],
            "payloads": {"true": "{\"limit\":5}"},
        })
    );
}

#[test]
fn aggregation_is_explicit_and_common_or_null() {
    let mixed = create(json!({
        "aggregation_group_type_index": 1,
        "groups": [{"rollout_percentage": 10}, {"aggregation_group_type_index": null}],
    }))
    .unwrap();
    assert_eq!(mixed["aggregation_group_type_index"], Value::Null);
    assert_eq!(mixed["groups"][0]["aggregation_group_type_index"], json!(1));
    assert_eq!(
        mixed["groups"][1]["aggregation_group_type_index"],
        Value::Null
    );
    let common = create(json!({"groups": [{"aggregation_group_type_index": 2}]})).unwrap();
    assert_eq!(common["aggregation_group_type_index"], json!(2));
    let filled = create(
        json!({"aggregation_group_type_index": 1, "groups": [{"properties": [
            {"key": "plan", "type": "group", "operator": "exact", "value": "pro"}
        ]}]}),
    )
    .unwrap();
    assert_eq!(
        filled["groups"][0]["properties"][0]["group_type_index"],
        json!(1)
    );
    let person = create(json!({"groups": [{"properties": [
        {"key": "plan", "type": "group", "operator": "exact", "value": "pro"}
    ]}]}));
    assert_eq!(
        refused(person),
        (
            "cross_field.person_aggregation_property_type".to_owned(),
            "groups[0].properties[0]: Person-aggregated conditions can only use person, cohort, and flag properties."
                .to_owned()
        )
    );
}

#[test]
fn reserved_keys_and_version_are_refused() {
    let variants = |key: &str| {
        json!({"groups": [{}], "multivariate": {"variants": [
            {"key": key, "rollout_percentage": 50}, {"key": "b", "rollout_percentage": 50}
        ]}})
    };
    assert_eq!(
        refused(create(variants(""))),
        (
            "reserved_variant_key".to_owned(),
            "Variant keys can't be empty. Enter a key for each variant.".to_owned()
        )
    );
    assert_eq!(
        refused(create(variants("true"))).1,
        "The variant key \"true\" is reserved. Choose another key."
    );
    assert!(create(variants("True")).is_ok());
    assert!(update(variants("null"), json!({"payloads": {}})).is_ok());
    assert_eq!(
        refused(update(variants("null"), variants("$true"))).0,
        "reserved_variant_key"
    );
    assert_eq!(
        refused(create(json!({"groups": [{}], "version": 2}))),
        (
            "reserved_config_version".to_owned(),
            "filters.version is reserved. Remove it from the request.".to_owned()
        )
    );
}

#[test]
fn create_needs_a_condition_and_update_merges_at_the_top() {
    assert_eq!(
        refused(create(json!({"groups": []}))).1,
        "Feature flags must have at least one condition set (group)."
    );
    let stored = json!({"groups": [{"properties": [], "rollout_percentage": 30}], "payloads": {}});
    let merged = update(stored.clone(), json!({"payloads": {"true": "1"}})).unwrap();
    assert_eq!(merged["groups"][0]["rollout_percentage"], json!(30));
    assert_eq!(merged["payloads"], json!({"true": "1"}));
    assert_eq!(
        Value::Object(update(stored.clone(), json!({})).unwrap()),
        stored
    );
    assert!(update(stored, json!({"groups": []})).is_ok());
}

#[test]
fn every_cross_field_rule() {
    let multivariate = |extra: Value| {
        let mut filters = json!({"groups": [{}], "multivariate": {"variants": [
            {"key": "a", "rollout_percentage": 50}, {"key": "b", "rollout_percentage": 50}
        ]}});
        filters
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        filters
    };
    let cases = [
        (
            json!({"groups": [{}], "multivariate": {"variants": [{"key": "a", "rollout_percentage": 40}]}}),
            "cross_field.variant_rollout_sum_not_100",
            "multivariate.variants: Variant rollout percentages must sum to 100, got 40.",
        ),
        (
            json!({"groups": [{}], "multivariate": {"variants": [
                {"key": "a", "rollout_percentage": 50}, {"key": "a", "rollout_percentage": 50}
            ]}}),
            "cross_field.variant_keys_not_unique",
            "multivariate.variants: Variant keys must be unique, duplicated: a.",
        ),
        (
            multivariate(json!({"payloads": {"c": "1"}})),
            "cross_field.payload_key_not_a_variant",
            "payloads.c: Payload key 'c' does not match any variant key.",
        ),
        (
            json!({"groups": [{}], "payloads": {"a": "1"}}),
            "cross_field.payload_key_not_true",
            "payloads.a: Payload key 'a' is invalid: boolean flags only support the 'true' key.",
        ),
        (
            multivariate(json!({"groups": [{"variant": "c"}]})),
            "cross_field.group_variant_not_a_variant",
            "groups[0].variant: Variant override 'c' does not match any variant key.",
        ),
        (
            one_condition(vec![
                json!({"key": "name", "type": "group", "group_type_index": 0, "value": "x"}),
            ]),
            "cross_field.person_aggregation_property_type",
            "groups[0].properties[0]: Person-aggregated conditions can only use person, cohort, and flag properties.",
        ),
        (
            json!({"groups": [{"aggregation_group_type_index": 0, "properties": [person("a", "exact", json!("x"))]}]}),
            "cross_field.group_aggregation_property_type",
            "groups[0].properties[0]: Group-aggregated conditions can only use group properties.",
        ),
        (
            json!({"groups": [{"aggregation_group_type_index": 0, "properties": [
                {"key": "name", "type": "group", "group_type_index": 1, "value": "x"}
            ]}]}),
            "cross_field.group_property_type_index_mismatch",
            "groups[0].properties[0]: Group properties must match the condition set's group type.",
        ),
        (
            one_condition(vec![person("a", "in", json!(1))]),
            "cross_field.in_not_in_requires_cohort",
            "groups[0].properties[0].operator: Operator in is only supported on cohort properties.",
        ),
        (
            one_condition(vec![person("a", "is_date_before", json!("not a date"))]),
            "cross_field.date_value_not_parseable",
            "groups[0].properties[0].value: Invalid date value: not a date.",
        ),
        (
            one_condition(vec![person("a", "icontains", json!(["x"]))]),
            "cross_field.operator_requires_string_value",
            "groups[0].properties[0].value: Operator icontains requires a string value.",
        ),
        (
            one_condition(vec![person("a", "gt", json!(true))]),
            "cross_field.operator_requires_string_value",
            "groups[0].properties[0].value: Operator gt requires a string or number value.",
        ),
        (
            one_condition(vec![person("a", "icontains_multi", json!("x"))]),
            "cross_field.operator_requires_list_value",
            "groups[0].properties[0].value: Operator icontains_multi requires a list of values.",
        ),
        (
            one_condition(vec![person("a", "semver_gt", json!("one"))]),
            "cross_field.semver_value_invalid",
            "groups[0].properties[0].value: Invalid semver value for operator semver_gt: one.",
        ),
    ];
    for (raw, code, detail) in cases {
        assert_eq!(
            refused(create(raw.clone())),
            (code.to_owned(), detail.to_owned()),
            "{raw}"
        );
        assert!(
            create_with(raw.clone(), &HashMap::new(), Rules::Shape).is_ok(),
            "{raw}"
        );
    }
    let flag_others = HashMap::from([(
        7,
        Known {
            key: "base".to_owned(),
            active: true,
            dependencies: Vec::new(),
        },
    )]);
    let flag_filter = one_condition(vec![
        json!({"key": "7", "type": "flag", "operator": "exact", "value": true}),
    ]);
    assert_eq!(
        refused(create_with(flag_filter, &flag_others, Rules::All)).0,
        "cross_field.flag_property_requires_flag_evaluates_to"
    );
}

#[test]
fn rules_that_pass() {
    let valid = [
        json!({"groups": [{"variant": ""}]}),
        json!({"groups": [{"variant": null}], "payloads": {"true": "{\"a\":1}"}}),
        one_condition(vec![person(
            "$survey_dismissed/abc",
            "is_not_set",
            json!("is_not_set"),
        )]),
        one_condition(vec![person(
            "$survey_last_seen_date",
            "is_date_before",
            json!("7d"),
        )]),
        one_condition(vec![person("a", "semver_wildcard", json!("1.2.*"))]),
        one_condition(vec![person("a", "gte", json!(10))]),
        json!({"groups": [{"aggregation_group_type_index": 4, "properties": [
            {"key": "plan", "type": "group", "group_type_index": 4, "value": "pro"}
        ]}]}),
    ];
    for raw in valid {
        assert!(
            create(raw.clone()).is_ok(),
            "{raw}: {:?}",
            create(raw.clone())
        );
    }
}

#[test]
fn oxtrail_refuses_cohorts_holdouts_and_group_types_past_4() {
    let cohort = refused_invalid(create(one_condition(vec![
        json!({"key": "id", "type": "cohort", "value": 5}),
    ])));
    assert_eq!(cohort.attr.as_deref(), Some("groups[0].properties[0]"));
    assert_eq!(cohort.detail, "Oxtrail doesn't support cohorts yet.");
    assert!(
        refused(create(
            json!({"groups": [{}], "holdout": {"id": 1, "exclusion_percentage": 10}})
        ))
        .1
        .starts_with("holdout: ")
    );
    assert_eq!(
        refused(create(
            json!({"groups": [{"aggregation_group_type_index": 5}]})
        ))
        .1,
        "groups[0].aggregation_group_type_index: A group type index is 0 to 4; got 5."
    );
}

fn refused_invalid(result: Result<Map<String, Value>, Invalid>) -> Invalid {
    result.expect_err("the write should be refused")
}

fn conditions_of(count: usize) -> Value {
    json!({"groups": vec![json!({"rollout_percentage": 10}); count]})
}

#[test]
fn bounds_hold_at_their_value_and_refuse_one_past() {
    assert!(create(conditions_of(MAX_CONDITIONS)).is_ok());
    assert_eq!(
        refused(create(conditions_of(MAX_CONDITIONS + 1))).1,
        "groups: The flag has 101 release conditions; a flag can have at most 100."
    );
    let properties = |count| one_condition(vec![person("a", "is_set", json!("is_set")); count]);
    assert!(create(properties(MAX_PROPERTIES)).is_ok());
    assert_eq!(
        refused(create(properties(MAX_PROPERTIES + 1))).1,
        "groups[0].properties: The condition has 51 property filters; a condition can have at most 50."
    );
    let values = |count: usize| one_condition(vec![person("a", "exact", json!(vec!["x"; count]))]);
    assert!(create(values(MAX_VALUES)).is_ok());
    assert_eq!(
        refused(create(values(MAX_VALUES + 1))).1,
        "groups[0].properties[0].value: The filter has 1001 values; a filter can have at most 1000."
    );
    let variants = |count: usize| {
        let mut list: Vec<Value> = (0..count)
            .map(|index| json!({"key": format!("v{index}"), "rollout_percentage": 1}))
            .collect();
        list[0]["rollout_percentage"] = json!(100 - (count.min(100) as i64 - 1));
        for variant in list.iter_mut().skip(100) {
            variant["rollout_percentage"] = json!(0);
        }
        json!({"groups": [{}], "multivariate": {"variants": list}})
    };
    assert!(create(variants(MAX_VARIANTS)).is_ok());
    assert_eq!(
        refused(create(variants(MAX_VARIANTS + 1))).1,
        "multivariate.variants: The flag has 101 variants; a flag can have at most 100."
    );
    let payload = |bytes: usize| json!({"groups": [{}], "payloads": {"true": format!("\"{}\"", "x".repeat(bytes - 2))}});
    assert!(create(payload(MAX_PAYLOAD_BYTES)).is_ok());
    assert_eq!(
        refused(create(payload(MAX_PAYLOAD_BYTES + 1))).1,
        "payloads.true: The payload is 262145 bytes; a payload can be at most 262144."
    );
    let regex = |sizes: &[usize]| {
        one_condition(
            sizes
                .iter()
                .map(|size| person("a", "regex", json!("a".repeat(*size))))
                .collect(),
        )
    };
    assert!(create(regex(&[MAX_REGEX_BYTES])).is_ok());
    assert_eq!(
        refused(create(regex(&[MAX_REGEX_BYTES + 1]))).1,
        "groups[0].properties[0].value: The regex is 1025 bytes; a regex can be at most 1024."
    );
    assert!(create(regex(&[1024, 1024, 1024, 1024])).is_ok());
    assert_eq!(
        refused(create(regex(&[1024, 1024, 1024, 1024, 1]))).1,
        "The flag's regex patterns are 4097 bytes in all; a flag can have at most 4096."
    );
}

#[test]
fn filters_size_is_bounded_as_posthog_bounds_it() {
    let sized = |bytes: usize| {
        let mut filters = json!({"groups": [{"description": ""}]});
        let base = Value::Object(create(filters.clone()).unwrap())
            .to_string()
            .len();
        filters["groups"][0]["description"] = json!("d".repeat(bytes - base));
        filters
    };
    assert_eq!(
        size(&create(sized(MAX_FILTERS_BYTES)).unwrap()),
        MAX_FILTERS_BYTES
    );
    assert_eq!(
        refused(create(sized(MAX_FILTERS_BYTES + 1))).1,
        "Feature flag filters exceed maximum size of 524288 bytes. Current size: 524289 bytes. Please simplify \
         conditions or reduce payload sizes."
    );
}

#[test]
fn keys_names_and_tags() {
    assert!(key(&"k".repeat(MAX_KEY_CHARS)).is_ok());
    assert_eq!(
        key(&"k".repeat(MAX_KEY_CHARS + 1)).unwrap_err().detail,
        "The key has 401 characters; a key can have at most 400."
    );
    for bad in ["", "has space", "dot.ted", "ünï"] {
        assert_eq!(key(bad).unwrap_err().code, "invalid_key", "{bad}");
    }
    assert!(name(&"n".repeat(MAX_NAME_CHARS)).is_ok());
    assert!(name(&"n".repeat(MAX_NAME_CHARS + 1)).is_err());
    let tags = |count: usize| {
        json!(
            (0..count)
                .map(|index| format!("t{index}"))
                .collect::<Vec<_>>()
        )
    };
    assert_eq!(names("tags", &tags(MAX_TAGS), MAX_TAGS).unwrap().len(), 100);
    assert_eq!(
        names("tags", &tags(MAX_TAGS + 1), MAX_TAGS)
            .unwrap_err()
            .detail,
        "`tags` has 101 items; a flag can have at most 100."
    );
    assert_eq!(
        names(
            "tags",
            &json!([" Beta ", "beta", "x".repeat(255)]),
            MAX_TAGS
        )
        .unwrap(),
        vec!["beta".to_owned(), "x".repeat(255)]
    );
    assert!(names("tags", &json!(["x".repeat(256)]), MAX_TAGS).is_err());
    let contexts = |count| {
        json!(
            (0..count)
                .map(|index| format!("c{index}"))
                .collect::<Vec<_>>()
        )
    };
    assert!(
        names(
            "evaluation_contexts",
            &contexts(MAX_EVALUATION_CONTEXTS),
            MAX_EVALUATION_CONTEXTS
        )
        .is_ok()
    );
    assert_eq!(
        names(
            "evaluation_contexts",
            &contexts(MAX_EVALUATION_CONTEXTS + 1),
            MAX_EVALUATION_CONTEXTS
        )
        .unwrap_err()
        .detail,
        "`evaluation_contexts` has 101 items; a flag can have at most 100."
    );
}

fn chain(length: i64) -> HashMap<i64, Known> {
    (1..=length)
        .map(|id| {
            let dependencies = if id < length {
                vec![id + 1]
            } else {
                Vec::new()
            };
            let known = Known {
                key: format!("f{id}"),
                active: id != 99,
                dependencies,
            };
            (id, known)
        })
        .collect()
}

fn depends_on(reference: Value) -> Value {
    one_condition(vec![
        json!({"key": reference, "type": "flag", "operator": "flag_evaluates_to", "value": true}),
    ])
}

#[test]
fn dependencies_name_live_active_flags_without_cycles_or_deep_chains() {
    let others = chain(2);
    assert!(create_with(depends_on(json!(1)), &others, Rules::All).is_ok());
    assert!(create_with(depends_on(json!("2")), &others, Rules::All).is_ok());
    let detail =
        |raw, others: &HashMap<i64, Known>| refused(create_with(raw, others, Rules::All)).1;
    assert_eq!(
        detail(depends_on(json!("checkout")), &others),
        "Flag dependencies must reference flag IDs (integers), not flag keys. Invalid reference: 'checkout'"
    );
    assert_eq!(
        detail(depends_on(json!(3)), &others),
        "Flag dependency references non-existent flag with ID 3"
    );
    let mut disabled = chain(2);
    disabled.get_mut(&2).unwrap().active = false;
    assert_eq!(
        detail(depends_on(json!(2)), &disabled),
        "Cannot create dependency on disabled flag 'f2' (ID: 2). Flag dependencies must reference active flags only."
    );
    let mut looping = chain(2);
    looping.get_mut(&2).unwrap().dependencies = vec![10];
    let write = |raw: &Value, others: &HashMap<i64, Known>| {
        filters(
            raw,
            &Write {
                id: Some(10),
                key: "ten",
                stored: None,
                others,
                rules: Rules::All,
            },
        )
    };
    assert_eq!(
        write(&depends_on(json!(1)), &looping).unwrap_err().detail,
        "Circular dependency detected: ten → f1 → f2 → ten"
    );
    assert_eq!(
        write(&depends_on(json!(10)), &looping).unwrap_err().detail,
        "Feature flag 'ten' cannot depend on itself"
    );
    let deepest = MAX_DEPENDENCY_DEPTH as i64;
    assert!(create_with(depends_on(json!(1)), &chain(deepest), Rules::All).is_ok());
    assert_eq!(
        detail(depends_on(json!(1)), &chain(deepest + 1)),
        "The longest chain of flag dependencies would have 21 steps; it can have at most 20."
    );
}

#[test]
fn regexes_compile_or_are_refused_unless_stored() {
    let bad = one_condition(vec![person("a", "regex", json!("(unclosed"))]);
    assert_eq!(
        refused(create(bad.clone())).1,
        "groups[0].properties[0].value: invalid regex pattern"
    );
    assert!(update(bad.clone(), json!({"payloads": {"true": "1"}})).is_ok());
    assert!(
        update(
            bad,
            json!({"groups": [{"properties": [person("a", "regex", json!("(other"))]}]})
        )
        .is_err()
    );
}
