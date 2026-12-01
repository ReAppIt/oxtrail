//! Personal API keys (`phx_…`): `Authorization: Bearer` signs a request in as the key's user.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::session::token_hash;
use super::{CurrentUser, problem, unavailable};
use crate::api::rows::iso;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{PersonalApiKey, User};
use crate::projects::new_key;

/// `last_used_at_ms` is written at most this often.
const TOUCH_MS: i64 = 5 * 60 * 1_000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/personal_api_keys/", get(list).post(create))
        .route("/api/personal_api_keys/@current", get(current))
        .route("/api/personal_api_keys/@current/", get(current))
        .route("/api/personal_api_keys/{id}/", delete(remove))
}

fn key_json(key: &PersonalApiKey) -> Value {
    json!({
        "id": key.id,
        "label": key.label,
        "mask_value": format!("phx_…{}", key.last_four),
        "created_at": iso(key.created_at_ms),
        "last_used_at": key.last_used_at_ms.map(iso),
    })
}

async fn list(CurrentUser(user): CurrentUser, State(state): State<AppState>) -> Response {
    let mut db = state.db.clone();
    match PersonalApiKey::filter_by_user_id(user.id)
        .exec(&mut db)
        .await
    {
        Ok(mut keys) => {
            keys.sort_by_key(|key| -key.created_at_ms);
            let results: Vec<Value> = keys.iter().map(key_json).collect();
            Json(json!({ "results": results, "next": null })).into_response()
        }
        Err(error) => unavailable(error),
    }
}

#[derive(Deserialize)]
struct NewKey {
    label: String,
}

/// Answers with the key itself this once: only its hash is kept.
async fn create(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Json(body): Json<NewKey>,
) -> Response {
    let label = body.label.trim();
    if label.is_empty() || label.chars().count() > 100 {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid_label",
            "Enter a label of up to 100 characters.",
        );
    }
    let value = match new_key("phx_") {
        Ok(value) => value,
        Err(error) => return unavailable(error),
    };
    let mut db = state.db.clone();
    let created = toasty::create!(PersonalApiKey {
        user_id: user.id,
        label,
        key_hash: token_hash(&value),
        last_four: value[value.len() - 4..].to_owned(),
        created_at_ms: now_ms(),
        last_used_at_ms: None::<i64>,
    })
    .exec(&mut db)
    .await;
    match created {
        Ok(key) => {
            let mut answer = key_json(&key);
            answer["value"] = json!(value);
            (StatusCode::CREATED, Json(answer)).into_response()
        }
        Err(error) => unavailable(error),
    }
}

async fn remove(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let not_found = || problem(StatusCode::NOT_FOUND, "not_found", "There is no such key.");
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return not_found();
    };
    let mut db = state.db.clone();
    match PersonalApiKey::filter_by_id(id).first().exec(&mut db).await {
        Ok(Some(key)) if key.user_id == user.id => match key.delete().exec(&mut db).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => unavailable(error),
        },
        Ok(_) => not_found(),
        Err(error) => unavailable(error),
    }
}

/// The user a `Bearer phx_…` header names; `None` without one or for an unknown key.
/// The personal API key in `Authorization: Bearer phx_…`, touched when last used long enough ago.
async fn bearer_key(
    db: &mut toasty::Db,
    headers: &HeaderMap,
) -> toasty::Result<Option<PersonalApiKey>> {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| value.starts_with("phx_"))
    else {
        return Ok(None);
    };
    let Some(mut key) = PersonalApiKey::filter_by_key_hash(token_hash(value))
        .first()
        .exec(db)
        .await?
    else {
        return Ok(None);
    };
    let now = now_ms();
    // Noting the use is a convenience: the request goes on without it.
    if key.last_used_at_ms.is_none_or(|last| now - last > TOUCH_MS)
        && let Err(error) = toasty::update!(key {
            last_used_at_ms: Some(now)
        })
        .exec(db)
        .await
    {
        tracing::warn!(%error, "couldn't note a personal API key's use");
    }
    Ok(Some(key))
}

pub(super) async fn user(db: &mut toasty::Db, headers: &HeaderMap) -> toasty::Result<Option<User>> {
    match bearer_key(db, headers).await? {
        Some(key) => User::filter_by_id(key.user_id).first().exec(db).await,
        None => Ok(None),
    }
}

/// `GET /api/personal_api_keys/@current`: the key this request signed in with, as PostHog's MCP server reads it.
/// Keys aren't scoped yet, so each can do everything its user can.
async fn current(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let mut db = state.db.clone();
    match bearer_key(&mut db, &headers).await {
        Ok(Some(key)) => {
            let mut json = key_json(&key);
            if let Some(object) = json.as_object_mut() {
                object.insert("scopes".into(), json!(["*"]));
                object.insert("scoped_teams".into(), Value::Null);
                object.insert("scoped_organizations".into(), Value::Null);
                object.insert("user_distinct_id".into(), json!(key.user_id.to_string()));
            }
            Json(json).into_response()
        }
        Ok(None) => problem(
            StatusCode::NOT_FOUND,
            "not_found",
            "This request isn't signed with a personal API key.",
        ),
        Err(error) => unavailable(error),
    }
}
