//! Adapted from PostHog's `nodejs/src/ingestion` group steps (MIT), see THIRD_PARTY_NOTICES.md. Group types,
//! `$group_<index>` on events and `$groupidentify`'s properties, kept by the writer (docs/compat/groups.md).

pub mod api;

use std::collections::HashMap;

use serde_json::{Map, Value};
use toasty::stmt::{Type, Value as Sql};

use crate::definitions::Sightings;

/// PostHog's `MAX_GROUP_TYPES_PER_TEAM`.
pub const MAX_GROUP_TYPES: i64 = 5;
/// The longest group type and key PostHog's columns hold, in characters.
pub const MAX_TEXT: usize = 400;

/// `$groupidentify` with a `$group_set` neither null nor an object, which PostHog drops (`invalid_group_set`).
pub fn invalid_group_set(event: &str, properties: &Map<String, Value>) -> bool {
    event == "$groupidentify"
        && properties
            .get("$group_set")
            .is_some_and(|set| !set.is_null() && !set.is_object())
}

/// A group key or type as text, as PostHog stores it: numbers in decimal, NUL replaced; `None` for others.
pub fn text(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(text) => text.replace('\0', "\u{FFFD}"),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    Some(text).filter(|text| !text.is_empty())
}

/// Each project's group types as `(index, type)`, read once per batch inside its transaction.
#[derive(Default)]
pub struct Types {
    projects: HashMap<uuid::Uuid, Vec<(i64, String)>>,
}

impl Types {
    /// Forgets a project's types, as after a rolled-back write that may have added one.
    pub fn forget(&mut self, project: uuid::Uuid) {
        self.projects.remove(&project);
    }

    async fn of(
        &mut self,
        executor: &mut dyn toasty::Executor,
        project: uuid::Uuid,
    ) -> toasty::Result<&mut Vec<(i64, String)>> {
        Ok(match self.projects.entry(project) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(read(executor, project).await?)
            }
        })
    }

    /// The type's index; a new type takes the smallest free one while fewer than five are used.
    async fn index(
        &mut self,
        executor: &mut dyn toasty::Executor,
        project: uuid::Uuid,
        group_type: &str,
        create_at_ms: Option<i64>,
    ) -> toasty::Result<Option<i64>> {
        if group_type.chars().count() > MAX_TEXT {
            return Ok(None);
        }
        let types = self.of(executor, project).await?;
        if let Some((index, _)) = types.iter().find(|(_, name)| name == group_type) {
            return Ok(Some(*index));
        }
        let Some(at_ms) = create_at_ms else {
            return Ok(None);
        };
        let Some(index) =
            (0..MAX_GROUP_TYPES).find(|index| types.iter().all(|(used, _)| used != index))
        else {
            return Ok(None);
        };
        toasty::sql::statement(
            "INSERT INTO group_types (project_id, group_type_index, group_type, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(project.as_bytes().to_vec())
        .bind(index)
        .bind(group_type.to_owned())
        .bind(at_ms)
        .exec(executor)
        .await?;
        types.push((index, group_type.to_owned()));
        Ok(Some(index))
    }
}

/// A project's group types as `(index, type)`, by index.
pub async fn read(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
) -> toasty::Result<Vec<(i64, String)>> {
    let rows = toasty::sql::query(
        "SELECT CAST(group_type_index AS INTEGER), CAST(group_type AS TEXT) FROM group_types \
         WHERE project_id = ?1 ORDER BY group_type_index",
    )
    .column_types([Type::I64, Type::String])
    .bind(project.as_bytes().to_vec())
    .exec(executor)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| match row {
            Sql::Record(record) => match record.fields.as_slice() {
                [Sql::I64(index), Sql::String(name)] => Some((*index, name.clone())),
                _ => None,
            },
            _ => None,
        })
        .collect())
}

/// Whether an event may touch groups: `$groupidentify`, or properties naming `$groups`.
pub fn touches(event: &str, properties: &str) -> bool {
    event == "$groupidentify" || properties.contains("\"$groups\"")
}

/// One stored event as the group step reads it.
pub struct Stored<'a> {
    pub project_id: uuid::Uuid,
    pub event: &'a str,
    pub properties: &'a str,
    pub timestamp_ms: i64,
}

