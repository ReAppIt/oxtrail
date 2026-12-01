//! The requests posthog-js and the mobile SDKs send (docs/compat/intake.md), checked over HTTP.

use std::io::Write;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::Event;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Setup {
    app: Router,
    db: toasty::Db,
    token: String,
    writer: Option<tokio::task::JoinHandle<()>>,
}

async fn setup() -> Setup {
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let project = oxtrail::projects::create(&mut db, "Web").await.unwrap();
    let (events, writer) = EventWriter::start(db.clone(), 1_000);
    Setup {
        app: router(AppState::new(db.clone(), events)),
        db,
        token: project.api_token,
        writer: Some(writer),
    }
}

impl Setup {
    async fn send(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// Stops intake and returns the stored events as (event, distinct_id).
    async fn stored(mut self) -> Vec<(String, String)> {
        let writer = self.writer.take().unwrap();
        drop(self.app);
        writer.await.unwrap();
        let mut events: Vec<_> = Event::all()
            .exec(&mut self.db)
            .await
            .unwrap()
            .into_iter()
            .map(|event| (event.event, event.distinct_id))
            .collect();
        events.sort();
        events
    }
}

fn gzip(text: &str) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn browser_batch(token: &str, events: &[(&str, &str)]) -> String {
    let batch: Vec<Value> = events
        .iter()
        .map(|(event, distinct_id)| {
            json!({
                "event": event,
                "properties": {"distinct_id": distinct_id, "token": token, "$lib": "web"},
                "timestamp": "2026-12-01T10:00:00.000Z",
            })
        })
        .collect();
    json!({"api_key": token, "batch": batch, "sent_at": "2026-12-01T10:00:01.000Z"}).to_string()
}

#[tokio::test]
async fn posthog_js_gzip_without_any_compression_hint() {
    let setup = setup().await;
    let body = gzip(&browser_batch(&setup.token, &[("$pageview", "anon-1")]));
    let (status, text) = setup
        .send(
            Request::post("/e/")
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(
        (status, text.as_str()),
        (StatusCode::OK, "{\"status\":\"Ok\"}")
    );
    assert_eq!(
        setup.stored().await,
        [("$pageview".to_owned(), "anon-1".to_owned())]
    );
}

#[tokio::test]
async fn posthog_js_base64_form_and_beacon() {
    let setup = setup().await;
    let data = STANDARD.encode(browser_batch(&setup.token, &[("$pageleave", "anon-1")]));
    let form: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("data", &data)
        .finish();
    let (status, _) = setup
        .send(
            Request::post("/i/v0/e/?compression=base64&beacon=1")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        setup.stored().await,
        [("$pageleave".to_owned(), "anon-1".to_owned())]
    );
}

#[tokio::test]
async fn legacy_rejections() {
    let setup = setup().await;
    let post = |body: String| {
        Request::post("/batch/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let no_distinct_id =
        json!({"api_key": setup.token, "batch": [{"event": "x", "properties": {}}]}).to_string();
    assert_eq!(
        setup.send(post(no_distinct_id)).await.0,
        StatusCode::BAD_REQUEST
    );
    let personal_key = browser_batch("phx_secret", &[("x", "a")]);
    assert_eq!(
        setup.send(post(personal_key)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let unknown_project = browser_batch("phc_unknown", &[("x", "a")]);
    assert_eq!(setup.send(post(unknown_project)).await.0, StatusCode::OK);
    assert!(setup.stored().await.is_empty());
}

#[tokio::test]
async fn flags_v4_answers_no_flags_and_unknown_tokens_get_401() {
    let setup = setup().await;
    let flags = |token: &str| {
        Request::post("/flags/?v=4")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"token": token, "distinct_id": "user-1"}).to_string(),
            ))
            .unwrap()
    };
    let (status, text) = setup.send(flags(&setup.token)).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["flags"], json!({}));
    assert_eq!(body["errorsWhileComputingFlags"], json!(false));
    assert!(body["requestId"].is_string());

    let (status, text) = setup.send(flags("phc_unknown")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["code"],
        "authentication_failed"
    );
}

#[tokio::test]
async fn remote_config_for_known_and_unknown_projects() {
    let setup = setup().await;
    let response = setup
        .app
        .clone()
        .oneshot(
            Request::get(format!("/array/{}/config", setup.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "public, max-age=300"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let config: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(config["hasFeatureFlags"], json!(false));
    assert_eq!(config["sessionRecording"], json!(false));
    assert_eq!(config["supportedCompression"], json!(["gzip", "gzip-js"]));

    let (status, script) = setup
        .send(
            Request::get(format!("/array/{}/config.js", setup.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(script.contains("window._POSTHOG_REMOTE_CONFIG"));

    let (status, _) = setup
        .send(
            Request::get("/array/phc_unknown/config")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn browser_preflight_and_replay_route() {
    let setup = setup().await;
    let response = setup
        .app
        .clone()
        .oneshot(
            Request::options("/e/")
                .header(header::ORIGIN, "https://app.example.com")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example.com"
    );
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
        "true"
    );

    // Browsers must see a plain answer, never a CORS failure: an empty recording is refused, and
    // posthog-js's lazy-loaded scripts are redirected to npm.
    let npm = "https://cdn.jsdelivr.net/npm/posthog-js@";
    for (method, path, status, location) in [
        (Method::POST, "/s/", StatusCode::BAD_REQUEST, None),
        (
            Method::GET,
            "/static/1.456.2/surveys.js",
            StatusCode::FOUND,
            Some("1.456.2/dist/surveys.js"),
        ),
        (
            Method::GET,
            "/static/recorder.js?v=1.457.0-beta.1",
            StatusCode::FOUND,
            Some("1.457.0-beta.1/dist/recorder.js"),
        ),
        (
            Method::GET,
            "/static/array.js",
            StatusCode::FOUND,
            Some("1.456.2/dist/array.js"),
        ),
        (
            Method::GET,
            "/static/latest/surveys.js",
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            Method::GET,
            "/static/1.456.2/a/b.js",
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            Method::GET,
            "/static/surveys.css?v=1.456.2",
            StatusCode::NOT_FOUND,
            None,
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, "https://app.example.com")
            .body(Body::from("[]"))
            .unwrap();
        let response = setup.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://app.example.com",
            "{path}"
        );
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .map(|value| value.to_str().unwrap().to_owned()),
            location.map(|location| format!("{npm}{location}")),
            "{path}"
        );
    }
}
