//! Recordings found by the events of their sessions and by their console logs, as PostHog's list finds them.

use std::io::Write;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::persons;
use serde_json::{Value, json};
use tower::ServiceExt;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;

struct Setup {
    app: Router,
    db: toasty::Db,
    cookie: String,
    project: String,
    project_id: uuid::Uuid,
    token: String,
    now: i64,
}

impl Setup {
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10);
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
            project_id: uuid::Uuid::nil(),
            token: String::new(),
            now: oxtrail::clock::now_ms(),
        };
        let (_, project) = setup
            .send("POST", "/api/projects/", json!({ "name": "Shop" }))
            .await;
        setup.project = project["id"].to_string();
        setup.project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        let path = format!("/api/projects/{}/", setup.project);
        let (status, _) = setup
            .send("PATCH", &path, json!({ "session_recording_opt_in": true }))
            .await;
        assert_eq!(status, StatusCode::OK);

        let now = setup.now;
        // (session, event, properties, when): s1 shops, s2 browses in Safari, s3 buys from the app.
        setup
            .events(&[
                (
                    "s1",
                    "$pageview",
                    json!({ "$browser": "Chrome" }),
                    now - 10 * MINUTE,
                ),
                (
                    "s1",
                    "add_to_cart",
                    json!({ "price": 12, "$browser": "Chrome" }),
                    now - 9 * MINUTE,
                ),
                ("s1", "early", json!({}), now - 20 * HOUR),
                ("s1", "too_early", json!({}), now - 30 * HOUR),
                (
                    "s2",
                    "$pageview",
                    json!({ "$browser": "Safari" }),
                    now - 8 * MINUTE,
                ),
                ("s2", "scrolled", json!({}), now - 8 * MINUTE + 1000),
                (
                    "s3",
                    "add_to_cart",
                    json!({ "price": 30 }),
                    now - 7 * MINUTE,
                ),
                (
                    "s3",
                    "purchase",
                    json!({ "price": 30 }),
                    now - 7 * MINUTE + 1000,
                ),
            ])
            .await;
        let warn = json!({ "plugin": "rrweb/console@1", "payload": { "level": "warn", "payload": ["Cart is slow", 3] } });
        setup
            .record(
                "s1",
                "web",
                now - 10 * MINUTE,
                &[warn.clone(), warn, json!({ "plugin": "rrweb/console@1", "payload": { "level": "error", "payload": ["Payment failed"] } })],
            )
            .await;
        setup
            .record(
                "s2",
                "web",
                now - 8 * MINUTE,
                &[json!({ "plugin": "rrweb/console@1", "payload": { "level": "log", "payload": ["hello"] } })],
            )
            .await;
        setup
            .record("s3", "posthog-react-native", now - 7 * MINUTE, &[])
            .await;
        setup
    }

    async fn events(&self, events: &[(&str, &str, Value, i64)]) {
        let (writer, task) = EventWriter::start(self.db.clone(), 1_000);
        let batch = events
            .iter()
            .map(|(session, event, properties, at)| {
                let mut properties = properties.as_object().unwrap().clone();
                properties.insert("$session_id".into(), json!(session));
                let person = persons::prepare(event, &mut properties);
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: self.project_id,
                    event: (*event).to_owned(),
                    distinct_id: "u1".to_owned(),
                    timestamp_ms: *at,
                    received_at_ms: *at,
                    properties: Value::Object(properties).to_string(),
                    ip: None,
                    person,
                    exception: None,
                }
            })
            .collect();
        writer.try_send_all(batch).unwrap();
        drop(writer);
        task.await.unwrap();
    }

    /// A recording of `session` a minute long from `start`, with these console plugin events.
    async fn record(&self, session: &str, lib: &str, start: i64, console: &[Value]) {
        let mut data = vec![
            json!({ "type": 4, "timestamp": start, "data": { "href": "https://shop.example/", "width": 800, "height": 600 } }),
            json!({ "type": 2, "timestamp": start + 10, "data": { "node": { "type": 0, "id": 1, "childNodes": [] } } }),
            json!({ "type": 3, "timestamp": start + MINUTE, "data": { "source": 2, "type": 2, "id": 5 } }),
        ];
        for (at, plugin) in console.iter().enumerate() {
            data.push(json!({ "type": 6, "timestamp": start + 1000 + at as i64, "data": plugin }));
        }
        let body = json!([{
            "event": "$snapshot",
            "properties": {
                "token": self.token,
                "distinct_id": "u1",
                "$session_id": session,
                "$window_id": "w",
                "$lib": lib,
                "$snapshot_data": data,
            },
        }]);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(body.to_string().as_bytes()).unwrap();
        let request = Request::post("/s/")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(gzip.finish().unwrap()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn send(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The sessions a `RecordingsQuery` with `filters` lists, sorted, or its error.
    async fn found(&self, filters: Value) -> Result<Vec<String>, Value> {
        let mut query = json!({ "kind": "RecordingsQuery", "date_from": "-1h" });
        query
            .as_object_mut()
            .unwrap()
            .extend(filters.as_object().unwrap().clone());
        let path = format!("/api/projects/{}/query/", self.project);
        let (status, body) = self.send("POST", &path, json!({ "query": query })).await;
        if status != StatusCode::OK {
            return Err(body);
        }
        let mut sessions: Vec<String> = body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|recording| recording["id"].as_str().unwrap().to_owned())
            .collect();
        sessions.sort();
        Ok(sessions)
    }

    async fn console_rows(&self, session: &str) -> Vec<(String, String)> {
        let rows = toasty::sql::query(
            "SELECT CAST(level AS TEXT), CAST(message AS TEXT) FROM recording_console_logs \
             WHERE session_id = ?1 ORDER BY id",
        )
        .bind(session.to_owned())
        .column_types([toasty::stmt::Type::String, toasty::stmt::Type::String])
        .exec(&mut self.db.clone())
        .await
        .unwrap();
        rows.into_iter()
            .map(|row| match row {
                toasty::stmt::Value::Record(record) => {
                    let text = |at: usize| match &record.fields[at] {
                        toasty::stmt::Value::String(text) => text.clone(),
                        other => panic!("{other:?}"),
                    };
                    (text(0), text(1))
                }
                other => panic!("{other:?}"),
            })
            .collect()
    }
}

fn event(name: &str) -> Value {
    json!({ "id": name, "name": name, "type": "events" })
}

fn sessions(names: &[&str]) -> Result<Vec<String>, Value> {
    Ok(names.iter().map(|name| (*name).to_owned()).collect())
}

#[tokio::test]
async fn recordings_found_by_the_events_of_their_sessions() {
    let setup = Setup::new().await;
    assert_eq!(setup.found(json!({})).await, sessions(&["s1", "s2", "s3"]));
    assert_eq!(
        setup
            .found(json!({ "events": [event("add_to_cart")] }))
            .await,
        sessions(&["s1", "s3"])
    );
    // An entity's properties hold on the same event.
    let mut costly = event("add_to_cart");
    costly["properties"] =
        json!([{ "type": "event", "key": "price", "operator": "gt", "value": 20 }]);
    assert_eq!(
        setup.found(json!({ "events": [costly] })).await,
        sessions(&["s3"])
    );
    // Each entity is its own condition: all of them, or any with OR.
    let both = json!([event("add_to_cart"), event("purchase")]);
    assert_eq!(
        setup.found(json!({ "events": both })).await,
        sessions(&["s3"])
    );
    assert_eq!(
        setup
            .found(json!({ "events": both, "operand": "OR" }))
            .await,
        sessions(&["s1", "s3"])
    );
    // The name is matched before the id; no id means any event.
    assert_eq!(
        setup
            .found(
                json!({ "events": [{ "id": "purchase", "name": "add_to_cart", "type": "events" }] })
            )
            .await,
        sessions(&["s1", "s3"])
    );
    assert_eq!(
        setup
            .found(json!({ "events": [{ "id": null, "name": "All events" }] }))
            .await,
        sessions(&["s1", "s2", "s3"])
    );
    // A negated entity leaves out sessions with any such event, whatever the operand.
    let mut not_purchase = event("purchase");
    not_purchase["negation"] = json!(true);
    for operand in ["AND", "OR"] {
        assert_eq!(
            setup
                .found(json!({ "events": [not_purchase], "operand": operand }))
                .await,
            sessions(&["s1", "s2"]),
            "{operand}"
        );
    }
}

#[tokio::test]
async fn event_properties_windows_and_the_operand_split() {
    let setup = Setup::new().await;
    let not_safari =
        json!({ "type": "event", "key": "$browser", "operator": "is_not", "value": ["Safari"] });
    // AND: a session with any Safari event is left out. OR: any event that isn't Safari's will do.
    assert_eq!(
        setup.found(json!({ "properties": [not_safari] })).await,
        sessions(&["s1", "s3"])
    );
    assert_eq!(
        setup
            .found(json!({ "properties": [not_safari], "operand": "OR" }))
            .await,
        sessions(&["s1", "s2", "s3"])
    );
    let chrome =
        json!({ "type": "event", "key": "$browser", "operator": "exact", "value": ["Chrome"] });
    assert_eq!(
        setup.found(json!({ "properties": [chrome] })).await,
        sessions(&["s1"])
    );
    // `$lib` is the recording's library.
    let app = json!({ "type": "event", "key": "$lib", "operator": "exact", "value": ["posthog-react-native"] });
    assert_eq!(
        setup.found(json!({ "properties": [app] })).await,
        sessions(&["s3"])
    );
    // Match any: recording properties OR'd among themselves, event filters among themselves, both ANDed.
    let web = json!({ "type": "recording", "key": "snapshot_source", "operator": "exact", "value": ["web"] });
    let many_clicks =
        json!({ "type": "recording", "key": "click_count", "operator": "gt", "value": 100 });
    assert_eq!(
        setup
            .found(json!({ "properties": [web, chrome], "events": [event("purchase")], "operand": "OR" }))
            .await,
        sessions(&["s1", "s3"])
    );
    assert_eq!(
        setup
            .found(json!({ "properties": [many_clicks], "events": [event("add_to_cart")], "operand": "OR" }))
            .await,
        sessions(&[])
    );
    // Events count from a day before `date_from`.
    assert_eq!(
        setup.found(json!({ "events": [event("early")] })).await,
        sessions(&["s1"])
    );
    assert_eq!(
        setup.found(json!({ "events": [event("too_early")] })).await,
        sessions(&[])
    );
    // `recording` scope: only events within a minute of the recording.
    for (name, found) in [("early", vec![]), ("add_to_cart", vec!["s1", "s3"])] {
        assert_eq!(
            setup
                .found(json!({ "events": [event(name)], "event_match_scope": "recording" }))
                .await,
            sessions(&found),
            "{name}"
        );
    }
    assert_eq!(
        setup
            .found(json!({ "events": [event("add_to_cart")], "session_ids": ["s1", "s2"] }))
            .await,
        sessions(&["s1"])
    );
    // Oxtrail has no actions: PostHog's answer for an unknown one.
    let error = setup
        .found(json!({ "actions": [{ "id": 7, "type": "actions" }] }))
        .await;
    assert_eq!(error.unwrap_err()["detail"], "Action ID 7 does not exist!");
    assert_eq!(
        setup.found(json!({ "actions": [] })).await,
        sessions(&["s1", "s2", "s3"])
    );

    // The same through the list's query parameters, as PostHog's frontend sends them.
    let path = format!(
        "/api/projects/{}/session_recordings/?date_from=-1h&events={}",
        setup.project,
        form_urlencoded::byte_serialize(json!([event("purchase")]).to_string().as_bytes())
            .collect::<String>()
    );
    let (status, body) = setup.send("GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["id"], "s3");
    assert_eq!(body["results"].as_array().unwrap().len(), 1);
}

/// PostHog inverts first, then reads a positive pattern filter without patterns as true.
#[tokio::test]
async fn negative_event_properties_without_values() {
    let setup = Setup::new().await;
    for operator in ["not_regex", "not_starts_with", "not_ends_with"] {
        for value in [json!([]), Value::Null] {
            let filter =
                json!({ "type": "event", "key": "$browser", "operator": operator, "value": value });
            // AND: every session with an event in the window is left out; OR: every one is found.
            assert_eq!(
                setup.found(json!({ "properties": [filter] })).await,
                sessions(&[]),
                "{operator} {value}"
            );
            assert_eq!(
                setup
                    .found(json!({ "properties": [filter], "operand": "OR" }))
                    .await,
                sessions(&["s1", "s2", "s3"]),
                "{operator} {value}"
            );
        }
    }
    // `is_not []` is `exact []`, read as not set: only sessions with an event without `price` are left out.
    for value in [json!([]), Value::Null] {
        let filter =
            json!({ "type": "event", "key": "price", "operator": "is_not", "value": value });
        assert_eq!(
            setup.found(json!({ "properties": [filter] })).await,
            sessions(&["s3"]),
            "{value}"
        );
    }
}

#[tokio::test]
async fn recordings_found_by_their_console_logs() {
    let setup = Setup::new().await;
    // One row per level and text in a block; text items only, joined by spaces.
    assert_eq!(
        setup.console_rows("s1").await,
        vec![
            ("warn".to_owned(), "Cart is slow".to_owned()),
            ("error".to_owned(), "Payment failed".to_owned())
        ]
    );
    assert_eq!(
        setup.console_rows("s2").await,
        vec![("info".to_owned(), "hello".to_owned())]
    );
    let level = |levels: Value| json!({ "type": "log_entry", "key": "level", "operator": "exact", "value": levels });
    let message = |text: &str| json!({ "type": "log_entry", "key": "message", "operator": "icontains", "value": text });
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": [level(json!(["warn"]))] }))
            .await,
        sessions(&["s1"])
    );
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": [level(json!(["info", "error"]))] }))
            .await,
        sessions(&["s1", "s2"])
    );
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": [message("PAYMENT")] }))
            .await,
        sessions(&["s1"])
    );
    // A regex's pattern stops at 1 KiB, here and in the list's query parameters.
    let regex = |pattern: String| json!([{ "type": "log_entry", "key": "message", "operator": "regex", "value": pattern }]);
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": regex(format!("^Pay|{}", "z".repeat(1019))) }))
            .await,
        sessions(&["s1"])
    );
    let path = format!(
        "/api/projects/{}/session_recordings/?date_from=-1h&console_log_filters={}",
        setup.project,
        form_urlencoded::byte_serialize(
            regex(format!("^Pay|{}", "z".repeat(1020)))
                .to_string()
                .as_bytes()
        )
        .collect::<String>()
    );
    let (status, body) = setup.send("GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["type"], "validation_error");
    assert_eq!(
        body["detail"],
        "The regex for \"message\" is 1025 bytes; it can be at most 1024."
    );
    // A pattern that doesn't compile, and 4 KiB of patterns across the list's parameters together.
    let list = |console: Value, properties: Value| {
        let encode = |value: Value| {
            form_urlencoded::byte_serialize(value.to_string().as_bytes()).collect::<String>()
        };
        format!(
            "/api/projects/{}/session_recordings/?date_from=-1h&console_log_filters={}&properties={}",
            setup.project,
            encode(console),
            encode(properties)
        )
    };
    let refusal = |detail: &str| {
        (
            StatusCode::BAD_REQUEST,
            json!({ "type": "validation_error", "code": "invalid_input", "detail": detail, "attr": null }),
        )
    };
    let invalid = refusal("Invalid regular expression: '^Pay|('");
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": regex("^Pay|(".into()) }))
            .await,
        Err(invalid.1.clone())
    );
    assert_eq!(
        setup
            .send("GET", &list(regex("^Pay|(".into()), json!([])), Value::Null)
            .await,
        invalid
    );
    let pay = regex(format!("^Pay|{}", "z".repeat(1019)))[0].clone();
    let not_source = |pattern: String| json!({ "type": "recording", "key": "snapshot_source", "operator": "not_regex", "value": pattern });
    let mut properties = vec![not_source("q".repeat(1024)), not_source("q".repeat(1024))];
    let (status, body) = setup
        .send(
            "GET",
            &list(json!([pay, pay]), json!(properties)),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["id"], "s1");
    assert_eq!(body["results"].as_array().unwrap().len(), 1);
    properties.push(not_source("q".into()));
    assert_eq!(
        setup
            .send(
                "GET",
                &list(json!([pay, pay]), json!(properties)),
                Value::Null
            )
            .await,
        refusal(
            "The regex filters' patterns are 4097 bytes in all; one request can have at most 4096."
        )
    );
    // Both on one line under AND; either under OR.
    let error_slow = json!([level(json!(["error"])), message("slow")]);
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": error_slow }))
            .await,
        sessions(&[])
    );
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": error_slow, "operand": "OR" }))
            .await,
        sessions(&["s1"])
    );
    // With other filters, by the operand.
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": [message("hello")], "events": [event("purchase")], "operand": "OR" }))
            .await,
        sessions(&["s2", "s3"])
    );

    // Console capture off: no lines kept.
    let path = format!("/api/projects/{}/", setup.project);
    setup
        .send(
            "PATCH",
            &path,
            json!({ "capture_console_log_opt_in": false }),
        )
        .await;
    setup
        .record(
            "s4",
            "web",
            setup.now - 5 * MINUTE,
            &[json!({ "plugin": "rrweb/console@1", "payload": { "level": "error", "payload": ["Quiet"] } })],
        )
        .await;
    assert!(setup.console_rows("s4").await.is_empty());

    // Deleting a recording deletes its lines.
    let path = format!("/api/projects/{}/session_recordings/s1/", setup.project);
    let (status, _) = setup.send("DELETE", &path, Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(setup.console_rows("s1").await.is_empty());
}

/// The review's blocks: more distinct lines than a block keeps, and a line of 90 KB.
#[tokio::test]
async fn a_blocks_console_lines_are_capped() {
    let setup = Setup::new().await;
    let line = |text: String| json!({ "plugin": "rrweb/console@1", "payload": { "level": "log", "payload": [text] } });
    let mut console = vec![json!({ "plugin": "rrweb/console@1",
        "payload": { "level": "error", "payload": vec!["x".repeat(2_999); 30] } })];
    console.extend((0..1_200).map(|at| line(format!("line {at}"))));
    setup
        .record("s5", "web", setup.now - 5 * MINUTE, &console)
        .await;
    let rows = setup.console_rows("s5").await;
    assert_eq!(rows.len(), 1_000);
    assert_eq!(rows[0].0, "error");
    assert_eq!(rows[0].1.len(), 16 * 1024);
    assert_eq!(rows[999].1, "line 998");
    let message = |text: &str| json!({ "type": "log_entry", "key": "message", "operator": "exact", "value": text });
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": [message("line 998")] }))
            .await,
        sessions(&["s5"])
    );
    assert_eq!(
        setup
            .found(json!({ "console_log_filters": [message("line 999")] }))
            .await,
        sessions(&[])
    );
}
