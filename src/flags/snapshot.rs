//! A project's flags as `/flags` evaluates them: dependency stages built once per write.
//! The stage arithmetic is ported from PostHog's `rust/feature-flags` (`graph_utils.rs`, `cache_builder.rs`; MIT),
//! see THIRD_PARTY_NOTICES.md.

use std::collections::{HashMap, HashSet};

use super::model::{Filters, Flag};
use super::runtime::{self, Runtime};

/// The prefix of the flags a survey creates for its targeting.
pub const SURVEY_TARGETING_PREFIX: &str = "survey-targeting-";

/// A project's live flags, sorted by id, with their evaluation order.
#[derive(Debug, Default)]
pub struct Snapshot {
    flags: Vec<Flag>,
    /// Indexes into `flags`; a flag comes after every flag it depends on.
    stages: Vec<Vec<usize>>,
    /// Flags that depend on a deleted flag or on a cycle; they answer `missing_dependency`.
    missing: Vec<bool>,
    /// The flags each flag depends on directly.
    dependencies: Vec<Vec<usize>>,
    has_active_flags: bool,
    reads_geoip: bool,
    /// Keys of the active flags with experience continuity on, which a new hash key override covers.
    continuity_keys: Vec<String>,
    weight: usize,
}

/// What one request asks to evaluate.
#[derive(Debug, Default, Clone, Copy)]
pub struct RequestFilter<'a> {
    pub flag_keys: Option<&'a [String]>,
    pub runtime: Option<Runtime>,
    pub evaluation_contexts: Option<&'a [String]>,
    pub only_survey_flags: bool,
}

/// The flags one request evaluates, in order.
#[derive(Debug, Default)]
pub struct Selection {
    pub stages: Vec<Vec<usize>>,
    pub missing: Vec<bool>,
    /// Flags left out of the answer; dependents read them as `false`.
    pub filtered_out: Vec<bool>,
    /// A flag sits on a dependency cycle, so the answer says it had errors.
    pub cycle_errors: bool,
}

impl Snapshot {
    /// Builds the snapshot from the project's flags that are not deleted.
    pub fn build(mut flags: Vec<Flag>) -> Self {
        flags.sort_by_key(|flag| flag.id);
        let has_active_flags = flags.iter().any(|flag| flag.active);
        let reads_geoip = flags.iter().filter(|flag| flag.active).any(|flag| {
            flag.filters
                .groups
                .iter()
                .flat_map(|condition| condition.filters())
                .any(|property| property.key.starts_with("$geoip_"))
        });
        let referenced: HashSet<i64> = flags
            .iter()
            .filter(|flag| flag.active)
            .flat_map(Flag::dependencies)
            .collect();
        flags.retain(|flag| flag.active || referenced.contains(&flag.id));
        for flag in flags.iter_mut().filter(|flag| !flag.active) {
            flag.filters = Filters::default();
        }

        let position: HashMap<i64, usize> = flags
            .iter()
            .enumerate()
            .map(|(index, flag)| (flag.id, index))
            .collect();
        let count = flags.len();
        let mut dependencies = vec![Vec::new(); count];
        let mut dependents = vec![Vec::new(); count];
        let mut missing = vec![false; count];
        for (index, flag) in flags.iter().enumerate() {
            let mut seen = HashSet::new();
            for id in flag.dependencies() {
                match position.get(&id) {
                    Some(&dependency) if seen.insert(dependency) => {
                        dependencies[index].push(dependency);
                        dependents[dependency].push(index);
                    }
                    Some(_) => {}
                    None => missing[index] = true,
                }
            }
        }
        let mut pending: Vec<usize> = (0..count).filter(|&index| missing[index]).collect();
        while let Some(index) = pending.pop() {
            for &dependent in &dependents[index] {
                if !missing[dependent] {
                    missing[dependent] = true;
                    pending.push(dependent);
                }
            }
        }

        let mut waiting: Vec<usize> = dependencies.iter().map(Vec::len).collect();
        let mut stages = Vec::new();
        let mut stage: Vec<usize> = (0..count).filter(|&index| waiting[index] == 0).collect();
        let mut staged = vec![false; count];
        while !stage.is_empty() {
            let mut next = Vec::new();
            for &index in &stage {
                staged[index] = true;
                for &dependent in &dependents[index] {
                    waiting[dependent] -= 1;
                    if waiting[dependent] == 0 {
                        next.push(dependent);
                    }
                }
            }
            next.sort_unstable();
            stages.push(std::mem::replace(&mut stage, next));
        }
        for index in 0..count {
            if !staged[index] {
                missing[index] = true;
            }
        }

        let continuity_keys = flags
            .iter()
            .filter(|flag| flag.active && flag.ensure_experience_continuity)
            .map(|flag| flag.key.clone())
            .collect();
        let usizes = |lists: &[Vec<usize>]| {
            lists
                .iter()
                .map(|list| size_of::<Vec<usize>>() + list.capacity() * size_of::<usize>())
                .sum::<usize>()
        };
        let weight = size_of::<Self>()
            + flags.iter().map(Flag::weight).sum::<usize>()
            + usizes(&stages)
            + usizes(&dependencies)
            + missing.capacity();
        Self {
            flags,
            stages,
            missing,
            dependencies,
            has_active_flags,
            reads_geoip,
            continuity_keys,
            weight,
        }
    }

