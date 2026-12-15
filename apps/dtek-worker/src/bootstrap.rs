//! Concrete daemon wiring and operator CLI dispatch for `dtek-worker`.
//!
//! Connects `dtek-core` `.NET`-compatible configuration loading with concrete `dtek-bot-logic`
//! adapters (`dtek-storage`, `dtek-net`, `dtek-render`, `dtek-ai`) and all 6 operator CLI modes.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dtek_ai::{AssistantConversationJournalConfig, JournalRollingInterval, StreetWarmer};
use dtek_bot_logic::adapters::{
    ChromiumDayRendererAdapter, CompositeScheduleCollectorAdapter, DataApiClientAdapter,
    DataApiStreetWarmer, PowerMcpAssistantAdapter, SqliteBotStateStoreAdapter,
    SqliteDataApiStateStoreAdapter, SqliteOperationalStoresAdapter, TelegramClientAdapter,
};
use dtek_bot_logic::error::{BotLogicError, BotResult};
use dtek_bot_logic::ports::{BotPorts, BotRuntimeConfig, DataApiPort};
use dtek_core::config::{
    load_worker_config, worker_redaction_secrets, DtekDataApiOptions, LoadedWorkerConfig,
};
use dtek_net::{TelegramApiClientConfig, TelegramSendGateConfig};

use crate::cli::{worker_usage, WorkerMode};
use crate::commands;
use crate::logging::{
    parse_minimum_level, parse_rolling_interval, resolve_primary_log_path,
    resolve_request_response_log_path, WorkerLoggingConfig,
};

/// Resolved base directory for `appsettings*.json` and relative paths (including `templates/html`).
#[must_use]
pub fn resolve_base_directory() -> PathBuf {
    let exe_parent = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("appsettings.json").exists() || cwd.join("templates").join("html").is_dir() {
            return cwd;
        }
        if let Some(parent) = &exe_parent {
            if parent.join("appsettings.json").exists()
                || parent.join("templates").join("html").is_dir()
            {
                return parent.clone();
            }
        }
        return cwd;
    }
    exe_parent.unwrap_or_else(|| PathBuf::from("."))
}

/// Collects process environment variables into a map for `dtek_core::config::load_worker_config`.
#[must_use]
pub fn collect_process_env() -> HashMap<String, String> {
    std::env::vars().collect()
}

/// Loads `.NET`-compatible worker configuration (`appsettings*.json` + `DTEK_CONFIG_FILE` + `__` env).
pub fn load_config(base_dir: &Path) -> BotResult<LoadedWorkerConfig> {
    let env = collect_process_env();
    load_worker_config(base_dir, &env).map_err(|err| BotLogicError::Configuration(err.to_string()))
}

