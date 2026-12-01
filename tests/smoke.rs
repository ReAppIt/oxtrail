use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::models::{Event, Project};
use oxtrail::persons::PersonStep;
use tower::ServiceExt;

#[tokio::test]
async fn projects_get_unique_tokens() {
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();

    let first = oxtrail::projects::create(&mut db, "Web").await.unwrap();
    let second = oxtrail::projects::create(&mut db, "Mobile").await.unwrap();

    assert_ne!(first.api_token, second.api_token);
    assert_eq!((first.number, second.number), (1, 2));
    assert!(first.api_token.starts_with("phc_"));
    assert_eq!(first.api_token.len(), 47);
    let found = Project::get_by_api_token(&mut db, &second.api_token)
        .await
        .unwrap();
    assert_eq!(found.name, "Mobile");
    let names: Vec<_> = oxtrail::projects::list(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|project| project.name)
        .collect();
    assert_eq!(names, ["Web", "Mobile"]);
}

#[tokio::test]
async fn writer_stores_batches_and_ignores_repeated_uuids() {
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let project = oxtrail::projects::create(&mut db, "Web").await.unwrap();
    let (writer, task) = EventWriter::start(db.clone(), 10);

    let event = |name: &str, uuid| NewEvent {
        uuid,
        project_id: project.id,
        event: name.to_owned(),
        distinct_id: "user-1".to_owned(),
        timestamp_ms: 1_767_225_600_000,
        received_at_ms: 1_767_225_600_500,
        properties: "{}".to_owned(),
        ip: None,
        person: PersonStep::Personless,
        exception: None,
    };
    let repeated = uuid::Uuid::now_v7();
    writer
        .try_send_all(vec![
            event("$pageview", repeated),
            event("signed_up", uuid::Uuid::now_v7()),
        ])
        .unwrap();
    writer
        .try_send_all(vec![event("$pageview again", repeated)])
        .unwrap();
    drop(writer);
    task.await.unwrap();

    let mut names: Vec<_> = Event::all()
        .exec(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|event| event.event)
        .collect();
    names.sort();
    assert_eq!(names, ["$pageview", "signed_up"]);
}

#[tokio::test]
async fn health_answers_ok() {
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, _task) = EventWriter::start(db.clone(), 10);
    let app = oxtrail::http::router(oxtrail::http::AppState::new(db, events));

    let response = app
        .oneshot(Request::get("/_health").body(Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"ok");
}
