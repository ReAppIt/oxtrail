//! Experience continuity: each person's hash key per flag, ported from PostHog's `rust/feature-flags`
//! (`flag_matching_utils.rs`; MIT), see THIRD_PARTY_NOTICES.md. Read by `/flags`; written only by the writer.

use std::collections::{HashMap, HashSet};

use toasty::stmt::{Type, Value as Sql};
use uuid::Uuid;

/// The `$anon_distinct_id` every cookieless visitor shares: never stored, and a stored one is no override.
pub const COOKIELESS_SENTINEL: &str = "$posthog_cookieless";
/// The longest hash key stored, PostHog's column width.
pub const MAX_HASH_KEY_CHARS: usize = 400;
/// Rows per `INSERT`.
const ROWS_PER_STATEMENT: usize = 200;

/// The persons of a request's distinct ids and their stored overrides.
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    /// The person of each distinct id that has one, in the order asked.
    pub persons: Vec<(String, Uuid)>,
    /// `(person, flag key, hash key)`, sentinel rows left out.
    pub rows: Vec<(Uuid, String, String)>,
}

impl Found {
    /// The hash key of each flag; the first distinct id's person wins, as PostHog sorts them.
    pub fn overrides(&self) -> HashMap<String, String> {
        let first = self.persons.first().map(|(_, person)| *person);
        let mut overrides = HashMap::new();
        for (person, key, hash_key) in &self.rows {
            if Some(*person) != first {
                overrides.insert(key.clone(), hash_key.clone());
            }
        }
        for (person, key, hash_key) in &self.rows {
            if Some(*person) == first {
                overrides.insert(key.clone(), hash_key.clone());
            }
        }
        overrides
    }

    /// PostHog's `should_write_hash_key_override`: a person was found and some active continuity flag has no
    /// override on any of them.
    pub fn should_write(&self, continuity_keys: &[String]) -> bool {
        if self.persons.is_empty() {
            return false;
        }
        let existing: HashSet<&str> = self.rows.iter().map(|(_, key, _)| key.as_str()).collect();
        continuity_keys
            .iter()
            .any(|key| !existing.contains(key.as_str()))
    }

    /// The rows [`store`] would add for `hash_key`, added here, so this answer reads what the next will.
    pub fn assume_stored(&mut self, hash_key: &str, flag_keys: &[String]) {
        let stored: HashSet<(Uuid, String)> = self
            .rows
            .iter()
            .map(|(person, key, _)| (*person, key.clone()))
            .collect();
        for person in self.person_ids() {
            for key in flag_keys {
                if !stored.contains(&(person, key.clone())) {
                    self.rows.push((person, key.clone(), hash_key.to_owned()));
                }
            }
        }
    }

    /// The persons found, once each.
    pub fn person_ids(&self) -> Vec<Uuid> {
        let mut ids: Vec<Uuid> = self.persons.iter().map(|(_, person)| *person).collect();
        ids.sort();
        ids.dedup();
        ids
    }
}

/// The persons of `distinct_ids` (already normalised) in `project`, and their overrides.
pub async fn read(
    db: &mut dyn toasty::Executor,
    project: Uuid,
    distinct_ids: &[String],
) -> toasty::Result<Found> {
    let mut found = Found::default();
    for distinct_id in distinct_ids {
        let link = crate::models::PersonDistinctId::filter_by_project_id_and_distinct_id(
            project,
            distinct_id,
        )
        .first()
        .exec(db)
        .await?;
        if let Some(link) = link {
            found.persons.push((distinct_id.clone(), link.person_id));
        }
    }
    for person in found.person_ids() {
        let rows = toasty::sql::query(
            "SELECT feature_flag_key, hash_key FROM flag_hash_key_overrides \
             WHERE project_id = ?1 AND person_id = ?2 AND hash_key <> ?3",
        )
        .column_types([Type::String, Type::String])
        .bind(project.as_bytes().to_vec())
        .bind(person.as_bytes().to_vec())
        .bind(COOKIELESS_SENTINEL.to_owned())
        .exec(db)
        .await?;
        for row in rows {
            if let Sql::Record(record) = row
                && let [Sql::String(key), Sql::String(hash_key)] = &record.fields[..]
            {
                found.rows.push((person, key.clone(), hash_key.clone()));
            }
        }
    }
    Ok(found)
}

/// Gives each of `persons` `hash_key` for every flag of `flag_keys` it has no override for; a stored sentinel
/// is replaced, any other stored key kept.
pub async fn store(
    db: &mut dyn toasty::Executor,
    project: Uuid,
    persons: &[Uuid],
    hash_key: &str,
    flag_keys: &[String],
) -> toasty::Result<()> {
    let pairs: Vec<(Uuid, &String)> = persons
        .iter()
        .flat_map(|person| flag_keys.iter().map(move |key| (*person, key)))
        .collect();
    for chunk in pairs.chunks(ROWS_PER_STATEMENT) {
        let rows: Vec<String> = (0..chunk.len())
            .map(|row| format!("(?1, ?{}, ?{}, ?2)", row * 2 + 4, row * 2 + 5))
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO flag_hash_key_overrides (project_id, person_id, feature_flag_key, hash_key) VALUES {} \
             ON CONFLICT (project_id, person_id, feature_flag_key) DO UPDATE SET hash_key = excluded.hash_key \
             WHERE flag_hash_key_overrides.hash_key = ?3",
            rows.join(", ")
        ))
        .bind(project.as_bytes().to_vec())
        .bind(hash_key.to_owned())
        .bind(COOKIELESS_SENTINEL.to_owned());
        for (person, key) in chunk {
            statement = statement
                .bind(person.as_bytes().to_vec())
                .bind((*key).clone());
        }
        statement.exec(db).await?;
    }
    Ok(())
}

/// Moves `source`'s overrides to `target` when a merge deletes `source`; `target` keeps its own on a clash.
pub async fn merge(
    db: &mut dyn toasty::Executor,
    project: Uuid,
    target: Uuid,
    source: Uuid,
) -> toasty::Result<()> {
    toasty::sql::statement(
        "INSERT INTO flag_hash_key_overrides (project_id, person_id, feature_flag_key, hash_key) \
         SELECT project_id, ?2, feature_flag_key, hash_key FROM flag_hash_key_overrides \
         WHERE project_id = ?1 AND person_id = ?3 ON CONFLICT DO NOTHING",
    )
    .bind(project.as_bytes().to_vec())
    .bind(target.as_bytes().to_vec())
    .bind(source.as_bytes().to_vec())
    .exec(db)
    .await?;
    toasty::sql::statement(
        "DELETE FROM flag_hash_key_overrides WHERE project_id = ?1 AND person_id = ?2",
    )
    .bind(project.as_bytes().to_vec())
    .bind(source.as_bytes().to_vec())
    .exec(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
