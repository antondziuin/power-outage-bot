use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use thiserror::Error;
use tokio::fs;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use dtek_core::config::GeneratorOptions;

use crate::git_runner::GitProcessRunner;
use crate::models::{
    build_render_requests, safe_group_file_stem, RegionScheduleSnapshot, SnapshotRenderRequest,
    SnapshotRenderResult,
};
use crate::publisher::{is_safe_region_id, DataRepoPublisher, PublishError, PublisherConfig};

/// Exit codes matching `DTEK.ScheduleSnapshotGenerator/Program.cs`.
pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_CANCELLED: i32 = 2;

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub region_sources: BTreeMap<String, String>,
    pub region_affiliations: BTreeMap<String, String>,
    pub output_directory: String,
    pub base_directory: PathBuf,
    pub publisher: PublisherConfig,
}

impl PipelineConfig {
    pub fn from_generator_options(opts: &GeneratorOptions, base_directory: PathBuf) -> Self {
        Self {
            region_sources: opts.region_sources.clone(),
            region_affiliations: opts.region_affiliations.clone(),
            output_directory: opts.output_directory.clone(),
            base_directory: base_directory.clone(),
            publisher: PublisherConfig {
                data_repo_directory: opts.data_repo_directory.clone(),
                commit_author_name: opts.data_repo_commit_author_name.clone(),
                commit_author_email: opts.data_repo_commit_author_email.clone(),
                base_directory,
            },
        }
    }
}

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

/// Pluggable schedule fetcher backend (Mykolaiv HTTP + DTEK Data API + ADR-002 collector hook).
#[async_trait]
pub trait SnapshotScheduleFetcher: Send + Sync {
    async fn fetch_region_schedule(
        &self,
        region_id: &str,
        source_url: &str,
        region_affiliation: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<Option<String>, FetchError>;
}

/// Pluggable PNG renderer backend (`chrome-headless-shell` via `dtek-render` in production).
#[async_trait]
pub trait SnapshotImageRenderer: Send + Sync {
    async fn render_group(
        &self,
        request: &SnapshotRenderRequest,
        cancel: CancellationToken,
    ) -> Result<SnapshotRenderResult, RenderError>;

    async fn render_all_groups(
        &self,
        request: &SnapshotRenderRequest,
        cancel: CancellationToken,
    ) -> Result<SnapshotRenderResult, RenderError>;
}

/// Runs the full `ScheduleSnapshotGenerator` pipeline and returns its exact CLI exit code
/// (`0` = ok/no-changes, `1` = error or 0 regions succeeded, `2` = cancelled).
pub async fn run_snapshot_pipeline(
    config: &PipelineConfig,
    data_repo_url: Option<&str>,
    fetcher: &dyn SnapshotScheduleFetcher,
    renderer: &dyn SnapshotImageRenderer,
    git_runner: Option<Arc<dyn GitProcessRunner>>,
    cancel: CancellationToken,
) -> i32 {
    if config.region_sources.is_empty() {
        error!("No RegionSources configured. Aborting.");
        return EXIT_ERROR;
    }

    let Some(repo_url) = data_repo_url.filter(|s| !s.trim().is_empty()) else {
        error!("DATA_REPO_URL environment variable is not set. Aborting.");
        return EXIT_ERROR;
    };

    let region_list: Vec<&str> = config.region_sources.keys().map(String::as_str).collect();
    info!(regions = %region_list.join(", "), "DTEK Schedule Snapshot Generator starting");

    // Step 1: Fetch all configured regions.
    let mut snapshots = Vec::with_capacity(config.region_sources.len());
    for (region_id, source_url) in &config.region_sources {
        if cancel.is_cancelled() {
            warn!("Operation was cancelled.");
            return EXIT_CANCELLED;
        }
        info!(region_id = %region_id, "Fetching schedule for region");
        let affiliation = config
            .region_affiliations
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(region_id))
            .map(|(_, v)| v.as_str());

        match fetcher
            .fetch_region_schedule(region_id, source_url, affiliation, cancel.clone())
            .await
        {
            Ok(Some(json)) if !json.trim().is_empty() => {
                let render_requests = build_render_requests(region_id, &json);
                info!(
                    region_id = %region_id,
                    render_count = render_requests.len(),
                    "Fetched schedule for region"
                );
                snapshots.push(RegionScheduleSnapshot {
                    region_id: region_id.clone(),
                    schedule_json: Some(json),
                    fetch_error: None,
                    render_requests,
                });
            }
            Ok(_) => {
                warn!(region_id = %region_id, "No schedule data returned for region");
                snapshots.push(RegionScheduleSnapshot {
                    region_id: region_id.clone(),
                    schedule_json: None,
                    fetch_error: Some("No schedule data returned.".to_string()),
                    render_requests: Vec::new(),
                });
            }
            Err(FetchError::Cancelled) => {
                warn!("Operation was cancelled.");
                return EXIT_CANCELLED;
            }
            Err(FetchError::Failed(msg)) => {
                warn!(region_id = %region_id, error = %msg, "Failed to fetch schedule for region");
                snapshots.push(RegionScheduleSnapshot {
                    region_id: region_id.clone(),
                    schedule_json: None,
                    fetch_error: Some(msg),
                    render_requests: Vec::new(),
                });
            }
        }
    }

