//! A flag's staleness and rollout, ported from PostHog's `products/feature_flags/backend/flag_status.py` and
//! `facade/filters.py` (MIT), see THIRD_PARTY_NOTICES.md: the status checker, the rollout summary, and the
//! list's `active=STALE` filter, which reads the configuration as PostHog's SQL does.

use serde_json::{Map, Value, json};

use crate::models::FeatureFlag;

/// Days without a call, or since creation without any, after which a flag may be stale.
pub const STALE_DAYS: i64 = 30;
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Active,
    Stale,
    Archived,
    Deleted,
}

impl Status {
    /// The flag serializer's `status`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Stale => "STALE",
            Self::Archived => "ARCHIVED",
            Self::Deleted => "DELETED",
        }
    }

    /// The `status/` endpoint's `status`.
    pub fn value(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Stale => "stale",
            Self::Archived => "archived",
            Self::Deleted => "deleted",
        }
    }
}

/// `FeatureFlagStatusChecker.get_status` and its `reason_states_rollout`.
#[derive(Debug, PartialEq)]
pub struct Checked {
    pub status: Status,
    pub reason: String,
    pub reason_states_rollout: bool,
}

/// Whole days from `then` to `now`, rounded down as Python's `timedelta.days`.
fn days_between(then_ms: i64, now_ms: i64) -> i64 {
    (now_ms - then_ms).div_euclid(DAY_MS)
}

fn threshold(now_ms: i64) -> i64 {
    now_ms - STALE_DAYS * DAY_MS
}

/// The flag's status from its row, its stored filters and its latest call.
pub fn check(
    flag: &FeatureFlag,
    filters: &Map<String, Value>,
    last_called_ms: Option<i64>,
    now_ms: i64,
) -> Checked {
    let checked = |status, reason: &str| Checked {
        status,
        reason: reason.to_owned(),
        reason_states_rollout: false,
    };
    if flag.deleted {
        return checked(Status::Deleted, "Flag has been deleted");
    }
    if flag.archived {
        return checked(Status::Archived, "Flag has been archived");
    }
    if !flag.active {
        return checked(
            Status::Active,
            "Flag is disabled (not evaluated for staleness)",
        );
    }
    if let Some(last) = last_called_ms {
        let days = days_between(last, now_ms);
        if last < threshold(now_ms) {
            return checked(
                Status::Stale,
                &format!("Flag has not been called in {days} days"),
            );
        }
        if days == 0 {
            return checked(Status::Active, "Flag was called today");
        }
        let plural = if days == 1 { "" } else { "s" };
        return checked(
            Status::Active,
            &format!("Flag was last called {days} day{plural} ago"),
        );
    }
    if flag.created_at_ms < threshold(now_ms)
        && let Some(reason) = fully_rolled_out(filters)
    {
        return Checked {
            status: Status::Stale,
            reason,
            reason_states_rollout: true,
        };
    }
    checked(Status::Active, "Flag has no usage data yet")
}

