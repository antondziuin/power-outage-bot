use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use dtek_core::config::{LoadedWebAppConfig, LoggingOptions};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};
use url::Url;

pub const DEFAULT_LISTEN_URL: &str = "http://127.0.0.1:8091";

/// Parsed CLI options compatible with ASP.NET Core hosting flags (`--urls`, `--contentRoot`,
/// `--environment`) used by scripts and `rust-anything app replay`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliArgs {
    pub urls: Option<String>,
    pub content_root: Option<PathBuf>,
    pub environment: Option<String>,
    pub help_requested: bool,
    pub unknown_args: Vec<String>,
}

impl CliArgs {
    pub fn usage() -> &'static str {
        "Usage: dtek-webapp [--urls <http://host:port>] [--contentRoot <path>] [--environment <env>]"
    }

    pub fn parse<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut parsed = Self::default();
        let mut iter = args.into_iter().skip(1).peekable();
        while let Some(raw) = iter.next() {
            let arg = raw.as_ref();
            if arg == "--help" || arg == "-h" {
                parsed.help_requested = true;
            } else if let Some(val) = strip_flag_eq(arg, "--urls") {
                parsed.urls = Some(val.to_string());
            } else if arg.eq_ignore_ascii_case("--urls") {
                if let Some(next) = iter.next() {
                    parsed.urls = Some(next.as_ref().to_string());
                } else {
                    parsed.unknown_args.push(arg.to_string());
                }
            } else if let Some(val) =
                strip_flag_eq(arg, "--contentRoot").or_else(|| strip_flag_eq(arg, "--content-root"))
            {
                parsed.content_root = Some(PathBuf::from(val));
            } else if arg.eq_ignore_ascii_case("--contentRoot")
                || arg.eq_ignore_ascii_case("--content-root")
            {
                if let Some(next) = iter.next() {
                    parsed.content_root = Some(PathBuf::from(next.as_ref()));
                } else {
                    parsed.unknown_args.push(arg.to_string());
                }
            } else if let Some(val) = strip_flag_eq(arg, "--environment") {
                parsed.environment = Some(val.to_string());
            } else if arg.eq_ignore_ascii_case("--environment") {
                if let Some(next) = iter.next() {
                    parsed.environment = Some(next.as_ref().to_string());
                } else {
                    parsed.unknown_args.push(arg.to_string());
                }
            } else {
                parsed.unknown_args.push(arg.to_string());
            }
        }
        parsed
    }
}

/// Platform-appropriate fallback data directory when `DataDirectory` is empty.
pub fn default_data_directory() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from("data")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/var/lib/dtek")
    }
}

fn strip_flag_eq<'a>(arg: &'a str, flag: &str) -> Option<&'a str> {
    let (prefix, val) = arg.split_once('=')?;
    if prefix.eq_ignore_ascii_case(flag) {
        Some(val)
    } else {
        None
    }
}

/// Resolves the socket bind address from CLI `--urls`, `ASPNETCORE_URLS`, `URLS`, `PORT`,
/// falling back to `127.0.0.1:8091`.
pub fn resolve_bind_addr(
    cli: &CliArgs,
    env: &HashMap<String, String>,
) -> Result<SocketAddr, String> {
    if let Some(raw_urls) = cli
        .urls
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env_lookup(env, "ASPNETCORE_URLS").filter(|s| !s.trim().is_empty()))
        .or_else(|| env_lookup(env, "URLS").filter(|s| !s.trim().is_empty()))
    {
        // ASPNETCORE_URLS may contain semicolon-separated URLs; bind the first HTTP endpoint.
        if let Some(candidate) = raw_urls.split(';').map(str::trim).find(|s| !s.is_empty()) {
            return parse_listen_url(candidate);
        }
    }

    if let Some(port_raw) = env_lookup(env, "PORT").filter(|s| !s.trim().is_empty()) {
        let port: u16 = port_raw
            .trim()
            .parse()
            .map_err(|_| format!("Invalid PORT environment variable: '{port_raw}'."))?;
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }

    parse_listen_url(DEFAULT_LISTEN_URL)
}

pub fn parse_listen_url(raw: &str) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    // Accept ASP.NET wildcard hosts (`http://*:8091`, `http://+:8091`).
    let normalized = trimmed
        .replace("://*:", "://0.0.0.0:")
        .replace("://+:", "://0.0.0.0:");

    let url =
        Url::parse(&normalized).map_err(|e| format!("Invalid listen URL '{trimmed}': {e}"))?;
    if !url.scheme().eq_ignore_ascii_case("http") {
        return Err(format!(
            "Unsupported listen URL scheme '{}' (expected http).",
            url.scheme()
        ));
    }
    let port = url.port().unwrap_or(80);
    let host = url.host_str().unwrap_or("127.0.0.1");
    let ip: IpAddr = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else if host == "0.0.0.0" || host == "*" || host == "+" {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else if host == "[::]" || host == "::" {
        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
    } else {
        let clean = host.trim_start_matches('[').trim_end_matches(']');
        clean
            .parse::<IpAddr>()
            .map_err(|_| format!("Unsupported listen host '{host}' in '{trimmed}'."))?
    };

    Ok(SocketAddr::new(ip, port))
}

