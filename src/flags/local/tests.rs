use super::*;

fn flag(id: i64, key: &str, filters: Value) -> FeatureFlag {
    FeatureFlag {
        id,
        project_id: Uuid::nil(),
        key: key.into(),
        name: String::new(),
        filters: filters.to_string(),
        active: true,
        deleted: false,
        archived: false,
        version: 1,
        ensure_experience_continuity: false,
        is_remote_configuration: false,
        evaluation_runtime: "all".into(),
        bucketing_identifier: "distinct_id".into(),
        tags: "[]".into(),
        evaluation_contexts: "[]".into(),
        creation_context: None,
        created_by: None,
        last_modified_by: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        weight: None,
    }
}

fn on(references: &[Value]) -> Value {
    let properties: Vec<Value> = references
        .iter()
        .map(|reference| json!({"key": reference, "type": "flag", "value": true, "operator": "flag_evaluates_to"}))
        .collect();
    json!({"groups": [{"properties": properties, "rollout_percentage": 100}]})
}

fn body(flags: &[FeatureFlag], group_types: &[(i64, String)]) -> Value {
    serde_json::from_slice(&build(flags, 7, group_types).bytes).unwrap()
}

fn chains(body: &Value, key: &str) -> Vec<(String, Value)> {
    let flag = body["flags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|flag| flag["key"] == key)
        .unwrap();
    flag["filters"]["groups"][0]["properties"]
        .as_array()
        .unwrap()
        .iter()
        .map(|property| {
            (
                property["key"].as_str().unwrap().to_owned(),
                property["dependency_chain"].clone(),
            )
        })
        .collect()
}

#[test]
fn the_body_holds_every_flag_but_survey_and_deleted_ones_by_key() {
    let mut survey = flag(4, "survey-targeting-x", json!({"groups": []}));
    survey.creation_context = Some(SURVEYS.into());
    let mut deleted = flag(5, "a-deleted", json!({"groups": []}));
    deleted.deleted = true;
    let mut off = flag(2, "off", json!({"groups": []}));
    off.active = false;
    let body = body(
        &[
            flag(3, "zeta", json!({"groups": []})),
            off,
            flag(1, "alpha", json!({"groups": []})),
            survey,
            deleted,
        ],
        &[(0, "company".into()), (2, "team".into())],
    );
    let keys: Vec<&str> = body["flags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|flag| flag["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["alpha", "off", "zeta"]);
    assert_eq!(
        body["flags"][1]["active"], false,
        "inactive flags are sent, SDKs read `active`"
    );
    assert_eq!(body["flags"][0]["team_id"], 7);
    assert_eq!(body["flags"][0]["has_experiment"], false);
    assert_eq!(
        body["group_type_mapping"],
        json!({"0": "company", "2": "team"})
    );
    assert_eq!(body["cohorts"], json!({}));
    assert_eq!(body["property_matching_version"], 1);
}

#[test]
fn dependencies_are_named_by_key_with_their_evaluation_order() {
    let flags = [
        flag(
            1,
            "base",
            json!({"groups": [{"properties": [], "rollout_percentage": 100}]}),
        ),
        flag(2, "middle", on(&[json!(1)])),
        flag(3, "top", on(&[json!("2"), json!("base")])),
        flag(4, "loop-a", on(&[json!(5)])),
        flag(5, "loop-b", on(&[json!(4)])),
        flag(6, "itself", on(&[json!(6)])),
        flag(7, "orphan", on(&[json!(999)])),
        flag(8, "via-loop", on(&[json!(4)])),
    ];
    let body = body(&flags, &[]);
    assert_eq!(chains(&body, "middle"), [("base".into(), json!(["base"]))]);
    assert_eq!(
        chains(&body, "top"),
        [
            ("middle".into(), json!(["base", "middle"])),
            ("base".into(), json!(["base"]))
        ]
    );
    assert_eq!(chains(&body, "loop-a"), [("loop-b".into(), json!([]))]);
    assert_eq!(chains(&body, "itself"), [("itself".into(), json!([]))]);
    assert_eq!(chains(&body, "orphan"), [("999".into(), json!([]))]);
    assert_eq!(chains(&body, "via-loop"), [("loop-a".into(), json!([]))]);
}

#[test]
fn a_dependency_on_a_survey_flag_keeps_its_id_and_no_chain() {
    let mut survey = flag(1, "survey-targeting-x", json!({"groups": []}));
    survey.creation_context = Some(SURVEYS.into());
    let body = body(&[survey, flag(2, "uses-survey", on(&[json!(1)]))], &[]);
    assert_eq!(chains(&body, "uses-survey"), [("1".into(), json!([]))]);
}

#[test]
fn the_etag_follows_the_body() {
    let flags = [flag(1, "a", json!({"groups": []}))];
    let first = build(&flags, 7, &[]);
    assert_eq!(first.etag, etag(&first.bytes));
    assert_eq!(
        etag(b"{\"flags\":[]}"),
        "ccbb299897f0a689",
        "PostHog's compute_etag"
    );
    assert_eq!(build(&flags, 7, &[]).etag, first.etag);
    assert_ne!(build(&flags, 7, &[(0, "company".into())]).etag, first.etag);
}

#[test]
fn the_cache_answers_its_generation_and_group_types_within_its_bytes() {
    let project = Uuid::nil();
    let body = |size: usize| {
        Arc::new(Definitions {
            bytes: Bytes::from(vec![b' '; size]),
            etag: String::new(),
        })
    };
    let mut cache = Cache::default();
    cache.insert(project, 3, vec![(0, "company".into())], body(10));
    assert!(cache.hit(project, 3, &[(0, "company".into())]).is_some());
    assert!(
        cache.hit(project, 4, &[(0, "company".into())]).is_none(),
        "a flag write moved on"
    );
    assert!(
        cache.hit(project, 3, &[]).is_none(),
        "a group type was added or removed"
    );
    let other = Uuid::from_u128(1);
    cache.insert(other, 0, Vec::new(), body(MAX_CACHED_BYTES - 5));
    assert!(
        cache.hit(project, 3, &[(0, "company".into())]).is_none(),
        "the oldest went to make room"
    );
    assert_eq!(cache.bytes(), MAX_CACHED_BYTES - 5);
    cache.insert(project, 3, Vec::new(), body(MAX_CACHED_BYTES + 1));
    assert!(
        cache.hit(project, 3, &[]).is_none(),
        "a body past the bound is not kept"
    );
    assert_eq!(cache.bytes(), MAX_CACHED_BYTES - 5);
}
