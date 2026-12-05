//! Ported from PostHog's `products/product_analytics/backend/hogql_queries/stickiness/test/test_stickiness_query_runner.py` (MIT).
//! Stickiness queries over events sent through `/batch/`, compared answer by answer.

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

/// `$pageview`s of each person at the given times with their properties, sent oldest first.
fn pageviews(data: &[(&str, &[&str], Value)]) -> Vec<Value> {
    let mut events: Vec<Value> = data
        .iter()
        .flat_map(|(id, times, properties)| {
            times
                .iter()
                .map(move |time| event("$pageview", id, time, properties.clone()))
        })
        .collect();
    events.sort_by(|a, b| a["timestamp"].as_str().cmp(&b["timestamp"].as_str()));
    events
}

/// The days of January 2020 from `first` to `last`, at noon.
fn noons(days: &[u32]) -> Vec<String> {
    days.iter()
        .map(|day| format!("2020-01-{day:02}T12:00:00Z"))
        .collect()
}

/// PostHog's `_create_test_events`: p1 views and leaves daily from the 11th to the 19th, p2 every other day.
fn test_events() -> Vec<Value> {
    let p1 = json!({ "$browser": "Chrome", "prop": 10, "bool_field": true, "$groups": { "organization": "org:1" }, "$set": { "name": "p1" } });
    let p2 = json!({ "$browser": "Firefox", "prop": 10, "bool_field": false, "$groups": { "organization": "org:1" }, "$set": { "name": "p2" } });
    let mut events = Vec::new();
    for name in ["$pageview", "$pageleave"] {
        for time in noons(&[11, 12, 13, 14, 15, 16, 17, 18, 19]) {
            events.push(event(name, "p1", &time, p1.clone()));
        }
        for time in noons(&[11, 13, 15, 17, 19]) {
            events.push(event(name, "p2", &time, p2.clone()));
        }
    }
    events.sort_by(|a, b| a["timestamp"].as_str().cmp(&b["timestamp"].as_str()));
    events
}

/// PostHog's `_get_query`: `$pageview` by day from the 11th to the 20th unless `change` says otherwise.
fn stickiness(change: impl FnOnce(&mut Value)) -> Value {
    let mut query = json!({
        "kind": "StickinessQuery",
        "series": [{ "kind": "EventsNode", "event": "$pageview" }],
        "dateRange": { "date_from": "2020-01-11", "date_to": "2020-01-20" },
        "interval": "day",
    });
    change(&mut query);
    query
}

fn range(query: &mut Value, from: &str, to: &str) {
    query["dateRange"]["date_from"] = json!(from);
    query["dateRange"]["date_to"] = json!(to);
}

/// `n day`, `n days`, … for `1..=count`, with ` or more` when cumulative.
fn labels(interval: &str, count: usize, more: &str) -> Vec<String> {
    (1..=count)
        .map(|n| format!("{n} {interval}{}{more}", if n == 1 { "" } else { "s" }))
        .collect()
}

fn data(answer: &Value, row: usize) -> Vec<i64> {
    answer["results"][row]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_i64().unwrap())
        .collect()
}

/// `test_days`, `test_count`, `test_labels` and `test_interval_day`: the whole answer of the default query.
#[tokio::test]
async fn by_day_answers_as_posthog() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let answer = setup.answer(stickiness(|_| {})).await;
    assert_eq!(
        answer["results"],
        json!([{
            "count": 2,
            "data": [0, 0, 0, 0, 1, 0, 0, 0, 1, 0],
            "days": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            "order": 0,
            "custom_name": null,
            "label": "$pageview",
            "labels": labels("day", 10, ""),
        }])
    );
    assert_eq!(
        answer["resolved_date_range"],
        json!({ "date_from": "2020-01-11T00:00:00Z", "date_to": "2020-01-20T23:59:59.999999Z", "read_from": null })
    );
    assert_eq!(answer["resolved_compare_date_range"], Value::Null);
    assert_eq!(answer["action_names"], json!({}));
}

