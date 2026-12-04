//! Runs the official posthog-js in Chromium against Oxtrail (tests/sdk/browser.test.ts, through Vite+).
//! Setup: `vp install`, then `vp -C tests/sdk exec playwright install chromium`.

use oxtrail::flags::store::{self as flags, NewFlag};
use oxtrail::flags::validate::Rules;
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
        .args([
            "test",
            "run",
            "--project",
            "browser",
            "-t",
            "posthog-js events reach Oxtrail",
        ])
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

/// PostHog's consistency flags, as tests/sdk/*.test.ts expect them.
async fn consistency_flags(db: &mut toasty::Db, project: uuid::Uuid) {
    for (key, filters) in [
        (
            "simple-flag",
            serde_json::json!({"groups": [{"properties": [], "rollout_percentage": 45}],
                "payloads": {"true": "{\"limit\": 5}"}}),
        ),
        (
            "multivariate-flag",
            serde_json::json!({"groups": [{"properties": [], "rollout_percentage": 55}],
                "multivariate": {"variants": [
                    {"key": "first-variant", "rollout_percentage": 50},
                    {"key": "second-variant", "rollout_percentage": 20},
                    {"key": "third-variant", "rollout_percentage": 20},
                    {"key": "fourth-variant", "rollout_percentage": 5},
                    {"key": "fifth-variant", "rollout_percentage": 5}]},
                "payloads": {"second-variant": "\"blue\""}}),
        ),
    ] {
        let new = NewFlag {
            key: key.to_owned(),
            filters,
            ..NewFlag::default()
        };
        flags::create(db, project, new, Rules::All).await.unwrap();
    }
}

/// `$feature_flag_called` events stored: `(flag, response)`.
async fn flag_calls(db: &mut toasty::Db) -> Vec<(String, serde_json::Value)> {
    let mut calls: Vec<(String, serde_json::Value)> = Event::all()
        .exec(db)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.event == "$feature_flag_called")
        .map(|event| {
            let properties: serde_json::Value = serde_json::from_str(&event.properties).unwrap();
            (
                properties["$feature_flag"].as_str().unwrap().to_owned(),
                properties["$feature_flag_response"].clone(),
            )
        })
        .collect();
    calls.sort_by(|a, b| a.0.cmp(&b.0));
    calls.dedup();
    calls
}

#[tokio::test]
#[ignore = "needs Vite+, the tests/sdk dependencies and Playwright's Chromium"]
async fn posthog_js_reads_flags_from_oxtrail() {
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let project = oxtrail::projects::create(&mut db, "Web").await.unwrap();
    consistency_flags(&mut db, project.id).await;
    let (events, writer) = EventWriter::start(db.clone(), 1_000);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(AppState::new(db.clone(), events));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let output = tokio::process::Command::new("vp")
        .args([
            "test",
            "run",
            "--project",
            "browser",
            "-t",
            "posthog-js reads flags",
        ])
        .current_dir("tests/sdk")
        .env("OXTRAIL_HOST", format!("http://{address}"))
        .env("OXTRAIL_TOKEN", &project.api_token)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "posthog-js failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    server.abort();
    let _ = server.await;
    writer.await.unwrap();
    let calls = flag_calls(&mut db).await;
    assert!(
        calls.contains(&(
            "multivariate-flag".to_owned(),
            serde_json::json!("second-variant")
        )),
        "{calls:?}"
    );
}
