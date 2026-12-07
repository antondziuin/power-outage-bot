use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// Specification for executing a Git (or fixture) subprocess with an explicit environment.
#[derive(Clone)]
pub struct GitCommandSpec {
    pub program: String,
    pub working_dir: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl std::fmt::Debug for GitCommandSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitCommandSpec")
            .field("program", &self.program)
            .field("working_dir", &self.working_dir)
            .field("args", &self.args)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[derive(Debug, Error)]
pub enum GitRunError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("failed to start or wait on subprocess")]
    ExecutionFailed,
}

#[async_trait]
pub trait GitProcessRunner: Send + Sync {
    async fn run(
        &self,
        spec: &GitCommandSpec,
        cancel: CancellationToken,
    ) -> Result<i32, GitRunError>;
}

/// Default wall-clock timeout per `git` subprocess invocation (5 minutes) so hung network
/// sockets or credential helpers cannot stall scheduled snapshot jobs indefinitely.
pub const DEFAULT_GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// Real subprocess runner that discards stdout/stderr at the OS null device (zero pipes,
/// zero retained output) and kills the entire child process tree on cancellation or timeout.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemGitProcessRunner;

/// Configurable-timeout subprocess runner used by [`SystemGitProcessRunner`] and timeout tests.
#[derive(Debug, Clone, Copy)]
pub struct TimedGitProcessRunner {
    pub timeout: Duration,
}

#[async_trait]
impl GitProcessRunner for SystemGitProcessRunner {
    async fn run(
        &self,
        spec: &GitCommandSpec,
        cancel: CancellationToken,
    ) -> Result<i32, GitRunError> {
        TimedGitProcessRunner {
            timeout: DEFAULT_GIT_COMMAND_TIMEOUT,
        }
        .run(spec, cancel)
        .await
    }
}

#[async_trait]
impl GitProcessRunner for TimedGitProcessRunner {
    async fn run(
        &self,
        spec: &GitCommandSpec,
        cancel: CancellationToken,
    ) -> Result<i32, GitRunError> {
        if cancel.is_cancelled() {
            return Err(GitRunError::Cancelled);
        }

        let mut cmd = Command::new(&spec.program);
        cmd.current_dir(&spec.working_dir)
            .args(&spec.args)
            .env_clear()
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        configure_platform_command(&mut cmd);

        let mut child = cmd.spawn().map_err(|_| GitRunError::ExecutionFailed)?;

        let wait_result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                kill_process_tree(&mut child).await;
                let _ = timeout(Duration::from_secs(5), child.wait()).await;
                return Err(GitRunError::Cancelled);
            }
            timed = timeout(self.timeout, child.wait()) => match timed {
                Ok(status) => status,
                Err(_) => {
                    kill_process_tree(&mut child).await;
                    let _ = timeout(Duration::from_secs(5), child.wait()).await;
                    return Err(GitRunError::ExecutionFailed);
                }
            },
        };

        let status = wait_result.map_err(|_| GitRunError::ExecutionFailed)?;
        if cancel.is_cancelled() {
            kill_process_tree(&mut child).await;
            return Err(GitRunError::Cancelled);
        }

        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(windows)]
fn configure_platform_command(cmd: &mut Command) {
    // CREATE_NO_WINDOW (0x08000000) prevents flashing console windows on Windows.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(unix)]
fn configure_platform_command(cmd: &mut Command) {
    // SAFETY: `libc::setpgid(0, 0)` is POSIX async-signal-safe and takes no pointers or
    // Rust memory; placing the child into its own process group ensures cancellation can
    // terminate `git` and any spawned helpers (e.g. `git-remote-https`) together.
    #[expect(
        unsafe_code,
        reason = "POSIX pre_exec setpgid required for process-tree kill"
    )]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(any(windows, unix)))]
fn configure_platform_command(_cmd: &mut Command) {}

#[cfg(windows)]
async fn kill_process_tree(child: &mut Child) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if let Some(pid) = child.id() {
        let mut kill_cmd = Command::new("taskkill");
        kill_cmd
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = timeout(Duration::from_secs(5), kill_cmd.status()).await;
    }
    let _ = child.kill().await;
}

