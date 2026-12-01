//! What the exposure review found in headers (findings 11 and 12): the session cookie is `Secure`
//! without help from the proxy, the client address isn't what the client claims, and the dashboard
//! sends security headers that intake doesn't.

use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::client::{Https, Proxies};
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::Event;
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

async fn app(configure: impl FnOnce(&mut AppState)) -> (Router, toasty::Db) {
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, _writer) = EventWriter::start(db.clone(), 10);
    let mut state = AppState::new(db.clone(), events);
    configure(&mut state);
    (router(state), db)
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn json_post(path: &str, host: &str, body: &Value) -> Request<Body> {
    Request::post(path)
        .header(header::HOST, host)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn get(path: &str, host: &str, cookie: Option<&str>) -> Request<Body> {
    let mut request = Request::get(path).header(header::HOST, host);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    request.body(Body::empty()).unwrap()
}

fn set_cookie(headers: &HeaderMap) -> String {
    headers[header::SET_COOKIE].to_str().unwrap().to_owned()
}

fn credentials() -> Value {
    json!({ "name": "Ann", "email": "ann@example.com", "password": PASSWORD })
}

#[tokio::test]
async fn the_session_cookie_is_secure_unless_reached_by_a_loopback_name() {
    let (app, _) = app(|_| {}).await;
    // The review's request: sign-in through an HTTPS proxy that sends no X-Forwarded-Proto.
    let (status, headers, _) = send(
        &app,
        json_post("/api/signup", "oxtrail.example.com", &credentials()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let cookie = set_cookie(&headers);
    assert!(cookie.starts_with("__Host-oxtrail_session="), "{cookie}");
    for part in ["; Path=/", "; HttpOnly", "; SameSite=Lax", "; Secure"] {
        assert!(cookie.contains(part), "{cookie}");
    }
    let pair = cookie.split(';').next().unwrap();
    let (status, _, _) = send(
        &app,
        get("/api/users/@me/", "oxtrail.example.com", Some(pair)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // A cookie without the prefix, as a sibling subdomain could plant, isn't read over HTTPS.
    let token = pair.split_once('=').unwrap().1;
    let planted = format!("oxtrail_session={token}");
    let (status, _, _) = send(
        &app,
        get("/api/users/@me/", "oxtrail.example.com", Some(&planted)),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let login = json!({ "email": "ann@example.com", "password": PASSWORD });
    for host in [
        "127.0.0.1:8199",
        "localhost:8000",
        "[::1]:8000",
        "app.localhost",
    ] {
        let (status, headers, _) = send(&app, json_post("/api/login", host, &login)).await;
        assert_eq!(status, StatusCode::OK, "{host}");
        let cookie = set_cookie(&headers);
        assert!(cookie.starts_with("oxtrail_session="), "{host}: {cookie}");
        assert!(!cookie.contains("Secure"), "{host}: {cookie}");
    }

    let (status, headers, _) = send(
        &app,
        Request::post("/api/logout")
            .header(header::HOST, "oxtrail.example.com")
            .header(header::COOKIE, pair)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cleared = set_cookie(&headers);
    assert!(
        cleared.starts_with("__Host-oxtrail_session=;") && cleared.contains("Max-Age=0"),
        "{cleared}"
    );
    assert!(cleared.contains("; Secure"), "{cleared}");
}

#[tokio::test]
async fn oxtrail_https_overrides_the_guess() {
    let login = json!({ "email": "ann@example.com", "password": PASSWORD });
    let (always, _) = app(|state| state.https = Https::Always).await;
    send(
        &always,
        json_post("/api/signup", "localhost", &credentials()),
    )
    .await;
    let (_, headers, _) = send(&always, json_post("/api/login", "localhost:8000", &login)).await;
    assert!(set_cookie(&headers).starts_with("__Host-oxtrail_session="));

    let (never, _) = app(|state| state.https = Https::Never).await;
    send(
        &never,
        json_post("/api/signup", "localhost", &credentials()),
    )
    .await;
    let (_, headers, _) = send(&never, json_post("/api/login", "10.0.0.5:8000", &login)).await;
    let cookie = set_cookie(&headers);
    assert!(
        cookie.starts_with("oxtrail_session=") && !cookie.contains("Secure"),
        "{cookie}"
    );
}

/// Signs up through `app` and creates a project; returns its token.
async fn project_token(app: &Router) -> String {
    let (_, headers, _) = send(app, json_post("/api/signup", "localhost", &credentials())).await;
    let cookie = set_cookie(&headers);
    let pair = cookie.split(';').next().unwrap();
    let request = Request::post("/api/projects/")
        .header(header::HOST, "localhost")
        .header(header::COOKIE, pair)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "name": "Shop" }).to_string()))
        .unwrap();
    let (_, _, project) = send(app, request).await;
    project["api_token"].as_str().unwrap().to_owned()
}

fn from(mut request: Request<Body>, peer: &str, forwarded: Option<&str>) -> Request<Body> {
    if let Some(forwarded) = forwarded {
        request
            .headers_mut()
            .insert("x-forwarded-for", forwarded.parse().unwrap());
    }
    let peer: SocketAddr = format!("{peer}:40000").parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    request
}

async fn stored_ips(db: &toasty::Db, count: usize) -> Vec<(String, Option<String>)> {
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let events = Event::all().exec(&mut db.clone()).await.unwrap();
            if events.len() >= count {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the events weren't stored");
    let mut ips: Vec<_> = found
        .into_iter()
        .map(|event| (event.event, event.ip))
        .collect();
    ips.sort();
    ips
}

#[tokio::test]
async fn events_keep_the_address_a_trusted_proxy_saw() {
    let (app, db) = app(|_| {}).await;
    let token = project_token(&app).await;
    let event = |name: &str| {
        let body = json!({ "api_key": token, "batch": [{ "event": name, "distinct_id": "d" }] });
        Request::post("/batch/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let v1 = |name: &str| {
        let body = json!({ "created_at": "2026-12-01T10:00:00Z", "batch": [{ "event": name,
            "distinct_id": "d", "uuid": uuid::Uuid::now_v7(), "timestamp": "2026-12-01T10:00:00Z",
            "properties": {} }] });
        Request::post("/i/v1/analytics/events")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("posthog-sdk-info", "posthog-node/6.0.0")
            .header(header::USER_AGENT, "posthog-node/6.0.0")
            .header("posthog-attempt", "1")
            .header("posthog-request-id", uuid::Uuid::now_v7().to_string())
            .header("posthog-request-timestamp", "2026-12-01T10:00:00Z")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    // The review's spoof: a client on the internet writes its own X-Forwarded-For.
    let direct = from(event("direct"), "203.0.113.7", Some("192.0.2.66"));
    assert_eq!(send(&app, direct).await.0, StatusCode::OK);
    // Through a proxy on the private network, the last address it appended is the client's.
    let proxied = from(
        event("proxied"),
        "10.0.0.2",
        Some("192.0.2.66, 198.51.100.4"),
    );
    assert_eq!(send(&app, proxied).await.0, StatusCode::OK);
    let modern = from(v1("v1 proxied"), "172.18.0.3", Some("198.51.100.5"));
    let (status, _, body) = send(&app, modern).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored_ips(&db, 3).await,
        [
            ("direct".to_owned(), Some("203.0.113.7".to_owned())),
            ("proxied".to_owned(), Some("198.51.100.4".to_owned())),
            ("v1 proxied".to_owned(), Some("198.51.100.5".to_owned())),
        ]
    );
}

#[tokio::test]
async fn trusted_proxies_can_be_counted_or_none() {
    let (none, db) = app(|state| state.proxies = Proxies::Count(0)).await;
    let token = project_token(&none).await;
    let event = |name: &str| {
        let body = json!({ "api_key": token, "batch": [{ "event": name, "distinct_id": "d" }] });
        Request::post("/batch/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let request = from(event("peer"), "10.0.0.2", Some("198.51.100.4"));
    send(&none, request).await;
    assert_eq!(
        stored_ips(&db, 1).await,
        [("peer".to_owned(), Some("10.0.0.2".to_owned()))]
    );

    let (two, db) = app(|state| state.proxies = Proxies::Count(2)).await;
    let token = project_token(&two).await;
    let body = json!({ "api_key": token, "batch": [{ "event": "two hops", "distinct_id": "d" }] });
    let request = Request::post("/batch/")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let request = from(
        request,
        "10.0.0.2",
        Some("192.0.2.66, 198.51.100.4, 172.64.0.9"),
    );
    send(&two, request).await;
    assert_eq!(
        stored_ips(&db, 1).await,
        [("two hops".to_owned(), Some("198.51.100.4".to_owned()))]
    );
}

const POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline' https: data:; \
    img-src 'self' data: blob: https:; font-src 'self' data: https:; media-src 'self' data: blob: https:; \
    connect-src 'self'; frame-src 'none'; object-src 'none'; base-uri 'self'; form-action 'self'; \
    frame-ancestors 'none'";

#[tokio::test]
async fn the_dashboard_sends_security_headers_and_intake_does_not() {
    let (app, _) = app(|_| {}).await;
    for (path, host) in [
        ("/", "oxtrail.example.com"),
        ("/project/1/events", "oxtrail.example.com"),
        ("/api/auth/state", "oxtrail.example.com"),
        ("/api/projects/", "localhost:8000"),
        ("/api/not-a-route/", "localhost:8000"),
    ] {
        let (_, headers, _) = send(&app, get(path, host, None)).await;
        let value = |name: &str| headers.get(name).map(|value| value.to_str().unwrap());
        assert_eq!(value("content-security-policy"), Some(POLICY), "{path}");
        assert_eq!(value("x-content-type-options"), Some("nosniff"), "{path}");
        assert_eq!(value("referrer-policy"), Some("same-origin"), "{path}");
        assert_eq!(value("x-frame-options"), Some("DENY"), "{path}");
        let hsts = (host == "oxtrail.example.com").then_some("max-age=31536000");
        assert_eq!(value("strict-transport-security"), hsts, "{path}");
    }

    for request in [
        Request::post("/e/").body(Body::from("data=e30=")),
        Request::post("/batch/").body(Body::from("{}")),
        Request::post("/flags/?v=2").body(Body::from("{}")),
        Request::post("/s/").body(Body::from("[]")),
        Request::post("/i/v1/logs").body(Body::from("{}")),
        Request::post("/api/1/envelope/").body(Body::from("{}")),
        Request::get("/array/phc_x/config.js").body(Body::empty()),
    ] {
        let mut request = request.unwrap();
        let path = request.uri().path().to_owned();
        request
            .headers_mut()
            .insert(header::HOST, "oxtrail.example.com".parse().unwrap());
        let (_, headers, _) = send(&app, request).await;
        for name in [
            "content-security-policy",
            "x-frame-options",
            "strict-transport-security",
        ] {
            assert!(!headers.contains_key(name), "{path} sent {name}");
        }
    }
}
