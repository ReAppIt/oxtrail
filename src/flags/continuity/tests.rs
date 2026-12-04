use super::*;
use crate::models::{FlagHashKeyOverride, PersonDistinctId};

async fn setup() -> (toasty::Db, Uuid) {
    let mut db = crate::db::open("turso::memory:").await.unwrap();
    let project = crate::projects::create(&mut db, "Shop").await.unwrap();
    (db, project.id)
}

async fn link(db: &mut toasty::Db, project: Uuid, distinct_id: &str) -> Uuid {
    let person = crate::persons::store::person_id(project, distinct_id);
    toasty::create!(PersonDistinctId {
        project_id: project,
        distinct_id: distinct_id.to_owned(),
        person_id: person,
    })
    .exec(db)
    .await
    .unwrap();
    person
}

async fn put(db: &mut toasty::Db, project: Uuid, person: Uuid, key: &str, hash_key: &str) {
    toasty::create!(FlagHashKeyOverride {
        project_id: project,
        person_id: person,
        feature_flag_key: key.to_owned(),
        hash_key: hash_key.to_owned(),
    })
    .exec(db)
    .await
    .unwrap();
}

fn keys(all: &[&str]) -> Vec<String> {
    all.iter().map(|key| (*key).to_owned()).collect()
}

#[tokio::test]
async fn a_write_fills_the_missing_keys_and_keeps_the_stored_ones() {
    let (mut db, project) = setup().await;
    let user = link(&mut db, project, "user@example.com").await;
    put(&mut db, project, user, "kept", "earlier-anon").await;
    put(&mut db, project, user, "sentinel", COOKIELESS_SENTINEL).await;

    let ids = keys(&["user@example.com", "anon-1"]);
    let found = read(&mut db, project, &ids).await.unwrap();
    assert_eq!(found.persons, [("user@example.com".to_owned(), user)]);
    assert!(!found.should_write(&keys(&["kept"])));
    assert!(
        found.should_write(&keys(&["kept", "sentinel"])),
        "a stored sentinel is no override"
    );

    store(
        &mut db,
        project,
        &[user],
        "anon-1",
        &keys(&["kept", "sentinel", "new"]),
    )
    .await
    .unwrap();
    let overrides = read(&mut db, project, &ids).await.unwrap().overrides();
    assert_eq!(overrides.len(), 3);
    assert_eq!(overrides["kept"], "earlier-anon");
    assert_eq!(overrides["sentinel"], "anon-1");
    assert_eq!(overrides["new"], "anon-1");
}

#[tokio::test]
async fn the_first_distinct_id_wins_and_nobody_found_writes_nothing() {
    let (mut db, project) = setup().await;
    let user = link(&mut db, project, "user").await;
    let anon = link(&mut db, project, "anon").await;
    put(&mut db, project, user, "flag", "from-user").await;
    put(&mut db, project, anon, "flag", "from-anon").await;
    put(&mut db, project, anon, "other", "from-anon").await;
    let found = read(&mut db, project, &keys(&["user", "anon"]))
        .await
        .unwrap();
    let overrides = found.overrides();
    assert_eq!(overrides["flag"], "from-user");
    assert_eq!(overrides["other"], "from-anon");
    assert_eq!(found.person_ids().len(), 2);

    let nobody = read(&mut db, project, &keys(&["stranger", "anon-2"]))
        .await
        .unwrap();
    assert_eq!(nobody, Found::default());
    assert!(!nobody.should_write(&keys(&["flag"])));
}

#[tokio::test]
async fn a_merge_moves_the_source_overrides_and_the_target_keeps_its_own() {
    let (mut db, project) = setup().await;
    let target = link(&mut db, project, "target").await;
    let source = link(&mut db, project, "source").await;
    put(&mut db, project, target, "both", "target-key").await;
    put(&mut db, project, source, "both", "source-key").await;
    put(&mut db, project, source, "only-source", "source-key").await;
    merge(&mut db, project, target, source).await.unwrap();
    let found = read(&mut db, project, &keys(&["target"])).await.unwrap();
    let overrides = found.overrides();
    assert_eq!(overrides["both"], "target-key");
    assert_eq!(overrides["only-source"], "source-key");
    let left =
        toasty::sql::query("SELECT COUNT(*) FROM flag_hash_key_overrides WHERE person_id = ?1")
            .column_types([Type::I64])
            .bind(source.as_bytes().to_vec())
            .exec(&mut db)
            .await
            .unwrap();
    assert!(matches!(&left[0], Sql::Record(record) if record.fields[..] == [Sql::I64(0)]));
}

#[test]
fn an_answer_reads_the_rows_its_write_adds_before_they_land() {
    let (user, anon) = (Uuid::now_v7(), Uuid::now_v7());
    let mut found = Found {
        persons: vec![("user".into(), user), ("anon".into(), anon)],
        rows: vec![(anon, "kept".into(), "earlier".into())],
    };
    let flags = keys(&["kept", "new"]);
    assert!(found.should_write(&flags));
    found.assume_stored("anon", &flags);
    let overrides = found.overrides();
    assert_eq!(
        overrides["kept"], "anon",
        "the first person's new row wins, as after the write"
    );
    assert_eq!(overrides["new"], "anon");
}
