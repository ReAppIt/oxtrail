//! Ported from PostHog's `rust/feature-flags` (`flag_models.rs`, `property_models.rs`, `flag_operations.rs`; MIT),
//! see THIRD_PARTY_NOTICES.md. A stored flag's `filters` as evaluation reads them.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Steps a regex condition may take on one value, as PostHog bounds it.
pub const REGEX_BACKTRACK_LIMIT: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    Exact,
    IsNot,
    Icontains,
    NotIcontains,
    IcontainsMulti,
    NotIcontainsMulti,
    StartsWith,
    NotStartsWith,
    EndsWith,
    NotEndsWith,
    Regex,
    NotRegex,
    Gt,
    Lt,
    #[serde(alias = "min")]
    Gte,
    #[serde(alias = "max")]
    Lte,
    Between,
    NotBetween,
    SemverGt,
    SemverGte,
    SemverLt,
    SemverLte,
    SemverEq,
    SemverNeq,
    SemverTilde,
    SemverCaret,
    SemverWildcard,
    IsSet,
    IsNotSet,
    IsDateExact,
    IsDateAfter,
    IsDateBefore,
    In,
    NotIn,
    FlagEvaluatesTo,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyKind {
    #[default]
    Person,
    PersonMetadata,
    Cohort,
    Group,
    Flag,
}

/// A regex filter's pattern, compiled once when the snapshot is built.
#[derive(Debug, Clone)]
pub enum CompiledRegex {
    Compiled(fancy_regex::Regex),
    /// Matches nothing, for `regex` and `not_regex` alike.
    Invalid,
}

impl CompiledRegex {
    pub fn new(pattern: &str) -> Self {
        fancy_regex::RegexBuilder::new(pattern)
            .backtrack_limit(REGEX_BACKTRACK_LIMIT)
            .build()
            .map_or(Self::Invalid, Self::Compiled)
    }
}

/// One condition on a property, a cohort or another flag.
#[derive(Debug, Clone, Deserialize)]
pub struct Property {
    #[serde(deserialize_with = "string_or_number")]
    pub key: String,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(default)]
    pub operator: Option<Operator>,
    #[serde(rename = "type", default)]
    pub kind: PropertyKind,
    #[serde(default)]
    pub group_type_index: Option<i32>,
    #[serde(skip)]
    pub regex: Option<CompiledRegex>,
}

impl Property {
    /// The group type a group filter reads: its own index, else the condition's aggregation.
    pub fn group_index(&self, aggregation: Option<i32>) -> Option<i32> {
        (self.kind == PropertyKind::Group).then_some(self.group_type_index.or(aggregation))?
    }

    /// The flag id a `type: "flag"` filter names.
    pub fn flag_id(&self) -> Option<i64> {
        (self.kind == PropertyKind::Flag).then(|| self.key.parse().ok())?
    }

    /// Whether the overrides lack what this person filter reads.
    fn needs_stored_person(&self, supplied: &dyn Fn(&str) -> bool) -> bool {
        !matches!(self.kind, PropertyKind::Cohort | PropertyKind::Flag) && !supplied(&self.key)
    }
}

/// A release condition: its filters (AND), rollout and optional variant.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Condition {
    #[serde(default)]
    pub properties: Option<Vec<Property>>,
    #[serde(default)]
    pub rollout_percentage: Option<f64>,
    #[serde(default)]
    pub variant: Option<String>,
    /// Absent: the flag's aggregation; `null`: persons.
    #[serde(default, deserialize_with = "present")]
    pub aggregation_group_type_index: Option<Option<i32>>,
}

impl Condition {
    pub fn aggregation(&self, flag_level: Option<i32>) -> Option<i32> {
        self.aggregation_group_type_index.unwrap_or(flag_level)
    }

    pub fn rollout(&self) -> f64 {
        self.rollout_percentage.unwrap_or(100.0)
    }

