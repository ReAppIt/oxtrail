//! Adapted from PostHog's `nodejs/src/ingestion/common/persons` (MIT), see THIRD_PARTY_NOTICES.md.
//! Applies [`PersonOps`] to `people` and `person_distinct_ids`, inside the writer's transaction.

use serde_json::{Map, Value};
use toasty::Executor;

use super::{PersonOps, is_filtered_update, is_unmergeable};
use crate::models::{Person, PersonDistinctId};

/// Person properties past this many bytes of JSON aren't written: PostHog's
/// `DEFAULT_PERSON_PROPERTIES_DB_CONSTRAINT_LIMIT_BYTES`.
pub const MAX_PROPERTIES_BYTES: usize = 655_360;

/// PostHog's namespace for person UUIDv5s.
const PERSON_UUID_NAMESPACE: uuid::Uuid = uuid::uuid!("932979b4-65c3-4424-8467-0b66ec27bc22");

/// The ID of the person created for `distinct_id`.
pub fn person_id(project_id: uuid::Uuid, distinct_id: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(
        &PERSON_UUID_NAMESPACE,
        format!("{project_id}:{distinct_id}").as_bytes(),
    )
}

/// The event being processed.
pub struct EventRef<'a> {
    pub project_id: uuid::Uuid,
    pub distinct_id: &'a str,
    pub timestamp_ms: i64,
    pub uuid: uuid::Uuid,
}

/// Merges, creates or updates the event's person.
pub async fn apply(
    db: &mut dyn Executor,
    event: &EventRef<'_>,
    ops: &PersonOps,
) -> toasty::Result<()> {
    if let Some(merge) = &ops.merge {
        let other = merge.other_distinct_id.as_str();
        if other != event.distinct_id
            && !is_unmergeable(event.distinct_id)
            && !is_unmergeable(other)
        {
            let (survivor, created) = merge_ids(db, event, other, merge.dangerously, ops).await?;
            if !created {
                update(db, survivor, ops, true).await?;
            }
            return Ok(());
        }
    }
    match find(db, event.project_id, event.distinct_id).await? {
        Some(person) => update(db, person, ops, false).await,
        None => create(db, event, ops, false, &[event.distinct_id])
            .await
            .map(drop),
    }
}

/// The person `distinct_id` belongs to, if any.
pub async fn find(
    db: &mut dyn Executor,
    project_id: uuid::Uuid,
    distinct_id: &str,
) -> toasty::Result<Option<Person>> {
    let Some(link) =
        PersonDistinctId::filter_by_project_id_and_distinct_id(project_id, distinct_id)
            .first()
            .exec(db)
            .await?
    else {
        return Ok(None);
    };
    Person::filter_by_id(link.person_id).first().exec(db).await
}

/// `$identify`/`$create_alias`: the event's distinct ID absorbs `other`. Returns the survivor and
/// whether it was just created with the event's properties.
async fn merge_ids(
    db: &mut dyn Executor,
    event: &EventRef<'_>,
    other: &str,
    dangerously: bool,
    ops: &PersonOps,
) -> toasty::Result<(Person, bool)> {
    let into = event.distinct_id;
    let other_person = find(db, event.project_id, other).await?;
    let into_person = find(db, event.project_id, into).await?;
    match (other_person, into_person) {
        // Never attach a second user to someone already identified.
        (Some(source), None) if source.is_identified && !dangerously => {
            Ok((create(db, event, ops, true, &[into]).await?, true))
        }
        (Some(person), None) => {
            link(db, event.project_id, into, person.id).await?;
            Ok((person, false))
        }
        (None, Some(person)) => {
            link(db, event.project_id, other, person.id).await?;
            Ok((person, false))
        }
        (Some(source), Some(target)) if source.id == target.id => Ok((target, false)),
        (Some(source), Some(target)) if source.is_identified && !dangerously => Ok((target, false)),
        (Some(source), Some(target)) => Ok((merge_people(db, target, source).await?, false)),
        (None, None) => Ok((create(db, event, ops, true, &[into, other]).await?, true)),
    }
}

