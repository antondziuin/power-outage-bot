//! Bounded, secret-redacting shared problem log sink (`SharedProblemsFileSink`).
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/SharedProblemsFileSink.cs`:
//! - Only emits `WARN` (`WARNING`) and `ERROR` (`ERROR`) events.
//! - Redacts configured known secrets (raw, URL-encoded, JSON-escaped) plus 10 credential regexes
//!   BEFORE applying the 64 KiB UTF-8-safe truncation cap (`\n    [event truncated]\n`).
//! - Rotates at 10 MiB keeping up to 5 backups (`.1` .. `.5`) under a permanent sibling `.lock` file.
//! - Uses a dedicated background OS writer thread with a bounded channel so `tracing::Layer::on_event`
//!   NEVER blocks a Tokio async worker thread.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use fs4::fs_std::FileExt;
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use regex::{Captures, Regex};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

/// Default maximum size of the active problems log file before rotation (10 MiB).
pub const MAXIMUM_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Default number of rotated backups (`.1` through `.5`).
pub const BACKUP_COUNT: usize = 5;

/// Default maximum formatted event byte size (64 KiB).
pub const MAXIMUM_EVENT_BYTES: usize = 64 * 1024;

/// Source context excluded from the shared sink to prevent recursive logging of its own diagnostics.
pub const DIAGNOSTIC_SOURCE: &str = "SharedProblemsFileDiagnostic";

const LOCK_TIMEOUT_MS: u64 = 100;
const TRUNCATION_MARKER: &str = "\n    [event truncated]\n";
const CHANNEL_CAPACITY: usize = 512;

/// Secret redaction patterns matching `SharedProblemsFileSink.cs:24-38`.
const SECRET_PATTERN_STRINGS: &[&str] = &[
    r"(?i)(?P<prefix>\b(?:https?|wss?)://)[^\s/@]+:[^\s/@]+(?P<suffix>@)",
    r"(?i)(?P<prefix>/bot)[^/\s?#]+",
    r"(?i)\b\d{5,20}:[A-Za-z0-9_-]{16,}",
    r"(?i)\bv1(?:\.|%2e|\\u002e)[A-Za-z0-9_-]+(?:\.|%2e|\\u002e)[A-Za-z0-9_-]+",
    r"(?i)\bsk-[A-Za-z0-9_-]{12,}",
    r"(?i)\b(?:dtek_service_|power_mcp_)[A-Za-z0-9_-]+",
    r"(?i)\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
    r#"(?i)(?P<prefix>\b(?:Bearer|Basic)\s+)[^\s,;"'<>]+"#,
    r#"(?i)(?P<prefix>\b(?:api[-_]?key|service[-_]?token|bot[-_]?token|access[-_]?token|refresh[-_]?token|token|password|passwd|pwd|secret|client[-_]?secret|signature|init[-_]?data|authorization|launch)\\+["']\s*[:=]\s*\\+["'])[^\r\n]*"#,
    r#"(?i)(?P<prefix>\b(?:authorization|proxy-authorization|x[-_]api[-_]key|x[-_]telegram[-_](?:init[-_]data|launch)|x[-_]power[-_](?:context|signature)|api[-_]?key|service[-_]?token|bot[-_]?token|access[-_]?token|refresh[-_]?token|token|password|passwd|pwd|secret|client[-_]?secret|signature|init[-_]?data|tgWebAppData|launch|hash)["']?\s*(?:=|:|%3d)\s*)(?:"(?:\\.|[^"\\\r\n])*"|'(?:\\.|[^'\\\r\n])*'|[^\s,;&}\]\r\n]+)"#,
];

fn secret_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS
        .get_or_init(|| {
            SECRET_PATTERN_STRINGS
                .iter()
                .filter_map(|pat| Regex::new(pat).ok())
                .collect()
        })
        .as_slice()
}

/// Severity level mapped to `[WARNING]`, `[ERROR]`, or `[CRITICAL]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemLevel {
    Warning,
    Error,
    Critical,
}

impl ProblemLevel {
    fn as_tag(self) -> &'static str {
        match self {
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
            Self::Critical => "CRITICAL",
        }
    }
}

/// Configuration for `SharedProblemsFileSink`.
#[derive(Clone)]
pub struct SharedProblemsConfig {
    pub path: PathBuf,
    pub maximum_file_bytes: u64,
    pub backup_count: usize,
    pub maximum_event_bytes: usize,
    pub lock_timeout_ms: u64,
    pub known_secrets: Vec<String>,
}

