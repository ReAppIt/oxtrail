use super::*;

const NOW: i64 = 1_800_000_000_000;

fn flag(filters: &Value, created_days_ago: i64) -> FeatureFlag {
    FeatureFlag {
        id: 1,
        project_id: uuid::Uuid::nil(),
        key: "f".into(),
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
        created_at_ms: NOW - created_days_ago * DAY_MS,
        updated_at_ms: NOW,
        weight: None,
    }
}

fn object(filters: &Value) -> &Map<String, Value> {
    filters.as_object().unwrap()
}

fn status(
    filters: &Value,
    created_days_ago: i64,
    called_days_ago: Option<i64>,
) -> (Status, String, bool) {
    let flag = flag(filters, created_days_ago);
    let checked = check(
        &flag,
        object(filters),
        called_days_ago.map(|days| NOW - days * DAY_MS),
        NOW,
    );
    (
        checked.status,
        checked.reason,
        checked.reason_states_rollout,
    )
}

fn everyone() -> Value {
    json!({"groups": [{"properties": [], "rollout_percentage": 100}]})
}

fn variants(rollouts: &[(&str, f64)], groups: Value) -> Value {
    let variants: Vec<Value> = rollouts
        .iter()
        .map(|(key, rollout)| json!({"key": key, "rollout_percentage": rollout}))
        .collect();
    json!({"groups": groups, "multivariate": {"variants": variants}})
}

#[test]
fn the_row_decides_before_usage() {
    let mut deleted = flag(&everyone(), 90);
    deleted.deleted = true;
    deleted.archived = true;
    assert_eq!(
        check(&deleted, object(&everyone()), None, NOW).reason,
        "Flag has been deleted"
    );
    let mut archived = flag(&everyone(), 90);
    archived.archived = true;
    assert_eq!(
        check(&archived, object(&everyone()), None, NOW).status,
        Status::Archived
    );
    let mut disabled = flag(&everyone(), 90);
    disabled.active = false;
    assert_eq!(
        check(&disabled, object(&everyone()), Some(0), NOW),
        Checked {
            status: Status::Active,
            reason: "Flag is disabled (not evaluated for staleness)".into(),
            reason_states_rollout: false
        }
    );
}

#[test]
fn usage_decides_when_there_is_any() {
    let half = json!({"groups": [{"properties": [], "rollout_percentage": 50}]});
    assert_eq!(status(&half, 90, Some(0)).1, "Flag was called today");
    assert_eq!(
        status(&half, 90, Some(1)).1,
        "Flag was last called 1 day ago"
    );
    assert_eq!(
        status(&half, 90, Some(30)).1,
        "Flag was last called 30 days ago"
    );
    assert_eq!(
        status(&half, 90, Some(31)),
        (
            Status::Stale,
            "Flag has not been called in 31 days".into(),
            false
        )
    );
    assert_eq!(
        status(&everyone(), 90, Some(2)).0,
        Status::Active,
        "usage wins over the rollout"
    );
}

#[test]
fn without_usage_an_old_flag_serving_one_result_is_stale() {
    assert_eq!(
        status(&everyone(), 31, None),
        (
            Status::Stale,
            "This boolean flag will always evaluate to \"true\"".into(),
            true
        )
    );
    assert_eq!(
        status(&everyone(), 29, None).1,
        "Flag has no usage data yet"
    );
    assert_eq!(status(&json!({"groups": []}), 31, None).0, Status::Stale);
    let targeted = json!({"groups": [{"properties": [{"key": "plan", "value": "pro", "type": "person"}],
        "rollout_percentage": 100}]});
    assert_eq!(status(&targeted, 31, None).0, Status::Active);
    let one = variants(
        &[("a", 100.0), ("b", 0.0)],
        json!([{"properties": [], "rollout_percentage": 100}]),
    );
    assert_eq!(
        status(&one, 31, None).1,
        "This flag will always use the variant \"a\""
    );
    let split = variants(
        &[("a", 50.0), ("b", 50.0)],
        json!([{"properties": [], "rollout_percentage": 100}]),
    );
    assert_eq!(status(&split, 31, None).0, Status::Active);
    let pinned = variants(
        &[("a", 50.0), ("b", 50.0)],
        json!([{"properties": [], "rollout_percentage": 100, "variant": "b"}]),
    );
    assert_eq!(
        status(&pinned, 31, None).1,
        "This flag will always use the variant \"b\""
    );
    let earlier = variants(
        &[("a", 100.0), ("b", 0.0)],
        json!([{"properties": [{"key": "plan", "value": "pro", "type": "person"}], "rollout_percentage": 100,
            "variant": "b"}, {"properties": [], "rollout_percentage": 100}]),
    );
    assert_eq!(
        status(&earlier, 31, None).0,
        Status::Active,
        "an earlier condition serves b"
    );
    let overallocated = variants(
        &[("a", 40.0), ("b", 100.0)],
        json!([{"properties": [], "rollout_percentage": 100}]),
    );
    assert_eq!(status(&overallocated, 31, None).0, Status::Active);
}

