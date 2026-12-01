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
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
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
        let id = project["id"].as_str().unwrap().to_owned();
        let project_id = uuid::Uuid::parse_str(&id).unwrap();
        let (writer, task) = EventWriter::start(self.db.clone(), 1_000);
        let batch = events
            .iter()
            .map(|(event, distinct_id, properties, at)| {
                let mut properties = properties.as_object().unwrap().clone();
                let person = persons::prepare(event, &mut properties);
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
