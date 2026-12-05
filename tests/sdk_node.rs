//! Runs the official posthog-node SDK against Oxtrail (tests/sdk/node.test.ts, through Vite+).
//! Setup: `vp install`.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::flags::store::{self as flags, NewFlag};
use oxtrail::flags::validate::Rules;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::{Event, PersonDistinctId};
use oxtrail::persons::store;
use serde_json::{Value, json};
use tower::ServiceExt;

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

/// `method path` as the signed-in user (`cookie`); answers the status and the JSON body.
async fn api(
    app: &Router,
    cookie: &str,
    method: Method,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie)
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
#[ignore = "needs Vite+ and the tests/sdk dependencies"]
async fn posthog_node_evaluates_locally_as_flags_does() {
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, writer) = EventWriter::start(db.clone(), 1_000);
    let app = router(AppState::new(db.clone(), events));
    let signup =
        json!({"name": "Ann", "email": "ann@example.com", "password": "correct horse battery"});
    let request = Request::post("/api/signup")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(signup.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();
    let (_, project) = api(
        &app,
        &cookie,
        Method::POST,
        "/api/projects/",
        json!({"name": "Node"}),
    )
    .await;
    let (id, token) = (
        project["id"].to_string(),
        project["api_token"].as_str().unwrap().to_owned(),
    );

    let group = json!({"api_key": token, "batch": [{"event": "$groupidentify", "distinct_id": "seed",
        "properties": {"$group_type": "company", "$group_key": "acme", "$group_set": {"plan": "pro"}}}]});
    assert_eq!(
        api(&app, &cookie, Method::POST, "/batch/", group).await.0,
        StatusCode::OK
    );
    let types = format!("/api/projects/{id}/groups_types/");
    for _ in 0..250 {
        let (_, listed) = api(&app, &cookie, Method::GET, &types, Value::Null).await;
        if listed.as_array().is_some_and(|types| !types.is_empty()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let created = format!("/api/projects/{id}/feature_flags/");
    let create = async |flag: Value| {
        let (status, flag) = api(&app, &cookie, Method::POST, &created, flag).await;
        assert_eq!(status, StatusCode::CREATED, "{flag}");
        flag["id"].as_i64().unwrap()
    };
    let person = create(json!({"key": "person-flag", "filters": {
        "groups": [
            {"properties": [{"key": "email", "type": "person", "operator": "icontains", "value": "@example.com"}],
                "rollout_percentage": 70},
            {"properties": [{"key": "age", "type": "person", "operator": "gte", "value": 40}],
                "rollout_percentage": 40, "variant": "control"}],
        "multivariate": {"variants": [{"key": "control", "rollout_percentage": 50},
            {"key": "test", "rollout_percentage": 30}, {"key": "other", "rollout_percentage": 20}]}}}))
    .await;
    create(
        json!({"key": "group-flag", "filters": {"aggregation_group_type_index": 0, "groups": [
        {"properties": [{"key": "plan", "type": "group", "group_type_index": 0, "operator": "exact",
            "value": ["pro", "enterprise"]}], "rollout_percentage": 60},
        {"properties": [{"key": "seats", "type": "group", "group_type_index": 0, "operator": "gt",
            "value": "80"}], "rollout_percentage": 100}]}}),
    )
    .await;
    create(json!({"key": "depends-on-person", "filters": {"groups": [{"properties": [{"key": person.to_string(),
        "type": "flag", "operator": "flag_evaluates_to", "value": "test"}], "rollout_percentage": 100}]}}))
    .await;
    create(
        json!({"key": "continuity-flag", "ensure_experience_continuity": true,
        "filters": {"groups": [{"properties": [], "rollout_percentage": 50}]}}),
    )
    .await;
    let (status, key) = api(
        &app,
        &cookie,
        Method::POST,
        "/api/personal_api_keys/",
        json!({"label": "node"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{key}");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let output = tokio::process::Command::new("vp")
        .args([
            "test",
            "run",
            "--project",
            "node",
            "-t",
            "posthog-node evaluates locally",
            "--silent=false",
        ])
        .current_dir("tests/sdk")
        .env("OXTRAIL_HOST", format!("http://{address}"))
        .env("OXTRAIL_TOKEN", &token)
        .env("OXTRAIL_PERSONAL_KEY", key["value"].as_str().unwrap())
        .output()
        .await
        .unwrap();
    println!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "posthog-node failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    server.abort();
    let _ = server.await;
    writer.await.unwrap();
}
