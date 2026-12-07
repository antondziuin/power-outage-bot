//! Tracing initialization for `dtek-worker`:
//! - Rolling daily primary log (`telegram-channel-outage-bot-.log`)
//! - Optional separate rolling request/response audit log (`telegram-channel-outage-bot-requests-.log`)
//!   filtered by `target.starts_with("RequestResponseAudit")`
//! - Optional `SharedProblemsLayer` (`Logging:SharedProblemsFile:Path`) redacting
//!   `BotToken`, `OpenAiApiKey`, `PowerMcpToken`, `ServiceToken`.

use std::path::{Path, PathBuf};

use tracing::level_filters::LevelFilter;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::filter::FilterFn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, Layer};

use crate::problems_sink::{SharedProblemsConfig, SharedProblemsGuard, SharedProblemsLayer};

/// Resolved logging configuration mirroring `Program.cs:52-109, 167-188, 265-323`.
#[derive(Clone)]
pub struct WorkerLoggingConfig {
    pub minimum_level: LevelFilter,
    pub primary_file_path: PathBuf,
    pub primary_rotation: Rotation,
    pub primary_retained_files: usize,
    pub request_response_enabled: bool,
    pub request_response_file_path: PathBuf,
    pub request_response_rotation: Rotation,
    pub request_response_retained_files: usize,
    pub shared_problems_path: Option<PathBuf>,
    pub redacted_secrets: Vec<String>,
}

impl std::fmt::Debug for WorkerLoggingConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerLoggingConfig")
            .field("minimum_level", &self.minimum_level)
            .field("primary_file_path", &self.primary_file_path)
            .field("primary_retained_files", &self.primary_retained_files)
            .field("request_response_enabled", &self.request_response_enabled)
            .field(
                "request_response_file_path",
                &self.request_response_file_path,
            )
            .field("shared_problems_path", &self.shared_problems_path)
            .field("redacted_secrets_count", &self.redacted_secrets.len())
            .finish()
    }
}

/// Guards that MUST remain alive for the lifetime of the daemon so non-blocking file appenders flush.
pub struct LoggingGuards {
    _guards: Vec<WorkerGuard>,
    _problems_guard: Option<SharedProblemsGuard>,
}

/// Parses `.NET` / Serilog minimum level names (`Verbose`, `Debug`, `Information`, `Warning`, `Error`, `Fatal`).
#[must_use]
pub fn parse_minimum_level(value: Option<&str>) -> LevelFilter {
    match value
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "verbose" | "trace" => LevelFilter::TRACE,
        "debug" => LevelFilter::DEBUG,
        "warning" | "warn" => LevelFilter::WARN,
        "error" | "fatal" | "critical" => LevelFilter::ERROR,
        "off" | "none" => LevelFilter::OFF,
        _ => LevelFilter::INFO,
    }
}

/// Parses `.NET` / Serilog rolling interval names (`Minute`, `Hour`, `Day`, `Infinite`).
#[must_use]
pub fn parse_rolling_interval(value: Option<&str>) -> Rotation {
    match value
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "minute" => Rotation::MINUTELY,
        "hour" => Rotation::HOURLY,
        "infinite" | "never" => Rotation::NEVER,
        _ => Rotation::DAILY,
    }
}

/// Resolves the primary log path (`Logging:File:Path` or `<data_dir>/logs/telegram-channel-outage-bot-.log`).
#[must_use]
pub fn resolve_primary_log_path(
    configured_path: Option<&str>,
    data_directory: Option<&str>,
    base_dir: &Path,
) -> PathBuf {
    if let Some(p) = configured_path.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    resolve_log_dir(data_directory, base_dir).join("telegram-channel-outage-bot-.log")
}

/// Resolves the request/response audit log path (`Logging:RequestResponseFile:Path` or default).
#[must_use]
pub fn resolve_request_response_log_path(
    configured_path: Option<&str>,
    data_directory: Option<&str>,
    base_dir: &Path,
) -> PathBuf {
    if let Some(p) = configured_path.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    resolve_log_dir(data_directory, base_dir).join("telegram-channel-outage-bot-requests-.log")
}

