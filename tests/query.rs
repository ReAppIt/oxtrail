//! `POST /api/projects/:id/query/` with `TrendsQuery`, on real events, in PostHog's response shapes.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::persons;
use serde_json::{Value, json};
use tower::ServiceExt;

/// 2026-01-01T00:00:00Z.
const T0: i64 = 1_767_225_600_000;
const DAY: i64 = 86_400_000;

struct Setup {
    app: Router,
    cookie: String,
    project: String,
}

impl Setup {
    /// Ann signed in, with one project holding the events below.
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
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: String::new(),
        };
        let (_, project) = setup
            .call("/api/projects/", json!({ "name": "Shop" }))
            .await;
        setup.project = project["id"].to_string();
        let id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();

        // (event, distinct_id, properties, day, minute)
        let events: &[(&str, &str, Value, i64, i64)] = &[
            (
                "$pageview",
                "user-2",
                json!({ "$browser": "Safari" }),
                -4,
                0,
            ),
            (
                "$pageview",
                "anon-1",
                json!({ "$browser": "Chrome", "price": 10 }),
                0,
                1,
            ),
            (
                "$identify",
                "user-1",
                json!({ "$anon_distinct_id": "anon-1", "$set": { "email": "ann@shop.example" } }),
                0,
                2,
            ),
            (
                "$pageview",
                "user-1",
                json!({ "$browser": "Chrome", "price": "20" }),
                0,
                3,
            ),
            ("$pageview", "user-2", json!({ "$browser": "Safari" }), 1, 0),
            ("signed_up", "user-1", json!({ "plan": "pro" }), 1, 5),
            (
                "$pageview",
                "user-3",
                json!({ "$browser": "Firefox", "$session_id": "s1" }),
                3,
                0,
            ),
            (
                "$pageview",
                "user-3",
                json!({ "$browser": "Firefox", "$session_id": "s1" }),
                3,
                1,
            ),
            ("$pageview", "user-1", json!({}), 3, 2),
            ("$pageview", "user-1", json!({ "$browser": "Chrome" }), 9, 0),
        ];
        let (writer, task) = EventWriter::start(db.clone(), 1_000);
        let batch = events
            .iter()
            .map(|(event, distinct_id, properties, day, minute)| {
                let mut properties = properties.as_object().unwrap().clone();
                let person = persons::prepare(event, &mut properties);
                let exception = oxtrail::errors::prepare(event, &mut properties);
                let at = T0 + day * DAY + minute * 60_000;
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: id,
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
        setup
    }

    async fn call(&self, path: &str, body: Value) -> (StatusCode, Value) {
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

    /// A trends query over 2026-01-01..07, merged with `extra`; returns the whole response.
    async fn trends(&self, series: Value, extra: Value) -> Value {
        let mut query = json!({
            "kind": "TrendsQuery",
            "series": series,
            "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-07" },
        });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let path = format!("/api/projects/{}/query/", self.project);
        let (status, body) = self.call(&path, json!({ "query": query })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn pageviews(math: &str) -> Value {
    json!([{ "kind": "EventsNode", "event": "$pageview", "name": "$pageview", "math": math }])
}

#[tokio::test]
async fn counts_per_day_in_posthogs_shape() {
    let setup = Setup::new().await;
    let body = setup.trends(pageviews("total"), json!({})).await;
    let row = &body["results"][0];
    assert_eq!(row["data"], json!([2, 1, 0, 3, 0, 0, 0]));
    assert_eq!(row["count"], json!(6.0));
    assert_eq!(row["labels"][0], "1-Jan-2026");
    assert_eq!(row["days"][6], "2026-01-07");
    assert_eq!(row["label"], "$pageview");
    assert_eq!(row["order"], 0);
    assert_eq!(row["custom_name"], Value::Null);
    assert_eq!(body["results"].as_array().unwrap().len(), 1);
    assert_eq!(body["timezone"], "UTC");
    assert_eq!(body["is_cached"], false);
    assert_eq!(body["hasMore"], false);
    assert_eq!(
        body["resolved_date_range"],
        json!({ "date_from": "2026-01-01T00:00:00Z", "date_to": "2026-01-07T23:59:59.999999Z", "read_from": null })
    );

    // Unique users: anon-1 became user-1, so day one has one person.
    let dau = setup.trends(pageviews("dau"), json!({})).await;
    assert_eq!(dau["results"][0]["data"], json!([1, 1, 0, 2, 0, 0, 0]));

    // Weekly actives: the 7 days ending each day; user-2's Dec 28 visit counts until Jan 3.
    let wau = setup.trends(pageviews("weekly_active"), json!({})).await;
    assert_eq!(wau["results"][0]["data"], json!([2, 2, 2, 3, 3, 3, 3]));

    // As in PostHog, events without a `$session_id` are one more session: `''`.
    let sessions = setup.trends(pageviews("unique_session"), json!({})).await;
    assert_eq!(sessions["results"][0]["data"], json!([1, 1, 0, 2, 0, 0, 0]));

    // A property sum is a float, and text holding a number counts.
    let revenue = setup
        .trends(
            json!([{ "kind": "EventsNode", "event": "$pageview", "math": "sum", "math_property": "price" }]),
            json!({}),
        )
        .await;
    assert_eq!(
        revenue["results"][0]["data"],
        json!([30.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])
    );

    // Two series: each is labelled by its event, a custom name kept apart.
    let both = setup
        .trends(
            json!([
                { "kind": "EventsNode", "event": "$pageview" },
                { "kind": "EventsNode", "event": "signed_up", "custom_name": "Sign-ups" }
            ]),
            json!({ "interval": "week" }),
        )
        .await;
    let rows = both["results"].as_array().unwrap();
    assert_eq!(rows[1]["label"], "signed_up");
    assert_eq!(rows[1]["custom_name"], "Sign-ups");
    assert_eq!(rows[1]["order"], 1);
    // 2026-01-01 is a Thursday: two weeks, starting on Sundays.
    assert_eq!(rows[0]["days"], json!(["2025-12-28", "2026-01-04"]));
    assert_eq!(rows[0]["labels"], json!(["1–3 Jan", "4–7 Jan"]));
    assert_eq!(rows[0]["data"], json!([3, 3]));
}

#[tokio::test]
async fn breakdowns_rank_values_and_fold_the_rest_into_other() {
    let setup = Setup::new().await;
    let body = setup
        .trends(
            pageviews("total"),
            json!({ "breakdownFilter": { "breakdown": "$browser", "breakdown_type": "event", "breakdown_limit": 2 } }),
        )
        .await;
    let rows = body["results"].as_array().unwrap();
    let values: Vec<&Value> = rows.iter().map(|row| &row["breakdown_value"]).collect();
    assert_eq!(
        values,
        [
            &json!("Chrome"),
            &json!("Firefox"),
            &json!("$$_posthog_breakdown_other_$$")
        ]
    );
    assert_eq!(rows[0]["label"], "Chrome");
    // Other holds Safari (Jan 2) and the visit without a browser (Jan 4).
    assert_eq!(rows[2]["data"], json!([0, 1, 0, 1, 0, 0, 0]));
    assert_eq!(body["hasMore"], true);

    // The list form, which PostHog's MCP server sends, answers arrays; no value is its own row.
    let body = setup
        .trends(
            pageviews("total"),
            json!({ "breakdownFilter": { "breakdowns": [{ "property": "$browser", "type": "event" }] } }),
        )
        .await;
    let values: Vec<&Value> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| &row["breakdown_value"])
        .collect();
    assert_eq!(
        values,
        [
            &json!(["Chrome"]),
            &json!(["Firefox"]),
            &json!(["Safari"]),
            &json!(["$$_posthog_breakdown_null_$$"])
        ]
    );
    assert_eq!(body["hasMore"], false);
}

#[tokio::test]
async fn filters_compare_and_totals() {
    let setup = Setup::new().await;
    let chrome = setup
        .trends(
            pageviews("total"),
            json!({ "properties": [{ "key": "$browser", "value": ["Chrome"], "operator": "exact", "type": "event" }] }),
        )
        .await;
    assert_eq!(chrome["results"][0]["data"], json!([2, 0, 0, 0, 0, 0, 0]));

    // A person filter follows merges: anon-1's visit belongs to Ann's person.
    let ann = setup
        .trends(
            pageviews("total"),
            json!({ "properties": [{ "key": "email", "value": "ann@shop.example", "operator": "exact", "type": "person" }] }),
        )
        .await;
    assert_eq!(ann["results"][0]["data"], json!([2, 0, 0, 1, 0, 0, 0]));

    let grouped = setup
        .trends(
            pageviews("total"),
            json!({ "properties": { "type": "OR", "values": [{ "type": "AND", "values": [
                { "key": "$browser", "operator": "icontains", "value": "fire", "type": "event" },
                { "key": "$session_id", "operator": "is_set", "type": "event" }
            ] }] } }),
        )
        .await;
    assert_eq!(grouped["results"][0]["data"], json!([0, 0, 0, 2, 0, 0, 0]));

    let compared = setup
        .trends(
            pageviews("total"),
            json!({ "compareFilter": { "compare": true } }),
        )
        .await;
    let rows = compared["results"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["compare_label"], "current");
    assert_eq!(rows[1]["compare_label"], "previous");
    assert_eq!(rows[1]["days"][0], "2025-12-25");
    assert_eq!(rows[1]["data"], json!([0, 0, 0, 1, 0, 0, 0]));
    assert_eq!(
        compared["resolved_compare_date_range"]["date_to"],
        "2025-12-31T23:59:59.999999Z"
    );

    let total = setup
        .trends(
            pageviews("dau"),
            json!({ "trendsFilter": { "display": "BoldNumber" } }),
        )
        .await;
    let row = &total["results"][0];
    assert_eq!(row["aggregated_value"], 3);
    assert_eq!(row["data"], json!([]));
    assert!(row.get("labels").is_none());

    let cumulative = setup
        .trends(
            pageviews("total"),
            json!({ "trendsFilter": { "display": "ActionsLineGraphCumulative" } }),
        )
        .await;
    assert_eq!(
        cumulative["results"][0]["data"],
        json!([2, 3, 3, 6, 6, 6, 6])
    );
    assert_eq!(cumulative["results"][0]["count"], json!(6.0));
}

/// A pattern filter with an empty list matches every event, whatever property it names, except that `icontains`
/// and `not_icontains` look for the text `[]`, as PostHog does.
#[tokio::test]
async fn pattern_filters_with_an_empty_list() {
    let setup = Setup::new().await;
    let operators = [
        "icontains",
        "not_icontains",
        "regex",
        "not_regex",
        "starts_with",
        "ends_with",
        "not_starts_with",
        "not_ends_with",
    ];
    let properties = [
        ("event", "price"),
        ("event", "$browser"),
        ("person", "email"),
        ("group", "tier"),
    ];
    for operator in operators {
        for (kind, key) in properties {
            for value in [json!([]), Value::Null] {
                let mut filter =
                    json!({ "key": key, "operator": operator, "value": value, "type": kind });
                if kind == "group" {
                    filter["group_type_index"] = json!(0);
                }
                let body = setup
                    .trends(pageviews("total"), json!({ "properties": [filter] }))
                    .await;
                let none = operator == "icontains" && value.is_array();
                let expected = if none { [0; 7] } else { [2, 1, 0, 3, 0, 0, 0] };
                assert_eq!(
                    body["results"][0]["data"],
                    json!(expected),
                    "{operator} {kind} {key} {value}"
                );
            }
        }
    }
}

/// Active users count a person once whichever of their distinct IDs was active, whether the statement
/// reads each event's person (person filters and breakdowns) or each distinct ID's once (the others).
#[tokio::test]
async fn persons_count_once_with_or_without_person_properties() {
    let setup = Setup::new().await;
    let rows = |body: &Value| -> Vec<(Value, Value)> {
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (row["breakdown_value"].clone(), row["data"].clone()))
            .collect()
    };
    let browser =
        json!({ "breakdownFilter": { "breakdown": "$browser", "breakdown_type": "event" } });
    // Day one's Chrome visits are anon-1's and user-1's: one person.
    let dau = setup.trends(pageviews("dau"), browser.clone()).await;
    assert_eq!(
        rows(&dau),
        [
            (json!("Chrome"), json!([1, 0, 0, 0, 0, 0, 0])),
            (json!("Firefox"), json!([0, 0, 0, 1, 0, 0, 0])),
            (json!("Safari"), json!([0, 1, 0, 0, 0, 0, 0])),
            (
                json!("$$_posthog_breakdown_null_$$"),
                json!([0, 0, 0, 1, 0, 0, 0])
            ),
        ]
    );
    let wau = setup
        .trends(pageviews("weekly_active"), browser.clone())
        .await;
    assert_eq!(
        rows(&wau),
        [
            (json!("Chrome"), json!([1, 1, 1, 1, 1, 1, 1])),
            (json!("Safari"), json!([1, 1, 1, 1, 1, 1, 1])),
            (json!("Firefox"), json!([0, 0, 0, 1, 1, 1, 1])),
            (
                json!("$$_posthog_breakdown_null_$$"),
                json!([0, 0, 0, 1, 1, 1, 1])
            ),
        ]
    );
    let mut total = browser.clone();
    total["trendsFilter"] = json!({ "display": "ActionsTable" });
    let table = setup.trends(pageviews("dau"), total).await;
    let totals: Vec<(Value, Value)> = table["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["breakdown_value"].clone(),
                row["aggregated_value"].clone(),
            )
        })
        .collect();
    assert_eq!(totals.len(), 4);
    assert!(
        totals.iter().all(|(_, value)| *value == json!(1)),
        "{totals:?}"
    );

    let ann = json!({ "properties": [{ "key": "email", "value": "ann@shop.example", "operator": "exact", "type": "person" }] });
    let filtered = setup.trends(pageviews("dau"), ann).await;
    assert_eq!(filtered["results"][0]["data"], json!([1, 0, 0, 1, 0, 0, 0]));
    let by_email = setup
        .trends(
            pageviews("dau"),
            json!({ "breakdownFilter": { "breakdown": "email", "breakdown_type": "person" } }),
        )
        .await;
    assert_eq!(
        rows(&by_email),
        [
            (json!("ann@shop.example"), json!([1, 0, 0, 1, 0, 0, 0])),
            (
                json!("$$_posthog_breakdown_null_$$"),
                json!([0, 1, 0, 1, 0, 0, 0])
            ),
        ]
    );
    let weekly_by_email = setup
        .trends(
            pageviews("weekly_active"),
            json!({ "breakdownFilter": { "breakdown": "email", "breakdown_type": "person" } }),
        )
        .await;
    assert_eq!(
        rows(&weekly_by_email)[0],
        (json!("ann@shop.example"), json!([1, 1, 1, 1, 1, 1, 1]))
    );
}

