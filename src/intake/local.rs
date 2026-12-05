//! `/flags/definitions` and `/api/feature_flag/local_evaluation`: the flags server SDKs evaluate on their own, for a
//! personal API key and the project's token (docs/compat/flags.md §4.1). The answers are PostHog's
//! `rust/feature-flags` `api/flag_definitions.rs` and `api/errors.rs` (MIT), see THIRD_PARTY_NOTICES.md.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::budget::{self, Held};
use crate::flags::store::SnapshotError;
use crate::http::AppState;

/// Bytes of the query string.
pub const MAX_QUERY_BYTES: usize = 2 * 1024;
/// Bytes of `Authorization` and of `If-None-Match`.
pub const MAX_HEADER_BYTES: usize = 1024;

/// The 401 and 403 bodies of PostHog's flags service.
pub(crate) fn authentication_error(status: StatusCode, code: &str, detail: &str) -> Response {
    let body =
        json!({"type": "authentication_error", "code": code, "detail": detail, "attr": null});
    (status, Json(body)).into_response()
}

pub(crate) fn not_authenticated() -> Response {
    authentication_error(
        StatusCode::UNAUTHORIZED,
        "not_authenticated",
        "Authentication credentials were not provided.",
    )
}

pub(crate) fn token_invalid() -> Response {
    authentication_error(
        StatusCode::UNAUTHORIZED,
        "authentication_failed",
        "The provided API key is invalid or has expired. Please check your API key and try again.",
    )
}

pub(crate) fn personal_key_invalid() -> Response {
    authentication_error(
        StatusCode::UNAUTHORIZED,
        "authentication_failed",
        "Personal API key is invalid.",
    )
}

/// Oxtrail has no project secret keys, so every `phs_` key is unknown.
pub(crate) fn secret_key_invalid() -> Response {
    authentication_error(
        StatusCode::UNAUTHORIZED,
        "authentication_failed",
        "Secret API token is invalid.",
    )
}

/// What `Authorization: Bearer` carries.
pub(crate) enum Bearer {
    None,
    /// A project secret key (`phs_…`).
    Secret,
    /// Anything else, checked as a personal API key.
    Personal,
}

pub(crate) fn bearer(headers: &HeaderMap) -> Bearer {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty());
    match token {
        None => Bearer::None,
        Some(token) if token.starts_with("phs_") => Bearer::Secret,
        Some(_) => Bearer::Personal,
    }
}

/// The personal key in `Authorization` signs in: `Ok` when it names a user, else the 401 to answer.
pub(crate) async fn check_personal_key(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(), Response> {
    match bearer(headers) {
        Bearer::None => Err(not_authenticated()),
        Bearer::Secret => Err(secret_key_invalid()),
        Bearer::Personal => {
            let mut db = state.db.clone();
            match crate::auth::keys::user(&mut db, headers).await {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err(personal_key_invalid()),
                Err(error) => Err(crate::api::unavailable(error)),
            }
        }
    }
}

/// `If-None-Match` without `W/` and quotes, as PostHog reads it; `None` when absent or empty.
pub(crate) fn sent_etag(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::IF_NONE_MATCH)?.to_str().ok()?.trim();
    let value = value.strip_prefix("W/").unwrap_or(value).trim_matches('"');
    (!value.is_empty()).then(|| value.to_owned())
}

/// PostHog's answers to every method but GET, before any check.
pub(crate) fn other_method(method: &Method) -> Response {
    const ALLOW: (header::HeaderName, &str) = (header::ALLOW, "GET, OPTIONS, HEAD");
    match *method {
        Method::HEAD => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            Body::empty(),
        )
            .into_response(),
        Method::OPTIONS => (StatusCode::NO_CONTENT, [ALLOW]).into_response(),
        _ => (StatusCode::METHOD_NOT_ALLOWED, [ALLOW]).into_response(),
    }
}

/// The 400 for a query or header past its bound.
pub(crate) fn too_long(what: &str, bound: usize) -> Response {
    (
        StatusCode::BAD_REQUEST,
        format!("The {what} is longer than {bound} bytes."),
    )
        .into_response()
}

