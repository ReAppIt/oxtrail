use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;

use crate::intake;
use crate::intake::token::ProjectTokens;
use crate::intake::writer::EventWriter;
use crate::ui;

#[derive(Clone)]
pub struct AppState {
    pub db: toasty::Db,
    pub events: EventWriter,
    pub tokens: ProjectTokens,
}

impl AppState {
    pub fn new(db: toasty::Db, events: EventWriter) -> Self {
        Self {
            tokens: ProjectTokens::new(db.clone()),
            db,
            events,
        }
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/_health", get(health))
        .merge(intake::routes())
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
