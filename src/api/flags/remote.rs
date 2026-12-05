//! `GET feature_flags/<key or id>/remote_config?token=`: a remote-config flag's payload for the SDKs, answered as
//! PostHog's `rust/feature-flags` `api/remote_config.rs` (MIT) answers it, see THIRD_PARTY_NOTICES.md.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use super::find_project;
use crate::flags::validate::MAX_KEY_CHARS;
use crate::flags::{local, store};
use crate::http::AppState;
use crate::intake::budget;
use crate::intake::local::{
    Bearer, bearer, bounds, check_personal_key, held_body, not_authenticated, other_method,
    parameter, secret_key_invalid, sent_etag,
};
use crate::models::{FeatureFlag, Project};

const CACHE_CONTROL: &str = "private, no-cache";

fn status(status: StatusCode) -> Response {
    status.into_response()
}

/// The token (or its alias `api_key`), an empty one counting as absent, as Django's `get_token` reads it.
fn token(query: Option<&str>) -> Option<String> {
    ["token", "api_key"]
        .into_iter()
        .find_map(|name| parameter(query, name).filter(|token| !token.is_empty()))
}

/// Whether the path's project segment names `project`; `current_by_token` has put the token's project (or the nil
/// id for a token of none) in place of `@current`.
fn names(segment: &str, project: &Project) -> bool {
    segment == "@current"
        || segment == uuid::Uuid::nil().to_string()
        || segment == project.id.to_string()
        || segment == project.number.to_string()
}

/// The project the request is scoped to, after its credentials are checked; else the answer.
async fn scope(
    state: &AppState,
    segment: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Result<Arc<Project>, Response> {
    if let Some(token) = token(query) {
        let project = match state.tokens.project(&token).await {
            Ok(Some(project)) => project,
            Ok(None) => return Err(status(StatusCode::UNAUTHORIZED)),
            Err(error) => return Err(super::unavailable(error)),
        };
        check_personal_key(state, headers).await?;
        if !names(segment, &project) {
            return Err(status(StatusCode::NOT_FOUND));
        }
        return Ok(project);
    }
    match bearer(headers) {
        Bearer::None => return Err(not_authenticated()),
        Bearer::Secret => return Err(secret_key_invalid()),
        Bearer::Personal => {}
    }
    let project = find_project(state, segment)
        .await
        .map_err(|_| status(StatusCode::NOT_FOUND))?;
    check_personal_key(state, headers).await?;
    Ok(Arc::new(project))
}

/// The project's live remote-config flag with this id (all digits) or key.
async fn flag(
    state: &AppState,
    project: &Project,
    segment: &str,
) -> Result<Option<FeatureFlag>, Response> {
    let mut db = state.db.clone();
    let found = if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) {
        let Ok(id) = segment.parse::<i64>() else {
            return Ok(None);
        };
        store::get(&mut db, project.id, id).await
    } else {
        store::live(&mut db, project.id)
            .await
            .map(|flags| flags.into_iter().find(|flag| flag.key == segment))
    };
    found
        .map(|flag| flag.filter(|flag| flag.is_remote_configuration))
        .map_err(super::unavailable)
}

/// Python's truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// `GET .../remote_config`: the flag's `payloads["true"]` as JSON, `null` for a disabled flag, an empty body for
/// none; a content-hash etag answers 304.
pub(super) async fn remote_config(
    State(state): State<AppState>,
    method: Method,
    Path((project, segment)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    if method != Method::GET {
        return other_method(&method);
    }
    if let Some(response) = bounds(query.as_deref(), &headers) {
        return response;
    }
    if segment.chars().count() > MAX_KEY_CHARS {
        return (
            StatusCode::BAD_REQUEST,
            format!("The flag key is longer than {MAX_KEY_CHARS} characters."),
        )
            .into_response();
    }
    let project = match scope(&state, &project, query.as_deref(), &headers).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let flag = match flag(&state, &project, &segment).await {
        Ok(Some(flag)) => flag,
        Ok(None) => return status(StatusCode::NOT_FOUND),
        Err(response) => return response,
    };
    let payload = if flag.active {
        store::filters(&flag)
            .get("payloads")
            .and_then(|payloads| payloads.get("true"))
            .filter(|payload| truthy(payload))
            .cloned()
    } else {
        Some(Value::Null)
    };
    let body = payload.as_ref().map(Value::to_string).unwrap_or_default();
    let etag = local::etag(body.as_bytes());
    let headers_of = |etag: &str| {
        [
            (
                header::ETAG,
                HeaderValue::from_str(&format!("W/\"{etag}\""))
                    .unwrap_or(HeaderValue::from_static("W/\"\"")),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static(CACHE_CONTROL),
            ),
            (header::VARY, HeaderValue::from_static("Authorization")),
        ]
    };
    if sent_etag(&headers).as_deref() == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, headers_of(&etag)).into_response();
    }
    if payload.is_none() {
        return (StatusCode::OK, headers_of(&etag)).into_response();
    }
    let Some(body) = held_body(&state, Bytes::from(body)) else {
        return budget::busy();
    };
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        headers_of(&etag),
        Body::from(body),
    )
        .into_response()
}
