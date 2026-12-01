//! Person processing through the writer, against PostHog's rules (src/persons).

use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::models::{Event, Person, PersonDistinctId};
use oxtrail::persons::{self, store};
use serde_json::{Value, json};

const T0: i64 = 1_767_225_600_000;

struct Setup {
    db: toasty::Db,
    project_id: uuid::Uuid,
    events: Vec<NewEvent>,
}

impl Setup {
    async fn new() -> Self {
        let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
        let project_id = oxtrail::projects::create(&mut db, "Web").await.unwrap().id;
        Self {
            db,
            project_id,
            events: Vec::new(),
        }
    }

    /// Queues an event the way intake builds it; `minute` orders the timestamps.
    fn send(
        &mut self,
        event: &str,
        distinct_id: &str,
        properties: Value,
        minute: i64,
    ) -> uuid::Uuid {
        let mut properties = properties.as_object().unwrap().clone();
        let person = persons::prepare(event, &mut properties);
        let uuid = uuid::Uuid::now_v7();
        self.events.push(NewEvent {
            uuid,
            project_id: self.project_id,
            event: event.to_owned(),
            distinct_id: distinct_id.to_owned(),
            timestamp_ms: T0 + minute * 60_000,
            received_at_ms: T0 + minute * 60_000,
            properties: Value::Object(properties).to_string(),
            ip: None,
            person,
            exception: None,
        });
        uuid
    }

    /// Writes every queued event, in order, in one batch.
    async fn flush(&mut self) {
        let (writer, task) = EventWriter::start(self.db.clone(), 1_000);
        writer
            .try_send_all(std::mem::take(&mut self.events))
            .unwrap();
        drop(writer);
        task.await.unwrap();
    }

    async fn person(&mut self, distinct_id: &str) -> Option<Person> {
        store::find(&mut self.db, self.project_id, distinct_id)
            .await
            .unwrap()
    }

    async fn properties(&mut self, distinct_id: &str) -> Value {
        let person = self.person(distinct_id).await.expect(distinct_id);
        serde_json::from_str(&person.properties).unwrap()
    }

    async fn distinct_ids(&mut self, distinct_id: &str) -> Vec<String> {
        let person = self.person(distinct_id).await.expect(distinct_id);
        let mut ids: Vec<String> = PersonDistinctId::filter_by_person_id(person.id)
            .exec(&mut self.db)
            .await
            .unwrap()
            .into_iter()
            .map(|link| link.distinct_id)
            .collect();
        ids.sort();
        ids
    }
}

#[tokio::test]
async fn anonymous_then_identified() {
    let mut s = Setup::new().await;
    // posthog-js's default: anonymous events are personless until identify.
    s.send(
        "$pageview",
        "anon-1",
        json!({"$process_person_profile": false, "$browser": "Chrome"}),
        0,
    );
    let identify = s.send(
        "$identify",
        "user-1",
        json!({
            "$anon_distinct_id": "anon-1",
            "$browser": "Chrome",
            "utm_source": "news",
            "$set": {"email": "one@example.com"},
            "$set_once": {"plan": "free"}
        }),
        1,
    );
    s.flush().await;

    let person = s.person("user-1").await.unwrap();
    assert!(person.is_identified);
    assert_eq!(person.id, store::person_id(s.project_id, "user-1"));
    assert_eq!(person.created_at_ms, T0 + 60_000);
    assert_eq!(s.distinct_ids("anon-1").await, ["anon-1", "user-1"]);
    assert_eq!(
        s.properties("user-1").await,
        json!({
            "email": "one@example.com",
            "plan": "free",
            "$browser": "Chrome",
            "utm_source": "news",
            "$initial_browser": "Chrome",
            "$initial_utm_source": "news",
            "$creator_event_uuid": identify.to_string()
        })
    );
    assert_eq!(Event::all().exec(&mut s.db).await.unwrap().len(), 2);
}

#[tokio::test]
async fn second_device_merges_into_the_identified_person() {
    let mut s = Setup::new().await;
    s.send(
        "$identify",
        "user-1",
        json!({"$anon_distinct_id": "anon-1", "$set": {"name": "Ann", "plan": "pro"}}),
        0,
    );
    // A second device, with person processing on, gets its own person first.
    s.send(
        "$pageview",
        "anon-2",
        json!({"$set": {"plan": "free", "device": "phone"}}),
        -10,
    );
    s.send(
        "$identify",
        "user-1",
        json!({"$anon_distinct_id": "anon-2"}),
        2,
    );
    s.flush().await;

    assert_eq!(
        s.distinct_ids("user-1").await,
        ["anon-1", "anon-2", "user-1"]
    );
    let person = s.person("anon-2").await.unwrap();
    assert_eq!(person.id, store::person_id(s.project_id, "user-1"));
    assert_eq!(
        person.created_at_ms,
        T0 - 600_000,
        "a merge keeps the earlier creation"
    );
    let properties = s.properties("user-1").await;
    assert_eq!(
        properties["plan"], "pro",
        "the identified person's properties win"
    );
    assert_eq!(properties["device"], "phone");
    assert_eq!(Person::all().exec(&mut s.db).await.unwrap().len(), 1);
}

