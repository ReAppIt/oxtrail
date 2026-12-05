//! The body server SDKs poll for local evaluation (`/flags/definitions`, docs/compat/flags.md §4.1), built once per
//! snapshot generation. The dependency chains are ported from PostHog's
//! `products/feature_flags/backend/local_evaluation.py` (MIT), see THIRD_PARTY_NOTICES.md.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::body::Bytes;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::store::{self, SURVEYS};
use crate::models::FeatureFlag;

/// Bodies kept at once.
const MAX_CACHED_PROJECTS: usize = 1_024;
/// Bytes the kept bodies hold together; a larger body is built for each request that needs it.
pub const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;

/// A project's body and its etag, [`etag`] of the body, so the group types are covered too.
pub struct Definitions {
    pub bytes: Bytes,
    pub etag: String,
}

/// PostHog's hypercache etag: the first 16 hex digits of the body's SHA-256.
pub fn etag(body: &[u8]) -> String {
    Sha256::digest(body)[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The body from the project's flags that are not deleted: survey flags left out, ordered by key, flag
/// dependencies named by key with their `dependency_chain`, and the project's group types.
pub fn build(flags: &[FeatureFlag], team_id: i64, group_types: &[(i64, String)]) -> Definitions {
    let mut eligible: Vec<&FeatureFlag> = flags
        .iter()
        .filter(|flag| !flag.deleted && flag.creation_context.as_deref() != Some(SURVEYS))
        .collect();
    eligible.sort_by(|a, b| a.key.cmp(&b.key));
    let id_to_key: HashMap<String, String> = eligible
        .iter()
        .map(|flag| (flag.id.to_string(), flag.key.clone()))
        .collect();
    let mut serialized: Vec<Map<String, Value>> = eligible
        .iter()
        .map(|flag| {
            let mut fields = store::minimal_json(flag, team_id);
            fields.insert("has_experiment".into(), json!(false));
            fields
        })
        .collect();
    transform_dependencies(&mut serialized, &id_to_key);
    let mapping: Map<String, Value> = group_types
        .iter()
        .map(|(index, name)| (index.to_string(), json!(name)))
        .collect();
    let body = json!({
        "flags": serialized,
        "group_type_mapping": mapping,
        "cohorts": {},
        "minimal_flag_called_events": false,
        "property_matching_version": 1,
        "null_counts_as_not_set": false,
    });
    let bytes = serde_json::to_vec(&body).unwrap_or_default();
    Definitions {
        etag: etag(&bytes),
        bytes: Bytes::from(bytes),
    }
}

/// `flag_dependency_properties`: the `type: "flag"` properties of each condition.
fn dependency_properties(fields: &mut Map<String, Value>) -> Vec<&mut Map<String, Value>> {
    let Some(Value::Object(filters)) = fields.get_mut("filters") else {
        return Vec::new();
    };
    let Some(Value::Array(groups)) = filters.get_mut("groups") else {
        return Vec::new();
    };
    groups
        .iter_mut()
        .filter_map(|group| match group.get_mut("properties") {
            Some(Value::Array(properties)) => Some(properties),
            _ => None,
        })
        .flatten()
        .filter_map(Value::as_object_mut)
        .filter(|property| property.get("type").and_then(Value::as_str) == Some("flag"))
        .collect()
}

/// Python's `str()` of a property's `key`.
fn reference(property: &Map<String, Value>) -> String {
    match property.get("key") {
        None => String::new(),
        Some(Value::String(key)) => key.clone(),
        Some(other) => other.to_string(),
    }
}

/// `_transform_flag_property_dependencies`: flag ids rewritten to keys, then each property's evaluation chain.
fn transform_dependencies(flags: &mut [Map<String, Value>], id_to_key: &HashMap<String, String>) {
    let mut targets: HashSet<String> = HashSet::new();
    let mut graph: HashMap<String, Vec<String>> = HashMap::new();
    for fields in flags.iter_mut() {
        let key = fields
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut dependencies = Vec::new();
        for property in dependency_properties(fields) {
            let reference = reference(property);
            let target = id_to_key.get(&reference).cloned().unwrap_or(reference);
            property.insert("key".into(), json!(target));
            targets.insert(target.clone());
            dependencies.push(target);
        }
        graph.insert(key, dependencies);
    }
    if targets.is_empty() {
        return;
    }
    let mut chains = Chains {
        graph: &graph,
        memo: HashMap::new(),
    };
    for fields in flags.iter_mut() {
        for property in dependency_properties(fields) {
            let target = reference(property);
            property.insert("dependency_chain".into(), json!(chains.chain(&target)));
        }
    }
}

/// `_DependencyChainBuilder`: a dependency's evaluation order, empty for a self-dependency, a cycle or a flag the
/// body doesn't hold.
struct Chains<'a> {
    graph: &'a HashMap<String, Vec<String>>,
    memo: HashMap<String, Vec<String>>,
}

impl Chains<'_> {
    fn chain(&mut self, key: &str) -> Vec<String> {
        if let Some(chain) = self.memo.get(key) {
            return chain.clone();
        }
        let depends_on_itself = self
            .graph
            .get(key)
            .is_some_and(|dependencies| dependencies.iter().any(|dependency| dependency == key));
        let chain = if depends_on_itself {
            Vec::new()
        } else {
            self.order(key).unwrap_or_default()
        };
        self.memo.insert(key.to_owned(), chain.clone());
        chain
    }

    /// `_dfs`, iterative as PostHog's: `None` for a cycle or a missing flag.
    fn order(&self, root: &str) -> Option<Vec<String>> {
        let mut visited: HashSet<&str> = HashSet::new();
        let mut entered: HashSet<&str> = HashSet::new();
        let mut chain = Vec::new();
        let mut pending: Vec<(&str, bool)> = vec![(root, false)];
        while let Some((key, leaving)) = pending.pop() {
            if leaving {
                entered.remove(key);
                visited.insert(key);
                chain.push(key.to_owned());
                continue;
            }
            if entered.contains(key) {
                return None;
            }
            if visited.contains(key) {
                continue;
            }
            let dependencies = self.graph.get(key)?;
            entered.insert(key);
            pending.push((key, true));
            for dependency in dependencies.iter().rev() {
                if dependency == key {
                    continue;
                }
                if !self.graph.contains_key(dependency) {
                    return None;
                }
                pending.push((dependency, false));
            }
        }
        Some(chain)
    }
}