fn resolve_log_dir(data_directory: Option<&str>, base_dir: &Path) -> PathBuf {
    match data_directory.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("logs"),
        None => base_dir.join("logs"),
    }
}

fn build_rolling_appender(
    file_path: &Path,
    rotation: Rotation,
    max_log_files: usize,
) -> anyhow::Result<RollingFileAppender> {
    let dir = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let prefix = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("telegram-channel-outage-bot-");
    let suffix = file_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("log");

    let appender = RollingFileAppender::builder()
        .rotation(rotation)
        .filename_prefix(prefix)
        .filename_suffix(suffix)
        .max_log_files(max_log_files.max(1))
        .build(dir)?;
    Ok(appender)
}

/// Initializes the global `tracing` subscriber for the worker daemon.
pub fn init_daemon_logging(config: &WorkerLoggingConfig) -> anyhow::Result<LoggingGuards> {
    let mut guards = Vec::new();

    let primary_appender = build_rolling_appender(
        &config.primary_file_path,
        config.primary_rotation.clone(),
        config.primary_retained_files,
    )?;
    let (primary_writer, primary_guard) = tracing_appender::non_blocking(primary_appender);
    guards.push(primary_guard);

    let req_resp_enabled = config.request_response_enabled;
    let primary_layer = fmt::layer()
        .with_ansi(false)
        .with_writer(primary_writer)
        .with_filter(config.minimum_level)
        .with_filter(FilterFn::new(move |meta| {
            !req_resp_enabled || !meta.target().starts_with("RequestResponseAudit")
        }));

    let rr_layer = if config.request_response_enabled {
        let rr_appender = build_rolling_appender(
            &config.request_response_file_path,
            config.request_response_rotation.clone(),
            config.request_response_retained_files,
        )?;
        let (rr_writer, rr_guard) = tracing_appender::non_blocking(rr_appender);
        guards.push(rr_guard);
        Some(
            fmt::layer()
                .with_ansi(false)
                .with_writer(rr_writer)
                .with_filter(config.minimum_level)
                .with_filter(FilterFn::new(|meta| {
                    meta.target().starts_with("RequestResponseAudit")
                })),
        )
    } else {
        None
    };

    let (shared_layer, problems_guard) = match &config.shared_problems_path {
        Some(path) if !path.as_os_str().is_empty() => {
            let sink_cfg = SharedProblemsConfig::new(path.clone(), config.redacted_secrets.clone());
            let (layer, guard) = SharedProblemsLayer::spawn_with_guard(sink_cfg)?;
            (Some(layer), Some(guard))
        }
        _ => (None, None),
    };

    let stderr_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(config.minimum_level)
        .with_filter(FilterFn::new(|meta| {
            !meta.target().starts_with("RequestResponseAudit")
        }));

    tracing_subscriber::registry()
        .with(stderr_layer)
        .with(primary_layer)
        .with(rr_layer)
        .with(shared_layer)
        .try_init()?;

    Ok(LoggingGuards {
        _guards: guards,
        _problems_guard: problems_guard,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn resolves_levels_intervals_and_default_paths() {
        assert_eq!(parse_minimum_level(Some("Debug")), LevelFilter::DEBUG);
        assert_eq!(parse_minimum_level(Some("Warning")), LevelFilter::WARN);
        assert_eq!(parse_minimum_level(Some("Information")), LevelFilter::INFO);
        assert_eq!(parse_minimum_level(None), LevelFilter::INFO);

        assert_eq!(parse_rolling_interval(Some("Hour")), Rotation::HOURLY);
        assert_eq!(parse_rolling_interval(Some("Day")), Rotation::DAILY);
        assert_eq!(parse_rolling_interval(None), Rotation::DAILY);

        let base = Path::new("/opt/dtek");
        assert_eq!(
            resolve_primary_log_path(None, Some("/var/lib/dtek"), base),
            PathBuf::from("/var/lib/dtek/logs/telegram-channel-outage-bot-.log")
        );
        assert_eq!(
            resolve_request_response_log_path(None, None, base),
            PathBuf::from("/opt/dtek/logs/telegram-channel-outage-bot-requests-.log")
        );
    }
}
