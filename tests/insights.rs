//! `FunnelsQuery` and `RetentionQuery` on real events, checked against PostHog's worked examples.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::persons;
use serde_json::{Value, json};
use tower::ServiceExt;

/// (event, distinct_id, properties, ISO time)
type Fixture<'a> = (&'a str, &'a str, Value, &'a str);

struct Setup {
    app: Router,
    db: toasty::Db,
    cookie: String,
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
        Self {
            app,
            db,
            cookie: cookie.split(';').next().unwrap().to_owned(),
        }
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, path, Some(body)).await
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

    /// A new project holding `events`; returns its id.
    async fn project(&self, events: &[Fixture<'_>]) -> String {
        let (_, project) = self.post("/api/projects/", json!({ "name": "Shop" })).await;
        let id = project["id"].to_string();
        let project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
        let (writer, task) = EventWriter::start(self.db.clone(), 1_000);
        let batch = events
            .iter()
            .map(|(event, distinct_id, properties, at)| {
                let mut properties = properties.as_object().unwrap().clone();
                let person = persons::prepare(event, &mut properties);
                let exception = oxtrail::errors::prepare(event, &mut properties);
                let at = at.parse::<jiff::Timestamp>().unwrap().as_millisecond();
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id,
                    event: (*event).to_owned(),
                    distinct_id: (*distinct_id).to_owned(),
                    timestamp_ms: at,
                    received_at_ms: at,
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
        id
    }

    async fn query(&self, project: &str, query: Value) -> Value {
        let (status, body) = self
            .post(
                &format!("/api/projects/{project}/query/"),
                json!({ "query": query }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn signup_funnel(extra: Value) -> Value {
    let mut query = json!({
        "kind": "FunnelsQuery",
        "series": [
            { "kind": "EventsNode", "event": "$pageview", "name": "$pageview" },
            { "kind": "EventsNode", "event": "signup_started", "custom_name": "Started signup" },
            { "kind": "EventsNode", "event": "signed_up" }
        ],
        "dateRange": { "date_from": "2026-11-24", "date_to": "2026-11-30" },
        "funnelsFilter": { "funnelWindowInterval": 1, "funnelWindowIntervalUnit": "day" },
    });
    for (key, value) in extra.as_object().unwrap() {
        if key == "funnelsFilter" {
            query["funnelsFilter"]
                .as_object_mut()
                .unwrap()
                .extend(value.as_object().unwrap().clone());
        } else {
            query[key] = value.clone();
        }
    }
    query
}

/// PostHog's worked example: A converts, B signs up too late, C only visits, D converts.
fn signups() -> Vec<Fixture<'static>> {
    vec![
        (
            "$pageview",
            "a",
            json!({ "$browser": "Chrome" }),
            "2026-11-24T10:00:00Z",
        ),
        ("signup_started", "a", json!({}), "2026-11-24T10:05:00Z"),
        ("signed_up", "a", json!({}), "2026-11-24T10:20:00Z"),
        (
            "$pageview",
            "b",
            json!({ "$browser": "Chrome" }),
            "2026-11-25T09:00:00Z",
        ),
        ("signup_started", "b", json!({}), "2026-11-25T09:10:00Z"),
        ("signed_up", "b", json!({}), "2026-11-27T09:00:00Z"),
        (
            "$pageview",
            "c",
            json!({ "$browser": "Safari" }),
            "2026-11-26T12:00:00Z",
        ),
        ("$pageview", "d", json!({}), "2026-11-28T08:00:00Z"),
        ("signup_started", "d", json!({}), "2026-11-28T08:30:00Z"),
        ("signed_up", "d", json!({}), "2026-11-28T09:00:00Z"),
    ]
}

fn counts(steps: &Value) -> Vec<i64> {
    steps
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["count"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn a_funnel_counts_and_times_steps_like_posthog() {
    let setup = Setup::new().await;
    let project = setup.project(&signups()).await;
    let body = setup.query(&project, signup_funnel(json!({}))).await;
    let steps = &body["results"];
    assert_eq!(counts(steps), [4, 3, 2]);
    assert_eq!(
        steps[1],
        json!({ "name": "signup_started", "custom_name": "Started signup", "order": 1, "people": [],
            "count": 3, "average_conversion_time": 900.0, "median_conversion_time": 600.0 })
    );
    assert_eq!(steps[0]["average_conversion_time"], Value::Null);
    assert_eq!(steps[2]["average_conversion_time"], json!(1350.0));
    assert_eq!(body["total_median_conversion_time"], json!(2400.0));
    assert_eq!(body["error"], Value::Null);
    assert!(body.get("hasMore").is_none());

    // Breakdowns answer a list per value, best converting first; the rest fold into ["Other"].
    let broken = setup
        .query(
            &project,
            signup_funnel(json!({ "breakdownFilter": { "breakdown": "$browser", "breakdown_type": "event" } })),
        )
        .await;
    let groups = broken["results"].as_array().unwrap();
    let values: Vec<&Value> = groups
        .iter()
        .map(|steps| &steps[0]["breakdown_value"])
        .collect();
    assert_eq!(
        values,
        [&json!(["Chrome"]), &json!([""]), &json!(["Safari"])]
    );
    assert_eq!(counts(&groups[0]), [2, 2, 1]);
    let folded = setup
        .query(
            &project,
            signup_funnel(
                json!({ "breakdownFilter": { "breakdown": "$browser", "breakdown_limit": 1 } }),
            ),
        )
        .await;
    let groups = folded["results"].as_array().unwrap();
    assert_eq!(groups[1][0]["breakdown_value"], json!(["Other"]));
    assert_eq!(counts(&groups[1]), [2, 1, 1]);

    let histogram = setup
        .query(
            &project,
            signup_funnel(json!({ "funnelsFilter": { "funnelVizType": "time_to_convert" } })),
        )
        .await;
    assert_eq!(
        histogram["results"]["median_conversion_time"],
        json!(2400.0)
    );
    assert_eq!(histogram["results"]["bins"][0], json!([1200, 1]));
}

#[tokio::test]
async fn exclusions_strict_and_unordered_funnels() {
    let setup = Setup::new().await;
    let mut events = signups();
    // D cancels between its visit and its signup, so D leaves the funnel altogether.
    events.push(("cancelled", "d", json!({}), "2026-11-28T08:10:00Z"));
    // E wanders off between steps: fine in order, broken when strict (as is D, by cancelling).
    events.push(("$pageview", "e", json!({}), "2026-11-29T10:00:00Z"));
    events.push(("help_opened", "e", json!({}), "2026-11-29T10:01:00Z"));
    events.push(("signup_started", "e", json!({}), "2026-11-29T10:02:00Z"));
    // F does the steps backwards: only unordered counts all three.
    events.push(("signed_up", "f", json!({}), "2026-11-29T11:00:00Z"));
    events.push(("signup_started", "f", json!({}), "2026-11-29T11:01:00Z"));
    events.push(("$pageview", "f", json!({}), "2026-11-29T11:02:00Z"));
    let project = setup.project(&events).await;

    let excluded = setup
        .query(
            &project,
            signup_funnel(json!({ "funnelsFilter": { "exclusions": [
                { "kind": "EventsNode", "event": "cancelled", "funnelFromStep": 0, "funnelToStep": 1 }
            ] } })),
        )
        .await;
    assert_eq!(counts(&excluded["results"]), [5, 3, 1]);

    let ordered = setup.query(&project, signup_funnel(json!({}))).await;
    assert_eq!(counts(&ordered["results"]), [6, 4, 2]);

    let strict = setup
        .query(
            &project,
            signup_funnel(json!({ "funnelsFilter": { "funnelOrderType": "strict" } })),
        )
        .await;
    assert_eq!(counts(&strict["results"]), [6, 2, 1]);

    let unordered = setup
        .query(
            &project,
            signup_funnel(json!({ "funnelsFilter": { "funnelOrderType": "unordered" } })),
        )
        .await;
    let steps = &unordered["results"];
    assert_eq!(counts(steps), [6, 5, 3]);
    assert_eq!(steps[2]["name"], "Completed 3 steps");

    let (status, body) = setup
        .post(
            &format!("/api/projects/{project}/query/"),
            json!({ "query": { "kind": "FunnelsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("at least two steps")
    );
}

fn retention(kind: &str) -> Value {
    json!({
        "kind": "RetentionQuery",
        "dateRange": { "date_from": "2026-11-28", "date_to": "2026-11-30" },
        "retentionFilter": {
            "targetEntity": { "id": "signed_up", "type": "events" },
            "returningEntity": { "id": "$pageview", "type": "events" },
            "retentionType": kind,
            "totalIntervals": 3,
            "period": "Day"
        }
    })
}

fn grid(body: &Value) -> Vec<Vec<f64>> {
    body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            row["values"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value["count"].as_f64().unwrap())
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn retention_cohorts_like_posthog() {
    let setup = Setup::new().await;
    let project = setup
        .project(&[
            ("signed_up", "p1", json!({}), "2026-11-28T09:00:00Z"),
            ("$pageview", "p1", json!({}), "2026-11-29T09:00:00Z"),
            ("$pageview", "p1", json!({}), "2026-11-30T09:00:00Z"),
            ("signed_up", "p2", json!({}), "2026-11-28T10:00:00Z"),
            ("$pageview", "p2", json!({}), "2026-11-28T11:00:00Z"),
            ("$pageview", "p2", json!({}), "2026-11-30T10:00:00Z"),
            ("signed_up", "p3", json!({}), "2026-11-29T10:00:00Z"),
            ("$pageview", "p3", json!({}), "2026-11-30T11:00:00Z"),
            ("signed_up", "p4", json!({}), "2026-11-20T10:00:00Z"),
            ("signed_up", "p4", json!({}), "2026-11-29T12:00:00Z"),
            ("signed_up", "p5", json!({}), "2026-11-30T12:00:00Z"),
        ])
        .await;

    let first = setup
        .query(&project, retention("retention_first_time"))
        .await;
    assert_eq!(
        grid(&first),
        [
            vec![2.0, 1.0, 2.0],
            vec![1.0, 1.0, 0.0],
            vec![1.0, 0.0, 0.0]
        ]
    );
    let row = &first["results"][0];
    assert_eq!(row["date"], "2026-11-28T00:00:00Z");
    assert_eq!(row["label"], "Day 0");
    assert_eq!(row["breakdown_value"], Value::Null);
    assert_eq!(
        row["values"][2],
        json!({ "aggregation_value": null, "count": 2.0, "label": "Day 2" })
    );
    assert_eq!(
        first["resolved_date_range"]["date_to"], "2026-12-01T00:00:00Z",
        "the end is exclusive"
    );

    // Recurring: P4 signed up again on the 29th, so it joins that cohort.
    let recurring = setup
        .query(&project, retention("retention_recurring"))
        .await;
    assert_eq!(grid(&recurring)[1], [2.0, 1.0, 0.0]);

    let mut cumulative = retention("retention_first_time");
    cumulative["retentionFilter"]["cumulative"] = json!(true);
    let body = setup.query(&project, cumulative).await;
    assert_eq!(grid(&body)[0], [2.0, 2.0, 2.0]);
}

fn page(path: &str, browser: Option<&str>) -> Value {
    let mut properties = json!({ "$pathname": path });
    if let Some(browser) = browser {
        properties["$browser"] = json!(browser);
    }
    properties
}

/// Funnels and retention read each event name once: two steps or entities on `$pageview` with their own
/// filters, exclusions and breakdowns answer as when every event of the range was read.
#[tokio::test]
async fn steps_and_entities_on_one_event() {
    let setup = Setup::new().await;
    let project = setup
        .project(&[
            // A converts; B cancels between the product and the cart; C views the cart first.
            (
                "$pageview",
                "a",
                page("/product", Some("Chrome")),
                "2026-11-24T10:00:00Z",
            ),
            (
                "$pageview",
                "a",
                page("/cart", Some("Chrome")),
                "2026-11-24T10:05:00Z",
            ),
            ("order_completed", "a", json!({}), "2026-11-24T10:10:00Z"),
            (
                "$pageview",
                "b",
                page("/product", Some("Safari")),
                "2026-11-25T10:00:00Z",
            ),
            (
                "$pageview",
                "b",
                page("/cart", Some("Safari")),
                "2026-11-25T10:05:00Z",
            ),
            ("cancelled", "b", json!({}), "2026-11-25T10:06:00Z"),
            ("order_completed", "b", json!({}), "2026-11-25T10:10:00Z"),
            (
                "$pageview",
                "c",
                page("/cart", Some("Chrome")),
                "2026-11-26T10:00:00Z",
            ),
            (
                "$pageview",
                "c",
                page("/product", Some("Chrome")),
                "2026-11-26T10:05:00Z",
            ),
            (
                "$pageview",
                "d",
                page("/product", None),
                "2026-11-27T10:00:00Z",
            ),
            (
                "$pageview",
                "d",
                page("/product", None),
                "2026-11-27T10:01:00Z",
            ),
            (
                "$pageview",
                "d",
                page("/cart", None),
                "2026-11-27T10:02:00Z",
            ),
        ])
        .await;
    let step = |path: &str| {
        json!({ "kind": "EventsNode", "event": "$pageview", "properties": [
            { "key": "$pathname", "value": path, "operator": "exact", "type": "event" }
        ] })
    };
    let funnel = |series: Value, extra: Value| {
        let mut query = json!({
            "kind": "FunnelsQuery",
            "series": series,
            "dateRange": { "date_from": "2026-11-24", "date_to": "2026-11-30" },
        });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        query
    };
    let steps = json!([step("/product"), step("/cart"), { "kind": "EventsNode", "event": "order_completed" }]);
    let plain = setup
        .query(&project, funnel(steps.clone(), json!({})))
        .await;
    assert_eq!(counts(&plain["results"]), [4, 3, 2]);
    // A step without an event reads every event of the range, and agrees.
    let anything = json!([step("/product"), { "kind": "EventsNode", "properties": [
        { "key": "$pathname", "value": "/cart", "operator": "exact", "type": "event" }
    ] }, { "kind": "EventsNode", "event": "order_completed" }]);
    let without = setup.query(&project, funnel(anything, json!({}))).await;
    assert_eq!(counts(&without["results"]), [4, 3, 2]);

    let cancelled = json!({ "funnelsFilter": { "exclusions": [
        { "kind": "EventsNode", "event": "cancelled", "funnelFromStep": 1, "funnelToStep": 2 }
    ] } });
    let excluded = setup
        .query(&project, funnel(steps.clone(), cancelled.clone()))
        .await;
    assert_eq!(counts(&excluded["results"]), [3, 2, 1]);
    let mut broken = cancelled;
    broken["breakdownFilter"] = json!({ "breakdown": "$browser", "breakdown_type": "event" });
    let groups = setup.query(&project, funnel(steps, broken)).await;
    let groups: Vec<(Value, Vec<i64>)> = groups["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|steps| (steps[0]["breakdown_value"].clone(), counts(steps)))
        .collect();
    assert_eq!(
        groups,
        [
            (json!(["Chrome"]), vec![2, 1, 1]),
            (json!([""]), vec![1, 1, 0])
        ]
    );

    let project = setup
        .project(&[
            (
                "$pageview",
                "p1",
                page("/product", Some("Chrome")),
                "2026-11-28T09:00:00Z",
            ),
            (
                "$pageview",
                "p1",
                page("/cart", Some("Chrome")),
                "2026-11-29T09:00:00Z",
            ),
            (
                "$pageview",
                "p1",
                page("/product", Some("Chrome")),
                "2026-11-30T09:00:00Z",
            ),
            (
                "$pageview",
                "p2",
                page("/cart", Some("Safari")),
                "2026-11-28T10:00:00Z",
            ),
            (
                "$pageview",
                "p2",
                page("/cart", Some("Safari")),
                "2026-11-30T10:00:00Z",
            ),
            (
                "$pageview",
                "p3",
                page("/product", Some("Safari")),
                "2026-11-29T10:00:00Z",
            ),
            ("signed_up", "p4", json!({}), "2026-11-28T11:00:00Z"),
            (
                "$pageview",
                "p4",
                page("/product", None),
                "2026-11-29T11:00:00Z",
            ),
        ])
        .await;
    let entities = |target: Value, returning: Value, kind: &str| {
        let mut query = retention(kind);
        query["retentionFilter"]["targetEntity"] = target;
        query["retentionFilter"]["returningEntity"] = returning;
        query
    };
    let pageview = json!({ "id": "$pageview", "type": "events" });
    let on = |path: &str| {
        json!({ "id": "$pageview", "type": "events", "properties": [
            { "key": "$pathname", "value": path, "operator": "exact", "type": "event" }
        ] })
    };
    let same = setup
        .query(
            &project,
            entities(pageview.clone(), pageview.clone(), "retention_recurring"),
        )
        .await;
    assert_eq!(
        grid(&same),
        [
            vec![2.0, 1.0, 2.0],
            vec![3.0, 1.0, 0.0],
            vec![2.0, 0.0, 0.0]
        ]
    );
    let first = setup
        .query(
            &project,
            entities(pageview.clone(), pageview.clone(), "retention_first_time"),
        )
        .await;
    assert_eq!(
        grid(&first),
        [
            vec![2.0, 1.0, 2.0],
            vec![2.0, 0.0, 0.0],
            vec![0.0, 0.0, 0.0]
        ]
    );
    let product_then_cart = setup
        .query(
            &project,
            entities(on("/product"), on("/cart"), "retention_recurring"),
        )
        .await;
    assert_eq!(
        grid(&product_then_cart),
        [
            vec![1.0, 1.0, 0.0],
            vec![2.0, 0.0, 0.0],
            vec![1.0, 0.0, 0.0]
        ]
    );
    let breakdown = json!({ "breakdown": "$browser", "breakdown_type": "event" });
    let mut by_browser = entities(pageview.clone(), pageview.clone(), "retention_recurring");
    by_browser["breakdownFilter"] = breakdown.clone();
    let body = setup.query(&project, by_browser).await;
    let values: Vec<&Value> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| &row["breakdown_value"])
        .step_by(3)
        .collect();
    assert_eq!(values, [&json!("Chrome"), &json!("Safari"), &json!("")]);
    assert_eq!(
        grid(&body),
        [
            vec![1.0, 1.0, 1.0],
            vec![1.0, 1.0, 0.0],
            vec![1.0, 0.0, 0.0],
            vec![1.0, 0.0, 1.0],
            vec![1.0, 0.0, 0.0],
            vec![1.0, 0.0, 0.0],
            vec![0.0, 0.0, 0.0],
            vec![1.0, 0.0, 0.0],
            vec![0.0, 0.0, 0.0],
        ]
    );
    let mut signups = entities(
        json!({ "id": "signed_up", "type": "events" }),
        pageview,
        "retention_recurring",
    );
    signups["breakdownFilter"] = breakdown;
    let body = setup.query(&project, signups).await;
    assert_eq!(body["results"][0]["breakdown_value"], "");
    assert_eq!(grid(&body)[0], [1.0, 1.0, 0.0]);
}

#[tokio::test]
async fn saved_insights_on_dashboards() {
    let setup = Setup::new().await;
    let project = setup.project(&signups()).await;
    let base = format!("/api/projects/{project}");

    // A bare query is kept inside an InsightVizNode; results come only with `refresh`.
    let (status, insight) = setup
        .post(
            &format!("{base}/insights/"),
            json!({ "name": "Sign-ups", "query": signup_funnel(json!({})), "tags": ["growth"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{insight}");
    let id = insight["id"].as_i64().unwrap();
    let short_id = insight["short_id"].as_str().unwrap().to_owned();
    assert_eq!(short_id.len(), 8);
    assert_eq!(insight["query"]["kind"], "InsightVizNode");
    assert_eq!(insight["query"]["source"]["kind"], "FunnelsQuery");
    assert_eq!(insight["result"], Value::Null);
    assert_eq!(insight["created_by"]["email"], "ann@example.com");

    let (_, listed) = setup
        .call(
            Method::GET,
            &format!("{base}/insights/?short_id={short_id}"),
            None,
        )
        .await;
    assert_eq!(listed["count"], 1);
    let (_, by_short_id) = setup
        .call(
            Method::GET,
            &format!("{base}/insights/{short_id}/?refresh=blocking"),
            None,
        )
        .await;
    assert_eq!(by_short_id["id"], id);
    assert_eq!(counts(&by_short_id["result"]), [4, 3, 2]);

    // A dashboard, the insight on it through the insight's `dashboards`, and a text tile.
    let (status, dashboard) = setup
        .post(&format!("{base}/dashboards/"), json!({ "name": "Growth" }))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let dashboard_id = dashboard["id"].as_i64().unwrap();
    let (status, updated) = setup
        .call(
            Method::PATCH,
            &format!("{base}/insights/{id}/"),
            Some(json!({ "dashboards": [dashboard_id], "description": "Who signs up" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["dashboards"], json!([dashboard_id]));
    let (status, _) = setup
        .post(
            &format!("{base}/dashboards/{dashboard_id}/create_text_tile/"),
            json!({ "body": "Funnel of the week", "layouts": { "sm": { "x": 0, "y": 0, "w": 12, "h": 1 } } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    // The dashboard's date range applies to its tiles: only D converts after the 28th.
    setup
        .call(
            Method::PATCH,
            &format!("{base}/dashboards/{dashboard_id}/"),
            Some(json!({ "filters": { "date_from": "2026-11-28", "date_to": "2026-11-30" } })),
        )
        .await;
    let (_, full) = setup
        .call(
            Method::GET,
            &format!("{base}/dashboards/{dashboard_id}/?refresh=true"),
            None,
        )
        .await;
    let tiles = full["tiles"].as_array().unwrap();
    assert_eq!(tiles.len(), 2);
    assert_eq!(
        tiles[0]["text"]["body"], "Funnel of the week",
        "laid out first"
    );
    assert_eq!(counts(&tiles[1]["insight"]["result"]), [1, 1, 1]);
    let (_, run) = setup
        .call(
            Method::GET,
            &format!("{base}/dashboards/{dashboard_id}/run_insights/?output_format=json"),
            None,
        )
        .await;
    assert_eq!(run["results"].as_array().unwrap().len(), 1);
    assert_eq!(run["results"][0]["insight"]["short_id"], short_id.as_str());

    // Removing the tile leaves the insight; deleting is a PATCH, and DELETE is refused.
    let tile = tiles[1]["id"].as_i64().unwrap();
    let (status, _) = setup
        .post(
            &format!("{base}/dashboards/{dashboard_id}/delete_tile/"),
            json!({ "tile_id": tile }),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, insight) = setup
        .call(Method::GET, &format!("{base}/insights/{id}/"), None)
        .await;
    assert_eq!(insight["dashboards"], json!([]));
    assert_eq!(
        setup
            .call(Method::DELETE, &format!("{base}/insights/{id}/"), None)
            .await
            .0,
        StatusCode::METHOD_NOT_ALLOWED
    );
    setup
        .call(
            Method::PATCH,
            &format!("{base}/insights/{id}/"),
            Some(json!({ "deleted": true })),
        )
        .await;
    assert_eq!(
        setup
            .call(Method::GET, &format!("{base}/insights/{id}/"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (_, listed) = setup
        .call(Method::GET, &format!("{base}/insights/"), None)
        .await;
    assert_eq!(listed["count"], 0);

    let (status, body) = setup
        .post(&format!("{base}/insights/"), json!({ "name": "Nothing" }))
        .await;
    assert_eq!(
        (status, body["attr"].as_str()),
        (StatusCode::BAD_REQUEST, Some("query"))
    );

    // A saved query whose regex doesn't compile answers its `query_status` error.
    let invalid = json!([{ "key": "plan", "operator": "regex", "value": "(", "type": "event" }]);
    let (status, insight) = setup
        .post(
            &format!("{base}/insights/"),
            json!({ "name": "Broken", "query": signup_funnel(json!({ "properties": invalid })) }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{insight}");
    let (_, computed) = setup
        .call(
            Method::GET,
            &format!("{base}/insights/{}/?refresh=blocking", insight["id"]),
            None,
        )
        .await;
    assert_eq!(computed["result"], Value::Null);
    assert_eq!(
        computed["query_status"],
        json!({ "insight_id": insight["id"], "error": true, "error_message": "Invalid regular expression: '('" })
    );
}

fn web(kind: &str, extra: Value) -> Value {
    let mut query = json!({
        "kind": kind,
        "properties": [],
        "dateRange": { "date_from": "2026-11-24", "date_to": "2026-11-30" },
    });
    query
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    query
}

#[tokio::test]
async fn web_analytics_from_sessions() {
    let setup = Setup::new().await;
    let view = |path: &str, session: &str, extra: Value| {
        let mut properties = json!({ "$pathname": path, "$session_id": session });
        properties
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        properties
    };
    let project = setup
        .project(&[
            // s1: two pages from Google, no bounce.
            (
                "$pageview",
                "a",
                view(
                    "/",
                    "s1",
                    json!({ "$browser": "Chrome", "$referring_domain": "google.com" }),
                ),
                "2026-11-24T10:00:00Z",
            ),
            (
                "$pageview",
                "a",
                view("/pricing", "s1", json!({ "$browser": "Chrome" })),
                "2026-11-24T10:00:30Z",
            ),
            // s2: one page, gone at once: a bounce.
            (
                "$pageview",
                "b",
                view(
                    "/",
                    "s2",
                    json!({ "$browser": "Safari", "$referring_domain": "$direct" }),
                ),
                "2026-11-25T09:00:00Z",
            ),
            // s3: one page and a click: no bounce.
            (
                "$pageview",
                "b",
                view("/blog", "s3", json!({ "$browser": "Safari" })),
                "2026-11-26T12:00:00Z",
            ),
            (
                "$autocapture",
                "b",
                json!({ "$session_id": "s3" }),
                "2026-11-26T12:00:05Z",
            ),
            // s4 began before the range: not in the overview, but its view in range is.
            (
                "$pageview",
                "c",
                view("/", "s4", json!({})),
                "2026-11-23T23:59:50Z",
            ),
            (
                "$pageview",
                "c",
                view("/pricing", "s4", json!({})),
                "2026-11-24T00:00:10Z",
            ),
            // s5: the previous week.
            (
                "$pageview",
                "d",
                view("/", "s5", json!({})),
                "2026-11-18T10:00:00Z",
            ),
        ])
        .await;

    let overview = setup
        .query(
            &project,
            web(
                "WebOverviewQuery",
                json!({ "compareFilter": { "compare": true } }),
            ),
        )
        .await;
    let items = overview["results"].as_array().unwrap();
    let keys: Vec<&str> = items
        .iter()
        .map(|item| item["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        [
            "visitors",
            "views",
            "sessions",
            "session duration",
            "bounce rate"
        ]
    );
    let values: Vec<f64> = items
        .iter()
        .map(|item| item["value"].as_f64().unwrap())
        .collect();
    assert_eq!(values[..3], [2.0, 4.0, 3.0]);
    assert!((values[3] - 35.0 / 3.0).abs() < 1e-9, "{values:?}");
    assert!((values[4] - 100.0 / 3.0).abs() < 1e-9, "{values:?}");
    let previous: Vec<f64> = items
        .iter()
        .map(|item| item["previous"].as_f64().unwrap())
        .collect();
    assert_eq!(previous, [2.0, 2.0, 2.0, 10.0, 50.0]);
    let changes: Vec<i64> = items
        .iter()
        .map(|item| item["changeFromPreviousPct"].as_i64().unwrap())
        .collect();
    assert_eq!(changes, [0, 100, 50, 17, -33]);
    assert_eq!(items[4]["isIncreaseBad"], true);
    assert_eq!(items[4]["kind"], "percentage");

    let pages = setup
        .query(
            &project,
            web(
                "WebStatsTableQuery",
                json!({ "breakdownBy": "Page", "includeBounceRate": true }),
            ),
        )
        .await;
    assert_eq!(
        pages["columns"],
        json!([
            "context.columns.breakdown_value",
            "context.columns.visitors",
            "context.columns.views",
            "context.columns.bounce_rate",
            "context.columns.ui_fill_fraction",
            "context.columns.cross_sell"
        ])
    );
    assert_eq!(
        pages["results"],
        json!([
            ["/", [2.0, null], [2.0, null], [0.5, null], 0.4, ""],
            ["/pricing", [2.0, null], [2.0, null], [null, null], 0.4, ""],
            ["/blog", [1.0, null], [1.0, null], [0.0, null], 0.2, ""]
        ])
    );
    assert_eq!(pages["hasMore"], false);

    // Ties on visitors go to views: Google's visitor saw two pages.
    let referrers = setup
        .query(
            &project,
            web(
                "WebStatsTableQuery",
                json!({ "breakdownBy": "InitialReferringDomain" }),
            ),
        )
        .await;
    let rows: Vec<(Value, f64)> = referrers["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row[0].clone(), row[1][0].as_f64().unwrap()))
        .collect();
    assert_eq!(
        rows,
        [
            (Value::Null, 2.0),
            (json!("google.com"), 1.0),
            (json!("$direct"), 1.0)
        ]
    );

    let (status, body) = setup
        .post(
            &format!("/api/projects/{project}/query/"),
            json!({ "query": web("WebStatsTableQuery", json!({ "breakdownBy": "InitialChannelType" })) }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn anonymous_visitors_count_one_each() {
    let setup = Setup::new().await;
    let personless = json!({ "$process_person_profile": false });
    let project = setup
        .project(&[
            (
                "$pageview",
                "anon-1",
                personless.clone(),
                "2026-11-24T10:00:00Z",
            ),
            (
                "$pageview",
                "anon-2",
                personless.clone(),
                "2026-11-24T11:00:00Z",
            ),
            ("$pageview", "known", json!({}), "2026-11-24T12:00:00Z"),
        ])
        .await;
    let body = setup
        .query(
            &project,
            json!({ "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview", "math": "dau" }],
                "dateRange": { "date_from": "2026-11-24", "date_to": "2026-11-24" } }),
        )
        .await;
    assert_eq!(body["results"][0]["data"], json!([3]));
}

/// The overview's visitors, views and sessions under `properties`.
async fn web_counts(setup: &Setup, project: &str, properties: Value) -> Vec<Value> {
    let body = setup
        .query(
            project,
            web("WebOverviewQuery", json!({ "properties": properties })),
        )
        .await;
    body["results"].as_array().unwrap()[..3]
        .iter()
        .map(|item| item["value"].clone())
        .collect()
}

#[tokio::test]
async fn web_analytics_filters_read_views_and_their_people() {
    let setup = Setup::new().await;
    let project = setup
        .project(&[
            (
                "$pageview",
                "pro",
                json!({ "$session_id": "f1", "$pathname": "/x", "$browser": "Chrome", "tier": "gold",
                        "$group_0": "acme", "$set": { "plan": "pro" } }),
                "2026-11-24T10:00:00Z",
            ),
            // A path read from the URL is no `$pathname`.
            (
                "$pageview",
                "pro",
                json!({ "$session_id": "f1", "$current_url": "https://shop.example/x?ref=1" }),
                "2026-11-24T10:00:20Z",
            ),
            (
                "$pageview",
                "free",
                json!({ "$session_id": "f2", "$pathname": "/y", "$browser": "Safari", "$set": { "plan": "free" } }),
                "2026-11-25T10:00:00Z",
            ),
            (
                "$pageview",
                "anon",
                json!({ "$session_id": "f3", "$pathname": "/x", "$browser": "Chrome",
                        "$process_person_profile": false }),
                "2026-11-26T10:00:00Z",
            ),
            // Screens only: a session without a bounce verdict.
            (
                "$screen",
                "app",
                json!({ "$session_id": "f4", "$screen_name": "Home" }),
                "2026-11-27T10:00:00Z",
            ),
        ])
        .await;
    let overview = setup
        .query(&project, web("WebOverviewQuery", json!({})))
        .await;
    let values: Vec<Value> = overview["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["value"].clone())
        .collect();
    assert_eq!(values[..3], [json!(4.0), json!(5.0), json!(4.0)]);
    let bounce = values[4].as_f64().unwrap();
    assert!((bounce - 200.0 / 3.0).abs() < 1e-9, "{values:?}");

    let filter = |key: &str, kind: &str, operator: &str, value: Value| json!([{ "key": key, "type": kind, "operator": operator, "value": value }]);
    let cases = [
        (
            filter("$pathname", "event", "exact", json!("/x")),
            [2, 2, 2],
        ),
        (
            filter("$pathname", "event", "is_not_set", Value::Null),
            [2, 2, 2],
        ),
        (
            filter("$pathname", "event", "is_set", Value::Null),
            [3, 3, 3],
        ),
        (
            filter("$browser", "event", "exact", json!("Chrome")),
            [2, 2, 2],
        ),
        (
            filter("$browser", "event", "is_not", json!("Chrome")),
            [3, 3, 3],
        ),
        (filter("tier", "event", "exact", json!("gold")), [1, 1, 1]),
        (filter("plan", "person", "exact", json!("pro")), [1, 2, 1]),
        (filter("plan", "person", "is_not", json!("pro")), [3, 3, 3]),
        (
            filter("plan", "person", "is_not_set", Value::Null),
            [2, 2, 2],
        ),
        (
            json!([{ "key": "$group_key", "type": "group", "group_type_index": 0, "operator": "exact", "value": "acme" }]),
            [1, 1, 1],
        ),
    ];
    for (properties, expected) in cases {
        let counts = web_counts(&setup, &project, properties.clone()).await;
        let expected: Vec<Value> = expected.iter().map(|count| json!(*count as f64)).collect();
        assert_eq!(counts, expected, "{properties}");
    }
}

#[tokio::test]
async fn a_sessions_visitor_is_its_first_view_by_time_then_uuid() {
    let setup = Setup::new().await;
    // Sent in this order, so `zz`'s view in t1 has the smaller uuid.
    let project = setup
        .project(&[
            (
                "$pageview",
                "zz",
                json!({ "$session_id": "t1", "$pathname": "/" }),
                "2026-11-24T10:00:00Z",
            ),
            (
                "$pageview",
                "aa",
                json!({ "$session_id": "t1", "$pathname": "/" }),
                "2026-11-24T10:00:00Z",
            ),
            (
                "$pageview",
                "zz",
                json!({ "$session_id": "t2", "$pathname": "/" }),
                "2026-11-25T10:00:00Z",
            ),
        ])
        .await;
    assert_eq!(
        web_counts(&setup, &project, json!([])).await,
        [json!(1.0), json!(3.0), json!(2.0)]
    );
}

#[tokio::test]
async fn an_empty_pathname_is_not_set() {
    let setup = Setup::new().await;
    let project = setup
        .project(&[
            (
                "$pageview",
                "a",
                json!({ "$session_id": "e1", "$pathname": "" }),
                "2026-11-24T10:00:00Z",
            ),
            (
                "$pageview",
                "b",
                json!({ "$session_id": "e2", "$pathname": "/x" }),
                "2026-11-24T11:00:00Z",
            ),
            (
                "$pageview",
                "c",
                json!({ "$session_id": "e3", "$current_url": "https://shop.example/y" }),
                "2026-11-24T12:00:00Z",
            ),
        ])
        .await;
    let filter = |operator: &str, value: Value| json!([{ "key": "$pathname", "type": "event", "operator": operator, "value": value }]);
    let cases = [
        (filter("exact", json!("")), 0),
        (filter("is_not", json!("")), 3),
        (filter("is_set", Value::Null), 1),
        (filter("is_not_set", Value::Null), 2),
        (filter("regex", json!("^$")), 0),
        (filter("regex", json!("^/")), 1),
        (filter("not_regex", json!("^$")), 3),
    ];
    for (properties, visitors) in cases {
        let counts = web_counts(&setup, &project, properties.clone()).await;
        let expected = json!(f64::from(visitors));
        assert_eq!(
            counts,
            [expected.clone(), expected.clone(), expected],
            "{properties}"
        );
    }
}

#[tokio::test]
async fn a_long_path_is_one_page_cut_once() {
    let setup = Setup::new().await;
    let path = format!("/{}", "a".repeat(3_000));
    let project = setup
        .project(&[
            (
                "$pageview",
                "a",
                json!({ "$session_id": "l1", "$pathname": path }),
                "2026-11-24T10:00:00Z",
            ),
            (
                "$pageview",
                "b",
                json!({ "$session_id": "l2", "$current_url": format!("https://shop.example{path}?q=1") }),
                "2026-11-24T11:00:00Z",
            ),
        ])
        .await;
    let body = setup
        .query(
            &project,
            web("WebStatsTableQuery", json!({ "breakdownBy": "Page" })),
        )
        .await;
    let rows = body["results"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_str().unwrap(), &path[..2048]);
    assert_eq!(rows[0][2], json!([2.0, null]));
}

#[tokio::test]
async fn web_tables_order_page_and_fill_over_every_line() {
    let setup = Setup::new().await;
    // Page n is seen n + 1 times in its own session; two more visitors bounce on /p14.
    let mut owned: Vec<(String, String, Value, String)> = Vec::new();
    for page in 0..15 {
        for view in 0..=page {
            owned.push((
                format!("v{page}"),
                format!("/p{page:02}"),
                json!(format!("q{page}")),
                format!("2026-11-25T10:{page:02}:{view:02}Z"),
            ));
        }
    }
    for visitor in ["w1", "w2"] {
        owned.push((
            visitor.to_owned(),
            "/p14".to_owned(),
            json!(format!("s-{visitor}")),
            "2026-11-26T10:00:00Z".to_owned(),
        ));
    }
    let fixtures: Vec<Fixture> = owned
        .iter()
        .map(|(visitor, path, session, at)| {
            (
                "$pageview",
                visitor.as_str(),
                json!({ "$pathname": path, "$session_id": session }),
                at.as_str(),
            )
        })
        .collect();
    let project = setup.project(&fixtures).await;
    let pages = |extra: Value| {
        let mut query = json!({ "breakdownBy": "Page", "includeBounceRate": true });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        web("WebStatsTableQuery", query)
    };
    let values = |body: &Value| -> Vec<String> {
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row[0].as_str().unwrap().to_owned())
            .collect()
    };

    let tail = setup
        .query(&project, pages(json!({ "limit": 4, "offset": 10 })))
        .await;
    assert_eq!(values(&tail), ["/p04", "/p03", "/p02", "/p01"]);
    assert_eq!(tail["hasMore"], true);
    assert_eq!(tail["offset"], 10);
    // The fill is a share of every line's visitors, not only those shown.
    assert_eq!(tail["results"][0][4], json!(1.0 / 17.0));
    let last = setup
        .query(&project, pages(json!({ "limit": 5, "offset": 10 })))
        .await;
    assert_eq!(values(&last), ["/p04", "/p03", "/p02", "/p01", "/p00"]);
    assert_eq!(last["hasMore"], false);

    let fewest = setup
        .query(
            &project,
            pages(json!({ "limit": 3, "orderBy": ["Views", "ASC"] })),
        )
        .await;
    assert_eq!(values(&fewest), ["/p00", "/p01", "/p02"]);
    assert_eq!(fewest["results"][0][4], json!(1.0 / 122.0));

    let bounciest = setup
        .query(
            &project,
            pages(json!({ "limit": 3, "orderBy": ["BounceRate", "DESC"] })),
        )
        .await;
    assert_eq!(values(&bounciest), ["/p00", "/p14", "/p13"]);
    assert_eq!(bounciest["results"][0][3], json!([1.0, null]));
    assert_eq!(bounciest["results"][1][4], json!(2.0 / 3.0));

    // Nothing in the period before: its figures are numbers, its ratios none.
    let overview = setup
        .query(
            &project,
            web(
                "WebOverviewQuery",
                json!({ "compareFilter": { "compare": true } }),
            ),
        )
        .await;
    let previous: Vec<Value> = overview["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["previous"].clone())
        .collect();
    assert_eq!(
        previous,
        [json!(0.0), json!(0.0), json!(0.0), Value::Null, Value::Null]
    );
}

#[tokio::test]
async fn web_analytics_answers_rebuilding_until_its_tables_are_filled() {
    let setup = Setup::new().await;
    let project = setup
        .project(&[
            (
                "$pageview",
                "a",
                json!({ "$session_id": "s1", "$pathname": "/" }),
                "2026-11-24T10:00:00Z",
            ),
            (
                "$pageview",
                "b",
                json!({ "$session_id": "s2", "$pathname": "/" }),
                "2026-11-25T10:00:00Z",
            ),
        ])
        .await;
    let expected = setup
        .query(&project, web("WebOverviewQuery", json!({})))
        .await["results"]
        .clone();
    let trends: Vec<Value> = ["total", "dau", "unique_session"]
        .iter()
        .map(|math| {
            json!({ "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview", "math": math }],
                    "dateRange": { "date_from": "2026-11-20", "date_to": "2026-11-30" },
                    "breakdownFilter": { "breakdown": "$pathname" } })
        })
        .collect();
    let mut counted = Vec::new();
    for query in &trends {
        counted.push(setup.query(&project, query.clone()).await["results"].clone());
    }
    assert_eq!(counted[0][0]["count"], 2.0);

    // As on the first start after the upgrade: events stored, web tables empty.
    for statement in [
        "DELETE FROM web_views",
        "DELETE FROM web_sessions",
        "DELETE FROM backfills WHERE name = 'web'",
    ] {
        toasty::sql::statement(statement)
            .exec(&mut setup.db.clone())
            .await
            .unwrap();
    }
    let (events, _writer) = EventWriter::start(setup.db.clone(), 10);
    oxtrail::web::check(&mut setup.db.clone(), events.web())
        .await
        .unwrap();
    let started = Setup {
        app: router(AppState::new(setup.db.clone(), events.clone())),
        db: setup.db.clone(),
        cookie: setup.cookie.clone(),
    };
    let request = Request::post(format!("/api/projects/{project}/query/"))
        .header(header::COOKIE, &started.cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "query": web("WebStatsTableQuery", json!({ "breakdownBy": "Page" })) })
                .to_string(),
        ))
        .unwrap();
    let response = started.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[header::RETRY_AFTER], "10");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "web_analytics_rebuilding");
    assert_eq!(
        body["detail"],
        "Web analytics is being rebuilt: 0% of stored events read. It answers again when that is done."
    );
    // Inside an InsightVizNode too; an invalid web query still answers its 400.
    let path = format!("/api/projects/{project}/query/");
    let overview =
        json!({ "kind": "InsightVizNode", "source": web("WebOverviewQuery", json!({})) });
    let (status, body) = started.post(&path, json!({ "query": overview })).await;
    assert_eq!(
        (status, &body["code"]),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            &json!("web_analytics_rebuilding")
        )
    );
    let invalid = web("WebStatsTableQuery", json!({ "breakdownBy": "Nope" }));
    for query in [
        invalid.clone(),
        json!({ "kind": "InsightVizNode", "source": invalid }),
    ] {
        let (status, body) = started.post(&path, json!({ "query": query })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["detail"],
            "Breaking web analytics down by Nope isn't supported yet."
        );
    }
    // A saved insight says so in its `query_status`.
    let insights = format!("/api/projects/{project}/insights/");
    let (_, saved) = started
        .post(
            &insights,
            json!({ "name": "Visitors", "query": web("WebOverviewQuery", json!({})) }),
        )
        .await;
    let (_, saved_invalid) = started
        .post(
            &insights,
            json!({ "name": "Nope", "query": web("WebStatsTableQuery", json!({ "breakdownBy": "Nope" })) }),
        )
        .await;
    for (insight, message) in [
        (
            &saved,
            "Web analytics is being rebuilt: 0% of stored events read. It answers again when that is done.",
        ),
        (
            &saved_invalid,
            "Breaking web analytics down by Nope isn't supported yet.",
        ),
    ] {
        let (_, computed) = started
            .call(
                Method::GET,
                &format!("{insights}{}/?refresh=blocking", insight["id"]),
                None,
            )
            .await;
        assert_eq!(
            computed["query_status"],
            json!({ "insight_id": insight["id"], "error": true, "error_message": message })
        );
    }
    // Everything else answers meanwhile; trends that read `web_views` once it is filled read the events.
    for (query, counted) in trends.iter().zip(&counted) {
        let during = started.query(&project, query.clone()).await;
        assert_eq!(&during["results"], counted, "{query}");
    }

    assert_eq!(events.fill_web().await.unwrap(), 2);
    let filled = started
        .query(&project, web("WebOverviewQuery", json!({})))
        .await;
    assert_eq!(filled["results"], expected);
    for (query, counted) in trends.iter().zip(&counted) {
        let after = started.query(&project, query.clone()).await;
        assert_eq!(&after["results"], counted, "{query}");
    }
}
