use std::fs::{File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use fs4::fs_std::FileExt;
use regex::Regex;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::error::{RenderError, Result};

/// One pinned Chrome version and one cross-process install/cleanup lock per cache.
/// Mirrors `Shared/BrowserCacheManager.cs`.
pub struct BrowserCacheManager;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserCacheEntry {
    pub path: PathBuf,
    pub bytes: u64,
    pub action: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserCacheReport {
    pub cache_directory: PathBuf,
    pub chrome_build_id: String,
    pub entries: Vec<BrowserCacheEntry>,
}

impl BrowserCacheReport {
    #[must_use]
    pub fn reclaimable_bytes(&self) -> u64 {
        self.entries
            .iter()
            .filter(|entry| entry.action == "would_remove" || entry.action == "removed")
            .map(|entry| entry.bytes)
            .sum()
    }

    #[must_use]
    pub fn reclaimed_bytes(&self) -> u64 {
        self.entries
            .iter()
            .filter(|entry| entry.action == "removed")
            .map(|entry| entry.bytes)
            .sum()
    }
}

/// Snapshot of running Chrome/Chromium/headless_shell executable paths.
#[derive(Debug, Clone, Default)]
pub struct ActiveProcessProbe {
    pub paths: Vec<PathBuf>,
    pub unknown: bool,
}

/// Exclusive cross-process lock guard on `<cache>/.browser-cache.lock`.
#[derive(Debug)]
pub struct BrowserCacheLock {
    file: File,
}

impl Drop for BrowserCacheLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

impl BrowserCacheManager {
    pub const CHROME_EXECUTABLE_ENV: &'static str = "DTEK_CHROME_EXECUTABLE";
    pub const HEADLESS_SHELL_EXECUTABLE_ENV: &'static str = "DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE";
    pub const CHROME_BUILD_ID: &'static str = "138.0.7204.101";
    const LOCK_FILE_NAME: &'static str = ".browser-cache.lock";

    /// Resolves the `chrome-headless-shell` executable to use for schedule image rendering.
    ///
    /// Order of checks (mirrors `BrowserCacheManager.EnsureHeadlessShellAsync`):
    /// 1. Validate cache root path (not empty, not filesystem root, not a file, no symlinks/reparse points).
    /// 2. Check `DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE` env override (absolute, exists, executable on Unix).
    /// 3. On Linux ARM64, fail fast instructing operator to set `DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE`.
    /// 4. Check pinned `ChromeHeadlessShell` installation in `cache_directory`.
    pub async fn ensure_headless_shell(
        cache_directory: &Path,
        cancel: CancellationToken,
    ) -> Result<PathBuf> {
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let cache_dir = cache_directory.to_path_buf();
        let explicit_shell = std::env::var(Self::HEADLESS_SHELL_EXECUTABLE_ENV).ok();
        let explicit_chrome = std::env::var(Self::CHROME_EXECUTABLE_ENV).ok();
        tokio::task::spawn_blocking(move || {
            Self::ensure_headless_shell_blocking(
                &cache_dir,
                explicit_shell.as_deref(),
                explicit_chrome.as_deref(),
            )
        })
        .await
        .map_err(|err| RenderError::Io(std::io::Error::other(err)))?
    }

    pub fn ensure_headless_shell_blocking(
        cache_directory: &Path,
        explicit_shell_env: Option<&str>,
        explicit_chrome_env: Option<&str>,
    ) -> Result<PathBuf> {
        let root = validate_root(cache_directory)?;
        if root.is_file() {
            return Err(RenderError::Io(std::io::Error::other(
                "Browser cache path is not a directory.",
            )));
        }
        if let Some(configured) = Self::resolve_explicit_executable(
            explicit_shell_env,
            Self::HEADLESS_SHELL_EXECUTABLE_ENV,
        )? {
            return Ok(configured);
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            let _ = explicit_chrome_env;
            Err(RenderError::PlatformNotSupported(
                "The pinned chrome-headless-shell 138 is unavailable for Linux ARM64. Provision a compatible ARM64 build and set DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE.".to_owned(),
            ))
        }
        #[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
        {
            let shell_path = Self::pinned_headless_shell_path(&root);
            assert_plain_path(&shell_path)?;
            if shell_path.is_file() {
                verify_unix_executable(&shell_path, "Pinned chrome-headless-shell")?;
                return Ok(shell_path);
            }

            if explicit_chrome_env.is_some_and(|v| !v.trim().is_empty()) {
                return Err(RenderError::BrowserUnavailable(format!(
                    "{} is set, so no browser is installed into the cache: also set {} to the chrome-headless-shell of the same build.",
                    Self::CHROME_EXECUTABLE_ENV,
                    Self::HEADLESS_SHELL_EXECUTABLE_ENV
                )));
            }

            Err(RenderError::BrowserUnavailable(format!(
                "Pinned chrome-headless-shell installation is missing at '{}'. Provision chrome-headless-shell {} or set {}.",
                shell_path.display(),
                Self::CHROME_BUILD_ID,
                Self::HEADLESS_SHELL_EXECUTABLE_ENV
            )))
        }
    }

    /// Validates an explicitly configured browser path from an environment variable.
    /// Never falls back silently on invalid paths.
    pub fn resolve_explicit_executable(
        configured_path: Option<&str>,
        variable: &str,
    ) -> Result<Option<PathBuf>> {
        let Some(raw) = configured_path else {
            return Ok(None);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let path = PathBuf::from(trimmed);
        if !path.is_absolute() {
            return Err(RenderError::InvalidOption(format!(
                "{variable} must be an absolute file path."
            )));
        }
        if !path.is_file() {
            return Err(RenderError::BrowserUnavailable(format!(
                "{variable} does not identify an existing browser executable."
            )));
        }
        verify_unix_executable(&path, variable)?;
        Ok(Some(normalize_lexical_path(&path)))
    }

    /// Acquires the exclusive cross-process `.browser-cache.lock` file in `root`.
    pub async fn acquire_lock(root: &Path, cancel: CancellationToken) -> Result<BrowserCacheLock> {
        let lock_path = root.join(Self::LOCK_FILE_NAME);
        loop {
            if cancel.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            let path = lock_path.clone();
            let attempt = tokio::task::spawn_blocking(move || try_open_exclusive_lock(&path))
                .await
                .map_err(|err| RenderError::Io(std::io::Error::other(err)))?;
            match attempt {
                Ok(Some(lock)) => return Ok(lock),
                Ok(None) => {
                    tokio::select! {
                        () = cancel.cancelled() => return Err(RenderError::Cancelled),
                        () = tokio::time::sleep(Duration::from_millis(100)) => {}
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Dry-run by default. Retired caches may remove every inactive managed build.
    pub async fn cleanup(
        cache_directory: &Path,
        apply: bool,
        retired_cache: bool,
        cancel: CancellationToken,
    ) -> Result<BrowserCacheReport> {
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let dir = cache_directory.to_path_buf();
        let root = tokio::task::spawn_blocking(move || validate_root(&dir))
            .await
            .map_err(|err| RenderError::Io(std::io::Error::other(err)))??;

        let root_check = root.clone();
        let exists = tokio::task::spawn_blocking(move || root_check.is_dir())
            .await
            .map_err(|err| RenderError::Io(std::io::Error::other(err)))?;
        if !exists {
            return Ok(BrowserCacheReport {
                cache_directory: root,
                chrome_build_id: Self::CHROME_BUILD_ID.to_owned(),
                entries: Vec::new(),
            });
        }

        let _lock = Self::acquire_lock(&root, cancel.clone()).await?;
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }

        let root_clone = root.clone();
        tokio::task::spawn_blocking(move || {
            Self::cleanup_locked(&root_clone, apply, retired_cache, read_active_chrome_paths)
        })
        .await
        .map_err(|err| RenderError::Io(std::io::Error::other(err)))?
    }

    /// Runs cache cleanup while holding `.browser-cache.lock`, using an injectable process probe.
    pub fn cleanup_locked<F>(
        root: &Path,
        apply: bool,
        retired_cache: bool,
        process_probe: F,
    ) -> Result<BrowserCacheReport>
    where
        F: Fn() -> ActiveProcessProbe,
    {
        static BUILD_DIR_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
            Regex::new(r"^(MacOS|MacOSArm64|Linux|LinuxArm64|Win32|Win64)-\d+\.\d+\.\d+\.\d+$").ok()
        });
        static ARCHIVE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
            Regex::new(
                r"(?i)^chrome(?:-headless-shell)?-(?:win32|win64|linux64|linux-arm64|mac-x64|mac-arm64)\.zip(?:\.tmp)?$",
            )
            .ok()
        });

        let root = validate_root(root)?;
        let mut entries = Vec::new();
        let mut candidates = Vec::new();
        let current_platform = current_platform_name();
        let pinned_dir_name = format!("{current_platform}-{}", Self::CHROME_BUILD_ID);
        let pinned_present = Self::has_pinned_installation(&root)?;

        for browser in ["Chrome", "ChromeHeadlessShell"] {
            let browser_root = root.join(browser);
            assert_plain_path(&browser_root)?;
            if !browser_root.is_dir() {
                continue;
            }
            for dir_entry in std::fs::read_dir(&browser_root)? {
                let dir_entry = dir_entry?;
                let directory = dir_entry.path();
                let meta = std::fs::symlink_metadata(&directory)?;
                if !meta.is_dir() && !is_reparse_or_symlink(&meta) {
                    continue;
                }
                let Some(file_name) = directory.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !BUILD_DIR_RE
                    .as_ref()
                    .is_some_and(|re| re.is_match(file_name))
                {
                    continue;
                }
                assert_safe_target(&root, &directory)?;
                if !retired_cache && file_name == pinned_dir_name {
                    entries.push(BrowserCacheEntry {
                        path: directory,
                        bytes: 0,
                        action: "keep".to_owned(),
                        reason: "pinned_build".to_owned(),
                    });
                } else {
                    candidates.push(directory);
                }
            }
        }

        if root.is_dir() {
            for entry in std::fs::read_dir(&root)? {
                let entry = entry?;
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path)?;
                if meta.is_file()
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| ARCHIVE_RE.as_ref().is_some_and(|re| re.is_match(name)))
                {
                    candidates.push(path);
                }
            }
        }

        for candidate in candidates {
            match Self::process_cleanup_candidate(
                &root,
                &candidate,
                apply,
                retired_cache,
                pinned_present,
                &process_probe,
            ) {
                Ok(entry) => entries.push(entry),
                Err(err) => {
                    debug!(error = %err, path = %candidate.display(), "Skipping unsafe/unavailable cache entry.");
                    entries.push(BrowserCacheEntry {
                        path: candidate,
                        bytes: 0,
                        action: "skip".to_owned(),
                        reason: "unsafe_or_unavailable_path".to_owned(),
                    });
                }
            }
        }

        Ok(BrowserCacheReport {
            cache_directory: root,
            chrome_build_id: Self::CHROME_BUILD_ID.to_owned(),
            entries,
        })
    }

    fn process_cleanup_candidate<F>(
        root: &Path,
        candidate: &Path,
        apply: bool,
        retired_cache: bool,
        pinned_present: bool,
        process_probe: &F,
    ) -> Result<BrowserCacheEntry>
    where
        F: Fn() -> ActiveProcessProbe,
    {
        assert_safe_target(root, candidate)?;
        let bytes = get_plain_tree_size(candidate)?;
        if !retired_cache && !pinned_present {
            return Ok(BrowserCacheEntry {
                path: candidate.to_path_buf(),
                bytes,
                action: "skip".to_owned(),
                reason: "pinned_installation_missing".to_owned(),
            });
        }
        let processes = process_probe();
        if processes.unknown
            || processes
                .paths
                .iter()
                .any(|active| is_within(active, candidate))
        {
            return Ok(BrowserCacheEntry {
                path: candidate.to_path_buf(),
                bytes,
                action: "skip".to_owned(),
                reason: if processes.unknown {
                    "process_inventory_incomplete".to_owned()
                } else {
                    "active_browser".to_owned()
                },
            });
        }
        if apply {
            assert_safe_target(root, candidate)?;
            let _ = get_plain_tree_size(candidate)?;
            if candidate.is_dir() {
                std::fs::remove_dir_all(candidate)?;
            } else {
                std::fs::remove_file(candidate)?;
            }
        }
        Ok(BrowserCacheEntry {
            path: candidate.to_path_buf(),
            bytes,
            action: if apply {
                "removed".to_owned()
            } else {
                "would_remove".to_owned()
            },
            reason: "obsolete_cache_entry".to_owned(),
        })
    }

    /// Expected pinned `chrome-headless-shell` executable path inside `root`.
    #[must_use]
    pub fn pinned_headless_shell_path(root: &Path) -> PathBuf {
        let platform = current_platform_name();
        let (subdir, binary) = headless_shell_layout();
        root.join("ChromeHeadlessShell")
            .join(format!("{platform}-{}", Self::CHROME_BUILD_ID))
            .join(subdir)
            .join(binary)
    }

    /// Expected pinned `Chrome` executable path inside `root`.
    #[must_use]
    pub fn pinned_chrome_path(root: &Path) -> PathBuf {
        let platform = current_platform_name();
        let (subdir, binary) = chrome_layout();
        root.join("Chrome")
            .join(format!("{platform}-{}", Self::CHROME_BUILD_ID))
            .join(subdir)
            .join(binary)
    }

    fn has_pinned_installation(root: &Path) -> Result<bool> {
        let chrome = Self::pinned_chrome_path(root);
        let shell = Self::pinned_headless_shell_path(root);
        assert_plain_path(&chrome)?;
        assert_plain_path(&shell)?;
        Ok(chrome.is_file() && shell.is_file())
    }
}

#[must_use]
pub fn current_platform_name() -> &'static str {
    #[cfg(all(target_os = "windows", target_pointer_width = "64"))]
    {
        "Win64"
    }
    #[cfg(all(target_os = "windows", target_pointer_width = "32"))]
    {
        "Win32"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "LinuxArm64"
    }
    #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
    {
        "Linux"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "MacOSArm64"
    }
    #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
    {
        "MacOS"
    }
}

