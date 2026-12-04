//! Oxtrail: a self-hosted backend that PostHog's official SDKs talk to unchanged.

pub mod api;
pub mod auth;
pub mod client;
pub mod clock;
pub mod config;
pub mod db;
pub mod definitions;
pub mod errors;
pub mod flags;
pub mod geoip;
pub mod groups;
pub mod http;
pub mod intake;
pub mod logs;
pub mod models;
pub mod organization;
pub mod persons;
pub mod projects;
pub mod query;
pub mod replay;
pub mod retention;
pub mod surveys;
pub mod ui;
pub mod web;

/// Stack of each runtime thread. A debug build's Turso parser takes about 100 KB per expression level,
/// and the tallest filters a request may send take 6 to 8 MiB there (tokio's default is 2 MiB).
pub const THREAD_STACK: usize = 16 << 20;

/// The server's multi-threaded runtime, its threads [`THREAD_STACK`] deep.
pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(THREAD_STACK)
        .build()
}
