//! Answering a departed or compromised user (exposure review finding 10): an admin removes them,
//! a user changes their password, a project's token is reset.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::auth::throttle::{Limits, Rate};
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const NEW_PASSWORD: &str = "a brand new passphrase";

async fn app(configure: impl FnOnce(&mut AppState)) -> Router {
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, _writer) = EventWriter::start(db.clone(), 10);
    let mut state = AppState::new(db, events);
    state.allow_registration = true;
    configure(&mut state);
    router(state)
}

/// Status, the session cookie it set (if any), and the JSON body; `auth` is a cookie or a `phx_` key.
async fn call(
    app: &Router,
    method: Method,
    path: &str,
    auth: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Option<String>, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(auth) = auth {
        request = if auth.starts_with("phx_") {
            request.header(header::AUTHORIZATION, format!("Bearer {auth}"))
        } else {
            request.header(header::COOKIE, auth)
        };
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
        let pair = value.to_str().unwrap().split(';').next().unwrap();
        pair.to_owned()
    });
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, cookie, body)
}

/// Signs `email` up; returns its session cookie and user id.
async fn sign_up(app: &Router, email: &str) -> (String, String) {
    let body = json!({ "name": email, "email": email, "password": PASSWORD });
    let (status, cookie, user) = call(app, Method::POST, "/api/signup", None, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);
    (cookie.unwrap(), user["id"].as_str().unwrap().to_owned())
}

async fn log_in(app: &Router, email: &str, password: &str) -> (StatusCode, Option<String>) {
    let body = json!({ "email": email, "password": password });
    let (status, cookie, _) = call(app, Method::POST, "/api/login", None, Some(body)).await;
    (status, cookie)
}

async fn personal_key(app: &Router, cookie: &str) -> String {
    let body = json!({ "label": "MCP" });
    let path = "/api/personal_api_keys/";
    let (_, _, key) = call(app, Method::POST, path, Some(cookie), Some(body)).await;
    key["value"].as_str().unwrap().to_owned()
}

async fn me(app: &Router, auth: &str) -> StatusCode {
    call(app, Method::GET, "/api/users/@me/", Some(auth), None)
        .await
        .0
}

