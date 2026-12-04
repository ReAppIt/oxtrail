//! Error tracking over HTTP: PostHog `$exception` events and Sentry envelopes grouped into issues.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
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
            .call(
                Method::POST,
                "/api/projects/",
                Some(json!({ "name": "Shop" })),
                None,
            )
            .await;
        setup.project = project["id"].to_string();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        setup.number = project["id"].as_i64().unwrap();
        setup
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        raw: Option<&str>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &self.cookie);
        let request = match (body, raw) {
            (Some(body), _) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            (None, Some(raw)) => request
                .header(header::CONTENT_TYPE, "text/plain;charset=UTF-8")
                .body(Body::from(raw.to_owned())),
            (None, None) => request.body(Body::empty()),
        }
        .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Sends one `$exception` as posthog-js does and waits until `count` events are stored.
    async fn capture(&self, distinct_id: &str, list: Value, count: usize) {
        let body = json!({ "api_key": self.token, "batch": [{
            "event": "$exception", "distinct_id": distinct_id,
            "properties": { "$lib": "web", "$exception_level": "error", "$exception_list": list, "$session_id": distinct_id },
        }] });
        let (status, _) = self.call(Method::POST, "/batch/", Some(body), None).await;
        assert_eq!(status, StatusCode::OK);
        self.stored(count).await;
    }

    async fn stored(&self, count: usize) {
        let mut db = self.db.clone();
        for _ in 0..100 {
            if Event::all().exec(&mut db).await.unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{count} events never arrived");
    }

    async fn issues(&self, extra: Value) -> Vec<Value> {
        let mut body = json!({ "dateRange": { "date_from": "-1d" } });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, list) = self
            .call(
                Method::POST,
                &format!(
                    "/api/projects/{}/error_tracking/query/issues/",
                    self.project
                ),
                Some(body),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        list["results"].as_array().unwrap().clone()
    }
}

fn type_error(function: &str) -> Value {
    json!([{
        "type": "TypeError",
        "value": "Cannot read properties of undefined (reading 'id')",
        "mechanism": { "type": "generic", "handled": true },
        "stacktrace": { "type": "raw", "frames": [
            { "platform": "web:javascript", "filename": "https://shop.example.com/static/checkout.js",
              "function": "HTMLButtonElement.onCheckout", "in_app": true, "lineno": 10, "colno": 5 },
            { "platform": "web:javascript", "filename": "https://shop.example.com/static/cart.js",
              "function": function, "in_app": true, "lineno": 42, "colno": 17 }
        ] }
    }])
}