impl fmt::Debug for SharedProblemsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedProblemsConfig")
            .field("path", &self.path)
            .field("maximum_file_bytes", &self.maximum_file_bytes)
            .field("backup_count", &self.backup_count)
            .field("maximum_event_bytes", &self.maximum_event_bytes)
            .field("lock_timeout_ms", &self.lock_timeout_ms)
            .field("known_secrets_count", &self.known_secrets.len())
            .finish()
    }
}

impl SharedProblemsConfig {
    /// Creates production-default configuration (10 MiB, 5 backups, 64 KiB event cap).
    #[must_use]
    pub fn new(path: PathBuf, known_secrets: Vec<String>) -> Self {
        Self {
            path,
            maximum_file_bytes: MAXIMUM_FILE_BYTES,
            backup_count: BACKUP_COUNT,
            maximum_event_bytes: MAXIMUM_EVENT_BYTES,
            lock_timeout_ms: LOCK_TIMEOUT_MS,
            known_secrets,
        }
    }
}

/// Expands configured secrets into `[raw, percent_encoded, json_escaped]` sorted descending by length.
#[must_use]
pub fn expand_known_secrets(secrets: &[String]) -> Vec<String> {
    let mut expanded: Vec<String> = Vec::new();
    for secret in secrets {
        if secret.len() < 4 {
            continue;
        }
        expanded.push(secret.clone());
        let encoded = utf8_percent_encode(secret, NON_ALPHANUMERIC).to_string();
        if encoded != *secret {
            expanded.push(encoded);
        }
        if let Ok(json_str) = serde_json::to_string(secret) {
            if json_str.len() >= 2 {
                let inner = &json_str[1..json_str.len() - 1];
                if inner != secret {
                    expanded.push(inner.to_string());
                }
            }
        }
    }
    expanded.sort();
    expanded.dedup();
    expanded.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    expanded
}

/// Formats, redacts, indents multiline continuations, and UTF-8-safely truncates a problem event.
#[must_use]
pub fn format_problem_event(
    timestamp_utc: DateTime<Utc>,
    level: ProblemLevel,
    module: &str,
    message: &str,
    maximum_event_bytes: usize,
    expanded_secrets: &[String],
) -> Vec<u8> {
    let clean_module = module.replace(['\r', '\n'], " ");
    let ts = timestamp_utc.format("%Y-%m-%dT%H:%M:%S%.3fZ");
    let mut text = format!("{ts} [BOT] [{}] {clean_module}: {message}", level.as_tag());

    // Redact known secrets and regex patterns BEFORE truncation so credentials crossing
    // the byte boundary are still fully masked.
    for secret in expanded_secrets {
        if !secret.is_empty() {
            text = text.replace(secret.as_str(), "***");
        }
    }
    for pattern in secret_patterns() {
        let replaced = pattern.replace_all(&text, |caps: &Captures<'_>| {
            let prefix = caps.name("prefix").map_or("", |m| m.as_str());
            let suffix = caps.name("suffix").map_or("", |m| m.as_str());
            format!("{prefix}***{suffix}")
        });
        if let std::borrow::Cow::Owned(owned) = replaced {
            text = owned;
        }
    }

    let normalized = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\n    ");
    let mut formatted = normalized.trim_end().to_string();
    formatted.push('\n');

    let bytes = formatted.as_bytes();
    if bytes.len() <= maximum_event_bytes {
        return bytes.to_vec();
    }

    let marker = TRUNCATION_MARKER.as_bytes();
    if maximum_event_bytes <= marker.len() {
        return marker.get(..maximum_event_bytes).unwrap_or(marker).to_vec();
    }

    let max_prefix = maximum_event_bytes - marker.len();
    let mut cut = max_prefix;
    while cut > 0 && !formatted.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = Vec::with_capacity(cut + marker.len());
    if let Some(prefix) = bytes.get(..cut) {
        out.extend_from_slice(prefix);
    }
    out.extend_from_slice(marker);
    out
}

/// Core file writer handling rotation, lockfile coordination, and rate-limited diagnostics.
pub struct SharedProblemsWriter {
    path: PathBuf,
    maximum_file_bytes: u64,
    backup_count: usize,
    maximum_event_bytes: usize,
    lock_timeout_ms: u64,
    expanded_secrets: Vec<String>,
    gate: Mutex<()>,
    started_at: Instant,
    last_diagnostic_ms: AtomicU64,
}