    /// Bytes it holds.
    pub fn weight(&self) -> usize {
        self.weight
    }

    /// Keys of the active flags with experience continuity on.
    pub fn continuity_keys(&self) -> &[String] {
        &self.continuity_keys
    }

    pub fn flags(&self) -> &[Flag] {
        &self.flags
    }

    /// Whether the project has an active flag (survey flags count): remote config's `hasFeatureFlags`.
    pub fn has_active_flags(&self) -> bool {
        self.has_active_flags
    }

    /// Whether an active flag's filter reads a `$geoip_` key, so `/flags` needs the client's GeoIP properties.
    pub fn reads_geoip(&self) -> bool {
        self.reads_geoip
    }

    /// The flags `filter` evaluates, as PostHog's `PrecomputedDependencyGraph` selects them.
    pub fn select(&self, filter: &RequestFilter) -> Selection {
        let filtered_out: Vec<bool> = self
            .flags
            .iter()
            .map(|flag| {
                !flag.active
                    || (filter.only_survey_flags && !flag.key.starts_with(SURVEY_TARGETING_PREFIX))
                    || runtime::excludes(filter.runtime, flag.evaluation_runtime.as_deref())
                    || excluded_by_contexts(filter.evaluation_contexts, &flag.evaluation_contexts)
            })
            .collect();
        let needed: Option<Vec<bool>> = filter.flag_keys.map(|keys| {
            let mut needed = vec![false; self.flags.len()];
            let wanted: HashSet<&str> = keys.iter().map(String::as_str).collect();
            let mut pending: Vec<usize> = (0..self.flags.len())
                .filter(|&index| wanted.contains(self.flags[index].key.as_str()))
                .collect();
            while let Some(index) = pending.pop() {
                if !std::mem::replace(&mut needed[index], true) {
                    pending.extend(self.dependencies[index].iter().copied());
                }
            }
            needed
        });
        let keep = |index: usize| {
            !filtered_out[index] && needed.as_ref().is_none_or(|needed| needed[index])
        };
        let staged_live = self
            .stages
            .iter()
            .flatten()
            .filter(|&&index| !filtered_out[index])
            .count();
        let filtered_count = filtered_out.iter().filter(|&&out| out).count();
        let cycle_errors = self.flags.len() > filtered_count + staged_live;
        let stages = self
            .stages
            .iter()
            .map(|stage| {
                stage
                    .iter()
                    .copied()
                    .filter(|&index| keep(index))
                    .collect::<Vec<_>>()
            })
            .filter(|stage| !stage.is_empty())
            .collect();
        let missing = (0..self.flags.len())
            .map(|index| self.missing[index] && keep(index))
            .collect();
        Selection {
            stages,
            missing,
            filtered_out,
            cycle_errors,
        }
    }
}

