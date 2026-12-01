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
        setup.project = project["id"].as_str().unwrap().to_owned();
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
    let searched = setup
        .logs(
            "query",
            json!({ "dateRange": range, "searchTerm": "PAYMENT" }),
        )
        .await;
    assert_eq!(searched["results"].as_array().unwrap().len(), 2);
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
    assert_eq!(names, ["checkout", "web", "worker"]);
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
