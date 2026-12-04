//! Ported from PostHog's `rust/feature-flags` (`flag_matching.rs`, `flag_match_reason.rs`, `flag_matching_utils.rs`,
//! `handler/properties.rs`; MIT), see THIRD_PARTY_NOTICES.md. One request's evaluation; the caller does the reads.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::hash;
use super::matching::match_property;
use super::model::{Condition, Flag, Operator, Property, PropertyKind, enrollment_key};
use super::snapshot::{RequestFilter, Selection, Snapshot};

pub type Properties = HashMap<String, Value>;

/// Bytes of property values one request's filters may read; past it, the flags left answer `failed` (`timeout`).
pub const MAX_MATCHED_BYTES: usize = 32 * 1024 * 1024;

/// Person properties an absent `$initial_<name>` is filled from.
const INITIAL_SOURCES: [&str; 44] = [
    "$app_build",
    "$app_name",
    "$app_namespace",
    "$app_version",
    "$browser",
    "$browser_version",
    "$device_type",
    "$current_url",
    "$pathname",
    "$os",
    "$os_version",
    "$referring_domain",
    "$referrer",
    "$screen_height",
    "$screen_width",
    "$viewport_height",
    "$viewport_width",
    "$raw_user_agent",
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_content",
    "utm_term",
    "gclid",
    "gad_source",
    "gclsrc",
    "dclid",
    "gbraid",
    "wbraid",
    "fbclid",
    "msclkid",
    "twclid",
    "li_fat_id",
    "mc_cid",
    "igshid",
    "ttclid",
    "rdt_cid",
    "epik",
    "qclid",
    "sccid",
    "oppref",
    "bfcid",
    "irclid",
    "_kx",
];

/// Why a flag answered as it did; `code()` and `description()` are what SDKs read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    SuperConditionValue,
    HoldoutConditionValue,
    ConditionMatch,
    OutOfRolloutBound,
    NoConditionMatch,
    GroupsNotEvaluated,
    NoGroupType,
    MissingDependency,
}

impl Reason {
    fn score(self) -> i8 {
        match self {
            Self::SuperConditionValue => 6,
            Self::HoldoutConditionValue => 5,
            Self::ConditionMatch => 4,
            Self::OutOfRolloutBound => 3,
            Self::NoConditionMatch | Self::GroupsNotEvaluated => 2,
            Self::NoGroupType => 1,
            Self::MissingDependency => -1,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::SuperConditionValue => "super_condition_value",
            Self::HoldoutConditionValue => "holdout_condition_value",
            Self::ConditionMatch => "condition_match",
            Self::OutOfRolloutBound => "out_of_rollout_bound",
            Self::NoConditionMatch | Self::GroupsNotEvaluated => "no_condition_match",
            Self::NoGroupType => "no_group_type",
            Self::MissingDependency => "missing_dependency",
        }
    }

    pub fn description(self, condition_index: Option<usize>) -> String {
        match self {
            Self::ConditionMatch => format!("Matched condition set {}", condition_index.unwrap_or(0) + 1),
            Self::NoConditionMatch => "No matching condition set".into(),
            Self::GroupsNotEvaluated => "No matching condition set (group conditions were not evaluated because no group type was provided)".into(),
            Self::OutOfRolloutBound => "Out of rollout bound".into(),
            Self::NoGroupType => "No group type".into(),
            Self::SuperConditionValue => "Super condition value".into(),
            Self::HoldoutConditionValue => "Holdout condition value".into(),
            Self::MissingDependency => "Flag cannot be evaluated due to missing dependency".into(),
        }
    }
}

/// Why a flag could not be evaluated; it answers `failed: true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalError {
    /// A person, group type or group read failed.
    Database,
    /// A flag this one depends on failed, and its value could change this answer.
    DependencyFailed,
    /// The request's filters read [`MAX_MATCHED_BYTES`] of property values before this flag.
    Exhausted,
}

impl EvalError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Database => "database_error",
            Self::DependencyFailed => "dependency_failed",
            Self::Exhausted => "timeout",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Database => "Database connection error during evaluation",
            Self::DependencyFailed => "Flag dependency failed to evaluate",
            Self::Exhausted => "Flag evaluation exceeded the work one request may do",
        }
    }
}

