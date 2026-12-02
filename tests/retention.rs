//! Retention: the projects' settings, what the recordings API shows of them, and the job that deletes.

use std::io::Write;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::{Recording, RecordingBlock};
use oxtrail::retention::{self, DAY_MS, Deleted};
use serde_json::{Value, json};
use toasty::stmt::{Type, Value as Cell};
use tower::ServiceExt;

struct Setup {
    app: Router,
    db: toasty::Db,
    events: EventWriter,
    cookie: String,
}

struct Project {
    id: String,
    uuid: uuid::Uuid,
    token: String,
}

impl Setup {
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10);
        let app = router(AppState::new(db.clone(), events.clone()));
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
            events,
            cookie: cookie.split(';').next().unwrap().to_owned(),
        }
    }

    async fn project(&self, name: &str, settings: Value) -> Project {
        let (_, project) = self
            .send(
                Request::post("/api/projects/"),
                Some(json!({ "name": name })),
            )
            .await;
        let id = project["id"].to_string();
        let mut settings = settings;
        settings["session_recording_opt_in"] = json!(true);
        let (status, _) = self
            .send(
                Request::patch(format!("/api/projects/{id}/")),
                Some(settings),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        Project {
            id,
            uuid: uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap(),
            token: project["api_token"].as_str().unwrap().to_owned(),
        }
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
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
        )
    }

    async fn post(&self, path: &str, body: &Value) {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(body.to_string().as_bytes()).unwrap();
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(gzip.finish().unwrap()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// Sends a recording of one page view, `seconds_ago`.
    async fn record(&self, project: &Project, session: &str, seconds_ago: i64) {
        let at = jiff::Timestamp::now().as_millisecond() - seconds_ago * 1000;
        let body = json!([{ "event": "$snapshot", "properties": {
            "token": project.token, "distinct_id": "visitor", "$session_id": session, "$window_id": "w",
            "$snapshot_data": [
                { "type": 4, "timestamp": at, "data": { "href": "https://shop.example/", "width": 1280, "height": 720 } },
                { "type": 3, "timestamp": at + 500, "data": { "source": 2, "type": 2, "id": 1 } },
                { "type": 6, "timestamp": at + 600, "data": { "plugin": "rrweb/console@1",
                    "payload": { "level": "error", "payload": ["Payment failed"] } } }
            ]
        } }]);
        self.post("/s/", &body).await;
    }

    /// Sends `count` log lines over OTLP/JSON.
    async fn log(&self, project: &Project, count: usize) {
        let nanos = (jiff::Timestamp::now().as_second() as i128 * 1_000_000_000).to_string();
        let records: Vec<Value> = (0..count)
            .map(|index| json!({ "timeUnixNano": nanos, "severityText": "INFO", "body": { "stringValue": format!("line {index}") } }))
            .collect();
        let body = json!({ "resourceLogs": [{ "resource": { "attributes": [] }, "scopeLogs": [{ "logRecords": records }] }] });
        self.post(&format!("/i/v1/logs?token={}", project.token), &body)
            .await;
    }

    async fn count(&self, table: &str, project: &Project) -> i64 {
        let id = project.uuid;
        let rows = toasty::sql::query(format!(
            "SELECT CAST(count(*) AS INTEGER) FROM {table} WHERE project_id = ?1"
        ))
        .bind(id.as_bytes().to_vec())
        .column_types([Type::I64])
        .exec(&mut self.db.clone())
        .await
        .unwrap();
        match &rows[0] {
            Cell::Record(record) => match record.fields[0] {
                Cell::I64(count) => count,
                _ => panic!("count is not a number"),
            },
            _ => panic!("no count"),
        }
    }

    /// Stores a recording that started `days_ago`, as intake can't take events that old.
    async fn old_recording(
        &self,
        project: &Project,
        session: &str,
        days_ago: i64,
        kept: Option<i64>,
    ) {
        let project_id = project.uuid;
        let start = jiff::Timestamp::now().as_millisecond() - days_ago * DAY_MS;
        toasty::create!(Recording {
            project_id: project_id,
            session_id: session.to_owned(),
            distinct_id: "visitor".to_owned(),
            start_ms: start,
            end_ms: start + 60_000,
            first_url: None,
            click_count: 1,
            keypress_count: 0,
            mouse_activity_count: 1,
            active_ms: 1_000,
            console_log_count: 0,
            console_warn_count: 0,
            console_error_count: 0,
            size: 10,
            event_count: 2,
            message_count: 1,
            snapshot_source: "web".to_owned(),
            snapshot_library: None,
            received_ms: start + 60_000,
            retention_period_days: kept,
        })
        .exec(&mut self.db.clone())
        .await
        .unwrap();
        toasty::create!(RecordingBlock {
            project_id: project_id,
            session_id: session.to_owned(),
            first_ms: start,
            last_ms: start + 60_000,
            data: vec![0x1f, 0x8b],
        })
        .exec(&mut self.db.clone())
        .await
        .unwrap();
    }

    async fn recordings(&self, project: &Project, query: &str) -> Vec<Value> {
        let (status, body) = self
            .send(
                Request::get(format!(
                    "/api/projects/{}/session_recordings/?date_from=-1000d&{query}",
                    project.id
                )),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["results"].as_array().unwrap().clone()
    }
}

#[tokio::test]
async fn project_settings_as_posthog_names_them() {
    let setup = Setup::new().await;
    let shop = setup.project("Shop", json!({})).await;
    let path = format!("/api/projects/{}/", shop.id);

    let (_, project) = setup.send(Request::get(&path), None).await;
    assert_eq!(project["session_recording_retention_period"], "30d");
    assert_eq!(project["logs_settings"], Value::Null);

    let (status, project) = setup
        .send(
            Request::patch(&path),
            Some(json!({ "session_recording_retention_period": "90d", "logs_settings": { "retention_days": 30 } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(project["session_recording_retention_period"], "90d");
    assert_eq!(project["logs_settings"], json!({ "retention_days": 30 }));

    // Changing something else keeps both.
    let (_, project) = setup
        .send(Request::patch(&path), Some(json!({ "name": "Shop 2" })))
        .await;
    assert_eq!(project["session_recording_retention_period"], "90d");
    assert_eq!(project["logs_settings"]["retention_days"], 30);

    for (body, detail) in [
        (
            json!({ "session_recording_retention_period": "2y" }),
            "Must provide a valid retention period. Options are: ['30d', '90d', '1y', '5y'].",
        ),
        (
            json!({ "logs_settings": { "retention_days": 45 } }),
            "retention_days must be 14 or a multiple of 30 days, up to 2580",
        ),
        (
            json!({ "logs_settings": { "retention_days": "30" } }),
            "retention_days must be an integer",
        ),
        (
            json!({ "logs_settings": { "retention_days": true } }),
            "retention_days must be an integer",
        ),
        (
            json!({ "logs_settings": [] }),
            "logs_settings must be an object or null.",
        ),
    ] {
        let (status, error) = setup.send(Request::patch(&path), Some(body)).await;
        assert_eq!(
            (status, error["detail"].as_str()),
            (StatusCode::BAD_REQUEST, Some(detail))
        );
    }

    // 360 days is PostHog's "1 year" for logs; null goes back to the 14-day default.
    let (_, project) = setup
        .send(
            Request::patch(&path),
            Some(json!({ "logs_settings": { "retention_days": 360 } })),
        )
        .await;
    assert_eq!(project["logs_settings"]["retention_days"], 360);
    let (_, project) = setup
        .send(
            Request::patch(&path),
            Some(json!({ "logs_settings": null })),
        )
        .await;
    assert_eq!(project["logs_settings"], Value::Null);
}

#[tokio::test]
async fn recordings_show_their_retention_and_hide_when_expired() {
    let setup = Setup::new().await;
    let shop = setup
        .project(
            "Shop",
            json!({ "session_recording_retention_period": "30d" }),
        )
        .await;
    setup.record(&shop, "s-new", 60).await;

    let listed = setup.recordings(&shop, "").await;
    let recording = &listed[0];
    let start = jiff::Timestamp::now().as_millisecond() - 60_000;
    let expiry = retention::expiry_ms(start, 30);
    assert_eq!(recording["retention_period_days"], 30);
    let expiry = jiff::Timestamp::from_millisecond(expiry)
        .unwrap()
        .to_string();
    assert_eq!(recording["expiry_time"], expiry);
    assert_eq!(recording["recording_ttl"], 30);

    // A recording keeps the period it started with; new ones take the new one.
    let path = format!("/api/projects/{}/", shop.id);
    setup
        .send(
            Request::patch(&path),
            Some(json!({ "session_recording_retention_period": "1y" })),
        )
        .await;
    setup.record(&shop, "s-later", 30).await;
    let listed = setup.recordings(&shop, "").await;
    let days: Vec<(&str, i64)> = listed
        .iter()
        .map(|recording| {
            (
                recording["id"].as_str().unwrap(),
                recording["retention_period_days"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(days, [("s-later", 365), ("s-new", 30)]);

    // Kept while its expiry is today or later, as PostHog's `HAVING expiry_time >= now`.
    setup.old_recording(&shop, "s-expired", 40, Some(30)).await;
    setup.old_recording(&shop, "s-longer", 40, Some(90)).await;
    // Stored before retention existed: the project's period applies.
    setup.old_recording(&shop, "s-unstamped", 40, None).await;
    let listed = setup
        .recordings(&shop, "order=recording_ttl&order_direction=ASC")
        .await;
    let ttl: Vec<(&str, i64)> = listed
        .iter()
        .map(|recording| {
            (
                recording["id"].as_str().unwrap(),
                recording["recording_ttl"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(ttl[0], ("s-new", 30));
    assert_eq!(ttl[1].0, "s-longer");
    assert!((49..=50).contains(&ttl[1].1), "{ttl:?}");
    assert_eq!(listed.len(), 4, "{ttl:?}");
    assert!(
        listed
            .iter()
            .all(|recording| recording["id"] != "s-expired")
    );
    let unstamped = listed
        .iter()
        .find(|recording| recording["id"] == "s-unstamped")
        .unwrap();
    assert_eq!(unstamped["retention_period_days"], 365);

    let recording = |rest: &str| {
        format!(
            "/api/projects/{}/session_recordings/s-expired/{rest}",
            shop.id
        )
    };
    for path in [
        recording(""),
        recording("snapshots/"),
        recording("console_logs/"),
    ] {
        let (status, body) = setup.send(Request::get(&path), None).await;
        assert_eq!(
            (status, &body["detail"]),
            (StatusCode::NOT_FOUND, &json!("Recording not found")),
            "{path}"
        );
    }
    let (status, _) = setup
        .send(
            Request::get(recording("").replace("s-expired", "s-longer")),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_job_deletes_what_passed_retention_in_batches() {
    let setup = Setup::new().await;
    let shop = setup
        .project(
            "Shop",
            json!({ "session_recording_retention_period": "30d" }),
        )
        .await;
    let blog = setup
        .project(
            "Blog",
            json!({ "logs_settings": { "retention_days": 90 }, "session_recording_retention_period": "5y" }),
        )
        .await;
    // More than one batch of each.
    let logs = retention::LOGS_BATCH as usize + 500;
    setup.log(&shop, logs).await;
    setup.log(&blog, 3).await;
    setup.record(&shop, "s-shop", 60).await;
    setup.record(&blog, "s-blog", 60).await;
    let (status, _) = setup
        .send(
            Request::patch(format!(
                "/api/projects/{}/session_recordings/s-shop/",
                shop.id
            )),
            Some(json!({ "viewed": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let batch = retention::RECORDINGS_BATCH as i64;
    for index in 0..batch {
        setup
            .old_recording(&shop, &format!("s-old-{index}"), 40, Some(30))
            .await;
    }
    setup.old_recording(&blog, "s-blog-old", 40, Some(90)).await;

    // Nothing has passed its period yet.
    let now = jiff::Timestamp::now().as_millisecond();
    let deleted = retention::run_once(&setup.db, &setup.events, now)
        .await
        .unwrap();
    assert_eq!(
        deleted,
        Deleted {
            logs: 0,
            recordings: batch as u64
        }
    );
    assert_eq!(setup.count("recording_blocks", &shop).await, 1);
    assert_eq!(setup.count("recording_console_logs", &shop).await, 1);

    // A month later: Shop's logs (14 days) and recordings (30 days) are gone, Blog's (90 days, 5 years) stay.
    let later = now + 31 * DAY_MS;
    let deleted = retention::run_once(&setup.db, &setup.events, later)
        .await
        .unwrap();
    assert_eq!(
        deleted,
        Deleted {
            logs: logs as u64,
            recordings: 1
        }
    );
    for table in [
        "log_records",
        "recordings",
        "recording_blocks",
        "recording_views",
        "recording_console_logs",
    ] {
        assert_eq!(setup.count(table, &shop).await, 0, "{table}");
    }
    assert_eq!(setup.count("log_records", &blog).await, 3);
    assert_eq!(setup.count("recording_console_logs", &blog).await, 1);
    assert_eq!(setup.count("recordings", &blog).await, 2);
    assert_eq!(setup.count("recording_blocks", &blog).await, 2);

    let deleted = retention::run_once(&setup.db, &setup.events, later)
        .await
        .unwrap();
    assert_eq!(deleted, Deleted::default());
}
