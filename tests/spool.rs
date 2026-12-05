//! The disk spool: accepted events survive until stored, and a restart stores what a crash left.

use std::collections::HashMap;
use std::io::Write;

use oxtrail::intake::spool::{self, Lines, Spool};
use oxtrail::intake::writer::{self, EventWriter, NewEvent};
use oxtrail::models::{Event, PersonDistinctId};
use oxtrail::persons;
use serde_json::{Value, json};

fn event(name: &str, distinct_id: &str, properties: Value) -> NewEvent {
    let mut properties = properties.as_object().unwrap().clone();
    let person = persons::prepare(name, &mut properties);
    let exception = oxtrail::errors::prepare(name, &mut properties);
    NewEvent {
        uuid: uuid::Uuid::now_v7(),
        project_id: uuid::Uuid::nil(),
        event: name.to_owned(),
        distinct_id: distinct_id.to_owned(),
        timestamp_ms: 1_767_225_600_000,
        received_at_ms: 1_767_225_600_000,
        properties: Value::Object(properties).to_string(),
        ip: None,
        person,
        exception,
    }
}

fn segments(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| entries.count())
}

#[tokio::test]
async fn a_spooled_writer_stores_everything_and_leaves_no_segments() {
    let dir = tempdir();
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (writer, task) = EventWriter::start_spooled(db.clone(), 100, &dir).unwrap();
    for _ in 0..3 {
        writer
            .try_send_all(vec![event("$pageview", "anon", json!({}))])
            .unwrap();
    }
    drop(writer);
    task.await.unwrap();
    assert_eq!(Event::all().exec(&mut db).await.unwrap().len(), 3);
    assert_eq!(segments(&dir), 0, "stored segments are deleted");
}

#[tokio::test]
async fn recovery_stores_leftovers_once() {
    let dir = tempdir();
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();

    // Stored before the crash, and still in the spool.
    let stored = event(
        "$identify",
        "user-1",
        json!({ "$anon_distinct_id": "anon-1" }),
    );
    let (writer, task) = EventWriter::start(db.clone(), 10);
    writer.try_send_all(vec![stored.clone()]).unwrap();
    drop(writer);
    task.await.unwrap();

    // A previous run's spool: the stored event, two that never were (one twice), and a line cut short.
    let lost = event("signed_up", "user-1", json!({}));
    let merge = event(
        "$identify",
        "user-1",
        json!({ "$anon_distinct_id": "anon-2" }),
    );
    let mut spool = Spool::open(&dir).unwrap();
    spool
        .append(&lines(&[stored.clone(), lost.clone()]))
        .unwrap();
    spool
        .append(&lines(&[merge.clone(), lost.clone()]))
        .unwrap();
    spool.close_current();
    let path = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"{\"uuid\":\"cut sho")
        .unwrap();
    drop(spool);
    assert_eq!(
        segments(&dir),
        1,
        "nothing was stored, so the segment stays"
    );

    assert_eq!(writer::recover(&mut db, &dir).await.unwrap(), 2);
    let mut names: Vec<String> = Event::all()
        .exec(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|event| event.event)
        .collect();
    names.sort();
    assert_eq!(names, ["$identify", "$identify", "signed_up"]);
    let mut ids: Vec<String> = PersonDistinctId::all()
        .exec(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|link| link.distinct_id)
        .collect();
    ids.sort();
    assert_eq!(ids, ["anon-1", "anon-2", "user-1"]);
    assert_eq!(segments(&dir), 0);

    // A second start finds nothing left.
    assert_eq!(writer::recover(&mut db, &dir).await.unwrap(), 0);
}

#[tokio::test]
async fn a_new_spool_numbers_after_old_segments() {
    let dir = tempdir();
    let mut first = Spool::open(&dir).unwrap();
    first.append(&lines(&[event("a", "x", json!({}))])).unwrap();
    first.close_current();
    let mut second = Spool::open(&dir).unwrap();
    assert_eq!(
        second
            .append(&lines(&[event("b", "x", json!({}))]))
            .unwrap(),
        2
    );
}

fn lines(events: &[NewEvent]) -> Lines {
    Lines::new(events).unwrap()
}

fn some(count: usize) -> Lines {
    lines(&vec![event("e", "x", json!({})); count])
}

fn sync(spool: &mut Spool) {
    let unsynced = spool.unsynced();
    unsynced.sync();
    spool.synced(&unsynced);
}

#[test]
fn a_sync_covers_every_segment_written_before_it_was_taken() {
    let mut spool = Spool::open(&tempdir()).unwrap();
    let first = spool.append(&some(2)).unwrap();
    let unsynced = spool.unsynced();
    spool.append(&some(1)).unwrap();
    unsynced.sync();
    spool.synced(&unsynced);
    assert!(spool.covers(&HashMap::from([(first, 2)])));
    assert!(
        !spool.covers(&HashMap::from([(first, 3)])),
        "written after the sync was taken"
    );

    spool.close_current();
    let second = spool.append(&some(1)).unwrap();
    assert_ne!(first, second);
    sync(&mut spool);
    assert!(
        spool.covers(&HashMap::from([(first, 3), (second, 1)])),
        "the closed segment is synced with the new one"
    );
    assert!(spool.unsynced().is_empty(), "nothing new to sync");
}