/// A flag's answer: enabled, its variant, why, and the payload for the served value.
#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub enabled: bool,
    pub variant: Option<String>,
    pub reason: Reason,
    pub condition_index: Option<usize>,
    pub payload: Option<Value>,
}

impl Match {
    fn disabled(reason: Reason, condition_index: Option<usize>) -> Self {
        Self {
            enabled: false,
            variant: None,
            reason,
            condition_index,
            payload: None,
        }
    }

    fn value(&self) -> FlagValue {
        match (&self.variant, self.enabled) {
            (Some(variant), true) => FlagValue::Variant(variant.clone()),
            (_, enabled) => FlagValue::Boolean(enabled),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum FlagValue {
    Boolean(bool),
    Variant(String),
}

/// Keys the caller says are not set, per person and per group type name.
#[derive(Debug, Default, Clone)]
pub struct KnownAbsent {
    pub person: HashSet<String>,
    pub groups: HashMap<String, HashSet<String>>,
}

/// What one request supplies.
#[derive(Debug, Clone)]
pub struct Context {
    pub distinct_id: String,
    pub device_id: Option<String>,
    /// `$anon_distinct_id`: the hash key of continuity flags without a stored override.
    pub anon_distinct_id: Option<String>,
    /// Stored hash key overrides by flag key (experience continuity).
    pub hash_key_overrides: HashMap<String, String>,
    pub person_overrides: Properties,
    pub groups: HashMap<String, Value>,
    pub group_overrides: HashMap<String, Properties>,
    pub known_absent: KnownAbsent,
    pub only_use_override_person_properties: bool,
    pub now: DateTime<Utc>,
}

impl Context {
    /// The overrides as PostHog builds them: `distinct_id` unless sent, `$group_key` for every group.
    pub fn new(
        distinct_id: String,
        mut person_properties: Properties,
        groups: HashMap<String, Value>,
        mut group_properties: HashMap<String, Properties>,
        now: DateTime<Utc>,
    ) -> Self {
        person_properties
            .entry("distinct_id".into())
            .or_insert_with(|| Value::String(distinct_id.clone()));
        for (name, key) in &groups {
            group_properties
                .entry(name.clone())
                .or_default()
                .insert("$group_key".into(), key.clone());
        }
        Self {
            distinct_id,
            device_id: None,
            anon_distinct_id: None,
            hash_key_overrides: HashMap::new(),
            person_overrides: person_properties,
            groups,
            group_overrides: group_properties,
            known_absent: KnownAbsent::default(),
            only_use_override_person_properties: false,
            now,
        }
    }

    /// Adds GeoIP values where the request sent no value or `null`.
    pub fn add_geoip(&mut self, values: impl IntoIterator<Item = (&'static str, String)>) {
        for (key, value) in values {
            let slot = self
                .person_overrides
                .entry(key.into())
                .or_insert(Value::Null);
            if slot.is_null() {
                *slot = Value::String(value);
            }
        }
    }

    fn usable_group_key(&self, name: &str) -> bool {
        self.groups.get(name).is_some_and(usable_group_key)
    }
}

fn usable_group_key(key: &Value) -> bool {
    match key {
        Value::String(text) => !text.is_empty(),
        Value::Number(_) => true,
        _ => false,
    }
}

/// The text a group key is hashed and read by: a string as is, a number in decimal.
pub fn group_key_text(key: &Value) -> Option<String> {
    match key {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// The stored rows `Matcher::reads` asks for: the person, and groups by type index and key.
#[derive(Debug, Default, PartialEq)]
pub struct Reads {
    pub groups: Vec<(i32, String)>,
}

/// What those reads found; a missing person or group is an empty map.
#[derive(Debug, Default)]
pub struct Stored {
    pub person: Properties,
    pub groups: HashMap<i32, Properties>,
}

#[derive(Debug)]
enum GroupTypes {
    Unread,
    Loaded(HashMap<i32, String>),
    Failed,
}

#[derive(Debug)]
enum PersonState {
    /// Never read: an absent key is unknown, so a filter on it fails closed.
    Pending,
    Skipped,
    Fetched(Properties),
}

/// One evaluated flag.
#[derive(Debug)]
pub struct Evaluated<'s> {
    pub flag: &'s Flag,
    pub result: Result<Match, EvalError>,
}

/// The request's answer, in evaluation order.
#[derive(Debug)]
pub struct Evaluation<'s> {
    pub flags: Vec<Evaluated<'s>>,
    pub errors: bool,
}

#[derive(Debug, PartialEq)]
enum Answer {
    Match(Option<String>),
    NoMatch,
}

/// Evaluates a snapshot for one request: `new`, then the reads it asks for, then `evaluate`.
pub struct Matcher<'s> {
    snapshot: &'s Snapshot,
    ctx: &'s Context,
    selection: Selection,
    errors: bool,
    group_types: GroupTypes,
    person: PersonState,
    stored_groups: HashMap<i32, Properties>,
    prepared: Vec<usize>,
    failed: HashMap<usize, EvalError>,
    results: HashMap<i64, FlagValue>,
    failed_ids: HashSet<i64>,
    merged_person: OnceCell<Arc<Properties>>,
    merged_groups: RefCell<HashMap<i32, Arc<Properties>>>,
    matched_bytes: Cell<usize>,
    /// The flag being evaluated met [`MAX_MATCHED_BYTES`].
    cut: Cell<bool>,
}

impl<'s> Matcher<'s> {
    pub fn new(snapshot: &'s Snapshot, ctx: &'s Context, filter: &RequestFilter) -> Self {
        let selection = snapshot.select(filter);
        Self {
            snapshot,
            ctx,
            errors: selection.cycle_errors,
            selection,
            group_types: GroupTypes::Unread,
            person: PersonState::Pending,
            stored_groups: HashMap::new(),
            prepared: Vec::new(),
            failed: HashMap::new(),
            results: HashMap::new(),
            failed_ids: HashSet::new(),
            merged_person: OnceCell::new(),
            merged_groups: RefCell::default(),
            matched_bytes: Cell::new(0),
            cut: Cell::new(false),
        }
    }

    fn selected(&self) -> impl Iterator<Item = usize> + '_ {
        self.selection.stages.iter().flatten().copied()
    }

    fn flag(&self, index: usize) -> &'s Flag {
        &self.snapshot.flags()[index]
    }

    /// Whether every flag is left out, so the answer is empty without any read.
    pub fn is_empty(&self) -> bool {
        self.selection.filtered_out.iter().all(|&out| out)
    }

    /// Whether a selected flag names a group type index, so the project's group types must be read.
    pub fn needs_group_types(&self) -> bool {
        !self.is_empty()
            && self
                .selected()
                .any(|index| self.flag(index).group_indexes().next().is_some())
    }

    /// The project's group types as `(index, name)`, or `Err` when the read failed.
    pub fn set_group_types(&mut self, types: Result<Vec<(i32, String)>, ()>) {
        self.group_types = match types {
            Ok(types) => GroupTypes::Loaded(types.into_iter().collect()),
            Err(()) => {
                self.errors = true;
                GroupTypes::Failed
            }
        };
    }

    fn type_name(&self, index: i32) -> Option<&str> {
        match &self.group_types {
            GroupTypes::Loaded(types) => types.get(&index).map(String::as_str),
            _ => None,
        }
    }

    fn has_group_key(&self, index: i32) -> bool {
        self.type_name(index)
            .is_some_and(|name| self.ctx.usable_group_key(name))
    }

    /// The stored rows the selected flags need, or `None` when the overrides cover them.
    pub fn reads(&mut self) -> Option<Reads> {
        if self.is_empty() {
            self.person = PersonState::Skipped;
            return None;
        }
        let ctx = self.ctx;
        let supplied = |key: &str| {
            ctx.person_overrides.contains_key(key) || ctx.known_absent.person.contains(key)
        };
        let group_filter_needs_read = |property: &Property, aggregation: Option<i32>| {
            let Some(name) = property
                .group_index(aggregation)
                .and_then(|index| self.type_name(index))
            else {
                return false;
            };
            let supplied = ctx
                .group_overrides
                .get(name)
                .is_some_and(|overrides| overrides.contains_key(&property.key))
                || ctx
                    .known_absent
                    .groups
                    .get(name)
                    .is_some_and(|keys| keys.contains(&property.key));
            ctx.usable_group_key(name) && !supplied
        };
        let prepared: Vec<usize> = self
            .selected()
            .filter(|&index| {
                self.flag(index)
                    .needs_stored_properties(&supplied, &group_filter_needs_read)
            })
            .collect();
        if prepared.is_empty() || ctx.only_use_override_person_properties {
            self.person = PersonState::Skipped;
            return None;
        }
        let indexes: HashSet<i32> = prepared
            .iter()
            .flat_map(|&index| self.flag(index).group_indexes())
            .collect();
        let mut groups: Vec<(i32, String)> = match &self.group_types {
            GroupTypes::Loaded(types) => types
                .iter()
                .filter(|(index, _)| indexes.contains(index))
                .filter_map(|(&index, name)| Some((index, group_key_text(ctx.groups.get(name)?)?)))
                .collect(),
            _ => Vec::new(),
        };
        groups.sort();
        self.prepared = prepared;
        Some(Reads { groups })
    }

    /// The result of the reads `reads` asked for; `Err` fails the flags that needed them.
    pub fn stored(&mut self, stored: Result<Stored, ()>, asked: &Reads) {
        match stored {
            Ok(Stored { person, mut groups }) => {
                self.person = PersonState::Fetched(person);
                for (index, _) in &asked.groups {
                    let properties = groups.remove(index).unwrap_or_default();
                    self.stored_groups.insert(*index, properties);
                }
            }
            Err(()) => {
                self.errors = true;
                for &index in &self.prepared {
                    self.failed.insert(index, EvalError::Database);
                }
            }
        }
    }

    /// Evaluates the selected flags stage by stage.
    pub fn evaluate(mut self) -> Evaluation<'s> {
        let snapshot = self.snapshot;
        if self.is_empty() {
            return Evaluation {
                flags: Vec::new(),
                errors: false,
            };
        }
        for (index, flag) in snapshot.flags().iter().enumerate() {
            if self.selection.filtered_out[index] {
                self.results.insert(flag.id, FlagValue::Boolean(false));
            }
        }
        self.failed_ids = self
            .failed
            .keys()
            .map(|&index| self.flag(index).id)
            .collect();
        let stages = std::mem::take(&mut self.selection.stages);
        let mut flags = Vec::new();
        for stage in stages {
            let mut stage_failed = Vec::new();
            for index in stage {
                let flag = self.flag(index);
                let result = if let Some(&error) = self.failed.get(&index) {
                    Err(error)
                } else if self.selection.missing[index] {
                    Ok(Match::disabled(Reason::MissingDependency, None))
                } else {
                    self.cut.set(false);
                    let result = self.get_match(flag).and_then(|found| {
                        if self.cut.get() {
                            Err(EvalError::Exhausted)
                        } else {
                            Ok(found)
                        }
                    });
                    match &result {
                        Ok(found) => {
                            self.results.insert(flag.id, found.value());
                        }
                        Err(_) => {
                            self.errors = true;
                            stage_failed.push(flag.id);
                        }
                    }
                    result
                };
                flags.push(Evaluated { flag, result });
            }
            self.failed_ids.extend(stage_failed);
        }
        Evaluation {
            flags,
            errors: self.errors,
        }
    }