#[test]
fn mixed_aggregation_needs_a_person_condition_to_decide() {
    let mixed = json!({"groups": [
        {"properties": [], "rollout_percentage": 100, "aggregation_group_type_index": 0},
        {"properties": [{"key": "plan", "value": "pro", "type": "person"}], "rollout_percentage": 100,
            "aggregation_group_type_index": null}]});
    assert_eq!(fully_rolled_out(object(&mixed)), None);
    let groups_only = json!({"aggregation_group_type_index": 0,
        "groups": [{"properties": [], "rollout_percentage": 100}]});
    assert!(fully_rolled_out(object(&groups_only)).is_some());
}

#[test]
fn the_rollout_summary_and_state() {
    let summary = rollout_summary(object(&json!({"groups": [
        {"properties": [{"key": "plan", "value": "pro", "type": "person"}], "rollout_percentage": 20.5},
        {"properties": [], "rollout_percentage": 10}]})));
    assert_eq!(
        Value::Object(summary),
        json!({"effectively_full_rollout": false, "has_targeting_conditions": true,
            "max_rollout_percentage": 20.5, "is_multivariate": false})
    );
    let summary = rollout_summary(object(&json!({"groups": [{"properties": []}]})));
    assert_eq!(summary["max_rollout_percentage"], json!(100));
    assert_eq!(
        rollout_summary(object(&json!({"groups": []})))["max_rollout_percentage"],
        Value::Null
    );
    let one = variants(
        &[("a", 100.0)],
        json!([{"properties": [], "rollout_percentage": 100}]),
    );
    assert_eq!(
        rollout_state(object(&one)),
        ("fully_rolled_out", Some("a".into()))
    );
    assert_eq!(
        rollout_state(object(&everyone())),
        ("fully_rolled_out", None)
    );
    let off = json!({"groups": [{"properties": [], "rollout_percentage": 0}]});
    assert_eq!(rollout_state(object(&off)), ("not_rolled_out", None));
    let half = json!({"groups": [{"properties": [], "rollout_percentage": 50}]});
    assert_eq!(rollout_state(object(&half)), ("partial", None));
}

#[test]
fn the_list_filter_reads_the_configuration_as_posthogs_sql() {
    let stale = |filters: &Value, created: i64, called: Option<i64>| {
        stale_in_list(
            &flag(filters, created),
            object(filters),
            called.map(|days| NOW - days * DAY_MS),
            NOW,
        )
    };
    assert!(stale(&everyone(), 31, None));
    assert!(!stale(&everyone(), 29, None));
    assert!(stale(&everyone(), 1, Some(31)), "usage alone");
    assert!(!stale(&everyone(), 90, Some(3)));
    assert!(
        !stale(&json!({"groups": []}), 31, None),
        "the model default is not stale here"
    );
    assert!(stale(&json!({}), 31, None));
    let float = json!({"groups": [{"properties": [], "rollout_percentage": 100.0}]});
    assert!(!stale(&float, 31, None), "100.0 reads as '100.0'");
    let earlier = variants(
        &[("a", 100.0), ("b", 0.0)],
        json!([{"properties": [{"key": "plan", "value": "pro", "type": "person"}], "rollout_percentage": 100,
            "variant": "b"}, {"properties": [], "rollout_percentage": 100}]),
    );
    assert!(
        !stale(&earlier, 31, None),
        "a 100.0 variant reads as '100.0'"
    );
    let integer = json!({"groups": [
        {"properties": [{"key": "plan", "value": "pro", "type": "person"}], "rollout_percentage": 100, "variant": "b"},
        {"properties": [], "rollout_percentage": 100}],
        "multivariate": {"variants": [{"key": "a", "rollout_percentage": 100}, {"key": "b", "rollout_percentage": 0}]}});
    assert!(
        stale(&integer, 31, None),
        "stale to the SQL, active to the checker"
    );
    assert_eq!(status(&integer, 31, None).0, Status::Active);
    let mut disabled = flag(&everyone(), 90);
    disabled.active = false;
    assert!(!stale_in_list(&disabled, object(&everyone()), None, NOW));
}