    let success_count = snapshots.iter().filter(|s| s.is_success()).count();
    let fail_count = snapshots.len().saturating_sub(success_count);
    info!(
        succeeded = success_count,
        failed = fail_count,
        "Fetch complete"
    );
    if success_count == 0 {
        error!("All region fetches failed. Aborting without commit.");
        return EXIT_ERROR;
    }

    // Step 2: Prepare output directory (relative to executable base_directory, matching C#).
    let configured_output = Path::new(&config.output_directory);
    let output_dir = if configured_output.is_absolute() {
        configured_output.to_path_buf()
    } else {
        config.base_directory.join(configured_output)
    };

    if fs::metadata(&output_dir).await.is_ok() {
        if let Err(err) = fs::remove_dir_all(&output_dir).await {
            error!(error = %err, "Failed to clean output directory");
            return EXIT_ERROR;
        }
    }
    if let Err(err) = fs::create_dir_all(&output_dir).await {
        error!(error = %err, "Failed to create output directory");
        return EXIT_ERROR;
    }

    // Step 3: Render PNGs and write output files for each successful region.
    for snapshot in snapshots.iter().filter(|s| s.is_success()) {
        if let Err(code) = process_snapshot(snapshot, renderer, &output_dir, cancel.clone()).await {
            return code;
        }
    }

    // Step 4: Publish to data repo.
    let publisher = match git_runner {
        Some(runner) => DataRepoPublisher::with_runner(config.publisher.clone(), runner),
        None => DataRepoPublisher::new(config.publisher.clone()),
    };

    match publisher
        .publish(repo_url, &output_dir, &snapshots, cancel)
        .await
    {
        Ok(()) => {
            info!("Schedule snapshot generation complete.");
            EXIT_OK
        }
        Err(PublishError::Cancelled) => {
            warn!("Operation was cancelled.");
            EXIT_CANCELLED
        }
        Err(PublishError::InvalidOperation(msg)) => {
            error!(error = %msg, "Fatal error during schedule snapshot generation");
            EXIT_ERROR
        }
    }
}