/// `test_interval_hour`, `test_interval_week`, `test_interval_month`, and `test_interval_full_weeks` with its
/// frozen clock's dates: the answer has one number per interval the range spans.
#[tokio::test]
async fn hours_weeks_and_months() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let answer = setup
        .answer(stickiness(|query| {
            query["interval"] = json!("hour");
            range(query, "2020-01-11", "2020-01-12");
        }))
        .await;
    let mut hours = vec![0; 25];
    hours[0] = 2;
    assert_eq!(data(&answer, 0), hours);
    assert_eq!(
        answer["results"][0]["labels"],
        json!(labels("hour", 25, ""))
    );
    assert_eq!(
        answer["results"][0]["days"],
        json!((1..=25).collect::<Vec<_>>())
    );

    let answer = setup
        .answer(stickiness(|query| query["interval"] = json!("week")))
        .await;
    assert_eq!(data(&answer, 0), [0, 0, 2]);
    assert_eq!(
        answer["results"][0]["labels"],
        json!(["1 week", "2 weeks", "3 weeks"])
    );

    let answer = setup
        .answer(stickiness(|query| {
            query["interval"] = json!("week");
            range(query, "2019-12-24", "2020-01-23");
        }))
        .await;
    assert_eq!(data(&answer, 0), [0, 0, 2, 0, 0]);

    let answer = setup
        .answer(stickiness(|query| query["interval"] = json!("month")))
        .await;
    assert_eq!(data(&answer, 0), [2]);
    assert_eq!(answer["results"][0]["labels"], json!(["1 month"]));
}

/// `test_interval_2_day` and `test_interval_2_day_filtering`: `intervalCount` groups days counted back from the end.
#[tokio::test]
async fn interval_count_groups_intervals_back_from_the_end() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let answer = setup
        .answer(stickiness(|query| query["intervalCount"] = json!(2)))
        .await;
    assert_eq!(data(&answer, 0), [0, 0, 0, 0, 2]);
    assert_eq!(answer["results"][0]["labels"], json!(labels("day", 5, "")));
    assert_eq!(answer["results"][0]["days"], json!([1, 2, 3, 4, 5]));

    let setup = Setup::new().await;
    setup
        .send(pageviews(&[
            (
                "p1",
                &strs(&noons(&[11, 12, 13, 14, 15, 16, 17, 18, 19])),
                json!({}),
            ),
            ("p2", &strs(&noons(&[11, 13, 15])), json!({})),
        ]))
        .await;
    let answer = setup
        .answer(stickiness(|query| query["intervalCount"] = json!(2)))
        .await;
    assert_eq!(data(&answer, 0), [0, 0, 1, 0, 1]);
}

/// `intervalCount` by month counts whole months back from `date_to`, as ClickHouse's `age` does.
#[tokio::test]
async fn interval_count_by_month_counts_whole_months() {
    let setup = Setup::new().await;
    setup
        .send(pageviews(&[
            // 2020-03-20T12:00 is less than a month before 2020-04-20T10:00; 2020-03-20T09:00 is more.
            (
                "p1",
                &["2020-03-20T12:00:00Z", "2020-04-20T09:00:00Z"],
                json!({}),
            ),
            (
                "p2",
                &["2020-03-20T09:00:00Z", "2020-04-20T09:00:00Z"],
                json!({}),
            ),
        ]))
        .await;
    let answer = setup
        .answer(stickiness(|query| {
            query["interval"] = json!("month");
            query["intervalCount"] = json!(1);
            query["dateRange"] = json!({ "date_from": "2020-02-01T00:00:00Z", "date_to": "2020-04-20T10:00:00Z", "explicitDate": true });
        }))
        .await;
    // Three months span the range: p1's two events fall in one month back from the end, p2's in two.
    assert_eq!(data(&answer, 0), [1, 1, 0]);
}

fn strs(texts: &[String]) -> Vec<&str> {
    texts.iter().map(String::as_str).collect()
}

