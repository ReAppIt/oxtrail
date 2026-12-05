//! Feature flags as stored, every write to them, and the per-project [`Snapshot`] `/flags` evaluates.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use toasty::stmt::{Type, Value as Sql};
use uuid::Uuid;

use super::gate::{self, Gate};
use super::local::{self, Definitions};
use super::model::{Filters, Flag};
use super::snapshot::Snapshot;
use super::validate::{self, Invalid, Known, Rules};
use crate::clock::now_ms;
use crate::models::FeatureFlag;

/// `creation_context` of a survey's targeting flag: evaluated, never listed.
pub const SURVEYS: &str = "surveys";
/// Snapshots kept at once.
const MAX_CACHED_PROJECTS: usize = 1_024;
/// Bytes the cached snapshots hold together ([`Snapshot::weight`]).
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;

/// Why a flag write was refused.
#[derive(Debug)]
pub enum Error {
    Invalid(Invalid),
    NotFound,
    Database(toasty::Error),
}

impl From<Invalid> for Error {
    fn from(invalid: Invalid) -> Self {
        Self::Invalid(invalid)
    }
}

impl From<toasty::Error> for Error {
    fn from(error: toasty::Error) -> Self {
        Self::Database(error)
    }
}

/// A flag to create. Surveys set `key`, `name`, `filters`, `active` and `creation_context`.
#[derive(Debug, Clone)]
pub struct NewFlag {
    pub key: String,
    pub name: String,
    pub filters: Value,
    pub active: bool,
    pub creation_context: Option<String>,
    pub ensure_experience_continuity: bool,
    pub is_remote_configuration: bool,
    pub evaluation_runtime: String,
    pub bucketing_identifier: String,
    pub tags: Vec<String>,
    pub evaluation_contexts: Vec<String>,
    pub created_by: Option<Uuid>,
}

impl Default for NewFlag {
    fn default() -> Self {
        Self {
            key: String::new(),
            name: String::new(),
            filters: Value::Object(Map::new()),
            active: true,
            creation_context: None,
            ensure_experience_continuity: false,
            is_remote_configuration: false,
            evaluation_runtime: "all".to_owned(),
            bucketing_identifier: "distinct_id".to_owned(),
            tags: Vec::new(),
            evaluation_contexts: Vec::new(),
            created_by: None,
        }
    }
}

/// The fields a write changes; `None` leaves one as it is.
#[derive(Debug, Clone, Default)]
pub struct Change {
    pub key: Option<String>,
    pub name: Option<String>,
    pub filters: Option<Value>,
    pub active: Option<bool>,
    pub archived: Option<bool>,
    pub deleted: Option<bool>,
    pub ensure_experience_continuity: Option<bool>,
    pub is_remote_configuration: Option<bool>,
    pub evaluation_runtime: Option<String>,
    pub bucketing_identifier: Option<String>,
    pub tags: Option<Vec<String>>,
    pub evaluation_contexts: Option<Vec<String>>,
    pub modified_by: Option<Uuid>,
}

const COLUMNS: &str = "id, key, name, CAST(filters AS TEXT), active, archived, version, \
     ensure_experience_continuity, is_remote_configuration, evaluation_runtime, bucketing_identifier, tags, \
     evaluation_contexts, COALESCE(creation_context, ''), creation_context IS NOT NULL, \
     COALESCE(created_by, X''), COALESCE(last_modified_by, X''), created_at_ms, updated_at_ms, COALESCE(weight, -1)";
const TYPES: [Type; 20] = [
    Type::I64,
    Type::String,
    Type::String,
    Type::String,
    Type::Bool,
    Type::Bool,
    Type::I64,
    Type::Bool,
    Type::Bool,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::Bool,
    Type::Bytes,
    Type::Bytes,
    Type::I64,
    Type::I64,
    Type::I64,
];

