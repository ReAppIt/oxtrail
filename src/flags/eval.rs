//! Ported from PostHog's `rust/feature-flags` (`flag_matching.rs`, `flag_match_reason.rs`, `flag_matching_utils.rs`,
//! `handler/properties.rs`; MIT), see THIRD_PARTY_NOTICES.md. One request's evaluation; the caller does the reads.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::hash;
use super::matching::{Actual, Derived, MatchError, Work, lookup_key, match_actual};
use super::model::{Condition, Flag, Operator, Payload, Property, PropertyKind, enrollment_key};
use super::snapshot::{RequestFilter, Selection, Snapshot};

pub use analysis::{ConditionAnalysis, PropertyAnalysis};

pub type Properties = HashMap<String, Value>;

/// Work one request's filters may do, about 0.1 s; past it, the flags left answer `failed` (`timeout`).
pub const MAX_WORK: u64 = 100_000_000;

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
    /// The request's filters did [`MAX_WORK`] before or in this flag.
    Exhausted,
    /// The experience continuity overrides couldn't be read.
    HashKeyOverride,
}

impl EvalError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Database => "database_error",
            Self::DependencyFailed => "dependency_failed",
            Self::Exhausted => "timeout",
            Self::HashKeyOverride => "hash_key_override_error",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Database => "Database connection error during evaluation",
            Self::DependencyFailed => "Flag dependency failed to evaluate",
            Self::Exhausted => "Flag evaluation exceeded the work one request may do",
            Self::HashKeyOverride => "Failed to fetch hash key override for experience continuity",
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
    pub payload: Option<Payload>,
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

#[derive(Debug, Clone, Copy)]
enum PersonState {
    /// Never read: an absent key is unknown, so a filter on it fails closed.
    Pending,
    Skipped,
    Fetched,
}

/// One evaluated flag, by its index in the snapshot.
#[derive(Debug)]
pub struct Evaluated {
    pub index: usize,
    pub result: Result<Match, EvalError>,
}

/// The request's answer, in evaluation order.
#[derive(Debug)]
pub struct Evaluation {
    pub snapshot: Arc<Snapshot>,
    pub flags: Vec<Evaluated>,
    pub errors: bool,
}

impl Evaluation {
    pub fn empty(snapshot: Arc<Snapshot>) -> Self {
        Self {
            snapshot,
            flags: Vec::new(),
            errors: false,
        }
    }

    /// Each evaluated flag with its result, in evaluation order.
    pub fn iter(&self) -> impl Iterator<Item = (&Flag, &Result<Match, EvalError>)> {
        self.flags
            .iter()
            .map(|evaluated| (&self.snapshot.flags()[evaluated.index], &evaluated.result))
    }
}

#[derive(Debug, PartialEq)]
enum Answer {
    Match(Option<String>),
    NoMatch,
}

/// What [`Matcher::continuity`] asks to read: the overrides of these distinct ids' persons, the first's winning.
#[derive(Debug, PartialEq)]
pub struct ContinuityRead {
    pub distinct_ids: Vec<String>,
}

type DerivedValues = HashMap<String, Arc<Derived>>;

/// Evaluates a snapshot for one request: `new`, then the reads it asks for, then `evaluate`. It owns what it
/// reads, so each step may run on a thread of its own.
pub struct Matcher {
    snapshot: Arc<Snapshot>,
    ctx: Context,
    selection: Selection,
    errors: bool,
    group_types: GroupTypes,
    person: PersonState,
    stored_person: Properties,
    stored_groups: RefCell<HashMap<i32, Properties>>,
    /// Group type indexes whose stored group was read, found or not.
    fetched_groups: HashSet<i32>,
    group_overrides: RefCell<HashMap<String, Properties>>,
    prepared: Vec<usize>,
    failed: HashMap<usize, EvalError>,
    results: HashMap<i64, FlagValue>,
    failed_ids: HashSet<i64>,
    merged_person: Properties,
    merged_groups: RefCell<HashMap<i32, Arc<Properties>>>,
    /// Each request value's parsed forms, by group type index (`None`: the person) and key.
    derived: RefCell<HashMap<Option<i32>, DerivedValues>>,
    group_context: bool,
    work: Work,
    /// The flag being evaluated ran out of [`MAX_WORK`].
    cut: Cell<bool>,
}