    pub fn filters(&self) -> &[Property] {
        self.properties.as_deref().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Variant {
    pub key: String,
    pub rollout_percentage: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Multivariate {
    pub variants: Vec<Variant>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Holdout {
    pub id: i64,
    pub exclusion_percentage: f64,
}

/// A flag's targeting (PostHog's v1 `filters`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Filters {
    #[serde(default)]
    pub groups: Vec<Condition>,
    #[serde(default)]
    pub multivariate: Option<Multivariate>,
    #[serde(default)]
    pub aggregation_group_type_index: Option<i32>,
    #[serde(default)]
    pub payloads: Option<Value>,
    #[serde(default)]
    pub feature_enrollment: Option<bool>,
    #[serde(default)]
    pub holdout: Option<Holdout>,
    #[serde(default)]
    pub early_exit: Option<bool>,
}

/// A flag as the snapshot holds it, its regexes compiled.
#[derive(Debug, Clone)]
pub struct Flag {
    pub id: i64,
    pub key: String,
    pub version: i64,
    pub active: bool,
    pub filters: Filters,
    pub ensure_experience_continuity: bool,
    pub evaluation_runtime: Option<String>,
    pub bucketing_identifier: Option<String>,
    pub evaluation_contexts: Vec<String>,
    pub creation_context: Option<String>,
}

impl Flag {
    /// Compiles every regex filter of `filters`.
    pub fn compile(mut filters: Filters) -> Filters {
        for property in filters
            .groups
            .iter_mut()
            .flat_map(|condition| condition.properties.iter_mut().flatten())
        {
            if matches!(
                property.operator,
                Some(Operator::Regex | Operator::NotRegex)
            ) {
                let pattern = property.value.as_ref().map(super::matching::text);
                property.regex = pattern.map(|pattern| CompiledRegex::new(&pattern));
            }
        }
        filters
    }

    pub fn aggregation(&self) -> Option<i32> {
        self.filters.aggregation_group_type_index
    }

    pub fn variants(&self) -> &[Variant] {
        self.filters
            .multivariate
            .as_ref()
            .map_or(&[], |multivariate| multivariate.variants.as_slice())
    }

    pub fn payload(&self, key: &str) -> Option<Value> {
        self.filters
            .payloads
            .as_ref()?
            .as_object()?
            .get(key)
            .cloned()
    }

    pub fn buckets_on_device_id(&self) -> bool {
        self.bucketing_identifier.as_deref() == Some("device_id")
    }

    /// Continuity applies to person flags bucketed on the distinct id.
    pub fn has_experience_continuity(&self) -> bool {
        self.ensure_experience_continuity
            && self.aggregation().is_none()
            && !self.buckets_on_device_id()
    }

    /// The condition's variant when it names one of the flag's variants.
    pub fn pinned_variant<'c>(&self, condition: &'c Condition) -> Option<&'c str> {
        let variant = condition.variant.as_deref()?;
        self.variants()
            .iter()
            .any(|known| known.key == variant)
            .then_some(variant)
    }

    /// Whether the bucketing hash can change this condition's answer.
    pub fn condition_needs_hash(&self, condition: &Condition) -> bool {
        if condition.rollout() < 100.0 {
            return true;
        }
        let first_live = self
            .variants()
            .iter()
            .find(|variant| variant.rollout_percentage > 0.0);
        first_live.is_some_and(|variant| variant.rollout_percentage < 100.0)
            && self.pinned_variant(condition).is_none()
    }

    /// Group type indexes the flag reads: aggregations, then group filters.
    pub fn group_indexes(&self) -> impl Iterator<Item = i32> + '_ {
        let filters = &self.filters;
        let aggregations = filters.aggregation_group_type_index.into_iter().chain(
            filters
                .groups
                .iter()
                .filter_map(|condition| condition.aggregation_group_type_index.flatten()),
        );
        let group_filters = filters.groups.iter().flat_map(move |condition| {
            let aggregation = condition.aggregation(filters.aggregation_group_type_index);
            condition
                .filters()
                .iter()
                .filter_map(move |property| property.group_index(aggregation))
        });
        aggregations.chain(group_filters)
    }

    /// The flags this one's conditions depend on.
    pub fn dependencies(&self) -> impl Iterator<Item = i64> + '_ {
        self.filters
            .groups
            .iter()
            .flat_map(|condition| condition.filters())
            .filter_map(Property::flag_id)
    }

    /// PostHog's `requires_db_preparation`: whether the stored person or a stored group must be read.
    pub fn needs_stored_properties(
        &self,
        supplied: &dyn Fn(&str) -> bool,
        group_filter_needs_read: &dyn Fn(&Property, Option<i32>) -> bool,
    ) -> bool {
        let filters = &self.filters;
        filters.aggregation_group_type_index.is_some()
            || (filters.feature_enrollment == Some(true) && !supplied(&enrollment_key(&self.key)))
            || filters
                .groups
                .iter()
                .any(|condition| matches!(condition.aggregation_group_type_index, Some(Some(_))))
            || filters.groups.iter().any(|condition| {
                let aggregation = condition.aggregation(filters.aggregation_group_type_index);
                condition.rollout() > 0.0
                    && condition.filters().iter().any(|property| {
                        if property.kind == PropertyKind::Group {
                            group_filter_needs_read(property, aggregation)
                        } else {
                            property.needs_stored_person(supplied)
                        }
                    })
            })
            || filters.groups.iter().any(|condition| {
                condition.rollout() > 0.0
                    && condition
                        .filters()
                        .iter()
                        .any(|property| property.kind == PropertyKind::Cohort)
            })
    }
}