impl SharedProblemsWriter {
    /// Creates a new validated writer.
    pub fn new(config: SharedProblemsConfig) -> Result<Self, std::io::Error> {
        if config.path.as_os_str().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "shared problems path cannot be empty",
            ));
        }
        if config.maximum_file_bytes < 128
            || config.backup_count < 1
            || config.maximum_event_bytes < 128
            || config.lock_timeout_ms == 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid shared problems sink limits",
            ));
        }
        let max_event = (config.maximum_event_bytes as u64).min(config.maximum_file_bytes) as usize;
        Ok(Self {
            path: config.path,
            maximum_file_bytes: config.maximum_file_bytes,
            backup_count: config.backup_count,
            maximum_event_bytes: max_event,
            lock_timeout_ms: config.lock_timeout_ms,
            expanded_secrets: expand_known_secrets(&config.known_secrets),
            gate: Mutex::new(()),
            started_at: Instant::now(),
            last_diagnostic_ms: AtomicU64::new(0),
        })
    }

    /// Formats a problem event using this writer's secret redaction table and size cap.
    #[must_use]
    pub fn format_event(
        &self,
        timestamp_utc: DateTime<Utc>,
        level: ProblemLevel,
        module: &str,
        message: &str,
    ) -> Vec<u8> {
        format_problem_event(
            timestamp_utc,
            level,
            module,
            message,
            self.maximum_event_bytes,
            &self.expanded_secrets,
        )
    }

    /// Appends already-formatted bytes with rotation and sibling `.lock` coordination.
    pub fn write_formatted_bytes(&self, bytes: &[u8]) -> Result<(), std::io::Error> {
        let Some(_local_guard) = self
            .gate
            .try_lock_for(Duration::from_millis(self.lock_timeout_ms))
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "Shared problem log local writer is busy.",
            ));
        };

        let full_path = if self.path.is_absolute() {
            self.path.clone()
        } else {
            std::env::current_dir()?.join(&self.path)
        };
        if let Some(parent) = full_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        // Permanent sibling lockfile — never removed or replaced so cooperating runtimes lock
        // the same file object.
        let mut lock_os = full_path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;

        let _file_lock =
            acquire_file_lock(&lock_file, Duration::from_millis(self.lock_timeout_ms))?;

        let current_len = fs::metadata(&full_path).map(|m| m.len()).unwrap_or(0);
        if current_len > 0
            && (current_len > self.maximum_file_bytes
                || (bytes.len() as u64) > self.maximum_file_bytes.saturating_sub(current_len))
        {
            self.rotate(&full_path)?;
        }

        let mut output = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&full_path)?;
        output.write_all(bytes)?;
        output.flush()?;
        Ok(())
    }

    /// Formats and writes one problem event synchronously (for tests or background worker thread).
    pub fn write_event_sync(
        &self,
        timestamp_utc: DateTime<Utc>,
        level: ProblemLevel,
        module: &str,
        message: &str,
    ) -> Result<(), std::io::Error> {
        let bytes = self.format_event(timestamp_utc, level, module, message);
        self.write_formatted_bytes(&bytes)
    }

    /// Reports an internal sink failure at most once per 60 seconds without leaking paths or secrets.
    pub fn report_failure_throttled(&self, err: &std::io::Error) {
        let elapsed_ms = self
            .started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let now_ms = elapsed_ms.max(1);
        let prev = self.last_diagnostic_ms.load(Ordering::Relaxed);
        if prev != 0 && now_ms.saturating_sub(prev) < 60_000 {
            return;
        }
        if self
            .last_diagnostic_ms
            .compare_exchange(prev, now_ms, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            let _ = writeln!(
                std::io::stderr(),
                "Shared BOT problem log could not write ({:?}); primary logging remains active.",
                err.kind()
            );
        }
    }

    fn rotate(&self, path: &Path) -> Result<(), std::io::Error> {
        let oldest = numbered_backup_path(path, self.backup_count);
        if oldest.exists() {
            let _ = fs::remove_file(&oldest);
        }
        for index in (1..self.backup_count).rev() {
            let src = numbered_backup_path(path, index);
            if src.exists() {
                let dst = numbered_backup_path(path, index + 1);
                let _ = fs::rename(src, dst);
            }
        }
        if path.exists() {
            let first = numbered_backup_path(path, 1);
            fs::rename(path, first)?;
        }
        Ok(())
    }
}

fn numbered_backup_path(base: &Path, index: usize) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(format!(".{index}"));
    PathBuf::from(os)
}

