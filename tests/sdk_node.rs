//! Runs the official posthog-node SDK against Oxtrail (tests/sdk/node.test.ts, through Vite+).
//! Setup: `vp install`.

use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::Event;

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
        .args(["test", "run", "--project", "node"])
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
}