/// Converts `LoadedWorkerConfig` into [`WorkerLoggingConfig`] with secret redaction populated.
#[must_use]
pub fn build_worker_logging_config(
    loaded: &LoadedWorkerConfig,
    base_dir: &Path,
) -> WorkerLoggingConfig {
    let data_dir = (!loaded.bot.data_directory.trim().is_empty())
        .then_some(loaded.bot.data_directory.as_str());
    let file_path =
        (!loaded.logging.file.path.trim().is_empty()).then_some(loaded.logging.file.path.as_str());
    let rr_path = (!loaded.logging.request_response_file.path.trim().is_empty())
        .then_some(loaded.logging.request_response_file.path.as_str());
    let shared_problems_path = (!loaded.logging.shared_problems_file_path.trim().is_empty())
        .then(|| PathBuf::from(loaded.logging.shared_problems_file_path.trim()));

    let explicit_file_level = loaded
        .raw
        .section("Logging")
        .and_then(|l| l.section("File"))
        .and_then(|f| f.scalar("MinimumLevel"))
        .filter(|s| !s.trim().is_empty());
    let default_log_level = loaded
        .logging
        .log_levels
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Default"))
        .map(|(_, v)| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let level_str = explicit_file_level
        .or(default_log_level)
        .unwrap_or(loaded.logging.file.minimum_level.as_str());

    let primary_retained =
        usize::try_from(loaded.logging.file.retained_file_count_limit.max(1)).unwrap_or(14);
    let rr_retained = usize::try_from(
        loaded
            .logging
            .request_response_file
            .retained_file_count_limit
            .max(1),
    )
    .unwrap_or(14);

    WorkerLoggingConfig {
        minimum_level: parse_minimum_level(Some(level_str)),
        primary_file_path: resolve_primary_log_path(file_path, data_dir, base_dir),
        primary_rotation: parse_rolling_interval(Some(&loaded.logging.file.rolling_interval)),
        primary_retained_files: primary_retained,
        request_response_enabled: loaded.logging.request_response_file.enabled,
        request_response_file_path: resolve_request_response_log_path(rr_path, data_dir, base_dir),
        request_response_rotation: parse_rolling_interval(Some(
            &loaded.logging.request_response_file.rolling_interval,
        )),
        request_response_retained_files: rr_retained,
        shared_problems_path,
        redacted_secrets: worker_redaction_secrets(&loaded.bot, &loaded.data_api),
    }
}

/// Concrete daemon components constructed at startup.
pub struct DaemonComponents {
    pub config: BotRuntimeConfig,
    pub ports: BotPorts,
    pub telegram: TelegramClientAdapter,
    pub renderer: ChromiumDayRendererAdapter,
    pub assistant: PowerMcpAssistantAdapter,
    pub state_store: SqliteBotStateStoreAdapter,
}

impl std::fmt::Debug for DaemonComponents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonComponents")
            .field("base_directory", &self.config.base_directory)
            .field("data_api_configured", &self.config.data_api_configured())
            .finish()
    }
}

/// Builds all concrete `dtek-bot-logic` adapters from loaded `.NET` configuration.
pub fn build_daemon_components(
    loaded: &LoadedWorkerConfig,
    base_dir: &Path,
) -> BotResult<DaemonComponents> {
    let mut bot = loaded.bot.clone();
    bot.assistant_full_text_log_enabled &= loaded.logging.assistant_conversation_file.enabled;
    let runtime_config = BotRuntimeConfig {
        bot,
        data_api: loaded.data_api.clone(),
        base_directory: base_dir.to_path_buf(),
    };

    let telegram_config = TelegramApiClientConfig {
        schedule_delivery_concurrency: usize::try_from(
            loaded.bot.schedule_delivery_concurrency.clamp(1, 16),
        )
        .unwrap_or(4),
        schedule_delivery_queue_capacity: usize::try_from(
            loaded.bot.schedule_delivery_queue_capacity.max(1),
        )
        .unwrap_or(128),
        send_gate: TelegramSendGateConfig::default(),
        audit_logging_enabled: loaded.logging.request_response_file.enabled,
        ..TelegramApiClientConfig::default()
    };
    let telegram = TelegramClientAdapter::new(telegram_config)?;

    let data_api: Option<Arc<dyn DataApiPort>> = if runtime_config.data_api_configured() {
        Some(Arc::new(DataApiClientAdapter::from_options(
            &loaded.data_api,
        )?))
    } else {
        None
    };

    let collector = CompositeScheduleCollectorAdapter::create_default()?;
    let renderer = ChromiumDayRendererAdapter::new(&loaded.bot)?;
    let state_store = SqliteBotStateStoreAdapter::new();
    let data_api_store = SqliteDataApiStateStoreAdapter::new();
    let ops_store = SqliteOperationalStoresAdapter::new(
        loaded.bot.resolved_schedule_compact_payloads_enabled,
        loaded.bot.resolved_schedule_compress_payloads_enabled,
    );

    let journal_path = (!loaded
        .logging
        .assistant_conversation_file
        .path
        .trim()
        .is_empty())
    .then(|| PathBuf::from(loaded.logging.assistant_conversation_file.path.trim()));
    let journal_config = AssistantConversationJournalConfig {
        enabled: loaded.logging.assistant_conversation_file.enabled,
        full_text_enabled: loaded.bot.assistant_full_text_log_enabled,
        full_text_retained_limit: usize::try_from(
            loaded.bot.assistant_full_text_log_retained_file_count_limit.max(1),
        )
        .unwrap_or(3),
        path: journal_path,
        data_directory: Some(runtime_config.resolved_data_dir()),
        rolling_interval: JournalRollingInterval::parse_or_default(Some(
            &loaded.logging.assistant_conversation_file.rolling_interval,
        )),
        retained_file_count_limit: usize::try_from(
            loaded
                .logging
                .assistant_conversation_file
                .retained_file_count_limit
                .max(1),
        )
        .unwrap_or(14),
    };
    let street_warmer: Option<Arc<dyn StreetWarmer>> = data_api
        .as_ref()
        .map(|api| Arc::new(DataApiStreetWarmer::new(Arc::clone(api))) as Arc<dyn StreetWarmer>);
    let assistant = PowerMcpAssistantAdapter::new(journal_config, street_warmer)?;

    let ports = BotPorts {
        telegram: Arc::new(telegram.clone()),
        data_api,
        collector: Arc::new(collector),
        renderer: Arc::new(renderer.clone()),
        state_store: Arc::new(state_store.clone()),
        data_api_store: Arc::new(data_api_store),
        ops_store: Arc::new(ops_store),
        assistant: Arc::new(assistant.clone()),
    };

    Ok(DaemonComponents {
        config: runtime_config,
        ports,
        telegram,
        renderer,
        assistant,
        state_store,
    })
}

