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
    /// Ann's user id.
    user: String,
}

impl Setup {
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 1_000);
        let mut state = AppState::new(db.clone(), events);
        state.allow_registration = true;
        let app = router(state);
        let (cookie, user) = sign_up(&app, "ann@example.com").await;
        let mut setup = Self {
            app,
            db,
            cookie,
            project: String::new(),
            token: String::new(),
            number: 0,
            user,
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
        for _ in 0..1_000 {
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

/// Signs `email` up, into Ann's organization when she is there; its session cookie and user id.
async fn sign_up(app: &Router, email: &str) -> (String, String) {
    let request = Request::post("/api/signup")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "name": email, "email": email, "password": "correct horse battery" })
                .to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let user: Value = serde_json::from_slice(&bytes).unwrap();
    (cookie, user["id"].as_str().unwrap().to_owned())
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

impl Setup {
    fn at(&self, rest: &str) -> String {
        format!("/api/projects/{}/error_tracking/{rest}", self.project)
    }

    async fn get(&self, rest: &str) -> (StatusCode, Value) {
        self.call(Method::GET, &self.at(rest), None, None).await
    }

    async fn send(&self, method: Method, rest: &str, body: Value) -> (StatusCode, Value) {
        self.call(method, &self.at(rest), Some(body), None).await
    }

    async fn count(&self) -> usize {
        Event::all().exec(&mut self.db.clone()).await.unwrap().len()
    }

    /// Sends `events` as one posthog-js batch and waits until `stored` more events are stored.
    async fn send_events(&self, events: Vec<Value>, stored: usize) {
        let before = self.count().await;
        self.batch(Value::Array(events), before + stored).await;
    }

    /// Another project of Ann's organization: `(number, api_token)`.
    async fn other_project(&self) -> (String, String) {
        let body = json!({ "name": "Other" });
        let (_, project) = self
            .call(Method::POST, "/api/projects/", Some(body), None)
            .await;
        let token = project["api_token"].as_str().unwrap().to_owned();
        (project["id"].to_string(), token)
    }

    /// The issue `fingerprint` belongs to.
    async fn issue_of(&self, fingerprint: &str) -> String {
        let (status, found) = self
            .get(&format!("fingerprints/resolve/?fingerprint={fingerprint}"))
            .await;
        assert_eq!(status, StatusCode::OK, "{fingerprint}: {found}");
        found["issue_id"].as_str().unwrap().to_owned()
    }

    async fn issue(&self, id: &str) -> Value {
        let (status, issue) = self.get(&format!("issues/{id}/")).await;
        assert_eq!(status, StatusCode::OK, "{issue}");
        issue
    }

    /// The ids the issue list answers for `extra`, in its order.
    async fn listed_ids(&self, extra: Value) -> Vec<String> {
        let issues = self.issues(extra).await;
        issues
            .iter()
            .map(|issue| issue["id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The status and body `query/<kind>/` answers for `body`.
    async fn query(&self, kind: &str, body: Value) -> (StatusCode, Value) {
        self.send(Method::POST, &format!("query/{kind}/"), body)
            .await
    }

    /// A release of the app "shop", created a few milliseconds after any before it.
    async fn release(&self, version: &str) -> Value {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let body = json!({ "version": version, "project": "shop" });
        let (status, release) = self.send(Method::POST, "releases/", body).await;
        assert_eq!(status, StatusCode::CREATED, "{release}");
        tokio::time::sleep(Duration::from_millis(5)).await;
        release
    }

    async fn merge(&self, target: &str, ids: Value) -> (StatusCode, Value) {
        let body = json!({ "ids": ids });
        self.send(Method::POST, &format!("issues/{target}/merge/"), body)
            .await
    }

    async fn assign(&self, issue: &str, assignee: Value) -> (StatusCode, Value) {
        let body = json!({ "assignee": assignee });
        self.send(Method::PATCH, &format!("issues/{issue}/assign/"), body)
            .await
    }
}

/// A posthog-js `$exception` with the client's own fingerprint, from `distinct_id`, with `extra` properties.
fn exception(distinct_id: &str, fingerprint: &str, extra: Value) -> Value {
    let mut properties = json!({
        "$lib": "web", "$exception_level": "error", "$exception_list": type_error("getCartItem"),
        "$exception_fingerprint": fingerprint, "$session_id": distinct_id,
    });
    let properties_map = properties.as_object_mut().unwrap();
    properties_map.extend(extra.as_object().unwrap().clone());
    json!({ "event": "$exception", "distinct_id": distinct_id, "properties": properties })
}

/// [`exception`] at `at` milliseconds.
fn exception_at(distinct_id: &str, fingerprint: &str, at: i64, extra: Value) -> Value {
    let mut event = exception(distinct_id, fingerprint, extra);
    event["timestamp"] = json!(iso(at));
    event
}

fn user(id: &str) -> Value {
    json!({ "type": "user", "id": id })
}

/// `(status, code, attr, detail)` of an answer.
fn refusal(answer: &(StatusCode, Value)) -> (StatusCode, &str, &str, &str) {
    let text = |key: &str| answer.1[key].as_str().unwrap_or_default();
    (answer.0, text("code"), text("attr"), text("detail"))
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

const HOUR: i64 = 3_600_000;
const MINUTE: i64 = 60_000;

/// An issue answers PostHog's fields; `exists`, `values`, the tag endpoints and `?fingerprint=` answer as PostHog's.
#[tokio::test]
async fn an_issue_answers_in_posthogs_shape() {
    let setup = Setup::new().await;
    assert_eq!(
        setup.get("issues/exists/").await.1,
        json!({ "exists": false })
    );
    setup
        .send_events(vec![exception("ann", "fp-cart", json!({}))], 1)
        .await;
    let id = setup.issue_of("fp-cart").await;
    let issue = setup.issue(&id).await;
    assert!(issue["first_seen"].is_string(), "{issue}");
    assert_eq!(
        issue,
        json!({
            "id": id, "status": "active", "severity": "medium", "name": "TypeError",
            "description": "Cannot read properties of undefined (reading 'id')",
            "first_seen": issue["first_seen"], "assignee": null, "external_issues": [], "cohort": null,
            "resolved_at": null, "resolved_until": null, "latest_release": null,
        })
    );
    assert_eq!(
        setup.get("issues/exists/").await.1,
        json!({ "exists": true })
    );
    let (status, list) = setup.get("issues/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (&list["count"], &list["results"]),
        (&json!(1), &json!([issue]))
    );

    let values = |query: &'static str| {
        let setup = &setup;
        async move { setup.get(&format!("issues/values/?{query}")).await.1 }
    };
    assert_eq!(
        values("key=name&value=typeerr").await,
        json!({ "results": [{ "name": "TypeError" }], "refreshing": false })
    );
    assert_eq!(values("key=name&value=range").await["results"], json!([]));
    assert_eq!(
        values("key=issue_description&value=READING").await["results"],
        json!([{ "name": "Cannot read properties of undefined (reading 'id')" }])
    );
    assert_eq!(
        values("key=severity&value=i").await["results"],
        json!([{ "name": "medium" }, { "name": "high" }, { "name": "critical" }])
    );
    assert_eq!(values("key=assignee").await["results"], json!([]));
    let longest = "a".repeat(1_000);
    let (status, _) = setup
        .get(&format!("issues/values/?key=name&value={longest}"))
        .await;
    assert_eq!(status, StatusCode::OK);
    let answer = setup
        .get(&format!("issues/values/?key=name&value={longest}a"))
        .await;
    assert_eq!(
        refusal(&answer),
        (
            StatusCode::BAD_REQUEST,
            "max_length",
            "value",
            "value is 1001 characters; it can be at most 1000."
        )
    );

    assert_eq!(
        setup.get("issues/tag_definitions/").await.1,
        json!({ "results": [] })
    );
    let tag = format!("issues/{id}/tag/");
    let answer = setup
        .send(
            Method::PATCH,
            &tag,
            json!({ "key": "team", "applied": true }),
        )
        .await;
    assert_eq!(answer.0, StatusCode::NOT_FOUND, "{}", answer.1);
    let answer = setup
        .send(
            Method::PATCH,
            &tag,
            json!({ "key": "team", "applied": "yes" }),
        )
        .await;
    assert_eq!(refusal(&answer).2, "applied");

    setup
        .send_events(vec![exception("ann", "fp-wish", json!({}))], 1)
        .await;
    let wish = setup.issue_of("fp-wish").await;
    let (status, same) = setup
        .get(&format!("issues/{id}/?fingerprint=fp-cart"))
        .await;
    assert_eq!((status, &same["id"]), (StatusCode::OK, &json!(id)));
    let moved = setup
        .get(&format!("issues/{id}/?fingerprint=fp-wish"))
        .await;
    assert_eq!(
        moved,
        (StatusCode::PERMANENT_REDIRECT, json!({ "issue_id": wish }))
    );
    let unknown = "f".repeat(1_024);
    let (status, _) = setup
        .get(&format!("issues/{id}/?fingerprint={unknown}"))
        .await;
    assert_eq!(status, StatusCode::OK);
    let answer = setup
        .get(&format!("issues/{id}/?fingerprint={unknown}f"))
        .await;
    assert_eq!(
        refusal(&answer),
        (
            StatusCode::BAD_REQUEST,
            "max_length",
            "fingerprint",
            "The fingerprint is 1025 bytes; it can be at most 1024."
        )
    );
    let (status, missing) = setup
        .get(&format!("issues/{}/", uuid::Uuid::now_v7()))
        .await;
    assert_eq!(
        (status, &missing["code"]),
        (StatusCode::NOT_FOUND, &json!("not_found"))
    );

    let (other, _) = setup.other_project().await;
    let elsewhere = format!("/api/projects/{other}/error_tracking/issues/{id}/");
    let (status, _) = setup.call(Method::GET, &elsewhere, None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, list) = setup
        .call(
            Method::GET,
            &format!("/api/projects/{other}/error_tracking/issues/"),
            None,
            None,
        )
        .await;
    assert_eq!((status, &list["count"]), (StatusCode::OK, &json!(0)));
}

/// PATCH and PUT take status, `resolved_until`, name, description and severity as PostHog's serializer does.
#[tokio::test]
async fn an_issue_is_changed_as_posthogs_serializer_takes_it() {
    let setup = Setup::new().await;
    setup
        .send_events(vec![exception("ann", "fp-cart", json!({}))], 1)
        .await;
    let id = setup.issue_of("fp-cart").await;
    let path = format!("issues/{id}/");
    let patch = |body: Value| {
        let (setup, path) = (&setup, &path);
        async move { setup.send(Method::PATCH, path, body).await }
    };

    let (status, resolved) = patch(json!({ "status": "resolved" })).await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["resolved_until"], "next_occurrence");
    assert!(resolved["resolved_at"].is_string());
    let (_, until) = patch(json!({ "status": "resolved", "resolved_until": "new_release" })).await;
    assert_eq!(until["resolved_until"], "new_release");
    let (_, again) = patch(json!({ "status": "resolved" })).await;
    assert_eq!(
        again["resolved_until"], "new_release",
        "kept while resolved"
    );
    let (_, active) = patch(json!({ "status": "active" })).await;
    assert_eq!(
        (
            &active["status"],
            &active["resolved_until"],
            &active["resolved_at"]
        ),
        (&json!("active"), &Value::Null, &Value::Null)
    );

    assert_eq!(
        refusal(&patch(json!({ "status": "archived" })).await),
        (
            StatusCode::BAD_REQUEST,
            "invalid_choice",
            "status",
            "\"archived\" is not a valid choice."
        )
    );
    assert_eq!(
        refusal(&patch(json!({ "resolved_until": "new_release" })).await),
        (
            StatusCode::BAD_REQUEST,
            "invalid",
            "resolved_until",
            "Send it together with status resolved."
        )
    );
    let answer = patch(json!({ "status": "resolved", "resolved_until": "tomorrow" })).await;
    assert_eq!(refusal(&answer).1, "invalid_choice");
    assert_eq!(refusal(&answer).2, "resolved_until");
    assert_eq!(patch(json!({ "name": 123 })).await.1["name"], "123");
    assert_eq!(
        refusal(&patch(json!({ "name": true })).await),
        (
            StatusCode::BAD_REQUEST,
            "invalid",
            "name",
            "Not a valid string."
        )
    );
    for (field, most) in [("name", 1_000), ("description", 10_000)] {
        let (status, _) = patch(json!({ field: "n".repeat(most) })).await;
        assert_eq!(status, StatusCode::OK, "{field}");
        let answer = patch(json!({ field: "n".repeat(most + 1) })).await;
        assert_eq!(
            refusal(&answer),
            (
                StatusCode::BAD_REQUEST,
                "max_length",
                field,
                format!(
                    "{field} is {} characters; it can be at most {most}.",
                    most + 1
                )
                .as_str()
            )
        );
    }
    assert_eq!(
        patch(json!({ "severity": "critical" })).await.1["severity"],
        "critical"
    );
    assert_eq!(
        refusal(&patch(json!({ "severity": "urgent" })).await).2,
        "severity"
    );
    let (status, put) = setup
        .send(Method::PUT, &path, json!({ "status": "suppressed" }))
        .await;
    assert_eq!(
        (status, &put["status"]),
        (StatusCode::OK, &json!("suppressed"))
    );

    let (other, _) = setup.other_project().await;
    let elsewhere = format!("/api/projects/{other}/error_tracking/issues/{id}/");
    let body = json!({ "status": "active" });
    let (status, _) = setup
        .call(Method::PATCH, &elsewhere, Some(body), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(setup.issue(&id).await["status"], "suppressed");
}

/// An issue resolved until a new release stays resolved for events from its latest release or older ones and
/// reopens for a newer one, or for an event or issue without a release, as PostHog's `resolved_until` rules.
#[tokio::test]
async fn an_issue_resolved_until_a_new_release_reopens_on_a_newer_one() {
    let setup = Setup::new().await;
    let old = setup.release("1.0").await;
    let current = setup.release("1.1").await;
    let next = setup.release("1.2").await;
    let sentry_next = setup.release("1.2.0").await;
    let from = |fingerprint: &str, version: &str| {
        exception(
            "ann",
            fingerprint,
            json!({ "$app_namespace": "shop", "$app_version": version }),
        )
    };
    let latest = |issue: &Value| issue["latest_release"]["id"].clone();
    let resolve = json!({ "status": "resolved", "resolved_until": "new_release" });

    setup.send_events(vec![from("fp-rel", "1.1")], 1).await;
    let id = setup.issue_of("fp-rel").await;
    let path = format!("issues/{id}/");
    let issue = setup.issue(&id).await;
    assert_eq!(
        issue["latest_release"],
        json!({ "id": current["id"], "version": "1.1", "project": "shop", "created_at": current["created_at"] })
    );
    setup.send_events(vec![from("fp-rel", "1.0")], 1).await;
    assert_eq!(
        latest(&setup.issue(&id).await),
        current["id"],
        "an older release isn't the latest"
    );

    setup.send(Method::PATCH, &path, resolve.clone()).await;
    for version in ["1.0", "1.1"] {
        setup.send_events(vec![from("fp-rel", version)], 1).await;
        let issue = setup.issue(&id).await;
        assert_eq!(
            (&issue["status"], latest(&issue)),
            (&json!("resolved"), current["id"].clone()),
            "{version}"
        );
    }
    setup.send_events(vec![from("fp-rel", "1.2")], 1).await;
    let issue = setup.issue(&id).await;
    assert_eq!(
        (&issue["status"], &issue["resolved_until"], latest(&issue)),
        (&json!("active"), &Value::Null, next["id"].clone())
    );

    setup.send(Method::PATCH, &path, resolve.clone()).await;
    setup
        .send_events(vec![exception("ann", "fp-rel", json!({}))], 1)
        .await;
    let issue = setup.issue(&id).await;
    assert_eq!(
        (&issue["status"], latest(&issue)),
        (&json!("active"), next["id"].clone()),
        "an event without a release reopens"
    );

    setup
        .send_events(vec![exception("ann", "fp-none", json!({}))], 1)
        .await;
    let bare = setup.issue_of("fp-none").await;
    setup
        .send(Method::PATCH, &format!("issues/{bare}/"), resolve.clone())
        .await;
    setup.send_events(vec![from("fp-none", "1.0")], 1).await;
    let issue = setup.issue(&bare).await;
    assert_eq!(
        (&issue["status"], latest(&issue)),
        (&json!("active"), old["id"].clone()),
        "an issue without a release reopens"
    );

    let sentry = |n: u128, release: &str| {
        let mut event = sentry_type_error(&format!("{:032x}", 0xe1_0000 + n), "ann");
        event["release"] = json!(release);
        event
    };
    setup
        .sentry(sentry(1, "shop@1.1"), setup.count().await + 1)
        .await;
    let (_, list) = setup.get("issues/").await;
    let from_sentry = list["results"][0]["id"].as_str().unwrap().to_owned();
    assert!(![&id, &bare].contains(&&from_sentry));
    assert_eq!(latest(&setup.issue(&from_sentry).await), current["id"]);
    setup
        .send(Method::PATCH, &format!("issues/{from_sentry}/"), resolve)
        .await;
    setup
        .sentry(sentry(2, "shop@1.0"), setup.count().await + 1)
        .await;
    assert_eq!(setup.issue(&from_sentry).await["status"], "resolved");
    setup
        .sentry(sentry(3, "shop@1.2.0"), setup.count().await + 1)
        .await;
    let issue = setup.issue(&from_sentry).await;
    assert_eq!(
        (
            &issue["status"],
            latest(&issue),
            &issue["latest_release"]["version"]
        ),
        (&json!("active"), sentry_next["id"].clone(), &json!("1.2.0"))
    );
}

/// `@current?token=` names the token's project on the issue routes, for reads and writes alike.
#[tokio::test]
async fn current_with_a_token_is_that_tokens_project() {
    let setup = Setup::new().await;
    let (_, other_token) = setup.other_project().await;
    setup
        .send_events(vec![exception("ann", "fp-current", json!({}))], 1)
        .await;
    let id = setup.issue_of("fp-current").await;
    let at =
        |token: &str| format!("/api/projects/@current/error_tracking/issues/{id}/?token={token}");
    let resolve = || Some(json!({ "status": "resolved" }));
    let (status, _) = setup.call(Method::GET, &at(&other_token), None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = setup
        .call(Method::PATCH, &at(&other_token), resolve(), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(setup.issue(&id).await["status"], "active");
    let (status, _) = setup
        .call(Method::PATCH, &at(&setup.token), resolve(), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, issue) = setup.call(Method::GET, &at(&setup.token), None, None).await;
    assert_eq!(
        (status, &issue["status"]),
        (StatusCode::OK, &json!("resolved"))
    );
}

/// A stored uuid sent again from a newer release neither reopens its issue nor moves its latest release.
#[tokio::test]
async fn a_repeated_exception_changes_no_issue() {
    let setup = Setup::new().await;
    let current = setup.release("1.1").await;
    setup.release("1.2").await;
    let repeated = "0193a5e0-0000-7000-8000-00000000e1e1";
    let from = |version: &str| {
        let mut event = exception(
            "ann",
            "fp-repeat",
            json!({ "$app_namespace": "shop", "$app_version": version }),
        );
        event["uuid"] = json!(repeated);
        event
    };
    setup.send_events(vec![from("1.1")], 1).await;
    let id = setup.issue_of("fp-repeat").await;
    let resolve = json!({ "status": "resolved", "resolved_until": "new_release" });
    setup
        .send(Method::PATCH, &format!("issues/{id}/"), resolve)
        .await;
    // The writer has passed the repeat once the event after it is stored.
    let marker = exception("ann", "fp-marker", json!({}));
    setup.send_events(vec![from("1.2"), marker], 1).await;
    let issue = setup.issue(&id).await;
    assert_eq!(
        (&issue["status"], &issue["latest_release"]["id"]),
        (&json!("resolved"), &current["id"])
    );
}

/// An issue is assigned to a user of the organization by their id, refused for roles and strangers with PostHog's
/// texts, listed by assignee, and unassigned when the user is removed.
#[tokio::test]
async fn an_issue_is_assigned_to_a_member_until_they_leave() {
    let setup = Setup::new().await;
    let (_, bob) = sign_up(&setup.app, "bob@example.com").await;
    let events = vec![
        exception("ann", "fp-a", json!({})),
        exception("ann", "fp-b", json!({})),
    ];
    setup.send_events(events, 2).await;
    let (a, b) = (setup.issue_of("fp-a").await, setup.issue_of("fp-b").await);
    for _ in 0..2 {
        assert_eq!(
            setup.assign(&a, user(&bob)).await,
            (StatusCode::OK, json!({ "success": true }))
        );
    }
    assert_eq!(
        setup.issue(&a).await["assignee"],
        json!({ "id": bob, "type": "user" })
    );
    setup.assign(&b, user(&bob)).await;
    setup.assign(&b, user(&setup.user)).await;
    assert_eq!(setup.issue(&b).await["assignee"]["id"], json!(setup.user));

    assert_eq!(
        setup.listed_ids(json!({ "assignee": user(&bob) })).await,
        std::slice::from_ref(&a)
    );
    assert_eq!(
        setup
            .listed_ids(json!({ "assignee": user(&setup.user) }))
            .await,
        std::slice::from_ref(&b)
    );
    let role = json!({ "type": "role", "id": uuid::Uuid::now_v7() });
    assert!(
        setup
            .listed_ids(json!({ "assignee": role }))
            .await
            .is_empty()
    );
    assert!(
        setup
            .listed_ids(json!({ "assignee": user("42") }))
            .await
            .is_empty()
    );

    let stranger = uuid::Uuid::now_v7().to_string();
    let cases = [
        (
            user(&stranger),
            "",
            "Assignee user does not belong to this organization.",
        ),
        (
            role.clone(),
            "",
            "Assignee role does not belong to this organization.",
        ),
        (
            json!({ "type": "role", "id": "admins" }),
            "assignee__id",
            "Provide a valid role UUID.",
        ),
        (user("bob"), "assignee__id", "Provide a user ID."),
        (
            json!("bob"),
            "assignee",
            "Invalid data. Expected a dictionary, but got str.",
        ),
        (
            json!({ "type": "team", "id": bob }),
            "assignee__type",
            "\"team\" is not a valid choice.",
        ),
    ];
    for (assignee, attr, detail) in cases {
        let answer = setup.assign(&a, assignee.clone()).await;
        let (status, _, got_attr, got_detail) = refusal(&answer);
        assert_eq!(
            (status, got_attr, got_detail),
            (StatusCode::BAD_REQUEST, attr, detail),
            "{assignee}"
        );
    }
    assert_eq!(setup.issue(&a).await["assignee"]["id"], json!(bob));

    assert_eq!(setup.assign(&b, Value::Null).await.0, StatusCode::OK);
    assert_eq!(setup.issue(&b).await["assignee"], Value::Null);

    let (other, _) = setup.other_project().await;
    let elsewhere = format!("/api/projects/{other}/error_tracking/issues/{a}/assign/");
    let body = json!({ "assignee": user(&setup.user) });
    let (status, _) = setup
        .call(Method::PATCH, &elsewhere, Some(body), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = setup
        .call(
            Method::DELETE,
            &format!("/api/organizations/@current/members/{bob}/"),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(setup.issue(&a).await["assignee"], Value::Null, "D11");
    assert!(
        setup
            .listed_ids(json!({ "assignee": user(&bob) }))
            .await
            .is_empty()
    );
}

/// A merge moves the sources' fingerprints to the target and deletes the sources; their events are kept as they
/// were stored and count for the target from then on.
#[tokio::test]
async fn a_merge_moves_fingerprints_and_keeps_every_event() {
    let setup = Setup::new().await;
    let (_, bob) = sign_up(&setup.app, "bob@example.com").await;
    let now = now_ms();
    let events = vec![
        exception_at("ann", "fp-s1", now - 3 * HOUR, json!({})),
        exception_at("bob", "fp-s1", now - 2 * HOUR, json!({})),
        exception_at("ann", "fp-t", now - HOUR, json!({})),
        exception_at("carol", "fp-s2", now - HOUR, json!({})),
    ];
    setup.send_events(events, 4).await;
    let (target, s1, s2) = (
        setup.issue_of("fp-t").await,
        setup.issue_of("fp-s1").await,
        setup.issue_of("fp-s2").await,
    );
    setup.assign(&s1, user(&bob)).await;
    setup
        .send(
            Method::PATCH,
            &format!("issues/{target}/"),
            json!({ "status": "resolved" }),
        )
        .await;

    let answer = setup.merge(&target, json!([s1, s2, target, s1])).await;
    assert_eq!(answer, (StatusCode::OK, json!({ "success": true })));
    let merged = setup.issue(&target).await;
    assert_eq!(
        merged["status"], "active",
        "an active source reopens the target"
    );
    assert_eq!(
        merged["assignee"],
        json!({ "id": bob, "type": "user" }),
        "the one source assignee"
    );
    assert_eq!(merged["first_seen"], json!(iso(now - 3 * HOUR)));
    for gone in [&s1, &s2] {
        assert_eq!(
            setup.get(&format!("issues/{gone}/")).await.0,
            StatusCode::NOT_FOUND
        );
    }
    let (status, moved) = setup.get(&format!("issues/{s1}/?fingerprint=fp-s1")).await;
    assert_eq!(
        (status, moved),
        (
            StatusCode::PERMANENT_REDIRECT,
            json!({ "issue_id": target })
        )
    );
    let (_, fingerprints) = setup.get(&format!("fingerprints/?issue_id={target}")).await;
    assert_eq!(fingerprints["count"], 3);
    let issues = setup.issues(json!({})).await;
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["aggregations"]["occurrences"], 4);
    assert_eq!(issues[0]["aggregations"]["users"], 3);
    let body = json!({ "issueId": target, "dateRange": { "date_from": "-1d" }, "limit": 20 });
    let (_, events) = setup.query("issue_events", body).await;
    let stored: Vec<&str> = events["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["properties"]["$exception_issue_id"].as_str().unwrap())
        .collect();
    assert_eq!(stored.len(), 4);
    assert_eq!(
        stored.iter().filter(|id| **id == s1).count(),
        2,
        "events keep the issue they were stored with"
    );
    assert_eq!(
        setup.listed_ids(json!({ "assignee": user(&bob) })).await,
        std::slice::from_ref(&target)
    );
    let assignments = oxtrail::models::ErrorIssueAssignment::all()
        .exec(&mut setup.db.clone())
        .await
        .unwrap();
    let assigned: Vec<String> = assignments
        .iter()
        .map(|row| row.issue_id.to_string())
        .collect();
    assert_eq!(
        assigned,
        std::slice::from_ref(&target),
        "the sources' assignments go with them"
    );

    assert_eq!(
        setup.merge(&target, json!([s1])).await,
        (StatusCode::OK, json!({ "success": false }))
    );
    let missing = uuid::Uuid::now_v7().to_string();
    assert_eq!(
        setup.merge(&missing, json!([target])).await.0,
        StatusCode::NOT_FOUND
    );
    let cases = [
        (json!({}), "required", "ids"),
        (json!({ "ids": null }), "null", "ids"),
        (json!({ "ids": "x" }), "not_a_list", "ids"),
        (json!({ "ids": [] }), "empty", "ids"),
        (json!({ "ids": [target, "x"] }), "invalid", "ids__1"),
    ];
    for (body, code, attr) in cases {
        let answer = setup
            .send(
                Method::POST,
                &format!("issues/{target}/merge/"),
                body.clone(),
            )
            .await;
        let (status, got_code, got_attr, _) = refusal(&answer);
        assert_eq!(
            (status, got_code, got_attr),
            (StatusCode::BAD_REQUEST, code, attr),
            "{body}"
        );
    }

    let (other, token) = setup.other_project().await;
    let body = json!({ "api_key": token, "batch": [exception("ann", "fp-other", json!({}))] });
    setup.call(Method::POST, "/batch/", Some(body), None).await;
    setup.stored(5).await;
    let other_path = |rest: &str| format!("/api/projects/{other}/error_tracking/{rest}");
    let (_, found) = setup
        .call(
            Method::GET,
            &other_path("fingerprints/resolve/?fingerprint=fp-other"),
            None,
            None,
        )
        .await;
    let foreign = found["issue_id"].as_str().unwrap().to_owned();
    assert_eq!(
        setup.merge(&target, json!([foreign])).await,
        (StatusCode::OK, json!({ "success": false })),
        "another project's issue isn't merged"
    );
    let body = json!({ "ids": [foreign] });
    let (status, _) = setup
        .call(
            Method::POST,
            &other_path(&format!("issues/{target}/merge/")),
            Some(body),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = setup
        .call(
            Method::GET,
            &other_path(&format!("issues/{foreign}/")),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

/// The target keeps its assignee, takes a source's only when the sources have one between them, and stays
/// suppressed; a resolved target reopens only for an active source.
#[tokio::test]
async fn a_merge_keeps_or_adopts_an_assignee_as_posthogs() {
    let setup = Setup::new().await;
    let (_, bob) = sign_up(&setup.app, "bob@example.com").await;
    let names = [
        "fp-t1", "fp-a1", "fp-b1", "fp-t2", "fp-a2", "fp-t3", "fp-a3", "fp-t4", "fp-a4",
    ];
    let events = names
        .iter()
        .map(|name| exception("ann", name, json!({})))
        .collect();
    setup.send_events(events, names.len()).await;
    let mut ids = std::collections::HashMap::new();
    for name in names {
        ids.insert(name, setup.issue_of(name).await);
    }
    let ann = setup.user.clone();
    setup.assign(&ids["fp-a1"], user(&ann)).await;
    setup.assign(&ids["fp-b1"], user(&bob)).await;
    setup
        .merge(&ids["fp-t1"], json!([ids["fp-a1"], ids["fp-b1"]]))
        .await;
    assert_eq!(
        setup.issue(&ids["fp-t1"]).await["assignee"],
        Value::Null,
        "two assignees"
    );

    setup.assign(&ids["fp-t2"], user(&bob)).await;
    setup.assign(&ids["fp-a2"], user(&ann)).await;
    setup.merge(&ids["fp-t2"], json!([ids["fp-a2"]])).await;
    assert_eq!(
        setup.issue(&ids["fp-t2"]).await["assignee"]["id"],
        json!(bob)
    );

    let status = |status: &str| json!({ "status": status });
    setup
        .send(
            Method::PATCH,
            &format!("issues/{}/", ids["fp-t3"]),
            status("suppressed"),
        )
        .await;
    setup.merge(&ids["fp-t3"], json!([ids["fp-a3"]])).await;
    assert_eq!(setup.issue(&ids["fp-t3"]).await["status"], "suppressed");

    setup
        .send(
            Method::PATCH,
            &format!("issues/{}/", ids["fp-t4"]),
            status("resolved"),
        )
        .await;
    setup
        .send(
            Method::PATCH,
            &format!("issues/{}/", ids["fp-a4"]),
            status("resolved"),
        )
        .await;
    setup.merge(&ids["fp-t4"], json!([ids["fp-a4"]])).await;
    assert_eq!(setup.issue(&ids["fp-t4"]).await["status"], "resolved");
}

/// A split moves each listed fingerprint the issue owns to a new active issue with its events; others are skipped.
#[tokio::test]
async fn a_split_moves_fingerprints_to_new_issues() {
    let setup = Setup::new().await;
    let now = now_ms();
    let events = vec![
        exception_at("ann", "fp-b", now - 3 * HOUR, json!({})),
        exception_at("bob", "fp-b", now - 2 * HOUR, json!({})),
        exception_at("ann", "fp-a", now - 150 * MINUTE, json!({})),
        exception_at("ann", "fp-c", now - HOUR, json!({})),
    ];
    setup.send_events(events, 4).await;
    let a = setup.issue_of("fp-a").await;
    let (b, c) = (setup.issue_of("fp-b").await, setup.issue_of("fp-c").await);
    setup.merge(&a, json!([b, c])).await;
    assert_eq!(
        setup.issue(&a).await["first_seen"],
        json!(iso(now - 3 * HOUR))
    );

    let split = |body: Value| {
        let (setup, path) = (&setup, format!("issues/{a}/split/"));
        async move { setup.send(Method::POST, &path, body).await }
    };
    let (status, answer) = split(json!({ "fingerprints": [
        { "fingerprint": "fp-b", "name": "Cart", "description": "From the cart" },
        { "fingerprint": "fp-c" },
        { "fingerprint": "fp-b", "name": "Twice" },
        { "fingerprint": "fp-elsewhere" },
    ] }))
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (new_b, new_c) = (setup.issue_of("fp-b").await, setup.issue_of("fp-c").await);
    assert_eq!(
        answer,
        json!({ "success": true, "new_issue_ids": [new_b, new_c] })
    );
    let cart = setup.issue(&new_b).await;
    assert_eq!(
        (&cart["name"], &cart["description"], &cart["status"]),
        (&json!("Cart"), &json!("From the cart"), &json!("active"))
    );
    assert_eq!(cart["first_seen"], json!(iso(now - 3 * HOUR)));
    assert_eq!(setup.issue(&new_c).await["name"], "Untitled issue");
    assert_eq!(
        setup.issue(&a).await["first_seen"],
        json!(iso(now - 150 * MINUTE)),
        "from the fingerprint it keeps"
    );
    let issues = setup.issues(json!({})).await;
    let occurrences = |id: &str| {
        let issue = issues.iter().find(|issue| issue["id"] == id).unwrap();
        issue["aggregations"]["occurrences"].clone()
    };
    assert_eq!(
        (occurrences(&a), occurrences(&new_b), occurrences(&new_c)),
        (json!(1), json!(2), json!(1))
    );

    let (_, none) = split(json!({ "fingerprints": [{ "fingerprint": "fp-b" }] })).await;
    assert_eq!(none, json!({ "success": true, "new_issue_ids": [] }));
    let many = |count: usize| {
        let entries: Vec<Value> = (0..count)
            .map(|n| json!({ "fingerprint": format!("fp-x{n}") }))
            .collect();
        json!({ "fingerprints": entries })
    };
    assert_eq!(split(many(1_000)).await.1["new_issue_ids"], json!([]));
    assert_eq!(
        refusal(&split(many(1_001)).await),
        (
            StatusCode::BAD_REQUEST,
            "max_length",
            "fingerprints",
            "`fingerprints` has 1001 items; a split takes at most 1000."
        )
    );
    let long = |bytes: usize| json!({ "fingerprints": [{ "fingerprint": "f".repeat(bytes) }] });
    assert_eq!(split(long(1_024)).await.0, StatusCode::OK);
    assert_eq!(
        refusal(&split(long(1_025)).await).2,
        "fingerprints__0__fingerprint"
    );
    let name = json!({ "fingerprints": [{ "fingerprint": "fp-a", "name": "n".repeat(1_001) }] });
    assert_eq!(refusal(&split(name).await).2, "fingerprints__0__name");
    assert_eq!(
        refusal(&split(json!({ "fingerprints": "fp-a" })).await).1,
        "not_a_list"
    );
    let answer = split(json!({ "fingerprints": [1] })).await;
    assert_eq!(
        refusal(&answer).3,
        "Invalid data. Expected a dictionary, but got int."
    );

    let (other, _) = setup.other_project().await;
    let body = json!({ "fingerprints": [{ "fingerprint": "fp-a" }] });
    let (status, _) = setup
        .call(
            Method::POST,
            &format!("/api/projects/{other}/error_tracking/issues/{a}/split/"),
            Some(body),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(setup.issue_of("fp-a").await, a);
}

/// A bulk change sets the status or assignee of the project's issues among `ids` and skips the rest.
#[tokio::test]
async fn a_bulk_change_sets_status_or_assignee() {
    let setup = Setup::new().await;
    let (_, bob) = sign_up(&setup.app, "bob@example.com").await;
    let events = vec![
        exception("ann", "fp-a", json!({})),
        exception("ann", "fp-b", json!({})),
    ];
    setup.send_events(events, 2).await;
    let (a, b) = (setup.issue_of("fp-a").await, setup.issue_of("fp-b").await);
    let (other, token) = setup.other_project().await;
    let body = json!({ "api_key": token, "batch": [exception("ann", "fp-other", json!({}))] });
    setup.call(Method::POST, "/batch/", Some(body), None).await;
    setup.stored(3).await;
    let other_issue = |rest: &str| format!("/api/projects/{other}/error_tracking/{rest}");
    let (_, found) = setup
        .call(
            Method::GET,
            &other_issue("fingerprints/resolve/?fingerprint=fp-other"),
            None,
            None,
        )
        .await;
    let foreign = found["issue_id"].as_str().unwrap().to_owned();
    let bulk = |body: Value| {
        let setup = &setup;
        async move { setup.send(Method::POST, "issues/bulk/", body).await }
    };

    let missing = uuid::Uuid::now_v7().to_string();
    let answer = bulk(
        json!({ "action": "set_status", "status": "resolved", "resolved_until": "new_release",
        "ids": [a, b, foreign, missing] }),
    )
    .await;
    assert_eq!(answer, (StatusCode::OK, json!({ "success": true })));
    for id in [&a, &b] {
        let issue = setup.issue(id).await;
        assert_eq!(
            (&issue["status"], &issue["resolved_until"]),
            (&json!("resolved"), &json!("new_release"))
        );
    }
    let (_, untouched) = setup
        .call(
            Method::GET,
            &other_issue(&format!("issues/{foreign}/")),
            None,
            None,
        )
        .await;
    assert_eq!(untouched["status"], "active");
    bulk(json!({ "action": "assign", "assignee": user(&bob), "ids": [a, foreign] })).await;
    assert_eq!(setup.issue(&a).await["assignee"]["id"], json!(bob));
    bulk(json!({ "action": "assign", "assignee": null, "ids": [a] })).await;
    assert_eq!(setup.issue(&a).await["assignee"], Value::Null);
    bulk(json!({ "action": "set_status", "status": "active", "ids": [a] })).await;
    assert_eq!(setup.issue(&a).await["resolved_until"], Value::Null);

    let cases = [
        (
            json!({ "ids": "x", "action": "set_status", "status": "x" }),
            "ids",
            "Provide a list of valid issue UUIDs.",
        ),
        (
            json!({ "ids": [a, 1], "action": "set_status", "status": "x" }),
            "ids",
            "Provide a list of valid issue UUIDs.",
        ),
        (
            json!({ "ids": [a], "action": "set_status", "status": "x", "resolved_until": "later" }),
            "",
            "Invalid resolved_until",
        ),
        (
            json!({ "ids": [a], "action": "set_status", "status": "active", "resolved_until": "new_release" }),
            "",
            "Send resolved_until only with action set_status and status resolved.",
        ),
        (
            json!({ "ids": [a], "action": "set_status", "status": "archived" }),
            "",
            "Invalid status",
        ),
        (
            json!({ "ids": [a], "action": "assign", "assignee": user("bob") }),
            "assignee__id",
            "Provide a user ID.",
        ),
    ];
    for (body, attr, detail) in cases {
        let answer = bulk(body.clone()).await;
        let (status, _, got_attr, got_detail) = refusal(&answer);
        assert_eq!(
            (status, got_attr, got_detail),
            (StatusCode::BAD_REQUEST, attr, detail),
            "{body}"
        );
    }
    let ids = |count: usize| -> Vec<String> {
        (0..count)
            .map(|_| uuid::Uuid::now_v7().to_string())
            .collect()
    };
    let answer =
        bulk(json!({ "action": "set_status", "status": "resolved", "ids": ids(1_000) })).await;
    assert_eq!(answer.0, StatusCode::OK);
    let answer =
        bulk(json!({ "action": "set_status", "status": "resolved", "ids": ids(1_001) })).await;
    assert_eq!(
        refusal(&answer),
        (
            StatusCode::BAD_REQUEST,
            "max_length",
            "ids",
            "`ids` has 1001 items; a bulk change takes at most 1000."
        )
    );
}

/// The fingerprints of a project are listed, found by id and resolved to their issue; another project's aren't.
#[tokio::test]
async fn fingerprints_are_listed_found_and_resolved() {
    let setup = Setup::new().await;
    let now = now_ms();
    let events = vec![
        exception_at("ann", "fp-a", now - 2 * HOUR, json!({})),
        exception_at("ann", "fp-b", now - HOUR, json!({})),
    ];
    setup.send_events(events, 2).await;
    let (a, b) = (setup.issue_of("fp-a").await, setup.issue_of("fp-b").await);
    setup.merge(&a, json!([b])).await;
    let (status, list) = setup.get(&format!("fingerprints/?issue_id={a}")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["count"], 2);
    let results = list["results"].as_array().unwrap();
    let fingerprints: Vec<&Value> = results.iter().map(|row| &row["fingerprint"]).collect();
    assert_eq!(fingerprints, [&json!("fp-a"), &json!("fp-b")]);
    let first = &results[0];
    assert_eq!(
        first,
        &json!({ "id": first["id"], "fingerprint": "fp-a", "issue_id": a, "created_at": iso(now - 2 * HOUR) })
    );
    assert_eq!(setup.get("fingerprints/").await.1["count"], 2);
    let id = first["id"].as_str().unwrap();
    assert_eq!(
        setup.get(&format!("fingerprints/{id}/")).await,
        (StatusCode::OK, first.clone())
    );
    let resolved = setup.get("fingerprints/resolve/?fingerprint=fp-b").await;
    assert_eq!(
        (resolved.0, &resolved.1["issue_id"]),
        (StatusCode::OK, &json!(a))
    );

    let random = uuid::Uuid::now_v7();
    let cases = [
        (
            "fingerprints/?issue_id=x".to_owned(),
            StatusCode::BAD_REQUEST,
            "issue_id must be a valid UUID",
        ),
        (
            "fingerprints/x/".to_owned(),
            StatusCode::BAD_REQUEST,
            "Invalid fingerprint id",
        ),
        (format!("fingerprints/{random}/"), StatusCode::NOT_FOUND, ""),
        (
            "fingerprints/resolve/".to_owned(),
            StatusCode::BAD_REQUEST,
            "fingerprint query parameter is required",
        ),
        (
            "fingerprints/resolve/?fingerprint=nope".to_owned(),
            StatusCode::NOT_FOUND,
            "Fingerprint not found",
        ),
    ];
    for (path, status, detail) in cases {
        let answer = setup.get(&path).await;
        assert_eq!(answer.0, status, "{path}: {}", answer.1);
        if !detail.is_empty() {
            assert_eq!(answer.1["detail"], detail, "{path}");
        }
    }
    let long = "f".repeat(1_025);
    let answer = setup
        .get(&format!("fingerprints/resolve/?fingerprint={long}"))
        .await;
    assert_eq!(refusal(&answer).0, StatusCode::BAD_REQUEST);

    let (other, _) = setup.other_project().await;
    let elsewhere = |rest: &str| format!("/api/projects/{other}/error_tracking/{rest}");
    let (status, _) = setup
        .call(
            Method::GET,
            &elsewhere(&format!("fingerprints/{id}/")),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, list) = setup
        .call(Method::GET, &elsewhere("fingerprints/"), None, None)
        .await;
    assert_eq!(list["count"], 0);
}

fn exception_list(kind: &str, value: &str, function: &str, file: &str, handled: bool) -> Value {
    json!([{
        "type": kind, "value": value, "mechanism": { "type": "generic", "handled": handled },
        "stacktrace": { "type": "raw", "frames": [
            { "platform": "web:javascript", "filename": file, "function": function, "in_app": true, "lineno": 3, "colno": 9 }
        ] }
    }])
}

/// Three active issues whose six orders all differ, and a resolved one: `(ids, ann's person id, release)`.
async fn listed_issues(setup: &Setup) -> ([String; 4], String, Value) {
    let release = setup.release("1.0").await;
    let now = now_ms();
    let cart = json!({ "$exception_level": "info", "$current_url": "https://shop.example.com/cart",
        "$session_id": "shared", "$exception_list": exception_list("TypeError",
        "Cannot read properties of undefined (reading 'id')", "getCartItem", "https://shop.example.com/static/cart.js", true) });
    let totals = json!({ "$exception_level": "fatal", "$lib": "posthog-node",
        "$current_url": "https://shop.example.com/checkout", "$app_namespace": "shop", "$app_version": "1.0",
        "$exception_list": exception_list("RangeError", "Invalid array length", "sumTotals", "https://api.example.com/static/totals.js", true) });
    let account = json!({ "$current_url": "https://shop.example.com/account",
        "$exception_list": exception_list("NetworkError", "Failed to fetch", "loadAccount", "https://shop.example.com/static/account.js", false) });
    let with = |base: &Value, extra: Value| {
        let mut properties = base.clone();
        properties
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        properties
    };
    let events = vec![
        json!({ "event": "$set", "distinct_id": "ann", "properties": { "$set": { "email": "ann@shop.test" } } }),
        exception_at(
            "bob",
            "fp-3",
            now - 48 * HOUR,
            with(&account, json!({ "$session_id": "b0" })),
        ),
        exception_at("ann", "fp-1", now - 150 * MINUTE, cart.clone()),
        exception_at("bob", "fp-1", now - 100 * MINUTE, cart.clone()),
        exception_at("dan", "fp-1", now - 60 * MINUTE, cart.clone()),
        exception_at(
            "carol",
            "fp-2",
            now - 180 * MINUTE,
            with(&totals, json!({ "$session_id": "c1" })),
        ),
        exception_at(
            "carol",
            "fp-2",
            now - 30 * MINUTE,
            with(&totals, json!({ "$session_id": "c2" })),
        ),
        exception_at(
            "bob",
            "fp-3",
            now - 130 * MINUTE,
            with(&account, json!({ "$session_id": "b1" })),
        ),
        exception_at(
            "bob",
            "fp-3",
            now - 125 * MINUTE,
            with(&account, json!({ "$session_id": "b2" })),
        ),
        exception_at(
            "ann",
            "fp-3",
            now - 122 * MINUTE,
            with(&account, json!({ "$session_id": "a1" })),
        ),
        exception_at(
            "ann",
            "fp-3",
            now - 120 * MINUTE,
            with(&account, json!({ "$session_id": "a2" })),
        ),
        exception_at("ann", "fp-4", now - 10 * MINUTE, json!({})),
    ];
    setup.send_events(events, 12).await;
    let mut ids = Vec::new();
    for fingerprint in ["fp-1", "fp-2", "fp-3", "fp-4"] {
        ids.push(setup.issue_of(fingerprint).await);
    }
    setup
        .send(
            Method::PATCH,
            &format!("issues/{}/", ids[3]),
            json!({ "status": "resolved" }),
        )
        .await;
    let (_, persons) = setup
        .call(
            Method::GET,
            &format!(
                "/api/projects/{}/persons/?search=ann@shop.test",
                setup.project
            ),
            None,
            None,
        )
        .await;
    let ann = persons["results"][0]["id"].as_str().unwrap().to_owned();
    (ids.try_into().unwrap(), ann, release)
}

/// Every filter the MCP tools send narrows the issue list, and every order sorts it both ways.
#[tokio::test]
async fn the_issue_list_applies_every_filter_and_order() {
    let setup = Setup::new().await;
    let ([i1, i2, i3, i4], ann, release) = listed_issues(&setup).await;
    let ids = |list: &[&String]| -> Vec<String> { list.iter().map(|id| (*id).clone()).collect() };
    let orders = [
        ("occurrences", [&i3, &i1, &i2]),
        ("users", [&i1, &i3, &i2]),
        ("sessions", [&i3, &i2, &i1]),
        ("last_seen", [&i2, &i1, &i3]),
        ("first_seen", [&i1, &i2, &i3]),
        ("severity", [&i2, &i3, &i1]),
    ];
    for (order, expected) in orders {
        let descending = setup.listed_ids(json!({ "orderBy": order })).await;
        assert_eq!(descending, ids(&expected), "{order}");
        let ascending = setup
            .listed_ids(json!({ "orderBy": order, "orderDirection": "ASC" }))
            .await;
        let mut reversed = ids(&expected);
        reversed.reverse();
        assert_eq!(ascending, reversed, "{order} ASC");
    }
    let issues = setup.issues(json!({ "orderBy": "users" })).await;
    let by_default = setup.issues(json!({})).await;
    for issue in &issues {
        let same = by_default
            .iter()
            .find(|other| other["id"] == issue["id"])
            .unwrap();
        assert_eq!(
            issue["aggregations"], same["aggregations"],
            "users and sessions either way"
        );
    }
    let first = by_default
        .iter()
        .find(|issue| issue["id"] == json!(i1))
        .unwrap();
    assert_eq!(
        first["aggregations"],
        json!({ "occurrences": 3, "users": 3, "sessions": 1 })
    );

    let cases = [
        (json!({ "library": ["posthog-node"] }), vec![&i2]),
        (json!({ "library": "web" }), vec![&i3, &i1]),
        (json!({ "release": "1.0" }), vec![&i2]),
        (json!({ "release": release["id"] }), vec![&i2]),
        (json!({ "release": "9.9" }), vec![]),
        (json!({ "fingerprint": ["fp-1", "fp-2"] }), vec![&i1, &i2]),
        (json!({ "url": "CHECKOUT" }), vec![&i2]),
        (json!({ "personId": ann }), vec![&i3, &i1]),
        (json!({ "user": "ann@shop" }), vec![&i3, &i1]),
        (json!({ "user": "carol" }), vec![&i2]),
        (json!({ "filePath": "totals.js" }), vec![&i2]),
        (
            json!({ "firstSeenAfter": iso(now_ms() - 24 * HOUR) }),
            vec![&i1, &i2],
        ),
        (json!({ "searchQuery": "network" }), vec![&i3]),
        (json!({ "searchQuery": "\"cannot read\"" }), vec![&i1]),
        (json!({ "searchQuery": "'failed to'" }), vec![&i3]),
        (json!({ "searchQuery": "cannot fetch" }), vec![]),
        (json!({ "searchQuery": "ann@shop.test" }), vec![&i3, &i1]),
        (json!({ "searchQuery": "sumtotals" }), vec![&i2]),
        (
            json!({ "filterGroup": [{ "type": "event", "key": "$current_url", "operator": "icontains", "value": "account" }] }),
            vec![&i3],
        ),
        (
            json!({ "filterGroup": [{ "type": "error_tracking_issue", "key": "severity", "operator": "exact", "value": ["critical", "high"] }] }),
            vec![&i3, &i2],
        ),
        (
            json!({ "filterGroup": [{ "type": "error_tracking_issue", "key": "severity", "operator": "is_not_set" }] }),
            vec![],
        ),
        (json!({ "status": "all" }), vec![&i3, &i1, &i2, &i4]),
        (json!({ "status": "resolved" }), vec![&i4]),
        (json!({ "status": "archived" }), vec![]),
    ];
    for (filter, expected) in cases {
        assert_eq!(
            setup.listed_ids(filter.clone()).await,
            ids(&expected),
            "{filter}"
        );
    }
    let answer = setup
        .query(
            "issues",
            json!({ "filterGroup": [{ "type": "hogql", "key": "1 = 1" }], "dateRange": { "date_from": "-1d" } }),
        )
        .await;
    assert_eq!(
        refusal(&answer),
        (
            StatusCode::BAD_REQUEST,
            "invalid",
            "filterGroup",
            "HogQL property filters are not supported here."
        )
    );

    for (offset, id, more) in [(0, &i3, true), (1, &i1, true), (2, &i2, false)] {
        let body = json!({ "limit": 1, "offset": offset, "dateRange": { "date_from": "-1d" } });
        let (_, page) = setup.query("issues", body).await;
        assert_eq!(page["results"][0]["id"], json!(id), "{offset}");
        assert_eq!(page["hasMore"], more, "{offset}");
        let next = if more { json!(offset + 1) } else { Value::Null };
        assert_eq!(
            (&page["limit"], &page["offset"], &page["nextOffset"]),
            (&json!(1), &json!(offset), &next)
        );
    }
    let issues = setup.issues(json!({ "volumeResolution": 4 })).await;
    for issue in &issues {
        let range = issue["aggregations"]["volumeRange"].as_array().unwrap();
        assert_eq!(range.len(), 4);
        let sum: i64 = range.iter().map(|count| count.as_i64().unwrap()).sum();
        assert_eq!(json!(sum), issue["aggregations"]["occurrences"]);
        assert_eq!(
            issue["aggregations"]["volume_buckets"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
    }

    let body = json!({ "issueId": i2, "dateRange": { "date_from": "-1d" }, "includeSparkline": true,
        "includeBreakdown": true });
    let (status, issue) = setup.query("issue", body).await;
    assert_eq!(status, StatusCode::OK, "{issue}");
    assert_eq!(issue["first_release"]["version"], "1.0");
    assert_eq!(issue["latest_release"]["project"], "shop");
    assert_eq!(
        issue["impact"],
        json!({ "occurrences": 2, "users": 1, "sessions": 2 })
    );
    assert_eq!(issue["sparkline"].as_array().unwrap().len(), 12);
    assert!(issue.get("breakdown").is_none(), "D10");
    let body = json!({ "issueId": i4, "dateRange": { "date_from": "-1d" } });
    let (_, bare) = setup.query("issue", body).await;
    assert_eq!(
        bare["first_release"],
        json!({}),
        "PostHog's extract_release without one"
    );
    let now = now_ms();
    let quiet = json!({ "date_from": iso(now - 24 * HOUR), "date_to": iso(now - HOUR), "explicitDate": true });
    let (_, quiet) = setup
        .query("issue", json!({ "issueId": i4, "dateRange": quiet }))
        .await;
    assert_eq!(
        (&quiet["last_seen"], &quiet["first_release"]),
        (&Value::Null, &Value::Null)
    );
}

/// Every size the issue queries take is bounded: answered at the bound, refused with a 400 one past it.
#[test]
fn the_issue_queries_refuse_one_past_each_bound() {
    let runtime = oxtrail::runtime().unwrap();
    runtime.block_on(runtime.spawn(each_bound())).unwrap();
}

/// On the server's runtime: a debug build needs more stack than a test thread has for 200 filters.
async fn each_bound() {
    let setup = Setup::new().await;
    let day = json!({ "date_from": "-1d" });
    let words = |count: usize| {
        (0..count)
            .map(|n| format!("w{n}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let values = |count: usize| (0..count).map(|n| format!("v{n}")).collect::<Vec<_>>();
    let from = "2026-01-01T00:00:00Z";
    let to = |days: i64| {
        let start: jiff::Timestamp = from.parse().unwrap();
        (start + jiff::SignedDuration::from_hours(24 * days)).to_string()
    };
    let icontains = |count: usize| {
        (0..count)
            .map(|n| json!({ "type": "event", "key": "$current_url", "operator": "icontains", "value": format!("u{n}") }))
            .collect::<Vec<_>>()
    };
    let exact = |count: usize| {
        (0..count)
            .map(|n| json!({ "type": "event", "key": "$lib", "operator": "exact", "value": format!("l{n}") }))
            .collect::<Vec<_>>()
    };
    let cases = [
        (
            "limit",
            json!({ "limit": 100 }),
            json!({ "limit": 101 }),
            "limit is 101; it must be from 1 to 100.",
        ),
        (
            "volumeResolution",
            json!({ "volumeResolution": 200 }),
            json!({ "volumeResolution": 201 }),
            "volumeResolution is 201; it must be from 0 to 200.",
        ),
        (
            "searchQuery",
            json!({ "searchQuery": "a".repeat(500) }),
            json!({ "searchQuery": "a".repeat(501) }),
            "",
        ),
        (
            "searchQuery",
            json!({ "searchQuery": words(16) }),
            json!({ "searchQuery": words(17) }),
            "searchQuery has 17 words; it can have at most 16.",
        ),
        (
            "library",
            json!({ "library": values(100) }),
            json!({ "library": values(101) }),
            "",
        ),
        (
            "fingerprint",
            json!({ "fingerprint": values(100) }),
            json!({ "fingerprint": values(101) }),
            "",
        ),
        (
            "fingerprint",
            json!({ "fingerprint": ["f".repeat(1_024)] }),
            json!({ "fingerprint": ["f".repeat(1_025)] }),
            "The fingerprint is 1025 bytes; it can be at most 1024.",
        ),
        (
            "release",
            json!({ "release": "r".repeat(500) }),
            json!({ "release": "r".repeat(501) }),
            "",
        ),
        (
            "user",
            json!({ "user": "u".repeat(500) }),
            json!({ "user": "u".repeat(501) }),
            "",
        ),
        (
            "url",
            json!({ "url": "u".repeat(1_000) }),
            json!({ "url": "u".repeat(1_001) }),
            "",
        ),
        (
            "filePath",
            json!({ "filePath": "p".repeat(1_000) }),
            json!({ "filePath": "p".repeat(1_001) }),
            "",
        ),
        (
            "dateRange",
            json!({ "dateRange": { "date_from": from, "date_to": to(400) } }),
            json!({ "dateRange": { "date_from": from, "date_to": to(401) } }),
            "The date range is 401 days; it can be at most 400.",
        ),
        (
            "",
            json!({ "searchQuery": words(16), "user": "ann", "url": "/cart", "filterGroup": icontains(1) }),
            json!({ "searchQuery": words(16), "user": "ann", "url": "/cart", "filterGroup": icontains(2) }),
            "",
        ),
        (
            "",
            json!({ "filterGroup": exact(200) }),
            json!({ "filterGroup": exact(201) }),
            "",
        ),
    ];
    for (attr, within, past, detail) in cases {
        let with_range = |body: &Value| {
            let mut body = body.clone();
            if body.get("dateRange").is_none() {
                body["dateRange"] = day.clone();
            }
            body
        };
        let (status, answer) = setup.query("issues", with_range(&within)).await;
        assert_eq!(status, StatusCode::OK, "{within}: {answer}");
        let answer = setup.query("issues", with_range(&past)).await;
        assert_eq!(answer.0, StatusCode::BAD_REQUEST, "{past}: {}", answer.1);
        if !attr.is_empty() {
            assert_eq!(answer.1["attr"], attr, "{past}");
        }
        if !detail.is_empty() {
            assert_eq!(answer.1["detail"], detail, "{past}");
        }
    }

    setup
        .send_events(vec![exception("ann", "fp-bound", json!({}))], 1)
        .await;
    let issue = setup.issue_of("fp-bound").await;
    for (kind, extra) in [
        ("issue", json!({})),
        ("issue_events", json!({ "limit": 20 })),
    ] {
        let mut body =
            json!({ "issueId": issue, "dateRange": { "date_from": from, "date_to": to(400) } });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, answer) = setup.query(kind, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {answer}");
        body["dateRange"]["date_to"] = json!(to(401));
        assert_eq!(
            setup.query(kind, body).await.0,
            StatusCode::BAD_REQUEST,
            "{kind}"
        );
    }
    let body = json!({ "issueId": issue, "limit": 21, "dateRange": day });
    let answer = setup.query("issue_events", body).await;
    assert_eq!(refusal(&answer).3, "limit is 21; it must be from 1 to 20.");
}

/// A merge takes 1,000 issues in one transaction and refuses 1,001; the issue list cuts its page at 1,000.
#[tokio::test]
async fn a_merge_takes_a_thousand_issues() {
    let setup = Setup::new().await;
    for chunk in 0..3 {
        let events = (0..334)
            .map(|n| chunk * 334 + n)
            .filter(|n| *n < 1_001)
            .map(|n| exception("ann", &format!("fp-{n}"), json!({})))
            .collect::<Vec<_>>();
        let count = events.len();
        setup.send_events(events, count).await;
    }
    let (status, page) = setup.get("issues/?limit=5000").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["count"], 1_001);
    let mut ids: Vec<String> = page["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 1_000, "a page is at most 1,000");
    let (_, rest) = setup.get("issues/?limit=1000&offset=1000").await;
    ids.push(rest["results"][0]["id"].as_str().unwrap().to_owned());
    let target = ids[0].clone();
    let answer = setup.merge(&target, json!(ids)).await;
    assert_eq!(
        refusal(&answer),
        (
            StatusCode::BAD_REQUEST,
            "max_length",
            "ids",
            "`ids` has 1001 items; a merge takes at most 1000."
        )
    );
    let answer = setup.merge(&target, json!(ids[1..])).await;
    assert_eq!(answer, (StatusCode::OK, json!({ "success": true })));
    assert_eq!(setup.get("issues/").await.1["count"], 1);
    let (_, fingerprints) = setup
        .get(&format!("fingerprints/?issue_id={target}&limit=10"))
        .await;
    assert_eq!(fingerprints["count"], 1_001);
    let issues = setup.issues(json!({})).await;
    assert_eq!(issues[0]["aggregations"]["occurrences"], 1_001);
}