#[test]
fn a_segment_is_finished_once_closed_and_all_its_events_are_stored() {
    let dir = tempdir();
    let mut spool = Spool::open(&dir).unwrap();
    let id = spool.append(&some(2)).unwrap();
    spool.stored(id, 1);
    spool.close_current();
    assert!(spool.finished().is_empty(), "one event isn't stored");
    let open = spool.append(&some(1)).unwrap();
    spool.stored(open, 1);
    spool.stored(id, 1);
    let finished = spool.finished();
    assert_eq!(finished.len(), 1, "the open segment stays");
    assert_eq!(segments(&dir), 2, "the writer deletes it, outside the lock");
    spool::delete(&finished);
    assert_eq!(segments(&dir), 1);
    assert!(spool.finished().is_empty(), "forgotten once returned");
}

/// The writer's steps for a batch over two segments, with a crash after each: a process crash keeps
/// every written line, a power loss keeps what the last sync covered. The next start stores each event once.
#[tokio::test]
async fn a_crash_at_any_step_loses_nothing_synced_and_stores_nothing_twice() {
    for power_loss in [false, true] {
        for crash_after in 1..=6 {
            let dir = tempdir();
            let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
            let events: Vec<NewEvent> = (0..3).map(|_| event("e", "x", json!({}))).collect();
            let mut spool = Spool::open(&dir).unwrap();
            let first = spool.append(&lines(&events[..2])).unwrap();
            spool.close_current();
            let second = spool.append(&lines(&events[2..])).unwrap();
            let mut synced = HashMap::new();
            if crash_after >= 2 {
                sync(&mut spool);
                for path in spool::segments(&dir).unwrap() {
                    synced.insert(path.clone(), std::fs::metadata(&path).unwrap().len());
                }
            }
            let mut stored = 0;
            for (step, chunk) in [(3, &events[..2]), (4, &events[2..])] {
                if crash_after >= step {
                    store(&db, chunk).await;
                    stored += chunk.len();
                }
            }
            if crash_after >= 5 {
                spool.stored(first, 2);
                spool.stored(second, 1);
            }
            if crash_after >= 6 {
                spool::delete(&spool.finished());
            }
            drop(spool);
            if power_loss {
                for path in spool::segments(&dir).unwrap() {
                    let length = synced.get(&path).copied().unwrap_or(0);
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_len(length)
                        .unwrap();
                }
            }

            let recovered = writer::recover(&mut db, &dir).await.unwrap();
            let lost = if power_loss && crash_after < 2 { 3 } else { 0 };
            assert_eq!(
                recovered,
                3 - stored - lost,
                "crash after step {crash_after}, power loss {power_loss}"
            );
            let mut found: Vec<uuid::Uuid> = Event::all()
                .exec(&mut db)
                .await
                .unwrap()
                .into_iter()
                .map(|event| event.uuid)
                .collect();
            found.sort();
            let mut expected: Vec<uuid::Uuid> = events.iter().map(|event| event.uuid).collect();
            expected.truncate(3 - lost);
            expected.sort();
            assert_eq!(
                found, expected,
                "crash after step {crash_after}, power loss {power_loss}"
            );
            assert_eq!(segments(&dir), 0);
        }
    }
}

/// `flag_calls` counts of the nil project: `(flag key, response, count)`.
async fn flag_calls(db: &toasty::Db) -> Vec<(String, String, i64)> {
    use toasty::stmt::{Type, Value as Cell};
    let rows = toasty::sql::query(
        "SELECT flag_key, response, count FROM flag_calls ORDER BY flag_key, response",
    )
    .column_types([Type::String, Type::String, Type::I64])
    .exec(&mut db.clone())
    .await
    .unwrap();
    rows.into_iter()
        .map(|row| match row {
            Cell::Record(record) => match &record.fields[..] {
                [Cell::String(key), Cell::String(response), Cell::I64(count)] => {
                    (key.clone(), response.clone(), *count)
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn a_replayed_flag_call_is_counted_once() {
    let dir = tempdir();
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let call = |response: Value| {
        event(
            "$feature_flag_called",
            "user-1",
            json!({"$feature_flag": "checkout", "$feature_flag_response": response}),
        )
    };
    let stored = call(json!(true));
    store(&db, std::slice::from_ref(&stored)).await;
    let lost = call(json!("test"));
    let mut spool = Spool::open(&dir).unwrap();
    spool
        .append(&lines(&[stored.clone(), lost.clone(), lost.clone()]))
        .unwrap();
    spool.close_current();
    drop(spool);
    assert_eq!(writer::recover(&mut db, &dir).await.unwrap(), 1);
    assert_eq!(
        flag_calls(&db).await,
        [
            ("checkout".to_owned(), "test".to_owned(), 1),
            ("checkout".to_owned(), "true".to_owned(), 1)
        ]
    );
}

async fn store(db: &toasty::Db, events: &[NewEvent]) {
    let (writer, task) = EventWriter::start(db.clone(), 10);
    writer.try_send_all(events.to_vec()).unwrap();
    drop(writer);
    task.await.unwrap();
}

fn tempdir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("oxtrail-spool-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