#[tokio::test]
async fn posthog_and_sentry_errors_share_issues() {
    let setup = Setup::new().await;
    setup.capture("ann", type_error("getCartItem"), 1).await;
    setup.capture("bob", type_error("getCartItem"), 2).await;
    setup.capture("ann", type_error("getWishlist"), 3).await;

    // The same bug from Sentry's browser SDK lands in the same issue.
    let envelope = format!(
        "{{\"event_id\":\"6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d\",\"sent_at\":\"2026-12-01T10:00:00.120Z\"}}\n{{\"type\":\"event\"}}\n{}",
        json!({
            "event_id": "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d", "platform": "javascript", "level": "error",
            "exception": { "values": [{ "type": "TypeError", "value": "Cannot read properties of undefined (reading 'id')",
                "mechanism": { "type": "generic", "handled": true },
                "stacktrace": { "frames": [
                    { "filename": "https://shop.example.com/static/checkout.js", "function": "HTMLButtonElement.onCheckout", "in_app": true, "lineno": 10, "colno": 5 },
                    { "filename": "https://shop.example.com/static/cart.js", "function": "getCartItem", "in_app": true, "lineno": 42, "colno": 17 }
                ] } }] },
            "user": { "email": "carol@example.com" },
            "sdk": { "name": "sentry.javascript.browser", "version": "10.0.0" }
        })
    );
    let path = format!(
        "/api/{}/envelope/?sentry_version=7&sentry_key={}",
        setup.number, setup.token
    );
    let (status, body) = setup.call(Method::POST, &path, None, Some(&envelope)).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::OK,
            json!({ "id": "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d" })
        )
    );
    setup.stored(4).await;
    let (status, _) = setup
        .call(
            Method::POST,
            &format!("/api/{}/envelope/?sentry_key=phc_wrong", setup.number),
            None,
            Some(&envelope),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let issues = setup.issues(json!({})).await;
    assert_eq!(issues.len(), 2);
    let top = &issues[0];
    assert_eq!(top["name"], "TypeError");
    assert_eq!(top["severity"], "medium");
    assert_eq!(top["status"], "active");
    assert_eq!(top["aggregations"]["occurrences"], 3);
    assert_eq!(top["aggregations"]["users"], 3);
    assert_eq!(top["function"], "getCartItem");
    assert_eq!(top["source"], "/static/cart.js");
    assert_eq!(
        top["library"], "sentry.javascript.browser",
        "the newest event's"
    );
    let id = top["id"].as_str().unwrap().to_owned();

    let (_, issue) = setup
        .call(
            Method::POST,
            &format!(
                "/api/projects/{}/error_tracking/query/issue/",
                setup.project
            ),
            Some(json!({ "issueId": id, "dateRange": { "date_from": "-1d" } })),
            None,
        )
        .await;
    assert_eq!(issue["impact"]["occurrences"], 3);
    assert_eq!(issue["trend"]["direction"], "new");
    assert_eq!(issue["top_in_app_frame"]["function"], "getCartItem");
    let (_, events) = setup
        .call(
            Method::POST,
            &format!(
                "/api/projects/{}/error_tracking/query/issue_events/",
                setup.project
            ),
            Some(json!({ "issueId": id, "dateRange": { "date_from": "-1d" }, "limit": 5 })),
            None,
        )
        .await;
    let events = events["results"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["properties"]["$exception_issue_id"], id.as_str());

    // Resolved issues reopen on a new event; suppressed ones swallow theirs.
    let issue_path = format!(
        "/api/projects/{}/error_tracking/issues/{id}/",
        setup.project
    );
    let (_, resolved) = setup
        .call(
            Method::PATCH,
            &issue_path,
            Some(json!({ "status": "resolved" })),
            None,
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    assert_eq!(
        setup.issues(json!({})).await.len(),
        1,
        "active ones by default"
    );
    setup.capture("dan", type_error("getCartItem"), 5).await;
    let (_, reopened) = setup.call(Method::GET, &issue_path, None, None).await;
    assert_eq!(reopened["status"], "active");
    setup
        .call(
            Method::PATCH,
            &issue_path,
            Some(json!({ "status": "suppressed" })),
            None,
        )
        .await;
    setup.capture("eve", type_error("getWishlist"), 6).await;
    setup.capture("eve", type_error("getCartItem"), 6).await;
    let all = setup
        .issues(json!({ "status": "all", "orderBy": "users" }))
        .await;
    let counts: Vec<i64> = all
        .iter()
        .map(|issue| issue["aggregations"]["occurrences"].as_i64().unwrap())
        .collect();
    assert_eq!(counts, [4, 2]);
    let (status, _) = setup
        .call(
            Method::PATCH,
            &issue_path,
            Some(json!({ "status": "archived" })),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let found = setup
        .issues(json!({ "searchQuery": "wishlist", "status": "all" }))
        .await;
    assert_eq!(found.len(), 1);
}

impl Setup {
    /// Sends `events` as one posthog-js batch and waits until `count` events are stored.
    async fn batch(&self, events: Value, count: usize) {
        let body = json!({ "api_key": self.token, "batch": events });
        let (status, _) = self.call(Method::POST, "/batch/", Some(body), None).await;
        assert_eq!(status, StatusCode::OK);
        self.stored(count).await;
    }

    /// Sends one event as Sentry's browser SDK does and waits until `count` events are stored.
    async fn sentry(&self, event: Value, count: usize) {
        let envelope = format!("{{}}\n{{\"type\":\"event\"}}\n{event}");
        let path = format!("/api/{}/envelope/?sentry_key={}", self.number, self.token);
        let (status, _) = self.call(Method::POST, &path, None, Some(&envelope)).await;
        assert_eq!(status, StatusCode::OK);
        self.stored(count).await;
    }
}

fn sentry_type_error(event_id: &str, user: &str) -> Value {
    let list = type_error("getCartItem");
    json!({
        "event_id": event_id, "platform": "javascript", "level": "error",
        "exception": { "values": [{ "type": list[0]["type"], "value": list[0]["value"],
            "mechanism": list[0]["mechanism"], "stacktrace": { "frames": list[0]["stacktrace"]["frames"] } }] },
        "user": { "id": user },
        "sdk": { "name": "sentry.javascript.browser", "version": "11.21.0" }
    })
}

/// An app that gives Sentry PostHog's distinct ID as the user: both SDKs' reports count one person.
#[tokio::test]
async fn a_sentry_user_that_is_a_distinct_id_is_that_person() {
    let setup = Setup::new().await;
    setup
        .batch(
            json!([{ "event": "$exception", "distinct_id": "anon-1", "properties": {
                "$lib": "web", "$exception_list": type_error("getCartItem"), "$process_person_profile": false } }]),
            1,
        )
        .await;
    setup
        .sentry(
            sentry_type_error("6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c70", "anon-1"),
            2,
        )
        .await;
    setup
        .batch(
            json!([{ "event": "$identify", "distinct_id": "ann@example.com",
                "properties": { "$anon_distinct_id": "anon-1" } }]),
            3,
        )
        .await;
    setup
        .sentry(
            sentry_type_error("6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c71", "ann@example.com"),
            4,
        )
        .await;

    let issues = setup.issues(json!({})).await;
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["aggregations"]["occurrences"], 3);
    assert_eq!(issues[0]["aggregations"]["users"], 1);
    let (_, persons) = setup
        .call(
            Method::GET,
            &format!("/api/projects/{}/persons/", setup.project),
            None,
            None,
        )
        .await;
    let persons = persons["results"].as_array().unwrap();
    assert_eq!(persons.len(), 1, "{persons:?}");
    let mut ids: Vec<&str> = persons[0]["distinct_ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["ann@example.com", "anon-1"]);
}

/// Writes `$exception` events `(uuid, at, function, $lib)` from "ann", with the `extra` properties.
async fn exceptions(setup: &Setup, events: &[(u128, i64, &str, &str)], extra: Value) {
    use oxtrail::intake::writer::NewEvent;

    let (_, project) = setup
        .call(
            Method::GET,
            &format!("/api/projects/{}/", setup.project),
            None,
            None,
        )
        .await;
    let project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
    let (writer, task) = EventWriter::start(setup.db.clone(), 1_000);
    let batch = events
        .iter()
        .map(|(id, at, function, lib)| {
            let mut properties = extra.as_object().unwrap().clone();
            properties.insert("$lib".into(), json!(lib));
            properties.insert("$exception_list".into(), type_error(function));
            let person = oxtrail::persons::prepare("$exception", &mut properties);
            let exception = oxtrail::errors::prepare("$exception", &mut properties);
            NewEvent {
                uuid: uuid::Uuid::from_u128(*id),
                project_id,
                event: "$exception".to_owned(),
                distinct_id: "ann".to_owned(),
                timestamp_ms: *at,
                received_at_ms: *at,
                properties: Value::Object(properties).to_string(),
                ip: None,
                person,
                exception,
            }
        })
        .collect();
    writer.try_send_all(batch).unwrap();
    drop(writer);
    task.await.unwrap();
}

/// `(library, last_seen)` of each issue listed.
fn listed(issues: &[Value]) -> Vec<(String, String)> {
    issues
        .iter()
        .map(|issue| {
            (
                issue["library"].as_str().unwrap().to_owned(),
                issue["last_seen"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn iso(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).unwrap().to_string()
}

/// The list takes each issue's newest event from its last sighting: at one millisecond the lowest
/// uuid, as the issue's events list orders them; issues without an event in range aren't listed.
#[tokio::test]
async fn each_issue_shows_its_newest_event() {
    let setup = Setup::new().await;
    let now = jiff::Timestamp::now().as_millisecond();
    let hour = 3_600_000;
    let events = [
        (0x10, now - 5 * hour, "getCart", "older"),
        (0x12, now - hour, "getCart", "second at the same time"),
        (0x11, now - hour, "getCart", "first at the same time"),
        (0x20, now - 2 * hour, "getWishlist", "wishlist"),
        (0x30, now - 3 * hour, "getOrders", "orders"),
        (0x40, now - 3 * 24 * hour, "getAccount", "out of range"),
    ];
    exceptions(&setup, &events, json!({})).await;
    let newest = [
        ("first at the same time".to_owned(), iso(now - hour)),
        ("wishlist".to_owned(), iso(now - 2 * hour)),
        ("orders".to_owned(), iso(now - 3 * hour)),
    ];
    let by_last_seen = json!({ "orderBy": "last_seen" });
    assert_eq!(listed(&setup.issues(by_last_seen).await), newest);
    for (offset, issue) in newest.iter().enumerate() {
        let page = setup
            .issues(json!({ "orderBy": "last_seen", "limit": 1, "offset": offset }))
            .await;
        assert_eq!(
            listed(&page),
            std::slice::from_ref(issue),
            "offset {offset}"
        );
    }
    let week = setup
        .issues(json!({ "orderBy": "last_seen", "dateRange": { "date_from": "-7d" } }))
        .await;
    assert_eq!(listed(&week)[3].0, "out of range");

    let cart = &setup
        .issues(json!({ "orderBy": "last_seen", "limit": 1 }))
        .await[0];
    let (_, issue) = setup
        .call(
            Method::POST,
            &format!(
                "/api/projects/{}/error_tracking/query/issue/",
                setup.project
            ),
            Some(json!({ "issueId": cart["id"], "dateRange": { "date_from": "-1d" } })),
            None,
        )
        .await;
    assert_eq!(issue["library"], "first at the same time");
    let (_, latest) = setup
        .call(
            Method::POST,
            &format!(
                "/api/projects/{}/error_tracking/query/issue_events/",
                setup.project
            ),
            Some(json!({ "issueId": cart["id"], "dateRange": { "date_from": "-1d" } })),
            None,
        )
        .await;
    assert_eq!(
        latest["results"][0]["properties"]["$lib"], "first at the same time",
        "the events list agrees"
    );
}

/// The largest offset a number holds answers an empty page, not an overflow.
#[tokio::test]
async fn the_largest_offset_answers_an_empty_page() {
    let setup = Setup::new().await;
    let now = jiff::Timestamp::now().as_millisecond();
    exceptions(&setup, &[(0x10, now - 60_000, "getCart", "web")], json!({})).await;
    let most = u64::MAX;
    let cart = &setup.issues(json!({})).await[0];
    assert!(setup.issues(json!({ "offset": most })).await.is_empty());
    let path = |rest: &str| format!("/api/projects/{}/error_tracking/{rest}", setup.project);
    let body =
        json!({ "issueId": cart["id"], "offset": most, "dateRange": { "date_from": "-1d" } });
    let (status, events) = setup
        .call(Method::POST, &path("query/issue_events/"), Some(body), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{events}");
    assert_eq!(events["results"], json!([]));
    for list in ["releases/", "symbol_sets/"] {
        let (status, page) = setup
            .call(
                Method::GET,
                &path(&format!("{list}?offset={most}")),
                None,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{list} {page}");
        assert_eq!(
            (&page["results"], &page["next"]),
            (&json!([]), &Value::Null),
            "{list}"
        );
    }
}

/// With `searchQuery`, an issue's `last_seen` and `library` both come from its newest matching event.
#[tokio::test]
async fn a_search_shows_the_newest_matching_event() {
    let setup = Setup::new().await;
    let now = jiff::Timestamp::now().as_millisecond();
    let hour = 3_600_000;
    let events = [
        (0x10, now - hour, "getCart", "newest"),
        (0x20, now - 2 * hour, "getCheckoutTotal", "newest matching"),
        (0x30, now - 3 * hour, "getCheckoutTotal", "older matching"),
    ];
    let fingerprint = json!({ "$exception_fingerprint": "fp-1" });
    exceptions(&setup, &events, fingerprint).await;
    let all = setup.issues(json!({})).await;
    assert_eq!(listed(&all), [("newest".to_owned(), iso(now - hour))]);
    let found = setup
        .issues(json!({ "searchQuery": "checkouttotal" }))
        .await;
    assert_eq!(
        listed(&found),
        [("newest matching".to_owned(), iso(now - 2 * hour))]
    );
    assert_eq!(found[0]["id"], all[0]["id"]);
    let nowhere = setup.issues(json!({ "searchQuery": "nowhere" })).await;
    assert!(nowhere.is_empty());
}
