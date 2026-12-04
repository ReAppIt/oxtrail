//! The dashboard's REST API: projects, events and persons, behind sign-in.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::persons;
use serde_json::{Value, json};
use tower::ServiceExt;

const T0: i64 = 1_767_225_600_000;

struct Setup {
    app: Router,
    db: toasty::Db,
    cookie: Option<String>,
}

impl Setup {
    /// A fresh Oxtrail with Ann signed in.
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10);
        let mut setup = Self {
            app: router(AppState::new(db.clone(), events)),
            db,
            cookie: None,
        };
        let request = Request::post("/api/signup")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "Ann", "email": "ann@example.com", "password": "correct horse battery" })
                    .to_string(),
            ))
            .unwrap();
        let response = setup.app.clone().oneshot(request).await.unwrap();
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        setup.cookie = Some(cookie.split(';').next().unwrap().to_owned());
        setup
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(cookie) = &self.cookie {
            request = request.header(header::COOKIE, cookie);
        }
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
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.call(Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    /// Writes events through the real writer, persons included; `minute` orders them.
    async fn send(&self, project: uuid::Uuid, events: &[(&str, &str, Value, i64)]) {
        let (writer, task) = EventWriter::start(self.db.clone(), 1_000);
        let batch = events
            .iter()
            .map(|(event, distinct_id, properties, minute)| {
                let mut properties = properties.as_object().unwrap().clone();
                let person = persons::prepare(event, &mut properties);
                let exception = oxtrail::errors::prepare(event, &mut properties);
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: project,
                    event: (*event).to_owned(),
                    distinct_id: (*distinct_id).to_owned(),
                    timestamp_ms: T0 + minute * 60_000,
                    received_at_ms: T0 + minute * 60_000,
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
}

fn names(list: &Value) -> Vec<&str> {
    list["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["event"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn everything_needs_sign_in() {
    let mut setup = Setup::new().await;
    setup.cookie = None;
    for path in [
        "/api/projects/",
        "/api/projects/00000000-0000-0000-0000-000000000000/events/",
    ] {
        let (status, body) = setup.call(Method::GET, path, None).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::UNAUTHORIZED, Some("not_authenticated")),
            "{path}"
        );
    }
}

#[tokio::test]
async fn projects() {
    let setup = Setup::new().await;
    assert_eq!(setup.get("/api/projects/").await["results"], json!([]));
    let (status, project) = setup
        .call(
            Method::POST,
            "/api/projects/",
            Some(json!({ "name": "  Web shop " })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(project["name"], "Web shop");
    assert!(project["api_token"].as_str().unwrap().starts_with("phc_"));
    let id = project["id"].as_i64().unwrap();
    assert_eq!(setup.get(&format!("/api/projects/{id}/")).await, project);
    let uuid = project["uuid"].as_str().unwrap();
    assert_eq!(setup.get(&format!("/api/projects/{uuid}/")).await, project);
    assert_eq!(
        setup.get("/api/projects/").await["results"],
        json!([project])
    );

    let (status, body) = setup
        .call(Method::POST, "/api/projects/", Some(json!({ "name": " " })))
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_name"))
    );
    for path in [
        "/api/projects/nope/",
        "/api/projects/00000000-0000-0000-0000-000000000000/events/",
    ] {
        assert_eq!(
            setup.call(Method::GET, path, None).await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

/// PostHog's MCP server and CLI name projects by number, under `projects` or `environments`,
/// with or without a trailing slash.
#[tokio::test]
async fn projects_by_number_or_uuid_on_every_path() {
    let setup = Setup::new().await;
    let mut created = Vec::new();
    for name in ["Shop", "Blog"] {
        let (_, project) = setup
            .call(
                Method::POST,
                "/api/projects/",
                Some(json!({ "name": name })),
            )
            .await;
        created.push(project);
    }
    let [shop, blog] = [&created[0], &created[1]];
    assert_eq!(
        (shop["id"].as_i64(), blog["id"].as_i64()),
        (Some(1), Some(2))
    );
    assert_eq!(shop["project_id"], shop["id"]);
    assert!(uuid::Uuid::parse_str(shop["uuid"].as_str().unwrap()).is_ok());
    assert_eq!(shop["autocapture_exceptions_opt_in"], true);
    assert_eq!(
        (&shop["surveys_opt_in"], &shop["heatmaps_opt_in"]),
        (&json!(false), &json!(false))
    );

    let organization = setup.get("/api/organizations/").await["results"][0]["id"].clone();
    let organization = organization.as_str().unwrap();
    for path in [
        "/api/projects/2/".to_owned(),
        "/api/projects/2".to_owned(),
        format!("/api/projects/{}/", blog["uuid"].as_str().unwrap()),
        "/api/environments/2".to_owned(),
        format!("/api/organizations/{organization}/projects/2/"),
        format!("/api/organizations/{organization}/projects/2"),
    ] {
        assert_eq!(setup.get(&path).await["name"], "Blog", "{path}");
    }
    assert_eq!(setup.get("/api/projects/@current/").await["name"], "Shop");
    assert_eq!(
        setup.get("/api/projects/1/events").await["results"],
        json!([])
    );
    assert_eq!(
        setup.get("/api/environments/1/events/").await["results"],
        json!([])
    );
    let (status, _) = setup
        .call(Method::GET, "/api/organizations/@current/projects/3/", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, renamed) = setup
        .call(
            Method::PATCH,
            &format!("/api/organizations/{organization}/projects/2/"),
            Some(json!({ "name": "Blog posts", "timezone": "Europe/Berlin" })),
        )
        .await;
    assert_eq!(
        (status, &renamed["name"]),
        (StatusCode::OK, &json!("Blog posts"))
    );
    assert_eq!(renamed["id"], 2);

    // What the MCP server looks up around a tool call, empty.
    for (path, answer) in [
        (
            "integrations/?limit=100",
            json!({ "count": 0, "next": null, "previous": null, "results": [] }),
        ),
        (
            "business_knowledge/sources/availability/",
            json!({ "has_sources": false, "has_repositories": false }),
        ),
        (
            "data_catalog/metric_availability",
            json!({ "has_metrics": false }),
        ),
        (
            "mcp_server_installations/available_tools/",
            json!({ "servers": [] }),
        ),
    ] {
        assert_eq!(
            setup.get(&format!("/api/environments/1/{path}")).await,
            answer,
            "{path}"
        );
    }

    // Anything else under /api/ says what Oxtrail doesn't serve.
    for (method, path, feature) in [
        (
            Method::GET,
            "/api/projects/1/feature_flags/my_flags/",
            "feature flags my flags",
        ),
        (
            Method::POST,
            "/api/environments/1/mcp_tools/execute_sql/",
            "the execute sql MCP tool",
        ),
        (
            Method::PATCH,
            "/api/projects/1/error_tracking/issues/0b1f6f3a-0c51-4c7e-9b5e-2b8f8f8f8f8f/assign/",
            "error tracking issues assign",
        ),
        (
            Method::GET,
            "/api/organizations/@current/members",
            "organization members",
        ),
        (
            Method::POST,
            "/api/projects/1/surveys/0b1f6f3a-0c51-4c7e-9b5e-2b8f8f8f8f8f/summarize_responses/",
            "survey summaries",
        ),
    ] {
        let (status, body) = setup.call(method, path, None).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::NOT_FOUND,
                json!({ "type": "invalid_request", "code": "not_found",
                    "detail": format!("Oxtrail doesn't serve {feature} yet."), "attr": null })
            ),
            "{path}"
        );
    }
}

#[tokio::test]
async fn events_newest_first_with_filters_and_pages() {
    let setup = Setup::new().await;
    let (_, project) = setup
        .call(
            Method::POST,
            "/api/projects/",
            Some(json!({ "name": "Web" })),
        )
        .await;
    let id = project["id"].as_i64().unwrap();
    let project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
    setup
        .send(project_id, &[
            ("$pageview", "anon-1", json!({ "$process_person_profile": false, "$current_url": "https://shop.example/" }), 0),
            ("$identify", "user-1", json!({ "$anon_distinct_id": "anon-1", "$set": { "email": "ann@shop.example" } }), 1),
            ("signed_up", "user-1", json!({ "plan": "pro" }), 2),
            ("$pageview", "user-2", json!({}), 3),
        ])
        .await;

    let all = setup.get(&format!("/api/projects/{id}/events/")).await;
    assert_eq!(
        names(&all),
        ["$pageview", "signed_up", "$identify", "$pageview"]
    );
    assert_eq!(all["next"], Value::Null);
    let signed_up = &all["results"][1];
    assert_eq!(signed_up["properties"]["plan"], "pro");
    assert_eq!(signed_up["timestamp"], "2026-01-01T00:02:00Z");
    assert_eq!(signed_up["person"]["name"], "ann@shop.example");
    assert_eq!(signed_up["person"]["is_identified"], true);
    // The anonymous pageview came before identify, and now belongs to the same person.
    assert_eq!(all["results"][3]["person"]["id"], signed_up["person"]["id"]);

    let pageviews = setup
        .get(&format!("/api/projects/{id}/events/?event=%24pageview"))
        .await;
    assert_eq!(names(&pageviews), ["$pageview", "$pageview"]);
    let person = signed_up["person"]["id"].as_str().unwrap();
    let theirs = setup
        .get(&format!("/api/projects/{id}/events/?person_id={person}"))
        .await;
    assert_eq!(names(&theirs), ["signed_up", "$identify", "$pageview"]);

    let window = setup
        .get(&format!(
            "/api/projects/{id}/events/?after=2026-01-01T00:00:00Z&before=2026-01-01%2000:03:00"
        ))
        .await;
    assert_eq!(
        names(&window),
        ["signed_up", "$identify"],
        "both ends exclusive"
    );
    let (status, body) = setup
        .call(
            Method::GET,
            &format!("/api/projects/{id}/events/?after=yesterday"),
            None,
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_after"))
    );
    // A regex filter's pattern stops at 1 KiB.
    let regex = |pattern: String| {
        let filter =
            json!([{ "key": "plan", "operator": "regex", "value": pattern, "type": "event" }]);
        format!(
            "/api/projects/{id}/events/?properties={}",
            form_urlencoded::byte_serialize(filter.to_string().as_bytes()).collect::<String>()
        )
    };
    let pro = setup
        .get(&regex(format!("^pro$|{}", "z".repeat(1018))))
        .await;
    assert_eq!(names(&pro), ["signed_up"]);
    let (status, body) = setup
        .call(
            Method::GET,
            &regex(format!("^pro$|{}", "z".repeat(1019))),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["type"], "validation_error");
    assert_eq!(
        body["detail"],
        "The regex for \"plan\" is 1025 bytes; it can be at most 1024."
    );
    // As PostHog's list: a pattern that doesn't compile, 4 KiB of patterns, and unparsable JSON, one shape.
    let refusal = |detail: &str| {
        (
            StatusCode::BAD_REQUEST,
            json!({ "type": "validation_error", "code": "invalid_input", "detail": detail, "attr": null }),
        )
    };
    assert_eq!(
        setup
            .call(Method::GET, &regex("^pro$|(".into()), None)
            .await,
        refusal("Invalid regular expression: '^pro$|('")
    );
    let pro = format!("^pro$|{}", "z".repeat(1018));
    let filters = |count: usize| {
        let filter = json!({ "key": "plan", "operator": "regex", "value": pro, "type": "event" });
        let group = json!({ "type": "OR", "values": vec![filter; count] });
        format!(
            "/api/projects/{id}/events/?properties={}",
            form_urlencoded::byte_serialize(group.to_string().as_bytes()).collect::<String>()
        )
    };
    assert_eq!(names(&setup.get(&filters(4)).await), ["signed_up"]);
    assert_eq!(
        setup.call(Method::GET, &filters(5), None).await,
        refusal(
            "The regex filters' patterns are 5120 bytes in all; one request can have at most 4096."
        )
    );
    assert_eq!(
        setup
            .call(
                Method::GET,
                &format!("/api/projects/{id}/events/?properties=invalid_json"),
                None
            )
            .await,
        refusal("Properties are unparsable!")
    );

    let first = setup
        .get(&format!("/api/projects/{id}/events/?limit=3"))
        .await;
    assert_eq!(names(&first), ["$pageview", "signed_up", "$identify"]);
    let next = first["next"].as_str().unwrap();
    let second = setup.get(next).await;
    assert_eq!(names(&second), ["$pageview"]);
    assert_eq!(second["results"][0]["distinct_id"], "anon-1");
    assert_eq!(second["next"], Value::Null);
}

#[tokio::test]
async fn persons_with_search_and_detail() {
    let setup = Setup::new().await;
    let (_, project) = setup
        .call(
            Method::POST,
            "/api/projects/",
            Some(json!({ "name": "Web" })),
        )
        .await;
    let id = project["id"].as_i64().unwrap();
    let project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
    setup
        .send(project_id, &[
            ("$identify", "user-1", json!({ "$anon_distinct_id": "anon-1", "$set": { "email": "ann@shop.example" } }), 0),
            ("$pageview", "user_2", json!({ "$set": { "name": "Bob" } }), 1),
        ])
        .await;

    let all = setup.get(&format!("/api/projects/{id}/persons/")).await;
    let people = all["results"].as_array().unwrap();
    assert_eq!(people.len(), 2);
    assert_eq!(people[0]["name"], "Bob");
    assert_eq!(people[1]["name"], "ann@shop.example");
    assert_eq!(people[1]["distinct_ids"], json!(["anon-1", "user-1"]));
    assert_eq!(people[1]["is_identified"], true);

    for (search, expected) in [
        ("shop.example", "ann@shop.example"),
        ("anon-1", "ann@shop.example"),
        ("user_2", "Bob"),
    ] {
        let found = setup
            .get(&format!("/api/projects/{id}/persons/?search={search}"))
            .await;
        let names: Vec<&str> = found["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [expected], "{search}");
    }
    // `_` is a wildcard in LIKE; escaped, it only matches itself.
    let underscore = setup
        .get(&format!("/api/projects/{id}/persons/?search=user_1"))
        .await;
    assert_eq!(underscore["results"], json!([]));

    let ann = people[1]["id"].as_str().unwrap();
    assert_eq!(
        setup
            .get(&format!("/api/projects/{id}/persons/{ann}/"))
            .await,
        people[1]
    );
    let missing = format!("/api/projects/{id}/persons/00000000-0000-0000-0000-000000000000/");
    assert_eq!(
        setup.call(Method::GET, &missing, None).await.0,
        StatusCode::NOT_FOUND
    );
}

/// Every page of `path` (`?` already in it) at `limit` a page, followed through `next` as returned, which
/// keeps every parameter but the cursor: the event ids.
async fn all_pages(setup: &Setup, path: &str, limit: usize) -> Vec<String> {
    let params = |path: &str| -> Vec<(String, String)> {
        let query = path.split_once('?').map_or("", |(_, query)| query);
        form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .filter(|(key, _)| key != "cursor")
            .collect()
    };
    let first = format!("{path}&limit={limit}");
    let mut ids = Vec::new();
    let mut next = Some(first.clone());
    while let Some(path) = next {
        assert_eq!(params(&path), params(&first), "{path}");
        let page = setup.get(&path).await;
        let results = page["results"].as_array().unwrap();
        assert!(results.len() <= limit);
        ids.extend(
            results
                .iter()
                .map(|event| event["id"].as_str().unwrap().to_owned()),
        );
        next = page["next"].as_str().map(str::to_owned);
    }
    ids
}

/// A person's events are read one distinct ID at a time and merged: the same rows and pages as the
/// project's list keeps for those IDs, whatever else the request filters by.
#[tokio::test]
async fn a_persons_events_across_their_distinct_ids() {
    let setup = Setup::new().await;
    let (_, project) = setup
        .call(
            Method::POST,
            "/api/projects/",
            Some(json!({ "name": "Web" })),
        )
        .await;
    let id = project["id"].as_i64().unwrap();
    let project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
    setup
        .send(project_id, &[
            ("$pageview", "anon-1", json!({}), 0),
            ("$pageview", "other", json!({}), 1),
            ("$pageview", "anon-2", json!({}), 2),
            ("$identify", "user-1", json!({ "$anon_distinct_id": "anon-1", "$set": { "email": "ann@shop.example" } }), 3),
            ("signed_up", "user-1", json!({ "plan": "pro" }), 4),
            // The same minute from three IDs: the uuid orders them, across the person's IDs too.
            ("$pageview", "anon-2", json!({ "plan": "free" }), 5),
            ("$pageview", "other", json!({}), 5),
            ("$pageview", "anon-1", json!({}), 5),
            ("$identify", "user-1", json!({ "$anon_distinct_id": "anon-2" }), 6),
            ("$pageview", "user-1", json!({}), 7),
            ("$pageview", "other", json!({}), 8),
        ])
        .await;
    let all = setup
        .get(&format!("/api/projects/{id}/events/?distinct_id=user-1"))
        .await;
    let person = all["results"][0]["person"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ann = ["user-1", "anon-1", "anon-2"];

    let encode = |value: Value| {
        form_urlencoded::byte_serialize(value.to_string().as_bytes()).collect::<String>()
    };
    for query in [
        String::new(),
        "event=%24pageview".to_owned(),
        "after=2026-01-01T00:02:00Z&before=2026-01-01T00:07:00Z".to_owned(),
        format!(
            "properties={}",
            encode(json!([{ "key": "plan", "operator": "is_set", "type": "event" }]))
        ),
        format!(
            "properties={}",
            encode(json!([{ "key": "email", "value": "ann@shop.example", "type": "person" }]))
        ),
    ] {
        let list = setup
            .get(&format!("/api/projects/{id}/events/?{query}&limit=500"))
            .await;
        let expected: Vec<String> = list["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| ann.contains(&event["distinct_id"].as_str().unwrap()))
            .map(|event| event["id"].as_str().unwrap().to_owned())
            .collect();
        assert!(!expected.is_empty(), "{query}");
        for limit in [1, 2, 100] {
            let path = format!("/api/projects/{id}/events/?person_id={person}&{query}");
            assert_eq!(
                all_pages(&setup, &path, limit).await,
                expected,
                "{query}, {limit} a page"
            );
        }
    }
    let user = setup
        .get(&format!(
            "/api/projects/{id}/events/?distinct_id=user-1&limit=500"
        ))
        .await;
    let user: Vec<String> = user["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["id"].as_str().unwrap().to_owned())
        .collect();
    let path = format!("/api/projects/{id}/events/?distinct_id=user-1");
    assert_eq!(all_pages(&setup, &path, 1).await, user);
    let nobody = setup
        .get(&format!(
            "/api/projects/{id}/events/?person_id={}",
            uuid::Uuid::now_v7()
        ))
        .await;
    assert_eq!(nobody, json!({ "results": [], "next": null }));
}

/// A person with `ids` distinct IDs, each with an event at an interleaved minute, in a project of its own:
/// the project's number, the person and the ids of the person's events, newest first.
async fn person_with_ids(setup: &Setup, ids: usize) -> (i64, String, Vec<String>) {
    let (_, project) = setup
        .call(
            Method::POST,
            "/api/projects/",
            Some(json!({ "name": format!("Web {ids}") })),
        )
        .await;
    let id = project["id"].as_i64().unwrap();
    let project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
    let anons: Vec<String> = (1..ids).map(|n| format!("anon-{n}")).collect();
    let mut events = Vec::new();
    for (n, anon) in anons.iter().enumerate() {
        events.push(("$pageview", anon.as_str(), json!({}), (n * 7 % ids) as i64));
        events.push(("$pageview", "other", json!({}), (n * 11 % ids) as i64));
    }
    for (n, anon) in anons.iter().enumerate() {
        let identify = json!({ "$anon_distinct_id": anon });
        events.push(("$identify", "big", identify, (ids + n) as i64));
    }
    setup.send(project_id, &events).await;
    let big = setup
        .get(&format!(
            "/api/projects/{id}/events/?distinct_id=big&limit=1"
        ))
        .await;
    let person = big["results"][0]["person"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let detail = setup
        .get(&format!("/api/projects/{id}/persons/{person}/"))
        .await;
    assert_eq!(detail["distinct_ids"].as_array().unwrap().len(), ids);
    let list = setup
        .get(&format!("/api/projects/{id}/events/?limit=500"))
        .await;
    let theirs: Vec<String> = list["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["distinct_id"] != "other")
        .map(|event| event["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(theirs.len(), 2 * (ids - 1));
    (id, person, theirs)
}

/// A person's distinct IDs are read 50 to a statement and merged: the same pages as the project's list.
#[tokio::test]
async fn a_person_with_many_distinct_ids() {
    let setup = Setup::new().await;
    for ids in [50, 51, 120] {
        let (id, person, expected) = person_with_ids(&setup, ids).await;
        let path = format!("/api/projects/{id}/events/?person_id={person}");
        for limit in [7, 40, 500] {
            assert_eq!(
                all_pages(&setup, &path, limit).await,
                expected,
                "{ids} ids, {limit} a page"
            );
        }
        let pageviews = format!("{path}&event=%24pageview");
        assert_eq!(all_pages(&setup, &pageviews, 13).await.len(), ids - 1);
    }
}
