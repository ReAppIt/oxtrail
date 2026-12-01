//! Dashboard sign-in: the first person to sign up becomes the admin, then sign-up closes
//! unless `OXTRAIL_ALLOW_REGISTRATION` is set.

pub mod invites;
pub mod keys;
pub mod password;
pub mod session;

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::User;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/auth/state", get(auth_state))
        .route("/api/signup", post(sign_up))
        .route("/api/login", post(log_in))
        .route("/api/logout", post(log_out))
        .route("/api/users/@me", get(me))
        .route("/api/users/@me/", get(me))
        .route("/api/users/", get(list_users))
        .merge(invites::routes())
        .merge(keys::routes())
}

/// The user a request signs in as, by personal API key or session cookie; otherwise 401.
pub struct CurrentUser(pub User);

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        let mut db = state.db.clone();
        let user = match keys::user(&mut db, &parts.headers).await {
            Ok(None) => session::user(&mut db, &parts.headers).await,
            found => found,
        };
        match user {
            Ok(Some(user)) => Ok(Self(user)),
            Ok(None) => Err(problem(
                StatusCode::UNAUTHORIZED,
                "not_authenticated",
                "Sign in first.",
            )),
            Err(error) => Err(unavailable(error)),
        }
    }
}

#[derive(Serialize)]
struct UserJson {
    id: uuid::Uuid,
    email: String,
    name: String,
    is_admin: bool,
}

impl From<&User> for UserJson {
    fn from(user: &User) -> Self {
        Self {
            id: user.id,
            email: user.email.clone(),
            name: user.name.clone(),
            is_admin: user.is_admin,
        }
    }
}

#[derive(Serialize)]
struct AuthState {
    user: Option<UserJson>,
    has_users: bool,
    sign_up_open: bool,
}

async fn auth_state(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let mut db = state.db.clone();
    let user = match session::user(&mut db, &headers).await {
        Ok(user) => user,
        Err(error) => return unavailable(error),
    };
    let has_users = match User::all().first().exec(&mut db).await {
        Ok(first) => first.is_some(),
        Err(error) => return unavailable(error),
    };
    Json(AuthState {
        user: user.as_ref().map(UserJson::from),
        has_users,
        sign_up_open: !has_users || state.allow_registration,
    })
    .into_response()
}

#[derive(Deserialize)]
struct SignUp {
    name: String,
    email: String,
    password: String,
    /// The token of an invitation link, which lets its email in while sign-up is closed.
    invite: Option<String>,
}

async fn sign_up(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SignUp>,
) -> Response {
    let name = body.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 100 {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "Enter a name of up to 100 characters.",
        );
    }
    let Some(email) = normalize_email(&body.email) else {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid_email",
            "Enter a valid email address.",
        );
    };
    match password::check(&body.password) {
        Ok(()) => {}
        Err(password::Problem::Length) => {
            return problem(
                StatusCode::BAD_REQUEST,
                "password_length",
                "Use 12 to 128 characters.",
            );
        }
        Err(password::Problem::Common) => {
            return problem(
                StatusCode::BAD_REQUEST,
                "password_common",
                "This password is too common.",
            );
        }
    }

    // One sign-up at a time, so two people can't both become the first user.
    let _one_at_a_time = state.sign_up_lock.lock().await;
    let mut db = state.db.clone();
    let has_users = match User::all().first().exec(&mut db).await {
        Ok(first) => first.is_some(),
        Err(error) => return unavailable(error),
    };
    let invite = match body.invite.as_deref() {
        Some(token) => match invites::find(&mut db, token).await {
            Ok(Some(invite)) if invite.email == email => Some(invite),
            Ok(Some(_)) => {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invite_email",
                    "This invitation is for another email address.",
                );
            }
            Ok(None) => {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid_invite",
                    "This invitation has expired or was already used. Ask an admin for a new one.",
                );
            }
            Err(error) => return unavailable(error),
        },
        None => None,
    };
    if has_users && !state.allow_registration && invite.is_none() {
        return problem(
            StatusCode::FORBIDDEN,
            "registration_closed",
            "Sign-up is closed. Ask an admin for an invitation.",
        );
    }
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
    let password = body.password;
    let password_hash = match tokio::task::spawn_blocking(move || password::hash(&password)).await {
        Ok(Ok(hash)) => hash,
        Ok(Err(error)) => return unavailable(error),
        Err(error) => return unavailable(error),
    };
    let user = match toasty::create!(User {
        email,
        name,
        password_hash,
        is_admin: !has_users,
        created_at_ms: now_ms(),
    })
    .exec(&mut db)
    .await
    {
        Ok(user) => user,
        Err(error) => return unavailable(error),
    };
    if let Some(invite) = invite
        && let Err(error) = invite.delete().exec(&mut db).await
    {
        return unavailable(error);
    }
    signed_in(&mut db, &headers, &user, StatusCode::CREATED).await
}

