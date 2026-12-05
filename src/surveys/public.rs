//! Adapted from PostHog's `SurveyAPISerializer` and `/api/surveys` server (`products/surveys/backend/api/survey.py`,
//! `rust/hypercache-server/src/api/surveys.rs`, MIT), see THIRD_PARTY_NOTICES.md. What the SDKs fetch
//! (docs/compat/surveys.md §2), answered from [`super::Cache`]; an unknown token's answer reads no survey.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use toasty::stmt::Type;

use super::{Running, iso3};
use crate::api::rows::{Binds, Row};
use crate::http::AppState;
use crate::models::Project;

/// Request bodies of `/api/surveys/` larger than this are refused before reading.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

const COLUMNS: &[Type] = &[
    Type::Bytes,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::I64,
    Type::String,
    Type::Bool,
    Type::String,
];

pub(super) const RUNNING: &str = "SELECT id, name, type, questions, conditions, appearance, start_date_ms, schedule, \
     enable_partial_responses, translations FROM surveys \
     WHERE project_id = ?1 AND NOT archived AND start_date_ms IS NOT NULL AND end_date_ms IS NULL \
     ORDER BY start_date_ms, created_at_ms, id";

/// The running surveys of `project`, read by one statement over an index that leads with `project_id` and a sorter,
/// then written out on intake's blocking slots. It takes no statement slot, as intake's reads don't: a project's
/// surveys are bounded.
pub async fn load(db: &toasty::Db, project: uuid::Uuid) -> toasty::Result<Running> {
    let mut db = db.clone();
    let rows = crate::db::detached(async move {
        Binds::new(project)
            .query_on(&mut db, RUNNING, COLUMNS)
            .await
    })
    .await?;
    Ok(crate::intake::cpu::run(move || {
        let surveys: Vec<Value> = rows.iter().map(payload).collect();
        Running::new(&Value::Array(surveys).to_string(), rows.len())
    })
    .await)
}

/// One survey as PostHog's `SurveyAPISerializer` gives it: no description, no `isNpsQuestion`, three-digit dates.
fn payload(row: &Row) -> Value {
    let object = |index: usize| {
        row.optional_text(index)
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null)
    };
    let mut questions = object(3);
    if let Value::Array(questions) = &mut questions {
        for question in questions {
            if let Value::Object(question) = question {
                question.remove("isNpsQuestion");
            }
        }
    }
    let mut survey = json!({
        "id": row.uuid(0).to_string(),
        "name": row.text(1),
        "type": row.text(2),
        "linked_flag_key": null,
        "targeting_flag_key": null,
        "internal_targeting_flag_key": null,
        "questions": questions,
        "conditions": object(4),
        "appearance": object(5),
        "start_date": row.optional_int(6).map(iso3),
        "end_date": null,
        "current_iteration": null,
        "current_iteration_start_date": null,
        "schedule": row.optional_text(7).unwrap_or_else(|| "once".into()),
        "enable_partial_responses": row.flag(8),
    });
    let translations = object(9);
    if !translations.is_null() {
        survey["translations"] = translations;
    }
    survey
}

/// What remote config's `surveys` is for `project`: its running surveys when it opted in and has some, else `false`.
pub async fn remote(state: &AppState, project: &Project) -> toasty::Result<Option<Arc<Running>>> {
    if project.surveys_opt_in != Some(true) {
        return Ok(None);
    }
    let running = state.surveys.running(&state.db, project.id).await?;
    Ok((running.count > 0).then_some(running))
}

/// `body` as JSON text with `surveys` set last to the running surveys, copied as kept, when there are any.
pub fn with_surveys(body: Value, surveys: Option<&Running>) -> String {
    match (body, surveys) {
        (Value::Object(mut body), Some(running)) => {
            body.remove("surveys");
            let empty = body.is_empty();
            let mut text = Value::Object(body).to_string();
            let surveys = running.json.get();
            text.reserve(surveys.len() + 12);
            text.pop();
            if !empty {
                text.push(',');
            }
            text.push_str("\"surveys\":");
            text.push_str(surveys);
            text.push('}');
            text
        }
        (body, _) => body.to_string(),
    }
}

/// `GET|POST|HEAD|OPTIONS /api/surveys/`, as PostHog's hypercache server answers it.
pub async fn surveys(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    match method {
        Method::HEAD => return ([(header::CONTENT_TYPE, "application/json")], "").into_response(),
        Method::OPTIONS => {
            return (
                StatusCode::NO_CONTENT,
                [(header::ALLOW, "GET, POST, OPTIONS, HEAD")],
            )
                .into_response();
        }
        Method::GET | Method::POST => {}
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
    let token = |pairs: Vec<(String, String)>| {
        ["token", "api_key"].iter().find_map(|key| {
            pairs
                .iter()
                .find(|(name, value)| name == key && !value.is_empty())
                .map(|(_, value)| value.clone())
        })
    };
    let query = uri
        .query()
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let token = token(query).or_else(|| {
        (method == Method::POST)
            .then(|| token(form_urlencoded::parse(&body).into_owned().collect()))
            .flatten()
    });
    let Some(token) = token else {
        return (StatusCode::UNAUTHORIZED, "Token not provided").into_response();
    };
    if token.len() > 200 {
        return (StatusCode::BAD_REQUEST, "Token too long").into_response();
    }
    if !token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return (StatusCode::BAD_REQUEST, "Invalid token format").into_response();
    }
    let project = match state.tokens.project_id(&token).await {
        Ok(project) => project,
        Err(error) => {
            tracing::error!(%error, "project lookup failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let Some(project) = project else {
        return axum::Json(json!({ "surveys": [] })).into_response();
    };
    match state.surveys.running(&state.db, project).await {
        Ok(running) => match state.surveys.hold_answer(running.answer_len()) {
            Some(held) => (
                [(header::CONTENT_TYPE, "application/json")],
                running.answer(held),
            )
                .into_response(),
            None => crate::intake::budget::busy(),
        },
        Err(error) => {
            tracing::error!(%error, "reading the running surveys failed");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surveys_are_spliced_in_as_kept() {
        let running = Running::new("[{\"id\":\"x\"}]", 1);
        let body = json!({"a": 1, "surveys": false});
        assert_eq!(
            with_surveys(body.clone(), Some(&running)),
            "{\"a\":1,\"surveys\":[{\"id\":\"x\"}]}"
        );
        assert_eq!(
            with_surveys(json!({}), Some(&running)),
            "{\"surveys\":[{\"id\":\"x\"}]}"
        );
        assert_eq!(with_surveys(body.clone(), None), body.to_string());
    }
}