fn row(project: Uuid, deleted: bool, fields: &[Sql]) -> Option<FeatureFlag> {
    let user = |bytes: &[u8]| Uuid::from_slice(bytes).ok();
    match fields {
        [
            Sql::I64(id),
            Sql::String(key),
            Sql::String(name),
            Sql::String(filters),
            Sql::Bool(active),
            Sql::Bool(archived),
            Sql::I64(version),
            Sql::Bool(ensure_experience_continuity),
            Sql::Bool(is_remote_configuration),
            Sql::String(evaluation_runtime),
            Sql::String(bucketing_identifier),
            Sql::String(tags),
            Sql::String(evaluation_contexts),
            Sql::String(creation_context),
            Sql::Bool(has_creation_context),
            Sql::Bytes(created_by),
            Sql::Bytes(last_modified_by),
            Sql::I64(created_at_ms),
            Sql::I64(updated_at_ms),
            Sql::I64(weight),
        ] => Some(FeatureFlag {
            id: *id,
            project_id: project,
            key: key.clone(),
            name: name.clone(),
            filters: filters.clone(),
            active: *active,
            deleted,
            archived: *archived,
            version: *version,
            ensure_experience_continuity: *ensure_experience_continuity,
            is_remote_configuration: *is_remote_configuration,
            evaluation_runtime: evaluation_runtime.clone(),
            bucketing_identifier: bucketing_identifier.clone(),
            tags: tags.clone(),
            evaluation_contexts: evaluation_contexts.clone(),
            creation_context: has_creation_context.then(|| creation_context.clone()),
            created_by: user(created_by),
            last_modified_by: user(last_modified_by),
            created_at_ms: *created_at_ms,
            updated_at_ms: *updated_at_ms,
            weight: (*weight >= 0).then_some(*weight),
        }),
        _ => None,
    }
}

/// The project's flags that are not deleted, by id.
pub async fn live(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
) -> toasty::Result<Vec<FeatureFlag>> {
    of_project(executor, project, false).await
}

/// The project's soft-deleted flags, by id.
pub async fn deleted(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
) -> toasty::Result<Vec<FeatureFlag>> {
    of_project(executor, project, true).await
}

async fn of_project(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    deleted: bool,
) -> toasty::Result<Vec<FeatureFlag>> {
    let rows = toasty::sql::query(format!(
        "SELECT {COLUMNS} FROM feature_flags WHERE project_id = ?1 AND deleted = ?2 ORDER BY id"
    ))
    .column_types(TYPES)
    .bind(project.as_bytes().to_vec())
    .bind(i64::from(deleted))
    .exec(executor)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row_value| match row_value {
            Sql::Record(record) => row(project, deleted, &record.fields),
            _ => None,
        })
        .collect())
}

/// A flag of the project by id, deleted or not.
pub async fn find(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    id: i64,
) -> toasty::Result<Option<FeatureFlag>> {
    Ok(FeatureFlag::filter_by_id(id)
        .first()
        .exec(executor)
        .await?
        .filter(|flag| flag.project_id == project))
}

/// A live (not deleted) flag of the project by id.
pub async fn get(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    id: i64,
) -> toasty::Result<Option<FeatureFlag>> {
    Ok(find(executor, project, id)
        .await?
        .filter(|flag| !flag.deleted))
}

/// A flag's `filters` as a JSON object.
pub fn filters(flag: &FeatureFlag) -> Map<String, Value> {
    match serde_json::from_str(&flag.filters) {
        Ok(Value::Object(filters)) => filters,
        _ => Map::new(),
    }
}

