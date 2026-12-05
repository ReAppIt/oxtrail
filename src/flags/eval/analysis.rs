//! Ported from PostHog's `rust/feature-flags` (`api/types.rs`, `build_condition_analysis`; MIT), see
//! THIRD_PARTY_NOTICES.md. Why each release condition of one flag matched or not, for `test_evaluation`.

use serde::Serialize;
use serde_json::Value;

use super::{Match, Matcher, Reason, flag_value_matches};
use crate::flags::matching::{Actual, lookup_key, match_actual};
use crate::flags::model::{Flag, Holdout, Operator, Property, PropertyKind, enrollment_key};

/// The index of the early access enrollment entry, before the release conditions.
pub const SUPER_CONDITION_INDEX: i32 = -1;
/// The index of the holdout entry, shown only when the holdout decided the flag.
pub const HOLDOUT_CONDITION_INDEX: i32 = -2;

/// One filter of a condition: what it asks, what the person or group has, and whether it matched.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PropertyAnalysis {
    pub key: String,
    pub operator: String,
    pub value: Value,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub actual_value: Option<Value>,
    pub matched: bool,
    pub explanation: String,
}

/// One release condition; `matched` is set on the condition that decided the flag, if one did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConditionAnalysis {
    pub index: i32,
    pub properties: Vec<PropertyAnalysis>,
    pub rollout_percentage: f64,
    pub variant: Option<String>,
    pub matched: bool,
    pub properties_matched: bool,
    pub rollout_excluded: bool,
    pub explanation: String,
}

/// PostHog's operator text: its variant name in lower case, `exact` when absent.
fn operator_text(operator: Option<Operator>) -> String {
    operator.map_or_else(
        || "exact".to_owned(),
        |operator| format!("{operator:?}").to_lowercase(),
    )
}

fn kind_text(kind: PropertyKind) -> &'static str {
    match kind {
        PropertyKind::Person => "person",
        PropertyKind::PersonMetadata => "person_metadata",
        PropertyKind::Group => "group",
        PropertyKind::Cohort => "cohort",
        PropertyKind::Flag => "flag",
    }
}

/// The verb for a match and for a miss.
fn verbs(operator: Option<Operator>, text: &str) -> (String, String) {
    let pair = |hit: &str, miss: &str| (hit.to_owned(), miss.to_owned());
    match operator {
        Some(Operator::IsSet) => pair("is set", "is not set"),
        Some(Operator::IsNotSet) => pair("is not set", "is set"),
        Some(Operator::Exact) => pair("equals", "does not equal"),
        Some(Operator::IsNot) => pair("does not equal", "equals"),
        Some(Operator::Icontains) => pair("contains", "does not contain"),
        Some(Operator::NotIcontains) => pair("does not contain", "contains"),
        Some(Operator::StartsWith) => pair("starts with", "does not start with"),
        Some(Operator::NotStartsWith) => pair("does not start with", "starts with"),
        Some(Operator::EndsWith) => pair("ends with", "does not end with"),
        Some(Operator::NotEndsWith) => pair("does not end with", "ends with"),
        Some(Operator::Gt) => pair(">", "<="),
        Some(Operator::Lt) => pair("<", ">="),
        Some(Operator::Gte) => pair(">=", "<"),
        Some(Operator::Lte) => pair("<=", ">"),
        Some(Operator::In) => pair("is in", "is not in"),
        Some(Operator::NotIn) => pair("is not in", "is in"),
        Some(Operator::Regex) => pair("matches regex", "does not match regex"),
        Some(Operator::NotRegex) => pair("does not match regex", "matches regex"),
        _ => pair(text, "does not match"),
    }
}

fn explained(property: &Property, verb: &str) -> String {
    match (property.operator, &property.value) {
        (Some(Operator::IsSet | Operator::IsNotSet), _) => {
            format!("Property '{}' {verb}", property.key)
        }
        (_, Some(value)) => format!("Property '{}' {verb} {value}", property.key),
        (_, None) => format!("Property '{}' {verb} (empty)", property.key),
    }
}

