//! Sign-in under attack (exposure review finding 6): guessing is refused per account and per client
//! address as PostHog refuses it, and Argon2 runs a few at a time.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::auth::password::Gate;
use oxtrail::auth::throttle::{Limits, Lockout, Rate};
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

async fn app(configure: impl FnOnce(&mut AppState)) -> Router {
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, _writer) = EventWriter::start(db.clone(), 10);
    let mut state = AppState::new(db, events);
    configure(&mut state);
    router(state)
}

fn limits(sign_in: u32, sign_up: u32) -> Arc<Limits> {
    Arc::new(Limits {
        sign_in: Lockout::new(sign_in, Duration::from_secs(600)),
        sign_up: Rate::new(sign_up, Duration::from_secs(3_600)),
        ..Limits::default()
    })
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

/// A JSON POST from `peer`, with `X-Forwarded-For: forwarded` when given.
async fn post(
    app: &Router,
    path: &str,
    peer: &str,
    forwarded: Option<&str>,
    body: Value,
) -> Answer {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(forwarded) = forwarded {
        request = request.header("x-forwarded-for", forwarded);
    }
    let mut request = request.body(Body::from(body.to_string())).unwrap();
    let peer: SocketAddr = format!("{peer}:40000").parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

fn credentials(email: &str, password: &str) -> Value {
    json!({ "email": email, "password": password })
}

async fn sign_up(app: &Router, peer: &str, email: &str) -> Answer {
    let body = json!({ "name": email, "email": email, "password": PASSWORD });
    post(app, "/api/signup", peer, None, body).await
}

fn locked_out() -> Value {
    json!({
        "type": "authentication_error",
        "code": "too_many_failed_attempts",
        "detail": "Too many failed login attempts. Please try again in 10 minutes.",
        "attr": null,
    })
}

#[tokio::test]
async fn guessing_one_account_locks_it_from_every_address() {
    let app = app(|state| {
        state.allow_registration = true;
        state.limits = limits(3, 100);
    })
    .await;
    sign_up(&app, "198.51.100.1", "ann@example.com").await;
    sign_up(&app, "198.51.100.1", "bob@example.com").await;

    let wrong = credentials("ann@example.com", "not the password");
    for peer in ["203.0.113.1", "203.0.113.2"] {
        let answer = post(&app, "/api/login", peer, None, wrong.clone()).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    }
    // The failure that reaches the limit answers with the lockout, as django-axes does for PostHog.
    let answer = post(&app, "/api/login", "203.0.113.3", None, wrong).await;
    assert_eq!(
        (answer.status, &answer.body),
        (StatusCode::FORBIDDEN, &locked_out())
    );
    let right = credentials("ann@example.com", PASSWORD);
    let answer = post(&app, "/api/login", "203.0.113.4", None, right).await;
    assert_eq!(
        (answer.status, &answer.body),
        (StatusCode::FORBIDDEN, &locked_out())
    );
    let wait: u64 = answer.headers[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((590..=600).contains(&wait), "{wait}");

    let other = credentials("bob@example.com", PASSWORD);
    let answer = post(&app, "/api/login", "203.0.113.5", None, other).await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn guessing_from_one_address_locks_that_address_out() {
    let app = app(|state| {
        state.allow_registration = true;
        state.limits = limits(3, 100);
    })
    .await;
    sign_up(&app, "198.51.100.1", "ann@example.com").await;

    for email in ["a@example.com", "b@example.com", "c@example.com"] {
        let wrong = credentials(email, "not the password");
        post(&app, "/api/login", "203.0.113.9", None, wrong).await;
    }
    let right = credentials("ann@example.com", PASSWORD);
    let answer = post(&app, "/api/login", "203.0.113.9", None, right.clone()).await;
    assert_eq!(
        (answer.status, &answer.body),
        (StatusCode::FORBIDDEN, &locked_out())
    );
    let answer = post(&app, "/api/login", "203.0.113.10", None, right).await;
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn a_forwarded_for_header_from_the_client_does_not_change_its_address() {
    let app = app(|state| {
        state.allow_registration = true;
        state.limits = limits(3, 100);
    })
    .await;
    sign_up(&app, "198.51.100.1", "ann@example.com").await;

    // A public peer is the client itself: whatever it writes in X-Forwarded-For is ignored.
    for (index, email) in ["a@example.com", "b@example.com", "c@example.com"]
        .iter()
        .enumerate()
    {
        let forged = format!("192.0.2.{index}");
        let wrong = credentials(email, "not the password");
        post(&app, "/api/login", "203.0.113.20", Some(&forged), wrong).await;
    }
    let right = credentials("ann@example.com", PASSWORD);
    let answer = post(
        &app,
        "/api/login",
        "203.0.113.20",
        Some("192.0.2.99"),
        right,
    )
    .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);

    // Behind a proxy on a private network, the address it appended last is the client's.
    for email in ["d@example.com", "e@example.com", "f@example.com"] {
        let wrong = credentials(email, "not the password");
        let forwarded = "192.0.2.50, 203.0.113.30";
        post(&app, "/api/login", "10.0.0.2", Some(forwarded), wrong).await;
    }
    let right = credentials("ann@example.com", PASSWORD);
    let locked = post(
        &app,
        "/api/login",
        "10.0.0.2",
        Some("203.0.113.30"),
        right.clone(),
    )
    .await;
    assert_eq!(locked.status, StatusCode::FORBIDDEN);
    let other = post(&app, "/api/login", "10.0.0.2", Some("203.0.113.31"), right).await;
    assert_eq!(other.status, StatusCode::OK);
}

#[tokio::test]
async fn argon2_runs_a_few_at_a_time_and_refuses_a_crowd() {
    let app = app(|state| state.passwords = Gate::new(1, 1)).await;
    sign_up(&app, "198.51.100.1", "ann@example.com").await;

    // The review's 100 concurrent sign-ins: each used to take 19 MiB of Argon2 at once.
    let attempts: Vec<_> = (0..20)
        .map(|index| {
            let app = app.clone();
            tokio::spawn(async move {
                let peer = format!("203.0.113.{index}");
                let wrong = credentials(&format!("guess{index}@example.com"), "not it at all");
                post(&app, "/api/login", &peer, None, wrong).await
            })
        })
        .collect();
    let mut busy = 0;
    for attempt in attempts {
        let answer = attempt.await.unwrap();
        match answer.status {
            StatusCode::UNAUTHORIZED => {}
            StatusCode::SERVICE_UNAVAILABLE => {
                assert_eq!(answer.body["code"], "busy");
                assert!(answer.headers.contains_key(header::RETRY_AFTER));
                busy += 1;
            }
            other => panic!("unexpected {other}"),
        }
    }
    assert!(busy >= 10, "only {busy} of 20 were refused");
}

#[tokio::test]
async fn sign_up_and_invitations_are_throttled_per_address() {
    let app = app(|state| {
        state.allow_registration = true;
        state.limits = limits(100, 2);
    })
    .await;
    let first = sign_up(&app, "203.0.113.40", "ann@example.com").await;
    assert_eq!(first.status, StatusCode::CREATED);
    let refused = post(
        &app,
        "/api/signup",
        "203.0.113.40",
        None,
        json!({ "name": "B", "email": "bob@example.com", "password": "short" }),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    // PostHog's SignupAttemptIPThrottle: every attempt counts, whatever its outcome.
    let throttled = sign_up(&app, "203.0.113.40", "carol@example.com").await;
    assert_eq!(throttled.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(throttled.body["type"], "throttled_error");
    assert_eq!(throttled.body["code"], "throttled");
    assert_eq!(throttled.body["attr"], Value::Null);
    let detail = throttled.body["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("Request was throttled. Expected available in "),
        "{detail}"
    );
    assert!(throttled.headers.contains_key(header::RETRY_AFTER));

    let invited = json!({
        "name": "Dan", "email": "dan@example.com", "password": PASSWORD, "invite": "made-up"
    });
    let answer = post(&app, "/api/signup", "203.0.113.40", None, invited).await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);

    let elsewhere = sign_up(&app, "203.0.113.41", "carol@example.com").await;
    assert_eq!(elsewhere.status, StatusCode::CREATED);
}

#[tokio::test]
async fn sign_in_bodies_are_small() {
    let app = app(|_| {}).await;
    let huge = credentials("ann@example.com", &"x".repeat(1024 * 1024));
    let answer = post(&app, "/api/login", "203.0.113.50", None, huge).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
}
