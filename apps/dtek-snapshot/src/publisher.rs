use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use chrono::{SecondsFormat, Utc};
use percent_encoding::percent_decode_str;
use serde::Serialize;
use thiserror::Error;
use tokio::fs;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use url::Url;

use crate::git_runner::{GitCommandSpec, GitProcessRunner, GitRunError, SystemGitProcessRunner};
use crate::models::RegionScheduleSnapshot;

#[derive(Debug, Clone)]
pub struct PublisherConfig {
    pub data_repo_directory: String,
    pub commit_author_name: String,
    pub commit_author_email: String,
    pub base_directory: PathBuf,
}

impl Default for PublisherConfig {
    fn default() -> Self {
        let base_directory = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            data_repo_directory: "data-repo".to_string(),
            commit_author_name: "Schedule Snapshot Bot".to_string(),
            commit_author_email: "bot@dtek-snapshot.local".to_string(),
            base_directory,
        }
    }
}

#[derive(Debug, Error)]
pub enum PublishError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("{0}")]
    InvalidOperation(String),
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct GitRemote {
    pub url: String,
    pub origin: Option<String>,
    pub authorization_header: Option<String>,
}

impl std::fmt::Debug for GitRemote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitRemote")
            .field("url", &self.url)
            .field("origin", &self.origin)
            .field(
                "authorization_header",
                &self.authorization_header.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl GitRemote {
    /// Parses a repository remote URL and strips HTTP(S) credentials into an ephemeral Basic header.
    /// Never reflects raw URL or credentials in returned errors.
    pub(crate) fn create(raw: &str) -> Result<Self, PublishError> {
        let trimmed = raw.trim();
        let looks_like_http = starts_with_ignore_ascii_case(trimmed, "http:")
            || starts_with_ignore_ascii_case(trimmed, "https:");

        // Reject whitespace-padded HTTP(S) remotes fail-closed before parsing.
        if looks_like_http && raw != trimmed {
            return Err(PublishError::InvalidOperation(
                "The HTTP repository URL is invalid.".to_string(),
            ));
        }

        // Reject empty remotes, option-injection (`--upload-pack=...`), control characters,
        // and Git remote-helper syntax (`ext::`, `fd::`, etc.).
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
            || trimmed.contains("::")
        {
            return Err(PublishError::InvalidOperation(
                "The repository URL is invalid.".to_string(),
            ));
        }

        // Windows drive-letter (`G:\...`, `C:/...`) and UNC (`\\...`) local paths are valid
        // local remotes; check before `Url::parse` treats a 1-letter drive as an unknown scheme.
        if is_windows_local_path(trimmed) {
            return Ok(Self {
                url: raw.to_string(),
                origin: None,
                authorization_header: None,
            });
        }

        let parsed = match Url::parse(raw) {
            Ok(uri) => uri,
            Err(_) => {
                if looks_like_http {
                    return Err(PublishError::InvalidOperation(
                        "The HTTP repository URL is invalid.".to_string(),
                    ));
                }
                // Reject any unparseable `scheme://...` URL (e.g., malformed credentialed URLs)
                // instead of falling through to `git clone` argv or `.git/config`.
                if trimmed.contains("://") {
                    return Err(PublishError::InvalidOperation(
                        "The repository URL is invalid.".to_string(),
                    ));
                }
                return Ok(Self {
                    url: raw.to_string(),
                    origin: None,
                    authorization_header: None,
                });
            }
        };

        let scheme = parsed.scheme();
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            if parsed.password().is_some() {
                return Err(PublishError::InvalidOperation(
                    "Password authentication in repository URLs is supported only for HTTP and HTTPS."
                        .to_string(),
                ));
            }
            if trimmed.contains("://")
                && !scheme.eq_ignore_ascii_case("ssh")
                && !scheme.eq_ignore_ascii_case("git")
                && !scheme.eq_ignore_ascii_case("file")
            {
                return Err(PublishError::InvalidOperation(
                    "The repository URL scheme is not supported.".to_string(),
                ));
            }
            return Ok(Self {
                url: raw.to_string(),
                origin: None,
                authorization_header: None,
            });
        }

        if parsed.host_str().is_none() {
            return Err(PublishError::InvalidOperation(
                "The HTTP repository URL is invalid.".to_string(),
            ));
        }

        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(PublishError::InvalidOperation(
                "HTTP repository URLs cannot include a query or fragment.".to_string(),
            ));
        }

        let mut safe_uri = parsed.clone();
        if safe_uri.set_username("").is_err() || safe_uri.set_password(None).is_err() {
            return Err(PublishError::InvalidOperation(
                "The HTTP repository URL is invalid.".to_string(),
            ));
        }

        let safe_url_str = safe_uri.as_str().to_string();
        if parsed.username().is_empty() && parsed.password().is_none() {
            return Ok(Self {
                url: safe_url_str,
                origin: None,
                authorization_header: None,
            });
        }

        let username = percent_decode_str(parsed.username())
            .decode_utf8()
            .map_err(|_| {
                PublishError::InvalidOperation("The HTTP repository URL is invalid.".to_string())
            })?;
        let password = match parsed.password() {
            Some(raw_pass) => percent_decode_str(raw_pass).decode_utf8().map_err(|_| {
                PublishError::InvalidOperation("The HTTP repository URL is invalid.".to_string())
            })?,
            None => std::borrow::Cow::Borrowed(""),
        };

        let credentials = format!("{username}:{password}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes());
        let header = format!("Authorization: Basic {encoded}");
        let origin = format!("{}/", safe_uri.origin().ascii_serialization());

        Ok(Self {
            url: safe_url_str,
            origin: Some(origin),
            authorization_header: Some(header),
        })
    }
}

pub struct DataRepoPublisher {
    config: PublisherConfig,
    runner: Arc<dyn GitProcessRunner>,
    env_override: Option<BTreeMap<String, String>>,
}

