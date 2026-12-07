//! Worker daemon library entrypoint for CLI parsing, logging sinks, CLI sub-commands,
//! and daemon startup wiring.

pub mod bootstrap;
pub mod cli;
pub mod commands;
pub mod logging;
pub mod problems_sink;