/// Resolves the WebApp content root (`--contentRoot` > cwd if `wwwroot` or `appsettings.json`
/// exists > executable directory > repo `web` fallback).
pub fn resolve_content_root(cli: &CliArgs) -> PathBuf {
    if let Some(explicit) = &cli.content_root {
        if explicit.is_absolute() {
            return explicit.clone();
        }
        if let Ok(cwd) = std::env::current_dir() {
            return cwd.join(explicit);
        }
        return explicit.clone();
    }

    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("wwwroot").is_dir() || cwd.join("appsettings.json").is_file() {
            return cwd;
        }
        let sibling = cwd.join("web");
        if sibling.join("wwwroot").is_dir() {
            return sibling;
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("wwwroot").is_dir() || dir.join("appsettings.json").is_file() {
                return dir.to_path_buf();
            }
        }
    }

    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Resolves the rolling log file directory and filename prefix matching `Program.cs:ResolveLogFilePath`.
pub fn resolve_log_file_path(logging: &LoggingOptions, data_directory: &Path) -> PathBuf {
    let configured = logging.file.path.trim();
    if !configured.is_empty() {
        return PathBuf::from(configured);
    }
    data_directory
        .join("logs")
        .join("telegram-address-webapp-.log")
}

/// Initializes `tracing` stdout + optional rolling daily file logger.
/// Returns the non-blocking [`WorkerGuard`] which must be held until process exit.
pub fn init_tracing(loaded: &LoadedWebAppConfig) -> Option<WorkerGuard> {
    let default_level = loaded
        .logging
        .log_levels
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Default"))
        .map(|(_, v)| dotnet_level_to_tracing(v))
        .unwrap_or("info");

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("{default_level},hyper=warn,tower_http=warn")));

    let data_dir = if loaded.webapp.data_directory.trim().is_empty() {
        default_data_directory()
    } else {
        PathBuf::from(loaded.webapp.data_directory.trim())
    };
    let log_path = resolve_log_file_path(&loaded.logging, &data_dir);
    let rotation = match loaded
        .logging
        .file
        .rolling_interval
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "hour" => Rotation::HOURLY,
        "minute" => Rotation::MINUTELY,
        "infinite" | "never" => Rotation::NEVER,
        _ => Rotation::DAILY,
    };
    let max_files =
        usize::try_from(loaded.logging.file.retained_file_count_limit.max(1)).unwrap_or(14);

    let file_layer_and_guard = log_path.parent().and_then(|dir| {
        if !dir.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(dir);
        }
        let stem = log_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("telegram-address-webapp-");
        let ext = log_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("log");
        let appender = RollingFileAppender::builder()
            .rotation(rotation)
            .filename_prefix(stem)
            .filename_suffix(ext)
            .max_log_files(max_files)
            .build(dir)
            .ok()?;
        let (non_blocking, guard) = tracing_appender::non_blocking(appender);
        Some((
            fmt::layer().with_ansi(false).with_writer(non_blocking),
            guard,
        ))
    });

    if let Some((file_layer, guard)) = file_layer_and_guard {
        let _ = tracing_subscriber::registry()
            .with(env_filter)
            .with(fmt::layer())
            .with(file_layer)
            .try_init();
        Some(guard)
    } else {
        let _ = tracing_subscriber::registry()
            .with(env_filter)
            .with(fmt::layer())
            .try_init();
        None
    }
}

fn dotnet_level_to_tracing(level: &str) -> &'static str {
    match level.trim().to_ascii_lowercase().as_str() {
        "trace" => "trace",
        "debug" => "debug",
        "warning" | "warn" => "warn",
        "error" | "critical" => "error",
        "none" => "off",
        _ => "info",
    }
}

fn env_lookup<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    if let Some(val) = env.get(key) {
        return Some(val.as_str());
    }
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// Waits for `SIGINT` (Ctrl+C) or Unix `SIGTERM` for graceful server shutdown.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_detects_help_and_unknown_flags() {
        let help = CliArgs::parse(["dtek-webapp", "--help"]);
        assert!(help.help_requested);
        assert!(help.unknown_args.is_empty());

        let bad = CliArgs::parse(["dtek-webapp", "--typo"]);
        assert!(!bad.help_requested);
        assert_eq!(bad.unknown_args, vec!["--typo".to_string()]);
    }

    #[test]
    fn resolves_bind_addr_precedence() {
        let cli = CliArgs::parse([
            "dtek-webapp",
            "--contentRoot",
            "web",
            "--urls",
            "http://127.0.0.1:9123",
        ]);
        let mut env = HashMap::new();
        env.insert("PORT".into(), "8099".into());
        env.insert("ASPNETCORE_URLS".into(), "http://127.0.0.1:8095".into());
        assert_eq!(
            resolve_bind_addr(&cli, &env).unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9123)
        );

        let empty_cli = CliArgs::default();
        assert_eq!(
            resolve_bind_addr(&empty_cli, &env).unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8095)
        );

        env.remove("ASPNETCORE_URLS");
        assert_eq!(
            resolve_bind_addr(&empty_cli, &env).unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8099)
        );

        env.remove("PORT");
        assert_eq!(
            resolve_bind_addr(&empty_cli, &env).unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8091)
        );
    }

    #[test]
    fn parses_aspnet_wildcard_urls() {
        assert_eq!(
            parse_listen_url("http://*:8091").unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8091)
        );
        assert_eq!(
            parse_listen_url("http://+:8092").unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8092)
        );
        assert_eq!(
            parse_listen_url("http://localhost:8093").unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8093)
        );
    }
}