/// The 400 for a query or header past the bounds every SDK route here keeps.
pub(crate) fn bounds(query: Option<&str>, headers: &HeaderMap) -> Option<Response> {
    if query.is_some_and(|query| query.len() > MAX_QUERY_BYTES) {
        return Some(too_long("query string", MAX_QUERY_BYTES));
    }
    for (name, what) in [
        (header::AUTHORIZATION, "Authorization header"),
        (header::IF_NONE_MATCH, "If-None-Match header"),
    ] {
        if headers
            .get(&name)
            .is_some_and(|value| value.len() > MAX_HEADER_BYTES)
        {
            return Some(too_long(what, MAX_HEADER_BYTES));
        }
    }
    None
}

/// The last value of `name` in the query.
pub(crate) fn parameter(query: Option<&str>, name: &str) -> Option<String> {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == name)
        .last()
        .map(|(_, value)| value.into_owned())
}

/// Bytes holding their length of the budget until the connection lets go of them.
struct HeldBody<T> {
    bytes: T,
    _held: Held,
}

impl<T: AsRef<[u8]>> AsRef<[u8]> for HeldBody<T> {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_ref()
    }
}

/// `bytes` as a body held in intake's budget until sent; `None` past the budget.
pub(crate) fn held_body<T: AsRef<[u8]> + Send + 'static>(
    state: &AppState,
    bytes: T,
) -> Option<Bytes> {
    let mut held = state.in_flight.share();
    held.take(bytes.as_ref().len()).ok()?;
    Some(Bytes::from_owner(HeldBody { bytes, _held: held }))
}

fn weak(etag: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("W/\"{etag}\"")).unwrap_or(HeaderValue::from_static("W/\"\""))
}

const CACHE_CONTROL: &str = "private, must-revalidate";

/// `GET /flags/definitions?token=<phc>`: the project's flags, group types and cohorts for local evaluation, with a
/// weak etag; a matching `If-None-Match` answers 304.
pub async fn definitions(
    State(state): State<AppState>,
    method: Method,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    if method != Method::GET {
        return other_method(&method);
    }
    if let Some(response) = bounds(query.as_deref(), &headers) {
        return response;
    }
    let Some(token) = parameter(query.as_deref(), "token") else {
        return match bearer(&headers) {
            Bearer::None => not_authenticated(),
            Bearer::Secret => secret_key_invalid(),
            Bearer::Personal => (
                StatusCode::BAD_REQUEST,
                "The 'token' query parameter is required unless authenticating with a phs_-prefixed token.",
            )
                .into_response(),
        };
    };
    let project = match state.tokens.project(&token).await {
        Ok(Some(project)) => project,
        Ok(None) => return token_invalid(),
        Err(error) => return crate::api::unavailable(error),
    };
    if let Err(response) = check_personal_key(&state, &headers).await {
        return response;
    }
    let db = state.db.clone();
    let id = project.id;
    let group_types = crate::db::detached(async move {
        let mut db = db;
        crate::groups::read(&mut db, id).await
    })
    .await;
    let group_types = match group_types {
        Ok(group_types) => group_types,
        Err(error) => return crate::api::unavailable(error),
    };
    let body = match state
        .flags
        .definitions(project.id, project.number, group_types)
        .await
    {
        Ok(body) => body,
        Err(SnapshotError::Busy(_)) => return budget::busy(),
        Err(SnapshotError::Database(error)) => return crate::api::unavailable(error),
    };
    let etag = weak(&body.etag);
    if sent_etag(&headers).as_deref() == Some(body.etag.as_str()) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(CACHE_CONTROL),
                ),
            ],
        )
            .into_response();
    }
    let Some(bytes) = held_body(&state, body.bytes.clone()) else {
        return budget::busy();
    };
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::ETAG, etag),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static(CACHE_CONTROL),
            ),
        ],
        Body::from(bytes),
    )
        .into_response()
}