async fn process_snapshot(
    snapshot: &RegionScheduleSnapshot,
    renderer: &dyn SnapshotImageRenderer,
    output_dir: &Path,
    cancel: CancellationToken,
) -> Result<(), i32> {
    if !is_safe_region_id(&snapshot.region_id) {
        error!("Rejected unsafe RegionSources key during snapshot output generation");
        return Err(EXIT_ERROR);
    }
    let region_dir = output_dir.join(&snapshot.region_id);
    if let Err(err) = fs::create_dir_all(&region_dir).await {
        error!(region_id = %snapshot.region_id, error = %err, "Failed to create region output directory");
        return Err(EXIT_ERROR);
    }

    if let Some(schedule_json) = &snapshot.schedule_json {
        let json_path = region_dir.join("schedule.json");
        if let Err(err) = fs::write(&json_path, schedule_json).await {
            error!(region_id = %snapshot.region_id, error = %err, "Failed to write schedule.json");
            return Err(EXIT_ERROR);
        }
    }

    for request in &snapshot.render_requests {
        if cancel.is_cancelled() {
            warn!("Operation was cancelled.");
            return Err(EXIT_CANCELLED);
        }

        let day_label = if request.is_tomorrow {
            "tomorrow"
        } else {
            "today"
        };

        let render_outcome = if request.is_all_groups {
            renderer.render_all_groups(request, cancel.clone()).await
        } else {
            renderer.render_group(request, cancel.clone()).await
        };

        match render_outcome {
            Ok(rendered) => {
                let png_path = if request.is_all_groups {
                    region_dir.join(format!("all_groups_{day_label}.png"))
                } else {
                    let group_safe = safe_group_file_stem(&request.group_key);
                    region_dir.join(format!("{group_safe}_{day_label}.png"))
                };
                if let Err(err) = fs::write(&png_path, &rendered.png_bytes).await {
                    warn!(
                        region_id = %snapshot.region_id,
                        day = day_label,
                        error = %err,
                        "Failed to write rendered PNG. Skipping."
                    );
                    continue;
                }
                let label = if request.is_all_groups {
                    "all-groups"
                } else {
                    request.group_key.as_str()
                };
                info!(
                    region_id = %snapshot.region_id,
                    label = label,
                    day = day_label,
                    bytes = rendered.png_bytes.len(),
                    "Rendered snapshot image"
                );
            }
            Err(RenderError::Cancelled) => {
                warn!("Operation was cancelled.");
                return Err(EXIT_CANCELLED);
            }
            Err(RenderError::Failed(msg)) => {
                let label = if request.is_all_groups {
                    "all-groups"
                } else {
                    request.group_key.as_str()
                };
                warn!(
                    region_id = %snapshot.region_id,
                    label = label,
                    day = day_label,
                    error = %msg,
                    "Failed to render snapshot image. Skipping."
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tempfile::TempDir;

    struct StaticFetcher {
        responses: BTreeMap<String, Result<Option<String>, String>>,
    }

    #[async_trait]
    impl SnapshotScheduleFetcher for StaticFetcher {
        async fn fetch_region_schedule(
            &self,
            region_id: &str,
            _source_url: &str,
            _region_affiliation: Option<&str>,
            cancel: CancellationToken,
        ) -> Result<Option<String>, FetchError> {
            if cancel.is_cancelled() {
                return Err(FetchError::Cancelled);
            }
            match self.responses.get(region_id) {
                Some(Ok(v)) => Ok(v.clone()),
                Some(Err(e)) => Err(FetchError::Failed(e.clone())),
                None => Ok(None),
            }
        }
    }

    struct StubRenderer;

    #[async_trait]
    impl SnapshotImageRenderer for StubRenderer {
        async fn render_group(
            &self,
            request: &SnapshotRenderRequest,
            _cancel: CancellationToken,
        ) -> Result<SnapshotRenderResult, RenderError> {
            Ok(SnapshotRenderResult {
                png_bytes: format!("PNG:{}:{}", request.group_key, request.day_epoch).into_bytes(),
            })
        }

        async fn render_all_groups(
            &self,
            request: &SnapshotRenderRequest,
            _cancel: CancellationToken,
        ) -> Result<SnapshotRenderResult, RenderError> {
            Ok(SnapshotRenderResult {
                png_bytes: format!("PNG:ALL:{}", request.day_epoch).into_bytes(),
            })
        }
    }

    async fn run_git(dir: &Path, args: &[&str]) {
        let status = tokio::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    #[tokio::test]
    async fn end_to_end_pipeline_renders_and_publishes_to_bare_git_repo() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("remote.git");
        let seed = tmp.path().join("seed");
        fs::create_dir_all(&bare).await.unwrap();
        fs::create_dir_all(&seed).await.unwrap();

        run_git(&bare, &["init", "--bare", "--quiet"]).await;
        run_git(&seed, &["init", "--quiet"]).await;
        run_git(&seed, &["config", "user.email", "seed@example.test"]).await;
        run_git(&seed, &["config", "user.name", "Seed"]).await;
        fs::write(seed.join("README.md"), "init\n").await.unwrap();
        run_git(&seed, &["add", "-A"]).await;
        run_git(&seed, &["commit", "-m", "initial"]).await;
        run_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]).await;
        run_git(&seed, &["push", "origin", "HEAD"]).await;

        let schedule_json = r#"{
            "regionId": "mykolaiv_obl",
            "fact": {
                "today": 1700000000,
                "data": {
                    "1700000000": { "GPV1.1": { "1": "yes" } },
                    "1700086400": { "GPV1.1": { "1": "no" } }
                }
            },
            "preset": {
                "sch_names": { "GPV1.1": "Група 1.1" }
            }
        }"#;

        let mut region_sources = BTreeMap::new();
        region_sources.insert(
            "mykolaiv_obl".to_string(),
            "https://off.energy.mk.ua/".to_string(),
        );
        region_sources.insert(
            "kyiv".to_string(),
            "https://www.dtek-kem.com.ua/ua/shutdowns".to_string(),
        );

        let mut responses = BTreeMap::new();
        responses.insert(
            "mykolaiv_obl".to_string(),
            Ok(Some(schedule_json.to_string())),
        );
        responses.insert(
            "kyiv".to_string(),
            Err("direct scraping disabled".to_string()),
        );

        let config = PipelineConfig {
            region_sources,
            region_affiliations: BTreeMap::new(),
            output_directory: "output".to_string(),
            base_directory: tmp.path().to_path_buf(),
            publisher: PublisherConfig {
                data_repo_directory: "data-repo".to_string(),
                commit_author_name: "Snapshot Bot".to_string(),
                commit_author_email: "bot@dtek-snapshot.local".to_string(),
                base_directory: tmp.path().to_path_buf(),
            },
        };

        let code = run_snapshot_pipeline(
            &config,
            Some(bare.to_str().unwrap()),
            &StaticFetcher { responses },
            &StubRenderer,
            None,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(code, EXIT_OK);

        let repo_dir = tmp.path().join("data-repo");
        assert!(repo_dir
            .join("snapshots/mykolaiv_obl/schedule.json")
            .exists());
        assert!(repo_dir
            .join("snapshots/mykolaiv_obl/all_groups_today.png")
            .exists());
        assert!(repo_dir
            .join("snapshots/mykolaiv_obl/all_groups_tomorrow.png")
            .exists());
        assert!(repo_dir
            .join("snapshots/mykolaiv_obl/GPV1_1_today.png")
            .exists());
        assert!(repo_dir
            .join("snapshots/mykolaiv_obl/GPV1_1_tomorrow.png")
            .exists());

        let meta_raw = fs::read_to_string(repo_dir.join("meta.json"))
            .await
            .unwrap();
        let meta: serde_json::Value = serde_json::from_str(&meta_raw).unwrap();
        assert_eq!(meta["regions"]["mykolaiv_obl"]["success"], true);
        assert_eq!(meta["regions"]["mykolaiv_obl"]["hasTomorrow"], true);
        assert_eq!(meta["regions"]["kyiv"]["success"], false);
    }

    #[tokio::test]
    async fn returns_exit_code_1_when_all_regions_fail_or_env_missing_and_2_when_cancelled() {
        let tmp = TempDir::new().unwrap();
        let mut region_sources = BTreeMap::new();
        region_sources.insert("kyiv".to_string(), "https://dtek.example/".to_string());
        let config = PipelineConfig {
            region_sources,
            region_affiliations: BTreeMap::new(),
            output_directory: "output".to_string(),
            base_directory: tmp.path().to_path_buf(),
            publisher: PublisherConfig {
                base_directory: tmp.path().to_path_buf(),
                ..PublisherConfig::default()
            },
        };

        // Missing DATA_REPO_URL -> exit 1.
        let fetcher = StaticFetcher {
            responses: BTreeMap::new(),
        };
        assert_eq!(
            run_snapshot_pipeline(
                &config,
                None,
                &fetcher,
                &StubRenderer,
                None,
                CancellationToken::new()
            )
            .await,
            EXIT_ERROR
        );

        // Zero regions succeeded -> exit 1.
        assert_eq!(
            run_snapshot_pipeline(
                &config,
                Some("https://example.test/repo.git"),
                &fetcher,
                &StubRenderer,
                None,
                CancellationToken::new()
            )
            .await,
            EXIT_ERROR
        );

        // Cancelled -> exit 2.
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            run_snapshot_pipeline(
                &config,
                Some("https://example.test/repo.git"),
                &fetcher,
                &StubRenderer,
                None,
                cancel
            )
            .await,
            EXIT_CANCELLED
        );

        // Path-traversal region_id -> rejected with EXIT_ERROR before writing outside output_dir.
        let mut bad_sources = BTreeMap::new();
        bad_sources.insert("../escaped".to_string(), "https://dtek.example/".to_string());
        let mut bad_responses = BTreeMap::new();
        bad_responses.insert(
            "../escaped".to_string(),
            Ok(Some(r#"{"fact":{"today":1700000000,"data":{}}}"#.to_string())),
        );
        let bad_cfg = PipelineConfig {
            region_sources: bad_sources,
            ..config
        };
        assert_eq!(
            run_snapshot_pipeline(
                &bad_cfg,
                Some("https://example.test/repo.git"),
                &StaticFetcher {
                    responses: bad_responses
                },
                &StubRenderer,
                None,
                CancellationToken::new()
            )
            .await,
            EXIT_ERROR
        );
        assert!(!tmp.path().join("escaped").exists());
    }
}