/// PostHog's `MinimalFeatureFlagSerializer`, with `team_id` the project's number.
pub fn minimal_json(flag: &FeatureFlag, team_id: i64) -> Map<String, Value> {
    let fields = serde_json::json!({
        "id": flag.id,
        "team_id": team_id,
        "name": flag.name,
        "key": flag.key,
        "filters": filters(flag),
        "deleted": flag.deleted,
        "active": flag.active,
        "ensure_experience_continuity": flag.ensure_experience_continuity,
        "version": flag.version,
        "evaluation_runtime": flag.evaluation_runtime,
        "bucketing_identifier": flag.bucketing_identifier,
        "evaluation_contexts": evaluation_contexts(flag),
    });
    match fields {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

/// The keys of a flag's variants, in order.
pub fn variant_keys(flag: &FeatureFlag) -> Vec<String> {
    validate::variant_keys(&filters(flag))
        .map(str::to_owned)
        .collect()
}

pub fn tags(flag: &FeatureFlag) -> Vec<String> {
    serde_json::from_str(&flag.tags).unwrap_or_default()
}

pub fn evaluation_contexts(flag: &FeatureFlag) -> Vec<String> {
    serde_json::from_str(&flag.evaluation_contexts).unwrap_or_default()
}

/// The other live flags of a write's project, as dependency checks see them.
fn known(flags: &[FeatureFlag], except: Option<i64>) -> HashMap<i64, Known> {
    flags
        .iter()
        .filter(|flag| Some(flag.id) != except)
        .map(|flag| {
            let known = Known {
                key: flag.key.clone(),
                active: flag.active,
                dependencies: validate::dependency_ids(&filters(flag)),
            };
            (flag.id, known)
        })
        .collect()
}

/// Active flags of `flags` that depend on `id`, by key.
pub fn dependents(flags: &[FeatureFlag], id: i64) -> Vec<&FeatureFlag> {
    let mut found: Vec<&FeatureFlag> = flags
        .iter()
        .filter(|flag| flag.active && flag.id != id)
        .filter(|flag| validate::dependency_ids(&filters(flag)).contains(&id))
        .collect();
    found.sort_by(|a, b| a.key.cmp(&b.key));
    found
}

/// PostHog's list of flags in a refusal: five by key and id, then how many more.
fn named(flags: &[&FeatureFlag]) -> String {
    let mut names: Vec<String> = flags
        .iter()
        .take(5)
        .map(|flag| format!("{} (ID: {})", flag.key, flag.id))
        .collect();
    if flags.len() > 5 {
        names.push(format!("and {} more", flags.len() - 5));
    }
    names.join(", ")
}

fn refused_with_dependents(flags: &[FeatureFlag], id: i64, action: &str) -> Result<(), Invalid> {
    let dependents = dependents(flags, id);
    if dependents.is_empty() {
        return Ok(());
    }
    Err(Invalid::new(
        None,
        "invalid",
        format!(
            "Cannot {action} this feature flag because other flags depend on it: {}. Please update or disable the \
             dependent flags first.",
            named(&dependents)
        ),
    ))
}

/// The bytes a stored flag holds once compiled: its stored weight, else worked out now.
fn weight_of(flag: &FeatureFlag) -> usize {
    match flag.weight {
        Some(weight) => usize::try_from(weight).unwrap_or(usize::MAX),
        None => compiled(flag).map_or(0, |compiled| compiled.weight()),
    }
}

fn within_project(
    flags: &[FeatureFlag],
    except: Option<i64>,
    adding: usize,
    weight: usize,
) -> Result<(), Invalid> {
    let others: Vec<&FeatureFlag> = flags
        .iter()
        .filter(|flag| Some(flag.id) != except)
        .collect();
    let count = others.len() + adding;
    if count > validate::MAX_FLAGS {
        return Err(Invalid::new(
            None,
            "invalid",
            format!(
                "Maximum of {},{:03} feature flags allowed per team. This project would have {count}. Please delete \
                 unused flags.",
                validate::MAX_FLAGS / 1_000,
                validate::MAX_FLAGS % 1_000
            ),
        ));
    }
    let total = others
        .iter()
        .map(|flag| weight_of(flag))
        .fold(weight, usize::saturating_add);
    if total > validate::MAX_PROJECT_WEIGHT {
        return Err(Invalid::new(
            Some("filters"),
            "invalid_input",
            format!(
                "The project's flags would hold {total} bytes once compiled; a project can hold at most {}.",
                validate::MAX_PROJECT_WEIGHT
            ),
        ));
    }
    Ok(())
}

fn choice(attr: &str, value: &str, choices: &[&str]) -> Result<(), Invalid> {
    if choices.contains(&value) {
        return Ok(());
    }
    Err(Invalid::new(
        Some(attr),
        "invalid_choice",
        format!("\"{value}\" is not a valid choice."),
    ))
}

fn runtime_and_bucketing(runtime: &str, bucketing: &str, continuity: bool) -> Result<(), Invalid> {
    choice("evaluation_runtime", runtime, &["server", "client", "all"])?;
    choice(
        "bucketing_identifier",
        bucketing,
        &["distinct_id", "device_id"],
    )?;
    if bucketing == "device_id" && continuity {
        return Err(Invalid::new(
            None,
            "invalid",
            "Cannot enable 'persist across authentication steps' when using device ID bucketing. These features are \
             incompatible.",
        ));
    }
    Ok(())
}

/// Frees `key` for a live flag: a deleted flag holding it is renamed `<key>:deleted:<id>`, as PostHog does.
async fn free_key(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    key: &str,
    except: i64,
) -> Result<(), Error> {
    let holders = FeatureFlag::filter_by_project_id_and_key(project, key)
        .exec(executor)
        .await?;
    for mut holder in holders {
        if holder.id == except {
            continue;
        }
        if !holder.deleted {
            return Err(Invalid::new(
                Some("key"),
                "unique",
                "There is already a feature flag with this key.",
            )
            .into());
        }
        let renamed = format!("{}:deleted:{}", holder.key, holder.id);
        toasty::update!(holder { key: renamed })
            .exec(executor)
            .await?;
    }
    Ok(())
}

/// Creates a flag in the caller's transaction, checked as [`Rules`] says; call [`Snapshots::forget`] after commit.
pub async fn create(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    new: NewFlag,
    rules: Rules,
) -> Result<FeatureFlag, Error> {
    validate::key(&new.key)?;
    validate::name(&new.name)?;
    runtime_and_bucketing(
        &new.evaluation_runtime,
        &new.bucketing_identifier,
        new.ensure_experience_continuity,
    )?;
    let flags = live(executor, project).await?;
    if flags.iter().any(|flag| flag.key == new.key) {
        return Err(Invalid::new(
            Some("key"),
            "unique",
            "There is already a feature flag with this key.",
        )
        .into());
    }
    let others = known(&flags, None);
    let write = validate::Write {
        id: None,
        key: &new.key,
        stored: None,
        others: &others,
        rules,
    };
    let filters = Value::Object(validate::filters(&new.filters, &write)?).to_string();
    let now = now_ms();
    let mut draft = FeatureFlag {
        id: 0,
        project_id: project,
        key: new.key,
        name: new.name,
        filters,
        active: new.active,
        deleted: false,
        archived: false,
        version: 1,
        ensure_experience_continuity: new.ensure_experience_continuity,
        is_remote_configuration: new.is_remote_configuration,
        evaluation_runtime: new.evaluation_runtime,
        bucketing_identifier: new.bucketing_identifier,
        tags: Value::from(new.tags).to_string(),
        evaluation_contexts: Value::from(new.evaluation_contexts).to_string(),
        creation_context: new.creation_context,
        created_by: new.created_by,
        last_modified_by: new.created_by,
        created_at_ms: now,
        updated_at_ms: now,
        weight: None,
    };
    let weight = weight_of(&draft);
    draft.weight = Some(i64::try_from(weight).unwrap_or(i64::MAX));
    within_project(&flags, None, 1, weight)?;
    free_key(executor, project, &draft.key, i64::MIN).await?;
    let new = draft;
    let created = toasty::create!(FeatureFlag {
        project_id: project,
        key: new.key,
        name: new.name,
        filters: new.filters,
        active: new.active,
        deleted: false,
        archived: false,
        version: 1,
        ensure_experience_continuity: new.ensure_experience_continuity,
        is_remote_configuration: new.is_remote_configuration,
        evaluation_runtime: new.evaluation_runtime,
        bucketing_identifier: new.bucketing_identifier,
        tags: new.tags,
        evaluation_contexts: new.evaluation_contexts,
        creation_context: new.creation_context,
        created_by: new.created_by,
        last_modified_by: new.last_modified_by,
        created_at_ms: now,
        updated_at_ms: now,
        weight: new.weight,
    })
    .exec(executor)
    .await?;
    Ok(created)
}

/// Applies `change` to `flag`, read in the same transaction, and bumps its version; call
/// [`Snapshots::forget`] after commit.
pub async fn update(
    executor: &mut dyn toasty::Executor,
    mut flag: FeatureFlag,
    change: Change,
    rules: Rules,
) -> Result<FeatureFlag, Error> {
    let project = flag.project_id;
    let flags = live(executor, project).await?;
    let deleted = change.deleted.unwrap_or(flag.deleted);
    let active = change.active.unwrap_or(flag.active);
    let archived = change.archived.unwrap_or(flag.archived);
    let mut key = change.key.clone().unwrap_or_else(|| flag.key.clone());
    if change.key.is_some() {
        validate::key(&key)?;
    }
    if let Some(name) = &change.name {
        validate::name(name)?;
    }
    if deleted && !flag.deleted {
        refused_with_dependents(&flags, flag.id, "delete")?;
    }
    if !deleted && flag.deleted && change.key.is_none() {
        let suffix = format!(":deleted:{}", flag.id);
        let original = flag
            .key
            .strip_suffix(&suffix)
            .unwrap_or(&flag.key)
            .to_owned();
        key = original.clone();
        let mut counter = 2;
        while FeatureFlag::filter_by_project_id_and_key(project, &key)
            .exec(executor)
            .await?
            .iter()
            .any(|holder| holder.id != flag.id)
        {
            key = format!("{original}-{counter}");
            counter += 1;
        }
    }
    if !active && flag.active && !deleted {
        refused_with_dependents(&flags, flag.id, "disable")?;
    }
    if active && (!flag.active || flag.deleted) && !deleted {
        let disabled = disabled_dependencies(&flags, &filters(&flag), change.filters.as_ref());
        if !disabled.is_empty() {
            return Err(Invalid::new(
                None,
                "invalid",
                format!(
                    "Cannot enable this feature flag because it depends on disabled flags: {}. Please enable the \
                     dependency flags first.",
                    named(&disabled.iter().collect::<Vec<_>>())
                ),
            )
            .into());
        }
    }
    if archived && active {
        let detail = if change.archived == Some(true) {
            "Cannot archive an enabled feature flag. Disable it first, or send active: false in the same request."
        } else {
            "Cannot enable an archived feature flag. Unarchive it first."
        };
        return Err(Invalid::new(None, "invalid", detail).into());
    }
    let runtime = change
        .evaluation_runtime
        .clone()
        .unwrap_or_else(|| flag.evaluation_runtime.clone());
    let bucketing = change
        .bucketing_identifier
        .clone()
        .unwrap_or_else(|| flag.bucketing_identifier.clone());
    let continuity = change
        .ensure_experience_continuity
        .unwrap_or(flag.ensure_experience_continuity);
    runtime_and_bucketing(&runtime, &bucketing, continuity)?;
    if !deleted
        && key != flag.key
        && flags
            .iter()
            .any(|other| other.key == key && other.id != flag.id)
    {
        return Err(Invalid::new(
            Some("key"),
            "unique",
            "There is already a feature flag with this key.",
        )
        .into());
    }
    let stored = filters(&flag);
    let new_filters = match &change.filters {
        Some(raw) => {
            let others = known(&flags, Some(flag.id));
            let write = validate::Write {
                id: Some(flag.id),
                key: &key,
                stored: Some(&stored),
                others: &others,
                rules,
            };
            Value::Object(validate::filters(raw, &write)?).to_string()
        }
        None => flag.filters.clone(),
    };
    let tags = change
        .tags
        .map_or(flag.tags.clone(), |tags| Value::from(tags).to_string());
    let contexts = change
        .evaluation_contexts
        .map_or(flag.evaluation_contexts.clone(), |contexts| {
            Value::from(contexts).to_string()
        });
    let draft = FeatureFlag {
        key: key.clone(),
        filters: new_filters.clone(),
        active,
        ensure_experience_continuity: continuity,
        evaluation_runtime: runtime.clone(),
        bucketing_identifier: bucketing.clone(),
        evaluation_contexts: contexts.clone(),
        weight: None,
        ..flag.clone()
    };
    let weight = weight_of(&draft);
    if !deleted {
        within_project(&flags, Some(flag.id), 1, weight)?;
    }
    if !deleted && key != flag.key {
        free_key(executor, project, &key, flag.id).await?;
    }
    toasty::update!(flag {
        key: key,
        name: change.name.unwrap_or_else(|| flag.name.clone()),
        filters: new_filters,
        active: active,
        deleted: deleted,
        archived: archived,
        version: flag.version + 1,
        ensure_experience_continuity: continuity,
        is_remote_configuration: change
            .is_remote_configuration
            .unwrap_or(flag.is_remote_configuration),
        evaluation_runtime: runtime,
        bucketing_identifier: bucketing,
        tags: tags,
        evaluation_contexts: contexts,
        last_modified_by: change.modified_by.or(flag.last_modified_by),
        updated_at_ms: now_ms(),
        weight: Some(i64::try_from(weight).unwrap_or(i64::MAX)),
    })
    .exec(executor)
    .await?;
    Ok(flag)
}

/// What [`delete_many`] did with one flag.
pub enum Deletion {
    Deleted(FeatureFlag),
    /// Not deleted: these active flags, staying, depend on it.
    Depended(FeatureFlag, Vec<FeatureFlag>),
}

/// Soft-deletes the live flags of `ids` in the caller's transaction, except those a staying active flag depends on.
pub async fn delete_many(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    ids: &[i64],
    modified_by: Option<Uuid>,
) -> Result<Vec<Deletion>, Error> {
    let flags = live(executor, project).await?;
    let dependencies: HashMap<i64, Vec<i64>> = flags
        .iter()
        .filter(|flag| flag.active)
        .map(|flag| (flag.id, validate::dependency_ids(&filters(flag))))
        .collect();
    let mut going: HashSet<i64> = flags
        .iter()
        .map(|flag| flag.id)
        .filter(|id| ids.contains(id))
        .collect();
    let mut kept: HashMap<i64, Vec<FeatureFlag>> = HashMap::new();
    loop {
        let blocked: Vec<(i64, Vec<FeatureFlag>)> = going
            .iter()
            .filter_map(|id| {
                let mut staying: Vec<FeatureFlag> = flags
                    .iter()
                    .filter(|flag| !going.contains(&flag.id))
                    .filter(|flag| {
                        dependencies
                            .get(&flag.id)
                            .is_some_and(|ids| ids.contains(id))
                    })
                    .cloned()
                    .collect();
                staying.sort_by(|a, b| a.key.cmp(&b.key));
                (!staying.is_empty()).then_some((*id, staying))
            })
            .collect();
        if blocked.is_empty() {
            break;
        }
        for (id, staying) in blocked {
            going.remove(&id);
            kept.insert(id, staying);
        }
    }
    let mut done = Vec::new();
    for flag in flags.into_iter().filter(|flag| ids.contains(&flag.id)) {
        if let Some(staying) = kept.remove(&flag.id) {
            done.push(Deletion::Depended(flag, staying));
            continue;
        }
        let mut flag = flag;
        toasty::update!(flag {
            deleted: true,
            version: flag.version + 1,
            last_modified_by: modified_by.or(flag.last_modified_by),
            updated_at_ms: now_ms(),
        })
        .exec(executor)
        .await?;
        done.push(Deletion::Deleted(flag));
    }
    Ok(done)
}

/// Replaces a live flag's tags, already read with [`validate::names`], in the caller's transaction.
pub async fn retag(
    executor: &mut dyn toasty::Executor,
    mut flag: FeatureFlag,
    tags: Vec<String>,
    modified_by: Option<Uuid>,
) -> Result<FeatureFlag, Error> {
    toasty::update!(flag {
        tags: Value::from(tags).to_string(),
        version: flag.version + 1,
        last_modified_by: modified_by.or(flag.last_modified_by),
        updated_at_ms: now_ms(),
    })
    .exec(executor)
    .await?;
    Ok(flag)
}

/// The disabled flags a flag's filters (the new ones, else the stored) depend on.
fn disabled_dependencies(
    flags: &[FeatureFlag],
    stored: &Map<String, Value>,
    new: Option<&Value>,
) -> Vec<FeatureFlag> {
    let ids = match new.and_then(Value::as_object) {
        Some(new) => validate::dependency_ids(new),
        None => validate::dependency_ids(stored),
    };
    let mut disabled: Vec<FeatureFlag> = flags
        .iter()
        .filter(|flag| ids.contains(&flag.id) && !flag.active)
        .cloned()
        .collect();
    disabled.sort_by_key(|flag| flag.id);
    disabled
}

async fn change_live(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    id: i64,
    change: Change,
) -> Result<FeatureFlag, Error> {
    let flag = get(executor, project, id).await?.ok_or(Error::NotFound)?;
    update(executor, flag, change, Rules::Shape).await
}

/// Replaces a live flag's `filters` (merged at the top level) in the caller's transaction.
pub async fn update_filters(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    id: i64,
    filters: Value,
) -> Result<FeatureFlag, Error> {
    let change = Change {
        filters: Some(filters),
        ..Change::default()
    };
    change_live(executor, project, id, change).await
}

/// Enables or disables a live flag in the caller's transaction.
pub async fn set_active(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    id: i64,
    active: bool,
) -> Result<FeatureFlag, Error> {
    let change = Change {
        active: Some(active),
        ..Change::default()
    };
    change_live(executor, project, id, change).await
}

/// Soft-deletes a live flag in the caller's transaction.
pub async fn soft_delete(
    executor: &mut dyn toasty::Executor,
    project: Uuid,
    id: i64,
) -> Result<FeatureFlag, Error> {
    let change = Change {
        deleted: Some(true),
        ..Change::default()
    };
    change_live(executor, project, id, change).await
}

/// A stored flag as evaluation reads it; `None` when its `filters` don't parse, which validation rules out.
pub fn compiled(flag: &FeatureFlag) -> Option<Flag> {
    let filters: Filters = match serde_json::from_str(&flag.filters) {
        Ok(filters) => filters,
        Err(error) => {
            tracing::warn!(flag = flag.id, %error, "a stored flag's filters don't parse; it is left out");
            return None;
        }
    };
    let optional = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    let filters = Flag::compile(filters);
    let refused = filters
        .groups
        .iter()
        .flat_map(|condition| condition.filters())
        .filter(|property| property.refused_regex())
        .count();
    if refused > 0 {
        tracing::warn!(
            flag = flag.id,
            refused,
            "a stored flag's regex doesn't compile within the bounds; it matches nothing"
        );
    }
    Some(Flag {
        id: flag.id,
        key: flag.key.clone(),
        version: flag.version,
        active: flag.active,
        filters,
        ensure_experience_continuity: flag.ensure_experience_continuity,
        evaluation_runtime: optional(&flag.evaluation_runtime),
        bucketing_identifier: optional(&flag.bucketing_identifier),
        evaluation_contexts: evaluation_contexts(flag),
        creation_context: flag.creation_context.clone(),
    })
}

/// Why a project's snapshot couldn't be had.
#[derive(Debug)]
pub enum SnapshotError {
    Database(toasty::Error),
    /// No turn to build it in ([`gate`]).
    Busy(gate::Busy),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => error.fmt(formatter),
            Self::Busy(busy) => busy.fmt(formatter),
        }
    }
}

