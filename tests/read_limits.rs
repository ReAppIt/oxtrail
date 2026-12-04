//! The read side's bounds (docs/compat/query.md "Limits"): a request at a bound answers, one past it answers 400.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::{EventWriter, NewEvent};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Setup {
    app: Router,
    cookie: String,
    project: String,
}

impl Setup {
    /// Ann signed in, with one project holding a few pageviews of two browsers from the last hour, 201 `tick` events
    /// of one person from the last four hours (`n` 0 to 200), and a `tock` from each of 3,126 people (`n` 0 to 3125).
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
            .call(
                Method::POST,
                "/api/projects/",
                Some(json!({ "name": "Shop" })),
            )
            .await;
        setup.project = project["id"].to_string();
        let id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
        let now = jiff::Timestamp::now().as_millisecond();
        let (writer, task) = EventWriter::start(db.clone(), 4_000);
        let pageviews = (0..6).map(|n: i64| {
            let browser = if n % 2 == 0 { "Chrome" } else { "Safari" };
            let properties = json!({ "$browser": browser, "$session_id": format!("s{n}"),
                "$current_url": format!("https://shop.example/p/{n}") });
            (
                "$pageview",
                format!("u{n}"),
                properties,
                now - (n + 1) * 60_000,
            )
        });
        let ticks =
            (0..=200).map(|n: i64| ("tick", "t".to_owned(), json!({ "n": n }), now - n * 60_000));
        let tocks =
            (0..=3125).map(|n: i64| ("tock", format!("k{n}"), json!({ "n": n }), now - 60_000));
        let batch = pageviews
            .chain(ticks)
            .chain(tocks)
            .map(|(event, distinct_id, properties, at)| {
                let mut properties = properties.as_object().unwrap().clone();
                let person = oxtrail::persons::prepare(event, &mut properties);
                let exception = oxtrail::errors::prepare(event, &mut properties);
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: id,
                    event: event.to_owned(),
                    distinct_id,
                    timestamp_ms: at,
                    received_at_ms: now,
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

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// `query` posted to the query endpoint.
    async fn query(&self, query: Value) -> (StatusCode, Value) {
        let path = format!("/api/projects/{}/query/", self.project);
        self.call(Method::POST, &path, Some(json!({ "query": query })))
            .await
    }

    async fn logs(&self, body: Value) -> (StatusCode, Value) {
        let path = format!("/api/projects/{}/logs/query/", self.project);
        self.call(Method::POST, &path, Some(json!({ "query": body })))
            .await
    }

    async fn events(&self, properties: &Value) -> (StatusCode, Value) {
        let encoded: String =
            form_urlencoded::byte_serialize(properties.to_string().as_bytes()).collect();
        let path = format!(
            "/api/projects/{}/events/?properties={encoded}",
            self.project
        );
        self.call(Method::GET, &path, None).await
    }
}

/// The error text of a 400 answer, in either of the shapes the endpoints use.
#[track_caller]
fn refusal((status, body): (StatusCode, Value)) -> String {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let text = body.get("detail").or_else(|| body.get("error"));
    text.and_then(Value::as_str).unwrap_or_default().to_owned()
}

#[track_caller]
fn answered((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn pageviews() -> Value {
    json!([{ "kind": "EventsNode", "event": "$pageview" }])
}

fn trends(extra: Value) -> Value {
    let mut query = json!({ "kind": "TrendsQuery", "series": pageviews(), "dateRange": { "date_from": "-1d" } });
    query
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    query
}

fn funnel(extra: Value) -> Value {
    let mut query = json!({ "kind": "FunnelsQuery", "dateRange": { "date_from": "-1d" },
        "series": [{ "kind": "EventsNode", "event": "$pageview" }, { "kind": "EventsNode", "event": "purchase" }] });
    query
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    query
}

fn exact(key: &str, values: usize) -> Value {
    let values: Vec<String> = (0..values).map(|n| format!("v{n}")).collect();
    json!({ "key": key, "type": "event", "operator": "exact", "value": values })
}

/// `depth` groups, each inside the one before.
fn nested(depth: usize) -> Value {
    (0..depth).fold(
        json!({ "key": "$browser", "value": "Chrome" }),
        |inner, _| json!({ "type": "AND", "values": [inner] }),
    )
}

/// A formula of `bytes` bytes.
fn padded(bytes: usize) -> String {
    format!("{}A", " ".repeat(bytes - 1))
}

/// Runs `test` on the server's runtime: a debug build needs more stack than a test thread has for some allowed requests.
fn on_server(test: impl Future<Output = ()> + Send + 'static) {
    let runtime = oxtrail::runtime().unwrap();
    runtime.block_on(runtime.spawn(test)).unwrap();
}

#[test]
fn every_list_answers_at_its_bound_and_400_past_it() {
    on_server(every_list());
}

async fn every_list() {
    let setup = Setup::new().await;
    let series = |count: usize| trends(json!({ "series": vec![pageviews()[0].clone(); count] }));
    answered(setup.query(series(50)).await);
    assert_eq!(
        refusal(setup.query(series(51)).await),
        "A trends query has 51 series; it can have at most 50."
    );
    let formulas = |count: usize| {
        let nodes: Vec<Value> = (0..count).map(|_| json!({ "formula": "A" })).collect();
        trends(json!({ "trendsFilter": { "formulaNodes": nodes } }))
    };
    answered(setup.query(formulas(50)).await);
    assert_eq!(
        refusal(setup.query(formulas(51)).await),
        "The query has 51 formulas; it can have at most 50."
    );
    let formula = |text: String| trends(json!({ "trendsFilter": { "formula": text } }));
    answered(setup.query(formula(padded(1024))).await);
    assert_eq!(
        refusal(setup.query(formula(padded(1025))).await),
        "The formula is 1025 bytes; a formula can have at most 1024."
    );
    let brackets = |depth: usize| formula(format!("{}A{}", "(".repeat(depth), ")".repeat(depth)));
    answered(setup.query(brackets(100)).await);
    assert!(
        refusal(setup.query(brackets(101)).await).contains("a formula can nest at most 100 levels")
    );
    // A chain of 128 letters is 256 nodes; a negated first letter is one more.
    let chain = vec!["A"; 128].join("+");
    answered(setup.query(formula(chain.clone())).await);
    assert!(
        refusal(setup.query(formula(format!("-{chain}"))).await)
            .contains("has 257 numbers, letters and operators; a formula can have at most 256")
    );

    let filters = |filters: Vec<Value>| trends(json!({ "properties": filters }));
    answered(setup.query(filters(vec![exact("plan", 100)])).await);
    assert_eq!(
        refusal(setup.query(filters(vec![exact("plan", 101)])).await),
        "The filter on \"plan\" has 101 values; a filter can have at most 100."
    );
    answered(setup.query(filters(vec![exact("plan", 1); 200])).await);
    assert_eq!(
        refusal(setup.query(filters(vec![exact("plan", 1); 201])).await),
        "The request has 201 property filters; one request can have at most 200."
    );
    let values = |extra: usize| {
        let mut all = vec![exact("plan", 100); 10];
        all.extend(vec![exact("plan", 1); extra]);
        filters(all)
    };
    answered(setup.query(values(0)).await);
    assert_eq!(
        refusal(setup.query(values(1)).await),
        "The request's property filters compare with 1001 values in all; one request can have at most 1000."
    );
    answered(
        setup
            .query(trends(json!({ "properties": nested(4) })))
            .await,
    );
    assert_eq!(
        refusal(
            setup
                .query(trends(json!({ "properties": nested(5) })))
                .await
        ),
        "Property groups nest 5 deep; they can nest at most 4."
    );

    let limit = |limit: usize| json!({ "breakdownFilter": { "breakdown": "$browser", "breakdown_limit": limit } });
    let past = "`breakdown_limit` is 10001; it can be at most 10000.";
    answered(setup.query(trends(limit(10_000))).await);
    assert_eq!(refusal(setup.query(trends(limit(10_001))).await), past);
    answered(setup.query(funnel(limit(10_000))).await);
    assert_eq!(refusal(setup.query(funnel(limit(10_001))).await), past);
    let retention = |extra: Value| {
        let mut query = json!({ "kind": "RetentionQuery", "dateRange": { "date_from": "-7d" },
            "retentionFilter": { "period": "Day", "totalIntervals": 7 } });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        query
    };
    answered(setup.query(retention(limit(10_000))).await);
    assert_eq!(refusal(setup.query(retention(limit(10_001))).await), past);

    // Hourly buckets: 40 series of 25,000 is a million numbers; with compare, twice that.
    let cells = |extra: Value| {
        let mut query = trends(
            json!({ "series": vec![pageviews()[0].clone(); 40], "interval": "hour",
            "dateRange": { "date_from": "2024-01-01T00:00:00Z", "date_to": "2026-11-07T15:00:00Z" } }),
        );
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        query
    };
    answered(setup.query(cells(json!({}))).await);
    let refused = refusal(
        setup
            .query(cells(json!({ "compareFilter": { "compare": true } })))
            .await,
    );
    assert!(
        refused.starts_with(
            "The answer would hold 2000000 numbers; one answer can hold at most 1000000."
        ),
        "{refused}"
    );
    // Before ranking: 200 values of `n` over 50,000 hourly buckets is ten million numbers; 201 are more.
    let ranked = |extra: Value| {
        let mut query = json!({ "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "tick" }],
            "interval": "hour", "dateRange": { "date_from": "-49999h" },
            "breakdownFilter": { "breakdown": "n", "breakdown_limit": 19 } });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        query
    };
    let below = json!({ "properties": [{ "key": "n", "type": "event", "operator": "is_not", "value": "200" }] });
    answered(setup.query(ranked(below)).await);
    let refused = refusal(setup.query(ranked(json!({}))).await);
    assert!(
        refused.starts_with(
            "The breakdown has 201 values or more over 50000 buckets; one series can rank at most 10000000 numbers."
        ),
        "{refused}"
    );
    // Rows: 20 series and 20 formulas of 2,500 values each is 100,000; one value more past it.
    let tock = || json!({ "kind": "EventsNode", "event": "tock" });
    let table = |limit: usize| {
        json!({ "kind": "TrendsQuery", "series": vec![tock(); 20], "dateRange": { "date_from": "-1d" },
            "breakdownFilter": { "breakdown": "n", "breakdown_limit": limit },
            "trendsFilter": { "display": "ActionsTable", "formulaNodes": vec![json!({ "formula": "A" }); 20] } })
    };
    let past_rows = "The answer would have 100040 rows; one answer can have at most 100000.";
    answered(setup.query(table(2_499)).await);
    let refused = refusal(setup.query(table(2_500)).await);
    assert!(refused.starts_with(past_rows), "{refused}");
    // Retention: 10 blocks of 10,000 daily cohorts; funnels: 3,125 values of 32 steps.
    let blocks = |limit: usize| {
        json!({ "kind": "RetentionQuery", "dateRange": { "date_from": "-9999d" },
            "breakdownFilter": { "breakdown": "n", "breakdown_limit": limit },
            "retentionFilter": { "period": "Day", "totalIntervals": 1,
                "targetEntity": { "id": "tock", "type": "events" }, "returningEntity": { "id": "tock", "type": "events" } } })
    };
    answered(setup.query(blocks(9)).await);
    let refused = refusal(setup.query(blocks(10)).await);
    assert!(
        refused.starts_with("The answer would have 110000 rows"),
        "{refused}"
    );
    let steps = |limit: usize| {
        json!({ "kind": "FunnelsQuery", "dateRange": { "date_from": "-1d" }, "series": vec![tock(); 32],
            "breakdownFilter": { "breakdown": "n", "breakdown_limit": limit } })
    };
    answered(setup.query(steps(3_124)).await);
    let refused = refusal(setup.query(steps(3_125)).await);
    assert!(
        refused.starts_with("The answer would have 100032 rows"),
        "{refused}"
    );
    // Retention: 2,500 daily cohorts of 100 intervals is 250,000 counts; one cohort more is past it.
    let cohorts = |from: &str| {
        retention(json!({ "dateRange": { "date_from": from },
            "retentionFilter": { "period": "Day", "totalIntervals": 100 } }))
    };
    answered(setup.query(cohorts("-2499d")).await);
    assert_eq!(
        refusal(setup.query(cohorts("-2500d")).await),
        "The answer would hold 250100 counts; one retention answer can hold at most 250000. Ask for a shorter date \
         range, a longer period, fewer intervals or a lower `breakdown_limit`."
    );

    let exclusions = |count: usize| {
        let items: Vec<Value> = (0..count)
            .map(|n| json!({ "kind": "EventsNode", "event": format!("e{n}"), "funnelFromStep": 0, "funnelToStep": 1 }))
            .collect();
        funnel(json!({ "funnelsFilter": { "exclusions": items } }))
    };
    answered(setup.query(exclusions(32)).await);
    assert_eq!(
        refusal(setup.query(exclusions(33)).await),
        "Funnels have 33 exclusions; they can have at most 32."
    );
    let by = |count: usize| {
        let names: Vec<String> = (0..count).map(|n| format!("p{n}")).collect();
        funnel(json!({ "breakdownFilter": { "breakdown": names } }))
    };
    answered(setup.query(by(3)).await);
    assert_eq!(
        refusal(setup.query(by(4)).await),
        "The funnel breaks down by 4 properties; it can break down by at most 3."
    );
    let breakdowns = |count: usize| {
        let items: Vec<Value> = (0..count)
            .map(|n| json!({ "property": format!("p{n}") }))
            .collect();
        trends(json!({ "breakdownFilter": { "breakdowns": items } }))
    };
    answered(setup.query(breakdowns(3)).await);
    assert_eq!(
        refusal(setup.query(breakdowns(4)).await),
        "The query breaks down by 4 properties; it can break down by at most 3."
    );

    let tested = |tests: &str| {
        format!(
            "test each row {tests} times (regex, not_regex, icontains and not_icontains values, once for each series or step they apply to); one request can test each row at most 100 times."
        )
    };
    let patterns = |key: &str, count: usize| {
        let values: Vec<String> = (0..count).map(|n| format!("^p{n}$")).collect();
        json!({ "key": key, "type": "event", "operator": "regex", "value": values })
    };
    let contains =
        json!({ "key": "$browser", "type": "event", "operator": "icontains", "value": ["x"] });
    answered(setup.events(&json!([patterns("plan", 100)])).await);
    assert!(
        refusal(
            setup
                .events(&json!([patterns("plan", 100), contains]))
                .await
        )
        .ends_with(&tested("101"))
    );
    let mut series = vec![pageviews()[0].clone(); 2];
    let global = |series: &Vec<Value>| {
        trends(json!({ "properties": [patterns("plan", 50)], "series": series }))
    };
    answered(setup.query(global(&series)).await);
    series[1]["properties"] = json!([contains]);
    assert!(refusal(setup.query(global(&series)).await).ends_with(&tested("101")));
    let mut steps = funnel(json!({}))["series"].clone();
    steps[0]["properties"] = json!([patterns("$pathname", 50)]);
    let global =
        |steps: &Value| funnel(json!({ "properties": [patterns("plan", 50)], "series": steps }));
    answered(setup.query(global(&steps)).await);
    steps[1]["properties"] = json!([contains]);
    assert!(refusal(setup.query(global(&steps)).await).ends_with(&tested("101")));
    let retention = |target: Value| {
        json!({ "kind": "RetentionQuery", "dateRange": { "date_from": "-7d" },
            "properties": [patterns("plan", 50)],
            "retentionFilter": { "period": "Day", "totalIntervals": 7, "targetEntity": target } })
    };
    answered(
        setup
            .query(retention(json!({ "id": "$pageview", "type": "events" })))
            .await,
    );
    let target = json!({ "id": "$pageview", "type": "events", "properties": [contains] });
    assert!(refusal(setup.query(retention(target)).await).ends_with(&tested("101")));

    let recordings = |extra: Value| {
        let mut query = json!({ "kind": "RecordingsQuery", "date_from": "-1d" });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        query
    };
    let events = |count: usize| {
        let items: Vec<Value> = (0..count)
            .map(|n| json!({ "id": format!("e{n}"), "name": format!("e{n}"), "type": "events" }))
            .collect();
        recordings(json!({ "events": items }))
    };
    answered(setup.query(events(32)).await);
    assert_eq!(
        refusal(setup.query(events(33)).await),
        "The query filters by 33 events and actions; it can have at most 32."
    );
    let event_filters = |count: usize| {
        let items: Vec<Value> = (0..count).map(|n| exact(&format!("p{n}"), 1)).collect();
        recordings(json!({ "properties": items }))
    };
    answered(setup.query(event_filters(32)).await);
    assert_eq!(
        refusal(setup.query(event_filters(33)).await),
        "The query has 33 event property filters; it can have at most 32."
    );
    for list in ["session_ids", "distinct_ids"] {
        let ids = |count: usize| {
            let ids: Vec<String> = (0..count).map(|n| format!("id{n}")).collect();
            recordings(json!({ list: ids }))
        };
        answered(setup.query(ids(1_000)).await);
        assert_eq!(
            refusal(setup.query(ids(1_001)).await),
            format!("`{list}` has 1001 items; it can have at most 1000.")
        );
    }
    for list in ["severityLevels", "serviceNames"] {
        let names = |count: usize| {
            let names: Vec<String> = (0..count).map(|n| format!("n{n}")).collect();
            json!({ "dateRange": { "date_from": "-1h" }, list: names })
        };
        answered(setup.logs(names(1_000)).await);
        assert_eq!(
            refusal(setup.logs(names(1_001)).await),
            format!("`{list}` has 1001 items; it can have at most 1000.")
        );
    }
    let log_filters = |count: usize| {
        let filter = json!({ "key": "message", "type": "log", "operator": "exact", "value": "x" });
        json!({ "dateRange": { "date_from": "-1h" }, "filterGroup": vec![filter; count] })
    };
    answered(setup.logs(log_filters(200)).await);
    assert!(
        refusal(setup.logs(log_filters(201)).await).contains("one request can have at most 200")
    );
    answered(setup.events(&json!(vec![exact("plan", 1); 200])).await);
    assert!(
        refusal(setup.events(&json!(vec![exact("plan", 1); 201])).await).contains("at most 200")
    );
    let web = |count: usize| {
        json!({ "kind": "WebStatsTableQuery", "breakdownBy": "Browser", "dateRange": { "date_from": "-1d" },
            "properties": vec![exact("plan", 1); count] })
    };
    answered(setup.query(web(200)).await);
    assert!(refusal(setup.query(web(201)).await).contains("at most 200"));
}

/// The largest offset a number holds answers an empty page, not an overflow.
#[tokio::test]
async fn the_largest_offset_answers_an_empty_page() {
    let setup = Setup::new().await;
    let most = u64::MAX;
    for list in ["insights", "dashboards"] {
        let path = format!("/api/projects/{}/{list}/?offset={most}", setup.project);
        let (status, page) = setup.call(Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{list} {page}");
        assert_eq!(
            (&page["results"], &page["next"]),
            (&json!([]), &Value::Null),
            "{list}"
        );
    }
    let path = format!("/api/projects/{}/mcp_tools/read_taxonomy/", setup.project);
    let read = json!({ "args": { "query": { "kind": "events", "offset": most } } });
    let (status, answer) = setup.call(Method::POST, &path, Some(read)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["success"], true, "{answer}");
    let web = json!({ "kind": "WebStatsTableQuery", "breakdownBy": "Browser",
        "dateRange": { "date_from": "-1d" }, "offset": most });
    let (status, table) = setup.query(web).await;
    assert_eq!(status, StatusCode::OK, "{table}");
    assert_eq!(table["results"], json!([]));
}

/// The tallest filters the bounds allow: four groups, each with 25 one-pattern `not_regex` filters, 24
/// `not_starts_with` and the next group, the last filter with 100 values. 197 filters, 296 values, 100 pattern tests.
fn tallest(key: &str, kind: &str) -> Value {
    let leaf = |operator: &str, values: Vec<String>| json!({ "key": key, "type": kind, "operator": operator, "value": values });
    let leaves = || {
        (0..49).map(|n| match n < 25 {
            true => leaf("not_regex", vec![format!("^x{n}$")]),
            false => leaf("not_starts_with", vec![format!("y{n}")]),
        })
    };
    let deepest: Vec<Value> = leaves()
        .chain([leaf(
            "not_ends_with",
            (0..100).map(|n| format!("z{n}")).collect(),
        )])
        .collect();
    (1..4).fold(
        json!({ "type": "AND", "values": deepest }),
        |inner, level| {
            let mut items: Vec<Value> = leaves().collect();
            items.push(inner);
            json!({ "type": if level % 2 == 0 { "AND" } else { "OR" }, "values": items })
        },
    )
}

/// The widest list of filters the bounds allow, for recordings, which take no groups: 32 `not_regex` event filters
/// with 100 patterns in all, and 168 person filters.
fn widest(key: &str) -> Value {
    let leaf = |kind: &str, operator: &str, values: Vec<String>| json!({ "key": key, "type": kind, "operator": operator, "value": values });
    let events = (0..31).map(|n| leaf("event", "not_regex", vec![format!("^x{n}$")]));
    let last = leaf(
        "event",
        "not_regex",
        (0..69).map(|n| format!("^y{n}$")).collect(),
    );
    let persons = (0..168).map(|n| leaf("person", "not_ends_with", vec![format!("z{n}")]));
    Value::Array(events.chain([last]).chain(persons).collect())
}

/// Turso refuses an expression over 100 levels, and its debug build parses about 100 KB of stack a level: every
/// endpoint answers the tallest filters on the server's runtime.
#[test]
fn the_tallest_filters_allowed_answer_everywhere() {
    on_server(async {
        let setup = Setup::new().await;
        let filters = tallest("$browser", "event");
        let mut steps: Vec<Value> = (0..32)
            .map(|n| json!({ "kind": "EventsNode", "event": format!("s{n}") }))
            .collect();
        steps[0] = json!({ "kind": "EventsNode", "event": "$pageview", "properties": filters });
        let exclusions: Vec<Value> = (0..32)
            .map(|n| json!({ "kind": "EventsNode", "event": format!("x{n}"), "funnelFromStep": 0, "funnelToStep": 31 }))
            .collect();
        for order in ["ordered", "unordered", "strict"] {
            answered(
                setup
                    .query(funnel(
                        json!({ "series": steps, "breakdownFilter": { "breakdown": "$browser" },
                "funnelsFilter": { "funnelOrderType": order, "exclusions": exclusions } }),
                    ))
                    .await,
            );
        }
        for math in ["total", "dau", "weekly_active", "unique_session"] {
            let series = json!([{ "kind": "EventsNode", "event": "$pageview", "math": math, "properties": filters }]);
            answered(
                setup
                    .query(trends(
                        json!({ "series": series, "breakdownFilter": { "breakdown": "$browser" } }),
                    ))
                    .await,
            );
        }
        let target = json!({ "id": "$pageview", "type": "events", "properties": filters });
        answered(
            setup
                .query(
                    json!({ "kind": "RetentionQuery", "dateRange": { "date_from": "-7d" },
            "retentionFilter": { "period": "Day", "totalIntervals": 7, "targetEntity": target } }),
                )
                .await,
        );
        answered(
            setup
                .query(
                    json!({ "kind": "WebOverviewQuery", "dateRange": { "date_from": "-1d" },
            "properties": filters }),
                )
                .await,
        );
        for breakdown in ["Browser", "Page", "InitialPage"] {
            answered(
                setup
                    .query(
                        json!({ "kind": "WebStatsTableQuery", "breakdownBy": breakdown,
                "includeBounceRate": true, "compareFilter": { "compare": true },
                "dateRange": { "date_from": "-1d" }, "properties": filters }),
                    )
                    .await,
            );
        }
        answered(
            setup
                .query(json!({ "kind": "RecordingsQuery", "date_from": "-1d",
            "properties": widest("$browser") }))
                .await,
        );
        answered(setup.events(&filters).await);
        answered(
            setup
                .logs(json!({ "dateRange": { "date_from": "-1h" },
            "filterGroup": tallest("message", "log") }))
                .await,
        );
    });
}

/// The review's heavy insight: 40 hourly series of exactly 25,000 buckets, the 1,000,000 numbers one answer may hold.
fn million_numbers() -> Value {
    json!({ "kind": "InsightVizNode", "source": { "kind": "TrendsQuery", "interval": "hour",
        "series": vec![pageviews()[0].clone(); 40],
        "dateRange": { "date_from": "2024-01-01T00:00:00Z", "date_to": "2026-11-07T15:00:00Z" } } })
}

/// The numbers in a trends `result`.
fn numbers(result: &Value) -> usize {
    (result.as_array().into_iter().flatten())
        .map(|row| row["data"].as_array().map_or(0, Vec::len))
        .sum()
}

#[test]
fn one_request_computes_at_most_one_answer_of_numbers_for_all_its_insights() {
    on_server(async {
        let setup = Setup::new().await;
        let base = format!("/api/projects/{}", setup.project);
        let (_, dashboard) = setup
            .call(
                Method::POST,
                &format!("{base}/dashboards/"),
                Some(json!({ "name": "heavy" })),
            )
            .await;
        let id = dashboard["id"].as_i64().unwrap();
        for n in 0..8 {
            let (status, _) = setup
                .call(
                    Method::POST,
                    &format!("{base}/insights/"),
                    Some(
                        json!({ "name": format!("heavy {n}"), "query": million_numbers(),
                        "dashboards": [id] }),
                    ),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let refused = |insight: &Value| {
            let message = insight["query_status"]["error_message"].as_str();
            insight["result"].is_null()
                && insight["query_status"]["error"] == json!(true)
                && message.is_some_and(|message| {
                    message.contains(
                        "would hold 2000000 numbers in all; one request can hold at most 1000000",
                    )
                })
        };

        // A dashboard opened as the web app opens it: the first tile answers, the seven after it are refused.
        let (status, opened) = setup
            .call(
                Method::GET,
                &format!("{base}/dashboards/{id}/?refresh=blocking"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let tiles = opened["tiles"].as_array().unwrap();
        assert_eq!(tiles.len(), 8);
        assert_eq!(numbers(&tiles[0]["insight"]["result"]), 1_000_000);
        assert!(
            tiles[1..].iter().all(|tile| refused(&tile["insight"])),
            "{:?}",
            tiles[1]["insight"]["query_status"]
        );
        let held: usize = tiles
            .iter()
            .map(|tile| numbers(&tile["insight"]["result"]))
            .sum();
        assert_eq!(held, 1_000_000);

        let (status, run) = setup
            .call(
                Method::GET,
                &format!("{base}/dashboards/{id}/run_insights/?output_format=json"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let results = run["results"].as_array().unwrap();
        assert_eq!(numbers(&results[0]["insight"]["result"]), 1_000_000);
        assert!(
            results[1..]
                .iter()
                .all(|tile| tile["insight"]["result"].is_null())
        );

        // The list pages before it computes: `limit=1` computes one insight, `limit=2` is refused the second.
        let (status, listed) = setup
            .call(
                Method::GET,
                &format!("{base}/insights/?refresh=true&limit=1"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["count"], json!(8));
        let page = listed["results"].as_array().unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(numbers(&page[0]["result"]), 1_000_000);
        let (_, listed) = setup
            .call(
                Method::GET,
                &format!("{base}/insights/?refresh=true&limit=2&offset=6"),
                None,
            )
            .await;
        let page = listed["results"].as_array().unwrap();
        assert_eq!(numbers(&page[0]["result"]), 1_000_000);
        assert!(refused(&page[1]), "{}", page[1]["query_status"]);
        assert_eq!(
            listed["previous"],
            json!(format!(
                "/api/projects/{}/insights/?limit=2&offset=4",
                setup.project
            ))
        );

        // Each request has its own budget, and one insight alone still answers in full.
        let (status, alone) = setup
            .call(
                Method::GET,
                &format!("{base}/insights/{}/?refresh=true", page[1]["id"]),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(numbers(&alone["result"]), 1_000_000);
    });
}
