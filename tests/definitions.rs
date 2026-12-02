//! Event and property definitions, kept as events are stored and filled once from older events,
//! with their API and the MCP server's `read_taxonomy`.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::models::{Backfill, Event, PropertyDefinition};
use oxtrail::persons;
use serde_json::{Value, json};
use tower::ServiceExt;

const T0: i64 = 1_767_225_600_000;
const HOUR: i64 = 3_600_000;

struct Setup {
    app: Router,
    db: toasty::Db,
    events: EventWriter,
    cookie: String,
    project: uuid::Uuid,
}

impl Setup {
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 1_000);
        let app = router(AppState::new(db.clone(), events.clone()));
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
            events,
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: uuid::Uuid::nil(),
        };
        let (_, project) = setup
            .call(
                Method::POST,
                "/api/projects/",
                Some(json!({ "name": "Shop" })),
            )
            .await;
        setup.project = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
        setup
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &self.cookie);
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

    fn event(&self, event: &str, properties: Value, received_at_ms: i64) -> NewEvent {
        let mut properties = properties.as_object().unwrap().clone();
        let person = persons::prepare(event, &mut properties);
        NewEvent {
            uuid: uuid::Uuid::now_v7(),
            project_id: self.project,
            event: event.to_owned(),
            distinct_id: "alice".to_owned(),
            timestamp_ms: received_at_ms,
            received_at_ms,
            properties: Value::Object(properties).to_string(),
            ip: None,
            person,
            exception: None,
        }
    }

    /// Writes `events` through the writer and waits until they're stored.
    async fn send(&self, events: Vec<NewEvent>) {
        let last = events.last().map(|event| event.uuid).unwrap();
        self.events.try_send_all(events).unwrap();
        let mut db = self.db.clone();
        while Event::filter_by_uuid(last)
            .first()
            .exec(&mut db)
            .await
            .unwrap()
            .is_none()
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    async fn taxonomy(&self, query: Value) -> Value {
        let (status, answer) = self
            .call(
                Method::POST,
                "/api/environments/1/mcp_tools/read_taxonomy/",
                Some(json!({ "args": { "query": query } })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }
}

fn names(list: &Value) -> Vec<&str> {
    list["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn events_define_names_properties_and_types_as_they_arrive() {
    let setup = Setup::new().await;
    setup
        .send(vec![
            setup.event(
                "$pageview",
                json!({ "$browser": "Chrome", "$set": { "email": "a@example.com" } }),
                T0,
            ),
            setup.event(
                "purchase",
                json!({ "price": 12, "product": "mug", "$feature/beta": true }),
                T0 + HOUR,
            ),
            setup.event(
                "purchase",
                json!({ "price": "twelve", "coupon": null }),
                T0 + 2 * HOUR,
            ),
        ])
        .await;

    let events = setup.get("/api/projects/1/event_definitions/").await;
    assert_eq!(names(&events), ["$pageview", "purchase"]);
    assert_eq!(events["count"], 2);
    let purchase = setup
        .get("/api/projects/1/event_definitions/by_name/?name=purchase")
        .await;
    assert_eq!(
        (&purchase["created_at"], &purchase["last_seen_at"]),
        (
            &json!("2026-01-01T01:00:00Z"),
            &json!("2026-01-01T02:00:00Z")
        )
    );
    assert_eq!(
        (
            &purchase["description"],
            &purchase["tags"],
            &purchase["verified"],
            &purchase["hidden"]
        ),
        (&Value::Null, &json!([]), &json!(false), &json!(false))
    );
    let (status, missing) = setup
        .call(
            Method::GET,
            "/api/projects/1/event_definitions/by_name?name=nope",
            None,
        )
        .await;
    assert_eq!(
        (status, &missing["detail"]),
        (
            StatusCode::NOT_FOUND,
            &json!("Event definition with name 'nope' not found")
        )
    );

    let properties = setup
        .get("/api/projects/1/property_definitions/?type=event")
        .await;
    assert_eq!(
        names(&properties),
        ["$browser", "$feature/beta", "coupon", "price", "product"]
    );
    let price = setup
        .get("/api/projects/1/property_definitions/?properties=price&type=event")
        .await;
    assert_eq!(names(&price), ["price"]);
    // The first value's type stays: "twelve" didn't make it a string.
    assert_eq!(
        (
            &price["results"][0]["property_type"],
            &price["results"][0]["is_numerical"]
        ),
        (&json!("Numeric"), &json!(true))
    );
    assert_eq!(price["results"][0]["type"], "event");
    let coupon = setup
        .get("/api/projects/1/property_definitions/?properties=coupon")
        .await;
    assert_eq!(coupon["results"][0]["property_type"], Value::Null);
    // Intake sets `$browser` and `$initial_browser` on the person too, as PostHog's does.
    let person = setup
        .get("/api/projects/1/property_definitions/?type=person")
        .await;
    assert_eq!(names(&person), ["$browser", "$initial_browser", "email"]);

    // Scoped to events: what purchases carry comes first; feature flags are on none.
    let scoped = setup
        .get("/api/projects/1/property_definitions/?type=event&event_names=%5B%22purchase%22%5D")
        .await;
    let seen: Vec<(&str, &Value)> = scoped["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["name"].as_str().unwrap(),
                &item["is_seen_on_filtered_events"],
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("coupon", &json!(true)),
            ("price", &json!(true)),
            ("product", &json!(true)),
            ("$browser", &json!(false)),
            ("$feature/beta", &json!(false)),
        ]
    );
    let only = setup
        .get("/api/projects/1/property_definitions/?event_names=%5B%22%24pageview%22%5D&filter_by_event_names=true")
        .await;
    assert_eq!(names(&only), ["$browser"]);
}

#[tokio::test]
async fn people_describe_definitions_and_define_events_ahead() {
    let setup = Setup::new().await;
    setup
        .send(vec![setup.event("purchase", json!({ "price": 12 }), T0)])
        .await;
    let purchase = setup
        .get("/api/projects/1/event_definitions/by_name/?name=purchase")
        .await;
    let path = format!(
        "/api/projects/1/event_definitions/{}/",
        purchase["id"].as_str().unwrap()
    );
    let (status, updated) = setup
        .call(
            Method::PATCH,
            &path,
            Some(json!({ "description": "An order was paid", "tags": ["checkout"], "verified": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        (
            &updated["description"],
            &updated["tags"],
            &updated["verified"]
        ),
        (
            &json!("An order was paid"),
            &json!(["checkout"]),
            &json!(true)
        )
    );
    assert_eq!(updated["verified_by"]["email"], "ann@example.com");
    assert_eq!(setup.get(&path).await["description"], "An order was paid");
    // Hiding unverifies, and hidden events can be left out.
    let (_, hidden) = setup
        .call(Method::PATCH, &path, Some(json!({ "hidden": true })))
        .await;
    assert_eq!(
        (&hidden["hidden"], &hidden["verified"]),
        (&json!(true), &json!(false))
    );
    let listed = setup
        .get("/api/projects/1/event_definitions/?exclude_hidden=true")
        .await;
    assert_eq!(listed["count"], 0);
    let (status, both) = setup
        .call(
            Method::PATCH,
            &path,
            Some(json!({ "hidden": true, "verified": true })),
        )
        .await;
    assert_eq!(
        (status, &both["detail"]),
        (
            StatusCode::BAD_REQUEST,
            &json!("An event cannot be both hidden and verified")
        )
    );
    let (status, _) = setup
        .call(Method::PATCH, &path, Some(json!({ "owner": 3 })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Defined before its first event, which then fills in when it was seen.
    let (status, created) = setup
        .call(
            Method::POST,
            "/api/projects/1/event_definitions",
            Some(json!({ "name": "refund", "description": "Money went back" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        (&created["created_at"], &created["last_seen_at"]),
        (&Value::Null, &Value::Null)
    );
    let (status, again) = setup
        .call(
            Method::POST,
            "/api/projects/1/event_definitions/",
            Some(json!({ "name": "refund" })),
        )
        .await;
    assert_eq!(
        (status, &again["detail"]),
        (
            StatusCode::BAD_REQUEST,
            &json!("Event definition with name 'refund' already exists")
        )
    );
    setup
        .send(vec![setup.event("refund", json!({}), T0 + HOUR)])
        .await;
    let refund = setup
        .get("/api/projects/1/event_definitions/by_name/?name=refund")
        .await;
    assert_eq!(
        (&refund["description"], &refund["last_seen_at"]),
        (&json!("Money went back"), &json!("2026-01-01T01:00:00Z"))
    );

    let price = setup
        .get("/api/projects/1/property_definitions/?properties=price")
        .await;
    let path = format!(
        "/api/projects/1/property_definitions/{}/",
        price["results"][0]["id"].as_str().unwrap()
    );
    let (status, price) = setup
        .call(
            Method::PATCH,
            &path,
            Some(json!({ "description": "Unit price", "property_type": "String" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{price}");
    assert_eq!(
        (
            &price["description"],
            &price["property_type"],
            &price["is_numerical"]
        ),
        (&json!("Unit price"), &json!("String"), &json!(false))
    );
    // A type people set isn't changed by later events.
    setup
        .send(vec![setup.event(
            "purchase",
            json!({ "price": 13 }),
            T0 + 5 * HOUR,
        )])
        .await;
    assert_eq!(setup.get(&path).await["property_type"], "String");
    let (status, _) = setup
        .call(
            Method::PATCH,
            &path,
            Some(json!({ "property_type": "Text" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn events_stored_before_definitions_fill_them_once() {
    let setup = Setup::new().await;
    let mut db = setup.db.clone();
    // As an older Oxtrail stored them: events, and no definitions.
    for (index, (event, properties)) in [
        (
            "signed_up",
            json!({ "plan": "pro", "$set": { "email": "a@example.com" } }),
        ),
        ("purchase", json!({ "price": 12 })),
        ("purchase", json!({ "price": 15 })),
    ]
    .into_iter()
    .enumerate()
    {
        toasty::create!(Event {
            uuid: uuid::Uuid::now_v7(),
            project_id: setup.project,
            event: event.to_owned(),
            distinct_id: "alice".to_owned(),
            timestamp_ms: T0 + index as i64 * HOUR,
            received_at_ms: T0 + index as i64 * HOUR,
            properties: properties.to_string(),
        })
        .exec(&mut db)
        .await
        .unwrap();
    }
    assert_eq!(
        setup.get("/api/projects/1/event_definitions/").await["count"],
        0
    );
    setup.events.fill_definitions().await.unwrap();
    let events = setup.get("/api/projects/1/event_definitions/").await;
    assert_eq!(names(&events), ["purchase", "signed_up"]);
    let purchase = setup
        .get("/api/projects/1/event_definitions/by_name/?name=purchase")
        .await;
    assert_eq!(
        (&purchase["created_at"], &purchase["last_seen_at"]),
        (
            &json!("2026-01-01T01:00:00Z"),
            &json!("2026-01-01T02:00:00Z")
        )
    );
    assert_eq!(
        names(
            &setup
                .get("/api/projects/1/property_definitions/?type=person")
                .await
        ),
        ["email"]
    );
    let fill = Backfill::filter_by_name("definitions")
        .first()
        .exec(&mut db)
        .await
        .unwrap()
        .unwrap();
    assert!(fill.done);

    // Done is done: a later fill reads nothing, and people's changes stay.
    let price = PropertyDefinition::all().exec(&mut db).await.unwrap();
    assert_eq!(price.len(), 3);
    setup.events.fill_definitions().await.unwrap();
    assert_eq!(
        PropertyDefinition::all().exec(&mut db).await.unwrap().len(),
        3
    );
}

#[tokio::test]
async fn the_fill_reads_events_a_step_at_a_time_and_resumes() {
    let setup = Setup::new().await;
    let mut db = setup.db.clone();
    let mut tx = db.transaction().await.unwrap();
    for index in 0..2_100_i64 {
        toasty::create!(Event {
            uuid: uuid::Uuid::now_v7(),
            project_id: setup.project,
            event: format!("event {}", index / 1_000),
            distinct_id: "alice".to_owned(),
            timestamp_ms: T0 + index,
            received_at_ms: T0 + index,
            properties: json!({ format!("key {}", index / 700): index }).to_string(),
        })
        .exec(&mut tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    // A previous run stopped after its first step.
    let first = Event::all()
        .exec(&mut db)
        .await
        .unwrap()
        .into_iter()
        .map(|event| event.uuid)
        .min()
        .unwrap();
    toasty::create!(Backfill {
        name: "definitions".to_owned(),
        after: Some(first),
        done: false
    })
    .exec(&mut db)
    .await
    .unwrap();
    setup.events.fill_definitions().await.unwrap();
    let events = setup
        .get("/api/projects/1/event_definitions/?ordering=name")
        .await;
    assert_eq!(names(&events), ["event 0", "event 1", "event 2"]);
    let event_0 = setup
        .get("/api/projects/1/event_definitions/by_name/?name=event%200")
        .await;
    // The first event was the one done before: the fill starts after it.
    assert_eq!(event_0["created_at"], "2026-01-01T00:00:00.001Z");
    let properties = setup.get("/api/projects/1/property_definitions/").await;
    assert_eq!(names(&properties), ["key 0", "key 1", "key 2"]);
}

#[tokio::test]
async fn read_taxonomy_answers_the_mcp_servers_data_schema_reads() {
    let setup = Setup::new().await;
    assert_eq!(
        setup.taxonomy(json!({ "kind": "events" })).await,
        json!({ "success": true, "content": "This project has no events yet." })
    );
    setup
        .send(vec![
            setup.event(
                "$pageview",
                json!({ "$browser": "Chrome", "$set": { "email": "a@example.com" } }),
                T0,
            ),
            setup.event(
                "purchase",
                json!({ "price": 12, "product": "mug" }),
                T0 + HOUR,
            ),
            setup.event(
                "purchase",
                json!({ "price": 12, "product": "cup" }),
                T0 + HOUR,
            ),
            setup.event("purchase", json!({ "price": 15 }), T0 + HOUR),
        ])
        .await;
    let text = |answer: Value| answer["content"].as_str().unwrap().to_owned();

    let events = text(setup.taxonomy(json!({ "kind": "events" })).await);
    assert!(events.contains("- $pageview\n- purchase"), "{events}");
    let first = text(
        setup
            .taxonomy(json!({ "kind": "events", "limit": 1 }))
            .await,
    );
    assert!(
        first.contains("(1 to 1 of 2)") && first.ends_with("More: read again with offset 1."),
        "{first}"
    );

    let properties = text(
        setup
            .taxonomy(json!({ "kind": "event_properties", "event_name": "purchase" }))
            .await,
    );
    assert!(
        properties.contains("- price: Numeric\n- product: String"),
        "{properties}"
    );
    let unknown = text(
        setup
            .taxonomy(json!({ "kind": "event_properties", "event_name": "refund" }))
            .await,
    );
    assert!(unknown.contains("no event named \"refund\""), "{unknown}");
    let person = text(
        setup
            .taxonomy(json!({ "kind": "entity_properties", "entity": "persons" }))
            .await,
    );
    assert!(person.contains("- email: String"), "{person}");

    let values = text(
        setup
            .taxonomy(json!({ "kind": "event_property_values", "event_name": "purchase", "property_name": "price" }))
            .await,
    );
    assert!(values.ends_with("- 12 (2)\n- 15 (1)"), "{values}");
    let emails = text(
        setup
            .taxonomy(json!({ "kind": "entity_property_values", "entity": "person", "property_name": "email" }))
            .await,
    );
    assert!(emails.ends_with("- a@example.com (1)"), "{emails}");

    // A group type is an entity too.
    setup
        .send(vec![setup.event(
            "$groupidentify",
            json!({ "$group_type": "company", "$group_key": "acme", "$group_set": { "plan": "pro" } }),
            T0 + 2 * HOUR,
        )])
        .await;
    let company = text(
        setup
            .taxonomy(json!({ "kind": "entity_properties", "entity": "company" }))
            .await,
    );
    assert!(company.contains("- plan: String"), "{company}");
    let plans = text(
        setup
            .taxonomy(json!({ "kind": "entity_property_values", "entity": "company", "property_name": "plan" }))
            .await,
    );
    assert!(plans.ends_with("- pro (1)"), "{plans}");

    for (query, detail) in [
        (
            json!({ "kind": "action_properties", "action_id": 1 }),
            "Oxtrail has no actions yet",
        ),
        (
            json!({ "kind": "entity_properties", "entity": "team" }),
            "There is no entity \"team\": use person, session or a group type (this project's group types are \"company\")",
        ),
        (
            json!({ "kind": "event_properties" }),
            "This read needs `event_name`.",
        ),
        (
            json!({ "kind": "nonsense" }),
            "There is no read of kind \"nonsense\"",
        ),
    ] {
        let answer = setup.taxonomy(query).await;
        assert_eq!(
            (&answer["success"], &answer["error_type"]),
            (&json!(false), &json!("validation"))
        );
        assert!(
            answer["content"].as_str().unwrap().starts_with(detail),
            "{answer}"
        );
    }
}

/// An event's values come from its own newest events, however many others arrived after them.
#[tokio::test]
async fn property_values_read_the_newest_events_of_the_name() {
    let setup = Setup::new().await;
    let rows: Vec<(&str, String)> = ["late", "broken", "late"]
        .iter()
        .map(|reason| ("refund", json!({ "reason": reason }).to_string()))
        .chain((0..20_001).map(|n| ("$pageview", json!({ "reason": n % 2 }).to_string())))
        .collect();
    for (at, chunk) in rows.chunks(500).enumerate() {
        let values: Vec<String> = (0..chunk.len())
            .map(|row| {
                let first = row * 4 + 2;
                format!(
                    "(?{first}, ?1, ?{}, 'alice', ?{}, ?{}, ?{})",
                    first + 1,
                    first + 2,
                    first + 2,
                    first + 3
                )
            })
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO events (uuid, project_id, event, distinct_id, timestamp_ms, received_at_ms, \
             properties) VALUES {}",
            values.join(", ")
        ))
        .bind(setup.project.as_bytes().to_vec());
        for (row, (event, properties)) in chunk.iter().enumerate() {
            statement = statement
                .bind(uuid::Uuid::now_v7().as_bytes().to_vec())
                .bind(event.to_string())
                .bind(T0 + (at * 500 + row) as i64)
                .bind(properties.clone());
        }
        statement.exec(&mut setup.db.clone()).await.unwrap();
    }
    let values = setup
        .taxonomy(json!({ "kind": "event_property_values", "event_name": "refund", "property_name": "reason" }))
        .await;
    assert!(
        values["content"]
            .as_str()
            .unwrap()
            .ends_with("\"refund\" events (with how many had each):\n- late (2)\n- broken (1)"),
        "{values}"
    );
}
