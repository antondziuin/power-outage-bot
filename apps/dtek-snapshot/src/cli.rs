use std::collections::HashMap;
use std::path::PathBuf;

use dtek_core::config::{load_snapshot_config, LoadedSnapshotConfig};
use dtek_core::CoreError;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{fmt, EnvFilter};

/// Parsed CLI mode for `dtek-snapshot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotCliOutcome {
    /// Normal headless snapshot generation run (zero positional/flag arguments).
    Run,
    /// `-h` / `--help` usage output (exit `0`).
    Help,
    /// Unknown CLI arguments (fail closed with `EXIT_ERROR` = `1`).
    InvalidArgs(Vec<String>),
}

/// Concise CLI usage message for `dtek-snapshot`.
pub fn snapshot_usage() -> &'static str {
    "Usage: dtek-snapshot [-h | --help]\n\n\
     Fetches regional outage schedules, renders PNG snapshots via chrome-headless-shell,\n\
     and commits/pushes changes to DATA_REPO_URL."
}

/// Parses `std::env::args()` (including `argv[0]`), supporting `-h`/`--help` and rejecting unknown flags.
pub fn parse_snapshot_cli_args<I, S>(args: I) -> SnapshotCliOutcome
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let rest: Vec<String> = args
        .into_iter()
        .skip(1)
        .map(|s| s.as_ref().to_string())
        .collect();
    if rest.is_empty() {
        return SnapshotCliOutcome::Run;
    }
    if rest.iter().any(|a| a == "--help" || a == "-h") && rest.len() == 1 {
        return SnapshotCliOutcome::Help;
    }
    SnapshotCliOutcome::InvalidArgs(rest)
}

/// Resolves the snapshot generator base directory (executable directory if `appsettings.json`
/// exists there, else CWD).
pub fn resolve_base_directory() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir.join("appsettings.json").is_file() {
                return dir.to_path_buf();
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("appsettings.json").is_file() {
            return cwd;
        }
        return cwd;
    }
    PathBuf::from(".")
}

/// Loads `DTEK.ScheduleSnapshotGenerator`-compatible configuration (`appsettings.json` -> env ->
/// `DTEK_CONFIG_FILE` -> env re-override) from `base_dir`.
pub fn load_config(
    base_dir: &std::path::Path,
    env: &HashMap<String, String>,
) -> Result<LoadedSnapshotConfig, CoreError> {
    load_snapshot_config(base_dir, env)
}

/// Initializes concise console tracing matching `DTEK.ScheduleSnapshotGenerator/Program.cs`.
pub fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = fmt().with_env_filter(filter).with_target(false).try_init();
}

/// Spawns a Ctrl+C / SIGTERM listener that cancels the returned [`CancellationToken`].
pub fn install_cancellation_handler() -> CancellationToken {
    let token = CancellationToken::new();
    let cancel_clone = token.clone();
    tokio::spawn(async move {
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
        cancel_clone.cancel();
    });
    token
}

/// Looks up an environment variable case-insensitively (`DATA_REPO_URL`).
pub fn lookup_env_case_insensitive<'a>(
    env: &'a HashMap<String, String>,
    key: &str,
) -> Option<&'a str> {
    if let Some(v) = env.get(key) {
        return Some(v.as_str());
    }
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn parses_help_and_rejects_unknown_flags() {
        assert_eq!(
            parse_snapshot_cli_args(["dtek-snapshot"]),
            SnapshotCliOutcome::Run
        );
        assert_eq!(
            parse_snapshot_cli_args(["dtek-snapshot", "--help"]),
            SnapshotCliOutcome::Help
        );
        assert_eq!(
            parse_snapshot_cli_args(["dtek-snapshot", "-h"]),
            SnapshotCliOutcome::Help
        );
        assert_eq!(
            parse_snapshot_cli_args(["dtek-snapshot", "--dry-run"]),
            SnapshotCliOutcome::InvalidArgs(vec!["--dry-run".to_string()])
        );
    }
}