    fn get_match(&self, flag: &Flag) -> Result<Match, EvalError> {
        if flag.filters.feature_enrollment == Some(true)
            && let Some(value) = self.person_properties().get(&enrollment_key(&flag.key))
        {
            return Ok(Match {
                enabled: value == &Value::Bool(true) || value.as_str() == Some("true"),
                variant: None,
                reason: Reason::SuperConditionValue,
                condition_index: Some(0),
                payload: flag.payload("true"),
            });
        }
        if let Some(holdout) = &flag.filters.holdout {
            let percentage = holdout.exclusion_percentage.clamp(0.0, 100.0);
            let identifier = self.identifier(flag, flag.aggregation());
            if hash::in_rollout(percentage, || hash::calculate("holdout-", &identifier, "")) {
                let variant = format!("holdout-{}", holdout.id);
                return Ok(Match {
                    enabled: true,
                    payload: flag.payload(&variant),
                    variant: Some(variant),
                    reason: Reason::HoldoutConditionValue,
                    condition_index: None,
                });
            }
        }

        let mut best = (Reason::NoGroupType, None);
        let mut skipped_group = false;
        let early_exit = flag.filters.early_exit == Some(true);
        let mut answers: Vec<Answer> = Vec::new();
        let mut group_error = false;
        let mut group_error_can_exit = false;
        let group_context = self.request_has_group_context();
        for (index, condition) in flag.filters.groups.iter().enumerate() {
            let aggregation = condition.aggregation(flag.aggregation());
            if aggregation.is_none()
                && flag.buckets_on_device_id()
                && self.ctx.device_id.as_deref().is_none_or(str::is_empty)
                && flag.condition_needs_hash(condition)
            {
                best = higher(best, (Reason::OutOfRolloutBound, Some(index)));
                continue;
            }
            if self.group_lookup_failed_for(condition, aggregation, group_context) {
                group_error_can_exit |= early_exit && condition.rollout() < 100.0;
                group_error = true;
                continue;
            }
            if let Some(group_index) = aggregation
                && !self.has_group_key(group_index)
            {
                skipped_group = true;
                best = higher(best, (Reason::NoGroupType, Some(index)));
                continue;
            }

            let (matched, reason) = self.condition_match(flag, condition, aggregation);
            let failed_dependency = condition
                .filters()
                .iter()
                .any(|property| self.failed_dependency(property).is_some());
            if early_exit && !matched && reason == Reason::OutOfRolloutBound {
                if failed_dependency {
                    answers.push(Answer::NoMatch);
                } else {
                    no_match_error(&answers, group_error)?;
                    return Ok(Match::disabled(Reason::OutOfRolloutBound, Some(index)));
                }
            }
            if matched && failed_dependency {
                answers.push(Answer::Match(self.condition_variant(
                    flag,
                    condition,
                    aggregation,
                )));
                continue;
            }
            best = higher(best, (reason, Some(index)));
            if matched {
                let variant = self.condition_variant(flag, condition, aggregation);
                let answer = Answer::Match(variant.clone());
                if answers.iter().any(|candidate| *candidate != answer) {
                    return Err(EvalError::DependencyFailed);
                }
                if group_error && group_error_can_exit {
                    return Err(EvalError::Database);
                }
                return Ok(Match {
                    enabled: true,
                    payload: flag.payload(variant.as_deref().unwrap_or("true")),
                    variant,
                    reason: best.0,
                    condition_index: best.1,
                });
            }
        }
        no_match_error(&answers, group_error)?;
        if best.0 == Reason::NoConditionMatch && skipped_group {
            best.0 = Reason::GroupsNotEvaluated;
        }
        Ok(Match::disabled(best.0, best.1))
    }

