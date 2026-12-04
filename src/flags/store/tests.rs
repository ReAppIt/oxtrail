use serde_json::json;

use super::*;

fn empty() -> Arc<Snapshot> {
    Arc::new(Snapshot::build(Vec::new()))
}

#[test]
fn a_load_that_overlaps_a_write_is_not_kept() {
    let project = Uuid::now_v7();
    let mut cache = Cache::default();
    let read_before_the_write = cache.generation(project);
    cache.forget(project);
    cache.keep(project, read_before_the_write, empty(), 10);
    assert!(cache.hit(project).is_none());
    let read_after_the_write = cache.generation(project);
    cache.keep(project, read_after_the_write, empty(), 10);
    assert!(cache.hit(project).is_some());
    cache.forget(project);
    assert!(cache.hit(project).is_none());
    assert_eq!(cache.bytes, 0);
}

#[test]
fn a_write_to_one_project_keeps_another_projects_load() {
    let (written, loaded) = (Uuid::now_v7(), Uuid::now_v7());
    let mut cache = Cache::default();
    let read = cache.generation(loaded);
    cache.forget(written);
    cache.keep(loaded, read, empty(), 10);
    assert!(cache.hit(loaded).is_some());
}

/// A snapshot's weight in the cache tests.
const WEIGHT: usize = 1024;

#[test]
fn the_cache_is_bounded_and_drops_the_least_used() {
    let mut cache = Cache::default();
    let first = Uuid::now_v7();
    cache.insert(first, empty(), WEIGHT);
    let mut projects = Vec::new();
    for _ in 0..MAX_CACHED_PROJECTS {
        let project = Uuid::now_v7();
        cache.insert(project, empty(), WEIGHT);
        projects.push(project);
    }
    assert_eq!(cache.entries.len(), MAX_CACHED_PROJECTS);
    assert!(cache.hit(first).is_none());
    cache.hit(projects[0]);
    cache.insert(Uuid::now_v7(), empty(), MAX_CACHED_BYTES - WEIGHT);
    assert!(cache.bytes <= MAX_CACHED_BYTES);
    assert!(cache.entries.contains_key(&projects[0]));
    cache.insert(Uuid::now_v7(), empty(), MAX_CACHED_BYTES + 1);
    assert!(cache.bytes <= MAX_CACHED_BYTES);
}

async fn setup() -> (toasty::Db, Uuid, Uuid) {
    let mut db = crate::db::open("turso::memory:").await.unwrap();
    let shop = crate::projects::create(&mut db, "Shop").await.unwrap();
    let other = crate::projects::create(&mut db, "Other").await.unwrap();
    (db, shop.id, other.id)
}

fn boolean(key: &str) -> NewFlag {
    NewFlag {
        key: key.to_owned(),
        filters: json!({"groups": [{"properties": [], "rollout_percentage": 100}]}),
        ..NewFlag::default()
    }
}

#[tokio::test]
async fn a_snapshot_follows_every_committed_write() {
    let (mut db, shop, _) = setup().await;
    let snapshots = Snapshots::new(db.clone());
    assert!(!snapshots.get(shop).await.unwrap().has_active_flags());
    assert_eq!(snapshots.cached_projects(), 1);

    let mut tx = db.transaction().await.unwrap();
    let flag = create(&mut tx, shop, boolean("checkout"), Rules::All)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    snapshots.forget(shop);
    let snapshot = snapshots.get(shop).await.unwrap();
    assert!(snapshot.has_active_flags());
    assert_eq!(snapshot.flags()[0].key, "checkout");

    let mut tx = db.transaction().await.unwrap();
    set_active(&mut tx, shop, flag.id, false).await.unwrap();
    tx.commit().await.unwrap();
    snapshots.forget(shop);
    assert!(!snapshots.get(shop).await.unwrap().has_active_flags());

    let mut tx = db.transaction().await.unwrap();
    soft_delete(&mut tx, shop, flag.id).await.unwrap();
    tx.commit().await.unwrap();
    snapshots.forget(shop);
    assert!(snapshots.get(shop).await.unwrap().flags().is_empty());
}