fn headless_shell_layout() -> (&'static str, &'static str) {
    #[cfg(all(target_os = "windows", target_pointer_width = "64"))]
    {
        ("chrome-headless-shell-win64", "chrome-headless-shell.exe")
    }
    #[cfg(all(target_os = "windows", target_pointer_width = "32"))]
    {
        ("chrome-headless-shell-win32", "chrome-headless-shell.exe")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        ("chrome-headless-shell-linux-arm64", "chrome-headless-shell")
    }
    #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
    {
        ("chrome-headless-shell-linux64", "chrome-headless-shell")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        ("chrome-headless-shell-mac-arm64", "chrome-headless-shell")
    }
    #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
    {
        ("chrome-headless-shell-mac-x64", "chrome-headless-shell")
    }
}

fn chrome_layout() -> (&'static str, &'static str) {
    #[cfg(all(target_os = "windows", target_pointer_width = "64"))]
    {
        ("chrome-win64", "chrome.exe")
    }
    #[cfg(all(target_os = "windows", target_pointer_width = "32"))]
    {
        ("chrome-win32", "chrome.exe")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        ("chrome-linux-arm64", "chrome")
    }
    #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
    {
        ("chrome-linux64", "chrome")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        (
            "chrome-mac-arm64",
            "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        )
    }
    #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
    {
        (
            "chrome-mac-x64",
            "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        )
    }
}

fn verify_unix_executable(_path: &Path, _label: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(_path)?.permissions().mode();
        if (mode & 0o111) == 0 {
            return Err(RenderError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{_label} is not executable."),
            )));
        }
    }
    Ok(())
}

