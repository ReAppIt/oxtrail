//! Answering a departed or compromised user: changing one's own password, and an admin removing
//! a member, in PostHog's routes and answers.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::invites::refuse_non_admin;
use super::{
    CurrentUser, UserJson, busy, me_json, password, problem, session, throttled, unavailable,
};
use crate::http::AppState;
use crate::models::{PersonalApiKey, Session, User};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/users/@me/", get(me).patch(update_me))
        .route(
            "/api/organizations/{organization}/members/{user}/",
            delete(remove_member),
        )
}

async fn me(CurrentUser(user): CurrentUser, State(state): State<AppState>) -> Response {
    me_json(&state, &user).await
}

/// What `PATCH /api/users/@me/` may change: only the password, so far.
#[derive(Deserialize)]
struct UserChanges {
    current_password: Option<String>,
    password: Option<String>,
}

/// A field's refusal, as PostHog's REST framework answers it.
fn invalid(code: &str, detail: &str, attr: &str) -> Response {
    let body = json!({ "type": "validation_error", "code": code, "detail": detail, "attr": attr });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// Changes the password with the current one, then ends every other session of the user.
async fn update_me(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(changes): Json<UserChanges>,
) -> Response {
    let Some(new_password) = changes.password.filter(|password| !password.is_empty()) else {
        return me_json(&state, &user).await;
    };
    if changes.current_password.is_some()
        && let Err(wait) = state
            .limits
            .password_change
            .take(&format!("user:{}", user.id))
    {
        return throttled(wait);
    }
    let Some(current) = changes
        .current_password
        .filter(|current| !current.is_empty())
    else {
        return invalid(
            "required",
            "This field is required when updating your password.",
            "current_password",
        );
    };
    match state
        .passwords
        .verify(current, user.password_hash.clone())
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return invalid(
                "incorrect_password",
                "Your current password is incorrect.",
                "current_password",
            );
        }
        Err(password::Busy) => return busy(),
    }
    match password::check(&new_password) {
        Ok(()) => {}
        Err(password::Problem::Length) => {
            return invalid("password_length", "Use 12 to 128 characters.", "password");
        }
        Err(password::Problem::Common) => {
            return invalid(
                "password_common",
                "This password is too common.",
                "password",
            );
        }
    }
    let password_hash = match state.passwords.hash(new_password).await {
        Ok(Ok(hash)) => hash,
        Ok(Err(error)) => return unavailable(error),
        Err(password::Busy) => return busy(),
    };
    let mut db = state.db.clone();
    let keep = session::token(&headers, state.https.secure(&headers));
    let mut user = user;
    let changed = async {
        let mut tx = db.transaction().await?;
        toasty::update!(user {
            password_hash: password_hash
        })
        .exec(&mut tx)
        .await?;
        session::end_others(&mut tx, user.id, keep).await?;
        tx.commit().await
    }
    .await;
    match changed {
        Ok(()) => Json(UserJson::from(&user)).into_response(),
        Err(error) => unavailable(error),
    }
}

/// PostHog's `DELETE /api/organizations/:id/members/:user_uuid/`: an admin removes someone, whose
/// sessions and personal API keys go with them. The last admin stays.
async fn remove_member(
    CurrentUser(admin): CurrentUser,
    State(state): State<AppState>,
    Path((organization, user)): Path<(String, String)>,
) -> Response {
    let no_member = || {
        problem(
            StatusCode::NOT_FOUND,
            "not_found",
            "There is no such member.",
        )
    };
    if !crate::organization::matches(&organization) {
        return problem(
            StatusCode::NOT_FOUND,
            "not_found",
            "There is no such organization.",
        );
    }
    if let Some(response) = refuse_non_admin(&admin) {
        return response;
    }
    let Ok(id) = uuid::Uuid::parse_str(&user) else {
        return no_member();
    };
    let mut db = state.db.clone();
    let removed = async {
        let mut tx = db.transaction().await?;
        let Some(member) = User::filter_by_id(id).first().exec(&mut tx).await? else {
            return Ok(Err(no_member()));
        };
        if member.is_admin {
            let admins = User::all().exec(&mut tx).await?;
            if admins.iter().filter(|user| user.is_admin).count() <= 1 {
                return Ok(Err(problem(
                    StatusCode::BAD_REQUEST,
                    "last_admin",
                    "The last admin can't be removed.",
                )));
            }
        }
        Session::filter_by_user_id(id)
            .delete()
            .exec(&mut tx)
            .await?;
        PersonalApiKey::filter_by_user_id(id)
            .delete()
            .exec(&mut tx)
            .await?;
        crate::errors::issues::forget_user(&mut tx, id).await?;
        member.delete().exec(&mut tx).await?;
        tx.commit().await?;
        Ok::<_, toasty::Error>(Ok(()))
    }
    .await;
    match removed {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(response)) => response,
        Err(error) => unavailable(error),
    }
}
