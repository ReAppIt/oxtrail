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
        Self::with(|_| {}).await
    }

    async fn with(configure: impl FnOnce(&mut AppState)) -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 1_000);
        let mut state = AppState::new(db.clone(), events);
        configure(&mut state);
        let app = router(state);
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
        setup.project = project["id"].to_string();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        setup.number = project["id"].as_i64().unwrap();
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

/// `count` events for `token` with `bytes` of padding each, as one `/batch/` body.
fn padded_batch(token: &str, count: usize, bytes: usize) -> String {
    let events: Vec<Value> = (0..count)
        .map(|i| {
            json!({ "event": format!("padded {i}"), "distinct_id": "d",
            "properties": { "pad": "x".repeat(bytes) } })
        })
        .collect();
    json!({ "api_key": token, "batch": events }).to_string()
}

#[tokio::test]
async fn request_bodies_in_flight_share_one_budget() {
    let setup = Setup::with(|state| {
        state.in_flight = oxtrail::intake::budget::Budget::new(2 * 1024 * 1024);
    })
    .await;
    // A slow sender holds most of the budget with a body it doesn't finish.
    let held = 1_900 * 1024;
    let (mut sender, body) = http_body_util::channel::Channel::<axum::body::Bytes>::new(4);
    let slow = tokio::spawn(
        setup.app.clone().oneshot(
            Request::post("/flags/?v=2")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, held + 2)
                .body(Body::new(body))
                .unwrap(),
        ),
    );
    sender
        .send_data(axum::body::Bytes::from(vec![b' '; held]))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let second = padded_batch(&setup.token, 1, 200 * 1024);
    let (status, text) = setup.within(10, post("/batch/", second.clone())).await;
    assert_eq!(
        (status, text.as_str()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "transient error, please retry"
        )
    );

    sender
        .send_data(axum::body::Bytes::from_static(b"{}"))
        .await
        .unwrap();
    drop(sender);
    let finished = slow.await.unwrap().unwrap();
    // Decoding its body counts too, and doesn't fit beside the body; flags answer the 504 the SDKs retry.
    assert_eq!(finished.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(
        setup.within(10, post("/batch/", second)).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn decoded_bytes_count_against_the_budget() {
    let setup = Setup::with(|state| {
        state.in_flight = oxtrail::intake::budget::Budget::new(2 * 1024 * 1024);
    })
    .await;
    // A bomb: 4 MiB of valid events from a few KB of gzip, past the budget but not the limits.
    let bomb = gzip(padded_batch(&setup.token, 8, 512 * 1024).as_bytes());
    assert!(bomb.len() < 64 * 1024);
    let (status, _) = setup.within(30, post("/batch/", bomb.clone())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(setup.events().await.is_empty());
    let recording = gzip(
        json!([{ "event": "$snapshot", "properties": { "token": setup.token, "distinct_id": "d",
            "$session_id": "s", "$window_id": "w", "$snapshot_data": [
                { "type": 4, "timestamp": 1, "data": { "href": "x".repeat(3 * 1024 * 1024) } }] } }])
        .to_string()
        .as_bytes(),
    );
    let (status, _) = setup.within(30, post("/s/", recording)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let roomy = Setup::new().await;
    let bomb = gzip(padded_batch(&roomy.token, 8, 512 * 1024).as_bytes());
    assert_eq!(
        roomy.within(30, post("/batch/", bomb)).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn only_flags_and_decide_answer_a_spent_budget_with_the_504_sdks_retry() {
    let setup = Setup::with(|state| {
        state.in_flight = oxtrail::intake::budget::Budget::new(16 * 1024);
    })
    .await;
    let surveys = format!("/api/surveys/?token={}", setup.token);
    assert_eq!(
        setup.within(10, post(&surveys, "{}")).await.0,
        StatusCode::OK
    );
    let large = json!({ "token": setup.token, "distinct_id": "d", "pad": "x".repeat(32 * 1024) })
        .to_string();
    for (path, status) in [
        ("/flags/?v=2", StatusCode::GATEWAY_TIMEOUT),
        ("/decide/?v=4", StatusCode::GATEWAY_TIMEOUT),
        (surveys.as_str(), StatusCode::SERVICE_UNAVAILABLE),
        ("/batch/", StatusCode::SERVICE_UNAVAILABLE),
        ("/e/", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        assert_eq!(
            setup.within(10, post(path, large.clone())).await.0,
            status,
            "{path}"
        );
    }
}

#[tokio::test]
async fn property_names_are_kept_from_every_event_whatever_its_size() {
    let setup = Setup::new().await;
    let old = json!({ "api_key": setup.token, "batch": [{ "event": "old", "distinct_id": "d",
        "timestamp": "2026-01-01T00:00:00Z", "properties": { "old_key": 1 } }] });
    assert_eq!(
        setup.send(post("/batch/", old.to_string())).await.0,
        StatusCode::OK
    );
    // The review's suspicion, when names came from a sample of events: the newest events near the
    // 1 MiB limit filled it. Stored definitions keep every name and read no events.
    for _ in 0..5 {
        let (status, _) = setup
            .send(post("/batch/", padded_batch(&setup.token, 8, 1_000_000)))
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let stored = tokio::time::timeout(Duration::from_secs(30), async {
        while setup.events().await.len() < 41 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(stored.is_ok(), "the events weren't stored");
    let path = format!(
        "/api/projects/{}/property_definitions/?type=event",
        setup.project
    );
    let (status, definitions) = setup.json(Request::get(&path), None).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = definitions["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|definition| definition["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"pad"), "{names:?}");
    assert!(names.contains(&"old_key"), "{names:?}");
}

#[tokio::test]
async fn a_body_declared_past_every_limit_is_refused_unread() {
    let setup = Setup::new().await;
    // It never sends a byte: the answer comes from its Content-Length alone.
    let (_sender, body) = http_body_util::channel::Channel::<axum::body::Bytes>::new(1);
    let request = Request::post("/batch/")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, 30 * 1024 * 1024)
        .body(Body::new(body))
        .unwrap();
    let (status, _) = setup.within(5, request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}