/// The snapshot of each project's live flags `/flags` evaluates, built on first use and kept until a flag of the
/// project is written. At most [`MAX_CACHED_PROJECTS`] projects and [`MAX_CACHED_BYTES`] of snapshots are kept.
#[derive(Clone)]
pub struct Snapshots {
    db: toasty::Db,
    state: Arc<Mutex<Cache>>,
    gate: Arc<Gate>,
    bodies: Arc<Mutex<local::Cache>>,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Uuid, Entry>,
    bytes: usize,
    /// Counts each project's [`Snapshots::forget`]; a load that saw another count before it read is not kept.
    generations: HashMap<Uuid, u64>,
    tick: u64,
    loading: HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>,
}

struct Entry {
    snapshot: Arc<Snapshot>,
    bytes: usize,
    used: u64,
}

impl Cache {
    fn hit(&mut self, project: Uuid) -> Option<Arc<Snapshot>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(&project)?;
        entry.used = tick;
        Some(entry.snapshot.clone())
    }

    fn insert(&mut self, project: Uuid, snapshot: Arc<Snapshot>, bytes: usize) {
        if bytes > MAX_CACHED_BYTES {
            return;
        }
        if let Some(old) = self.entries.remove(&project) {
            self.bytes -= old.bytes;
        }
        while self.entries.len() >= MAX_CACHED_PROJECTS || self.bytes + bytes > MAX_CACHED_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= old.bytes;
            }
        }
        self.tick += 1;
        self.bytes += bytes;
        let used = self.tick;
        self.entries.insert(
            project,
            Entry {
                snapshot,
                bytes,
                used,
            },
        );
    }

    fn generation(&self, project: Uuid) -> u64 {
        self.generations.get(&project).copied().unwrap_or(0)
    }

    /// Keeps a snapshot loaded after `generation` was read, unless a write forgot the project since.
    fn keep(&mut self, project: Uuid, generation: u64, snapshot: Arc<Snapshot>, bytes: usize) {
        if self.generation(project) == generation {
            self.insert(project, snapshot, bytes);
        }
    }

    fn forget(&mut self, project: Uuid) {
        *self.generations.entry(project).or_insert(0) += 1;
        if let Some(old) = self.entries.remove(&project) {
            self.bytes -= old.bytes;
        }
    }
}