    fn condition_match(
        &self,
        flag: &Flag,
        condition: &Condition,
        aggregation: Option<i32>,
    ) -> (bool, Reason) {
        let filters = condition.filters();
        if !filters.is_empty() {
            if self.failed_dependencies_conflict(filters) {
                return (false, Reason::NoConditionMatch);
            }
            let mut cohort = false;
            for property in filters {
                let matched = match property.kind {
                    PropertyKind::Flag => {
                        self.failed_dependency(property).is_some()
                            || flag_value_matches(property, &self.results)
                    }
                    PropertyKind::Cohort => {
                        cohort = true;
                        true
                    }
                    PropertyKind::Person | PropertyKind::PersonMetadata | PropertyKind::Group => {
                        let values = self.resolve(property, aggregation);
                        if !self.spend(values.get(&property.key)) {
                            return (false, Reason::NoConditionMatch);
                        }
                        let partial = self.needs_partial_properties(property, aggregation);
                        match_property(property, &values, partial, self.ctx.now).unwrap_or(false)
                    }
                };
                if !matched {
                    return (false, Reason::NoConditionMatch);
                }
            }
            if cohort {
                return (false, Reason::NoConditionMatch);
            }
        }
        let identifier = || self.identifier(flag, aggregation);
        if hash::in_rollout(condition.rollout(), || {
            hash::flag(&flag.key, &identifier(), "")
        }) {
            (true, Reason::ConditionMatch)
        } else {
            (false, Reason::OutOfRolloutBound)
        }
    }

