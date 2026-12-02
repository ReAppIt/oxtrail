//! Groups: the types and `$group_<index>` the writer assigns, `$groupidentify`, PostHog's groups API, and queries
//! that count groups instead of persons.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::persons;
use serde_json::{Value, json};
use toasty::stmt::{Type, Value as Sql};
use tower::ServiceExt;

/// `(event, distinct_id, properties, timestamp)`.
type Fixture<'a> = (&'a str, &'a str, Value, &'a str);

struct Setup {
    app: Router,
    db: toasty::Db,
    cookie: String,
    project: String,
    project_id: uuid::Uuid,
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
        };
        let (_, project) = setup
            .call(Method::POST, "/api/projects/", json!({ "name": "Shop" }))
            .await;
        setup.project = project["id"].to_string();
        setup.project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
        setup
    }

    /// Writes `events` through the writer, as intake does after parsing.
    async fn ingest(&self, events: &[Fixture<'_>]) {
        let (writer, task) = EventWriter::start(self.db.clone(), 1_000);
        let batch = events
            .iter()
            .map(|(event, distinct_id, properties, at)| {
                let mut properties = properties.as_object().unwrap().clone();
                let person = persons::prepare(event, &mut properties);
                let at = at.parse::<jiff::Timestamp>().unwrap().as_millisecond();
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: self.project_id,
                    event: (*event).to_owned(),
                    distinct_id: (*distinct_id).to_owned(),
                    timestamp_ms: at,
                    received_at_ms: at,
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

    /// Each stored event's name and properties, oldest first.
    async fn events(&self) -> Vec<(String, Value)> {
        let rows = toasty::sql::query(
            "SELECT CAST(event AS TEXT), CAST(properties AS TEXT) FROM events ORDER BY timestamp_ms",
        )
        .column_types([Type::String, Type::String])
        .exec(&mut self.db.clone())
        .await
        .unwrap();
        rows.into_iter()
            .map(|row| match row {
                Sql::Record(record) => match record.fields.as_slice() {
                    [Sql::String(event), Sql::String(properties)] => {
                        (event.clone(), serde_json::from_str(properties).unwrap())
                    }
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            })
            .collect()
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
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

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let path = format!("/api/projects/{}/{path}", self.project);
        self.call(Method::GET, &path, Value::Null).await
    }

    async fn send(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let path = format!("/api/projects/{}/{path}", self.project);
        self.call(method, &path, body).await
    }

    async fn query(&self, query: Value) -> Value {
        let (status, body) = self
            .send(Method::POST, "query/", json!({ "query": query }))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn types(&self) -> Vec<(i64, String)> {
        let (status, body) = self.get("groups_types/").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["group_type_index"].as_i64().unwrap(),
                    row["group_type"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }
}

#[tokio::test]
async fn types_take_indexes_as_events_first_name_them() {
    let setup = Setup::new().await;
    setup
        .ingest(&[
            (
                "$pageview",
                "u1",
                json!({ "$groups": { "organization": "acme", "company": 42 } }),
                "2026-11-24T08:00:00Z",
            ),
            // Personless: `$groups` stays, with no `$group_<index>` and no new type.
            (
                "$pageview",
                "u2",
                json!({ "$process_person_profile": false, "$groups": { "team": "t1" } }),
                "2026-11-24T08:30:00Z",
            ),
            // New types in one event take indexes in their names' order.
            (
                "$pageview",
                "u1",
                json!({ "$groups": { "a": "1", "b": "2", "organization": "acme", "c": "3", "d": "4" } }),
                "2026-11-24T09:00:00Z",
            ),
            (
                "$pageview",
                "u1",
                json!({ "$groups": { "d": "4", "company": "", "e": null } }),
                "2026-11-24T10:00:00Z",
            ),
        ])
        .await;
    let types = setup.types().await;
    let expected = ["company", "organization", "a", "b", "c"];
    assert_eq!(
        types,
        expected
            .iter()
            .enumerate()
            .map(|(index, name)| (index as i64, (*name).to_owned()))
            .collect::<Vec<_>>()
    );
    let (_, body) = setup.get("groups_types/").await;
    assert_eq!(
        body[0],
        json!({
            "group_type": "company",
            "group_type_index": 0,
            "name_singular": null,
            "name_plural": null,
            "detail_dashboard": null,
            "default_columns": null,
            "created_at": "2026-11-24T08:00:00Z",
        })
    );

    let events = setup.events().await;
    assert_eq!(events[0].1["$group_0"], "42");
    assert_eq!(events[0].1["$group_1"], "acme");
    assert!(events[1].1.get("$group_0").is_none(), "{}", events[1].1);
    assert_eq!(events[1].1["$groups"], json!({ "team": "t1" }));
    let third = &events[2].1;
    let groups: Vec<_> = (0..5)
        .map(|index| third[format!("$group_{index}")].clone())
        .collect();
    assert_eq!(
        groups,
        [
            Value::Null,
            json!("acme"),
            json!("1"),
            json!("2"),
            json!("3")
        ]
    );
    // The sixth type finds no index; an empty or null key sets nothing.
    let fourth = &events[3].1;
    assert!(
        (0..5).all(|index| fourth.get(format!("$group_{index}")).is_none()),
        "{fourth}"
    );
}

#[tokio::test]
async fn groupidentify_sets_the_groups_properties() {
    let setup = Setup::new().await;
    setup
        .ingest(&[
            (
                "$groupidentify",
                "u1",
                json!({ "$group_type": "company", "$group_key": "acme", "$group_set": { "name": "Acme", "plan": "free" } }),
                "2026-11-24T10:00:00Z",
            ),
            // Older, so the group's creation moves back; its set still applies.
            (
                "$groupidentify",
                "u1",
                json!({ "$group_type": "company", "$group_key": "acme", "$group_set": { "plan": "pro", "seats": 12 } }),
                "2026-11-24T09:00:00Z",
            ),
            // Dropped: a `$group_set` that isn't an object.
            (
                "$groupidentify",
                "u1",
                json!({ "$group_type": "company", "$group_key": "acme", "$group_set": "pro" }),
                "2026-11-24T11:00:00Z",
            ),
            // Stored, but without a key, or for a type no set created, there's no group.
            (
                "$groupidentify",
                "u1",
                json!({ "$group_type": "company", "$group_set": { "plan": "x" } }),
                "2026-11-24T12:00:00Z",
            ),
            (
                "$groupidentify",
                "u1",
                json!({ "$group_type": "team", "$group_key": "t1" }),
                "2026-11-24T13:00:00Z",
            ),
            // A key that is a number is stored as its text; a type known already needs no set.
            (
                "$groupidentify",
                "u2",
                json!({ "$group_type": "company", "$group_key": 7 }),
                "2026-11-25T10:00:00Z",
            ),
        ])
        .await;
    assert_eq!(setup.types().await, [(0, "company".to_owned())]);
    let events = setup.events().await;
    assert_eq!(
        events
            .iter()
            .map(|(event, _)| event.as_str())
            .collect::<Vec<_>>(),
        ["$groupidentify"; 5]
    );

    let (status, body) = setup
        .get("groups/find/?group_type_index=0&group_key=acme")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "group_type_index": 0,
            "group_key": "acme",
            "group_properties": { "name": "Acme", "plan": "pro", "seats": 12 },
            "created_at": "2026-11-24T09:00:00Z",
            "notebook": null,
        })
    );
    let (status, body) = setup
        .get("groups/find/?group_type_index=0&group_key=7")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["group_properties"], json!({}));
    let (status, _) = setup
        .get("groups/find/?group_type_index=1&group_key=t1")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The set's properties become group property definitions of the type.
    let (status, body) = setup
        .get("property_definitions/?type=group&group_type_index=0")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut defined: Vec<(String, Value, Value)> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            assert_eq!(row["type"], "group");
            (
                row["name"].as_str().unwrap().to_owned(),
                row["property_type"].clone(),
                row["group_type_index"].clone(),
            )
        })
        .collect();
    defined.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        defined,
        [
            ("name".to_owned(), json!("String"), json!(0)),
            ("plan".to_owned(), json!("String"), json!(0)),
            ("seats".to_owned(), json!("Numeric"), json!(0)),
        ]
    );
    let (status, body) = setup.get("property_definitions/?type=group").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = setup
        .get("property_definitions/?type=event&group_type_index=0")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (_, body) = setup.get("property_definitions/?type=event").await;
    assert!(
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["name"] != "seats"),
        "{body}"
    );
}

