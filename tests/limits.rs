//! The exposure review's attacks on intake (docs/compat/*.md "Limits"): each is refused cheaply.

use std::io::Write;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::Event;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Setup {
    app: Router,
    db: toasty::Db,
    cookie: String,
    project: String,
    token: String,
    number: i64,
}

impl Setup {
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 1_000);
        let app = router(AppState::new(db.clone(), events));
        let request = Request::post("/api/signup")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "Ann", "email": "ann@example.com", "password": "correct horse battery" })
                    .to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        let mut setup = Self {
            app,
            db,
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: String::new(),
            token: String::new(),
            number: 0,
        };
        let (_, project) = setup
            .json(
                Request::post("/api/projects/"),
                Some(json!({ "name": "Shop" })),
            )
            .await;
        setup.project = project["id"].as_str().unwrap().to_owned();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        setup.number = project["sentry_number"].as_i64().unwrap();
        setup
    }

    /// A dashboard call, signed in.
    async fn json(
        &self,
        request: axum::http::request::Builder,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = request.header(header::COOKIE, &self.cookie);
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let (status, bytes) = self.send(request).await;
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
        )
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Vec<u8>) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    /// Like [`Setup::send`], failing the test past `seconds`.
    async fn within(&self, seconds: u64, request: Request<Body>) -> (StatusCode, String) {
        let (status, bytes) =
            tokio::time::timeout(Duration::from_secs(seconds), self.send(request))
                .await
                .expect("the request took too long");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn events(&self) -> Vec<Event> {
        Event::all().exec(&mut self.db.clone()).await.unwrap()
    }
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn post(path: &str, body: impl Into<Body>) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .unwrap()
}