/// `test_property_filtering`, `test_event_filtering` and `test_any_event`.
#[tokio::test]
async fn filters_and_all_events() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let chrome =
        json!([{ "type": "event", "key": "$browser", "value": "Chrome", "operator": "exact" }]);
    let only_p1 = [0, 0, 0, 0, 0, 0, 0, 0, 1, 0];
    let answer = setup
        .answer(stickiness(|query| query["properties"] = chrome.clone()))
        .await;
    assert_eq!(data(&answer, 0), only_p1);
    let answer = setup
        .answer(stickiness(|query| {
            query["series"][0]["properties"] = chrome.clone()
        }))
        .await;
    assert_eq!(data(&answer, 0), only_p1);
    let person = json!([{ "type": "person", "key": "name", "value": "p1", "operator": "exact" }]);
    let answer = setup
        .answer(stickiness(|query| query["properties"] = person))
        .await;
    assert_eq!(data(&answer, 0), only_p1, "a person filter");

    let answer = setup
        .answer(stickiness(|query| {
            query["series"] = json!([{ "kind": "EventsNode", "event": null }])
        }))
        .await;
    assert_eq!(answer["results"][0]["label"], "All events");
    assert_eq!(data(&answer, 0), [0, 0, 0, 0, 1, 0, 0, 0, 1, 0]);

    // Each series is a row, in order, with its own name.
    let answer = setup
        .answer(stickiness(|query| {
            query["series"] = json!([
                { "kind": "EventsNode", "event": "$pageview", "custom_name": "Views" },
                { "kind": "EventsNode", "event": "$pageleave", "properties": chrome.clone() },
            ])
        }))
        .await;
    assert_eq!(answer["results"][0]["custom_name"], "Views");
    assert_eq!(answer["results"][1]["order"], 1);
    assert_eq!(answer["results"][1]["label"], "$pageleave");
    assert_eq!(data(&answer, 1), only_p1);
}

/// `test_compare` and `test_compare_to`: the current period, then the previous one, for each series.
#[tokio::test]
async fn compare_with_the_previous_period() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let answer = setup
        .answer(stickiness(|query| {
            query["compareFilter"] = json!({ "compare": true })
        }))
        .await;
    assert_eq!(
        answer["results"],
        json!([
            { "count": 2, "data": [0, 0, 0, 0, 1, 0, 0, 0, 1, 0], "days": (1..=10).collect::<Vec<_>>(), "order": 0,
              "custom_name": null, "label": "$pageview", "labels": labels("day", 10, ""), "compare": true,
              "compare_label": "current" },
            { "count": 0, "data": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "days": (1..=10).collect::<Vec<_>>(), "order": 0,
              "custom_name": null, "label": "$pageview", "labels": labels("day", 10, ""), "compare": true,
              "compare_label": "previous" },
        ])
    );

    let answer = setup
        .answer(stickiness(|query| {
            range(query, "2020-01-12", "2020-01-20");
            query["compareFilter"] = json!({ "compare": true, "compare_to": "-1d" });
        }))
        .await;
    assert_eq!(answer["results"][0]["count"], 2);
    assert_eq!(data(&answer, 0), [0, 0, 0, 1, 0, 0, 0, 1, 0]);
    assert_eq!(answer["results"][1]["count"], 2);
    assert_eq!(answer["results"][1]["compare_label"], "previous");
    assert_eq!(data(&answer, 1), [0, 0, 0, 0, 1, 0, 0, 0, 1]);
}