    /// Counts a value a filter reads against [`MAX_MATCHED_BYTES`]; `false` once the request has read them all.
    fn spend(&self, value: Option<&Value>) -> bool {
        let cost = match value {
            Some(Value::String(text)) => text.len(),
            Some(other) => crate::intake::json_len(other),
            None => 0,
        };
        let spent = self.matched_bytes.get().saturating_add(cost.max(1));
        self.matched_bytes.set(spent);
        if spent > MAX_MATCHED_BYTES {
            self.cut.set(true);
        }
        spent <= MAX_MATCHED_BYTES
    }

    fn condition_variant(
        &self,
        flag: &Flag,
        condition: &Condition,
        aggregation: Option<i32>,
    ) -> Option<String> {
        if let Some(pinned) = flag.pinned_variant(condition) {
            return Some(pinned.to_owned());
        }
        let hash = hash::flag(&flag.key, &self.identifier(flag, aggregation), "variant");
        hash::select_variant(hash, flag.variants()).map(str::to_owned)
    }

    /// The bucketing identifier: the group key, the device id, a continuity key, or the distinct id.
    fn identifier(&self, flag: &Flag, aggregation: Option<i32>) -> String {
        let ctx = self.ctx;
        if let Some(index) = aggregation {
            return self
                .type_name(index)
                .and_then(|name| ctx.groups.get(name))
                .and_then(group_key_text)
                .unwrap_or_default();
        }
        if flag.buckets_on_device_id()
            && let Some(device_id) = ctx.device_id.as_ref().filter(|id| !id.is_empty())
        {
            return device_id.clone();
        }
        if flag.has_experience_continuity() {
            if let Some(stored) = ctx.hash_key_overrides.get(&flag.key) {
                return stored.clone();
            }
            if let Some(anon) = &ctx.anon_distinct_id {
                return anon.clone();
            }
        }
        ctx.distinct_id.clone()
    }