impl DataRepoPublisher {
    pub fn new(config: PublisherConfig) -> Self {
        Self {
            config,
            runner: Arc::new(SystemGitProcessRunner),
            env_override: None,
        }
    }

    pub fn with_runner(config: PublisherConfig, runner: Arc<dyn GitProcessRunner>) -> Self {
        Self {
            config,
            runner,
            env_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_runner_and_env(
        config: PublisherConfig,
        runner: Arc<dyn GitProcessRunner>,
        env_override: BTreeMap<String, String>,
    ) -> Self {
        Self {
            config,
            runner,
            env_override: Some(env_override),
        }
    }

    pub async fn publish(
        &self,
        data_repo_url: &str,
        output_directory: &Path,
        snapshots: &[RegionScheduleSnapshot],
        cancel: CancellationToken,
    ) -> Result<(), PublishError> {
        let remote = GitRemote::create(data_repo_url)?;
        let configured_repo = Path::new(&self.config.data_repo_directory);
        let repo_dir = if configured_repo.is_absolute() {
            configured_repo.to_path_buf()
        } else {
            self.config.base_directory.join(configured_repo)
        };

        // Step 1: Clone or reset the repo (sanitizing persisted remotes before fetch).
        self.clone_or_reset_repo(&remote, &repo_dir, cancel.clone())
            .await?;

        // Step 2: Configure local git identity.
        self.run_git(
            &repo_dir,
            &[
                "config",
                "--local",
                "user.email",
                &self.config.commit_author_email,
            ],
            None,
            false,
            cancel.clone(),
        )
        .await?;
        self.run_git(
            &repo_dir,
            &[
                "config",
                "--local",
                "user.name",
                &self.config.commit_author_name,
            ],
            None,
            false,
            cancel.clone(),
        )
        .await?;

        // Step 3: Copy output files into repo's snapshots/ directory.
        let snapshots_dir = repo_dir.join("snapshots");
        fs::create_dir_all(&snapshots_dir).await.map_err(|_| {
            PublishError::InvalidOperation("Could not prepare snapshots directory.".to_string())
        })?;
        copy_output_to_repo(output_directory, &snapshots_dir).await?;

        // Step 4: Write meta.json.
        write_meta_json(&repo_dir, snapshots).await?;

        // Step 5: Stage all changes.
        self.run_git(&repo_dir, &["add", "-A"], None, false, cancel.clone())
            .await?;

        // Step 6: Check if there are changes.
        let diff_exit_code = self
            .run_git(
                &repo_dir,
                &["diff", "--cached", "--quiet"],
                None,
                true,
                cancel.clone(),
            )
            .await?;
        if diff_exit_code == 0 {
            info!("No changes to commit to data repository.");
            return Ok(());
        }
        if diff_exit_code != 1 {
            return Err(PublishError::InvalidOperation(format!(
                "git diff failed with exit code {diff_exit_code}."
            )));
        }

        // Step 7: Commit.
        let timestamp = Utc::now().format("%Y-%m-%d %H:%M:%S UTC");
        let message = format!("chore: schedule snapshot {timestamp}");
        self.run_git(
            &repo_dir,
            &["commit", "-m", &message],
            None,
            false,
            cancel.clone(),
        )
        .await?;

        // Step 8: Push.
        info!("Pushing changes to data repository.");
        self.run_git(
            &repo_dir,
            &["push", "origin", "HEAD"],
            Some(&remote),
            false,
            cancel,
        )
        .await?;

        info!("Successfully published schedule snapshots to data repository.");
        Ok(())
    }

    async fn clone_or_reset_repo(
        &self,
        remote: &GitRemote,
        repo_dir: &Path,
        cancel: CancellationToken,
    ) -> Result<(), PublishError> {
        let git_dir = repo_dir.join(".git");
        let exists = fs::metadata(&git_dir)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false);

        if exists {
            info!("Resetting existing data repo clone.");
            // Replace every fetch/push URL, including credentials left by older versions,
            // before any network request can consult the remote.
            self.run_git(
                repo_dir,
                &[
                    "config",
                    "--local",
                    "--replace-all",
                    "--",
                    "remote.origin.url",
                    &remote.url,
                ],
                None,
                false,
                cancel.clone(),
            )
            .await?;
            self.run_git(
                repo_dir,
                &[
                    "config",
                    "--local",
                    "--replace-all",
                    "--",
                    "remote.origin.pushurl",
                    &remote.url,
                ],
                None,
                false,
                cancel.clone(),
            )
            .await?;
            self.run_git(
                repo_dir,
                &["fetch", "--depth", "1", "origin"],
                Some(remote),
                false,
                cancel.clone(),
            )
            .await?;
            self.run_git(
                repo_dir,
                &["reset", "--hard", "origin/HEAD"],
                None,
                false,
                cancel,
            )
            .await?;
        } else {
            info!("Cloning data repository.");
            fs::create_dir_all(repo_dir).await.map_err(|_| {
                PublishError::InvalidOperation(
                    "Could not create data repository directory.".to_string(),
                )
            })?;
            let parent_dir = repo_dir.parent().ok_or_else(|| {
                PublishError::InvalidOperation("Data repository directory has no parent.".into())
            })?;
            let dir_name = repo_dir
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| {
                    PublishError::InvalidOperation(
                        "Data repository directory name is invalid.".into(),
                    )
                })?;
            self.run_git(
                parent_dir,
                &["clone", "--depth", "1", "--", &remote.url, dir_name],
                Some(remote),
                false,
                cancel,
            )
            .await?;
        }

        Ok(())
    }

