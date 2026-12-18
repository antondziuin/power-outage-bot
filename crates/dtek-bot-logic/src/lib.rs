//! Telegram outage bot business logic: single-owner state actor, background loops,
//! setup/manage FSM, publication pipeline, Data API orchestration, replay/audit, and admin tools.

pub mod adapters;
pub mod admin;
pub mod assistant;
pub mod community;
pub mod data_api;
pub mod engine;
pub mod error;
pub mod fingerprints;
pub mod fsm;
pub mod labels;
pub mod migration_planner;
pub mod outage_text;
pub mod parsing;
pub mod polling;
pub mod ports;
pub mod publication;
pub mod state;
mod status;
pub mod test_doubles;
