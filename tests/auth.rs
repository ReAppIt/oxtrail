//! Dashboard sign-in over HTTP: first user, closed sign-up, sessions.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn app(allow_registration: bool) -> Router {
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, _writer) = EventWriter::start(db.clone(), 10);
    let mut state = AppState::new(db, events);
    state.allow_registration = allow_registration;
    router(state)
}

/// Status, the session cookie it set (if any), and the JSON body.
async fn call(
    app: &Router,
    method: Method,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Option<String>, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cookie = response.headers().get(header::SET_COOKIE).map(|value| {
        value
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    });
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, cookie, body)
}

fn sign_up(email: &str) -> Value {
    json!({ "name": "Ann", "email": email, "password": "correct horse battery" })
}

#[tokio::test]
async fn the_first_user_becomes_admin_then_sign_up_closes() {
    let app = app(false).await;
    let (_, _, state) = call(&app, Method::GET, "/api/auth/state", None, None).await;
    assert_eq!(
        state,
        json!({ "user": null, "has_users": false, "sign_up_open": true })
    );

    let (status, cookie, user) = call(
        &app,
        Method::POST,
        "/api/signup",
        None,
        Some(sign_up(" Ann@Example.com ")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        (user["email"].as_str(), user["is_admin"].as_bool()),
        (Some("ann@example.com"), Some(true))
    );
    let cookie = cookie.expect("a session cookie");
    assert!(cookie.starts_with("oxtrail_session="));

    let (status, _, me) = call(&app, Method::GET, "/api/users/@me/", Some(&cookie), None).await;
    assert_eq!(
        (status, me["email"].as_str()),
        (StatusCode::OK, Some("ann@example.com"))
    );
    let (_, _, state) = call(&app, Method::GET, "/api/auth/state", Some(&cookie), None).await;
    assert_eq!(
        (
            state["has_users"].as_bool(),
            state["sign_up_open"].as_bool()
        ),
        (Some(true), Some(false))
    );
    assert_eq!(state["user"]["name"], "Ann");

    let (status, cookie, body) = call(
        &app,
        Method::POST,
        "/api/signup",
        None,
        Some(sign_up("bob@example.com")),
    )
    .await;
    assert_eq!(
        (status, cookie, body["code"].as_str()),
        (StatusCode::FORBIDDEN, None, Some("registration_closed"))
    );
}

#[tokio::test]
async fn open_registration_lets_others_sign_up_as_members() {
    let app = app(true).await;
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/api/signup",
            None,
            Some(sign_up("ann@example.com"))
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let (status, _, user) = call(
        &app,
        Method::POST,
        "/api/signup",
        None,
        Some(sign_up("bob@example.com")),
    )
    .await;
    assert_eq!(
        (status, user["is_admin"].as_bool()),
        (StatusCode::CREATED, Some(false))
    );
    let (status, _, body) = call(
        &app,
        Method::POST,
        "/api/signup",
        None,
        Some(sign_up("BOB@example.com")),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("email_taken"))
    );
}

#[tokio::test]
async fn sign_up_checks_its_input() {
    let app = app(false).await;
    for (body, code) in [
        (
            json!({ "name": "Ann", "email": "ann@example.com", "password": "short" }),
            "password_length",
        ),
        (
            json!({ "name": "Ann", "email": "ann@example.com", "password": "Password1234" }),
            "password_common",
        ),
        (
            json!({ "name": "Ann", "email": "not-an-email", "password": "correct horse battery" }),
            "invalid_email",
        ),
        (
            json!({ "name": "  ", "email": "ann@example.com", "password": "correct horse battery" }),
            "invalid_name",
        ),
    ] {
        let (status, _, answer) = call(&app, Method::POST, "/api/signup", None, Some(body)).await;
        assert_eq!(
            (status, answer["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some(code))
        );
    }
    // Nothing was created, so the first real sign-up still becomes the admin.
    let (_, _, user) = call(
        &app,
        Method::POST,
        "/api/signup",
        None,
        Some(sign_up("ann@example.com")),
    )
    .await;
    assert_eq!(user["is_admin"], true);
}

#[tokio::test]
async fn sign_in_and_sign_out() {
    let app = app(false).await;
    call(
        &app,
        Method::POST,
        "/api/signup",
        None,
        Some(sign_up("ann@example.com")),
    )
    .await;

    for (email, password) in [
        ("ann@example.com", "wrong password here"),
        ("nobody@example.com", "correct horse battery"),
    ] {
        let (status, cookie, body) = call(
            &app,
            Method::POST,
            "/api/login",
            None,
            Some(json!({ "email": email, "password": password })),
        )
        .await;
        assert_eq!(
            (status, cookie, body["code"].as_str()),
            (StatusCode::UNAUTHORIZED, None, Some("invalid_credentials"))
        );
    }

    let (status, cookie, user) = call(
        &app,
        Method::POST,
        "/api/login",
        None,
        Some(json!({ "email": "ANN@example.com", "password": "correct horse battery" })),
    )
    .await;
    assert_eq!(
        (status, user["email"].as_str()),
        (StatusCode::OK, Some("ann@example.com"))
    );
    let cookie = cookie.unwrap();
    assert_eq!(
        call(&app, Method::GET, "/api/users/@me", Some(&cookie), None)
            .await
            .0,
        StatusCode::OK
    );

    let (status, cleared, _) = call(&app, Method::POST, "/api/logout", Some(&cookie), None).await;
    assert_eq!(
        (status, cleared.as_deref()),
        (StatusCode::NO_CONTENT, Some("oxtrail_session="))
    );
    let (status, _, body) = call(&app, Method::GET, "/api/users/@me/", Some(&cookie), None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("not_authenticated"))
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            "/api/users/@me/",
            Some("oxtrail_session=made-up"),
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn sign_in_only_takes_json() {
    // A cross-site form can't send JSON without a CORS preflight, which /api never grants.
    let app = app(false).await;
    let request = Request::post("/api/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("email=ann%40example.com&password=x"))
        .unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
}
