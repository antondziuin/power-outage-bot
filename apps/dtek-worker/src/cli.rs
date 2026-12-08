//! `clap`-powered CLI argument parsing and sub-mode dispatch for `dtek-worker`.
//!
//! Matches `DTEK.TelegramChannelOutageBotWorker/Program.cs` exact flag precedence and modes.

use clap::Parser;

/// DTEK Telegram Channel Outage Bot Worker daemon and operator CLI.
#[derive(Debug, Parser)]
#[command(
    name = "dtek-worker",
    version,
    about = "DTEK Telegram outage notification bot worker daemon and operator utilities",
    disable_help_flag = true
)]
pub struct WorkerCli {
    /// Raw arguments passed to the worker (dispatched to operator modes or daemon config).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

/// Selected execution mode for the `dtek-worker` binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerMode {
    /// Normal long-running Telegram bot daemon.
    Daemon {
        /// Remaining CLI args (for `.NET`-style configuration overrides if any).
        args: Vec<String>,
    },
    /// `--provider-proxy-self-test` isolated transport probe.
    ProviderProxySelfTest { raw_args: Vec<String> },
    /// `--runtime-smoke` SQLite + `Europe/Kyiv` + `chrome-headless-shell` PNG verification.
    RuntimeSmoke { raw_args: Vec<String> },
    /// `--data-api-approve-legacy-errors` operator approval command.
    DataApiApproveLegacyErrors { raw_args: Vec<String> },
    /// `--data-api-preflight` operator read-only GET comparison.
    DataApiPreflight { raw_args: Vec<String> },
    /// `--data-api-migration` operator export/preview/apply command.
    DataApiMigration { raw_args: Vec<String> },
    /// `--dtek-browser-assist` clean stub per ADR-002.
    DtekBrowserAssist { raw_args: Vec<String> },
    /// `--announce-release` generates and publishes LLM release notes to the community forum.
    AnnounceRelease { raw_args: Vec<String> },
    /// `--help` / `-h` top-level worker usage output (exit `0`).
    Help,
    /// Unrecognized top-level CLI arguments (fail closed with exit `2` instead of starting daemon).
    InvalidArgs { raw_args: Vec<String> },
}

/// Concise top-level CLI usage text for `dtek-worker`.
#[must_use]
pub fn worker_usage() -> &'static str {
    "Usage: dtek-worker [subcommand]\n\n\
     Daemon mode:\n  \
       dtek-worker                              Start the Telegram outage bot worker daemon\n\n\
     Operator subcommands:\n  \
       --provider-proxy-self-test [options]     Verify outbound provider proxy transport\n  \
       --runtime-smoke                          Verify SQLite, Europe/Kyiv tzdata, and headless PNG render\n  \
       --data-api-approve-legacy-errors [...]   Review and approve legacy Data API errors\n  \
       --data-api-preflight [...]               Read-only GET preflight parity check\n  \
       --data-api-migration [...]               Export, preview, or apply Data API state migration\n  \
       --dtek-browser-assist                    Deprecated ADR-002 stub\n  \
       --announce-release [...]                 Publish LLM release notes to community forum\n  \
       -h, --help                               Show this help message and exit"
}

/// Parses process arguments via `clap` and resolves the exact `WorkerMode`.
pub fn parse_from_os_args<I, T>(iter: I) -> Result<WorkerMode, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = WorkerCli::try_parse_from(iter)?;
    Ok(parse_worker_mode(&cli.args))
}

/// Parses raw arguments (excluding `argv[0]`) using the exact precedence of `Program.cs`.
#[must_use]
pub fn parse_worker_mode(args: &[String]) -> WorkerMode {
    if args.iter().any(|arg| arg == "--provider-proxy-self-test") {
        return WorkerMode::ProviderProxySelfTest {
            raw_args: args.to_vec(),
        };
    }
    if args.iter().any(|arg| arg == "--runtime-smoke") {
        return WorkerMode::RuntimeSmoke {
            raw_args: args.to_vec(),
        };
    }
    if args
        .iter()
        .any(|arg| arg == "--data-api-approve-legacy-errors")
    {
        return WorkerMode::DataApiApproveLegacyErrors {
            raw_args: args.to_vec(),
        };
    }
    if args
        .iter()
        .any(|arg| arg.eq_ignore_ascii_case("--data-api-preflight"))
    {
        return WorkerMode::DataApiPreflight {
            raw_args: args.to_vec(),
        };
    }
    if args
        .iter()
        .any(|arg| arg.eq_ignore_ascii_case("--data-api-migration"))
    {
        return WorkerMode::DataApiMigration {
            raw_args: args.to_vec(),
        };
    }
    if args
        .iter()
        .any(|arg| arg.eq_ignore_ascii_case("--dtek-browser-assist"))
    {
        return WorkerMode::DtekBrowserAssist {
            raw_args: args.to_vec(),
        };
    }
    if args
        .iter()
        .any(|arg| arg.eq_ignore_ascii_case("--announce-release"))
    {
        return WorkerMode::AnnounceRelease {
            raw_args: args.to_vec(),
        };
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return WorkerMode::Help;
    }
    if !args.is_empty() {
        return WorkerMode::InvalidArgs {
            raw_args: args.to_vec(),
        };
    }
    WorkerMode::Daemon {
        args: Vec::new(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn to_vec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn recognizes_all_six_cli_modes_with_exact_casing_rules() {
        assert!(matches!(
            parse_worker_mode(&to_vec(&["--runtime-smoke"])),
            WorkerMode::RuntimeSmoke { .. }
        ));
        assert!(matches!(
            parse_worker_mode(&to_vec(&["--provider-proxy-self-test", "--failure-only"])),
            WorkerMode::ProviderProxySelfTest { .. }
        ));
        assert!(matches!(
            parse_worker_mode(&to_vec(&["--data-api-approve-legacy-errors"])),
            WorkerMode::DataApiApproveLegacyErrors { .. }
        ));
        assert!(matches!(
            parse_worker_mode(&to_vec(&["--DATA-API-PREFLIGHT", "--help"])),
            WorkerMode::DataApiPreflight { .. }
        ));
        assert!(matches!(
            parse_worker_mode(&to_vec(&["--Data-Api-Migration", "--help"])),
            WorkerMode::DataApiMigration { .. }
        ));
        assert!(matches!(
            parse_worker_mode(&to_vec(&["--DTEK-BROWSER-ASSIST"])),
            WorkerMode::DtekBrowserAssist { .. }
        ));
        // Top-level --help / -h prints usage and never starts live daemon polling.
        assert_eq!(parse_worker_mode(&to_vec(&["--help"])), WorkerMode::Help);
        assert_eq!(parse_worker_mode(&to_vec(&["-h"])), WorkerMode::Help);
        // Case-sensitive flags or typos fail closed via InvalidArgs instead of starting Daemon.
        assert!(matches!(
            parse_worker_mode(&to_vec(&["--RUNTIME-SMOKE"])),
            WorkerMode::InvalidArgs { .. }
        ));
        assert!(matches!(
            parse_worker_mode(&to_vec(&["--unknown-flag"])),
            WorkerMode::InvalidArgs { .. }
        ));
        assert!(matches!(
            parse_worker_mode(&to_vec(&[])),
            WorkerMode::Daemon { .. }
        ));
    }

    #[test]
    fn clap_parser_handles_os_argv_including_submode_help() {
        let mode = parse_from_os_args(["dtek-worker", "--data-api-migration", "--help"]).unwrap();
        assert!(matches!(mode, WorkerMode::DataApiMigration { .. }));
    }
}