    async fn run_git(
        &self,
        working_dir: &Path,
        args: &[&str],
        remote: Option<&GitRemote>,
        allow_non_zero: bool,
        cancel: CancellationToken,
    ) -> Result<i32, PublishError> {
        if cancel.is_cancelled() {
            return Err(PublishError::Cancelled);
        }

        let command_name = args.first().copied().unwrap_or("command");
        // Neither process output nor arbitrary exception text is safe to report:
        // Git and credential helpers can echo authenticated URLs and headers.
        debug!(command = command_name, "Running git command");

        let base_env: BTreeMap<String, String> = match &self.env_override {
            Some(map) => map.clone(),
            None => std::env::vars().collect(),
        };

        let spec = create_git_start_info(working_dir, args, remote, &base_env).map_err(|_| {
            PublishError::InvalidOperation(format!("Could not execute git {command_name}."))
        })?;

        let exit_code = match self.runner.run(&spec, cancel.clone()).await {
            Ok(code) => code,
            Err(GitRunError::Cancelled) => return Err(PublishError::Cancelled),
            Err(GitRunError::ExecutionFailed) => {
                return Err(PublishError::InvalidOperation(format!(
                    "Could not execute git {command_name}."
                )));
            }
        };

        if exit_code != 0 && !allow_non_zero {
            warn!(
                command = command_name,
                exit_code = exit_code,
                "git command exited with non-zero status"
            );
            return Err(PublishError::InvalidOperation(format!(
                "git {command_name} failed with exit code {exit_code}."
            )));
        }

        Ok(exit_code)
    }
}

pub(crate) fn create_git_start_info(
    working_dir: &Path,
    args: &[&str],
    remote: Option<&GitRemote>,
    base_env: &BTreeMap<String, String>,
) -> Result<GitCommandSpec, PublishError> {
    let mut env = BTreeMap::new();
    for (key, value) in base_env {
        if key.eq_ignore_ascii_case("DATA_REPO_URL")
            || starts_with_ignore_ascii_case(key, "GIT_TRACE")
            || key.eq_ignore_ascii_case("GIT_CURL_VERBOSE")
        {
            continue;
        }
        env.insert(key.clone(), value.clone());
    }

    if let Some(remote) = remote {
        if let (Some(auth_header), Some(origin)) = (
            remote.authorization_header.as_deref(),
            remote.origin.as_deref(),
        ) {
            let scoped = format!("http.{origin}.");
            let url_scoped = format!("http.{}.", remote.url);
            let configuration: [(String, String); 8] = [
                (format!("{scoped}extraHeader"), String::new()),
                (format!("{scoped}extraHeader"), auth_header.to_string()),
                (format!("{url_scoped}extraHeader"), String::new()),
                (format!("{url_scoped}extraHeader"), auth_header.to_string()),
                (format!("{scoped}followRedirects"), "false".to_string()),
                (format!("{url_scoped}followRedirects"), "false".to_string()),
                ("credential.helper".to_string(), String::new()),
                ("credential.interactive".to_string(), "false".to_string()),
            ];

            let inherited_count: i32 = match get_env_ignore_ascii_case(&env, "GIT_CONFIG_COUNT") {
                Some(raw_count) => {
                    if raw_count.is_empty() || !raw_count.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(PublishError::InvalidOperation(
                            "Inherited Git configuration count is invalid.".to_string(),
                        ));
                    }
                    let parsed = raw_count.parse::<i32>().map_err(|_| {
                        PublishError::InvalidOperation(
                            "Inherited Git configuration count is invalid.".to_string(),
                        )
                    })?;
                    let config_len = i32::try_from(configuration.len()).map_err(|_| {
                        PublishError::InvalidOperation(
                            "Inherited Git configuration count is invalid.".to_string(),
                        )
                    })?;
                    if parsed > i32::MAX - config_len {
                        return Err(PublishError::InvalidOperation(
                            "Inherited Git configuration count is invalid.".to_string(),
                        ));
                    }
                    parsed
                }
                None => 0,
            };

            let config_len = i32::try_from(configuration.len()).unwrap_or(8);
            set_env_ignore_ascii_case(
                &mut env,
                "GIT_CONFIG_COUNT",
                (inherited_count + config_len).to_string(),
            );
            for (idx, (k, v)) in configuration.iter().enumerate() {
                let slot = inherited_count + i32::try_from(idx).unwrap_or(0);
                set_env_ignore_ascii_case(&mut env, &format!("GIT_CONFIG_KEY_{slot}"), k.clone());
                set_env_ignore_ascii_case(&mut env, &format!("GIT_CONFIG_VALUE_{slot}"), v.clone());
            }

            // Git reads GIT_CONFIG_PARAMETERS after indexed config. Preserve its settings too,
            // then repeat our controls so it cannot undo them.
            if let Some(existing_params) = get_env_ignore_ascii_case(&env, "GIT_CONFIG_PARAMETERS")
            {
                if !existing_params.trim().is_empty() {
                    let appended: Vec<String> = configuration
                        .iter()
                        .map(|(k, v)| {
                            format!(
                                "{}={}",
                                quote_git_config_parameter(k),
                                quote_git_config_parameter(v)
                            )
                        })
                        .collect();
                    let combined = format!("{existing_params} {}", appended.join(" "));
                    set_env_ignore_ascii_case(&mut env, "GIT_CONFIG_PARAMETERS", combined);
                }
            }

            set_env_ignore_ascii_case(&mut env, "GIT_TERMINAL_PROMPT", "0".to_string());
        }
    }

    // Never allow any git subprocess (HTTP, SSH, or credential manager) to block on interactive prompts.
    set_env_ignore_ascii_case(&mut env, "GIT_TERMINAL_PROMPT", "0".to_string());
    set_env_ignore_ascii_case(&mut env, "GCM_INTERACTIVE", "never".to_string());

    Ok(GitCommandSpec {
        program: "git".to_string(),
        working_dir: working_dir.to_path_buf(),
        args: args.iter().map(|s| (*s).to_string()).collect(),
        env,
    })
}