#[tokio::test]
async fn identified_people_are_never_merged_without_merge_dangerously() {
    let mut s = Setup::new().await;
    s.send(
        "$identify",
        "user-1",
        json!({"$anon_distinct_id": "anon-1"}),
        0,
    );
    s.send(
        "$identify",
        "user-2",
        json!({"$anon_distinct_id": "anon-2"}),
        1,
    );
    s.send(
        "$identify",
        "user-1",
        json!({"$anon_distinct_id": "user-2"}),
        2,
    );
    // An identified source and an unknown target: the target gets its own person.
    s.send("$create_alias", "user-3", json!({"alias": "user-2"}), 3);
    s.flush().await;
    assert_eq!(s.distinct_ids("user-1").await, ["anon-1", "user-1"]);
    assert_eq!(s.distinct_ids("user-2").await, ["anon-2", "user-2"]);
    assert_eq!(s.distinct_ids("user-3").await, ["user-3"]);
    assert!(s.person("user-3").await.unwrap().is_identified);

    s.send(
        "$merge_dangerously",
        "user-1",
        json!({"alias": "user-2"}),
        4,
    );
    s.flush().await;
    assert_eq!(
        s.distinct_ids("user-2").await,
        ["anon-1", "anon-2", "user-1", "user-2"]
    );
    assert_eq!(
        s.person("user-2").await.unwrap().id,
        store::person_id(s.project_id, "user-1"),
        "the event's own person survives"
    );
}

#[tokio::test]
async fn alias_attaches_and_placeholder_ids_never_merge() {
    let mut s = Setup::new().await;
    s.send("$pageview", "user-1", json!({}), 0);
    s.send("$create_alias", "user-1", json!({"alias": "backend-42"}), 1);
    s.send(
        "$identify",
        "user-2",
        json!({"$anon_distinct_id": "anonymous"}),
        2,
    );
    s.send(
        "$identify",
        "user-3",
        json!({"$anon_distinct_id": "user-3"}),
        3,
    );
    s.flush().await;
    assert_eq!(s.distinct_ids("user-1").await, ["backend-42", "user-1"]);
    assert!(s.person("user-1").await.unwrap().is_identified);
    // A placeholder or the same ID: no merge, and nobody is marked identified.
    assert_eq!(s.distinct_ids("user-2").await, ["user-2"]);
    assert!(s.person("anonymous").await.is_none());
    assert!(!s.person("user-2").await.unwrap().is_identified);
    assert!(!s.person("user-3").await.unwrap().is_identified);
}

#[tokio::test]
async fn property_updates_follow_posthog() {
    let mut s = Setup::new().await;
    s.send(
        "$pageview",
        "user-1",
        json!({"$current_url": "https://a.example/1", "$set": {"keep": 1, "drop": 1}}),
        0,
    );
    // Only a frequently-changing property changed: not written.
    s.send(
        "$pageview",
        "user-1",
        json!({"$current_url": "https://a.example/2"}),
        1,
    );
    s.flush().await;
    assert_eq!(
        s.properties("user-1").await["$current_url"],
        "https://a.example/1"
    );

    // A real change carries the frequently-changing ones with it; $set_once never overwrites.
    s.send(
        "$pageview",
        "user-1",
        json!({
            "$current_url": "https://a.example/3",
            "$set": {"keep": 2},
            "$set_once": {"keep": 3, "first": "yes"},
            "$unset": ["drop"]
        }),
        2,
    );
    // $exception never touches the person.
    s.send("$exception", "user-1", json!({"$set": {"keep": 4}}), 3);
    s.flush().await;
    let properties = s.properties("user-1").await;
    assert_eq!(properties["$current_url"], "https://a.example/3");
    assert_eq!(properties["$initial_current_url"], "https://a.example/1");
    assert_eq!(properties["keep"], 2);
    assert_eq!(properties["first"], "yes");
    assert!(properties.get("drop").is_none());
}

#[tokio::test]
async fn person_only_events_without_person_processing_are_dropped() {
    let mut s = Setup::new().await;
    s.send(
        "$identify",
        "user-1",
        json!({"$anon_distinct_id": "anon-1", "$process_person_profile": false}),
        0,
    );
    s.send(
        "signed_up",
        "user-1",
        json!({"$process_person_profile": false, "$set": {"a": 1}}),
        1,
    );
    s.flush().await;
    let stored = Event::all().exec(&mut s.db).await.unwrap();
    assert_eq!(
        stored
            .iter()
            .map(|event| event.event.as_str())
            .collect::<Vec<_>>(),
        ["signed_up"]
    );
    let properties: Value = serde_json::from_str(&stored[0].properties).unwrap();
    assert!(
        properties.get("$set").is_none(),
        "personless events lose their person updates"
    );
    assert!(s.person("user-1").await.is_none());
}