impl Matcher {
    /// Each release condition of `flag`, after [`Matcher::run`], with the enrollment and holdout entries first.
    pub(super) fn conditions(&self, flag: &Flag, found: &Match) -> Vec<ConditionAnalysis> {
        let mut analyses = Vec::new();
        for (index, condition) in flag.filters.groups.iter().enumerate() {
            let aggregation = condition.aggregation(flag.aggregation());
            let condition_matched = found.enabled
                && found.reason == Reason::ConditionMatch
                && index == found.condition_index.unwrap_or(0);
            let properties: Vec<PropertyAnalysis> = condition
                .filters()
                .iter()
                .map(|property| self.property(property, aggregation, condition_matched))
                .collect();
            let rollout = condition.rollout();
            let zero = rollout == 0.0;
            let all_matched = properties.iter().all(|property| property.matched);
            let excluded = if found.reason == Reason::OutOfRolloutBound {
                match found.condition_index {
                    Some(at) => index == at && zero,
                    None => zero && all_matched,
                }
            } else {
                zero && all_matched
            };
            let number = index + 1;
            let explanation = if excluded {
                format!(
                    "Condition {number} matched properties but was excluded by {rollout}% rollout"
                )
            } else if all_matched && condition_matched {
                format!("Condition {number} matched and passed {rollout}% rollout")
            } else if all_matched {
                format!(
                    "Condition {number} matched properties but was not evaluated due to an earlier condition matching"
                )
            } else {
                format!("Condition {number} did not match properties")
            };
            analyses.push(ConditionAnalysis {
                index: index as i32,
                properties,
                rollout_percentage: rollout,
                variant: condition.variant.clone(),
                matched: condition_matched,
                properties_matched: all_matched,
                rollout_excluded: excluded,
                explanation,
            });
        }
        let mut synthetic = Vec::new();
        if flag.filters.feature_enrollment == Some(true) {
            synthetic.push(self.enrollment(flag, found));
        }
        if found.reason == Reason::HoldoutConditionValue
            && let Some(holdout) = &flag.filters.holdout
        {
            synthetic.push(holdout_entry(holdout, found));
        }
        synthetic.extend(analyses);
        synthetic
    }

    fn property(
        &self,
        property: &Property,
        aggregation: Option<i32>,
        condition_matched: bool,
    ) -> PropertyAnalysis {
        let operator = operator_text(property.operator);
        let kind = kind_text(property.kind);
        let expected = property.value.clone().unwrap_or(Value::Null);
        let analysis = |actual_value, matched, explanation| PropertyAnalysis {
            key: property.key.clone(),
            operator: operator.clone(),
            value: expected.clone(),
            kind,
            actual_value,
            matched,
            explanation,
        };
        match property.kind {
            PropertyKind::Flag => {
                let matched = flag_value_matches(property, &self.results);
                let explanation = if self.failed_dependency(property).is_some() {
                    format!("Flag dependency '{}' failed to evaluate", property.key)
                } else if matched {
                    format!(
                        "Flag dependency '{}' satisfied the required value {expected}",
                        property.key
                    )
                } else {
                    format!(
                        "Flag dependency '{}' did not satisfy the required value {expected}",
                        property.key
                    )
                };
                return analysis(None, matched, explanation);
            }
            PropertyKind::Cohort => {
                let explanation = "Could not check if person is in the targeted cohort".to_owned();
                return analysis(None, false, explanation);
            }
            _ => {}
        }
        let scope = property.group_index(aggregation);
        let group;
        let values = match (property.kind, scope) {
            (PropertyKind::Group, Some(index)) => {
                group = self.group_properties(index);
                &*group
            }
            (PropertyKind::Group, None) => {
                let (hit, miss) = verbs(property.operator, &operator);
                let verb = if condition_matched { hit } else { miss };
                return analysis(None, condition_matched, explained(property, &verb));
            }
            _ => &self.merged_person,
        };
        let key = lookup_key(property, property.prepared());
        let actual_value = values.get(key).cloned();
        let matched = match values.get(key) {
            None => match_actual(property, None, self.ctx.now, &self.work),
            Some(value) => {
                let derived = self.derived(scope, key);
                let actual = Actual {
                    value,
                    derived: &derived,
                };
                match_actual(property, Some(actual), self.ctx.now, &self.work)
            }
        }
        .unwrap_or(false);
        let (hit, miss) = verbs(property.operator, &operator);
        let verb = if matched { hit } else { miss };
        analysis(actual_value, matched, explained(property, &verb))
    }

    fn enrollment(&self, flag: &Flag, found: &Match) -> ConditionAnalysis {
        let key = enrollment_key(&flag.key);
        let actual_value = self.merged_person.get(&key).cloned();
        let enrolled = actual_value
            .as_ref()
            .is_some_and(|value| value == &Value::Bool(true) || value.as_str() == Some("true"));
        let (property_explanation, explanation) = if enrolled {
            (
                format!("Property '{key}' is true (opted in)"),
                "Enrolled in the early access feature. This overrides all release conditions and enables the flag",
            )
        } else if actual_value.is_some() {
            (
                format!("Property '{key}' is set but not true (opted out)"),
                "Opted out of the early access feature. This overrides all release conditions and disables the flag",
            )
        } else {
            (
                format!("Property '{key}' is not set (not enrolled)"),
                "Not enrolled in the early access feature. The release conditions below are evaluated normally",
            )
        };
        ConditionAnalysis {
            index: SUPER_CONDITION_INDEX,
            properties: vec![PropertyAnalysis {
                key,
                operator: "exact".to_owned(),
                value: Value::Bool(true),
                kind: "person",
                actual_value,
                matched: enrolled,
                explanation: property_explanation,
            }],
            rollout_percentage: 100.0,
            variant: None,
            matched: enrolled && found.enabled && found.reason == Reason::SuperConditionValue,
            properties_matched: enrolled,
            rollout_excluded: false,
            explanation: explanation.to_owned(),
        }
    }
}