impl Snapshots {
    pub fn new(db: toasty::Db) -> Self {
        Self::with_gate(db, Gate::for_cores())
    }

    /// Snapshots whose builds, and the evaluations of `/flags`, take turns of `gate`.
    pub fn with_gate(db: toasty::Db, gate: Gate) -> Self {
        Self {
            db,
            state: Arc::default(),
            gate: Arc::new(gate),
            bodies: Arc::default(),
        }
    }

    pub fn gate(&self) -> &Gate {
        &self.gate
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The project's snapshot: the cached one, else one read now and built in a [`gate`] turn. Loads of one
    /// project wait for each other.
    pub async fn get(&self, project: Uuid) -> Result<Arc<Snapshot>, SnapshotError> {
        if let Some(snapshot) = self.lock().hit(project) {
            return Ok(snapshot);
        }
        let loader = self.lock().loading.entry(project).or_default().clone();
        let _turn = loader.lock().await;
        let generation = {
            let mut cache = self.lock();
            if let Some(snapshot) = cache.hit(project) {
                return Ok(snapshot);
            }
            cache.generation(project)
        };
        let mut db = self.db.clone();
        let loaded = crate::db::detached(async move { live(&mut db, project).await }).await;
        let built = match loaded {
            Ok(flags) => self
                .gate
                .run(move || Arc::new(Snapshot::build(flags.iter().filter_map(compiled).collect())))
                .await
                .map_err(SnapshotError::Busy),
            Err(error) => Err(SnapshotError::Database(error)),
        };
        let mut cache = self.lock();
        if Arc::ptr_eq(cache.loading.get(&project).unwrap_or(&loader), &loader) {
            cache.loading.remove(&project);
        }
        let snapshot = built?;
        cache.keep(project, generation, snapshot.clone(), snapshot.weight());
        Ok(snapshot)
    }

    fn bodies(&self) -> std::sync::MutexGuard<'_, local::Cache> {
        self.bodies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The project's local-evaluation body for its `group_types`: the one built in this generation, else one read
    /// and built now in a [`gate`] turn. Builds of one project wait for each other.
    pub async fn definitions(
        &self,
        project: Uuid,
        team_id: i64,
        group_types: Vec<(i64, String)>,
    ) -> Result<Arc<Definitions>, SnapshotError> {
        let generation = self.lock().generation(project);
        if let Some(body) = self.bodies().hit(project, generation, &group_types) {
            return Ok(body);
        }
        let loader = self.bodies().loading.entry(project).or_default().clone();
        let _turn = loader.lock().await;
        let generation = self.lock().generation(project);
        if let Some(body) = self.bodies().hit(project, generation, &group_types) {
            return Ok(body);
        }
        let mut db = self.db.clone();
        let loaded = crate::db::detached(async move { live(&mut db, project).await }).await;
        let built = match loaded {
            Ok(flags) => {
                let types = group_types.clone();
                self.gate
                    .run(move || Arc::new(local::build(&flags, team_id, &types)))
                    .await
                    .map_err(SnapshotError::Busy)
            }
            Err(error) => Err(SnapshotError::Database(error)),
        };
        let current = self.lock().generation(project);
        let mut bodies = self.bodies();
        if Arc::ptr_eq(bodies.loading.get(&project).unwrap_or(&loader), &loader) {
            bodies.loading.remove(&project);
        }
        let body = built?;
        if current == generation {
            bodies.insert(project, generation, group_types, body.clone());
        }
        Ok(body)
    }

    /// Drops the project's snapshot; every flag write calls it once its transaction ends, committed or not.
    pub fn forget(&self, project: Uuid) {
        self.lock().forget(project);
    }

    pub fn cached_projects(&self) -> usize {
        self.lock().entries.len()
    }
}

#[cfg(test)]
mod tests;
