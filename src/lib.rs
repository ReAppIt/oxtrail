//! Oxtrail: a self-hosted backend that PostHog's official SDKs talk to unchanged.

pub mod api;
pub mod auth;
pub mod client;
pub mod clock;
pub mod config;
pub mod db;
pub mod definitions;
pub mod errors;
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
pub mod ui;
pub mod web;