fn holdout_entry(holdout: &Holdout, found: &Match) -> ConditionAnalysis {
    let percentage = holdout.exclusion_percentage.clamp(0.0, 100.0);
    ConditionAnalysis {
        index: HOLDOUT_CONDITION_INDEX,
        properties: Vec::new(),
        rollout_percentage: 100.0,
        variant: found.variant.clone(),
        matched: true,
        properties_matched: true,
        rollout_excluded: false,
        explanation: format!(
            "In the holdout group ({percentage}% of users are held out). This overrides all release conditions and holds the flag at its holdout value"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::flags::eval::{Context, Properties, Stored};
    use crate::flags::snapshot::{RequestFilter, Snapshot};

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

    fn explain(flags: Vec<Flag>, key: &str, person: Value) -> (Match, Vec<ConditionAnalysis>) {
        let snapshot = Arc::new(Snapshot::build(flags));
        let ctx = Context::new(
            "user-1".into(),
            Properties::new(),
            HashMap::new(),
            HashMap::new(),
            chrono::Utc::now(),
        );
        let mut matcher = Matcher::new(snapshot, ctx, &RequestFilter::default());
        if let Some(reads) = matcher.reads() {
            let person = serde_json::from_value(person).unwrap();
            let stored = Stored {
                person,
                groups: HashMap::new(),
            };
            matcher.stored(Ok(stored), &reads);
        }
        let (evaluation, analysis) = matcher.explain(key);
        let found = evaluation
            .iter()
            .find(|(flag, _)| flag.key == key)
            .map(|(_, result)| result.clone().unwrap())
            .unwrap();
        (found, analysis.unwrap())
    }

    #[test]
    fn each_condition_says_whether_its_filters_matched_and_which_one_won() {
        let filters = json!({"groups": [
            {"properties": [{"key": "plan", "value": ["pro"], "operator": "exact", "type": "person"}],
             "rollout_percentage": 100},
            {"properties": [{"key": "email", "value": "@acme.com", "operator": "icontains", "type": "person"}],
             "rollout_percentage": 100},
            {"properties": [], "rollout_percentage": 0},
        ]});
        let (found, analysis) = explain(
            vec![flag(1, "checkout", filters)],
            "checkout",
            json!({"plan": "free", "email": "ann@acme.com"}),
        );
        assert_eq!((found.enabled, found.condition_index), (true, Some(1)));
        let first = &analysis[0];
        assert_eq!((first.matched, first.properties_matched), (false, false));
        assert_eq!(first.explanation, "Condition 1 did not match properties");
        assert_eq!(first.properties[0].operator, "exact");
        assert_eq!(first.properties[0].actual_value, Some(json!("free")));
        assert_eq!(
            first.properties[0].explanation,
            r#"Property 'plan' does not equal ["pro"]"#
        );
        let second = &analysis[1];
        assert!(second.matched && second.properties_matched);
        assert_eq!(
            second.explanation,
            "Condition 2 matched and passed 100% rollout"
        );
        assert_eq!(
            second.properties[0].explanation,
            r#"Property 'email' contains "@acme.com""#
        );
        let third = &analysis[2];
        assert!(third.rollout_excluded && !third.matched);
        assert_eq!(
            third.explanation,
            "Condition 3 matched properties but was excluded by 0% rollout"
        );
    }

    #[test]
    fn a_later_matching_condition_is_said_not_to_have_been_evaluated() {
        let filters = json!({"groups": [
            {"properties": [], "rollout_percentage": 100},
            {"properties": [{"key": "plan", "operator": "is_set", "value": "is_set", "type": "person"}]},
        ]});
        let (_, analysis) = explain(
            vec![flag(1, "everyone", filters)],
            "everyone",
            json!({"plan": "pro"}),
        );
        assert_eq!(
            analysis[1].explanation,
            "Condition 2 matched properties but was not evaluated due to an earlier condition matching"
        );
        assert_eq!(analysis[1].properties[0].operator, "isset");
        assert_eq!(
            analysis[1].properties[0].explanation,
            "Property 'plan' is set"
        );
    }

    #[test]
    fn a_dependency_and_enrollment_are_explained_without_the_dependencys_value() {
        let flags = vec![
            flag(
                1,
                "base",
                json!({"groups": [{"properties": [], "rollout_percentage": 100}]}),
            ),
            flag(
                2,
                "child",
                json!({"feature_enrollment": true, "groups": [{"properties": [
                    {"key": "1", "type": "flag", "value": true, "operator": "flag_evaluates_to"}
                ], "rollout_percentage": 100}]}),
            ),
        ];
        let (found, analysis) = explain(flags, "child", json!({}));
        assert_eq!(found.reason, Reason::ConditionMatch);
        assert_eq!(analysis[0].index, SUPER_CONDITION_INDEX);
        assert_eq!(
            analysis[0].properties[0].explanation,
            "Property '$feature_enrollment/child' is not set (not enrolled)"
        );
        let dependency = &analysis[1].properties[0];
        assert_eq!(dependency.actual_value, None);
        assert_eq!(
            dependency.explanation,
            "Flag dependency '1' satisfied the required value true"
        );
    }
}
