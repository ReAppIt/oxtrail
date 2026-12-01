//! Invitations: an admin creates a one-time link that lets one email sign up while sign-up is closed.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::session::{random_token, token_hash};
use super::{CurrentUser, normalize_email, problem, unavailable};
use crate::api::rows::iso;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{Invitation, User};

/// An invitation link works this long.
const LIFETIME_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/invites/", get(list).post(create))
        .route("/api/invites/check/", get(check))
        .route("/api/invites/{id}/", delete(revoke))
}

/// The 403 a non-admin gets, if `user` isn't one.
pub(super) fn refuse_non_admin(user: &User) -> Option<Response> {
    (!user.is_admin).then(|| {
        problem(
            StatusCode::FORBIDDEN,
            "admin_only",
            "Only an admin can do this.",
        )
    })
}

fn invite_json(invite: &Invitation) -> Value {
    json!({
        "id": invite.id,
        "email": invite.email,
        "created_at": iso(invite.created_at_ms),
        "expires_at": iso(invite.expires_at_ms),
    })
}

async fn list(CurrentUser(user): CurrentUser, State(state): State<AppState>) -> Response {
    if let Some(response) = refuse_non_admin(&user) {
        return response;
    }
    let mut db = state.db.clone();
    let now = now_ms();
    match Invitation::all().exec(&mut db).await {
        Ok(mut invites) => {
            invites.retain(|invite| invite.expires_at_ms > now);
            invites.sort_by_key(|invite| -invite.created_at_ms);
            let results: Vec<Value> = invites.iter().map(invite_json).collect();
            Json(json!({ "results": results, "next": null })).into_response()
        }
        Err(error) => unavailable(error),
    }
}

#[derive(Deserialize)]
struct NewInvite {
    email: String,
}

/// Answers with the link once: only its hash is kept. A new invitation replaces an older one for the email.
async fn create(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Json(body): Json<NewInvite>,
) -> Response {
    if let Some(response) = refuse_non_admin(&user) {
        return response;
    }
    let Some(email) = normalize_email(&body.email) else {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid_email",
            "Enter a valid email address.",
        );
    };
    let mut db = state.db.clone();
    match User::filter_by_email(&email).first().exec(&mut db).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            return problem(
                StatusCode::CONFLICT,
                "email_taken",
                "An account with this email already exists.",
            );
        }
        Err(error) => return unavailable(error),
    }
    let token = match random_token() {
        Ok(token) => token,
        Err(error) => return unavailable(error),
    };
    let now = now_ms();
    let result = async {
        for old in Invitation::all().exec(&mut db).await? {
            if old.email == email {
                old.delete().exec(&mut db).await?;
            }
        }
        toasty::create!(Invitation {
            token_hash: token_hash(&token),
            email,
            invited_by: user.id,
            created_at_ms: now,
            expires_at_ms: now + LIFETIME_MS,
        })
        .exec(&mut db)
        .await
    }
    .await;
    match result {
        Ok(invite) => {
            let mut answer = invite_json(&invite);
            answer["url"] = json!(format!("/signup?invite={token}"));
            (StatusCode::CREATED, Json(answer)).into_response()
        }
        Err(error) => unavailable(error),
    }
}

async fn revoke(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    if let Some(response) = refuse_non_admin(&user) {
        return response;
    }
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return problem(
            StatusCode::NOT_FOUND,
            "not_found",
            "There is no such invitation.",
        );
    };
    let mut db = state.db.clone();
    match Invitation::filter_by_id(id).delete().exec(&mut db).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => unavailable(error),
    }
}

#[derive(Deserialize)]
struct Check {
    token: String,
}

/// The email a live invitation is for, so the sign-up page can show it.
async fn check(State(state): State<AppState>, Query(query): Query<Check>) -> Response {
    let mut db = state.db.clone();
    match find(&mut db, &query.token).await {
        Ok(Some(invite)) => Json(json!({ "email": invite.email })).into_response(),
        Ok(None) => problem(
            StatusCode::NOT_FOUND,
            "invalid_invite",
            "This invitation has expired or was already used. Ask an admin for a new one.",
        ),
        Err(error) => unavailable(error),
    }
}

/// The live invitation behind a link's token.
pub(super) async fn find(db: &mut toasty::Db, token: &str) -> toasty::Result<Option<Invitation>> {
    let invite = Invitation::filter_by_token_hash(token_hash(token))
        .first()
        .exec(db)
        .await?;
    Ok(invite.filter(|invite| invite.expires_at_ms > now_ms()))
}
