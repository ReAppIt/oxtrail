use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tower::ServiceExt;
use tower_http::catch_panic::CatchPanicLayer;

use crate::auth::password::Gate;
use crate::auth::throttle::Limits;
use crate::client::{Https, Proxies};
use crate::errors::symbols::{self, Symbols};
use crate::intake::budget::Budget;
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
    /// `OXTRAIL_HTTPS`.
    pub https: Https,
    /// `OXTRAIL_TRUSTED_PROXIES`.
    pub proxies: Proxies,
    /// How fast sign-in, sign-up and password changes may be tried.
    pub limits: Arc<Limits>,
    /// Argon2's turns.
    pub passwords: Gate,
    /// The bytes intake holds for requests it is reading.
    pub in_flight: Budget,
    /// Uploaded symbol sets, and the maps resolution parsed from them.
    pub symbols: Symbols,
    /// `OXTRAIL_GEOIP_DB`, when set.
    pub geoip: crate::geoip::Geoip,
    /// The bounds on reads: `OXTRAIL_CONCURRENT_QUERIES` turns, and the slots of handlers' statements.
    pub reads: crate::db::Reads,
    /// Each project's compiled feature flags, dropped after every flag write.
    pub flags: crate::flags::store::Snapshots,
    /// Each project's running surveys, as the SDKs fetch them.
    pub surveys: Arc<crate::surveys::Cache>,
}

impl AppState {
    /// Symbol sets go to a new directory under the system's temporary one until `symbols` is set.
    pub fn new(db: toasty::Db, events: EventWriter) -> Self {
        let scratch =
            std::env::temp_dir().join(format!("oxtrail-symbols-{}", uuid::Uuid::now_v7().simple()));
        Self {
            symbols: Symbols::new(db.clone(), scratch, symbols::DEFAULT_MAX_TOTAL_BYTES),
            tokens: ProjectTokens::new(db.clone()),
            flags: crate::flags::store::Snapshots::new(db.clone()),
            surveys: events.surveys(),
            db,
            events,
            allow_registration: false,
            sign_up_lock: Arc::default(),
            https: Https::default(),
            proxies: Proxies::default(),
            limits: Arc::default(),
            passwords: Gate::default(),
            in_flight: Budget::default(),
            geoip: crate::geoip::Geoip::default(),
            reads: crate::db::Reads::for_this_machine(None),
        }
    }
}

pub fn router(state: AppState) -> Router {
    // What the SDKs call, from any origin: no dashboard headers, and bodies held in one budget.
    let intake = Router::new()
        .merge(intake::routes())
        .merge(errors::sentry::routes())
        .merge(logs::routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            intake::budget::hold_body,
        ));
    let dashboard = Router::new()
        .merge(auth::routes())
        .merge(api::routes())
        .merge(query::routes())
        .merge(errors::api::routes())
        .merge(errors::issues::routes())
        .merge(errors::releases::routes())
        .merge(errors::symbol_sets::routes())
        .merge(errors::frames::routes())
        .merge(logs::api::routes())
        .merge(replay::api::routes())
        .fallback(ui::serve)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_headers,
        ));
    let app = Router::new()
        .route("/_health", get(health))
        .merge(intake)
        .merge(dashboard)
        .layer(middleware::from_fn_with_state(state.clone(), bounded))
        .with_state(state.clone());
    Router::new()
        .fallback_service(app.map_request(api_path))
        .layer(middleware::from_fn_with_state(state, api::current_by_token))
        .layer(catch_panics())
}

/// Runs the request with its statements in the slots of [`crate::db::Reads`], and one budget for the answers of all
/// the queries it runs ([`crate::query::budgeted`]).
async fn bounded(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let handler = crate::query::budgeted(next.run(request));
    state.reads.bound(handler).await
}

/// `/api/` paths as the routes are written: with a trailing slash, which PostHog's CLI leaves out,
/// and `environments` read as `projects`, as PostHog serves its project routes under both.
fn api_path(mut request: Request) -> Request {
    let path = request.uri().path();
    if !path.starts_with("/api/") {
        return request;
    }
    let mut normal = match path.strip_prefix("/api/environments/") {
        Some(rest) => format!("/api/projects/{rest}"),
        None => path.to_owned(),
    };
    if !normal.ends_with('/') {
        normal.push('/');
    }
    if normal != path {
        let query = request.uri().query().map(|query| format!("?{query}"));
        let mut parts = request.uri().clone().into_parts();
        if let Ok(path_and_query) = format!("{normal}{}", query.unwrap_or_default()).parse() {
            parts.path_and_query = Some(path_and_query);
            if let Ok(uri) = axum::http::Uri::from_parts(parts) {
                *request.uri_mut() = uri;
            }
        }
    }
    request
}

/// What the dashboard may load. Recordings replay in an `about:blank` frame that inherits it, so it
/// also keeps their scripts, frames and plain-HTTP fetches out.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; \
    style-src 'self' 'unsafe-inline' https: data:; img-src 'self' data: blob: https:; \
    font-src 'self' data: https:; media-src 'self' data: blob: https:; connect-src 'self'; \
    frame-src 'none'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'";

/// HSTS for a year, sent only when the request is for HTTPS.
const HSTS: &str = "max-age=31536000";

/// Adds the dashboard's security headers to every dashboard and API answer.
async fn security_headers(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let secure = state.https.secure(request.headers());
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    if secure {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static(HSTS),
        );
    }
    response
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
    match tokio::time::timeout(HEALTH_WAIT, state.db.connection()).await {
        Ok(Ok(_)) => Ok("ok"),
        Ok(Err(error)) => {
            tracing::warn!(%error, "health check failed");
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
        Err(_) => {
            tracing::warn!(wait = ?HEALTH_WAIT, "health check found no free database connection");
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
    }
}

/// How long `/_health` waits for a free connection before it answers 503: within the 2 s that
/// `oxtrail healthcheck` (the image's HEALTHCHECK, 3 s) waits for an answer.
const HEALTH_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    async fn boom() -> &'static str {
        panic!("boom")
    }

    async fn health_status(app: &Router) -> StatusCode {
        let request = Request::get("/_health").body(Body::empty()).unwrap();
        let response = tokio::time::timeout(HANG, app.clone().oneshot(request)).await;
        response.expect("/_health hung").unwrap().status()
    }

    /// Only guards against a hang; no outcome depends on it.
    const HANG: std::time::Duration = std::time::Duration::from_secs(60);

    #[tokio::test(flavor = "multi_thread")]
    async fn health_answers_503_while_every_connection_is_taken() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10);
        let app = router(AppState::new(db.clone(), events));
        assert_eq!(health_status(&app).await, StatusCode::OK);

        let mut taken = Vec::new();
        for _ in 0..db.pool().status().max_size {
            taken.push(db.connection().await.unwrap());
        }
        assert_eq!(db.pool().status().available, 0);
        assert_eq!(health_status(&app).await, StatusCode::SERVICE_UNAVAILABLE);

        drop(taken);
        assert_eq!(health_status(&app).await, StatusCode::OK);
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
