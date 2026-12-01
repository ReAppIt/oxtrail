//! The disk spool: accepted events survive until stored, and a restart stores what a crash left.

use std::io::Write;

use oxtrail::intake::spool::Spool;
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
    spool.append(&[stored.clone(), lost.clone()]).unwrap();
    spool.append(&[merge.clone(), lost.clone()]).unwrap();
    spool.close_current().unwrap();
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
    first.append(&[event("a", "x", json!({}))]).unwrap();
    first.close_current().unwrap();
    let mut second = Spool::open(&dir).unwrap();
    assert_eq!(second.append(&[event("b", "x", json!({}))]).unwrap(), 2);
}

fn tempdir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("oxtrail-spool-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