#[tokio::test]
async fn an_admin_removes_a_user_and_their_access_ends_at_once() {
    let app = app(|_| {}).await;
    let (ann, _) = sign_up(&app, "ann@example.com").await;
    let (bob, bob_id) = sign_up(&app, "bob@example.com").await;
    let (_, bob_elsewhere) = log_in(&app, "bob@example.com", PASSWORD).await;
    let bob_elsewhere = bob_elsewhere.unwrap();
    let bob_key = personal_key(&app, &bob).await;
    for auth in [&bob, &bob_elsewhere, &bob_key] {
        assert_eq!(me(&app, auth).await, StatusCode::OK);
    }

    // PostHog's route: DELETE /api/organizations/:id/members/:user_uuid/.
    let path = format!("/api/organizations/@current/members/{bob_id}/");
    let (status, _, _) = call(&app, Method::DELETE, &path, Some(&ann), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    for auth in [&bob, &bob_elsewhere, &bob_key] {
        assert_eq!(me(&app, auth).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        log_in(&app, "bob@example.com", PASSWORD).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (_, _, users) = call(&app, Method::GET, "/api/users/", Some(&ann), None).await;
    let emails: Vec<&str> = users["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|user| user["email"].as_str().unwrap())
        .collect();
    assert_eq!(emails, ["ann@example.com"]);
    let (status, _, _) = call(&app, Method::DELETE, &path, Some(&ann), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn only_an_admin_removes_users_and_never_the_last_admin() {
    let app = app(|_| {}).await;
    let (ann, ann_id) = sign_up(&app, "ann@example.com").await;
    let (bob, bob_id) = sign_up(&app, "bob@example.com").await;

    let ann_path = format!("/api/organizations/@current/members/{ann_id}/");
    let (status, _, body) = call(&app, Method::DELETE, &ann_path, Some(&bob), None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("admin_only"))
    );
    let bob_path = format!("/api/organizations/@current/members/{bob_id}/");
    let (status, _, _) = call(&app, Method::DELETE, &bob_path, Some(&bob), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, body) = call(&app, Method::DELETE, &ann_path, Some(&ann), None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("last_admin"))
    );
    assert_eq!(me(&app, &ann).await, StatusCode::OK);
    let other_org = "/api/organizations/00000000-0000-0000-0000-000000000001/members/";
    let path = format!("{other_org}{bob_id}/");
    let (status, _, _) = call(&app, Method::DELETE, &path, Some(&ann), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn changing_a_password_ends_the_other_sessions() {
    let app = app(|_| {}).await;
    let (here, _) = sign_up(&app, "ann@example.com").await;
    let (_, elsewhere) = log_in(&app, "ann@example.com", PASSWORD).await;
    let elsewhere = elsewhere.unwrap();
    let key = personal_key(&app, &here).await;
    let change = |body: Value| {
        let app = app.clone();
        let here = here.clone();
        async move {
            call(
                &app,
                Method::PATCH,
                "/api/users/@me/",
                Some(&here),
                Some(body),
            )
            .await
        }
    };

    // PostHog's PATCH /api/users/@me/ with `current_password` and `password`, and its answers.
    let (status, _, body) = change(json!({ "password": NEW_PASSWORD })).await;
    assert_eq!(
        (status, body["code"].as_str(), body["attr"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("required"),
            Some("current_password")
        )
    );
    let wrong = json!({ "current_password": "not my password", "password": NEW_PASSWORD });
    let (status, _, body) = change(wrong).await;
    assert_eq!(
        (status, body["code"].as_str(), body["attr"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("incorrect_password"),
            Some("current_password")
        )
    );
    assert_eq!(body["detail"], "Your current password is incorrect.");
    let short = json!({ "current_password": PASSWORD, "password": "short" });
    let (status, _, body) = change(short).await;
    assert_eq!(
        (status, body["code"].as_str(), body["attr"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("password_length"),
            Some("password")
        )
    );
    assert_eq!(me(&app, &elsewhere).await, StatusCode::OK);

    let (status, _, user) =
        change(json!({ "current_password": PASSWORD, "password": NEW_PASSWORD })).await;
    assert_eq!(
        (status, user["email"].as_str()),
        (StatusCode::OK, Some("ann@example.com"))
    );
    assert_eq!(me(&app, &here).await, StatusCode::OK);
    assert_eq!(me(&app, &elsewhere).await, StatusCode::UNAUTHORIZED);
    assert_eq!(me(&app, &key).await, StatusCode::OK);
    assert_eq!(
        log_in(&app, "ann@example.com", PASSWORD).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        log_in(&app, "ann@example.com", NEW_PASSWORD).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn password_changes_are_throttled_per_user() {
    let app = app(|state| {
        state.limits = Arc::new(Limits {
            password_change: Rate::new(2, Duration::from_secs(60)),
            ..Limits::default()
        });
    })
    .await;
    let (here, _) = sign_up(&app, "ann@example.com").await;
    let wrong = json!({ "current_password": "not my password", "password": NEW_PASSWORD });
    for _ in 0..2 {
        let answer = call(
            &app,
            Method::PATCH,
            "/api/users/@me/",
            Some(&here),
            Some(wrong.clone()),
        )
        .await;
        assert_eq!(answer.0, StatusCode::BAD_REQUEST);
    }
    let right = json!({ "current_password": PASSWORD, "password": NEW_PASSWORD });
    let (status, _, body) = call(
        &app,
        Method::PATCH,
        "/api/users/@me/",
        Some(&here),
        Some(right),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("throttled"))
    );
}

#[tokio::test]
async fn resetting_a_project_token_stops_the_old_one_at_once() {
    let app = app(|_| {}).await;
    let (ann, _) = sign_up(&app, "ann@example.com").await;
    let (bob, _) = sign_up(&app, "bob@example.com").await;
    let body = json!({ "name": "Shop" });
    let (_, _, project) = call(&app, Method::POST, "/api/projects/", Some(&ann), Some(body)).await;
    let id = project["id"].as_str().unwrap();
    let old = project["api_token"].as_str().unwrap().to_owned();

    let flags = |token: String| {
        let app = app.clone();
        async move {
            let body = json!({ "token": token, "distinct_id": "visitor" });
            call(&app, Method::POST, "/flags/?v=2", None, Some(body))
                .await
                .0
        }
    };
    // The old token is in the token cache now.
    assert_eq!(flags(old.clone()).await, StatusCode::OK);

    let path = format!("/api/projects/{id}/reset_token/");
    let (status, _, body) = call(&app, Method::PATCH, &path, Some(&bob), None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("admin_only"))
    );
    let (status, _, project) = call(&app, Method::PATCH, &path, Some(&ann), None).await;
    assert_eq!(status, StatusCode::OK);
    let new = project["api_token"].as_str().unwrap().to_owned();
    assert!(new.starts_with("phc_") && new != old, "{new}");
    assert_eq!(project["id"].as_str(), Some(id));

    assert_eq!(flags(old).await, StatusCode::UNAUTHORIZED);
    assert_eq!(flags(new.clone()).await, StatusCode::OK);
    let (_, _, again) = call(
        &app,
        Method::GET,
        &format!("/api/projects/{id}/"),
        Some(&bob),
        None,
    )
    .await;
    assert_eq!(again["api_token"].as_str(), Some(new.as_str()));
}