fn create_cli_data_api_adapter(
    base_url: &str,
    service_token: &str,
) -> BotResult<DataApiClientAdapter> {
    let opts = DtekDataApiOptions {
        enabled: true,
        base_url: base_url.to_owned(),
        service_token: service_token.to_owned(),
        ..DtekDataApiOptions::default()
    };
    DataApiClientAdapter::from_options(&opts)
}

fn create_cli_data_api_arc(base_url: &str, service_token: &str) -> BotResult<Arc<dyn DataApiPort>> {
    let adapter = create_cli_data_api_adapter(base_url, service_token)?;
    Ok(Arc::new(adapter))
}

fn read_data_api_service_token_env() -> Option<String> {
    std::env::var("DTEK_DATA_API_SERVICE_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("DtekDataApi__ServiceToken")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
}

/// Executes any of the 6 operator CLI sub-commands before Telegram daemon startup.
/// Returns `None` when `mode` is [`WorkerMode::Daemon`]; otherwise returns the exact process exit code.
pub async fn run_cli_subcommand(mode: &WorkerMode, base_dir: &Path) -> Option<i32> {
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();

    let code = match mode {
        WorkerMode::Daemon { .. } => return None,
        WorkerMode::Help => {
            let _ = writeln!(stdout, "{}", worker_usage());
            0
        }
        WorkerMode::InvalidArgs { raw_args } => {
            let _ = writeln!(
                stderr,
                "Unrecognized CLI argument(s): {}\n{}",
                raw_args.join(" "),
                worker_usage()
            );
            2
        }
        WorkerMode::DtekBrowserAssist { raw_args } => {
            commands::browser_assist::run(raw_args, &mut stdout, &mut stderr)
        }
        WorkerMode::AnnounceRelease { raw_args } => {
            commands::announce_release::run(raw_args, base_dir, &mut stdout, &mut stderr).await
        }
        WorkerMode::ProviderProxySelfTest { raw_args } => {
            commands::proxy_self_test::run(raw_args, &mut stdout, &mut stderr).await
        }
        WorkerMode::RuntimeSmoke { raw_args } => {
            let headless_env = std::env::var("DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE").ok();
            let config = dtek_render::DayTemplateRendererConfig {
                concurrency: 1,
                queue_capacity: 4,
                cache_entries: 8,
                cache_megabytes: 16,
                cache_minutes: 5,
                explicit_executable_override: headless_env
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from),
            };
            match ChromiumDayRendererAdapter::with_config(config) {
                Ok(renderer) => {
                    let exit = commands::runtime_smoke::run_with_renderer(
                        raw_args,
                        &renderer,
                        headless_env.as_deref(),
                        base_dir.to_path_buf(),
                        &mut stdout,
                        &mut stderr,
                    )
                    .await;
                    renderer.shutdown().await;
                    exit
                }
                Err(err) => {
                    let _ = writeln!(stderr, "Runtime smoke failed: {}", err.kind_name());
                    1
                }
            }
        }
        WorkerMode::DataApiPreflight { raw_args } => {
            let token = read_data_api_service_token_env();
            commands::data_api_preflight::run_with_client_factory(
                raw_args,
                create_cli_data_api_adapter,
                token,
                &mut stdout,
                &mut stderr,
            )
            .await
        }
        WorkerMode::DataApiMigration { raw_args } => {
            let token = read_data_api_service_token_env();
            commands::data_api_migration::run_with_client_factory(
                raw_args,
                create_cli_data_api_adapter,
                token,
                &mut stdout,
                &mut stderr,
            )
            .await
        }
        WorkerMode::DataApiApproveLegacyErrors { raw_args } => {
            let token = read_data_api_service_token_env();
            let state_store = SqliteBotStateStoreAdapter::new();
            let data_api_store = SqliteDataApiStateStoreAdapter::new();
            commands::data_api_approvals::run_with_ports(
                raw_args,
                create_cli_data_api_arc,
                &state_store,
                &data_api_store,
                token,
                &mut stdout,
                &mut stderr,
            )
            .await
        }
    };

    let _ = stdout.flush();
    let _ = stderr.flush();
    Some(code)
}

