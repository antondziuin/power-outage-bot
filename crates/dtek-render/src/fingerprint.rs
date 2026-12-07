use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant, UNIX_EPOCH};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::error::{RenderError, Result};

const VERIFICATION_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
struct CachedEntry {
    metadata_key: String,
    content_hash: String,
    verified_at: Instant,
}

static CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Caches SHA-256 content fingerprints of template asset directories keyed by file metadata
/// so repeated renders can reuse a recent hash while periodically verifying content.
/// Mirrors `Shared/TemplateAssetFingerprintCache.cs`.
pub struct TemplateAssetFingerprintCache;

impl TemplateAssetFingerprintCache {
    /// Async-safe wrapper that runs directory enumeration and hashing on a blocking worker thread.
    pub async fn get_fingerprint(template_path: impl AsRef<Path>) -> Result<String> {
        let path = template_path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || Self::get_fingerprint_blocking(&path))
            .await
            .map_err(|err| RenderError::Io(std::io::Error::other(err)))?
    }

    /// Synchronous content fingerprint computation (only call from sync code or `spawn_blocking`).
    pub fn get_fingerprint_blocking(template_path: &Path) -> Result<String> {
        let abs = if template_path.is_absolute() {
            template_path.to_path_buf()
        } else {
            std::env::current_dir()?.join(template_path)
        };
        let directory = abs.parent().ok_or_else(|| {
            RenderError::TemplateNotFound(format!(
                "Template path has no parent directory: {}",
                template_path.display()
            ))
        })?;

        let mut files = Vec::new();
        collect_files(directory, &mut files)?;
        files.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));

        let mut meta_builder = String::with_capacity(files.len().saturating_mul(64));
        for path in &files {
            let meta = std::fs::metadata(path)?;
            let rel = path.strip_prefix(directory).unwrap_or(path);
            let created = meta
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            meta_builder.push_str(&rel.to_string_lossy());
            meta_builder.push('|');
            meta_builder.push_str(&meta.len().to_string());
            meta_builder.push('|');
            meta_builder.push_str(&created.to_string());
            meta_builder.push('|');
            meta_builder.push_str(&modified.to_string());
            meta_builder.push('\n');
        }

        let dir_key = directory.to_path_buf();
        {
            let guard = CACHE.lock();
            if let Some(existing) = guard.get(&dir_key) {
                if existing.metadata_key == meta_builder
                    && existing.verified_at.elapsed() < VERIFICATION_INTERVAL
                {
                    return Ok(existing.content_hash.clone());
                }
            }
        }

        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 8192];
        for path in &files {
            let rel = path.strip_prefix(directory).unwrap_or(path);
            hasher.update(rel.to_string_lossy().as_bytes());
            let mut file = File::open(path)?;
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                if let Some(chunk) = buffer.get(..count) {
                    hasher.update(chunk);
                }
            }
        }

        let content_hash = hex::encode_upper(hasher.finalize());
        {
            let mut guard = CACHE.lock();
            guard.insert(
                dir_key,
                CachedEntry {
                    metadata_key: meta_builder,
                    content_hash: content_hash.clone(),
                    verified_at: Instant::now(),
                },
            );
        }
        Ok(content_hash)
    }

    /// Clears the in-process cache (useful for deterministic unit tests).
    pub fn clear_cache() {
        CACHE.lock().clear();
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(&path, out)?;
        } else if file_type.is_file() {
            out.push(path);
        }
    }
    Ok(())
}