/// Writes what an event with person processing does to groups: `$groups` types get their index and the event
/// `$group_<index>`, and `$groupidentify` sets its group's properties. The event's new properties, if changed.
pub async fn apply(
    executor: &mut dyn toasty::Executor,
    types: &mut Types,
    sightings: &mut Sightings,
    stored: &Stored<'_>,
    now_ms: i64,
) -> toasty::Result<Option<String>> {
    let identify = stored.event == "$groupidentify";
    if !identify && !stored.properties.contains("\"$groups\"") {
        return Ok(None);
    }
    let Ok(mut properties) = serde_json::from_str::<Map<String, Value>>(stored.properties) else {
        return Ok(None);
    };
    let mut changed = false;
    if let Some(Value::Object(groups)) = properties.get("$groups").cloned() {
        // serde_json's map is sorted, so several new types in one event take indexes alphabetically.
        for (group_type, key) in &groups {
            let Some(key) = text(key) else { continue };
            let group_type = group_type.replace('\0', "\u{FFFD}");
            let index = types
                .index(
                    executor,
                    stored.project_id,
                    &group_type,
                    Some(stored.timestamp_ms),
                )
                .await?;
            if let Some(index) = index {
                properties.insert(format!("$group_{index}"), Value::String(key));
                changed = true;
            }
        }
    }
    if identify {
        let group_type = properties.get("$group_type").and_then(text);
        let key = properties.get("$group_key").and_then(text);
        let set = match properties.get("$group_set") {
            Some(Value::Object(set)) => Some(set.clone()),
            _ => None,
        };
        if let (Some(group_type), Some(key)) = (group_type, key)
            && key.chars().count() <= MAX_TEXT
        {
            let create = set.is_some().then_some(stored.timestamp_ms);
            if let Some(index) = types
                .index(executor, stored.project_id, &group_type, create)
                .await?
            {
                let set = set.unwrap_or_default();
                let at_ms = stored.timestamp_ms.min(now_ms);
                upsert(executor, stored.project_id, index, &key, &set, at_ms).await?;
                sightings.group(stored.project_id, index, &set);
            }
        }
    }
    Ok(changed.then(|| Value::Object(properties).to_string()))
}

/// Creates the group with `set`, or sets on it each property absent or different, as PostHog's `$groupidentify`.
pub async fn upsert(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    index: i64,
    key: &str,
    set: &Map<String, Value>,
    at_ms: i64,
) -> toasty::Result<()> {
    match find(executor, project, index, key).await? {
        None => {
            toasty::sql::statement(
                "INSERT INTO \"groups\" (project_id, group_type_index, group_key, properties, created_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(project.as_bytes().to_vec())
            .bind(index)
            .bind(key.to_owned())
            .bind(Value::Object(set.clone()).to_string())
            .bind(at_ms)
            .exec(executor)
            .await?;
        }
        Some(group) => {
            let mut properties = group.properties.clone();
            for (name, value) in set {
                if properties.get(name) != Some(value) {
                    properties.insert(name.clone(), value.clone());
                }
            }
            if properties != group.properties || at_ms < group.created_at_ms {
                save(
                    executor,
                    project,
                    index,
                    key,
                    &properties,
                    at_ms.min(group.created_at_ms),
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// A stored group.
#[derive(Debug, Clone)]
pub struct Group {
    pub index: i64,
    pub key: String,
    pub properties: Map<String, Value>,
    pub created_at_ms: i64,
}

impl Group {
    /// PostHog's `Group` serializer.
    pub fn json(&self) -> Value {
        serde_json::json!({
            "group_type_index": self.index,
            "group_key": self.key,
            "group_properties": self.properties,
            "created_at": crate::api::rows::iso(self.created_at_ms),
        })
    }
}

/// The group of a type and key, if stored.
pub async fn find(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    index: i64,
    key: &str,
) -> toasty::Result<Option<Group>> {
    let rows = toasty::sql::query(
        "SELECT CAST(properties AS TEXT), CAST(created_at_ms AS INTEGER) FROM \"groups\" \
         WHERE project_id = ?1 AND group_type_index = ?2 AND group_key = ?3",
    )
    .column_types([Type::String, Type::I64])
    .bind(project.as_bytes().to_vec())
    .bind(index)
    .bind(key.to_owned())
    .exec(executor)
    .await?;
    Ok(rows.into_iter().find_map(|row| match row {
        Sql::Record(record) => match record.fields.as_slice() {
            [Sql::String(properties), Sql::I64(created_at_ms)] => Some(Group {
                index,
                key: key.to_owned(),
                properties: serde_json::from_str(properties).unwrap_or_default(),
                created_at_ms: *created_at_ms,
            }),
            _ => None,
        },
        _ => None,
    }))
}

/// Replaces a stored group's properties and creation time.
pub async fn save(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    index: i64,
    key: &str,
    properties: &Map<String, Value>,
    created_at_ms: i64,
) -> toasty::Result<()> {
    toasty::sql::statement(
        "UPDATE \"groups\" SET properties = ?1, created_at_ms = ?2 \
         WHERE project_id = ?3 AND group_type_index = ?4 AND group_key = ?5",
    )
    .bind(Value::Object(properties.clone()).to_string())
    .bind(created_at_ms)
    .bind(project.as_bytes().to_vec())
    .bind(index)
    .bind(key.to_owned())
    .exec(executor)
    .await?;
    Ok(())
}