    fn request_has_group_context(&self) -> bool {
        self.ctx.groups.values().any(usable_group_key)
            || self
                .ctx
                .group_overrides
                .values()
                .flatten()
                .any(|(key, value)| key != "$group_key" || usable_group_key(value))
    }

    fn group_lookup_failed_for(
        &self,
        condition: &Condition,
        aggregation: Option<i32>,
        group_context: bool,
    ) -> bool {
        if !matches!(self.group_types, GroupTypes::Failed) {
            return false;
        }
        if aggregation.is_some() {
            self.ctx.groups.values().any(usable_group_key)
        } else {
            group_context
                && condition
                    .filters()
                    .iter()
                    .any(|property| property.group_index(None).is_some())
        }
    }

    fn needs_partial_properties(&self, property: &Property, aggregation: Option<i32>) -> bool {
        if property.kind != PropertyKind::Group {
            let known_absent = property.kind == PropertyKind::Person
                && self.ctx.known_absent.person.contains(&property.key);
            return !known_absent && matches!(self.person, PersonState::Pending);
        }
        let Some(index) = property.group_index(aggregation) else {
            return false;
        };
        if !self.request_has_group_context() {
            return false;
        }
        let Some(name) = self.type_name(index) else {
            return true;
        };
        if !self.ctx.usable_group_key(name) {
            return false;
        }
        let known_absent = self
            .ctx
            .known_absent
            .groups
            .get(name)
            .is_some_and(|keys| keys.contains(&property.key));
        !known_absent && !self.stored_groups.contains_key(&index)
    }

    fn resolve(&self, property: &Property, aggregation: Option<i32>) -> Arc<Properties> {
        match property.group_index(aggregation) {
            Some(index) => self.group_properties(index),
            None if property.kind == PropertyKind::Group => Arc::default(),
            None => self.person_properties(),
        }
    }

