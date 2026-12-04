//! Runs the official posthog-node SDK against Oxtrail (tests/sdk/node.test.ts, through Vite+).
//! Setup: `vp install`.

use oxtrail::flags::store::{self as flags, NewFlag};
use oxtrail::flags::validate::Rules;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::{Event, PersonDistinctId};
use oxtrail::persons::store;

#[tokio::test]
#[ignore = "needs Vite+ and the tests/sdk dependencies"]
async fn posthog_node_events_are_stored() {
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let project = oxtrail::projects::create(&mut db, "Node").await.unwrap();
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
            "node",
            "-t",
            "posthog-node events reach Oxtrail",
        ])
        .current_dir("tests/sdk")
        .env("OXTRAIL_HOST", format!("http://{address}"))
        .env("OXTRAIL_TOKEN", &project.api_token)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "posthog-node failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    server.abort();
    let _ = server.await;
    writer.await.unwrap();
    let mut stored: Vec<_> = Event::all()
        .exec(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|event| (event.event, event.distinct_id))
        .collect();
    stored.sort();
    assert_eq!(
        stored,
        [
            ("$create_alias".to_owned(), "user-1".to_owned()),
            ("$identify".to_owned(), "user-1".to_owned()),
            ("$pageview".to_owned(), "user-1".to_owned()),
            ("signed_up".to_owned(), "user-1".to_owned()),
        ]
    );

    // identify set the email; alias attached the other ID and identified the person.
    let person = store::find(&mut db, project.id, "user-1")
        .await
        .unwrap()
        .unwrap();
    assert!(person.is_identified);
    let properties: serde_json::Value = serde_json::from_str(&person.properties).unwrap();
    assert_eq!(properties["email"], "user@example.com");
    assert_eq!(properties["$initial_current_url"], "https://example.com/");
    let mut ids: Vec<String> = PersonDistinctId::filter_by_person_id(person.id)
        .exec(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|link| link.distinct_id)
        .collect();
    ids.sort();
    assert_eq!(ids, ["anonymous-1", "user-1"]);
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
#[ignore = "needs Vite+ and the tests/sdk dependencies"]
async fn posthog_node_reads_flags_from_oxtrail() {
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let project = oxtrail::projects::create(&mut db, "Node").await.unwrap();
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
            "node",
            "-t",
            "posthog-node reads flags",
        ])
        .current_dir("tests/sdk")
        .env("OXTRAIL_HOST", format!("http://{address}"))
        .env("OXTRAIL_TOKEN", &project.api_token)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "posthog-node failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    server.abort();
    let _ = server.await;
    writer.await.unwrap();
    let calls = flag_calls(&mut db).await;
    assert!(
        calls.contains(&("simple-flag".to_owned(), serde_json::json!(true))),
        "{calls:?}"
    );
    assert!(
        calls.contains(&(
            "multivariate-flag".to_owned(),
            serde_json::json!("second-variant")
        )),
        "{calls:?}"
    );
}
