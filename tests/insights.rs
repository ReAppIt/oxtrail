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