/// Everyone who can sign in, oldest first.
async fn list_users(_: CurrentUser, State(state): State<AppState>) -> Response {
    let mut db = state.db.clone();
    match User::all().exec(&mut db).await {
        Ok(mut users) => {
            users.sort_by_key(|user| user.created_at_ms);
            let results: Vec<_> = users.iter().map(UserJson::from).collect();
            Json(json!({ "results": results, "next": null })).into_response()
        }
        Err(error) => unavailable(error),
    }
}

#[derive(Deserialize)]
struct LogIn {
    email: String,
    password: String,
}

async fn log_in(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<LogIn>,
) -> Response {
    let mut db = state.db.clone();
    let user = match normalize_email(&body.email) {
        Some(email) => match User::filter_by_email(&email).first().exec(&mut db).await {
            Ok(user) => user,
            Err(error) => return unavailable(error),
        },
        None => None,
    };
    let hash = user.as_ref().map_or_else(
        || password::DUMMY_HASH.clone(),
        |user| user.password_hash.clone(),
    );
    let password = body.password;
    let matches = tokio::task::spawn_blocking(move || password::verify(&password, &hash))
        .await
        .unwrap_or(false);
    match user {
        Some(user) if matches => signed_in(&mut db, &headers, &user, StatusCode::OK).await,
        _ => problem(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Wrong email or password.",
        ),
    }
}

async fn log_out(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let mut db = state.db.clone();
    if let Err(error) = session::end(&mut db, &headers).await {
        return unavailable(error);
    }
    (
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, session::clear_cookie())],
    )
        .into_response()
}

/// The signed-in user, with the organization and current project PostHog's MCP server reads.
async fn me(CurrentUser(user): CurrentUser, State(state): State<AppState>) -> Response {
    let mut db = state.db.clone();
    let projects = match crate::projects::list(&mut db).await {
        Ok(projects) => projects,
        Err(error) => return unavailable(error),
    };
    let team = projects.first().map(|project| {
        json!({
            "id": project.id,
            "uuid": project.id,
            "name": project.name,
            "timezone": "UTC",
            "organization": crate::organization::ID,
        })
    });
    let mut body = serde_json::to_value(UserJson::from(&user)).unwrap_or_default();
    if let Some(object) = body.as_object_mut() {
        object.insert("uuid".into(), json!(user.id));
        object.insert("distinct_id".into(), json!(user.id.to_string()));
        object.insert("first_name".into(), json!(user.name));
        object.insert("last_name".into(), json!(""));
        object.insert("is_staff".into(), json!(false));
        object.insert("organization".into(), crate::organization::json());
        object.insert(
            "organizations".into(),
            json!([crate::organization::basic_json()]),
        );
        object.insert("team".into(), team.unwrap_or(Value::Null));
    }
    Json(body).into_response()
}

async fn signed_in(
    db: &mut toasty::Db,
    headers: &HeaderMap,
    user: &User,
    status: StatusCode,
) -> Response {
    match session::start(db, user.id).await {
        Ok(token) => (
            status,
            [(header::SET_COOKIE, session::set_cookie(&token, headers))],
            Json(UserJson::from(user)),
        )
            .into_response(),
        Err(error) => unavailable(error),
    }
}

/// Trimmed and lowercased; `None` unless it looks like `name@domain`.
pub(crate) fn normalize_email(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    let valid = !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && email.len() <= 254
        && !email.chars().any(char::is_whitespace);
    valid.then_some(email)
}

/// An error answer in the shape the dashboard reads: `{"code", "detail"}`.
pub fn problem(status: StatusCode, code: &str, detail: &str) -> Response {
    (status, Json(json!({ "code": code, "detail": detail }))).into_response()
}

pub(crate) fn unavailable(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "auth request failed");
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "Oxtrail could not reach its database. Try again.",
    )
}

#[cfg(test)]
mod tests {
    use super::normalize_email;

    #[test]
    fn emails() {
        assert_eq!(
            normalize_email("  Ann@Example.COM "),
            Some("ann@example.com".into())
        );
        for bad in [
            "",
            "ann",
            "@example.com",
            "ann@",
            "ann@example",
            "ann@.com",
            "a nn@example.com",
        ] {
            assert_eq!(normalize_email(bad), None, "{bad}");
        }
    }
}
