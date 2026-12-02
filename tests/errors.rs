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