pub(crate) fn quote_git_config_parameter(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(crate) fn is_safe_region_id(region_id: &str) -> bool {
    !region_id.is_empty()
        && region_id.len() <= 64
        && region_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_windows_local_path(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    if bytes.starts_with(b"\\\\") {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn sanitize_public_fetch_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Failed to fetch regional schedule.".to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    let contains_sensitive_or_transport_detail = trimmed.contains("://")
        || trimmed.contains('@')
        || trimmed.contains('\\')
        || lower.contains("bearer ")
        || lower.contains("dtek_service_")
        || lower.contains("power_mcp_")
        || lower.contains("sk-")
        || lower.contains("/var/")
        || lower.contains("/opt/")
        || lower.contains("/etc/")
        || lower.contains("/home/")
        || lower.contains("/root/")
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f);
    if contains_sensitive_or_transport_detail {
        return "Failed to fetch regional schedule.".to_string();
    }
    trimmed.chars().take(160).collect()
}

async fn copy_output_to_repo(
    output_directory: &Path,
    snapshots_dir: &Path,
) -> Result<(), PublishError> {
    let exists = fs::metadata(output_directory)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if !exists {
        warn!("Output directory does not exist.");
        return Ok(());
    }

    let mut region_entries = fs::read_dir(output_directory).await.map_err(|_| {
        PublishError::InvalidOperation("Could not read output directory.".to_string())
    })?;
    while let Some(region_entry) = region_entries.next_entry().await.map_err(|_| {
        PublishError::InvalidOperation("Could not iterate output directory.".to_string())
    })? {
        let file_type = region_entry.file_type().await.map_err(|_| {
            PublishError::InvalidOperation("Could not read output entry metadata.".to_string())
        })?;
        if !file_type.is_dir() {
            continue;
        }
        let region_name = region_entry.file_name();
        let Some(region_str) = region_name.to_str().filter(|s| is_safe_region_id(s)) else {
            return Err(PublishError::InvalidOperation(
                "Unsafe region snapshot directory name.".to_string(),
            ));
        };
        let dest_region_dir = snapshots_dir.join(region_str);
        // Remove stale PNGs (e.g. yesterday's `*_tomorrow.png` or retired group keys) for
        // succeeded regions while leaving failed regions (absent from `output_directory`) intact.
        if fs::metadata(&dest_region_dir).await.is_ok() {
            fs::remove_dir_all(&dest_region_dir).await.map_err(|_| {
                PublishError::InvalidOperation("Could not clean region snapshot directory.".into())
            })?;
        }
        fs::create_dir_all(&dest_region_dir).await.map_err(|_| {
            PublishError::InvalidOperation("Could not create region snapshot directory.".into())
        })?;

        let mut files = fs::read_dir(region_entry.path()).await.map_err(|_| {
            PublishError::InvalidOperation("Could not read region output directory.".to_string())
        })?;
        while let Some(file_entry) = files.next_entry().await.map_err(|_| {
            PublishError::InvalidOperation("Could not iterate region output files.".to_string())
        })? {
            let entry_type = file_entry.file_type().await.map_err(|_| {
                PublishError::InvalidOperation("Could not inspect output file.".to_string())
            })?;
            if !entry_type.is_file() {
                continue;
            }
            let dest_file = dest_region_dir.join(file_entry.file_name());
            fs::copy(file_entry.path(), dest_file).await.map_err(|_| {
                PublishError::InvalidOperation("Could not copy snapshot file.".to_string())
            })?;
        }
    }

    info!("Copied output files to snapshots directory.");
    Ok(())
}

#[derive(Serialize)]
#[serde(untagged)]
enum RegionMetaStatus {
    Ok {
        success: bool,
        groups: Vec<String>,
        #[serde(rename = "hasTomorrow")]
        has_tomorrow: bool,
    },
    Err {
        success: bool,
        error: Option<String>,
    },
}

#[derive(Serialize)]
struct MetaJson {
    #[serde(rename = "generatedAt")]
    generated_at: String,
    regions: BTreeMap<String, RegionMetaStatus>,
}

async fn write_meta_json(
    repo_dir: &Path,
    snapshots: &[RegionScheduleSnapshot],
) -> Result<(), PublishError> {
    let mut regions = BTreeMap::new();
    for snapshot in snapshots {
        if snapshot.is_success() {
            let mut groups: Vec<String> = snapshot
                .render_requests
                .iter()
                .map(|r| r.group_key.clone())
                .collect();
            groups.sort_by_key(|k| k.to_ascii_lowercase());
            groups.dedup();
            let has_tomorrow = snapshot.render_requests.iter().any(|r| r.is_tomorrow);
            regions.insert(
                snapshot.region_id.clone(),
                RegionMetaStatus::Ok {
                    success: true,
                    groups,
                    has_tomorrow,
                },
            );
        } else {
            let sanitized_err = snapshot
                .fetch_error
                .as_deref()
                .map(sanitize_public_fetch_error);
            regions.insert(
                snapshot.region_id.clone(),
                RegionMetaStatus::Err {
                    success: false,
                    error: sanitized_err,
                },
            );
        }
    }

    let meta = MetaJson {
        generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, false),
        regions,
    };

    let content = serde_json::to_string_pretty(&meta).map_err(|_| {
        PublishError::InvalidOperation("Could not serialize meta.json.".to_string())
    })?;
    let meta_path = repo_dir.join("meta.json");
    fs::write(&meta_path, content)
        .await
        .map_err(|_| PublishError::InvalidOperation("Could not write meta.json.".to_string()))?;
    info!("Written meta.json.");
    Ok(())
}

fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn get_env_ignore_ascii_case<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    if let Some(exact) = env.get(name) {
        return Some(exact.as_str());
    }
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn set_env_ignore_ascii_case(env: &mut BTreeMap<String, String>, name: &str, value: String) {
    let existing_keys: Vec<String> = env
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(name))
        .cloned()
        .collect();
    for k in existing_keys {
        env.remove(&k);
    }
    env.insert(name.to_string(), value);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    use std::process::Stdio;
    use tempfile::TempDir;

    const PASSWORD: &str = "p@ss:/\" with space";

    fn encoded_password() -> String {
        utf8_percent_encode(PASSWORD, NON_ALPHANUMERIC).to_string()
    }

    fn basic_token() -> String {
        base64::engine::general_purpose::STANDARD
            .encode(format!("deploy bot:{PASSWORD}").as_bytes())
    }

    fn authenticated_url() -> String {
        format!(
            "https://deploy%20bot:{}@example.test:8443/team/data.git",
            encoded_password()
        )
    }

    fn assert_safe(value: &str) {
        assert!(!value.contains(PASSWORD), "leaked raw password in: {value}");
        assert!(
            !value
                .to_ascii_lowercase()
                .contains(&encoded_password().to_ascii_lowercase()),
            "leaked encoded password in: {value}"
        );
        assert!(
            !value.contains(&basic_token()),
            "leaked basic token in: {value}"
        );
        assert!(
            !value.contains(&authenticated_url()),
            "leaked authenticated url in: {value}"
        );
    }

    #[derive(Debug, Clone)]
    struct RecordedCall {
        args: Vec<String>,
        config: Vec<(String, String)>,
        inherited_data_repo_url: bool,
    }

    struct FakeGitRunner {
        repo: PathBuf,
        real: SystemGitProcessRunner,
        calls: Mutex<Vec<RecordedCall>>,
        network_calls: Mutex<Vec<GitCommandSpec>>,
        fail_push: bool,
        throw_on_push: bool,
    }

    impl FakeGitRunner {
        fn new(repo: PathBuf) -> Self {
            Self {
                repo,
                real: SystemGitProcessRunner,
                calls: Mutex::new(Vec::new()),
                network_calls: Mutex::new(Vec::new()),
                fail_push: false,
                throw_on_push: false,
            }
        }

        async fn init_repo(&self) {
            fs::create_dir_all(&self.repo).await.unwrap();
            let code = self.local_git(&["init", "--quiet"]).await;
            assert_eq!(code, 0);
        }

        async fn seed_authenticated_clone(&self) {
            self.init_repo().await;
            let cfg_path = self.repo.join(".git").join("config");
            let mut existing = fs::read_to_string(&cfg_path).await.unwrap();
            existing.push_str(
                "\n[remote \"origin\"]\n\
                 \turl = https://old:STALE_SECRET@example.test/old.git\n\
                 \turl = https://old:STALE_SECRET@example.test/extra.git\n\
                 \tpushurl = https://old:STALE_SECRET@example.test/push.git\n\
                 \tpushurl = https://old:STALE_SECRET@example.test/extra-push.git\n",
            );
            fs::write(&cfg_path, existing).await.unwrap();
        }

        async fn local_git(&self, args: &[&str]) -> i32 {
            let spec = GitCommandSpec {
                program: "git".to_string(),
                working_dir: self.repo.clone(),
                args: args.iter().map(|s| (*s).to_string()).collect(),
                env: std::env::vars().collect(),
            };
            self.real
                .run(&spec, CancellationToken::new())
                .await
                .unwrap()
        }
    }

    #[async_trait]
    impl GitProcessRunner for FakeGitRunner {
        async fn run(
            &self,
            spec: &GitCommandSpec,
            cancel: CancellationToken,
        ) -> Result<i32, GitRunError> {
            let cmd = spec.args.first().map(String::as_str).unwrap_or("");
            if matches!(cmd, "clone" | "fetch" | "push") {
                self.network_calls.lock().push(spec.clone());
            }

            let count: usize = get_env_ignore_ascii_case(&spec.env, "GIT_CONFIG_COUNT")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let mut config = Vec::with_capacity(count);
            for i in 0..count {
                let k = get_env_ignore_ascii_case(&spec.env, &format!("GIT_CONFIG_KEY_{i}"))
                    .unwrap_or("")
                    .to_string();
                let v = get_env_ignore_ascii_case(&spec.env, &format!("GIT_CONFIG_VALUE_{i}"))
                    .unwrap_or("")
                    .to_string();
                config.push((k, v));
            }
            let inherited_data_repo_url =
                get_env_ignore_ascii_case(&spec.env, "DATA_REPO_URL").is_some();

            self.calls.lock().push(RecordedCall {
                args: spec.args.clone(),
                config,
                inherited_data_repo_url,
            });

            if cmd == "clone" {
                self.init_repo().await;
                let remote_url = &spec.args[spec.args.len() - 2];
                return Ok(self
                    .local_git(&["remote", "add", "origin", remote_url])
                    .await);
            }
            if cmd == "config" {
                return self.real.run(spec, cancel).await;
            }
            if cmd == "diff" {
                return Ok(1);
            }
            if cmd == "push" && self.fail_push {
                if self.throw_on_push {
                    return Err(GitRunError::ExecutionFailed);
                }
                let secret = format!("{} {} {}", authenticated_url(), PASSWORD, basic_token());
                let mut echo_env: BTreeMap<String, String> = std::env::vars().collect();
                echo_env.insert("DTEK_GIT_TEST_SECRET".to_string(), secret);
                #[cfg(windows)]
                let echo_spec = {
                    let script = "[Console]::Out.WriteLine('PRIVATE_STDOUT ' + $env:DTEK_GIT_TEST_SECRET); [Console]::Error.WriteLine('PRIVATE_STDERR ' + $env:DTEK_GIT_TEST_SECRET); exit 17";
                    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
                    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
                    GitCommandSpec {
                        program: "powershell.exe".to_string(),
                        working_dir: self.repo.clone(),
                        args: vec![
                            "-NoProfile".into(),
                            "-NonInteractive".into(),
                            "-EncodedCommand".into(),
                            encoded,
                        ],
                        env: echo_env,
                    }
                };
                #[cfg(not(windows))]
                let echo_spec = GitCommandSpec {
                    program: "/bin/sh".to_string(),
                    working_dir: self.repo.clone(),
                    args: vec![
                        "-c".into(),
                        r#"printf 'PRIVATE_STDOUT %s\n' "$DTEK_GIT_TEST_SECRET"; printf 'PRIVATE_STDERR %s\n' "$DTEK_GIT_TEST_SECRET" >&2; exit 17"#.into(),
                    ],
                    env: echo_env,
                };
                return self.real.run(&echo_spec, cancel).await;
            }
            Ok(0)
        }
    }

    async fn query_git_config(original: &GitCommandSpec, args: &[&str]) -> String {
        let mut cmd = tokio::process::Command::new("git");
        cmd.current_dir(&original.working_dir)
            .env_clear()
            .envs(&original.env)
            .arg("config")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = cmd.output().await.unwrap();
        assert!(
            output.status.success(),
            "git config failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn clean_env() -> BTreeMap<String, String> {
        std::env::vars()
            .filter(|(k, _)| {
                !starts_with_ignore_ascii_case(k, "GIT_CONFIG_")
                    && !starts_with_ignore_ascii_case(k, "GIT_TRACE")
                    && !k.eq_ignore_ascii_case("GIT_CURL_VERBOSE")
                    && !k.eq_ignore_ascii_case("DATA_REPO_URL")
            })
            .collect()
    }

    fn make_config(repo: &Path) -> PublisherConfig {
        PublisherConfig {
            data_repo_directory: repo.to_string_lossy().to_string(),
            commit_author_name: "user name \"with quotes\"".to_string(),
            commit_author_email: "test@example.test".to_string(),
            base_directory: repo.parent().unwrap().to_path_buf(),
        }
    }

    #[tokio::test]
    async fn http_credentials_use_only_ephemeral_config_and_every_persisted_remote_is_sanitized() {
        for existing in [false, true] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo with spaces");
            let output = tmp.path().join("output");
            fs::create_dir_all(&output).await.unwrap();

            let runner = Arc::new(FakeGitRunner::new(repo.clone()));
            if existing {
                runner.seed_authenticated_clone().await;
            }

            let publisher = DataRepoPublisher::with_runner_and_env(
                make_config(&repo),
                runner.clone(),
                clean_env(),
            );
            publisher
                .publish(&authenticated_url(), &output, &[], CancellationToken::new())
                .await
                .unwrap();

            let calls = runner.calls.lock().clone();
            let network: Vec<_> = calls
                .iter()
                .filter(|c| matches!(c.args[0].as_str(), "clone" | "fetch" | "push"))
                .collect();
            assert_eq!(network.len(), 2);
            for call in network {
                let last_extra = call
                    .config
                    .iter()
                    .rev()
                    .find(|(k, _)| k.ends_with(".extraHeader"))
                    .unwrap();
                assert_eq!(
                    last_extra.1,
                    format!("Authorization: Basic {}", basic_token())
                );
                assert!(call.config.iter().any(|(k, v)| {
                    k == "http.https://example.test:8443/.followRedirects" && v == "false"
                }));
                assert!(call
                    .config
                    .iter()
                    .any(|(k, v)| k == "credential.helper" && v.is_empty()));
                assert!(call
                    .config
                    .iter()
                    .any(|(k, v)| k == "credential.interactive" && v == "false"));
            }

            for call in &calls {
                assert!(!call.inherited_data_repo_url);
                for arg in &call.args {
                    assert_safe(arg);
                }
                if !matches!(call.args[0].as_str(), "clone" | "fetch" | "push") {
                    assert!(call.config.is_empty());
                }
            }

            let git_config = fs::read_to_string(repo.join(".git").join("config"))
                .await
                .unwrap();
            assert_safe(&git_config);
            assert!(!git_config.contains("STALE_SECRET"));
            assert!(!git_config.to_ascii_lowercase().contains("extraheader"));
            assert!(git_config.contains("https://example.test:8443/team/data.git"));
            assert!(git_config
                .replace("\\\"", "\"")
                .contains("user name \"with quotes\""));

            if existing {
                let fetch_idx = calls.iter().position(|c| c.args[0] == "fetch").unwrap();
                let pushurl_idx = calls
                    .iter()
                    .position(|c| c.args.iter().any(|a| a == "remote.origin.pushurl"))
                    .unwrap();
                let url_idx = calls
                    .iter()
                    .position(|c| c.args.iter().any(|a| a == "remote.origin.url"))
                    .unwrap();
                assert!(fetch_idx > pushurl_idx);
                assert!(fetch_idx > url_idx);
            }
        }
    }

    #[tokio::test]
    async fn failure_errors_never_contain_process_output_or_credentials() {
        for throw_on_push in [false, true] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo with spaces");
            let output = tmp.path().join("output");
            fs::create_dir_all(&output).await.unwrap();

            let mut runner_inner = FakeGitRunner::new(repo.clone());
            runner_inner.fail_push = true;
            runner_inner.throw_on_push = throw_on_push;
            let runner = Arc::new(runner_inner);

            let publisher =
                DataRepoPublisher::with_runner_and_env(make_config(&repo), runner, clean_env());
            let err = publisher
                .publish(&authenticated_url(), &output, &[], CancellationToken::new())
                .await
                .unwrap_err();

            let msg = err.to_string();
            assert_safe(&msg);
            assert!(!msg.contains("PRIVATE_STDOUT"));
            assert!(!msg.contains("PRIVATE_STDERR"));
        }
    }

    #[tokio::test]
    async fn non_http_remotes_keep_their_transport_and_username() {
        for remote in [
            "ssh://git@host.example:2222/team/data.git",
            "git@host.example:team/data.git",
            "git://host.example/team/data.git",
            "file:///C:/git%20repos/data.git",
            r"G:\git repos\data.git",
        ] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo with spaces");
            let output = tmp.path().join("output");
            fs::create_dir_all(&output).await.unwrap();

            let runner = Arc::new(FakeGitRunner::new(repo.clone()));
            let publisher = DataRepoPublisher::with_runner_and_env(
                make_config(&repo),
                runner.clone(),
                clean_env(),
            );
            publisher
                .publish(remote, &output, &[], CancellationToken::new())
                .await
                .unwrap();

            let calls = runner.calls.lock().clone();
            let clone_call = calls.iter().find(|c| c.args[0] == "clone").unwrap();
            assert_eq!(clone_call.args[clone_call.args.len() - 2], remote);
            assert!(clone_call.config.is_empty());
            let push_call = calls.iter().find(|c| c.args[0] == "push").unwrap();
            assert!(push_call.config.is_empty());
        }
    }

    #[tokio::test]
    async fn http_username_without_password_is_kept_in_authentication_instead_of_url() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo with spaces");
        let output = tmp.path().join("output");
        fs::create_dir_all(&output).await.unwrap();

        let runner = Arc::new(FakeGitRunner::new(repo.clone()));
        let publisher =
            DataRepoPublisher::with_runner_and_env(make_config(&repo), runner.clone(), clean_env());
        publisher
            .publish(
                "https://deploy%20bot@example.test/data.git",
                &output,
                &[],
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let calls = runner.calls.lock().clone();
        let clone_call = calls.iter().find(|c| c.args[0] == "clone").unwrap();
        assert_eq!(
            clone_call.args[clone_call.args.len() - 2],
            "https://example.test/data.git"
        );
        let expected = format!(
            "Authorization: Basic {}",
            base64::engine::general_purpose::STANDARD.encode(b"deploy bot:")
        );
        let last_extra = clone_call
            .config
            .iter()
            .rev()
            .find(|(k, _)| k.ends_with(".extraHeader"))
            .unwrap();
        assert_eq!(last_extra.1, expected);
    }

    #[tokio::test]
    async fn unsupported_credential_urls_fail_without_reflecting_input_or_starting_git() {
        for remote in [
            "https://user:PRIVATE@",
            "https://user:PRIVATE@example.test/data.git?token=PRIVATE",
            "https://user:PRIVATE@example.test/data.git#PRIVATE",
            "ftp://user:PRIVATE@example.test/data.git",
            " https://user:PRIVATE@",
            "\thttp://user:PRIVATE@[bad",
            " https://user:PRIVATE@example.test/data.git",
            "ssh://user:PRIVATE@[bad/data.git",
        ] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo with spaces");
            let output = tmp.path().join("output");
            fs::create_dir_all(&output).await.unwrap();

            let runner = Arc::new(FakeGitRunner::new(repo.clone()));
            let publisher = DataRepoPublisher::with_runner_and_env(
                make_config(&repo),
                runner.clone(),
                clean_env(),
            );
            let err = publisher
                .publish(remote, &output, &[], CancellationToken::new())
                .await
                .unwrap_err();

            assert!(!err.to_string().contains("PRIVATE"));
            assert!(runner.calls.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn authentication_preserves_inherited_git_settings_and_overrides_both_config_channels() {
        for existing in [false, true] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo with spaces");
            let output = tmp.path().join("output");
            fs::create_dir_all(&output).await.unwrap();

            let runner = Arc::new(FakeGitRunner::new(repo.clone()));
            if existing {
                runner.seed_authenticated_clone().await;
            }

            let origin = "https://example.test:8443/";
            let url = format!("{origin}team/data.git");
            let ca = "C:/CI certificates/company's CA.pem";
            let proxy = "http://proxy.example.test:8080";
            let repo_str = repo.to_string_lossy().to_string();

            let inherited = [
                (format!("http.{origin}.sslCAInfo"), ca.to_string()),
                ("safe.directory".to_string(), repo_str.clone()),
                (format!("http.{origin}.extraHeader"), "COUNT_AUTH".into()),
                (format!("http.{url}.extraHeader"), "COUNT_PATH_AUTH".into()),
                (format!("http.{origin}.followRedirects"), "true".into()),
                (format!("http.{url}.followRedirects"), "true".into()),
                ("credential.helper".to_string(), "COUNT_HELPER".into()),
                ("credential.interactive".to_string(), "true".into()),
            ];

            let parameters = format!(
                "'http.{origin}.proxy={proxy}' \
                 'http.{origin}.extraHeader=PARAMETER_AUTH' \
                 'http.{url}.extraHeader=PARAMETER_PATH_AUTH' \
                 'http.{origin}.followRedirects=true' \
                 'http.{url}.followRedirects=true' \
                 'credential.helper=PARAMETER_HELPER' \
                 'credential.interactive=true'"
            );

            let mut env = clean_env();
            env.insert("GIT_CONFIG_COUNT".into(), inherited.len().to_string());
            env.insert("GIT_CONFIG_PARAMETERS".into(), parameters.clone());
            env.insert("DATA_REPO_URL".into(), authenticated_url());
            env.insert("GIT_TRACE".into(), "1".into());
            env.insert("GIT_TRACE_CURL".into(), "1".into());
            env.insert("GIT_CURL_VERBOSE".into(), "1".into());
            for (i, (k, v)) in inherited.iter().enumerate() {
                env.insert(format!("GIT_CONFIG_KEY_{i}"), k.clone());
                env.insert(format!("GIT_CONFIG_VALUE_{i}"), v.clone());
            }

            let publisher =
                DataRepoPublisher::with_runner_and_env(make_config(&repo), runner.clone(), env);
            publisher
                .publish(&authenticated_url(), &output, &[], CancellationToken::new())
                .await
                .unwrap();

            let network_calls = runner.network_calls.lock().clone();
            assert_eq!(network_calls.len(), 2);
            for start in &network_calls {
                let params =
                    get_env_ignore_ascii_case(&start.env, "GIT_CONFIG_PARAMETERS").unwrap();
                assert!(params.starts_with(&format!("{parameters} ")));
                for (i, (k, v)) in inherited.iter().enumerate() {
                    assert_eq!(
                        get_env_ignore_ascii_case(&start.env, &format!("GIT_CONFIG_KEY_{i}")),
                        Some(k.as_str())
                    );
                    assert_eq!(
                        get_env_ignore_ascii_case(&start.env, &format!("GIT_CONFIG_VALUE_{i}")),
                        Some(v.as_str())
                    );
                }

                assert_eq!(
                    query_git_config(start, &["--get-urlmatch", "http.sslCAInfo", &url]).await,
                    ca
                );
                assert_eq!(
                    query_git_config(start, &["--get-urlmatch", "http.proxy", &url]).await,
                    proxy
                );
                assert_eq!(
                    query_git_config(start, &["--get", "safe.directory"]).await,
                    repo_str
                );
                assert_eq!(
                    query_git_config(start, &["--get-urlmatch", "http.extraHeader", &url]).await,
                    format!("Authorization: Basic {}", basic_token())
                );
                assert_eq!(
                    query_git_config(start, &["--get-urlmatch", "http.followRedirects", &url])
                        .await,
                    "false"
                );
                assert_eq!(
                    query_git_config(start, &["--get", "credential.helper"]).await,
                    ""
                );
                assert_eq!(
                    query_git_config(start, &["--get", "credential.interactive"]).await,
                    "false"
                );
                assert_eq!(
                    get_env_ignore_ascii_case(&start.env, "GIT_TERMINAL_PROMPT"),
                    Some("0")
                );
                for key in start.env.keys() {
                    assert!(!starts_with_ignore_ascii_case(key, "GIT_TRACE"));
                    assert!(!key.eq_ignore_ascii_case("GIT_CURL_VERBOSE"));
                    assert!(!key.eq_ignore_ascii_case("DATA_REPO_URL"));
                }
                for arg in &start.args {
                    assert_safe(arg);
                }
            }

            let persisted = fs::read_to_string(repo.join(".git").join("config"))
                .await
                .unwrap();
            assert_safe(&persisted);
            assert!(!persisted.contains("AUTH"));
            assert!(!persisted.contains(ca));
            assert!(!persisted.contains(proxy));
        }
    }

    #[tokio::test]
    async fn invalid_inherited_config_count_fails_before_starting_git_with_fixed_error() {
        for count in [
            "-1",
            "2147483647",
            "9999999999999999999999999",
            "PRIVATE_INVALID_COUNT",
        ] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo with spaces");
            let output = tmp.path().join("output");
            fs::create_dir_all(&output).await.unwrap();

            let mut env = clean_env();
            env.insert("GIT_CONFIG_COUNT".into(), count.into());

            let runner = Arc::new(FakeGitRunner::new(repo.clone()));
            let publisher =
                DataRepoPublisher::with_runner_and_env(make_config(&repo), runner.clone(), env);
            let err = publisher
                .publish(&authenticated_url(), &output, &[], CancellationToken::new())
                .await
                .unwrap_err();

            assert_eq!(err.to_string(), "Could not execute git clone.");
            assert!(runner.calls.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn rejects_remote_helpers_and_option_injection_and_cleans_stale_region_pngs() {
        for dangerous in [
            "ext::sh -c touch%20/tmp/pwn",
            "fd::1",
            "--upload-pack=evil",
            "gopher://example.test/repo.git",
            "",
        ] {
            assert!(
                GitRemote::create(dangerous).is_err(),
                "must reject {dangerous}"
            );
        }

        let tmp = TempDir::new().unwrap();
        let out_dir = tmp.path().join("out");
        let snap_dir = tmp.path().join("snapshots");
        fs::create_dir_all(out_dir.join("kyiv")).await.unwrap();
        fs::write(out_dir.join("kyiv/all_groups_today.png"), b"fresh")
            .await
            .unwrap();

        // Pre-existing stale tomorrow PNG in succeeded `kyiv`, plus untouched failed `lviv`.
        fs::create_dir_all(snap_dir.join("kyiv")).await.unwrap();
        fs::write(snap_dir.join("kyiv/all_groups_tomorrow.png"), b"stale")
            .await
            .unwrap();
        fs::create_dir_all(snap_dir.join("lviv")).await.unwrap();
        fs::write(snap_dir.join("lviv/all_groups_today.png"), b"keep")
            .await
            .unwrap();

        copy_output_to_repo(&out_dir, &snap_dir).await.unwrap();
        assert!(snap_dir.join("kyiv/all_groups_today.png").exists());
        assert!(!snap_dir.join("kyiv/all_groups_tomorrow.png").exists());
        assert!(snap_dir.join("lviv/all_groups_today.png").exists());

        // Meta JSON redacts internal proxy URLs / tokens from public fetch_error.
        let meta_dir = tmp.path().join("meta-repo");
        fs::create_dir_all(&meta_dir).await.unwrap();
        write_meta_json(
            &meta_dir,
            &[RegionScheduleSnapshot {
                region_id: "kyiv".into(),
                schedule_json: None,
                fetch_error: Some(
                    "proxy connect error http://127.0.0.1:18890 Bearer dtek_service_secret".into(),
                ),
                render_requests: Vec::new(),
            }],
        )
        .await
        .unwrap();
        let meta_raw = fs::read_to_string(meta_dir.join("meta.json"))
            .await
            .unwrap();
        assert!(!meta_raw.contains("18890"));
        assert!(!meta_raw.contains("dtek_service_secret"));
        assert!(meta_raw.contains("Failed to fetch regional schedule."));
    }
}