#[tokio::test]
async fn regex_patterns_up_to_1_kib() {
    let setup = Setup::new().await;
    let filter = |operator: &str, pattern: &str| json!({ "properties": [{ "key": "$browser", "operator": operator, "value": pattern, "type": "event" }] });
    // 1024 bytes, `é` taking two: matches Chrome only.
    let at_limit = format!("^Chr|{}", "é".repeat(1019 / 2)) + "z";
    assert_eq!(at_limit.len(), 1024);
    let chrome = setup
        .trends(pageviews("total"), filter("regex", &at_limit))
        .await;
    assert_eq!(chrome["results"][0]["data"], json!([2, 0, 0, 0, 0, 0, 0]));
    let others = setup
        .trends(pageviews("total"), filter("not_regex", &at_limit))
        .await;
    assert_eq!(others["results"][0]["data"], json!([0, 1, 0, 3, 0, 0, 0]));

    let too_long = format!("{at_limit}z");
    for operator in ["regex", "not_regex"] {
        let query = json!({ "kind": "TrendsQuery", "series": pageviews("total"),
            "properties": filter(operator, &too_long)["properties"] });
        let (status, body) = setup
            .call(
                &format!("/api/projects/{}/query/", setup.project),
                json!({ "query": query }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["type"], "validation_error");
        assert_eq!(
            body["detail"],
            "The regex for \"$browser\" is 1025 bytes; it can be at most 1024."
        );
    }
}

#[tokio::test]
async fn regex_patterns_compile_and_stop_at_4_kib_a_request() {
    let setup = Setup::new().await;
    let path = format!("/api/projects/{}/query/", setup.project);
    let regex = |operator: &str, value: Value| json!({ "key": "$browser", "operator": operator, "value": value, "type": "event" });
    let refusal = |detail: String| {
        (
            StatusCode::BAD_REQUEST,
            json!({ "type": "validation_error", "code": "invalid_input", "detail": detail, "attr": null }),
        )
    };
    let safari_or_firefox = setup
        .trends(
            pageviews("total"),
            json!({ "properties": [regex("regex", json!("^(Saf|Fire)"))] }),
        )
        .await;
    assert_eq!(
        safari_or_firefox["results"][0]["data"],
        json!([0, 1, 0, 2, 0, 0, 0])
    );

    // PostHog's own invalid examples, refused before Turso would answer NULL for them, also in a list.
    for (operator, value, bad) in [
        ("regex", json!("(unclosed"), "(unclosed"),
        ("not_regex", json!("^foo(?!bar).+"), "^foo(?!bar).+"),
        ("regex", json!(["^Chr", "^abc\\"]), "^abc\\"),
    ] {
        let query = json!({ "kind": "TrendsQuery", "series": pageviews("total"),
            "properties": [regex(operator, value)] });
        assert_eq!(
            setup.call(&path, json!({ "query": query })).await,
            refusal(format!("Invalid regular expression: '{bad}'")),
            "{operator}"
        );
    }

    // 4 KiB in all: across one query's filters, and across series that are separate statements.
    let chrome = format!("^Chr|{}", "z".repeat(1019));
    let filters = |count: usize| vec![regex("regex", json!(chrome)); count];
    let at_limit = setup
        .trends(pageviews("total"), json!({ "properties": filters(4) }))
        .await;
    assert_eq!(at_limit["results"][0]["data"], json!([2, 0, 0, 0, 0, 0, 0]));
    let series = json!([
        { "kind": "EventsNode", "event": "$pageview", "properties": filters(2) },
        { "kind": "EventsNode", "event": "$pageview", "properties": filters(2) },
    ]);
    let two = setup.trends(series.clone(), json!({})).await;
    assert_eq!(two["results"][1]["data"], json!([2, 0, 0, 0, 0, 0, 0]));
    let over = refusal(
        "The regex filters' patterns are 4097 bytes in all; one request can have at most 4096."
            .into(),
    );
    let mut five = filters(4);
    five.push(regex("not_regex", json!("z")));
    for query in [
        json!({ "kind": "TrendsQuery", "series": pageviews("total"), "properties": five }),
        json!({ "kind": "TrendsQuery", "series": series,
            "properties": [regex("regex", json!(["C"]))] }),
    ] {
        assert_eq!(setup.call(&path, json!({ "query": query })).await, over);
    }
}

#[tokio::test]
async fn the_mcp_paths_and_errors() {
    let setup = Setup::new().await;
    let query = json!({ "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview" }],
        "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-07" } });
    let (status, body) = setup
        .call(
            &format!("/api/environments/{}/query/", setup.project),
            json!({ "query": { "kind": "InsightVizNode", "source": query } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["count"], json!(6.0));

    for (path, query, detail) in [
        (
            "query/",
            json!({ "kind": "HogQLQuery", "query": "select 1" }),
            "HogQL",
        ),
        ("query/", json!({ "kind": "PathsQuery" }), "PathsQuery"),
        (
            "query/",
            json!({ "kind": "TrendsQuery", "series": [{ "kind": "ActionsNode", "id": 1 }] }),
            "ActionsNode",
        ),
        (
            "query/",
            json!({ "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "math": "sum" }] }),
            "needs a property",
        ),
        ("query/FunnelsQuery/", query.clone(), "mismatch"),
    ] {
        let (status, body) = setup
            .call(
                &format!("/api/projects/{}/{path}", setup.project),
                json!({ "query": query }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["type"], "validation_error");
        assert!(body["detail"].as_str().unwrap().contains(detail), "{body}");
    }
}

#[tokio::test]
async fn event_and_property_names() {
    let setup = Setup::new().await;
    let get = |path: String| {
        let setup = &setup;
        async move {
            let request = Request::get(path)
                .header(header::COOKIE, &setup.cookie)
                .body(Body::empty())
                .unwrap();
            let response = setup.app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        }
    };
    let names = |list: &Value| -> Vec<String> {
        list["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap().to_owned())
            .collect()
    };

    let events = get(format!(
        "/api/projects/{}/event_definitions/",
        setup.project
    ))
    .await;
    let mut seen = names(&events);
    seen.sort();
    assert_eq!(seen, ["$identify", "$pageview", "signed_up"]);
    let page = get(format!(
        "/api/projects/{}/event_definitions/?search=page&limit=1",
        setup.project
    ))
    .await;
    assert_eq!(names(&page), ["$pageview"]);
    assert_eq!(page["next"], Value::Null);

    let properties = get(format!(
        "/api/projects/{}/property_definitions/?type=event",
        setup.project
    ))
    .await;
    let seen = names(&properties);
    for name in ["$browser", "$session_id", "price", "plan"] {
        assert!(seen.contains(&name.to_owned()), "{seen:?}");
    }
    assert!(!seen.contains(&"$set".to_owned()));
    let price = properties["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "price")
        .unwrap();
    assert_eq!(price["is_numerical"], true);

    let people = get(format!(
        "/api/projects/{}/property_definitions/?type=person",
        setup.project
    ))
    .await;
    assert!(names(&people).contains(&"email".to_owned()), "{people}");
}