/// `test_days_of_week_restricts_days_active` and `test_days_of_week_filters_compare_previous_period`.
#[tokio::test]
async fn days_of_the_week() {
    let setup = Setup::new().await;
    setup
        .send(pageviews(&[(
            "p1",
            // Monday, Tuesday, Saturday; then the Monday and Tuesday a week before.
            &[
                "2020-01-06T12:00:00Z",
                "2020-01-07T12:00:00Z",
                "2020-01-13T12:00:00Z",
                "2020-01-14T12:00:00Z",
                "2020-01-18T12:00:00Z",
            ],
            json!({}),
        )]))
        .await;
    for (days, expected) in [
        (json!([1, 2]), [0, 1, 0, 0, 0, 0, 0]),
        (json!([]), [0, 0, 1, 0, 0, 0, 0]),
        (json!([1, 2, 3, 4, 5, 6, 7]), [0, 0, 1, 0, 0, 0, 0]),
        (json!([6, 6]), [1, 0, 0, 0, 0, 0, 0]),
    ] {
        let answer = setup
            .answer(stickiness(|query| {
                range(query, "2020-01-13", "2020-01-19");
                query["dateRange"]["daysOfWeek"] = days.clone();
            }))
            .await;
        assert_eq!(data(&answer, 0), expected, "{days}");
    }
    let answer = setup
        .answer(stickiness(|query| {
            range(query, "2020-01-13", "2020-01-19");
            query["dateRange"]["daysOfWeek"] = json!([3]);
            query["compareFilter"] = json!({ "compare": true });
        }))
        .await;
    assert_eq!(answer["results"][0]["count"], 0);
    let answer = setup
        .answer(stickiness(|query| {
            range(query, "2020-01-14", "2020-01-20");
            query["dateRange"]["daysOfWeek"] = json!([1]);
            query["compareFilter"] = json!({ "compare": true });
        }))
        .await;
    assert_eq!(answer["results"][0]["count"], 0, "no Monday after the 13th");
    assert_eq!(answer["results"][1]["count"], 1);
    assert_eq!(data(&answer, 1)[0], 1);
}

/// `test_criteria`: which (actor, interval) pairs count, by their number of events.
#[tokio::test]
async fn criteria_on_events_per_interval() {
    let setup = Setup::new().await;
    let times = |days: &[u32]| noons(days);
    setup
        .send(pageviews(&[
            (
                "p1",
                &strs(&times(&[11, 11, 13, 13, 15, 15, 17, 17, 17, 19])),
                json!({}),
            ),
            ("p2", &strs(&times(&[12, 12, 13, 13, 19])), json!({})),
        ]))
        .await;
    let criteria = |from: &str, operator: &str, value: i64| {
        stickiness(|query| {
            range(query, from, "2020-01-20");
            query["stickinessFilter"] =
                json!({ "stickinessCriteria": { "operator": operator, "value": value } });
        })
    };
    let answer = setup.answer(criteria("2020-01-12", "gte", 2)).await;
    assert_eq!(answer["results"][0]["count"], 2);
    assert_eq!(data(&answer, 0), [0, 1, 1, 0, 0, 0, 0, 0, 0]);
    let answer = setup.answer(criteria("2020-01-12", "lte", 1)).await;
    assert_eq!(data(&answer, 0), [2, 0, 0, 0, 0, 0, 0, 0, 0]);
    let answer = setup.answer(criteria("2020-01-11", "exact", 2)).await;
    assert_eq!(data(&answer, 0), [0, 1, 1, 0, 0, 0, 0, 0, 0, 0]);
}

/// `test_group_aggregations` and `test_hogql_aggregations`: groups are actors; HogQL is refused.
#[tokio::test]
async fn groups_count_as_actors() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let answer = setup
        .answer(stickiness(|query| {
            query["series"] = json!([{ "kind": "EventsNode", "event": "$pageview", "math": "unique_group", "math_group_type_index": 0 }]);
        }))
        .await;
    assert_eq!(data(&answer, 0), [0, 0, 0, 0, 0, 0, 0, 0, 1, 0]);
    // Other maths count persons, as PostHog's runner does.
    let answer = setup
        .answer(stickiness(|query| {
            query["series"][0]["math"] = json!("dau")
        }))
        .await;
    assert_eq!(data(&answer, 0), [0, 0, 0, 0, 1, 0, 0, 0, 1, 0]);
    assert_eq!(
        setup
            .refused(stickiness(|query| {
                query["series"][0]["math"] = json!("hogql");
                query["series"][0]["math_hogql"] = json!("e.properties.prop");
            }))
            .await,
        "`math_hogql` isn't supported: Oxtrail doesn't run HogQL."
    );
}