#[tokio::test]
async fn the_api_lists_creates_and_changes_groups() {
    let setup = Setup::new().await;
    let (status, _) = setup
        .call(
            Method::GET,
            &format!("/api/projects/{}/groups_types/", setup.project),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let anonymous = router(AppState::new(
        setup.db.clone(),
        EventWriter::start(setup.db.clone(), 10).0,
    ));
    let request = Request::get(format!("/api/projects/{}/groups_types/", setup.project))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        anonymous.oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    setup
        .ingest(&[(
            "$groupidentify",
            "u1",
            json!({ "$group_type": "company", "$group_key": "acme", "$group_set": { "name": "Acme Inc" } }),
            "2026-11-24T10:00:00Z",
        )])
        .await;
    let (status, body) = setup
        .send(
            Method::POST,
            "groups/",
            json!({ "group_type_index": 0, "group_key": "globex", "group_properties": { "name": "Globex", "plan": "pro" } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["group_properties"]["plan"], "pro");
    let (status, body) = setup
        .send(
            Method::POST,
            "groups/",
            json!({ "group_type_index": 0, "group_key": "globex" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "A group with this key already exists");
    for index in 0..100 {
        let (status, body) = setup
            .send(
                Method::POST,
                "groups/",
                json!({ "group_type_index": 0, "group_key": format!("bulk-{index:03}") }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    // Newest first, 100 a page; the cursor picks up where the page ended.
    let (status, body) = setup.get("groups/?group_type_index=0").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page: Vec<&str> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["group_key"].as_str().unwrap())
        .collect();
    assert_eq!(page.len(), 100);
    assert_eq!(body["previous"], Value::Null);
    let next = body["next"].as_str().unwrap();
    assert!(
        next.starts_with(&format!("/api/projects/{}/groups/?", setup.project)),
        "{next}"
    );
    let (status, body) = setup.call(Method::GET, next, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rest: Vec<&str> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["group_key"].as_str().unwrap())
        .collect();
    assert_eq!(rest.len(), 2, "{body}");
    assert_eq!(rest.last(), Some(&"acme"));
    assert_eq!(body["next"], Value::Null);
    let mut all: Vec<&str> = page.iter().chain(rest.iter()).copied().collect();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), 102);

    let keys = |body: &Value| -> Vec<String> {
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["group_key"].as_str().unwrap().to_owned())
            .collect()
    };
    let (_, body) = setup
        .get("groups/?group_type_index=0&search=acme%20inc")
        .await;
    assert_eq!(keys(&body), ["acme"]);
    let (_, body) = setup.get("groups/?group_type_index=0&search=GLOBEX").await;
    assert_eq!(keys(&body), ["globex"]);
    let (_, body) = setup
        .get("groups/?group_type_index=0&group_key=lk-09")
        .await;
    assert_eq!(keys(&body).len(), 10);
    let (status, body) = setup.get("groups/").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["attr"], "group_type_index");

    let (status, body) = setup
        .send(
            Method::POST,
            "groups/update_property/?group_type_index=0&group_key=acme",
            json!({ "key": "plan", "value": "enterprise" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["group_properties"],
        json!({ "name": "Acme Inc", "plan": "enterprise" })
    );
    let (status, body) = setup
        .send(
            Method::POST,
            "groups/update_property/?group_type_index=0&group_key=acme",
            json!({ "key": "" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["attr"], "key");
    let (status, body) = setup
        .send(
            Method::POST,
            "groups/delete_property/?group_type_index=0&group_key=acme",
            json!({ "$unset": "name" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["group_properties"], json!({ "plan": "enterprise" }));
    let (status, body) = setup
        .send(
            Method::POST,
            "groups/delete_property/?group_type_index=0&group_key=acme",
            json!({ "$unset": "name" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"],
        "Property 'name' does not exist on this group."
    );
    let (status, _) = setup
        .send(
            Method::POST,
            "groups/update_property/?group_type_index=0&group_key=nobody",
            json!({ "key": "plan", "value": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = setup
        .get("groups/property_values/?group_type_index=0&key=plan")
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "results": [{ "name": "enterprise", "count": 1 }, { "name": "pro", "count": 1 }],
            "refreshing": false,
        })
    );

    let (status, body) = setup
        .send(
            Method::PATCH,
            "groups_types/update_metadata/",
            json!([{ "group_type_index": 0, "name_singular": "Company", "name_plural": "Companies" }]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body[0]["name_plural"], "Companies");
    let (status, _) = setup
        .send(Method::DELETE, "groups_types/3/", Value::Null)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = setup
        .send(Method::DELETE, "groups_types/0/", Value::Null)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(setup.types().await.is_empty());
}

/// Acme (pro) and Beta (free) companies; u4's pageview names none.
fn companies() -> Vec<Fixture<'static>> {
    let acme = || json!({ "$groups": { "company": "acme" } });
    vec![
        (
            "$groupidentify",
            "u1",
            json!({ "$group_type": "company", "$group_key": "acme", "$group_set": { "plan": "pro" } }),
            "2026-11-24T08:00:00Z",
        ),
        (
            "$groupidentify",
            "u3",
            json!({ "$group_type": "company", "$group_key": "beta", "$group_set": { "plan": "free" } }),
            "2026-11-24T08:00:00Z",
        ),
        ("$pageview", "u1", acme(), "2026-11-24T10:00:00Z"),
        ("signed_up", "u1", acme(), "2026-11-24T10:30:00Z"),
        ("$pageview", "u2", acme(), "2026-11-24T11:00:00Z"),
        (
            "$pageview",
            "u3",
            json!({ "$groups": { "company": "beta" } }),
            "2026-11-25T10:00:00Z",
        ),
        ("$pageview", "u4", json!({}), "2026-11-25T11:00:00Z"),
        ("$pageview", "u2", acme(), "2026-11-26T09:00:00Z"),
    ]
}

fn trends(series: Value, extra: Value) -> Value {
    let mut query = json!({
        "kind": "TrendsQuery",
        "series": series,
        "dateRange": { "date_from": "2026-11-24", "date_to": "2026-11-26" },
    });
    query
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    query
}

#[tokio::test]
async fn trends_count_groups_and_read_their_properties() {
    let setup = Setup::new().await;
    setup.ingest(&companies()).await;
    let pageviews = |math: &str, extra: Value| {
        let mut series = json!({ "kind": "EventsNode", "event": "$pageview", "math": math });
        series
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!([series])
    };
    let total = setup
        .query(trends(pageviews("total", json!({})), json!({})))
        .await;
    assert_eq!(total["results"][0]["data"], json!([2, 2, 1]));
    for math in ["unique_group", "dau"] {
        let body = setup
            .query(trends(
                pageviews(math, json!({ "math_group_type_index": 0 })),
                json!({}),
            ))
            .await;
        assert_eq!(body["results"][0]["data"], json!([1, 1, 1]), "{math}");
    }
    let (status, body) = setup
        .send(
            Method::POST,
            "query/",
            json!({ "query": trends(pageviews("unique_group", json!({})), json!({})) }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let pro = json!([{ "type": "group", "key": "plan", "value": ["pro"], "operator": "exact", "group_type_index": 0 }]);
    let body = setup
        .query(trends(
            pageviews("total", json!({})),
            json!({ "properties": pro.clone() }),
        ))
        .await;
    assert_eq!(body["results"][0]["data"], json!([2, 0, 1]));

    let body = setup
        .query(trends(
            pageviews("total", json!({})),
            json!({ "breakdownFilter": { "breakdown_type": "group", "breakdown": "plan", "breakdown_group_type_index": 0 } }),
        ))
        .await;
    let mut rows: Vec<(String, Value)> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["breakdown_value"].as_str().unwrap().to_owned(),
                row["data"].clone(),
            )
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        rows,
        [
            ("$$_posthog_breakdown_null_$$".to_owned(), json!([0, 1, 0])),
            ("free".to_owned(), json!([0, 1, 0])),
            ("pro".to_owned(), json!([2, 0, 1])),
        ]
    );

    // The events list takes the same filters, as a group's page lists its events.
    for filter in [
        json!([{ "type": "event", "key": "$group_0", "value": "acme", "operator": "exact" }]),
        pro,
    ] {
        let query: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("properties", &filter.to_string())
            .finish();
        let (status, body) = setup.get(&format!("events/?{query}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let found: Vec<(&str, &str)> = body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["event"].as_str().unwrap(),
                    row["distinct_id"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("$pageview", "u2"),
                ("$pageview", "u2"),
                ("signed_up", "u1"),
                ("$pageview", "u1")
            ],
            "{filter}"
        );
    }
    let (status, _) = setup.get("events/?properties=nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn funnels_and_retention_aggregate_by_group() {
    let setup = Setup::new().await;
    setup.ingest(&companies()).await;
    let funnel = |extra: Value| {
        let mut query = json!({
            "kind": "FunnelsQuery",
            "series": [
                { "kind": "EventsNode", "event": "$pageview" },
                { "kind": "EventsNode", "event": "signed_up" }
            ],
            "dateRange": { "date_from": "2026-11-24", "date_to": "2026-11-26" },
        });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        query
    };
    let counts = |body: &Value| -> Vec<i64> {
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["count"].as_i64().unwrap_or_else(|| panic!("{body}")))
            .collect()
    };
    assert_eq!(counts(&setup.query(funnel(json!({}))).await), [4, 1]);
    assert_eq!(
        counts(
            &setup
                .query(funnel(json!({ "aggregation_group_type_index": 0 })))
                .await
        ),
        [2, 1]
    );

    let retention = |extra: Value| {
        let mut query = json!({
            "kind": "RetentionQuery",
            "dateRange": { "date_from": "2026-11-24", "date_to": "2026-11-26" },
            "retentionFilter": {
                "targetEntity": { "id": "$pageview", "type": "events" },
                "returningEntity": { "id": "$pageview", "type": "events" },
                "retentionType": "retention_recurring",
                "totalIntervals": 3,
                "period": "Day"
            }
        });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        query
    };
    let grid = |body: &Value| -> Vec<Vec<i64>> {
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                row["values"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value["count"].as_f64().unwrap() as i64)
                    .collect()
            })
            .collect()
    };
    assert_eq!(
        grid(&setup.query(retention(json!({}))).await),
        [vec![2, 0, 1], vec![2, 0, 0], vec![1, 0, 0]]
    );
    assert_eq!(
        grid(
            &setup
                .query(retention(json!({ "aggregation_group_type_index": 0 })))
                .await
        ),
        [vec![1, 0, 1], vec![1, 0, 0], vec![1, 0, 0]]
    );

    // Breakdowns by a group property: the funnel's first step decides, retention's cohort rows split.
    let plan = json!({ "breakdownFilter": { "breakdown_type": "group", "breakdown": "plan", "breakdown_group_type_index": 0 } });
    let body = setup.query(funnel(plan.clone())).await;
    let split: Vec<(Value, Vec<i64>)> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|steps| {
            (
                steps[0]["breakdown_value"].clone(),
                counts(&json!({ "results": steps })),
            )
        })
        .collect();
    assert_eq!(
        split,
        [
            (json!(["pro"]), vec![2, 1]),
            (json!([""]), vec![1, 0]),
            (json!(["free"]), vec![1, 0]),
        ]
    );
    let mut query = retention(json!({ "aggregation_group_type_index": 0 }));
    query["breakdownFilter"] = plan["breakdownFilter"].clone();
    let body = setup.query(query).await;
    let rows: Vec<(Value, Value, Vec<i64>)> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["breakdown_value"].clone(),
                row["date"].clone(),
                row["values"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value["count"].as_f64().unwrap() as i64)
                    .collect(),
            )
        })
        .collect();
    assert!(
        rows.contains(&(json!("pro"), json!("2026-11-24T00:00:00Z"), vec![1, 0, 1])),
        "{rows:?}"
    );
    assert!(
        rows.contains(&(json!("free"), json!("2026-11-25T00:00:00Z"), vec![1, 0, 0])),
        "{rows:?}"
    );
}
