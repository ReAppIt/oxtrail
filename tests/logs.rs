//! Logs over HTTP: OTLP in, PostHog's logs endpoints out.

use std::io::Write;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use prost::Message;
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
            db,
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: String::new(),
            token: String::new(),
        };
        let (_, project) = setup
            .send(
                Request::post("/api/projects/"),
                Some(json!({ "name": "Shop" })),
            )
            .await;
        setup.project = project["id"].to_string();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        setup
    }

    async fn send(
        &self,
        request: axum::http::request::Builder,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = request.header(header::COOKIE, &self.cookie);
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

    async fn raw(
        &self,
        request: axum::http::request::Builder,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        (
            status,
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
    }

    /// One integer from SQL over the stored tables.
    async fn number(&self, sql: &str) -> i64 {
        let rows = toasty::sql::query(sql)
            .column_types([toasty::stmt::Type::I64])
            .exec(&mut self.db.clone())
            .await
            .unwrap();
        match &rows[0] {
            toasty::stmt::Value::Record(record) => match record.fields[0] {
                toasty::stmt::Value::I64(number) => number,
                _ => 0,
            },
            _ => panic!("no row"),
        }
    }

    async fn logs(&self, action: &str, query: Value) -> Value {
        let (status, body) = self
            .send(
                Request::post(format!("/api/projects/{}/logs/{action}/", self.project)),
                Some(json!({ "query": query })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn export(&self, body: Value) {
        let (status, _) = self
            .raw(
                Request::post(format!("/i/v1/logs?token={}", self.token)),
                body.to_string().into_bytes(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
}

/// A row's `field` as text.
fn field<'a>(row: &'a Value, field: &str) -> &'a str {
    row[field].as_str().unwrap()
}

fn rows(page: &Value) -> &Vec<Value> {
    page["results"].as_array().unwrap()
}

fn bodies(page: &Value) -> Vec<&str> {
    rows(page).iter().map(|row| field(row, "body")).collect()
}

fn now_nanos(offset_seconds: i64) -> String {
    ((jiff::Timestamp::now().as_second() + offset_seconds) as i128 * 1_000_000_000).to_string()
}

/// One OTLP/JSON request: `(service, [(seconds ago, level, body, status code)])`.
fn otlp(service: &str, records: &[(i64, &str, &str, i64)]) -> Value {
    let records: Vec<Value> = records
        .iter()
        .map(|(ago, level, body, status)| {
            json!({
                "timeUnixNano": now_nanos(-ago),
                "severityText": level,
                "body": { "stringValue": body },
                "attributes": [
                    { "key": "sessionId", "value": { "stringValue": "s-1" } },
                    { "key": "http.status_code", "value": { "intValue": status.to_string() } }
                ]
            })
        })
        .collect();
    json!({ "resourceLogs": [{
        "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": service } }] },
        "scopeLogs": [{ "scope": { "name": "web", "version": "1.0" }, "logRecords": records }]
    }] })
}

#[tokio::test]
async fn otlp_in_and_queries_out() {
    let setup = Setup::new().await;

    // OTLP/JSON with a Bearer token, as Convex and OpenTelemetry exporters send.
    let (status, body) = setup
        .raw(
            Request::post("/i/v1/logs")
                .header(header::AUTHORIZATION, format!("Bearer {}", setup.token))
                .header(header::CONTENT_TYPE, "application/json"),
            otlp(
                "checkout",
                &[
                    (30, "ERROR", "payment failed", 502),
                    (20, "INFO", "payment retried", 200),
                ],
            )
            .to_string()
            .into_bytes(),
        )
        .await;
    assert_eq!((status, body), (StatusCode::OK, b"{}".to_vec()));

    // Gzipped with ?token= and ?compression=gzip-js, as posthog-js sends.
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(
        otlp("web", &[(10, "WARN", "slow page", 200)])
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let (status, _) = setup
        .raw(
            Request::post(format!(
                "/i/v1/logs?token={}&compression=gzip-js",
                setup.token
            ))
            .header(header::CONTENT_TYPE, "text/plain"),
            gzip.finish().unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Protobuf answers with an empty protobuf.
    let request: ExportLogsServiceRequest =
        serde_json::from_value(otlp("worker", &[(5, "DEBUG", "tick", 200)])).unwrap();
    let (status, body) = setup
        .raw(
            Request::post("/v1/logs")
                .header(header::AUTHORIZATION, &setup.token)
                .header(header::CONTENT_TYPE, "application/x-protobuf"),
            request.encode_to_vec(),
        )
        .await;
    assert_eq!((status, body.len()), (StatusCode::OK, 0));

    // An unknown token is accepted and its logs dropped; a personal key is refused.
    let unknown = otlp("ghost", &[(1, "ERROR", "nobody", 500)])
        .to_string()
        .into_bytes();
    let (status, _) = setup
        .raw(
            Request::post("/i/v1/logs?token=phc_unknown"),
            unknown.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = setup
        .raw(
            Request::post("/i/v1/logs").header(header::AUTHORIZATION, "Bearer phx_personal"),
            unknown,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let range = json!({ "date_from": "-1h" });
    let all = setup.logs("query", json!({ "dateRange": range })).await;
    let bodies: Vec<&str> = all["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["body"].as_str().unwrap())
        .collect();
    assert_eq!(
        bodies,
        ["tick", "slow page", "payment retried", "payment failed"]
    );
    let first = &all["results"][3];
    assert_eq!(first["severity_text"], "error");
    assert_eq!(first["severity_number"], 17);
    assert_eq!(first["resource_attributes"]["service.name"], "checkout");
    assert_eq!(first["attributes"]["http.status_code"], "502");
    assert_eq!(first["instrumentation_scope"], "web@1.0");
    assert_eq!(first["trace_id"], "00000000000000000000000000000000");
    assert!(first["resource_fingerprint"].is_string());

    let errors = setup
        .logs("query", json!({ "dateRange": range, "severityLevels": ["error"], "serviceNames": ["checkout"] }))
        .await;
    assert_eq!(errors["results"].as_array().unwrap().len(), 1);
    let numeric = setup
        .logs(
            "query",
            json!({ "dateRange": range, "filterGroup": [
                { "key": "http.status_code", "type": "log_attribute", "operator": "gt", "value": "300" }
            ] }),
        )
        .await;
    assert_eq!(numeric["results"][0]["body"], "payment failed");
    // A regex's pattern stops at 1 KiB, as a 400 like the endpoints' others.
    let regex = |pattern: String| {
        json!({ "dateRange": range, "filterGroup": [
            { "key": "message", "type": "log", "operator": "regex", "value": pattern }
        ] })
    };
    let failed = setup
        .logs("query", regex(format!("failed$|{}", "z".repeat(1016))))
        .await;
    assert_eq!(failed["results"][0]["body"], "payment failed");
    assert_eq!(rows(&failed).len(), 1);
    for action in ["query", "count", "count-ranges", "sparkline"] {
        let (status, body) = setup
            .send(
                Request::post(format!("/api/projects/{}/logs/{action}/", setup.project)),
                Some(json!({ "query": regex(format!("failed$|{}", "z".repeat(1017))) })),
            )
            .await;
        assert_eq!(
            (status, body),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "The regex for \"message\" is 1025 bytes; it can be at most 1024." })
            ),
            "{action}"
        );
    }
    // A pattern that doesn't compile, and over 4 KiB of patterns together, likewise.
    let long = format!("failed$|{}", "z".repeat(1016));
    let several = |count: usize| {
        let filter = json!({ "key": "message", "type": "log", "operator": "regex", "value": long });
        json!({ "dateRange": range, "filterGroup": vec![filter; count] })
    };
    assert_eq!(rows(&setup.logs("query", several(4)).await).len(), 1);
    for (query, error) in [
        (
            regex("failed$|(".into()),
            "Invalid regular expression: 'failed$|('",
        ),
        (
            several(5),
            "The regex filters' patterns are 5120 bytes in all; one request can have at most 4096.",
        ),
    ] {
        for action in ["query", "count", "count-ranges", "sparkline"] {
            let (status, body) = setup
                .send(
                    Request::post(format!("/api/projects/{}/logs/{action}/", setup.project)),
                    Some(json!({ "query": query })),
                )
                .await;
            assert_eq!(
                (status, body),
                (StatusCode::BAD_REQUEST, json!({ "error": error })),
                "{action}"
            );
        }
    }
    let searched = setup
        .logs(
            "query",
            json!({ "dateRange": range, "searchTerm": "PAYMENT" }),
        )
        .await;
    assert_eq!(searched["results"].as_array().unwrap().len(), 2);
    // Past six hours a search scans the table instead of walking the time index: the same lines.
    let uuids =
        |page: &Value| -> Vec<Value> { rows(page).iter().map(|row| row["uuid"].clone()).collect() };
    for order in ["latest", "earliest"] {
        let day = json!({ "date_from": "-24h" });
        let scanned = setup
            .logs(
                "query",
                json!({ "dateRange": day, "searchTerm": "PAYMENT", "orderBy": order }),
            )
            .await;
        let walked = setup
            .logs(
                "query",
                json!({ "dateRange": range, "searchTerm": "PAYMENT", "orderBy": order }),
            )
            .await;
        assert_eq!(uuids(&scanned), uuids(&walked), "{order}");
    }
    let session = setup
        .logs("query", json!({ "dateRange": range, "sessionId": "s-1" }))
        .await;
    assert_eq!(session["results"].as_array().unwrap().len(), 4);

    // Paging by cursor, oldest first.
    let page = setup
        .logs(
            "query",
            json!({ "dateRange": range, "orderBy": "earliest", "limit": 3 }),
        )
        .await;
    assert_eq!(page["hasMore"], true);
    let next = setup
        .logs("query", json!({ "dateRange": range, "orderBy": "earliest", "limit": 3, "after": page["nextCursor"] }))
        .await;
    assert_eq!(next["results"][0]["body"], "tick");
    assert_eq!(next["hasMore"], false);

    assert_eq!(
        setup.logs("count", json!({ "dateRange": range })).await["count"],
        4
    );
    let ranges = setup
        .logs("count-ranges", json!({ "dateRange": range }))
        .await;
    let total: i64 = ranges["ranges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|range| range["count"].as_i64().unwrap())
        .sum();
    assert_eq!((total, ranges["interval"].as_str()), (4, Some("5m")));
    let sparkline = setup.logs("sparkline", json!({ "dateRange": range })).await;
    let errors: i64 = sparkline
        .as_array()
        .unwrap()
        .iter()
        .filter(|point| point["severity"] == "error")
        .map(|point| point["count"].as_i64().unwrap())
        .sum();
    assert_eq!(errors, 1);

    let path = |rest: &str| format!("/api/projects/{}/logs/{rest}", setup.project);
    let (_, attributes) = setup
        .send(Request::get(path("attributes/?search=status")), None)
        .await;
    assert_eq!(attributes["results"][0]["name"], "http.status_code");
    let (_, services) = setup
        .send(
            Request::get(path("values/?key=service.name&attribute_type=resource")),
            None,
        )
        .await;
    let names: Vec<&str> = services["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["worker", "web", "checkout"],
        "most recently seen first"
    );
    let (_, has) = setup.send(Request::get(path("has_logs/")), None).await;
    assert_eq!(has["hasLogs"], true);
    let (status, _) = setup
        .send(
            Request::post(path("query/")),
            Some(json!({ "query": { "severityLevels": ["error"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "dateRange is required");
}

/// One resource with `attributes` (key, value) and `records` empty log records.
fn resource(attributes: &[(&str, &str)], records: usize) -> Vec<u8> {
    let attributes: Vec<Value> = attributes
        .iter()
        .map(|(key, value)| json!({ "key": key, "value": { "stringValue": value } }))
        .collect();
    let records: Vec<Value> = (0..records).map(|_| json!({})).collect();
    json!({ "resourceLogs": [{ "resource": { "attributes": attributes }, "scopeLogs": [{ "logRecords": records }] }] })
        .to_string()
        .into_bytes()
}

#[tokio::test]
async fn a_resource_is_stored_once() {
    let setup = Setup::new().await;
    // The review's request: a 100 KB attribute and 1,000 empty records (290 MB on disk before).
    let blob = "x".repeat(100_000);
    let (status, _) = setup
        .raw(
            Request::post(format!("/i/v1/logs?token={}", setup.token)),
            resource(&[("service.name", "api"), ("blob", &blob)], 1_000),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let stored = setup
        .number(
            "SELECT CAST(coalesce(sum(length(resource_attributes)), 0) + \
             (SELECT coalesce(sum(length(attributes)), 0) FROM log_resources) AS INTEGER) FROM log_records",
        )
        .await;
    assert!(stored < 200_000, "{stored} bytes of resource attributes");

    // Every row still shows them, and they filter and list as before.
    let range = json!({ "date_from": "-1h" });
    let rows = setup
        .logs(
            "query",
            json!({ "dateRange": range, "limit": 2000, "filterGroup": [
                { "key": "service.name", "type": "log_resource_attribute", "operator": "exact", "value": "api" }
            ] }),
        )
        .await;
    let rows = rows["results"].as_array().unwrap();
    assert_eq!(rows.len(), 1_000);
    assert_eq!(rows[999]["resource_attributes"]["blob"], blob.as_str());
    assert_eq!(rows[0]["resource_attributes"]["service.name"], "api");
    let path = format!(
        "/api/projects/{}/logs/attributes/?attribute_type=resource",
        setup.project
    );
    let (_, attributes) = setup.send(Request::get(path), None).await;
    let names: Vec<&str> = attributes["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|attribute| attribute["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["blob", "service.name"]);
}

#[tokio::test]
async fn requests_that_expand_past_the_budget_are_refused() {
    let setup = Setup::new().await;
    // A 1 MiB service name is copied onto each row: 40 rows are 40 MiB from a 1 MiB body.
    let name = "s".repeat(1 << 20);
    let (status, body) = setup
        .raw(
            Request::post(format!("/i/v1/logs?token={}", setup.token)),
            resource(&[("service.name", &name)], 40),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({ "error": "Request expands to more than 33554432 bytes of rows. Send fewer records per request." })
    );
    assert_eq!(
        setup
            .number("SELECT CAST(count(*) AS INTEGER) FROM log_records")
            .await,
        0
    );
}

#[tokio::test]
async fn live_tail_returns_the_lines_observed_since_its_checkpoint() {
    let setup = Setup::new().await;
    let range = json!({ "date_from": "-1h" });
    let live = |checkpoint: &Value, extra: Value| {
        let mut query = json!({ "dateRange": range, "liveLogsCheckpoint": checkpoint });
        query
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        setup.logs("query", query)
    };
    setup
        .export(otlp(
            "api",
            &[(5, "INFO", "first", 200), (4, "ERROR", "second", 500)],
        ))
        .await;
    let page = setup.logs("query", json!({ "dateRange": range })).await;
    let start = rows(&page)[0]["live_logs_checkpoint"].clone();
    assert!(
        rows(&page)
            .iter()
            .all(|row| row["live_logs_checkpoint"] == start)
    );
    assert!(start.as_str().unwrap().ends_with('Z'));

    // Lines already stored are before the checkpoint: a quiet poll answers none.
    assert_eq!(bodies(&live(&start, json!({})).await), Vec::<&str>::new());

    // A late batch, timed before the lines shown, comes all the same; one older than the range doesn't.
    setup
        .export(otlp(
            "api",
            &[(600, "WARN", "late", 200), (7_200, "INFO", "too old", 200)],
        ))
        .await;
    let late = live(&start, json!({})).await;
    assert_eq!(bodies(&late), ["late"]);
    let next = rows(&late)[0]["live_logs_checkpoint"].clone();
    assert!(next.as_str() > start.as_str());
    assert!(field(&rows(&late)[0], "observed_timestamp") >= start.as_str().unwrap());
    assert_eq!(bodies(&live(&next, json!({})).await), Vec::<&str>::new());

    // Three lines of one request share their microsecond: each comes once, also from that very microsecond.
    let at = now_nanos(-1);
    let same: Vec<Value> = ["a", "b", "c"]
        .iter()
        .map(|body| json!({ "timeUnixNano": at, "severityText": "INFO", "body": { "stringValue": body } }))
        .collect();
    setup
        .export(json!({ "resourceLogs": [{ "scopeLogs": [{ "logRecords": same }] }] }))
        .await;
    let three = live(&next, json!({})).await;
    assert_eq!(bodies(&three), ["c", "b", "a"]);
    let observed = rows(&three)[0]["observed_timestamp"].clone();
    assert!(
        rows(&three)
            .iter()
            .all(|row| row["observed_timestamp"] == observed)
    );
    assert_eq!(bodies(&live(&observed, json!({})).await), ["c", "b", "a"]);

    // The filters apply as they do without a checkpoint.
    let errors = live(&start, json!({ "severityLevels": ["warn", "error"] })).await;
    assert_eq!(bodies(&errors), ["late"]);
    let searched = live(&start, json!({ "searchTerm": "B" })).await;
    assert_eq!(bodies(&searched), ["b"]);

    // A checkpoint from before the range, naive (UTC) as PostHog reads it, or empty, reads the whole range.
    let all = live(&json!("2000-01-01 00:00:00"), json!({})).await;
    assert_eq!(bodies(&all), ["c", "b", "a", "second", "first", "late"]);
    let unset = live(&json!(""), json!({})).await;
    assert_eq!(bodies(&unset).len(), 6);
    let (status, body) = setup
        .send(
            Request::post(format!("/api/projects/{}/logs/query/", setup.project)),
            Some(json!({ "query": { "dateRange": range, "liveLogsCheckpoint": "soon" } })),
        )
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "The liveLogsCheckpoint isn't valid." })
        )
    );
}

#[tokio::test]
async fn live_tail_misses_no_line_while_a_request_is_written() {
    let setup = Setup::new().await;
    let range = json!({ "date_from": "-1h" });
    setup
        .export(otlp("api", &[(1, "INFO", "before", 200)]))
        .await;
    let page = setup.logs("query", json!({ "dateRange": range })).await;
    let mut checkpoint = rows(&page)[0]["live_logs_checkpoint"].clone();

    // 1,900 lines go in two transactions; polls run while they are written.
    let app = setup.app.clone();
    let request = Request::post(format!("/i/v1/logs?token={}", setup.token))
        .body(Body::from(resource(&[("service.name", "bulk")], 1_900)))
        .unwrap();
    let post = tokio::spawn(async move { app.oneshot(request).await.unwrap().status() });
    let mut seen = std::collections::HashSet::new();
    loop {
        let finished = post.is_finished();
        let polled = setup
            .logs(
                "query",
                json!({ "dateRange": range, "limit": 2000, "liveLogsCheckpoint": checkpoint }),
            )
            .await;
        for row in rows(&polled) {
            assert!(field(row, "observed_timestamp") >= checkpoint.as_str().unwrap());
            seen.insert(field(row, "uuid").to_owned());
        }
        if let Some(row) = rows(&polled).first() {
            checkpoint = row["live_logs_checkpoint"].clone();
        }
        if finished {
            break;
        }
    }
    assert_eq!(post.await.unwrap(), StatusCode::OK);
    assert_eq!(seen.len(), 1_900);
}

impl Setup {
    /// One text column from SQL over the stored tables, a row each.
    async fn texts(&self, sql: &str) -> Vec<String> {
        let rows = toasty::sql::query(sql)
            .column_types([toasty::stmt::Type::String])
            .exec(&mut self.db.clone())
            .await
            .unwrap();
        rows.into_iter()
            .filter_map(|row| match row {
                toasty::stmt::Value::Record(record) => match &record.fields[0] {
                    toasty::stmt::Value::String(text) => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    async fn get(&self, rest: &str) -> Value {
        let path = format!("/api/projects/{}/logs/{rest}", self.project);
        let (status, body) = self.send(Request::get(path), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn names(list: &Value) -> Vec<String> {
    list["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect()
}

/// One OTLP/JSON log record `ago` seconds old, with string `attributes`.
fn record(ago: i64, attributes: Value) -> Value {
    let attributes: Vec<Value> = attributes
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| json!({ "key": key, "value": { "stringValue": value } }))
        .collect();
    json!({ "timeUnixNano": now_nanos(-ago), "body": { "stringValue": "line" }, "attributes": attributes })
}

/// One OTLP/JSON request of `records` from the resource `service` on `host`.
fn from_host(service: &str, host: &str, records: Vec<Value>) -> Value {
    json!({ "resourceLogs": [{
        "resource": { "attributes": [
            { "key": "service.name", "value": { "stringValue": service } },
            { "key": "host.name", "value": { "stringValue": host } }
        ] },
        "scopeLogs": [{ "logRecords": records }]
    }] })
}

fn counted(list: &Value) -> Vec<(String, i64)> {
    list["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| {
            (
                value["name"].as_str().unwrap().to_owned(),
                value["count"].as_i64().unwrap(),
            )
        })
        .collect()
}

/// `dateRange` as a query parameter.
fn range(range: Value) -> String {
    form_urlencoded::byte_serialize(range.to_string().as_bytes()).collect()
}

/// Attribute names and values come from the newest lines of the range: below that many lines, all of them.
#[tokio::test]
async fn attribute_names_and_values_of_the_newest_lines() {
    let setup = Setup::new().await;
    let resource = from_host;
    setup
        .export(resource(
            "checkout",
            "checkout-1",
            vec![
                record(50, json!({ "http.route": "/cart", "tenant": "acme" })),
                record(40, json!({ "http.route": "/cart", "region": "eu" })),
                record(30, json!({ "http.route": "/orders" })),
            ],
        ))
        .await;
    setup
        .export(resource(
            "web",
            "web-1",
            vec![
                record(20, json!({ "http.route": "/cart", "retry": "1" })),
                record(10, json!({ "page": "/home" })),
            ],
        ))
        .await;

    let keys = setup.get("attributes/?limit=1000").await;
    let all = setup
        .texts("SELECT DISTINCT j.key FROM log_records l, json_each(l.attributes) j ORDER BY 1")
        .await;
    assert_eq!(names(&keys), all);
    assert_eq!(keys["count"], all.len());
    assert_eq!(
        names(&setup.get("attributes/?search=ROU").await),
        ["http.route"]
    );
    let resource_keys = setup.get("attributes/?attribute_type=resource").await;
    assert_eq!(names(&resource_keys), ["host.name", "service.name"]);

    let counted = counted(&setup.get("values/?key=http.route").await);
    let scanned = setup
        .texts(
            "SELECT r || ':' || n FROM (SELECT json_extract(attributes, '$.\"http.route\"') AS r, \
             count(*) AS n FROM log_records GROUP BY 1) WHERE r IS NOT NULL ORDER BY n DESC, r",
        )
        .await;
    assert_eq!(
        counted
            .iter()
            .map(|(name, count)| format!("{name}:{count}"))
            .collect::<Vec<_>>(),
        scanned
    );
    assert_eq!(
        counted,
        [("/cart".to_owned(), 3), ("/orders".to_owned(), 1)]
    );
    assert_eq!(
        names(&setup.get("values/?key=http.route&value=ORD").await),
        ["/orders"]
    );
    let hosts = setup
        .get("values/?key=host.name&attribute_type=resource")
        .await;
    assert_eq!(names(&hosts), ["checkout-1", "web-1"]);
    assert_eq!(hosts["results"][0]["count"], 3);
}

/// The service list reads each resource once: every service seen since the range began, without counts.
#[tokio::test]
async fn services_come_from_the_resources_seen_in_the_range() {
    let setup = Setup::new().await;
    setup
        .export(otlp(
            "checkout",
            &[(5, "INFO", "up", 200), (7_200, "INFO", "up", 200)],
        ))
        .await;
    for service in ["web", "worker"] {
        setup.export(otlp(service, &[(5, "INFO", "up", 200)])).await;
    }
    // Lines aren't read: a service whose lines are gone is still listed while its resource was seen.
    toasty::sql::statement("DELETE FROM log_records WHERE service_name = 'web'")
        .exec(&mut setup.db.clone())
        .await
        .unwrap();
    let two_hours_ago = (jiff::Timestamp::now().as_microsecond() - 7_200_000_000).to_string();
    toasty::sql::statement(format!(
        "UPDATE log_resources SET last_seen_us = {two_hours_ago} \
         WHERE json_extract(attributes, '$.\"service.name\"') = 'worker'"
    ))
    .exec(&mut setup.db.clone())
    .await
    .unwrap();

    let services = |from: &str, value: &str| {
        let range = range(json!({ "date_from": from }));
        format!("values/?key=service.name&attribute_type=resource&dateRange={range}&value={value}")
    };
    let hour = setup.get(&services("-1h", "")).await;
    assert_eq!(names(&hour), ["web", "checkout"]);
    assert!(
        hour["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["count"] == 0)
    );
    assert_eq!(
        names(&setup.get(&services("-3h", "")).await),
        ["web", "checkout", "worker"]
    );
    assert_eq!(names(&setup.get(&services("-3h", "OR")).await), ["worker"]);
    let named = range(json!(["worker", "web", "nobody"]));
    let picked = format!("{}&serviceNames={named}", services("-3h", ""));
    assert_eq!(names(&setup.get(&picked).await), ["web", "worker"]);

    // With an end, the range's lines are counted: the resources' sightings can't bound it.
    let iso = |ago_us: i64| {
        let at = jiff::Timestamp::now().as_microsecond() - ago_us;
        jiff::Timestamp::from_microsecond(at).unwrap().to_string()
    };
    let resource = "values/?key=service.name&attribute_type=resource";
    let early = range(json!({ "date_from": "-3h", "date_to": iso(3_600_000_000) }));
    let early = setup.get(&format!("{resource}&dateRange={early}")).await;
    assert_eq!(counted(&early), [("checkout".to_owned(), 1)]);
    let until = form_urlencoded::byte_serialize(iso(-60_000_000).as_bytes()).collect::<String>();
    let all = format!("{resource}&date_from=-3h&date_to={until}");
    assert_eq!(
        counted(&setup.get(&all).await),
        [("checkout".to_owned(), 2), ("worker".to_owned(), 1)]
    );
    let one = format!("{all}&serviceNames={}", range(json!(["worker"])));
    assert_eq!(counted(&setup.get(&one).await), [("worker".to_owned(), 1)]);
    let typed = format!("{all}&value=KOUT");
    assert_eq!(
        counted(&setup.get(&typed).await),
        [("checkout".to_owned(), 2)]
    );
}

/// `values/` counts the newest lines that have the key and the value typed, however old they are in the
/// range; `attributes/` names only what the newest lines of the range hold.
#[tokio::test]
async fn values_past_the_newest_lines() {
    let setup = Setup::new().await;
    let quiet: Vec<Value> = (0..50)
        .map(|n| {
            record(
                9_000,
                json!({ "qk": format!("q{}", n % 2), "common": "cq" }),
            )
        })
        .collect();
    setup.export(from_host("quiet", "q-1", quiet)).await;
    let old: Vec<Value> = (0..300)
        .map(|n| record(7_200, json!({ "rare": format!("r{}", n % 3) })))
        .collect();
    setup.export(from_host("batch", "b-1", old)).await;
    for part in 0..5 {
        let chatty: Vec<Value> = (0..4_010)
            .map(|n| {
                record(
                    1 + (part * 4_010 + n) % 3_000,
                    json!({ "common": "cc", "route": "/x" }),
                )
            })
            .collect();
        setup.export(from_host("chatty", "c-1", chatty)).await;
    }
    let six = range(json!({ "date_from": "-6h" }));
    let values =
        |key: &str, value: &str| format!("values/?key={key}&value={value}&dateRange={six}");

    assert_eq!(
        counted(&setup.get(&values("qk", "")).await),
        [("q0".to_owned(), 25), ("q1".to_owned(), 25)]
    );
    assert_eq!(
        counted(&setup.get(&values("rare", "")).await),
        [
            ("r0".to_owned(), 100),
            ("r1".to_owned(), 100),
            ("r2".to_owned(), 100)
        ]
    );
    assert_eq!(
        counted(&setup.get(&values("common", "Q")).await),
        [("cq".to_owned(), 50)]
    );
    assert_eq!(
        counted(&setup.get(&values("common", "")).await),
        [("cc".to_owned(), 20_000)],
        "counted within the newest 20,000 lines that have it"
    );
    assert!(counted(&setup.get(&values("common", "nothing")).await).is_empty());
    let keys = setup.get(&format!("attributes/?dateRange={six}")).await;
    assert_eq!(names(&keys), ["common", "route"]);
}