    /// Stored ∪ overrides (overrides win), with the `$os` mirror and `$initial_*` fill, minus known-absent keys.
    fn person_properties(&self) -> Arc<Properties> {
        Arc::clone(self.merged_person.get_or_init(|| {
            let ctx = self.ctx;
            let mut merged = match &self.person {
                PersonState::Fetched(stored) if !ctx.only_use_override_person_properties => {
                    stored.clone()
                }
                _ => Properties::new(),
            };
            merged.extend(
                ctx.person_overrides
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            let absent = &ctx.known_absent.person;
            let remove_absent =
                |merged: &mut Properties| absent.iter().for_each(|key| _ = merged.remove(key));
            remove_absent(&mut merged);
            match (merged.get("$os"), merged.get("$os_name")) {
                (Some(os), None) => _ = merged.insert("$os_name".into(), os.clone()),
                (None, Some(os)) => _ = merged.insert("$os".into(), os.clone()),
                _ => {}
            }
            remove_absent(&mut merged);
            for source in INITIAL_SOURCES {
                if let Some(value) = merged.get(source).cloned() {
                    let initial = format!("$initial_{}", source.trim_start_matches('$'));
                    merged.entry(initial).or_insert(value);
                }
            }
            remove_absent(&mut merged);
            Arc::new(merged)
        }))
    }

    /// Stored ∪ overrides for one group type (overrides win), minus its known-absent keys.
    fn group_properties(&self, index: i32) -> Arc<Properties> {
        if let Some(found) = self.merged_groups.borrow().get(&index) {
            return Arc::clone(found);
        }
        let mut merged = self.stored_groups.get(&index).cloned().unwrap_or_default();
        if let Some(name) = self.type_name(index) {
            if let Some(overrides) = self.ctx.group_overrides.get(name) {
                merged.extend(
                    overrides
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                );
            }
            for key in self.ctx.known_absent.groups.get(name).into_iter().flatten() {
                merged.remove(key);
            }
        }
        let merged = Arc::new(merged);
        self.merged_groups
            .borrow_mut()
            .insert(index, Arc::clone(&merged));
        merged
    }

    /// The flag a `flag_evaluates_to` filter names when that flag failed in this request.
    fn failed_dependency(&self, property: &Property) -> Option<i64> {
        if self.failed_ids.is_empty()
            || property.operator != Some(Operator::FlagEvaluatesTo)
            || !matches!(property.value, Some(Value::Bool(_) | Value::String(_)))
        {
            return None;
        }
        let id = property.flag_id()?;
        (!self.results.contains_key(&id) && self.failed_ids.contains(&id)).then_some(id)
    }

    /// Whether no single value of some failed flag satisfies every filter on it.
    fn failed_dependencies_conflict(&self, filters: &[Property]) -> bool {
        let mut by_flag: HashMap<i64, Vec<&Property>> = HashMap::new();
        for property in filters {
            if let Some(id) = self.failed_dependency(property) {
                by_flag.entry(id).or_default().push(property);
            }
        }
        by_flag.into_iter().any(|(id, on_flag)| {
            if on_flag.len() < 2 {
                return false;
            }
            let variants = on_flag.iter().filter_map(|property| match &property.value {
                Some(Value::String(variant)) => Some(FlagValue::Variant(variant.clone())),
                _ => None,
            });
            let can_match = [FlagValue::Boolean(false), FlagValue::Boolean(true)]
                .into_iter()
                .chain(variants)
                .any(|value| {
                    let results = HashMap::from([(id, value)]);
                    on_flag
                        .iter()
                        .all(|property| flag_value_matches(property, &results))
                });
            !can_match
        })
    }
}

fn higher(
    current: (Reason, Option<usize>),
    new: (Reason, Option<usize>),
) -> (Reason, Option<usize>) {
    if current.0.score() <= new.0.score() {
        new
    } else {
        current
    }
}

fn no_match_error(answers: &[Answer], group_error: bool) -> Result<(), EvalError> {
    if answers.iter().any(|answer| *answer != Answer::NoMatch) {
        return Err(EvalError::DependencyFailed);
    }
    if group_error {
        return Err(EvalError::Database);
    }
    Ok(())
}

fn flag_value_matches(property: &Property, results: &HashMap<i64, FlagValue>) -> bool {
    if property.operator != Some(Operator::FlagEvaluatesTo) {
        return false;
    }
    let Some(value) = property.flag_id().and_then(|id| results.get(&id)) else {
        return false;
    };
    match &property.value {
        Some(Value::Bool(true)) => value != &FlagValue::Boolean(false),
        Some(Value::Bool(false)) => value == &FlagValue::Boolean(false),
        Some(Value::String(variant)) => {
            matches!(value, FlagValue::Variant(found) if found == variant)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;