impl Matcher {
    pub fn new(snapshot: Arc<Snapshot>, ctx: Context, filter: &RequestFilter) -> Self {
        Self::with_work(snapshot, ctx, filter, MAX_WORK)
    }

    /// A matcher whose filters may do `work` units.
    pub fn with_work(
        snapshot: Arc<Snapshot>,
        ctx: Context,
        filter: &RequestFilter,
        work: u64,
    ) -> Self {
        let selection = snapshot.select(filter);
        Self {
            snapshot,
            ctx,
            errors: selection.cycle_errors,
            selection,
            group_types: GroupTypes::Unread,
            person: PersonState::Pending,
            stored_person: Properties::new(),
            stored_groups: RefCell::default(),
            fetched_groups: HashSet::new(),
            group_overrides: RefCell::default(),
            prepared: Vec::new(),
            failed: HashMap::new(),
            results: HashMap::new(),
            failed_ids: HashSet::new(),
            merged_person: Properties::new(),
            merged_groups: RefCell::default(),
            derived: RefCell::default(),
            group_context: false,
            work: Work::new(work),
            cut: Cell::new(false),
        }
    }

    fn selected(&self) -> impl Iterator<Item = usize> + '_ {
        self.selection.stages.iter().flatten().copied()
    }

    fn flag(&self, index: usize) -> &Flag {
        &self.snapshot.flags()[index]
    }

    pub fn context(&self) -> &Context {
        &self.ctx
    }

    /// Work the filters did so far.
    pub fn work_spent(&self) -> u64 {
        self.work.spent()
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
        let ctx = &self.ctx;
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
                self.person = PersonState::Fetched;
                self.stored_person = person;
                let stored_groups = self.stored_groups.get_mut();
                for (index, _) in &asked.groups {
                    let properties = groups.remove(index).unwrap_or_default();
                    stored_groups.insert(*index, properties);
                    self.fetched_groups.insert(*index);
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

    /// The continuity overrides to read: PostHog reads them only when a selected continuity flag's hash matters.
    pub fn continuity(&self) -> Option<ContinuityRead> {
        if self.is_empty() {
            return None;
        }
        let needed = self.selected().any(|index| {
            let flag = self.flag(index);
            flag.has_experience_continuity()
                && (flag.has_hash_dependent_variants() || flag.has_partial_rollout())
        });
        if !needed {
            return None;
        }
        let mut distinct_ids = vec![self.ctx.distinct_id.clone()];
        distinct_ids.extend(self.ctx.anon_distinct_id.clone());
        Some(ContinuityRead { distinct_ids })
    }

    /// The overrides [`Self::continuity`] asked for by flag key, or `Err`: then every continuity flag fails.
    pub fn set_continuity(&mut self, overrides: Result<HashMap<String, String>, ()>) {
        match overrides {
            Ok(overrides) => self.ctx.hash_key_overrides = overrides,
            Err(()) => {
                self.errors = true;
                for index in self.selected().collect::<Vec<_>>() {
                    if self.flag(index).ensure_experience_continuity {
                        self.failed
                            .entry(index)
                            .or_insert(EvalError::HashKeyOverride);
                    }
                }
            }
        }
    }

    /// Evaluates the selected flags stage by stage.
    pub fn evaluate(mut self) -> Evaluation {
        self.run()
    }

    /// Evaluates as [`Self::evaluate`] and explains the flag `key` condition by condition, as PostHog's
    /// `test_evaluation` does; `None` when that flag wasn't evaluated or failed.
    pub fn explain(mut self, key: &str) -> (Evaluation, Option<Vec<ConditionAnalysis>>) {
        let evaluation = self.run();
        let analysis = evaluation
            .iter()
            .find(|(flag, _)| flag.key == key)
            .and_then(|(flag, result)| Some(self.conditions(flag, result.as_ref().ok()?)));
        (evaluation, analysis)
    }

    fn run(&mut self) -> Evaluation {
        let snapshot = Arc::clone(&self.snapshot);
        if self.is_empty() {
            return Evaluation::empty(snapshot);
        }
        self.group_context = self.request_has_group_context();
        self.merged_person = self.merge_person();
        *self.group_overrides.get_mut() = std::mem::take(&mut self.ctx.group_overrides);
        for (index, flag) in snapshot.flags().iter().enumerate() {
            if self.selection.filtered_out[index] {
                self.results.insert(flag.id, FlagValue::Boolean(false));
            }
        }
        self.failed_ids = self
            .failed
            .keys()
            .map(|&index| snapshot.flags()[index].id)
            .collect();
        let stages = std::mem::take(&mut self.selection.stages);
        let mut flags = Vec::new();
        for stage in stages {
            let mut stage_failed = Vec::new();
            for index in stage {
                let flag = &snapshot.flags()[index];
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
                flags.push(Evaluated { index, result });
            }
            self.failed_ids.extend(stage_failed);
        }
        Evaluation {
            snapshot,
            flags,
            errors: self.errors,
        }
    }

    fn get_match(&self, flag: &Flag) -> Result<Match, EvalError> {
        if flag.filters.feature_enrollment == Some(true)
            && let Some(value) = self.merged_person.get(&enrollment_key(&flag.key))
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
        let group_context = self.group_context;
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
                        match self.property_matches(property, aggregation) {
                            Ok(matched) => matched,
                            Err(MatchError::Exhausted) => {
                                self.cut.set(true);
                                return (false, Reason::NoConditionMatch);
                            }
                            Err(_) => false,
                        }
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

    /// One person or group filter against the request's merged values, each value read once per request.
    fn property_matches(
        &self,
        property: &Property,
        aggregation: Option<i32>,
    ) -> Result<bool, MatchError> {
        let scope = property.group_index(aggregation);
        let group;
        let values: &Properties = match scope {
            Some(index) => {
                group = self.group_properties(index);
                &group
            }
            None if property.kind == PropertyKind::Group => return self.match_absent(property),
            None => &self.merged_person,
        };
        let key = lookup_key(property, property.prepared());
        if self.needs_partial_properties(property, aggregation) && !values.contains_key(key) {
            return Err(MatchError::MissingProperty);
        }
        let Some(value) = values.get(key) else {
            return match_actual(property, None, self.ctx.now, &self.work);
        };
        let derived = self.derived(scope, key);
        let actual = Actual {
            value,
            derived: &derived,
        };
        match_actual(property, Some(actual), self.ctx.now, &self.work)
    }

    fn match_absent(&self, property: &Property) -> Result<bool, MatchError> {
        if self.needs_partial_properties(property, None) {
            return Err(MatchError::MissingProperty);
        }
        match_actual(property, None, self.ctx.now, &self.work)
    }

    fn derived(&self, scope: Option<i32>, key: &str) -> Arc<Derived> {
        let mut derived = self.derived.borrow_mut();
        let scope = derived.entry(scope).or_default();
        if let Some(found) = scope.get(key) {
            return Arc::clone(found);
        }
        let created = Arc::new(Derived::default());
        scope.insert(key.to_owned(), Arc::clone(&created));
        created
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
        let ctx = &self.ctx;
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
        if !self.group_context {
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
        !known_absent && !self.fetched_groups.contains(&index)
    }

    /// Stored ∪ overrides (overrides win), with the `$os` mirror and `$initial_*` fill, minus known-absent keys;
    /// both are moved in, not copied.
    fn merge_person(&mut self) -> Properties {
        let fetched = matches!(self.person, PersonState::Fetched);
        let mut merged = if fetched && !self.ctx.only_use_override_person_properties {
            std::mem::take(&mut self.stored_person)
        } else {
            Properties::new()
        };
        merged.extend(std::mem::take(&mut self.ctx.person_overrides));
        let absent = &self.ctx.known_absent.person;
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
        merged
    }

    /// Stored ∪ overrides for one group type (overrides win), minus its known-absent keys; moved in, not copied.
    fn group_properties(&self, index: i32) -> Arc<Properties> {
        if let Some(found) = self.merged_groups.borrow().get(&index) {
            return Arc::clone(found);
        }
        let mut merged = self
            .stored_groups
            .borrow_mut()
            .remove(&index)
            .unwrap_or_default();
        if let Some(name) = self.type_name(index) {
            if let Some(overrides) = self.group_overrides.borrow_mut().remove(name) {
                merged.extend(overrides);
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

mod analysis;
#[cfg(test)]
mod tests;