#[tokio::test]
async fn sentry_item_lengths_past_the_envelope_are_refused() {
    let setup = Setup::new().await;
    let path = format!("/api/{}/envelope/?sentry_key={}", setup.number, setup.token);
    for length in [u64::MAX, u64::MAX / 2, 1_000] {
        let body = format!("{{}}\n{{\"type\":\"event\",\"length\":{length}}}\nabc\n");
        let (status, _) = setup.send(post(&path, body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "length {length}");
    }
}

/// One `$exception` whose stack has `frames` frames `{"filename": "f<i>"}`.
fn exception(token: Option<&str>, frames: usize) -> String {
    let frames: Vec<Value> = (0..frames)
        .map(|i| json!({ "filename": format!("f{i}") }))
        .collect();
    let mut event = json!({
        "event": "$exception",
        "distinct_id": "d",
        "properties": { "$exception_list": [{ "type": "Error", "value": "boom", "stacktrace": { "frames": frames } }] },
    });
    if let Some(token) = token {
        event["api_key"] = json!(token);
    }
    json!([event]).to_string()
}

#[tokio::test]
async fn exception_frames_are_refused_before_their_work() {
    let setup = Setup::new().await;
    // The review's 100k frames without a token took 37 s before answering 401.
    let (status, text) = setup
        .within(5, post("/batch/", exception(None, 100_000)))
        .await;
    assert_eq!(
        (status, text.as_str()),
        (
            StatusCode::UNAUTHORIZED,
            "event submitted without an api_key"
        )
    );
    // Over 1 MiB: refused before its frames are read.
    let (status, _) = setup
        .within(5, post("/batch/", exception(Some(&setup.token), 60_000)))
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    // Within 1 MiB: stored, every frame read once.
    let (status, _) = setup
        .within(5, post("/batch/", exception(Some(&setup.token), 25_000)))
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_token_is_checked_before_the_events() {
    let setup = Setup::new().await;
    // The review's 29 KB of gzip, 30 MB of `[{},{},…]` once decoded, with no token.
    let mut bomb = String::from("[{}");
    bomb.push_str(&",{}".repeat(10_000_000));
    bomb.push(']');
    let (status, text) = setup
        .within(30, post("/batch/", gzip(bomb.as_bytes())))
        .await;
    assert_eq!(
        (status, text.as_str()),
        (
            StatusCode::UNAUTHORIZED,
            "event submitted without an api_key"
        )
    );
    // An unknown project's events are never read: answered as stored, as PostHog answers.
    let unknown = json!({ "api_key": "phc_unknown", "batch": [{}] }).to_string();
    assert_eq!(setup.send(post("/batch/", unknown)).await.0, StatusCode::OK);
    let recording = json!([{ "event": "$snapshot", "api_key": "phc_unknown", "distinct_id": "d",
        "properties": { "$session_id": "s", "$snapshot_data": "not snapshots" } }]);
    assert_eq!(
        setup.send(post("/s/", recording.to_string())).await.0,
        StatusCode::OK
    );
    let logs = Request::post("/i/v1/logs?token=phc_unknown")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("not OTLP"))
        .unwrap();
    assert_eq!(setup.send(logs).await.0, StatusCode::OK);
    let sentry = post(
        &format!("/api/{}/envelope/?sentry_key=phc_unknown", setup.number),
        "not an envelope",
    );
    assert_eq!(setup.send(sentry).await.0, StatusCode::UNAUTHORIZED);
    // A known project's malformed events are still refused.
    let known = json!({ "api_key": setup.token, "batch": [{}] }).to_string();
    assert_eq!(
        setup.send(post("/batch/", known)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert!(setup.events().await.is_empty());
}

#[tokio::test]
async fn list_pages_take_any_number() {
    let setup = Setup::new().await;
    let project = &setup.project;
    for path in [
        format!("/api/projects/{project}/session_recordings/?limit=9223372036854775807"),
        format!(
            "/api/projects/{project}/session_recordings/?limit=9223372036854775807&offset=9223372036854775807"
        ),
        format!("/api/projects/{project}/property_definitions/?offset=18446744073709551615"),
        format!("/api/projects/{project}/event_definitions/?offset=18446744073709551615"),
        format!("/api/projects/{project}/logs/attributes/?offset=18446744073709551615"),
        format!("/api/projects/{project}/logs/values/?key=a&offset=18446744073709551615"),
    ] {
        let (status, body) = setup.json(Request::get(&path), None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
}

#[tokio::test]
async fn sentry_events_are_bounded() {
    let setup = Setup::new().await;
    let path = format!("/api/{}/envelope/?sentry_key={}", setup.number, setup.token);
    let envelope = |event: Value| {
        let event = event.to_string();
        format!(
            "{{}}\n{{\"type\":\"event\",\"length\":{}}}\n{event}\n",
            event.len()
        )
    };
    // Over 1 MiB, as other intake refuses one event.
    let big = json!({ "event_id": uuid::Uuid::now_v7().simple().to_string(),
        "exception": { "values": [{ "type": "Error", "value": "x".repeat(1_100_000) }] } });
    let (status, _) = setup.send(post(&path, envelope(big))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    // Decompressed past the limit: refused, not cut short.
    let bomb = Request::post(&path)
        .header(header::CONTENT_ENCODING, "gzip")
        .body(Body::from(gzip(&vec![b' '; 21 * 1024 * 1024])))
        .unwrap();
    assert_eq!(setup.send(bomb).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    // A user id is a distinct id like any other: NUL replaced, cut to 200 characters.
    let id = format!("a\0{}", "b".repeat(300));
    let event = json!({ "event_id": uuid::Uuid::now_v7().simple().to_string(), "user": { "id": id },
        "exception": { "values": [{ "type": "Error", "value": "boom" }] } });
    let (status, _) = setup.send(post(&path, envelope(event))).await;
    assert_eq!(status, StatusCode::OK);
    let stored = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(event) = setup.events().await.pop() {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(stored.distinct_id.chars().count(), 200);
    assert!(stored.distinct_id.starts_with("a\u{FFFD}b"));
}

#[tokio::test]
async fn recordings_are_dropped_while_recording_is_off() {
    let setup = Setup::new().await;
    let now = jiff::Timestamp::now().as_millisecond();
    let recording = json!([{ "event": "$snapshot", "properties": {
        "token": setup.token, "distinct_id": "d", "$session_id": "s-1",
        "$snapshot_data": [{ "type": 4, "timestamp": now, "data": { "href": "https://shop.example/" } }]
    } }])
    .to_string();
    let list = format!("/api/projects/{}/session_recordings/", setup.project);
    // Off by default: answered as stored, as PostHog answers, and dropped.
    assert_eq!(
        setup.send(post("/s/", recording.clone())).await.0,
        StatusCode::OK
    );
    assert_eq!(
        setup.json(Request::get(&list), None).await.1["results"],
        json!([])
    );
    let (status, _) = setup
        .json(
            Request::patch(format!("/api/projects/{}/", setup.project)),
            Some(json!({ "session_recording_opt_in": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(setup.send(post("/s/", recording)).await.0, StatusCode::OK);
    let (_, listed) = setup.json(Request::get(&list), None).await;
    assert_eq!(listed["results"][0]["id"], "s-1");
}

#[tokio::test]
async fn person_properties_stop_growing_at_the_limit() {
    let setup = Setup::new().await;
    // The review's bloat: events each setting hundreds of new 1 KB properties on one person.
    for round in 0..6 {
        let set: serde_json::Map<String, Value> = (0..500)
            .map(|i| (format!("k{round}_{i}"), json!("v".repeat(1_000))))
            .collect();
        let body = json!({ "api_key": setup.token, "batch": [{ "event": "$set", "distinct_id": "bloat",
            "properties": { "$set": set } }] });
        let (status, _) = setup.send(post("/batch/", body.to_string())).await;
        assert_eq!(status, StatusCode::OK, "round {round}");
    }
    let stored = tokio::time::timeout(Duration::from_secs(10), async {
        while setup.events().await.len() < 6 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(stored.is_ok(), "the events weren't stored");
    let people = oxtrail::models::Person::all()
        .exec(&mut setup.db.clone())
        .await
        .unwrap();
    assert_eq!(people.len(), 1);
    assert!(
        people[0].properties.len() <= 655_360,
        "{} bytes",
        people[0].properties.len()
    );
    // The first fits; the next would pass the limit, so they aren't applied.
    assert!(people[0].properties.contains("k0_0"));
    assert!(!people[0].properties.contains("k1_0"));
}
