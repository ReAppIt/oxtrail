//! Session replay over HTTP: recordings in at `/s/`, PostHog's session recordings API out.

use std::io::Write;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Setup {
    app: Router,
    cookie: String,
    project: String,
    token: String,
}

impl Setup {
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10);
        let app = router(AppState::new(db, events));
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
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: String::new(),
            token: String::new(),
        };
        let (_, project) = setup
            .send(
                Request::post("/api/projects/"),
                Some(json!({ "name": "Shop" })),
            )
            .await;
        setup.project = project["id"].to_string();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        setup
    }

    async fn send(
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
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
        )
    }

    async fn raw(
        &self,
        request: axum::http::request::Builder,
        body: Vec<u8>,
    ) -> (StatusCode, String) {
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn path(&self, rest: &str) -> String {
        format!("/api/projects/{}/session_recordings/{rest}", self.project)
    }
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// posthog-js's `cv: "2024-10"` encoding: gzip bytes as a one-char-per-byte string.
fn packed(value: &Value) -> String {
    gzip(value.to_string().as_bytes())
        .into_iter()
        .map(char::from)
        .collect()
}

#[tokio::test]
async fn recordings_in_and_out() {
    let setup = Setup::new().await;
    let now = jiff::Timestamp::now().as_millisecond();

    // Recording is off until the project turns it on.
    let config_path = format!("/array/{}/config", setup.token);
    let (_, config) = setup.send(Request::get(&config_path), None).await;
    assert_eq!(config["sessionRecording"], false);
    let (status, project) = setup
        .send(
            Request::patch(format!("/api/projects/{}/", setup.project)),
            Some(json!({ "session_recording_opt_in": true })),
        )
        .await;
    assert_eq!(
        (status, &project["session_recording_opt_in"]),
        (StatusCode::OK, &json!(true))
    );
    let (_, config) = setup.send(Request::get(&config_path), None).await;
    assert_eq!(config["sessionRecording"]["endpoint"], "/s/");
    assert_eq!(
        config["sessionRecording"]["consoleLogRecordingEnabled"],
        true
    );

    // posthog-js: a gzipped array as text/plain, token and distinct id inside properties.
    let web = json!([{
        "event": "$snapshot",
        "properties": {
            "token": setup.token, "distinct_id": "visitor-1", "$session_id": "s-web", "$window_id": "w-1",
            "$lib": "web", "$snapshot_bytes": 100,
            "$snapshot_data": [
                { "type": 4, "timestamp": now - 9_000, "data": { "href": "https://shop.example/", "width": 1280, "height": 720 } },
                { "type": 2, "timestamp": now - 8_990, "cv": "2024-10", "data": packed(&json!({ "node": { "type": 0 } })) },
                { "type": 3, "timestamp": now - 8_000, "data": { "source": 1, "positions": [] } },
                { "type": 3, "timestamp": now - 7_000, "data": { "source": 2, "type": 2, "id": 5 } },
                { "type": 3, "timestamp": now - 6_500, "data": { "source": 5, "text": "a", "id": 6 } },
                { "type": 6, "timestamp": now - 6_000, "data": { "plugin": "rrweb/console@1", "payload": { "level": "error", "payload": ["\"Payment failed\""] } } }
            ]
        },
        "sent_at": jiff::Timestamp::now().to_string()
    }]);
    let (status, body) = setup
        .raw(
            Request::post("/s/").header(header::CONTENT_TYPE, "text/plain"),
            gzip(web.to_string().as_bytes()),
        )
        .await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, r#"{"status":"Ok"}"#)
    );
    let second = json!([{ "event": "$snapshot", "properties": {
        "token": setup.token, "distinct_id": "visitor-1", "$session_id": "s-web", "$window_id": "w-1",
        "$snapshot_data": [{ "type": 3, "timestamp": now - 5_000, "data": { "source": 2, "type": 2, "id": 5 } }]
    } }]);
    let (status, _) = setup
        .raw(Request::post("/s/"), gzip(second.to_string().as_bytes()))
        .await;
    assert_eq!(status, StatusCode::OK);

    // posthog-ios and posthog-android: top-level api_key, Content-Encoding gzip, screenshots.
    let mobile = json!([{
        "event": "$snapshot", "api_key": setup.token, "distinct_id": "phone-1",
        "properties": { "$snapshot_source": "mobile", "$session_id": "s-mobile", "$window_id": "s-mobile",
            "$lib": "posthog-ios", "$snapshot_data": [
                { "type": 4, "timestamp": now - 3_000, "data": { "href": "HomeViewController", "width": 402, "height": 874 } },
                { "type": 2, "timestamp": now - 3_000, "data": { "initialOffset": { "top": 0, "left": 0 },
                    "wireframes": [{ "id": 1, "x": 0, "y": 0, "width": 402, "height": 874, "type": "screenshot", "base64": "data:image/webp;base64,AAAA" }] } },
                { "type": 3, "timestamp": now - 2_000, "data": { "source": 2, "type": 9, "id": 0, "x": 10, "y": 20, "pointerType": 2 } }
            ] }
    }]);
    let (status, _) = setup
        .raw(
            Request::post("/s/")
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .header(header::CONTENT_ENCODING, "gzip"),
            gzip(mobile.to_string().as_bytes()),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Refusals as PostHog's capture words them; an unknown token is accepted and dropped.
    let (status, body) = setup
        .raw(
            Request::post("/s/"),
            json!([{ "event": "$snapshot", "api_key": setup.token, "distinct_id": "d", "properties": { "$snapshot_data": [] } }])
                .to_string()
                .into_bytes(),
        )
        .await;
    assert_eq!(
        (status, body.as_str()),
        (
            StatusCode::BAD_REQUEST,
            "replay event submitted without session id"
        )
    );
    let (status, _) = setup
        .raw(
            Request::post("/s/"),
            json!([{ "event": "$snapshot", "api_key": "phc_unknown", "distinct_id": "d",
                "properties": { "$session_id": "s-ghost", "$snapshot_data": [{ "type": 4, "timestamp": now, "data": {} }] } }])
            .to_string()
            .into_bytes(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // The list, newest first, with PostHog's fields.
    let (status, list) = setup.send(Request::get(setup.path("")), None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["version"], 4);
    assert_eq!(list["has_next"], false);
    let ids: Vec<&str> = list["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["s-mobile", "s-web"]);
    let web = &list["results"][1];
    assert_eq!(web["distinct_id"], "visitor-1");
    assert_eq!(web["start_url"], "https://shop.example/");
    assert_eq!(
        (web["click_count"].as_i64(), web["keypress_count"].as_i64()),
        (Some(2), Some(1))
    );
    assert_eq!(
        (
            web["mouse_activity_count"].as_i64(),
            web["console_error_count"].as_i64()
        ),
        (Some(3), Some(1))
    );
    assert_eq!(web["recording_duration"], 4);
    // Active from the first mouse move through the console log within 5 s: 2.0 s, plus 1 ms for the lone click.
    assert_eq!(web["active_seconds"], 2);
    assert_eq!(web["snapshot_source"], "web");
    assert_eq!(web["viewed"], false);
    assert_eq!(web["person"]["distinct_ids"], json!(["visitor-1"]));
    assert!(web["person"]["uuid"].is_string());
    let mobile = &list["results"][0];
    assert_eq!(
        (
            mobile["snapshot_source"].as_str(),
            mobile["snapshot_library"].as_str()
        ),
        (Some("mobile"), Some("posthog-ios"))
    );
    assert_eq!(
        (mobile["start_url"].as_str(), mobile["click_count"].as_i64()),
        (Some("HomeViewController"), Some(1))
    );

    // Filters, ordering and paging.
    let (_, clicked) = setup
        .send(
            Request::get(setup.path(&format!(
                "?properties={}&order=click_count&order_direction=ASC",
                urlencode(&json!([{ "type": "recording", "key": "click_count", "operator": "gt", "value": 0 }]))
            ))),
            None,
        )
        .await;
    let ids: Vec<&str> = clicked["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["s-mobile", "s-web"]);
    let (_, first) = setup.send(Request::get(setup.path("?limit=1")), None).await;
    assert_eq!(
        (
            first["has_next"].as_bool(),
            first["results"][0]["id"].as_str()
        ),
        (Some(true), Some("s-mobile"))
    );
    let cursor = first["next_cursor"].as_str().unwrap();
    let (_, next) = setup
        .send(
            Request::get(setup.path(&format!("?limit=1&after={}", urlencode(&json!(cursor))))),
            None,
        )
        .await;
    assert_eq!(
        (
            next["has_next"].as_bool(),
            next["results"][0]["id"].as_str()
        ),
        (Some(false), Some("s-web"))
    );
    let (status, unknown) = setup
        .send(Request::get(setup.path("?nonsense=1")), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{unknown}");

    // The MCP server's RecordingsQuery.
    let (status, answer) = setup
        .send(
            Request::post(format!("/api/environments/{}/query/", setup.project)),
            Some(json!({ "query": { "kind": "RecordingsQuery", "date_from": "-3d", "limit": 10, "distinct_ids": ["phone-1"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["results"][0]["id"], "s-mobile");
    assert_eq!(answer["next_cursor"], Value::Null);
    // An event property filter, which the MCP server's list tool offers, is refused clearly.
    for filter in [
        json!({ "type": "event", "key": "$browser", "value": ["Chrome"], "operator": "exact" }),
        json!({ "key": "$browser", "value": ["Chrome"], "operator": "exact" }),
    ] {
        let (status, answer) = setup
            .send(
                Request::post(format!("/api/projects/{}/query/", setup.project)),
                Some(json!({ "query": { "kind": "RecordingsQuery", "properties": [filter] } })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(
            answer["detail"],
            "Oxtrail doesn't filter recordings by event properties yet: use recording or person properties."
        );
    }

    // One recording, marked viewed.
    let (status, _) = setup
        .send(
            Request::patch(setup.path("s-web/")),
            Some(json!({ "viewed": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, recording) = setup.send(Request::get(setup.path("s-web/")), None).await;
    assert_eq!(
        (
            recording["viewed"].as_bool(),
            recording["activity_score"].is_null()
        ),
        (Some(true), true)
    );
    let (_, viewed) = setup
        .send(Request::get(setup.path("s-web/viewed/")), None)
        .await;
    assert_eq!(viewed, json!({ "viewed": true, "other_viewers": 0 }));
    let (status, _) = setup.send(Request::get(setup.path("s-none/")), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Snapshots: a block per request, then its JSON lines of [windowId, event].
    let (_, sources) = setup
        .send(Request::get(setup.path("s-web/snapshots/")), None)
        .await;
    let sources = sources["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(
        (
            sources[0]["source"].as_str(),
            sources[1]["blob_key"].as_str()
        ),
        (Some("blob_v2"), Some("1"))
    );
    let (status, lines) = setup
        .raw(
            Request::get(
                setup.path("s-web/snapshots/?source=blob_v2&start_blob_key=0&end_blob_key=1"),
            )
            .header(header::COOKIE, &setup.cookie),
            Vec::new(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let lines: Vec<Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 7);
    assert_eq!(lines[0][0], "w-1");
    assert_eq!(lines[1][1]["cv"], "2024-10");
    let (status, _) = setup
        .raw(
            Request::get(
                setup.path("s-web/snapshots/?source=blob_v2&start_blob_key=0&end_blob_key=5"),
            )
            .header(header::COOKIE, &setup.cookie),
            Vec::new(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, logs) = setup
        .send(Request::get(setup.path("s-web/console_logs/")), None)
        .await;
    assert_eq!(logs["results"][0]["level"], "error");
    assert_eq!(logs["results"][0]["message"], "\"Payment failed\"");
    assert_eq!(logs["has_more"], false);

    // Deleting.
    let (status, _) = setup
        .send(Request::delete(setup.path("s-web/")), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = setup.send(Request::get(setup.path("s-web/")), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, bulk) = setup
        .send(
            Request::post(setup.path("bulk_delete/")),
            Some(json!({ "session_recording_ids": ["s-mobile", "s-none"] })),
        )
        .await;
    assert_eq!(bulk["deleted_count"], 1);
    assert_eq!(bulk["failed_ids"], json!(["s-none"]));
}

fn urlencode(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    form_urlencoded::byte_serialize(text.as_bytes()).collect()
}
