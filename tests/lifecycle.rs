//! Ported from PostHog's `products/product_analytics/backend/hogql_queries/lifecycle/test/test_lifecycle_query_runner.py` (MIT).
//! Lifecycle queries over events sent through `/batch/`, compared answer by answer.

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
}

impl Setup {
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 1_000);
        let mut state = AppState::new(db.clone(), events);
        state.allow_registration = true;
        let app = router(state);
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
        };
        (setup.project, setup.token) = setup.another_project("Shop").await;
        setup
    }

    /// A new project's id and token.
    async fn another_project(&self, name: &str) -> (String, String) {
        let (status, project) = self
            .call(
                Method::POST,
                "/api/projects/",
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        (
            project["id"].to_string(),
            project["api_token"].as_str().unwrap().to_owned(),
        )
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

    /// Sends `events` in one batch to the project of `token`, in order, and waits until they are stored.
    async fn send_to(&self, token: &str, events: Vec<Value>) {
        let before = Event::all().exec(&mut self.db.clone()).await.unwrap().len();
        let count = events.len();
        let body = json!({ "api_key": token, "batch": events });
        let (status, answer) = self.call(Method::POST, "/batch/", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        for _ in 0..1_000 {
            if Event::all().exec(&mut self.db.clone()).await.unwrap().len() >= before + count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{count} events never arrived");
    }

    async fn send(&self, events: Vec<Value>) {
        self.send_to(&self.token.clone(), events).await;
    }

    async fn query_in(&self, project: &str, query: Value) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            &format!("/api/projects/{project}/query/"),
            Some(json!({ "query": query })),
        )
        .await
    }

    async fn answer(&self, query: Value) -> Value {
        let (status, answer) = self.query_in(&self.project.clone(), query).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    async fn refused(&self, query: Value) -> String {
        let (status, answer) = self.query_in(&self.project.clone(), query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        answer["detail"].as_str().unwrap().to_owned()
    }
}

/// One event of `distinct_id` at `timestamp` with `properties`.
fn event(name: &str, distinct_id: &str, timestamp: &str, properties: Value) -> Value {
    json!({ "event": name, "distinct_id": distinct_id, "timestamp": timestamp, "properties": properties })
}

/// `$pageview`s of each person at the given times, sent oldest first so each person is created at their first.
fn pageviews(data: &[(&str, &[&str])]) -> Vec<Value> {
    let mut events: Vec<(&str, &str)> = data
        .iter()
        .flat_map(|(id, times)| times.iter().map(move |time| (*time, *id)))
        .collect();
    events.sort();
    events
        .into_iter()
        .map(|(time, id)| event("$pageview", id, time, json!({})))
        .collect()
}

/// PostHog's `_create_test_events`: four persons from the 9th to the 19th of January 2020.
fn test_events() -> Vec<Value> {
    pageviews(&[
        (
            "p1",
            &[
                "2020-01-11T12:00:00Z",
                "2020-01-12T12:00:00Z",
                "2020-01-13T12:00:00Z",
                "2020-01-15T12:00:00Z",
                "2020-01-17T12:00:00Z",
                "2020-01-19T12:00:00Z",
            ],
        ),
        ("p2", &["2020-01-09T12:00:00Z", "2020-01-12T12:00:00Z"]),
        ("p3", &["2020-01-12T12:00:00Z"]),
        ("p4", &["2020-01-15T12:00:00Z"]),
    ])
}

fn lifecycle(from: &str, to: &str, interval: &str) -> Value {
    json!({
        "kind": "LifecycleQuery",
        "dateRange": { "date_from": from, "date_to": to },
        "interval": interval,
        "series": [{ "kind": "EventsNode", "event": "$pageview" }],
    })
}

/// The whole `results` PostHog answers: new, returning, resurrecting and dormant, with their days and labels.
fn results(label: &str, days: &[&str], labels: &[&str], data: [&[f64]; 4]) -> Value {
    let statuses = ["new", "returning", "resurrecting", "dormant"];
    Value::Array(
        statuses
            .iter()
            .zip(data)
            .map(|(status, data)| {
                json!({
                    "count": data.iter().sum::<f64>(),
                    "data": data,
                    "days": days,
                    "labels": labels,
                    "label": format!("{label} - {status}"),
                    "order": 0,
                    "custom_name": null,
                    "status": status,
                })
            })
            .collect(),
    )
}

/// Days of January 2020 from `first` to `last`, as `days` and as `labels`.
fn january(first: u32, last: u32) -> (Vec<String>, Vec<String>) {
    (first..=last)
        .map(|day| (format!("2020-01-{day:02}"), format!("{day}-Jan-2020")))
        .unzip()
}

fn strs(texts: &[String]) -> Vec<&str> {
    texts.iter().map(String::as_str).collect()
}

/// Statuses by name, for the cases PostHog checks by status.
fn by_status(answer: &Value) -> Vec<(String, Vec<f64>)> {
    let mut rows: Vec<(String, Vec<f64>)> = answer["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let data = row["data"].as_array().unwrap();
            (
                row["status"].as_str().unwrap().to_owned(),
                data.iter().map(|value| value.as_f64().unwrap()).collect(),
            )
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

fn statuses(expected: &[(&str, &[f64])]) -> Vec<(String, Vec<f64>)> {
    let mut rows: Vec<(String, Vec<f64>)> = expected
        .iter()
        .map(|(status, data)| ((*status).to_owned(), data.to_vec()))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

/// `test_lifecycle_query_whole_range`: every field of the answer, statuses in PostHog's order, dormant below zero.
#[tokio::test]
async fn whole_range_answers_as_posthog() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let answer = setup
        .answer(lifecycle("2020-01-09", "2020-01-19", "day"))
        .await;
    let (days, labels) = january(9, 19);
    assert_eq!(
        answer["results"],
        results(
            "$pageview",
            &strs(&days),
            &strs(&labels),
            [
                &[1.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
                &[0.0, -1.0, 0.0, 0.0, -2.0, -1.0, 0.0, -2.0, 0.0, -1.0, 0.0],
            ],
        )
    );
    assert_eq!(
        answer["resolved_date_range"],
        json!({
            "date_from": "2020-01-09T00:00:00Z",
            "date_to": "2020-01-19T23:59:59.999999Z",
            "read_from": "2020-01-08T00:00:00Z",
        })
    );
    assert_eq!(answer["action_names"], json!({}));
    assert_eq!(answer["results"][0]["count"], json!(4.0));
    assert_eq!(answer["results"][3]["count"], json!(-7.0));
}

/// `test_lifecycle_trend` and `test_lifecycle_trend_all_events`: a series without an event reads every event.
#[tokio::test]
async fn a_trend_of_one_event_and_of_all_events() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let expected = [
        &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0][..],
        &[1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        &[1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
        &[0.0, -2.0, -1.0, 0.0, -2.0, 0.0, -1.0, 0.0],
    ];
    let (days, labels) = january(12, 19);
    let query = lifecycle("2020-01-12T00:00:00Z", "2020-01-19T00:00:00Z", "day");
    let answer = setup.answer(query.clone()).await;
    assert_eq!(
        answer["results"],
        results("$pageview", &strs(&days), &strs(&labels), expected)
    );

    // p3 and p4 also send `$other`; counting every event changes nothing but the label.
    let setup = Setup::new().await;
    let mut events = test_events();
    events.push(event("$other", "p3", "2020-01-12T12:00:00Z", json!({})));
    events.push(event("$other", "p4", "2020-01-15T12:00:00Z", json!({})));
    setup.send(events).await;
    let mut all = query;
    all["series"] = json!([{ "kind": "EventsNode", "event": null }]);
    let answer = setup.answer(all).await;
    assert_eq!(
        answer["results"],
        results("All events", &strs(&days), &strs(&labels), expected)
    );
}

/// `test_lifecycle_trend_prop_filtering` and `test_lifecycle_trend_person_prop_filtering`: filters on the query,
/// on the series, and on the person all keep p1 alone.
#[tokio::test]
async fn event_and_person_filters() {
    let setup = Setup::new().await;
    let mut events = Vec::new();
    for day in [11, 12, 13, 15, 17, 19] {
        events.push(event(
            "$pageview",
            "p1",
            &format!("2020-01-{day}T12:00:00Z"),
            json!({ "$number": 1, "$set": { "name": "p1" } }),
        ));
    }
    for (id, day) in [("p2", 9), ("p2", 12), ("p3", 12), ("p4", 15)] {
        events.push(event(
            "$pageview",
            id,
            &format!("2020-01-{day:02}T12:00:00Z"),
            json!({ "$set": { "name": id } }),
        ));
    }
    events.sort_by(|a, b| a["timestamp"].as_str().cmp(&b["timestamp"].as_str()));
    setup.send(events).await;
    let expected = statuses(&[
        ("dormant", &[0.0, 0.0, -1.0, 0.0, -1.0, 0.0, -1.0, 0.0]),
        ("new", &[0.0; 8]),
        ("resurrecting", &[0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0]),
        ("returning", &[1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ]);
    let number = json!([{ "type": "event", "key": "$number", "value": "1", "operator": "exact" }]);
    let mut query = lifecycle("2020-01-12T00:00:00Z", "2020-01-19T00:00:00Z", "day");
    query["properties"] = number.clone();
    assert_eq!(by_status(&setup.answer(query).await), expected);

    let mut query = lifecycle("2020-01-12T00:00:00Z", "2020-01-19T00:00:00Z", "day");
    query["series"][0]["properties"] = number;
    assert_eq!(by_status(&setup.answer(query).await), expected);

    let name = json!([{ "type": "person", "key": "name", "value": "p1", "operator": "exact" }]);
    let mut query = lifecycle("2020-01-12T00:00:00Z", "2020-01-19T00:00:00Z", "day");
    query["series"][0]["properties"] = name.clone();
    assert_eq!(by_status(&setup.answer(query).await), expected);
    let mut query = lifecycle("2020-01-12T00:00:00Z", "2020-01-19T00:00:00Z", "day");
    query["properties"] = name;
    assert_eq!(by_status(&setup.answer(query).await), expected);
}

/// `test_lifecycle_trends_distinct_id_repeat`: two distinct IDs of one person are one actor.
#[tokio::test]
async fn distinct_ids_of_one_person_are_one_actor() {
    let setup = Setup::new().await;
    setup
        .send(vec![
            event("$pageview", "p1", "2020-01-12T12:00:00Z", json!({})),
            event(
                "$identify",
                "another_p1",
                "2020-01-12T12:00:01Z",
                json!({ "$anon_distinct_id": "p1" }),
            ),
            event("$pageview", "another_p1", "2020-01-14T12:00:00Z", json!({})),
            event("$pageview", "p1", "2020-01-15T12:00:00Z", json!({})),
            event("$pageview", "p1", "2020-01-17T12:00:00Z", json!({})),
            event("$pageview", "p1", "2020-01-19T12:00:00Z", json!({})),
        ])
        .await;
    let answer = setup
        .answer(lifecycle(
            "2020-01-12T00:00:00Z",
            "2020-01-19T00:00:00Z",
            "day",
        ))
        .await;
    assert_eq!(
        by_status(&answer),
        statuses(&[
            ("dormant", &[0.0, -1.0, 0.0, 0.0, -1.0, 0.0, -1.0, 0.0]),
            ("new", &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ("resurrecting", &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0]),
            ("returning", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
        ])
    );
}

/// `test_lifecycle_trend_all_time`, ending on the 17th as PostHog's frozen clock does: `all` starts at the first event.
#[tokio::test]
async fn all_time_starts_at_the_first_event() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let answer = setup.answer(lifecycle("all", "2020-01-17", "day")).await;
    let (days, labels) = january(9, 17);
    assert_eq!(
        answer["results"],
        results(
            "$pageview",
            &strs(&days),
            &strs(&labels),
            [
                &[1.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0],
                &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0],
                &[0.0, -1.0, 0.0, 0.0, -2.0, -1.0, 0.0, -2.0, 0.0],
            ],
        )
    );
    // PostHog resolves `all` to the first event itself, not its day.
    assert_eq!(
        answer["resolved_date_range"]["date_from"],
        "2020-01-09T12:00:00Z"
    );
}

/// `test_lifecycle_trend_weeks_sunday`: weeks start on Sunday, and their labels keep within the range.
#[tokio::test]
async fn weeks_start_on_sunday() {
    let setup = Setup::new().await;
    setup
        .send(pageviews(&[
            (
                "p1",
                &[
                    "2020-02-01T12:00:00Z",
                    "2020-02-05T12:00:00Z",
                    "2020-02-10T12:00:00Z",
                    "2020-02-15T12:00:00Z",
                    "2020-02-27T12:00:00Z",
                    "2020-03-02T12:00:00Z",
                ],
            ),
            ("p2", &["2020-02-11T12:00:00Z", "2020-02-18T12:00:00Z"]),
            ("p3", &["2020-02-12T12:00:00Z"]),
            ("p4", &["2020-02-27T12:00:00Z"]),
        ]))
        .await;
    let answer = setup
        .answer(lifecycle(
            "2020-02-05T00:00:00Z",
            "2020-03-09T00:00:00Z",
            "week",
        ))
        .await;
    assert_eq!(
        answer["results"],
        results(
            "$pageview",
            &[
                "2020-02-02",
                "2020-02-09",
                "2020-02-16",
                "2020-02-23",
                "2020-03-01",
                "2020-03-08"
            ],
            &[
                "5–8 Feb",
                "9–15 Feb",
                "16–22 Feb",
                "23–29 Feb",
                "1–7 Mar",
                "8–9 Mar"
            ],
            [
                &[0.0, 2.0, 0.0, 1.0, 0.0, 0.0],
                &[1.0, 1.0, 1.0, 0.0, 1.0, 0.0],
                &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                &[0.0, 0.0, -2.0, -1.0, -1.0, -1.0],
            ],
        )
    );
    assert_eq!(
        answer["resolved_date_range"]["read_from"],
        "2020-01-26T00:00:00Z"
    );
}

/// `test_lifecycle_trend_months`: a month after a month of activity returns, a later one resurrects.
#[tokio::test]
async fn months() {
    let setup = Setup::new().await;
    setup
        .send(pageviews(&[
            (
                "p1",
                &[
                    "2020-01-11T12:00:00Z",
                    "2020-02-12T12:00:00Z",
                    "2020-03-13T12:00:00Z",
                    "2020-05-15T12:00:00Z",
                    "2020-07-17T12:00:00Z",
                    "2020-09-19T12:00:00Z",
                ],
            ),
            ("p2", &["2019-12-09T12:00:00Z", "2020-02-12T12:00:00Z"]),
            ("p3", &["2020-02-12T12:00:00Z"]),
            ("p4", &["2020-05-15T12:00:00Z"]),
        ]))
        .await;
    let answer = setup
        .answer(lifecycle(
            "2020-02-01T00:00:00Z",
            "2020-09-01T00:00:00Z",
            "month",
        ))
        .await;
    let months = ["Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep"];
    let days: Vec<String> = (2..=9).map(|month| format!("2020-{month:02}-01")).collect();
    let labels: Vec<String> = months.iter().map(|month| format!("{month} 2020")).collect();
    assert_eq!(
        answer["results"],
        results(
            "$pageview",
            &strs(&days),
            &strs(&labels),
            [
                &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0],
                &[1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                &[1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
                &[0.0, -2.0, -1.0, 0.0, -2.0, 0.0, -1.0, 0.0],
            ],
        )
    );
}

/// `test_days_of_week_is_ignored`: lifecycle reads every day whatever `daysOfWeek` says.
#[tokio::test]
async fn days_of_week_are_ignored() {
    let setup = Setup::new().await;
    setup
        .send(pageviews(&[(
            "p1",
            &["2020-01-13T12:00:00Z", "2020-01-15T12:00:00Z"],
        )]))
        .await;
    let mut query = lifecycle("2020-01-13T00:00:00Z", "2020-01-19T00:00:00Z", "day");
    query["dateRange"]["daysOfWeek"] = json!([1]);
    assert_eq!(
        by_status(&setup.answer(query).await),
        statuses(&[
            ("dormant", &[0.0, -1.0, 0.0, -1.0, 0.0, 0.0, 0.0]),
            ("new", &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ("resurrecting", &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
            ("returning", &[0.0; 7]),
        ])
    );
}

/// `test_excludes_personless_events`: events sent with `$process_person_profile: false` count for no one.
#[tokio::test]
async fn personless_events_dont_count() {
    let setup = Setup::new().await;
    let mut events = pageviews(&[
        (
            "p1",
            &[
                "2020-01-11T12:00:00Z",
                "2020-01-12T12:00:00Z",
                "2020-01-13T12:00:00Z",
                "2020-01-14T12:00:00Z",
            ],
        ),
        ("p2", &["2020-01-11T12:00:00Z", "2020-01-12T12:00:00Z"]),
    ]);
    for (id, day) in [
        ("p3", 11),
        ("p3", 12),
        ("p3", 13),
        ("p3", 14),
        ("p4", 11),
        ("p4", 12),
    ] {
        events.push(event(
            "$pageview",
            id,
            &format!("2020-01-{day}T12:00:00Z"),
            json!({ "$process_person_profile": false }),
        ));
    }
    setup.send(events).await;
    let answer = setup
        .answer(lifecycle(
            "2020-01-11T00:00:00Z",
            "2020-01-14T00:00:00Z",
            "day",
        ))
        .await;
    assert_eq!(answer["results"][0]["data"], json!([2.0, 0.0, 0.0, 0.0]));
    assert_eq!(answer["results"][2]["data"], json!([0.0, 0.0, 0.0, 0.0]));
}

/// `test_lifecycle_interval_boundary_filtering`: a range inside a week or month reads from the interval before.
#[tokio::test]
async fn a_range_inside_one_interval_reads_the_one_before() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let week = setup
        .answer(lifecycle("2020-01-14", "2020-01-19", "week"))
        .await;
    assert_eq!(
        week["resolved_date_range"]["read_from"],
        "2020-01-05T00:00:00Z"
    );
    assert_eq!(
        week["results"],
        results(
            "$pageview",
            &["2020-01-12", "2020-01-19"],
            &["14–18 Jan", "19-Jan-2020"],
            [&[2.0, 0.0], &[2.0, 1.0], &[0.0, 0.0], &[0.0, -3.0]],
        )
    );
    let month = setup
        .answer(lifecycle("2020-01-14", "2020-01-19", "month"))
        .await;
    assert_eq!(
        month["resolved_date_range"]["read_from"],
        "2019-12-01T00:00:00Z"
    );
    assert_eq!(
        month["results"],
        results(
            "$pageview",
            &["2020-01-01"],
            &["Jan 2020"],
            [&[4.0], &[0.0], &[0.0], &[0.0]],
        )
    );
}

/// With `explicitDate` PostHog shows only the periods that start inside the range, hours with their time of day.
#[tokio::test]
async fn exact_dates_keep_the_periods_that_start_inside() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let mut query = lifecycle("2020-01-12T10:30:00Z", "2020-01-12T13:00:00Z", "hour");
    query["dateRange"]["explicitDate"] = json!(true);
    let answer = setup.answer(query).await;
    assert_eq!(
        answer["results"][0]["days"],
        json!([
            "2020-01-12 11:00:00",
            "2020-01-12 12:00:00",
            "2020-01-12 13:00:00"
        ])
    );
    assert_eq!(
        answer["results"][0]["labels"],
        json!(["12-Jan 11:00", "12-Jan 12:00", "12-Jan 13:00"])
    );
    // p3 is new at 12:00; p1 and p2 come back after days away.
    assert_eq!(answer["results"][0]["data"], json!([0.0, 1.0, 0.0]));
    assert_eq!(answer["results"][2]["data"], json!([0.0, 2.0, 0.0]));
    assert_eq!(answer["results"][3]["data"], json!([0.0, 0.0, -3.0]));
}

/// `test_lifecycle_query_group_0` and `test_lifecycle_query_group_with_different_created_at`: groups are actors,
/// new in the period their group was created.
#[tokio::test]
async fn groups_are_actors_created_with_their_group() {
    let setup = Setup::new().await;
    let identify = |key: &str, at: &str| {
        event(
            "$groupidentify",
            "admin",
            at,
            json!({ "$group_type": "organization", "$group_key": key, "$group_set": { "name": key } }),
        )
    };
    let mut events = vec![identify("org:5", "2020-01-09T12:00:00Z")];
    let groups = |org: &str, company: &str| json!({ "$groups": { "organization": org, "company": company } });
    for (id, day, company) in [
        ("p2", 9, "company:1"),
        ("p1", 11, "company:1"),
        ("p1", 12, "company:2"),
        ("p2", 12, "company:1"),
        ("p3", 12, "company:2"),
        ("p1", 13, "company:2"),
        ("p1", 15, "company:2"),
        ("p4", 15, "company:1"),
        ("p1", 17, "company:2"),
        ("p4", 18, "company:1"),
        ("p1", 19, "company:1"),
    ] {
        events.push(event(
            "$pageview",
            id,
            &format!("2020-01-{day:02}T12:00:00Z"),
            groups("org:5", company),
        ));
    }
    setup.send(events).await;
    let mut query = lifecycle("2020-01-09", "2020-01-19", "day");
    query["aggregation_group_type_index"] = json!(0);
    let answer = setup.answer(query).await;
    assert_eq!(
        by_status(&answer),
        statuses(&[
            (
                "dormant",
                &[0.0, -1.0, 0.0, 0.0, 0.0, -1.0, 0.0, -1.0, 0.0, 0.0, 0.0]
            ),
            (
                "new",
                &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            ),
            (
                "resurrecting",
                &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0]
            ),
            (
                "returning",
                &[0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0]
            ),
        ])
    );

    // org:early was created before the range and org:new during it: only org:new is new.
    let setup = Setup::new().await;
    setup
        .send(vec![
            identify("org:early", "2020-01-05T12:00:00Z"),
            event(
                "$pageview",
                "p1",
                "2020-01-11T12:00:00Z",
                json!({ "$groups": { "organization": "org:early" } }),
            ),
            identify("org:new", "2020-01-12T12:00:00Z"),
            event(
                "$pageview",
                "p2",
                "2020-01-12T13:00:00Z",
                json!({ "$groups": { "organization": "org:new" } }),
            ),
            event(
                "$pageview",
                "p1",
                "2020-01-13T12:00:00Z",
                json!({ "$groups": { "organization": "org:early" } }),
            ),
            event(
                "$pageview",
                "p2",
                "2020-01-14T12:00:00Z",
                json!({ "$groups": { "organization": "org:new" } }),
            ),
        ])
        .await;
    let mut query = lifecycle("2020-01-09", "2020-01-19", "day");
    query["aggregation_group_type_index"] = json!(0);
    let answer = setup.answer(query).await;
    assert_eq!(
        answer["results"][0]["data"],
        json!([0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
    );
}

/// PostHog ANDs every series' event and filters, and names the answer after the first.
#[tokio::test]
async fn every_series_must_match() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let mut query = lifecycle("2020-01-09", "2020-01-19", "day");
    query["series"] = json!([
        { "kind": "EventsNode", "event": "$pageview", "custom_name": "Views" },
        { "kind": "EventsNode", "event": "$pageview", "properties": [
            { "type": "event", "key": "$current_url", "operator": "is_not_set" }
        ] },
    ]);
    let answer = setup.answer(query.clone()).await;
    assert_eq!(answer["results"][0]["data"][0], json!(1.0));
    assert_eq!(answer["results"][0]["custom_name"], "Views");
    assert_eq!(answer["results"][0]["label"], "$pageview - new");
    query["series"][1]["event"] = json!("$other");
    let answer = setup.answer(query).await;
    for row in answer["results"].as_array().unwrap() {
        assert_eq!(row["count"], json!(0.0), "{row}");
    }
}

/// A project's lifecycle reads its own events only.
#[tokio::test]
async fn one_project_cant_read_anothers_events() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let (other, _) = setup.another_project("Blog").await;
    let (status, answer) = setup
        .query_in(&other, lifecycle("2020-01-09", "2020-01-19", "day"))
        .await;
    assert_eq!(status, StatusCode::OK);
    for row in answer["results"].as_array().unwrap() {
        assert_eq!(row["count"], json!(0.0), "{row}");
    }
    let mine = setup
        .answer(lifecycle("2020-01-09", "2020-01-19", "day"))
        .await;
    assert_eq!(mine["results"][0]["count"], json!(4.0));
}

/// Saved as an insight and shown on a dashboard, a lifecycle query answers as it does on `/query/`.
#[tokio::test]
async fn saved_insights_and_dashboard_tiles() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let base = format!("/api/projects/{}", setup.project);
    let query = lifecycle("2020-01-09", "2020-01-19", "day");
    let (status, insight) = setup
        .call(
            Method::POST,
            &format!("{base}/insights/"),
            Some(json!({ "name": "Lifecycle", "query": { "kind": "InsightVizNode", "source": query } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{insight}");
    let id = insight["id"].as_i64().unwrap();
    let (_, computed) = setup
        .call(
            Method::GET,
            &format!("{base}/insights/{id}/?refresh=blocking"),
            None,
        )
        .await;
    let direct = setup.answer(query).await;
    assert_eq!(computed["result"], direct["results"]);

    let (_, dashboard) = setup
        .call(
            Method::POST,
            &format!("{base}/dashboards/"),
            Some(json!({ "name": "Growth" })),
        )
        .await;
    let dashboard = dashboard["id"].as_i64().unwrap();
    let (status, _) = setup
        .call(
            Method::PATCH,
            &format!("{base}/insights/{id}/"),
            Some(json!({ "dashboards": [dashboard] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, full) = setup
        .call(
            Method::GET,
            &format!("{base}/dashboards/{dashboard}/?refresh=true"),
            None,
        )
        .await;
    assert_eq!(full["tiles"][0]["insight"]["result"], direct["results"]);
}

/// What Oxtrail can't answer is refused by name, never ignored; each bound at its value and one past.
#[tokio::test]
async fn refusals_and_bounds() {
    let setup = Setup::new().await;
    let base = lifecycle("2020-01-09", "2020-01-19", "day");
    let with = |change: &dyn Fn(&mut Value)| {
        let mut query = base.clone();
        change(&mut query);
        query
    };
    assert_eq!(
        setup
            .refused(with(&|query| query["series"] = json!([])))
            .await,
        "Lifecycle insights require at least one series."
    );
    assert!(
        setup
            .refused(with(&|query| query["samplingFactor"] = json!(0.1)))
            .await
            .contains("samplingFactor")
    );
    setup
        .answer(with(&|query| query["samplingFactor"] = json!(1)))
        .await;
    assert_eq!(
        setup
            .refused(with(&|query| query["customAggregationTarget"] = json!(true)))
            .await,
        "Custom entity aggregation target is not supported for lifecycle insights without a data warehouse series."
    );
    assert_eq!(
        setup
            .refused(with(
                &|query| query["aggregation_group_type_index"] = json!(5)
            ))
            .await,
        "aggregation_group_type_index 5 isn't one of 0 to 4."
    );
    setup
        .answer(with(&|query| {
            query["aggregation_group_type_index"] = json!(4)
        }))
        .await;
    assert_eq!(
        setup
            .refused(with(
                &|query| query["series"][0]["kind"] = json!("ActionsNode")
            ))
            .await,
        "ActionsNode series aren't supported yet: use EventsNode."
    );
    assert!(
        setup
            .refused(with(&|query| query["properties"] =
                json!([{ "type": "cohort", "key": "id", "value": 1 }])))
            .await
            .starts_with("cohort properties aren't supported yet")
    );
    // `filterTestAccounts` is kept: a project has no test-account filters to apply.
    setup
        .answer(with(&|query| query["filterTestAccounts"] = json!(true)))
        .await;

    let series = |count: usize| {
        json!(vec![
            json!({ "kind": "EventsNode", "event": "$pageview" });
            count
        ])
    };
    setup
        .answer(with(&|query| query["series"] = series(50)))
        .await;
    assert_eq!(
        setup
            .refused(with(&|query| query["series"] = series(51)))
            .await,
        "A lifecycle query has 51 series; it can have at most 50."
    );

    // 50,000 hours from 2020-01-01T00:00 end at 2025-09-14T07:00.
    let hours = |to: &str| {
        let mut query = with(&|query| query["interval"] = json!("hour"));
        query["dateRange"] =
            json!({ "date_from": "2020-01-01T00:00:00Z", "date_to": to, "explicitDate": true });
        query
    };
    setup.answer(hours("2025-09-14T07:00:00Z")).await;
    assert_eq!(
        setup.refused(hours("2025-09-14T08:00:00Z")).await,
        "This range has more than 50000 hours: pick a longer interval or a shorter range."
    );
}
