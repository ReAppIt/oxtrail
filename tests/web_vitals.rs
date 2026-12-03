//! Web vitals: the remote config that turns them on, and the `$web_vitals` queries of PostHog's web analytics.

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
    token: String,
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
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: String::new(),
            token: String::new(),
        };
        let (_, project) = setup
            .call(Method::POST, "/api/projects/", json!({ "name": "Shop" }))
            .await;
        setup.project = project["id"].to_string();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        let id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();

        // (distinct_id, properties, day): INP values on /a, /b and /c, one LCP-only event, one personless /a.
        let mut events: Vec<(&str, Value, i64)> = (1..=8)
            .map(|n| {
                (
                    "u1",
                    json!({ "$pathname": "/a", "$web_vitals_INP_value": n * 50 }),
                    1,
                )
            })
            .collect();
        events.extend([
            (
                "u2",
                json!({ "$pathname": "/b", "$web_vitals_INP_value": 600.5, "$browser": "Safari",
                    "$groups": { "company": "acme" } }),
                2,
            ),
            (
                "u2",
                json!({ "$pathname": "/c", "$web_vitals_INP_value": 200 }),
                2,
            ),
            (
                "u2",
                json!({ "$pathname": "/d", "$web_vitals_LCP_value": 1000 }),
                2,
            ),
            ("u3", json!({ "$web_vitals_INP_value": 900 }), 2),
            // The week before: only a comparison reads it.
            (
                "u3",
                json!({ "$pathname": "/old", "$web_vitals_INP_value": 100 }),
                -3,
            ),
        ]);
        let (writer, task) = EventWriter::start(db.clone(), 1_000);
        let batch = events
            .into_iter()
            .map(|(distinct_id, properties, day)| {
                let mut properties = properties.as_object().unwrap().clone();
                let person = persons::prepare("$web_vitals", &mut properties);
                let at = T0 + day * DAY;
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: id,
                    event: "$web_vitals".to_owned(),
                    distinct_id: distinct_id.to_owned(),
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
        setup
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

    async fn query(&self, query: Value) -> (StatusCode, Value) {
        let path = format!("/api/projects/{}/query/", self.project);
        self.call(Method::POST, &path, json!({ "query": query }))
            .await
    }

    async fn path_breakdown(&self, extra: Value) -> Value {
        let mut query = json!({
            "kind": "WebVitalsPathBreakdownQuery",
            "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-07" },
            "properties": [],
            "percentile": "p90",
            "metric": "INP",
            "thresholds": [200, 500],
        });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, body) = self.query(query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

#[tokio::test]
async fn the_remote_config_turns_web_vitals_on() {
    let setup = Setup::new().await;
    let config = format!("/array/{}/config", setup.token);
    let project = format!("/api/projects/{}/", setup.project);
    let (_, body) = setup.call(Method::GET, &config, Value::Null).await;
    assert_eq!(body["capturePerformance"], json!(false));
    let (_, body) = setup.call(Method::GET, &project, Value::Null).await;
    assert_eq!(
        (
            &body["autocapture_web_vitals_opt_in"],
            &body["autocapture_web_vitals_allowed_metrics"]
        ),
        (&json!(false), &Value::Null)
    );

    let (status, body) = setup
        .call(
            Method::PATCH,
            &project,
            json!({ "autocapture_web_vitals_opt_in": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = setup.call(Method::GET, &config, Value::Null).await;
    assert_eq!(
        body["capturePerformance"],
        json!({ "network_timing": false, "web_vitals": true, "web_vitals_allowed_metrics": null })
    );

    let (status, body) = setup
        .call(
            Method::PATCH,
            &project,
            json!({ "autocapture_web_vitals_allowed_metrics": ["LCP", "INP"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["autocapture_web_vitals_allowed_metrics"],
        json!(["LCP", "INP"])
    );
    let (_, body) = setup.call(Method::GET, &config, Value::Null).await;
    assert_eq!(
        body["capturePerformance"]["web_vitals_allowed_metrics"],
        json!(["LCP", "INP"])
    );

    let (status, _) = setup
        .call(
            Method::PATCH,
            &project,
            json!({ "autocapture_web_vitals_allowed_metrics": ["TTFB"] }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, body) = setup
        .call(
            Method::PATCH,
            &project,
            json!({ "autocapture_web_vitals_opt_in": false, "autocapture_web_vitals_allowed_metrics": null }),
        )
        .await;
    assert_eq!(body["autocapture_web_vitals_allowed_metrics"], Value::Null);
    let (_, body) = setup.call(Method::GET, &config, Value::Null).await;
    assert_eq!(body["capturePerformance"], json!(false));
}

#[tokio::test]
async fn a_web_vitals_query_answers_as_its_trends_source() {
    let setup = Setup::new().await;
    let series: Vec<Value> = ["INP", "LCP", "CLS", "FCP"]
        .iter()
        .map(|metric| {
            json!({
                "kind": "EventsNode",
                "event": "$web_vitals",
                "name": "$web_vitals",
                "custom_name": metric,
                "math": "p90",
                "math_property": format!("$web_vitals_{metric}_value"),
            })
        })
        .collect();
    let source = json!({
        "kind": "TrendsQuery",
        "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-07" },
        "interval": "day",
        "series": series,
        "trendsFilter": { "display": "ActionsLineGraph" },
    });
    let (status, direct) = setup.query(source.clone()).await;
    assert_eq!(status, StatusCode::OK, "{direct}");
    let (status, vitals) = setup
        .query(json!({ "kind": "WebVitalsQuery", "properties": [], "source": source }))
        .await;
    assert_eq!(status, StatusCode::OK, "{vitals}");
    for key in ["results", "resolved_date_range", "cache_key", "hasMore"] {
        assert_eq!(vitals[key], direct[key], "{key}");
    }
    // Day 2026-01-02: 8 INP values 50…400, whose p90 is 365 as in PostHog's own test.
    assert_eq!(vitals["results"][0]["custom_name"], "INP");
    assert_eq!(vitals["results"][0]["order"], 0);
    assert_eq!(vitals["results"][0]["data"][1], json!(365.0));
    assert_eq!(vitals["results"][1]["data"][2], json!(1000.0));

    let (status, _) = setup
        .query(json!({ "kind": "WebVitalsQuery", "source": { "kind": "FunnelsQuery" } }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_path_breakdown_bands_paths_by_their_percentile() {
    let setup = Setup::new().await;
    let body = setup.path_breakdown(json!({})).await;
    assert_eq!(
        body["results"],
        json!([{
            "good": [{ "path": "/c", "value": 200.0, "count": 1 }],
            "needs_improvements": [{ "path": "/a", "value": 365.0, "count": 8 }],
            "poor": [{ "path": "/b", "value": 600.5, "count": 1 }],
        }])
    );
    assert_eq!(body["preComputeStrategy"], "live");
    assert_eq!(
        body["resolved_date_range"]["date_from"],
        "2026-01-01T00:00:00Z"
    );

    // Event filters apply; session filters are dropped, as in PostHog.
    let body = setup
        .path_breakdown(json!({ "properties": [
            { "type": "event", "key": "$browser", "operator": "exact", "value": ["Safari"] },
            { "type": "session", "key": "$entry_pathname", "operator": "exact", "value": ["/x"] },
        ] }))
        .await;
    assert_eq!(
        body["results"][0]["poor"],
        json!([{ "path": "/b", "value": 600.5, "count": 1 }])
    );
    assert_eq!(body["results"][0]["good"], json!([]));

    // Group filters apply too.
    let path = format!("/api/projects/{}/groups/", setup.project);
    let (status, body) = setup
        .call(
            Method::POST,
            &path,
            json!({ "group_type_index": 0, "group_key": "acme", "group_properties": { "plan": "pro" } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let body = setup
        .path_breakdown(json!({ "properties": [
            { "type": "group", "group_type_index": 0, "key": "plan", "operator": "exact", "value": ["pro"] },
        ] }))
        .await;
    assert_eq!(
        body["results"][0],
        json!({
            "good": [],
            "needs_improvements": [],
            "poor": [{ "path": "/b", "value": 600.5, "count": 1 }],
        })
    );

    // Person filters join each event's person; nobody has a plan, personless events included.
    let everyone = setup.path_breakdown(json!({})).await;
    let body = setup
        .path_breakdown(json!({ "properties": [
            { "type": "person", "key": "plan", "operator": "is_not_set" },
        ] }))
        .await;
    assert_eq!(body["results"], everyone["results"]);
    let body = setup
        .path_breakdown(json!({ "properties": [
            { "type": "person", "key": "plan", "operator": "exact", "value": ["pro"] },
        ] }))
        .await;
    assert_eq!(
        body["results"][0],
        json!({ "good": [], "needs_improvements": [], "poor": [] })
    );

    let body = setup.path_breakdown(json!({ "minSamples": 2 })).await;
    assert_eq!(
        body["results"][0],
        json!({
            "good": [],
            "needs_improvements": [{ "path": "/a", "value": 365.0, "count": 8 }],
            "poor": [],
        })
    );

    // Comparing reads the previous period too.
    let body = setup
        .path_breakdown(json!({ "compareFilter": { "compare": true } }))
        .await;
    assert_eq!(
        body["results"][0]["good"],
        json!([
            { "path": "/c", "value": 200.0, "count": 1 },
            { "path": "/old", "value": 100.0, "count": 1 },
        ])
    );

    let (status, _) = setup
        .query(json!({
            "kind": "WebVitalsPathBreakdownQuery",
            "percentile": "p50",
            "metric": "INP",
            "thresholds": [200, 500],
        }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Quantile series over the same events are read in one statement; each must answer as it does alone, its
/// breakdown ranked over its own values.
#[tokio::test]
async fn series_read_together_answer_as_each_alone() {
    let setup = Setup::new().await;
    let series = |metric: &str, math: &str, properties: Value| {
        json!({ "kind": "EventsNode", "event": "$web_vitals", "math": math, "custom_name": format!("{metric} {math}"),
                "math_property": format!("$web_vitals_{metric}_value"), "properties": properties })
    };
    let all = [
        series("INP", "p90", json!([])),
        series("LCP", "p90", json!([])),
        series("INP", "p75", json!([])),
        series(
            "INP",
            "p90",
            json!([{ "key": "$browser", "value": "Safari", "operator": "exact" }]),
        ),
        series("CLS", "p90", json!([])),
    ];
    let fields = [
        "data",
        "days",
        "count",
        "breakdown_value",
        "aggregated_value",
        "custom_name",
    ];
    for display in ["ActionsLineGraph", "BoldNumber"] {
        for breakdown in [
            Value::Null,
            json!({ "breakdown": "$pathname", "breakdown_limit": 2 }),
        ] {
            let query = |series: &[Value]| {
                json!({
                    "kind": "TrendsQuery",
                    "dateRange": { "date_from": "2026-01-01", "date_to": "2026-01-07" },
                    "interval": "day",
                    "series": series,
                    "trendsFilter": { "display": display },
                    "breakdownFilter": breakdown,
                })
            };
            let (status, together) = setup.query(query(&all)).await;
            assert_eq!(status, StatusCode::OK, "{together}");
            for (order, one) in all.iter().enumerate() {
                let (status, alone) = setup.query(query(std::slice::from_ref(one))).await;
                assert_eq!(status, StatusCode::OK, "{alone}");
                let pick = |rows: &Value, order: Option<usize>| -> Vec<Value> {
                    rows.as_array()
                        .unwrap()
                        .iter()
                        .filter(|row| order.is_none_or(|order| row["order"] == json!(order)))
                        .map(|row| json!(fields.map(|field| row[field].clone())))
                        .collect()
                };
                assert_eq!(
                    pick(&together["results"], Some(order)),
                    pick(&alone["results"], None),
                    "{display} {breakdown} {one}"
                );
            }
        }
    }
}