#[cfg(unix)]
async fn kill_process_tree(child: &mut Child) {
    if let Some(pid) = child.id() {
        if let Ok(pgid) = i32::try_from(pid) {
            if pgid > 0 {
                // SAFETY: sending SIGKILL to negative pgid targets the dedicated process group
                // created in `configure_platform_command`; `pgid > 0` guarantees we never signal
                // PID 0 or -1.
                #[expect(
                    unsafe_code,
                    reason = "POSIX kill(-pgid, SIGKILL) required for process-tree kill"
                )]
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
    let _ = child.start_kill();
}

#[cfg(not(any(windows, unix)))]
async fn kill_process_tree(child: &mut Child) {
    let _ = child.kill().await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use base64::Engine;
    use tempfile::TempDir;

    fn shell_fixture_spec(
        dir: &std::path::Path,
        windows_script: &str,
        unix_script: &str,
    ) -> GitCommandSpec {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        #[cfg(windows)]
        {
            let _ = unix_script;
            let utf16_bytes: Vec<u8> = windows_script
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            let encoded = base64::engine::general_purpose::STANDARD.encode(utf16_bytes);
            GitCommandSpec {
                program: "powershell.exe".to_string(),
                working_dir: dir.to_path_buf(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-EncodedCommand".to_string(),
                    encoded,
                ],
                env,
            }
        }
        #[cfg(not(windows))]
        {
            let _ = windows_script;
            GitCommandSpec {
                program: "/bin/sh".to_string(),
                working_dir: dir.to_path_buf(),
                args: vec!["-c".to_string(), unix_script.to_string()],
                env,
            }
        }
    }

    fn is_pid_running(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let output = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
                .output();
            match output {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    stdout.contains(&format!("\"{pid}\""))
                }
                Err(_) => false,
            }
        }
        #[cfg(unix)]
        {
            if let Ok(p) = i32::try_from(pid) {
                // SAFETY: signal 0 checks process existence without delivering a signal.
                #[expect(
                    unsafe_code,
                    reason = "POSIX kill(pid, 0) checks child process liveness in tests"
                )]
                unsafe {
                    libc::kill(p, 0) == 0
                }
            } else {
                false
            }
        }
    }

    #[tokio::test]
    async fn canceling_the_process_runner_stops_the_whole_child_process_tree() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("child.pid");

        let windows_script = "$child = Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 120' -PassThru -WindowStyle Hidden; [System.IO.File]::WriteAllText($env:DTEK_GIT_TEST_CHILD_PID, $child.Id.ToString()); Start-Sleep -Seconds 120";
        let unix_script = r#"sleep 120 & child=$!; printf '%s' "$child" > "$DTEK_GIT_TEST_CHILD_PID"; wait "$child""#;

        let mut spec = shell_fixture_spec(dir.path(), windows_script, unix_script);
        spec.env.insert(
            "DTEK_GIT_TEST_CHILD_PID".to_string(),
            marker.to_string_lossy().to_string(),
        );

        let cancel = CancellationToken::new();
        let runner = SystemGitProcessRunner;
        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(async move { runner.run(&spec, cancel_clone).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while !marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "fixture did not write child PID in time"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let child_pid: u32 = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        cancel.cancel();

        let outcome = timeout(Duration::from_secs(10), handle)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, Err(GitRunError::Cancelled)));

        let kill_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while is_pid_running(child_pid) {
            if tokio::time::Instant::now() >= kill_deadline {
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/F", "/T", "/PID", &child_pid.to_string()])
                        .status();
                }
                panic!("Cancellation must terminate the fixture child process (pid {child_pid}).");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn timed_out_subprocess_is_killed_and_returns_execution_failed() {
        let dir = TempDir::new().unwrap();
        let spec = shell_fixture_spec(
            dir.path(),
            "Start-Sleep -Seconds 60",
            "sleep 60",
        );
        let runner = TimedGitProcessRunner {
            timeout: Duration::from_millis(200),
        };
        let res = runner.run(&spec, CancellationToken::new()).await;
        assert!(matches!(res, Err(GitRunError::ExecutionFailed)));
    }
}
