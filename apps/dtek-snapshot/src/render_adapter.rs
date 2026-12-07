use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use dtek_core::config::GeneratorOptions;
use dtek_render::{
    BrowserCacheManager, ChromiumSnapshotRenderer, RenderError as DtekRenderError,
    SnapshotRenderOptions, SnapshotRenderRequest as DtekRenderRequest,
};

use crate::models::{SnapshotRenderRequest, SnapshotRenderResult};
use crate::pipeline::{RenderError, SnapshotImageRenderer};

/// Production [`SnapshotImageRenderer`] backed exclusively by `dtek-render`'s
/// `chrome-headless-shell` CDP renderer (`ChromiumSnapshotRenderer`, ADR-003).
pub struct ChromiumRenderAdapter {
    base_directory: PathBuf,
    browser_cache_directory: String,
    options: SnapshotRenderOptions,
    renderer: Mutex<Option<Arc<ChromiumSnapshotRenderer>>>,
}

impl ChromiumRenderAdapter {
    pub fn from_generator_options(opts: &GeneratorOptions, base_directory: PathBuf) -> Self {
        let options = SnapshotRenderOptions {
            template_directory: opts.template_directory.clone(),
            template_file_name: opts.template_file_name.clone(),
            render_timeout_seconds: u64::try_from(opts.render_timeout_seconds.max(5)).unwrap_or(60),
            viewport_width: u32::try_from(opts.viewport_width.max(320)).unwrap_or(860),
            viewport_height: u32::try_from(opts.viewport_height.max(320)).unwrap_or(1400),
            device_scale_factor: opts.device_scale_factor.max(1.0),
        };
        Self {
            base_directory,
            browser_cache_directory: opts.browser_cache_directory.clone(),
            options,
            renderer: Mutex::new(None),
        }
    }

    async fn ensure_renderer(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Arc<ChromiumSnapshotRenderer>, RenderError> {
        let mut guard = self.renderer.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }

        let cache_dir = resolve_relative(&self.base_directory, &self.browser_cache_directory);
        let executable = BrowserCacheManager::ensure_headless_shell(&cache_dir, cancel.clone())
            .await
            .map_err(map_render_error)?;

        let created = Arc::new(ChromiumSnapshotRenderer::new(
            executable,
            self.options.clone(),
        ));
        *guard = Some(Arc::clone(&created));
        Ok(created)
    }

    pub async fn shutdown(&self) {
        let existing = {
            let mut guard = self.renderer.lock().await;
            guard.take()
        };
        if let Some(renderer) = existing {
            renderer.shutdown().await;
        }
    }
}

#[async_trait]
impl SnapshotImageRenderer for ChromiumRenderAdapter {
    async fn render_group(
        &self,
        request: &SnapshotRenderRequest,
        cancel: CancellationToken,
    ) -> Result<SnapshotRenderResult, RenderError> {
        let renderer = self.ensure_renderer(&cancel).await?;
        let base_dir = self.base_directory.clone();
        let region_id = request.region_id.clone();
        let renderer_for_path = Arc::clone(&renderer);
        let template_path = tokio::task::spawn_blocking(move || {
            renderer_for_path.resolve_day_template_path(&region_id, Some(&base_dir))
        })
        .await
        .map_err(|e| RenderError::Failed(format!("template path task failed: {e}")))?
        .map_err(map_render_error)?;

        let dtek_req = to_render_request(request);
        let png_bytes = renderer
            .render(&dtek_req, &template_path, cancel)
            .await
            .map_err(map_render_error)?;
        Ok(SnapshotRenderResult { png_bytes })
    }

    async fn render_all_groups(
        &self,
        request: &SnapshotRenderRequest,
        cancel: CancellationToken,
    ) -> Result<SnapshotRenderResult, RenderError> {
        let renderer = self.ensure_renderer(&cancel).await?;
        let base_dir = self.base_directory.clone();
        let renderer_for_path = Arc::clone(&renderer);
        let template_path = tokio::task::spawn_blocking(move || {
            renderer_for_path.resolve_all_groups_template_path(Some(&base_dir))
        })
        .await
        .map_err(|e| RenderError::Failed(format!("template path task failed: {e}")))?
        .map_err(map_render_error)?;

        let dtek_req = to_render_request(request);
        let png_bytes = renderer
            .render_all_groups(&dtek_req, &template_path, cancel)
            .await
            .map_err(map_render_error)?;
        Ok(SnapshotRenderResult { png_bytes })
    }
}

fn to_render_request(req: &SnapshotRenderRequest) -> DtekRenderRequest {
    DtekRenderRequest {
        region_id: req.region_id.clone(),
        group_key: req.group_key.clone(),
        day_epoch: req.day_epoch,
        is_tomorrow: req.is_tomorrow,
        schedule_json: req.schedule_json.clone(),
    }
}

fn map_render_error(err: DtekRenderError) -> RenderError {
    match err {
        DtekRenderError::Cancelled => RenderError::Cancelled,
        other => RenderError::Failed(other.to_string()),
    }
}

fn resolve_relative(base: &Path, configured: &str) -> PathBuf {
    let candidate = PathBuf::from(configured.trim());
    if candidate.is_absolute() {
        candidate
    } else {
        base.join(candidate)
    }
}
