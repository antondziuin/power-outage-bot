//! `dtek-worker` binary entrypoint (Linux ARM64 systemd + Windows x64 CLI, ADR-007).
//!
//! Dispatches operator CLI sub-commands before Telegram daemon startup:
//! - `--provider-proxy-self-test`
//! - `--runtime-smoke`
//! - `--data-api-approve-legacy-errors`
//! - `--data-api-preflight`
//! - `--data-api-migration`
//! - `--dtek-browser-assist` (clean ADR-002 stub)
//!
//! Default daemon mode loads `.NET`-compatible configuration (`appsettings*.json`,
//! `DTEK_CONFIG_FILE`, and `__` environment variables), initializes rolling file, request/response,
//! and `SharedProblemsFileSink` logging with secret redaction, warms `chrome-headless-shell`,
//! runs `BotEngine` inside a single-owner `tokio::task::LocalSet`, and handles graceful
//! `SIGINT`/`SIGTERM` shutdown.

use std::process::ExitCode;
use std::sync::Arc;

use chrono::Utc;
use dtek_bot_logic::engine::BotEngine;
use dtek_worker::bootstrap;
use dtek_worker::cli;
use dtek_worker::logging;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

#[tokio::main]
async fn main() -> ExitCode {
    let mode = match cli::parse_from_os_args(std::env::args_os()) {
        Ok(mode) => mode,
        Err(err) => {
            let _ = err.print();
            return ExitCode::from(2);
        }
    };

    let base_dir = bootstrap::resolve_base_directory();

    if let Some(exit_code) = bootstrap::run_cli_subcommand(&mode, &base_dir).await {
        let code = u8::try_from(exit_code.clamp(0, 255)).unwrap_or(1);
        return ExitCode::from(code);
    }

    let loaded = match bootstrap::load_config(&base_dir) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Failed to load worker configuration: {err}");
            return ExitCode::from(1);
        }
    };

    let logging_config = bootstrap::build_worker_logging_config(&loaded, &base_dir);
    let _logging_guards = match logging::init_daemon_logging(&logging_config) {
        Ok(guards) => guards,
        Err(err) => {
            eprintln!("Failed to initialize daemon logging: {err}");
            return ExitCode::from(1);
        }
    };

    info!(
        environment = loaded.environment.as_str(),
        base_directory = %base_dir.display(),
        "Starting dtek-worker daemon."
    );

    let components = match bootstrap::build_daemon_components(&loaded, &base_dir) {
        Ok(c) => c,
        Err(err) => {
            error!(error = %err, "Failed to initialize worker daemon components.");
            return ExitCode::from(1);
        }
    };

    let engine = BotEngine::new(components.config.clone(), components.ports.clone());
    let quiet_handle = engine.state_handle();
    components
        .telegram
        .set_quiet_chat_predicate(Some(Arc::new(move |chat_id: &str| {
            quiet_handle.is_quiet_chat(chat_id, Utc::now())
        })));

    let shutdown = CancellationToken::new();
    let signal_token = shutdown.clone();
    let signal_task = tokio::spawn(async move {
        bootstrap::wait_for_shutdown_signal().await;
        info!("Shutdown signal received; stopping dtek-worker daemon.");
        signal_token.cancel();
    });

    let local = tokio::task::LocalSet::new();
    let run_result = local.run_until(engine.run(shutdown.clone())).await;

    shutdown.cancel();
    signal_task.abort();
    bootstrap::shutdown_components(&components).await;

    match run_result {
        Ok(()) => {
            info!("dtek-worker daemon stopped cleanly.");
            ExitCode::SUCCESS
        }
        Err(err) => {
            error!(error = %err, "dtek-worker daemon terminated with error.");
            ExitCode::from(1)
        }
    }
}