/// The cumulative tests: each number counts the actors active in at least that many intervals.
#[tokio::test]
async fn cumulative() {
    let cumulative = |from: &str, to: &str| {
        stickiness(|query| {
            range(query, from, to);
            query["stickinessFilter"] = json!({ "computedAs": "cumulative" });
        })
    };
    let setup = Setup::new().await;
    let answer = setup.answer(cumulative("2020-01-11", "2020-01-13")).await;
    assert_eq!(
        data(&answer, 0),
        [0, 0, 0],
        "test_cumulative_stickiness_zero_days"
    );
    assert_eq!(
        answer["results"][0]["labels"],
        json!(labels("day", 3, " or more"))
    );

    setup
        .send(pageviews(&[
            (
                "p1",
                &strs(&noons(&[11, 12, 13])),
                json!({ "browser": "Chrome" }),
            ),
            (
                "p2",
                &strs(&noons(&[11, 12])),
                json!({ "browser": "Safari" }),
            ),
            ("p3", &strs(&noons(&[11])), json!({})),
        ]))
        .await;
    let answer = setup.answer(cumulative("2020-01-11", "2020-01-13")).await;
    assert_eq!(data(&answer, 0), [3, 2, 1]);
    assert_eq!(answer["results"][0]["count"], 3);

    let mut chrome = cumulative("2020-01-11", "2020-01-13");
    chrome["properties"] =
        json!([{ "type": "event", "key": "browser", "value": "Chrome", "operator": "exact" }]);
    assert_eq!(data(&setup.answer(chrome).await, 0), [1, 1, 1]);

    let setup = Setup::new().await;
    setup
        .send(pageviews(&[
            (
                "p1",
                &[
                    "2020-01-11T12:00:00Z",
                    "2020-01-11T13:00:00Z",
                    "2020-01-11T14:00:00Z",
                ],
                json!({}),
            ),
            (
                "p2",
                &["2020-01-11T12:00:00Z", "2020-01-11T13:00:00Z"],
                json!({}),
            ),
        ]))
        .await;
    let mut hours = cumulative("2020-01-11T12:00:00Z", "2020-01-11T14:00:00Z");
    hours["interval"] = json!("hour");
    let answer = setup.answer(hours).await;
    assert_eq!(data(&answer, 0), [2, 2, 1]);
    assert_eq!(
        answer["results"][0]["labels"],
        json!(labels("hour", 3, " or more"))
    );

    let setup = Setup::new().await;
    setup
        .send(pageviews(&[
            ("p1", &strs(&noons(&[11, 11, 12, 12, 13])), json!({})),
            ("p2", &strs(&noons(&[11, 11, 12])), json!({})),
            ("p3", &strs(&noons(&[11])), json!({})),
        ]))
        .await;
    let mut criteria = cumulative("2020-01-11", "2020-01-13");
    criteria["stickinessFilter"]["stickinessCriteria"] = json!({ "operator": "gte", "value": 2 });
    assert_eq!(data(&setup.answer(criteria).await, 0), [2, 1, 0]);
}

/// A project's stickiness reads its own events only.
#[tokio::test]
async fn one_project_cant_read_anothers_events() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let (other, _) = setup.another_project("Blog").await;
    let (status, answer) = setup.query_in(&other, stickiness(|_| {})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data(&answer, 0), [0; 10]);
    assert_eq!(
        data(&setup.answer(stickiness(|_| {})).await, 0),
        [0, 0, 0, 0, 1, 0, 0, 0, 1, 0]
    );
}