/// Waits for `SIGINT` (all platforms) or `SIGTERM` (Unix systemd stop) to trigger graceful shutdown.
pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sigterm) => {
                    let _ = sigterm.recv().await;
                }
                Err(_) => {
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            () = ctrl_c => {},
            () = terminate => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Gracefully shuts down worker browser and assistant resources concurrently with independent timeouts.
pub async fn shutdown_components(components: &DaemonComponents) {
    let assistant_shutdown =
        tokio::time::timeout(Duration::from_secs(10), components.assistant.shutdown());
    let renderer_shutdown =
        tokio::time::timeout(Duration::from_secs(10), components.renderer.shutdown());
    let _ = tokio::join!(assistant_shutdown, renderer_shutdown);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tracing::level_filters::LevelFilter;

    #[test]
    fn logging_level_precedence_honors_explicit_file_minimum_level_and_case_insensitive_default() {
        let tmp = TempDir::new().unwrap();
        let mut env = HashMap::new();
        env.insert(
            "TelegramChannelOutageBot__BotToken".into(),
            "123456:TEST_TOKEN_ABCDEF".into(),
        );
        env.insert("Logging__LogLevel__default".into(), "Debug".into());
        let loaded_default = load_worker_config(tmp.path(), &env).unwrap();
        let cfg_default = build_worker_logging_config(&loaded_default, tmp.path());
        assert_eq!(cfg_default.minimum_level, LevelFilter::DEBUG);

        env.insert("Logging__File__MinimumLevel".into(), "Warning".into());
        let loaded_explicit = load_worker_config(tmp.path(), &env).unwrap();
        let cfg_explicit = build_worker_logging_config(&loaded_explicit, tmp.path());
        assert_eq!(cfg_explicit.minimum_level, LevelFilter::WARN);
    }
}
