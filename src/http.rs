use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tower_http::catch_panic::CatchPanicLayer;

use crate::intake::token::ProjectTokens;
use crate::intake::writer::EventWriter;
use crate::ui;
use crate::{api, auth, errors, intake, logs, query, replay};

#[derive(Clone)]
pub struct AppState {
    pub db: toasty::Db,
    pub events: EventWriter,
    pub tokens: ProjectTokens,
    /// `OXTRAIL_ALLOW_REGISTRATION`: anyone may sign up, not only the first user.
    pub allow_registration: bool,
    pub sign_up_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    pub fn new(db: toasty::Db, events: EventWriter) -> Self {
        Self {
            tokens: ProjectTokens::new(db.clone()),
            db,
            events,
            allow_registration: false,
            sign_up_lock: Arc::default(),
        }
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/_health", get(health))
        .merge(intake::routes())
        .merge(auth::routes())
        .merge(api::routes())
        .merge(query::routes())
        .merge(errors::sentry::routes())
        .merge(errors::api::routes())
        .merge(logs::routes())
        .merge(logs::api::routes())
        .merge(replay::api::routes())
        .fallback(ui::serve)
        .layer(catch_panics())
        .with_state(state)
}

type PanicHandler = fn(Box<dyn std::any::Any + Send + 'static>) -> Response;

/// Turns a handler's panic into a logged 500, so one request can't take its connection down silently.
pub fn catch_panics() -> CatchPanicLayer<PanicHandler> {
    CatchPanicLayer::custom(panicked as PanicHandler)
}

fn panicked(panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("(no message)");
    tracing::error!(panic = message, "a request handler panicked");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
}

/// 200 while a database connection can be taken from the pool, 503 otherwise.
async fn health(State(state): State<AppState>) -> Result<&'static str, StatusCode> {
    match state.db.connection().await {
        Ok(_) => Ok("ok"),
        Err(error) => {
            tracing::warn!(%error, "health check failed");
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    async fn boom() -> &'static str {
        panic!("boom")
    }

    #[tokio::test]
    async fn a_panicking_handler_answers_500() {
        let app = Router::new()
            .route("/boom", get(boom))
            .layer(catch_panics());
        let response = app
            .oneshot(Request::get("/boom").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