struct FileLockGuard<'a> {
    file: &'a File,
    locked: bool,
}

impl Drop for FileLockGuard<'_> {
    fn drop(&mut self) {
        if self.locked {
            let _ = unlock_file_compat(self.file);
        }
    }
}

fn acquire_file_lock<'a>(
    file: &'a File,
    timeout: Duration,
) -> Result<FileLockGuard<'a>, std::io::Error> {
    let deadline = Instant::now() + timeout;
    loop {
        match try_lock_file_compat(file) {
            Ok(true) => {
                return Ok(FileLockGuard { file, locked: true });
            }
            Ok(false) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "Timed out waiting for shared problem log lock.",
                    ));
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Acquires a non-blocking cross-process OS exclusive lock on `<path>.lock` via `fs4`.
fn try_lock_file_compat(file: &File) -> Result<bool, std::io::Error> {
    match file.try_lock_exclusive() {
        Ok(acquired) => Ok(acquired),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        Err(err) => Err(err),
    }
}

fn unlock_file_compat(file: &File) -> Result<(), std::io::Error> {
    FileExt::unlock(file)
}

enum SinkCommand {
    Event(Vec<u8>),
    FlushAndStop(mpsc::SyncSender<()>),
}

/// Drop guard that flushes queued problem events to disk before process exit.
pub struct SharedProblemsGuard {
    tx: mpsc::SyncSender<SinkCommand>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for SharedProblemsGuard {
    fn drop(&mut self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.try_send(SinkCommand::FlushAndStop(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        } else {
            // Channel is full or disconnected: signal the worker thread to drain up to its
            // bounded flush deadline without blocking Drop on a full channel.
            self.stop.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Non-blocking `tracing_subscriber::Layer` forwarding `WARN`/`ERROR` events to a dedicated OS thread.
pub struct SharedProblemsLayer {
    writer: Arc<SharedProblemsWriter>,
    tx: mpsc::SyncSender<SinkCommand>,
}

impl SharedProblemsLayer {
    /// Spawns the dedicated background problem-log writer thread and returns both the tracing
    /// layer and a [`SharedProblemsGuard`] that flushes queued events on drop.
    pub fn spawn_with_guard(
        config: SharedProblemsConfig,
    ) -> Result<(Self, SharedProblemsGuard), std::io::Error> {
        let writer = Arc::new(SharedProblemsWriter::new(config)?);
        let worker_writer = Arc::clone(&writer);
        let (tx, rx) = mpsc::sync_channel::<SinkCommand>(CHANNEL_CAPACITY);
        let guard_tx = tx.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);

        std::thread::Builder::new()
            .name("dtek-problems-sink".to_string())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        SinkCommand::Event(bytes) => {
                            if let Err(err) = worker_writer.write_formatted_bytes(&bytes) {
                                worker_writer.report_failure_throttled(&err);
                            }
                            if worker_stop.load(std::sync::atomic::Ordering::Acquire) {
                                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                                while std::time::Instant::now() < deadline {
                                    match rx.try_recv() {
                                        Ok(SinkCommand::Event(more)) => {
                                            if let Err(err) =
                                                worker_writer.write_formatted_bytes(&more)
                                            {
                                                worker_writer.report_failure_throttled(&err);
                                            }
                                        }
                                        Ok(SinkCommand::FlushAndStop(ack_tx)) => {
                                            let _ = ack_tx.send(());
                                            break;
                                        }
                                        Err(_) => break,
                                    }
                                }
                                break;
                            }
                        }
                        SinkCommand::FlushAndStop(ack_tx) => {
                            let deadline = std::time::Instant::now() + Duration::from_secs(2);
                            while std::time::Instant::now() < deadline {
                                let Ok(SinkCommand::Event(bytes)) = rx.try_recv() else {
                                    break;
                                };
                                if let Err(err) = worker_writer.write_formatted_bytes(&bytes) {
                                    worker_writer.report_failure_throttled(&err);
                                }
                            }
                            let _ = ack_tx.send(());
                            break;
                        }
                    }
                }
            })?;

        Ok((
            Self { writer, tx },
            SharedProblemsGuard { tx: guard_tx, stop },
        ))
    }

    /// Spawns the dedicated background problem-log writer thread and returns the tracing layer.
    pub fn spawn(config: SharedProblemsConfig) -> Result<Self, std::io::Error> {
        let (layer, guard) = Self::spawn_with_guard(config)?;
        // Detach flush guard when caller does not retain lifecycle ownership.
        std::mem::forget(guard);
        Ok(layer)
    }
}