/// The bodies of the projects that asked lately, each for the generation and group types it was built from.
#[derive(Default)]
pub(super) struct Cache {
    entries: HashMap<Uuid, Entry>,
    bytes: usize,
    tick: u64,
    pub(super) loading: HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>,
}

struct Entry {
    generation: u64,
    group_types: Vec<(i64, String)>,
    body: Arc<Definitions>,
    used: u64,
}

impl Cache {
    pub(super) fn hit(
        &mut self,
        project: Uuid,
        generation: u64,
        group_types: &[(i64, String)],
    ) -> Option<Arc<Definitions>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(&project)?;
        if entry.generation != generation || entry.group_types != group_types {
            return None;
        }
        entry.used = tick;
        Some(entry.body.clone())
    }

    pub(super) fn insert(
        &mut self,
        project: Uuid,
        generation: u64,
        group_types: Vec<(i64, String)>,
        body: Arc<Definitions>,
    ) {
        if let Some(old) = self.entries.remove(&project) {
            self.bytes -= old.body.bytes.len();
        }
        let bytes = body.bytes.len();
        if bytes > MAX_CACHED_BYTES {
            return;
        }
        while self.entries.len() >= MAX_CACHED_PROJECTS || self.bytes + bytes > MAX_CACHED_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(project, _)| *project)
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= old.body.bytes.len();
            }
        }
        self.tick += 1;
        self.bytes += bytes;
        self.entries.insert(
            project,
            Entry {
                generation,
                group_types,
                body,
                used: self.tick,
            },
        );
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests;
