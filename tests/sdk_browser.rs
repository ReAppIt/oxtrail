//! Runs the official posthog-js in Chromium against Oxtrail (tests/sdk/browser.test.ts, through Vite+).
//! Setup: `vp install`, then `vp -C tests/sdk exec playwright install chromium`.

use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::{Event, PersonDistinctId};
use oxtrail::persons::store;
use serde::Deserialize;

#[derive(Deserialize, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Sent {
    uuid: String,
    event: String,
    distinct_id: String,
}

#[tokio::test]
#[ignore = "needs Vite+, the tests/sdk dependencies and Playwright's Chromium"]
async fn posthog_js_events_are_stored() {
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let project = oxtrail::projects::create(&mut db, "Web").await.unwrap();
    let (events, writer) = EventWriter::start(db.clone(), 1_000);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(AppState::new(db.clone(), events));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let sent_file = std::env::temp_dir().join(format!("oxtrail-sent-{}.json", std::process::id()));
    let output = tokio::process::Command::new("vp")
        .args(["test", "run", "--project", "browser"])
        .current_dir("tests/sdk")
        .env("OXTRAIL_HOST", format!("http://{address}"))
        .env("OXTRAIL_TOKEN", &project.api_token)
        .env("OXTRAIL_SENT", &sent_file)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "posthog-js failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut sent: Vec<Sent> = serde_json::from_slice(&std::fs::read(&sent_file).unwrap()).unwrap();
    std::fs::remove_file(&sent_file).unwrap();

    server.abort();
    let _ = server.await;
    writer.await.unwrap();
    let mut stored: Vec<Sent> = Event::all()
        .exec(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|event| Sent {
            uuid: event.uuid.to_string(),
            event: event.event,
            distinct_id: event.distinct_id,
        })
        .collect();
    sent.sort();
    stored.sort();
    assert_eq!(stored, sent, "every event the browser sent is stored once");

    // posthog-js's default: anonymous until identify, which links the anonymous ID to the person.
    let anonymous = &stored
        .iter()
        .find(|event| event.event == "$pageview")
        .unwrap()
        .distinct_id;
    let person = store::find(&mut db, project.id, "user-1")
        .await
        .unwrap()
        .unwrap();
    assert!(person.is_identified);
    let properties: serde_json::Value = serde_json::from_str(&person.properties).unwrap();
    assert_eq!(properties["email"], "user@example.com");
    assert!(properties.get("$initial_browser").is_some(), "{properties}");
    let ids: Vec<String> = PersonDistinctId::filter_by_person_id(person.id)
        .exec(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|link| link.distinct_id)
        .collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert!(ids.contains(anonymous), "{ids:?} lacks {anonymous}");
}