fn conditions(filters: &Map<String, Value>) -> &[Value] {
    filters
        .get("groups")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn variants(filters: &Map<String, Value>) -> &[Value] {
    filters
        .get("multivariate")
        .and_then(Value::as_object)
        .and_then(|multivariate| multivariate.get("variants"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// `condition_rollout_percentage`: as stored, 100 when absent or null.
fn rollout(condition: &Value) -> Value {
    match condition.get("rollout_percentage") {
        None | Some(Value::Null) => json!(100),
        Some(value) => value.clone(),
    }
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64()
}

/// `condition_aggregation`: the condition's own index when it has the key, else the flag's.
fn aggregation(condition: &Value, flag_level: Option<&Value>) -> Value {
    match condition
        .as_object()
        .and_then(|condition| condition.get("aggregation_group_type_index"))
    {
        Some(index) => index.clone(),
        None => flag_level.cloned().unwrap_or(Value::Null),
    }
}

/// `is_group_fully_rolled_out`: an explicit 100% with no properties.
fn untargeted_everyone(condition: &Value) -> bool {
    let properties_empty = sql_untargeted(condition);
    let explicit_100 = condition
        .get("rollout_percentage")
        .and_then(number)
        .is_some_and(|rollout| rollout == 100.0);
    explicit_100 && properties_empty
}

/// `first_deciding_condition`: the first untargeted 100% condition that settles every request.
fn first_deciding(filters: &Map<String, Value>) -> Option<usize> {
    let groups = conditions(filters);
    let flag_level = filters.get("aggregation_group_type_index");
    let mut distinct: Vec<Value> = Vec::new();
    for condition in groups {
        let index = aggregation(condition, flag_level);
        if !distinct.contains(&index) {
            distinct.push(index);
        }
    }
    let mixed = distinct.len() > 1;
    groups.iter().position(|condition| {
        untargeted_everyone(condition) && (!mixed || aggregation(condition, flag_level).is_null())
    })
}

/// `_sole_reachable_variant`: the variant the distribution always serves, if one.
fn sole_reachable(variants: &[Value]) -> Option<String> {
    for variant in variants {
        let percentage = variant
            .get("rollout_percentage")
            .and_then(number)
            .unwrap_or(0.0);
        if percentage <= 0.0 {
            continue;
        }
        return (percentage >= 100.0)
            .then(|| {
                variant
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .flatten();
    }
    None
}

/// `sole_served_variant`: the one variant every reachable path serves.
fn sole_served_variant(filters: &Map<String, Value>) -> Option<String> {
    let decider = first_deciding(filters)?;
    let variants = variants(filters);
    let distributed = sole_reachable(variants);
    let keys: Vec<&str> = variants
        .iter()
        .filter_map(|variant| variant.get("key").and_then(Value::as_str))
        .collect();
    let mut results: Vec<Option<String>> = Vec::new();
    for condition in &conditions(filters)[..=decider] {
        if number(&rollout(condition)).is_some_and(|rollout| rollout <= 0.0) {
            continue;
        }
        let pinned = condition
            .get("variant")
            .and_then(Value::as_str)
            .filter(|variant| keys.contains(variant))
            .map(str::to_owned);
        let served = pinned.or_else(|| distributed.clone());
        if !results.contains(&served) {
            results.push(served);
        }
    }
    match results.as_slice() {
        [served] => served.clone(),
        _ => None,
    }
}

/// `is_flag_fully_rolled_out`: the reason when the flag serves one result to everyone.
pub fn fully_rolled_out(filters: &Map<String, Value>) -> Option<String> {
    if !variants(filters).is_empty() {
        return sole_served_variant(filters)
            .map(|variant| format!("This flag will always use the variant \"{variant}\""));
    }
    (conditions(filters).is_empty() || first_deciding(filters).is_some())
        .then(|| "This boolean flag will always evaluate to \"true\"".to_owned())
}

/// `FeatureFlagRolloutSummary`, as the `status/` endpoint answers it.
pub fn rollout_summary(filters: &Map<String, Value>) -> Map<String, Value> {
    let groups = conditions(filters);
    let has_targeting = groups.iter().any(|condition| {
        condition
            .get("properties")
            .and_then(Value::as_array)
            .is_some_and(|properties| !properties.is_empty())
    });
    let max_rollout = groups
        .iter()
        .filter_map(|condition| number(&rollout(condition)))
        .reduce(f64::max);
    let mut summary = Map::new();
    summary.insert(
        "effectively_full_rollout".into(),
        json!(fully_rolled_out(filters).is_some()),
    );
    summary.insert("has_targeting_conditions".into(), json!(has_targeting));
    summary.insert(
        "max_rollout_percentage".into(),
        max_rollout.map_or(Value::Null, whole),
    );
    summary.insert(
        "is_multivariate".into(),
        json!(!variants(filters).is_empty()),
    );
    summary
}

/// `WholeNumberFloatField`: a whole number as an integer, a fraction as it is.
fn whole(number: f64) -> Value {
    if number.fract() == 0.0 && number.abs() < 9.0e15 {
        json!(number as i64)
    } else {
        json!(number)
    }
}

/// `rollout_state_and_variant`: `fully_rolled_out` (with the sole variant), `not_rolled_out` or `partial`.
pub fn rollout_state(filters: &Map<String, Value>) -> (&'static str, Option<String>) {
    if fully_rolled_out(filters).is_some() {
        let variant = if variants(filters).is_empty() {
            None
        } else {
            sole_served_variant(filters)
        };
        return ("fully_rolled_out", variant);
    }
    let max_rollout = conditions(filters)
        .iter()
        .filter_map(|condition| number(&rollout(condition)))
        .reduce(f64::max);
    if max_rollout == Some(0.0) {
        ("not_rolled_out", None)
    } else {
        ("partial", None)
    }
}

/// Whether `value` reads as `'100'` through Postgres's `->>`.
fn text_100(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Number(number)) => number.to_string() == "100",
        Some(Value::String(text)) => text == "100",
        _ => false,
    }
}

/// `_ELEM_HAS_NO_TARGETING`: `properties` is `[]`, absent or null.
fn sql_untargeted(condition: &Value) -> bool {
    match condition.get("properties") {
        None | Some(Value::Null) => true,
        Some(Value::Array(properties)) => properties.is_empty(),
        Some(_) => false,
    }
}

/// `filter_stale_flags`: the list's `active=STALE`, by usage or, without any, by configuration.
pub fn stale_in_list(
    flag: &FeatureFlag,
    filters: &Map<String, Value>,
    last_called_ms: Option<i64>,
    now_ms: i64,
) -> bool {
    if !flag.active {
        return false;
    }
    if let Some(last) = last_called_ms {
        return last < threshold(now_ms);
    }
    if flag.created_at_ms >= threshold(now_ms) {
        return false;
    }
    let groups = conditions(filters);
    let full_group = groups.iter().any(|condition| {
        text_100(condition.get("rollout_percentage")) && sql_untargeted(condition)
    });
    let multivariate = filters.get("multivariate").filter(|value| !value.is_null());
    let variant_list = variants(filters);
    let boolean = multivariate.is_none()
        || multivariate.is_some_and(|value| value.as_object().is_some_and(Map::is_empty))
        || variant_list.is_empty();
    let full_variant = variant_list
        .iter()
        .any(|variant| text_100(variant.get("rollout_percentage")));
    let pinned_full_group = groups.iter().any(|condition| {
        text_100(condition.get("rollout_percentage"))
            && sql_untargeted(condition)
            && condition
                .get("variant")
                .is_some_and(|variant| !variant.is_null())
    });
    let empty = filters.is_empty();
    (full_group && boolean)
        || (full_variant && full_group)
        || (pinned_full_group && multivariate.is_some() && !variant_list.is_empty())
        || empty
}

#[cfg(test)]
mod tests;
