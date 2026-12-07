//! Telegram Address WebApp Axum backend library entrypoint.

pub mod adapters;
pub mod auth;
pub mod backend;
pub mod clock;
pub mod draft_store;
pub mod problem_details;
pub mod query_guard;
pub mod rate_limit;
pub mod region_groups;
pub mod routes;
pub mod schedule_analysis;
pub mod server;
pub mod state;
pub mod static_files;
pub mod strict_json;
pub mod suggest;