/// The person property early access enrollment reads.
pub fn enrollment_key(flag_key: &str) -> String {
    format!("$feature_enrollment/{flag_key}")
}

fn string_or_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Key {
        Text(String),
        Number(serde_json::Number),
    }
    Ok(match Key::deserialize(deserializer)? {
        Key::Text(text) => text,
        Key::Number(number) => number.to_string(),
    })
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Option<i32>>, D::Error> {
    Option::<i32>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn condition(value: Value) -> Condition {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_condition_aggregation_absent_null_or_set() {
        assert_eq!(condition(json!({})).aggregation(Some(1)), Some(1));
        assert_eq!(condition(json!({})).aggregation(None), None);
        assert_eq!(
            condition(json!({"aggregation_group_type_index": null})).aggregation(Some(1)),
            None
        );
        assert_eq!(
            condition(json!({"aggregation_group_type_index": 2})).aggregation(None),
            Some(2)
        );
    }

    #[test]
    fn keys_may_be_numbers_and_operators_take_aliases() {
        let property: Property = serde_json::from_value(
            json!({"key": 12, "type": "flag", "value": true, "operator": "flag_evaluates_to"}),
        )
        .unwrap();
        assert_eq!(property.flag_id(), Some(12));
        let property: Property = serde_json::from_value(
            json!({"key": "n", "type": "person", "value": 1, "operator": "min"}),
        )
        .unwrap();
        assert_eq!(property.operator, Some(Operator::Gte));
    }

    fn flag(filters: Value) -> Flag {
        Flag {
            id: 1,
            key: "f".into(),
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

    #[test]
    fn a_pinned_variant_must_name_a_variant() {
        let flag = flag(json!({"multivariate": {"variants": [
            {"key": "a", "rollout_percentage": 50}, {"key": "b", "rollout_percentage": 50}]}}));
        for (variant, pinned) in [
            (json!("a"), Some("a")),
            (json!(""), None),
            (json!(null), None),
            (json!("c"), None),
        ] {
            let condition = condition(json!({"variant": variant}));
            assert_eq!(flag.pinned_variant(&condition), pinned);
        }
    }

    #[test]
    fn a_condition_needs_the_hash_below_100_or_for_variants() {
        // PostHog `flag_operations.rs` test_condition_needs_bucketing_hash.
        let boolean = flag(json!({}));
        assert!(!boolean.condition_needs_hash(&condition(json!({"rollout_percentage": 100}))));
        assert!(boolean.condition_needs_hash(&condition(json!({"rollout_percentage": 99}))));
        let split = flag(json!({"multivariate": {"variants": [
            {"key": "a", "rollout_percentage": 0}, {"key": "b", "rollout_percentage": 60}, {"key": "c", "rollout_percentage": 40}]}}));
        assert!(split.condition_needs_hash(&condition(json!({}))));
        assert!(!split.condition_needs_hash(&condition(json!({"variant": "c"}))));
        let whole = flag(json!({"multivariate": {"variants": [
            {"key": "a", "rollout_percentage": 0}, {"key": "b", "rollout_percentage": 100}]}}));
        assert!(!whole.condition_needs_hash(&condition(json!({}))));
    }

    #[test]
    fn stored_properties_are_read_only_for_keys_the_request_lacks() {
        // PostHog `flag_operations.rs` test_requires_db_preparation_*.
        let none = |_: &Property, _: Option<i32>| false;
        let flag = flag(json!({"groups": [{"properties": [
            {"key": "plan", "type": "person", "value": "pro"},
            {"key": "8", "type": "flag", "value": true, "operator": "flag_evaluates_to"}], "rollout_percentage": 50}]}));
        assert!(flag.needs_stored_properties(&|_| false, &none));
        assert!(!flag.needs_stored_properties(&|key| key == "plan", &none));
        let zero = self::flag(
            json!({"groups": [{"properties": [{"key": "plan", "value": "pro"}], "rollout_percentage": 0}]}),
        );
        assert!(!zero.needs_stored_properties(&|_| false, &none));
        let group = self::flag(json!({"aggregation_group_type_index": 0, "groups": [{}]}));
        assert!(group.needs_stored_properties(&|_| true, &none));
        let enrolled = self::flag(json!({"feature_enrollment": true, "groups": [{}]}));
        assert!(enrolled.needs_stored_properties(&|_| false, &none));
        assert!(!enrolled.needs_stored_properties(&|key| key == "$feature_enrollment/f", &none));
    }
}
