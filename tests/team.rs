//! Invitations, the user list and personal API keys.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";

async fn app() -> Router {
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, _writer) = EventWriter::start(db.clone(), 10);
    router(AppState::new(db, events))
}

/// Status, the session cookie it set (if any), and the JSON body.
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
        value
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    });
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        cookie,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn sign_up(
    app: &Router,
    email: &str,
    invite: Option<&str>,
) -> (StatusCode, Option<String>, Value) {
    let body = json!({ "name": email, "email": email, "password": PASSWORD, "invite": invite });
    call(app, Method::POST, "/api/signup", None, Some(body)).await
}

#[tokio::test]
async fn an_invitation_lets_one_email_in_once() {
    let app = app().await;
    let admin = sign_up(&app, "ann@example.com", None).await.1.unwrap();

    let (status, _, invite) = call(
        &app,
        Method::POST,
        "/api/invites/",
        Some(&admin),
        Some(json!({ "email": " Bob@Example.com " })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(invite["email"], "bob@example.com");
    let url = invite["url"].as_str().unwrap();
    let token = url.strip_prefix("/signup?invite=").unwrap();

    let (_, _, pending) = call(&app, Method::GET, "/api/invites/", Some(&admin), None).await;
    assert_eq!(pending["results"].as_array().unwrap().len(), 1);
    assert!(
        pending["results"][0].get("url").is_none(),
        "the link is shown only once"
    );
    let (status, _, check) = call(
        &app,
        Method::GET,
        &format!("/api/invites/check?token={token}"),
        None,
        None,
    )
    .await;
    assert_eq!(
        (status, check["email"].as_str()),
        (StatusCode::OK, Some("bob@example.com"))
    );

    // Sign-up stays closed without it, and the link is for Bob only.
    assert_eq!(
        sign_up(&app, "bob@example.com", None).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, _, body) = sign_up(&app, "carol@example.com", Some(token)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invite_email"))
    );

    let (status, cookie, bob) = sign_up(&app, "bob@example.com", Some(token)).await;
    assert_eq!(
        (status, bob["is_admin"].as_bool()),
        (StatusCode::CREATED, Some(false))
    );
    assert!(cookie.is_some());
    let (status, _, body) = sign_up(&app, "bob2@example.com", Some(token)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_invite"))
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            &format!("/api/invites/check?token={token}"),
            None,
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let (_, _, users) = call(&app, Method::GET, "/api/users/", Some(&admin), None).await;
    let emails: Vec<&str> = users["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|user| user["email"].as_str().unwrap())
        .collect();
    assert_eq!(emails, ["ann@example.com", "bob@example.com"]);
}

#[tokio::test]
async fn only_admins_manage_invitations() {
    let app = app().await;
    let admin = sign_up(&app, "ann@example.com", None).await.1.unwrap();
    let (_, _, invite) = call(
        &app,
        Method::POST,
        "/api/invites/",
        Some(&admin),
        Some(json!({ "email": "bob@example.com" })),
    )
    .await;
    let token = invite["url"]
        .as_str()
        .unwrap()
        .strip_prefix("/signup?invite=")
        .unwrap()
        .to_owned();
    let bob = sign_up(&app, "bob@example.com", Some(&token))
        .await
        .1
        .unwrap();

    for (method, path, body) in [
        (Method::GET, "/api/invites/".to_owned(), None),
        (
            Method::POST,
            "/api/invites/".to_owned(),
            Some(json!({ "email": "carol@example.com" })),
        ),
        (
            Method::DELETE,
            format!("/api/invites/{}/", invite["id"].as_str().unwrap()),
            None,
        ),
    ] {
        let (status, _, body) = call(&app, method, &path, Some(&bob), body).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("admin_only")),
            "{path}"
        );
    }

    let (status, _, body) = call(
        &app,
        Method::POST,
        "/api/invites/",
        Some(&admin),
        Some(json!({ "email": "bob@example.com" })),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::CONFLICT, Some("email_taken"))
    );

    let (_, _, carol) = call(
        &app,
        Method::POST,
        "/api/invites/",
        Some(&admin),
        Some(json!({ "email": "carol@example.com" })),
    )
    .await;
    let carol_token = carol["url"]
        .as_str()
        .unwrap()
        .strip_prefix("/signup?invite=")
        .unwrap()
        .to_owned();
    let path = format!("/api/invites/{}/", carol["id"].as_str().unwrap());
    assert_eq!(
        call(&app, Method::DELETE, &path, Some(&admin), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        sign_up(&app, "carol@example.com", Some(&carol_token))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn personal_api_keys_sign_requests_in() {
    let app = app().await;
    let ann = sign_up(&app, "ann@example.com", None).await.1.unwrap();

    let (status, _, key) = call(
        &app,
        Method::POST,
        "/api/personal_api_keys/",
        Some(&ann),
        Some(json!({ "label": "MCP" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let value = key["value"].as_str().unwrap().to_owned();
    assert!(value.starts_with("phx_") && value.len() == 47, "{value}");
    assert_eq!(
        key["mask_value"],
        format!("phx_…{}", &value[value.len() - 4..])
    );

    let (status, _, me) = call(&app, Method::GET, "/api/users/@me/", Some(&value), None).await;
    assert_eq!(
        (status, me["email"].as_str()),
        (StatusCode::OK, Some("ann@example.com"))
    );
    assert_eq!(
        call(&app, Method::GET, "/api/projects/", Some(&value), None)
            .await
            .0,
        StatusCode::OK
    );

    let (_, _, keys) = call(
        &app,
        Method::GET,
        "/api/personal_api_keys/",
        Some(&ann),
        None,
    )
    .await;
    assert_eq!(keys["results"].as_array().unwrap().len(), 1);
    assert!(
        keys["results"][0].get("value").is_none(),
        "the key is shown only once"
    );
    assert!(keys["results"][0]["last_used_at"].is_string());

    assert_eq!(
        call(
            &app,
            Method::GET,
            "/api/users/@me/",
            Some("phx_not-a-real-key"),
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let path = format!("/api/personal_api_keys/{}/", key["id"].as_str().unwrap());
    assert_eq!(
        call(&app, Method::DELETE, &path, Some(&ann), None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, Method::GET, "/api/users/@me/", Some(&value), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn what_posthogs_mcp_server_reads_first() {
    let app = app().await;
    let ann = sign_up(&app, "ann@example.com", None).await.1.unwrap();
    let (_, _, key) = call(
        &app,
        Method::POST,
        "/api/personal_api_keys/",
        Some(&ann),
        Some(json!({ "label": "MCP" })),
    )
    .await;
    let key = key["value"].as_str().unwrap().to_owned();
    let (_, _, project) = call(
        &app,
        Method::POST,
        "/api/projects/",
        Some(&ann),
        Some(json!({ "name": "Shop" })),
    )
    .await;

    let (status, _, me) = call(&app, Method::GET, "/api/users/@me/", Some(&key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["distinct_id"], me["id"]);
    assert_eq!(me["team"]["id"], project["id"]);
    assert_eq!(me["team"]["uuid"], project["uuid"]);
    assert!(me["team"]["id"].is_i64(), "{me}");
    let organization = me["organization"]["id"].as_str().unwrap().to_owned();
    assert_eq!(me["organizations"][0]["id"], organization.as_str());

    let (status, _, current) = call(
        &app,
        Method::GET,
        "/api/personal_api_keys/@current",
        Some(&key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(current["scopes"], json!(["*"]));
    assert_eq!(current["scoped_teams"], Value::Null);
    assert_eq!(
        call(
            &app,
            Method::GET,
            "/api/personal_api_keys/@current",
            Some(&ann),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND,
        "a session isn't a key"
    );

    let (_, _, organizations) =
        call(&app, Method::GET, "/api/organizations/", Some(&key), None).await;
    assert_eq!(organizations["results"][0]["id"], organization.as_str());
    let (_, _, projects) = call(
        &app,
        Method::GET,
        &format!("/api/organizations/{organization}/projects/"),
        Some(&key),
        None,
    )
    .await;
    assert_eq!(projects["results"][0]["id"], project["id"]);
    assert_eq!(
        projects["results"][0]["test_account_filters_default_checked"],
        false
    );
    assert_eq!(
        call(
            &app,
            Method::GET,
            "/api/organizations/@current/",
            Some(&key),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
}