struct MessageVisitor {
    message: String,
    extra: Vec<(String, String)>,
}

impl MessageVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            extra: Vec::new(),
        }
    }

    fn finish(self) -> String {
        if self.extra.is_empty() {
            return self.message;
        }
        let kv = self
            .extra
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        if self.message.is_empty() {
            kv
        } else {
            format!("{} ({kv})", self.message)
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.message = rendered;
        } else {
            self.extra.push((field.name().to_string(), rendered));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.extra
                .push((field.name().to_string(), value.to_string()));
        }
    }
}

impl<S: Subscriber> Layer<S> for SharedProblemsLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let level = match *meta.level() {
            Level::WARN => ProblemLevel::Warning,
            Level::ERROR => ProblemLevel::Error,
            _ => return,
        };
        let target = meta.target();
        if target == DIAGNOSTIC_SOURCE {
            return;
        }

        let mut visitor = MessageVisitor::new();
        event.record(&mut visitor);
        let msg = visitor.finish();
        let bytes = self.writer.format_event(Utc::now(), level, target, &msg);

        // Non-blocking send: never stall a Tokio worker thread on log I/O.
        let _ = self.tx.try_send(SinkCommand::Event(bytes));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn all_ten_redaction_patterns_compile_and_redact_credentials() {
        assert_eq!(secret_patterns().len(), SECRET_PATTERN_STRINGS.len());

        let known = expand_known_secrets(&[
            "12345678:AABBCCDD_secret_token_999".into(),
            "dtek_service_live_abc123".into(),
        ]);
        let raw = "https://user:pass@example.com/bot987654:SecretBotToken123456789 \
                   Bearer tok_xyz sk-proj123456789012 power_mcp_secret99 \
                   eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig123 \
                   v1.payload_abc.sig_def authorization=mysecret123 \
                   dtek_service_live_abc123";
        let bytes = format_problem_event(
            Utc::now(),
            ProblemLevel::Error,
            "DTEK.Test",
            raw,
            MAXIMUM_EVENT_BYTES,
            &known,
        );
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("pass@"));
        assert!(!text.contains("SecretBotToken123456789"));
        assert!(!text.contains("tok_xyz"));
        assert!(!text.contains("sk-proj123456789012"));
        assert!(!text.contains("power_mcp_secret99"));
        assert!(!text.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!text.contains("payload_abc"));
        assert!(!text.contains("mysecret123"));
        assert!(!text.contains("dtek_service_live_abc123"));
        assert!(text.contains("https://***@example.com/bot***"));
    }

    #[test]
    fn truncates_utf8_cleanly_after_redaction() {
        let secret = "sk-secret_spanning_boundary_123456";
        let msg = format!("{} {secret}", "Ї".repeat(120));
        let bytes = format_problem_event(
            Utc::now(),
            ProblemLevel::Warning,
            "DTEK.Test",
            &msg,
            200,
            &[],
        );
        assert!(bytes.len() <= 200);
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.ends_with(TRUNCATION_MARKER));
        assert!(!text.contains(secret));
    }

    #[test]
    fn rotates_backups_up_to_backup_count() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("shared-problems.log");
        let writer = SharedProblemsWriter::new(SharedProblemsConfig {
            path: path.clone(),
            maximum_file_bytes: 256,
            backup_count: 2,
            maximum_event_bytes: 200,
            lock_timeout_ms: 500,
            known_secrets: vec![],
        })
        .unwrap();

        for i in 0..8 {
            writer
                .write_event_sync(
                    Utc::now(),
                    ProblemLevel::Error,
                    "DTEK.Rotate",
                    &format!("entry-{i}-{}", "x".repeat(100)),
                )
                .unwrap();
        }

        assert!(path.exists());
        assert!(dir.path().join("shared-problems.log.1").exists());
        assert!(dir.path().join("shared-problems.log.2").exists());
        assert!(!dir.path().join("shared-problems.log.3").exists());
        assert!(dir.path().join("shared-problems.log.lock").exists());
    }

    #[test]
    fn spawn_with_guard_flushes_pending_events_on_drop() {
        use tracing_subscriber::layer::SubscriberExt;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("flush-on-drop.log");
        let (layer, guard) =
            SharedProblemsLayer::spawn_with_guard(SharedProblemsConfig::new(path.clone(), vec![]))
                .unwrap();
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!("fatal startup failure before exit");
        });
        drop(guard);

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("fatal startup failure before exit"));
    }
}
