use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;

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
        .with_state(state)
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