fn excluded_by_contexts(request: Option<&[String]>, flag: &[String]) -> bool {
    match request {
        Some(request) if !request.is_empty() && !flag.is_empty() => {
            !flag.iter().any(|tag| request.contains(tag))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    pub(crate) fn flag(id: i64, key: &str, active: bool, filters: Value) -> Flag {
        Flag {
            id,
            key: key.into(),
            version: 1,
            active,
            filters: Flag::compile(serde_json::from_value(filters).unwrap()),
            ensure_experience_continuity: false,
            evaluation_runtime: None,
            bucketing_identifier: None,
            evaluation_contexts: Vec::new(),
            creation_context: None,
        }
    }

    fn depends_on(ids: &[i64]) -> Value {
        let properties: Vec<Value> = ids
            .iter()
            .map(|id| json!({"key": id.to_string(), "type": "flag", "value": true, "operator": "flag_evaluates_to"}))
            .collect();
        json!({"groups": [{"properties": properties, "rollout_percentage": 100}]})
    }

    fn keys(snapshot: &Snapshot, stages: &[Vec<usize>]) -> Vec<Vec<String>> {
        stages
            .iter()
            .map(|stage| {
                stage
                    .iter()
                    .map(|&index| snapshot.flags[index].key.clone())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn stages_put_a_flag_after_its_dependencies() {
        let snapshot = Snapshot::build(vec![
            flag(3, "c", true, depends_on(&[2])),
            flag(2, "b", true, depends_on(&[1])),
            flag(1, "a", true, json!({"groups": [{}]})),
            flag(4, "d", true, json!({"groups": [{}]})),
        ]);
        let selection = snapshot.select(&RequestFilter::default());
        assert_eq!(
            keys(&snapshot, &selection.stages),
            [vec!["a", "d"], vec!["b"], vec!["c"]]
        );
        assert!(!selection.cycle_errors);
        assert!(selection.missing.iter().all(|missing| !missing));
    }

    #[test]
    fn deleted_and_cyclic_dependencies_are_missing() {
        let snapshot = Snapshot::build(vec![
            flag(1, "gone", true, depends_on(&[99])),
            flag(2, "on-gone", true, depends_on(&[1])),
            flag(3, "x", true, depends_on(&[4])),
            flag(4, "y", true, depends_on(&[3])),
            flag(5, "on-cycle", true, depends_on(&[3])),
            flag(6, "fine", true, json!({"groups": [{}]})),
        ]);
        let selection = snapshot.select(&RequestFilter::default());
        assert_eq!(
            keys(&snapshot, &selection.stages),
            [vec!["gone", "fine"], vec!["on-gone"]]
        );
        assert!(selection.cycle_errors, "x, y and on-cycle are in no stage");
        let missing: Vec<&str> = (0..snapshot.flags.len())
            .filter(|&index| snapshot.missing[index])
            .map(|index| snapshot.flags[index].key.as_str())
            .collect();
        assert_eq!(missing, ["gone", "on-gone", "x", "y", "on-cycle"]);
    }

    #[test]
    fn inactive_flags_stay_only_when_an_active_flag_reads_them() {
        let snapshot = Snapshot::build(vec![
            flag(1, "off-read", false, depends_on(&[2])),
            flag(2, "off-unread", false, json!({"groups": [{}]})),
            flag(3, "reader", true, depends_on(&[1])),
        ]);
        assert_eq!(
            snapshot.flags.len(),
            2,
            "off-unread is dropped; off-read keeps no dependencies"
        );
        let selection = snapshot.select(&RequestFilter::default());
        assert_eq!(keys(&snapshot, &selection.stages), [vec!["reader"]]);
        assert!(selection.filtered_out[0]);
        assert!(snapshot.has_active_flags());
        assert!(!Snapshot::build(vec![flag(1, "off", false, json!({}))]).has_active_flags());
    }

    #[test]
    fn flag_keys_bring_their_dependencies() {
        let snapshot = Snapshot::build(vec![
            flag(1, "a", true, json!({"groups": [{}]})),
            flag(2, "b", true, depends_on(&[1])),
            flag(3, "c", true, json!({"groups": [{}]})),
        ]);
        let wanted = ["b".to_string()];
        let selection = snapshot.select(&RequestFilter {
            flag_keys: Some(&wanted),
            ..RequestFilter::default()
        });
        assert_eq!(keys(&snapshot, &selection.stages), [vec!["a"], vec!["b"]]);
        let none: [String; 0] = [];
        let selection = snapshot.select(&RequestFilter {
            flag_keys: Some(&none),
            ..RequestFilter::default()
        });
        assert!(selection.stages.is_empty());
    }

    #[test]
    fn runtime_contexts_and_survey_filters_leave_flags_out() {
        let mut server = flag(1, "server-only", true, json!({"groups": [{}]}));
        server.evaluation_runtime = Some("server".into());
        let mut tagged = flag(2, "tagged", true, json!({"groups": [{}]}));
        tagged.evaluation_contexts = vec!["web".into()];
        let survey = flag(3, "survey-targeting-abc", true, json!({"groups": [{}]}));
        let snapshot = Snapshot::build(vec![server, tagged, survey]);
        let client = snapshot.select(&RequestFilter {
            runtime: Some(Runtime::Client),
            ..RequestFilter::default()
        });
        assert_eq!(client.filtered_out, [true, false, false]);
        let unknown = snapshot.select(&RequestFilter::default());
        assert_eq!(unknown.filtered_out, [true, false, false]);
        let all = snapshot.select(&RequestFilter {
            runtime: Some(Runtime::All),
            ..RequestFilter::default()
        });
        assert_eq!(all.filtered_out, [false, false, false]);
        let mobile = ["mobile".to_string()];
        let contexts = snapshot.select(&RequestFilter {
            runtime: Some(Runtime::All),
            evaluation_contexts: Some(&mobile),
            ..RequestFilter::default()
        });
        assert_eq!(contexts.filtered_out, [false, true, false]);
        let surveys = snapshot.select(&RequestFilter {
            runtime: Some(Runtime::All),
            only_survey_flags: true,
            ..RequestFilter::default()
        });
        assert_eq!(surveys.filtered_out, [true, true, false]);
    }
}
