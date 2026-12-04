//! Insight queries take turns (`OXTRAIL_CONCURRENT_QUERIES`): past the wait they answer PostHog's 429, and
//! light requests never wait for a turn.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::db::Reads;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tower::ServiceExt;

/// Only guards against a hang; no outcome depends on it.
const HANG: Duration = Duration::from_secs(60);

struct Setup {
    app: Router,
    cookie: String,
    project: String,
    token: String,
    reads: Reads,
}

impl Setup {
    /// Ann signed in, with one project; insight queries take one of `turns`, each waiting 2 s at most, and
    /// statements one of `statements` slots.
    async fn new(turns: usize, statements: usize) -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10);
        let reads = Reads::new(turns, statements, Duration::from_secs(2));
        let mut state = AppState::new(db, events);
        state.reads = reads.clone();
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
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: String::new(),
            token: String::new(),
            reads,
        };
        let (_, _, project) = setup
            .call(
                Method::POST,
                "/api/projects/",
                Some(json!({ "name": "Shop" })),
            )
            .await;
        setup.project = project["id"].to_string();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        setup
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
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
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn trends(&self) -> (StatusCode, HeaderMap, Value) {
        let query = json!({ "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview" }] });
        self.call(
            Method::POST,
            &format!("/api/projects/{}/query/", self.project),
            Some(json!({ "query": query })),
        )
        .await
    }

    /// Takes every turn until the returned sender is dropped.
    async fn take_every_turn(&self) -> Vec<oneshot::Sender<()>> {
        let mut releases = Vec::new();
        for _ in 0..self.reads.size() {
            let (release, released) = oneshot::channel::<()>();
            let reads = self.reads.clone();
            tokio::spawn(async move {
                let _ = reads.run(released).await;
            });
            releases.push(release);
        }
        let started = tokio::time::Instant::now();
        while self.reads.taken() < self.reads.size() {
            assert!(started.elapsed() < HANG, "the turns were never taken");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        releases
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_past_the_wait_answers_429_as_posthog_does() {
    let setup = Setup::new(1, 8).await;
    let releases = setup.take_every_turn().await;
    let (status, headers, body) = setup.trends().await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(headers[header::RETRY_AFTER], "5");
    assert_eq!(
        body,
        json!({
            "type": "throttled_error",
            "code": "throttled",
            "detail": "Too many queries are running right now — please try again in a moment. Expected available in 5 seconds.",
            "attr": null,
        })
    );

    let (status, _, insight) = setup
        .call(
            Method::POST,
            &format!("/api/projects/{}/insights/", setup.project),
            Some(json!({ "name": "Views", "query": { "kind": "InsightVizNode", "source": {
                "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview" }] } } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{insight}");
    let path = format!(
        "/api/projects/{}/insights/{}/?refresh=blocking",
        setup.project, insight["id"]
    );
    let (status, _, refreshed) = setup.call(Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    assert_eq!(refreshed["result"], Value::Null);
    assert_eq!(refreshed["query_status"]["error"], true);
    assert_eq!(refreshed["query_status"]["error_code"], "rate_limited");
    assert!(refreshed["last_refresh"].is_string(), "{refreshed}");

    drop(releases);
    let started = tokio::time::Instant::now();
    while setup.reads.taken() > 0 {
        assert!(started.elapsed() < HANG, "the turn never came back");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (status, _, body) = setup.trends().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, _, refreshed) = setup.call(Method::GET, &path, None).await;
    assert_eq!(refreshed["query_status"], Value::Null, "{refreshed}");
    assert!(refreshed["result"].is_array(), "{refreshed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_web_vitals_breakdown_answers_400_without_a_turn() {
    let setup = Setup::new(1, 8).await;
    let _releases = setup.take_every_turn().await;
    let valid = json!({ "kind": "WebVitalsPathBreakdownQuery", "percentile": "p75", "metric": "LCP",
        "thresholds": [2500, 4000], "dateRange": { "date_from": "-7d" } });
    let mut malformed = Vec::new();
    for (key, value) in [
        ("metric", json!("TTFB")),
        ("percentile", json!("p50")),
        (
            "properties",
            json!([{ "type": "cohort", "key": "id", "value": 1 }]),
        ),
    ] {
        let mut query = valid.clone();
        query[key] = value;
        malformed.push(query);
    }
    for query in malformed {
        let (status, _, body) = setup
            .call(
                Method::POST,
                &format!("/api/projects/{}/query/", setup.project),
                Some(json!({ "query": query })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
    }
    let (status, _, body) = setup
        .call(
            Method::POST,
            &format!("/api/projects/{}/query/", setup.project),
            Some(json!({ "query": valid })),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn light_requests_and_intake_never_wait_for_a_turn() {
    let setup = Setup::new(2, 8).await;
    let releases = setup.take_every_turn().await;
    let base = format!("/api/projects/{}", setup.project);
    let light = async {
        let batch = json!({ "api_key": setup.token, "batch": [{ "event": "$pageview", "distinct_id": "ann" }] });
        let capture = Request::post("/batch/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(batch.to_string()))
            .unwrap();
        let captured = setup.app.clone().oneshot(capture).await.unwrap().status();
        let events = setup
            .call(Method::GET, &format!("{base}/events/"), None)
            .await
            .0;
        let persons = setup
            .call(Method::GET, &format!("{base}/persons/"), None)
            .await
            .0;
        let live_tail = json!({ "query": { "dateRange": { "date_from": "-1h" }, "liveLogsCheckpoint": "2026-12-01T00:00:00" } });
        let logs = setup
            .call(
                Method::POST,
                &format!("{base}/logs/query/"),
                Some(live_tail),
            )
            .await
            .0;
        let recordings = setup
            .call(
                Method::POST,
                &format!("{base}/query/"),
                Some(json!({ "query": { "kind": "RecordingsQuery" } })),
            )
            .await
            .0;
        [captured, events, persons, logs, recordings]
    };
    let statuses = tokio::time::timeout(HANG, light)
        .await
        .expect("a light request waited for a turn");
    assert_eq!(statuses, [StatusCode::OK; 5]);
    assert_eq!(setup.reads.taken(), 2, "the turns are still taken");
    drop(releases);
}

#[tokio::test(flavor = "multi_thread")]
async fn past_its_slots_a_statement_waits_and_health_and_intake_do_not() {
    let setup = Setup::new(1, 1).await;
    let (release, released) = oneshot::channel::<()>();
    let reads = setup.reads.clone();
    tokio::spawn(async move {
        let slot = oxtrail::db::statement(async move {
            let _ = released.await;
        });
        reads.bound(slot).await
    });
    let started = tokio::time::Instant::now();
    while setup.reads.slots_taken() < 1 {
        assert!(started.elapsed() < HANG, "the slot was never taken");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let path = format!("/api/projects/{}/events/", setup.project);
    let mut events = std::pin::pin!(setup.call(Method::GET, &path, None));
    let ran = tokio::time::timeout(Duration::from_millis(200), &mut events).await;
    assert!(ran.is_err(), "the events list ran past the slots");

    let health = Request::get("/_health").body(Body::empty()).unwrap();
    let health = tokio::time::timeout(HANG, setup.app.clone().oneshot(health))
        .await
        .expect("the health check waited for a slot")
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let batch = json!({ "api_key": setup.token, "batch": [{ "event": "$pageview", "distinct_id": "ann" }] });
    let capture = Request::post("/batch/")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(batch.to_string()))
        .unwrap();
    let captured = tokio::time::timeout(HANG, setup.app.clone().oneshot(capture))
        .await
        .expect("intake waited for a slot")
        .unwrap();
    assert_eq!(captured.status(), StatusCode::OK);

    drop(release);
    let (status, _, body) = tokio::time::timeout(HANG, events)
        .await
        .expect("the events list never got a slot");
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A dashboard's tiles share one wait for turns: with every turn taken, the first tile waits out the 2 s and the rest
/// answer `rate_limited` at once, where each waited 2 s before. Time is paused, so the waits add up exactly.
#[tokio::test(start_paused = true)]
async fn the_tiles_of_one_request_wait_for_turns_once_in_all() {
    let setup = Setup::new(1, 8).await;
    let base = format!("/api/projects/{}", setup.project);
    let (_, _, dashboard) = setup
        .call(
            Method::POST,
            &format!("{base}/dashboards/"),
            Some(json!({ "name": "Board" })),
        )
        .await;
    for n in 0..4 {
        let (status, _, insight) = setup
            .call(
                Method::POST,
                &format!("{base}/insights/"),
                Some(json!({ "name": format!("Views {n}"), "dashboards": [dashboard["id"]],
                    "query": { "kind": "InsightVizNode", "source": {
                        "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview" }] } } })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{insight}");
    }
    let releases = setup.take_every_turn().await;
    let paths = [
        format!("{base}/dashboards/{}/?refresh=blocking", dashboard["id"]),
        format!(
            "{base}/dashboards/{}/run_insights/?output_format=json",
            dashboard["id"]
        ),
        format!("{base}/insights/?refresh=true"),
    ];
    for path in paths {
        let started = tokio::time::Instant::now();
        let (status, _, body) = setup.call(Method::GET, &path, None).await;
        let waited = started.elapsed();
        assert_eq!(status, StatusCode::OK, "{body}");
        let tiles: Vec<&Value> = match (body.get("tiles"), body.get("results")) {
            (Some(tiles), _) => tiles
                .as_array()
                .unwrap()
                .iter()
                .map(|tile| &tile["insight"])
                .collect(),
            (None, Some(results)) if path.contains("run_insights") => results
                .as_array()
                .unwrap()
                .iter()
                .map(|tile| &tile["insight"])
                .collect(),
            (None, Some(results)) => results.as_array().unwrap().iter().collect(),
            _ => panic!("{body}"),
        };
        assert_eq!(tiles.len(), 4, "{path}: {body}");
        for tile in tiles {
            assert_eq!(tile["result"], Value::Null, "{path}: {tile}");
            if !path.contains("run_insights") {
                assert_eq!(
                    tile["query_status"]["error_code"], "rate_limited",
                    "{path}: {tile}"
                );
            }
        }
        let wait = Duration::from_secs(2);
        assert!(waited >= wait && waited < wait * 2, "{path}: {waited:?}");
    }
    drop(releases);
}

/// With every turn taken, a query of each kind that is refused for what it asks answers 400 at once, not 429.
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_query_answers_400_without_a_turn() {
    let setup = Setup::new(1, 8).await;
    let _releases = setup.take_every_turn().await;
    let cohort = json!([{ "type": "cohort", "key": "id", "value": 1 }]);
    let views = json!({ "kind": "EventsNode", "event": "$pageview" });
    let retention = |filter: Value| json!({ "kind": "RetentionQuery", "retentionFilter": filter });
    let malformed = [
        json!({ "kind": "TrendsQuery", "series": [] }),
        json!({ "kind": "TrendsQuery", "series": [views], "interval": "fortnight" }),
        json!({ "kind": "TrendsQuery", "series": [views], "properties": cohort }),
        json!({ "kind": "TrendsQuery", "series": [views], "interval": "minute",
            "dateRange": { "date_from": "-3650d" } }),
        json!({ "kind": "FunnelsQuery", "series": [views] }),
        json!({ "kind": "FunnelsQuery", "series": [views, views], "properties": cohort }),
        retention(json!({ "period": "Fortnight" })),
        retention(json!({ "totalIntervals": 101 })),
        retention(
            json!({ "targetEntity": { "id": "$pageview", "type": "events", "properties": cohort } }),
        ),
        json!({ "kind": "RetentionQuery", "retentionFilter": { "period": "Hour" },
            "dateRange": { "date_from": "-3650d" } }),
        json!({ "kind": "WebOverviewQuery", "properties": [], "conversionGoal": { "actionId": 1 } }),
        json!({ "kind": "WebStatsTableQuery", "properties": [] }),
        json!({ "kind": "WebStatsTableQuery", "properties": cohort, "breakdownBy": "Page" }),
    ];
    for query in malformed {
        let (status, _, body) = setup
            .call(
                Method::POST,
                &format!("/api/projects/{}/query/", setup.project),
                Some(json!({ "query": query })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
    }
}