/// Saved as an insight and shown on a dashboard, a stickiness query answers as it does on `/query/`.
#[tokio::test]
async fn saved_insights_and_dashboard_tiles() {
    let setup = Setup::new().await;
    setup.send(test_events()).await;
    let base = format!("/api/projects/{}", setup.project);
    let query = stickiness(|_| {});
    let (status, insight) = setup
        .call(
            Method::POST,
            &format!("{base}/insights/"),
            Some(json!({ "name": "Stickiness", "query": { "kind": "InsightVizNode", "source": query }, "dashboards": [] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{insight}");
    let id = insight["id"].as_i64().unwrap();
    let direct = setup.answer(query).await;
    let (_, computed) = setup
        .call(
            Method::GET,
            &format!("{base}/insights/{id}/?refresh=blocking"),
            None,
        )
        .await;
    assert_eq!(computed["result"], direct["results"]);
    let (_, dashboard) = setup
        .call(
            Method::POST,
            &format!("{base}/dashboards/"),
            Some(json!({ "name": "Growth" })),
        )
        .await;
    let dashboard = dashboard["id"].as_i64().unwrap();
    setup
        .call(
            Method::PATCH,
            &format!("{base}/insights/{id}/"),
            Some(json!({ "dashboards": [dashboard] })),
        )
        .await;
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
    assert_eq!(
        setup
            .refused(stickiness(|query| query["series"] = json!([])))
            .await,
        "Stickiness insights require at least one series."
    );
    assert!(
        setup
            .refused(stickiness(|query| query["samplingFactor"] = json!(0.5)))
            .await
            .contains("samplingFactor")
    );
    assert_eq!(
        setup
            .refused(stickiness(
                |query| query["series"][0]["kind"] = json!("ActionsNode")
            ))
            .await,
        "ActionsNode series aren't supported yet: use EventsNode."
    );
    assert!(
        setup
            .refused(stickiness(
                |query| query["properties"] = json!([{ "type": "hogql", "key": "1 = 1" }])
            ))
            .await
            .starts_with("hogql properties aren't supported yet")
    );
    setup
        .answer(stickiness(|query| {
            query["filterTestAccounts"] = json!(true)
        }))
        .await;
    let group = |index: i64| {
        stickiness(move |query| {
            query["series"][0]["math"] = json!("unique_group");
            query["series"][0]["math_group_type_index"] = json!(index);
        })
    };
    setup.answer(group(4)).await;
    assert_eq!(
        setup.refused(group(5)).await,
        "math_group_type_index 5 isn't one of 0 to 4."
    );

    let count = |count: i64| stickiness(move |query| query["intervalCount"] = json!(count));
    setup.answer(count(1)).await;
    setup.answer(count(365)).await;
    assert_eq!(
        setup.refused(count(366)).await,
        "`intervalCount` is 366; it can be 1 to 365."
    );
    assert_eq!(
        setup.refused(count(0)).await,
        "`intervalCount` is 0; it can be 1 to 365."
    );

    let criteria = |operator: &str, value: i64| {
        let operator = operator.to_owned();
        stickiness(move |query| {
            query["stickinessFilter"] =
                json!({ "stickinessCriteria": { "operator": operator, "value": value } });
        })
    };
    setup.answer(criteria("gte", 1)).await;
    setup.answer(criteria("lte", 1_000_000)).await;
    assert_eq!(
        setup.refused(criteria("lte", 1_000_001)).await,
        "The stickiness criteria's value is 1000001; it can be 1 to 1000000."
    );
    assert_eq!(
        setup.refused(criteria("gte", 0)).await,
        "The stickiness criteria's value is 0; it can be 1 to 1000000."
    );
    assert_eq!(
        setup.refused(criteria("gt", 2)).await,
        "The stickiness criteria's operator `gt` isn't one of gte, lte or exact."
    );
    for day in [0, 8] {
        assert_eq!(
            setup
                .refused(stickiness(
                    |query| query["dateRange"]["daysOfWeek"] = json!([1, day])
                ))
                .await,
            format!("`daysOfWeek` holds {day}; days are 1 (Monday) to 7 (Sunday).")
        );
    }

    let series = |count: usize| {
        json!(vec![
            json!({ "kind": "EventsNode", "event": "$pageview" });
            count
        ])
    };
    setup
        .answer(stickiness(|query| query["series"] = series(50)))
        .await;
    assert_eq!(
        setup
            .refused(stickiness(|query| query["series"] = series(51)))
            .await,
        "A stickiness query has 51 series; it can have at most 50."
    );

    // 50,000 hours from 2020-01-01T00:00 end at 2025-09-14T07:00.
    let hours = |to: &str| {
        let to = to.to_owned();
        stickiness(move |query| {
            query["interval"] = json!("hour");
            query["dateRange"] =
                json!({ "date_from": "2020-01-01T00:00:00Z", "date_to": to, "explicitDate": true });
        })
    };
    setup.answer(hours("2025-09-14T07:00:00Z")).await;
    assert_eq!(
        setup.refused(hours("2025-09-14T08:00:00Z")).await,
        "This range has more than 50000 hours: pick a longer interval or a shorter range."
    );
}
