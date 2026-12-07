use std::collections::HashMap;
use std::process::ExitCode;
use std::sync::Arc;

use tracing::error;

use dtek_core::config::DtekDataApiOptions;
use dtek_snapshot::cli::{
    init_tracing, install_cancellation_handler, load_config, lookup_env_case_insensitive,
    parse_snapshot_cli_args, resolve_base_directory, snapshot_usage, SnapshotCliOutcome,
};
use dtek_snapshot::fetch_adapter::NetSnapshotFetcher;
use dtek_snapshot::git_runner::SystemGitProcessRunner;
use dtek_snapshot::pipeline::{run_snapshot_pipeline, PipelineConfig, EXIT_ERROR};
use dtek_snapshot::render_adapter::ChromiumRenderAdapter;

#[tokio::main]
async fn main() -> ExitCode {
    match parse_snapshot_cli_args(std::env::args()) {
        SnapshotCliOutcome::Help => {
            println!("{}", snapshot_usage());
            return ExitCode::SUCCESS;
        }
        SnapshotCliOutcome::InvalidArgs(bad) => {
            eprintln!(
                "Unrecognized CLI argument(s): {}\n{}",
                bad.join(" "),
                snapshot_usage()
            );
            return ExitCode::from(1);
        }
        SnapshotCliOutcome::Run => {}
    }

    init_tracing();

    let code = run().await;
    let byte = u8::try_from(code.clamp(0, 255)).unwrap_or(1);
    ExitCode::from(byte)
}

async fn run() -> i32 {
    let env: HashMap<String, String> = std::env::vars().collect();
    let base_dir = resolve_base_directory();

    let loaded = match load_config(&base_dir, &env) {
        Ok(cfg) => cfg,
        Err(err) => {
            error!(error = %err, "Failed to load ScheduleSnapshotGenerator configuration");
            return EXIT_ERROR;
        }
    };

    let data_api_opts = match loaded.raw.section(DtekDataApiOptions::SECTION_NAME) {
        Some(sec) => match DtekDataApiOptions::bind_from_section(sec) {
            Ok(opts) => Some(opts),
            Err(err) => {
                error!(error = %err, "Invalid DtekDataApi configuration");
                return EXIT_ERROR;
            }
        },
        None => None,
    };

    let fetcher = match NetSnapshotFetcher::new(
        &loaded.generator,
        data_api_opts.as_ref(),
        base_dir.to_string_lossy().into_owned(),
    ) {
        Ok(f) => f,
        Err(err) => {
            error!(error = %err, "Failed to initialize snapshot schedule fetcher");
            return EXIT_ERROR;
        }
    };

    let renderer =
        ChromiumRenderAdapter::from_generator_options(&loaded.generator, base_dir.clone());
    let pipeline_config = PipelineConfig::from_generator_options(&loaded.generator, base_dir);
    let data_repo_url = lookup_env_case_insensitive(&env, "DATA_REPO_URL");
    let cancel = install_cancellation_handler();

    let exit_code = run_snapshot_pipeline(
        &pipeline_config,
        data_repo_url,
        &fetcher,
        &renderer,
        Some(Arc::new(SystemGitProcessRunner)),
        cancel,
    )
    .await;

    renderer.shutdown().await;
    exit_code
}
