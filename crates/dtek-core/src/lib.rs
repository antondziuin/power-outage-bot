//! Core domain models, `.NET`-compatible configuration loader, `ProviderProxy` fail-closed
//! transport wiring, Kyiv time & Ukrainian locale helpers, HMAC WebApp authentication,
//! `DTA1` audit payload codec, and pure scheduling/formatting/search algorithms.

pub mod audit_payload;
pub mod auth;
pub mod comparers;
pub mod config;
pub mod display;
pub mod error;
pub mod models;
pub mod proxy;
pub mod regions;
pub mod schedule;
pub mod text;
pub mod time;

pub use error::CoreError;
