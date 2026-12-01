//! What the SDKs call: event capture, flags and remote config (docs/compat/intake.md).

pub mod decode;
pub mod flags;
pub mod scripts;
pub mod spool;
pub mod time;
pub mod token;
pub mod v0;
pub mod v1;
pub mod writer;

use std::net::SocketAddr;

use axum::Extension;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{MethodRouter, any, get, on, post};
use tower_http::cors::CorsLayer;

use crate::http::AppState;

/// Properties of one event larger than this are refused.
pub const MAX_EVENT_BYTES: usize = 1024 * 1024;
const MAX_DISTINCT_ID_CHARS: usize = 200;

/// Every route the SDKs call, with CORS for browsers.
pub fn routes() -> Router<AppState> {
    let mut router = Router::new();
    for (paths, method_router) in [
        (
            &["/e", "/capture", "/track"][..],
            legacy(v0::Route::Classic),
        ),
        (&["/engage"][..], legacy(v0::Route::Engage)),
        (&["/i/v0/e", "/batch"][..], legacy(v0::Route::Plain)),
        (
            &["/i/v1/analytics/events"][..],
            post(v1::handle).layer(DefaultBodyLimit::max(v1::MAX_BODY_BYTES)),
        ),
        (&["/flags"][..], flags_route(flags::Route::Flags)),
        (&["/decide"][..], flags_route(flags::Route::Decide)),
    ] {
        for path in paths {
            router = router
                .route(path, method_router.clone())
                .route(&format!("{path}/"), method_router.clone());
        }
    }
    router
        .route(
            "/array/{token}/{file}",
            on(
                axum::routing::MethodFilter::GET.or(axum::routing::MethodFilter::OPTIONS),
                flags::config,
            ),
        )
        // Not served yet. A browser needs CORS headers on the 404, or posthog-js sees a
        // network error and retries instead of dropping the replay.
        .route("/s", any(not_served))
        .route("/s/", any(not_served))
        .route("/static/{*file}", get(scripts::redirect))
        .layer(CorsLayer::very_permissive())
}

async fn not_served() -> StatusCode {
    StatusCode::NOT_FOUND
}

fn legacy(route: v0::Route) -> MethodRouter<AppState> {
    let handler = move |state: State<AppState>,
                        method: Method,
                        uri: Uri,
                        headers: HeaderMap,
                        connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
                        body: Bytes| async move {
        let peer = connect_info.map(|Extension(ConnectInfo(peer))| peer);
        v0::handle(route, state, method, uri, headers, peer, body).await
    };
    get(handler)
        .post(handler)
        .options(handler)
        .layer(DefaultBodyLimit::max(v0::MAX_BODY_BYTES))
}

fn flags_route(route: flags::Route) -> MethodRouter<AppState> {
    any(
        move |state: State<AppState>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes| async move {
            let response: Response = flags::flags(route, state, method, uri, headers, body).await;
            response
        },
    )
    .layer(DefaultBodyLimit::max(flags::MAX_BODY_BYTES))
}

/// The first `X-Forwarded-For` address (Oxtrail runs behind a proxy), else the peer address.
pub fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> Option<String> {
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| peer.map(|peer| peer.ip().to_string()))
}

/// NUL becomes U+FFFD and anything past 200 characters is cut, as PostHog does.
pub fn normalize_distinct_id(distinct_id: &str) -> String {
    distinct_id
        .replace('\0', "\u{FFFD}")
        .chars()
        .take(MAX_DISTINCT_ID_CHARS)
        .collect()
}

/// IDs that SDK users send by mistake; their events are kept without person processing.
pub fn is_placeholder_distinct_id(distinct_id: &str) -> bool {
    const PLACEHOLDERS: [&str; 20] = [
        "0",
        "null",
        "undefined",
        "none",
        "nan",
        "true",
        "false",
        "anonymous",
        "anonymous-user",
        "guest",
        "user",
        "id",
        "email",
        "system",
        "backend",
        "distinct_id",
        "distinctid",
        "not_authenticated",
        "[object object]",
        "00000000-0000-0000-0000-000000000000",
    ];
    let lowered = distinct_id.trim().to_ascii_lowercase();
    PLACEHOLDERS.contains(&lowered.as_str())
}

/// A UUIDv7 whose time part is `ms`, for events sent without a `uuid`.
pub fn now_v7_at(ms: i64) -> uuid::Uuid {
    let ms = u64::try_from(ms).unwrap_or(0);
    uuid::Uuid::new_v7(uuid::Timestamp::from_unix(
        uuid::NoContext,
        ms / 1_000,
        ((ms % 1_000) * 1_000_000) as u32,
    ))
}