#[tokio::test]
async fn flags_stay_in_their_project() {
    let (mut db, shop, other) = setup().await;
    let flag = create(&mut db, shop, boolean("checkout"), Rules::All)
        .await
        .unwrap();
    assert!(find(&mut db, other, flag.id).await.unwrap().is_none());
    assert!(matches!(
        set_active(&mut db, other, flag.id, false).await,
        Err(Error::NotFound)
    ));
    assert!(
        create(&mut db, other, boolean("checkout"), Rules::All)
            .await
            .is_ok()
    );
    assert_eq!(live(&mut db, shop).await.unwrap().len(), 1);
    assert_eq!(live(&mut db, other).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_deleted_flag_gives_up_its_key_and_gets_another_back() {
    let (mut db, shop, _) = setup().await;
    let first = create(&mut db, shop, boolean("checkout"), Rules::All)
        .await
        .unwrap();
    soft_delete(&mut db, shop, first.id).await.unwrap();
    let second = create(&mut db, shop, boolean("checkout"), Rules::All)
        .await
        .unwrap();
    let renamed = find(&mut db, shop, first.id).await.unwrap().unwrap();
    assert_eq!(renamed.key, format!("checkout:deleted:{}", first.id));
    let change = Change {
        deleted: Some(false),
        ..Change::default()
    };
    let restored = update(&mut db, renamed, change, Rules::All).await.unwrap();
    assert_eq!(restored.key, "checkout-2");
    assert_eq!(restored.version, 3);
    assert_eq!(second.version, 1);
}

#[tokio::test]
async fn survey_flags_store_their_context_and_skip_cross_field_rules() {
    let (mut db, shop, _) = setup().await;
    let new = NewFlag {
        key: "survey-targeting-abc-custom".to_owned(),
        name: "Targeting flag for survey Feedback".to_owned(),
        filters: json!({"groups": [{"variant": "", "rollout_percentage": 100, "properties": [
            {"key": "$survey_dismissed/abc", "type": "person", "operator": "is_not_set", "value": "is_not_set"}
        ]}], "payloads": {"x": "1"}}),
        creation_context: Some(SURVEYS.to_owned()),
        ..NewFlag::default()
    };
    let flag = create(&mut db, shop, new, Rules::Shape).await.unwrap();
    assert_eq!(flag.creation_context.as_deref(), Some(SURVEYS));
    let updated = update_filters(
        &mut db,
        shop,
        flag.id,
        json!({"groups": [{"rollout_percentage": 50}]}),
    )
    .await
    .unwrap();
    assert_eq!(filters(&updated)["payloads"], json!({"x": "1"}));
    assert!(variant_keys(&updated).is_empty());
    assert!(get(&mut db, shop, flag.id).await.unwrap().is_some());
}

#[tokio::test]
async fn dependencies_guard_disable_delete_and_enable() {
    let (mut db, shop, _) = setup().await;
    let base = create(&mut db, shop, boolean("base"), Rules::All)
        .await
        .unwrap();
    let dependent = NewFlag {
        filters: json!({"groups": [{"properties": [
            {"key": base.id.to_string(), "type": "flag", "operator": "flag_evaluates_to", "value": true}
        ]}]}),
        ..boolean("dependent")
    };
    let dependent = create(&mut db, shop, dependent, Rules::All).await.unwrap();
    let refusal = |result: Result<FeatureFlag, Error>| match result {
        Err(Error::Invalid(invalid)) => invalid.detail,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert_eq!(
        refusal(set_active(&mut db, shop, base.id, false).await),
        format!(
            "Cannot disable this feature flag because other flags depend on it: dependent (ID: {}). Please update \
             or disable the dependent flags first.",
            dependent.id
        )
    );
    assert!(
        refusal(soft_delete(&mut db, shop, base.id).await)
            .starts_with("Cannot delete this feature flag")
    );
    set_active(&mut db, shop, dependent.id, false)
        .await
        .unwrap();
    set_active(&mut db, shop, base.id, false).await.unwrap();
    assert!(
        refusal(set_active(&mut db, shop, dependent.id, true).await).starts_with(
            "Cannot enable this feature flag because it depends on disabled flags: base"
        )
    );
}