fn try_open_exclusive_lock(lock_path: &Path) -> Result<Option<BrowserCacheLock>> {
    assert_plain_path(lock_path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    match file.try_lock_exclusive() {
        Ok(true) => Ok(Some(BrowserCacheLock { file })),
        Ok(false) => Ok(None),
        Err(err)
            if err.kind() == std::io::ErrorKind::WouldBlock
                || matches!(err.raw_os_error(), Some(32 | 33)) =>
        {
            Ok(None)
        }
        Err(err) => Err(RenderError::Io(err)),
    }
}

/// Validates that a cache root is non-empty, not a filesystem root, and contains no reparse points/symlinks.
pub fn validate_root(cache_directory: &Path) -> Result<PathBuf> {
    let raw = cache_directory.to_string_lossy();
    if raw.trim().is_empty() {
        return Err(RenderError::InvalidOption(
            "Browser cache directory cannot be empty.".to_owned(),
        ));
    }
    let abs = if cache_directory.is_absolute() {
        cache_directory.to_path_buf()
    } else {
        std::env::current_dir()?.join(cache_directory)
    };
    let root = normalize_lexical_path(&abs);
    if root.parent().is_none() {
        return Err(RenderError::Io(std::io::Error::other(
            "A filesystem root cannot be a browser cache.",
        )));
    }
    assert_plain_path(&root)?;
    Ok(root)
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_within(path: &Path, directory: &Path) -> bool {
    let norm_path = normalize_lexical_path(path);
    let norm_dir = normalize_lexical_path(directory);
    #[cfg(windows)]
    {
        let p = norm_path.to_string_lossy().to_ascii_lowercase();
        let d = norm_dir.to_string_lossy().to_ascii_lowercase();
        let prefix = if d.ends_with('\\') || d.ends_with('/') {
            d
        } else {
            format!("{d}\\")
        };
        p.starts_with(&prefix)
    }
    #[cfg(not(windows))]
    {
        norm_path.starts_with(&norm_dir) && norm_path != norm_dir
    }
}

fn assert_safe_target(root: &Path, target: &Path) -> Result<()> {
    if !is_within(target, root) {
        return Err(RenderError::Io(std::io::Error::other(
            "Browser cleanup target escapes its cache.",
        )));
    }
    assert_plain_path(target)
}

#[cfg(windows)]
fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// Checks every ancestor segment of `path` using `symlink_metadata`, rejecting symlinks/reparse points.
pub fn assert_plain_path(path: &Path) -> Result<()> {
    let normalized = normalize_lexical_path(path);
    let mut current: Option<&Path> = Some(normalized.as_path());
    while let Some(seg) = current {
        if seg.as_os_str().is_empty() {
            break;
        }
        match std::fs::symlink_metadata(seg) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    return Err(RenderError::Io(std::io::Error::other(
                        "Browser cache paths must not contain reparse points.",
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(RenderError::Io(err)),
        }
        current = seg.parent();
    }
    Ok(())
}

fn get_plain_tree_size(path: &Path) -> Result<u64> {
    assert_plain_path(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if is_reparse_or_symlink(&meta) {
        return Err(RenderError::Io(std::io::Error::other(
            "Browser cache tree contains a reparse point.",
        )));
    }
    if meta.is_file() {
        return Ok(meta.len());
    }
    let mut total: u64 = 0;
    for child in std::fs::read_dir(path)? {
        let child = child?;
        let child_path = child.path();
        let child_meta = std::fs::symlink_metadata(&child_path)?;
        if is_reparse_or_symlink(&child_meta) {
            return Err(RenderError::Io(std::io::Error::other(
                "Browser cache tree contains a reparse point.",
            )));
        }
        let child_size = if child_meta.is_dir() {
            get_plain_tree_size(&child_path)?
        } else {
            child_meta.len()
        };
        total = total.checked_add(child_size).ok_or_else(|| {
            RenderError::Io(std::io::Error::other("Browser cache size overflow."))
        })?;
    }
    Ok(total)
}

#[cfg(target_os = "linux")]
fn read_active_chrome_paths() -> ActiveProcessProbe {
    let mut probe = ActiveProcessProbe::default();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        probe.unknown = true;
        return probe;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(comm) = std::fs::read_to_string(proc_dir.join("comm")) else {
            continue;
        };
        if !is_chrome_process_name(comm.trim()) {
            continue;
        }
        match std::fs::read_link(proc_dir.join("exe")) {
            Ok(exe) => probe.paths.push(exe),
            Err(_) => {
                if proc_dir.exists() {
                    probe.unknown = true;
                }
            }
        }
    }
    probe
}

#[cfg(not(target_os = "linux"))]
fn read_active_chrome_paths() -> ActiveProcessProbe {
    ActiveProcessProbe::default()
}

#[cfg(target_os = "linux")]
fn is_chrome_process_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("chrome") || lower.contains("chromium") || lower.starts_with("headless_shell")
}