/// `source` joins `target`: its distinct IDs move over, `target`'s properties win, and it's deleted.
async fn merge_people(
    db: &mut dyn Executor,
    mut target: Person,
    source: Person,
) -> toasty::Result<Person> {
    let mut properties = parse(&source.properties);
    properties.extend(parse(&target.properties));
    let mut properties = Value::Object(properties).to_string();
    if properties.len() > MAX_PROPERTIES_BYTES {
        tracing::warn!(person = %target.id, "merged person properties over the size limit; kept the survivor's");
        properties = target.properties.clone();
    }
    let created_at_ms = target.created_at_ms.min(source.created_at_ms);
    toasty::update!(target {
        properties: properties,
        is_identified: true,
        created_at_ms: created_at_ms,
    })
    .exec(db)
    .await?;
    toasty::update!(PersonDistinctId::filter_by_person_id(source.id) { person_id: target.id })
        .exec(db)
        .await?;
    source.delete().exec(db).await?;
    Ok(target)
}

async fn create(
    db: &mut dyn Executor,
    event: &EventRef<'_>,
    ops: &PersonOps,
    is_identified: bool,
    distinct_ids: &[&str],
) -> toasty::Result<Person> {
    let mut properties = ops.set_once.clone();
    properties.extend(ops.set.clone());
    let creator = (
        "$creator_event_uuid".to_owned(),
        Value::from(event.uuid.to_string()),
    );
    properties.insert(creator.0.clone(), creator.1.clone());
    let mut properties = Value::Object(properties).to_string();
    if properties.len() > MAX_PROPERTIES_BYTES {
        tracing::warn!(uuid = %event.uuid, "new person's properties over the size limit; not set");
        properties = Value::Object(Map::from_iter([creator])).to_string();
    }
    let person = toasty::create!(Person {
        id: person_id(event.project_id, distinct_ids[0]),
        project_id: event.project_id,
        properties: properties,
        is_identified,
        created_at_ms: event.timestamp_ms,
    })
    .exec(db)
    .await?;
    for distinct_id in distinct_ids {
        link(db, event.project_id, distinct_id, person.id).await?;
    }
    Ok(person)
}

async fn link(
    db: &mut dyn Executor,
    project_id: uuid::Uuid,
    distinct_id: &str,
    person_id: uuid::Uuid,
) -> toasty::Result<()> {
    toasty::create!(PersonDistinctId {
        project_id,
        distinct_id,
        person_id,
    })
    .exec(db)
    .await
    .map(drop)
}

/// Applies the event's `$set`, `$set_once` and `$unset`. A change only to frequently-changing
/// properties (URL, screen size, browser) isn't written unless the event is a person event.
async fn update(
    db: &mut dyn Executor,
    mut person: Person,
    ops: &PersonOps,
    identify: bool,
) -> toasty::Result<()> {
    let mut properties = parse(&person.properties);
    let mut worth_writing = false;
    if !ops.denied {
        let mut to_set = Map::new();
        for (key, value) in &ops.set_once {
            if !properties.contains_key(key) {
                worth_writing |= ops.force || !is_filtered_update(key);
                to_set.insert(key.clone(), value.clone());
            }
        }
        let mut changed = Map::new();
        let mut any_triggers = false;
        for (key, value) in &ops.set {
            if differs(properties.get(key), value) {
                any_triggers |=
                    !properties.contains_key(key) || ops.force || !is_filtered_update(key);
                changed.insert(key.clone(), value.clone());
            }
        }
        worth_writing |= any_triggers;
        to_set.extend(changed);
        let to_unset: Vec<&String> = ops
            .unset
            .iter()
            .filter(|key| properties.contains_key(*key))
            .collect();
        worth_writing |= !to_unset.is_empty();
        if worth_writing {
            properties.extend(to_set);
            for key in to_unset {
                properties.remove(key);
            }
        }
    }
    let newly_identified = identify && !person.is_identified;
    if !worth_writing && !newly_identified {
        return Ok(());
    }
    let is_identified = person.is_identified || identify;
    let mut properties = Value::Object(properties).to_string();
    if properties.len() > MAX_PROPERTIES_BYTES {
        tracing::warn!(person = %person.id, "person properties update over the size limit; not applied");
        if !newly_identified {
            return Ok(());
        }
        properties = person.properties.clone();
    }
    toasty::update!(person {
        properties: properties,
        is_identified: is_identified,
    })
    .exec(db)
    .await
}

/// PostHog compares with `!==`, so an object or array value always counts as changed.
fn differs(current: Option<&Value>, new: &Value) -> bool {
    match current {
        Some(current) if !new.is_object() && !new.is_array() => current != new,
        _ => true,
    }
}

fn parse(properties: &str) -> Map<String, Value> {
    serde_json::from_str(properties).unwrap_or_default()
}
