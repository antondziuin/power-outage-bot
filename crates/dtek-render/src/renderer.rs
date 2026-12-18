use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Kyiv;
use dtek_core::config::{
    GeneratorOptions, TelegramAddressWebAppOptions, TelegramChannelOutageBotOptions,
};
use dtek_core::models::ChannelSubscriptionState;
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use url::Url;

use crate::browser_cache::BrowserCacheManager;
use crate::cdp::{
    build_builtin_init_script, normalize_schedule_json, validate_custom_document_dimensions,
    CdpBrowser, CdpPage, CUSTOM_DIMENSIONS_SCRIPT, CUSTOM_TEMPLATE_ORIGIN, LAYOUT_READY_SCRIPT,
    MAX_VIEWPORT_AUTO_EXPAND_HEIGHT, RENDER_READY_SCRIPT,
};
use crate::changes::{fingerprint_changes, ScheduleDayChanges};
use crate::custom_renderer::CustomScheduleHtmlRenderer;
use crate::error::{RenderError, Result};
use crate::fingerprint::TemplateAssetFingerprintCache;
use crate::pool::HeadlessBrowserPool;
use crate::queue::{
    BrowserRenderLifecycle, DayImageRenderQueue, RenderClock, ScheduleImageRenderQueue,
};
use crate::templates::{ScheduleImageTemplatePresets, ScheduleImageTemplates};

pub const DAY_CONTAINER_SELECTOR: &str = ".day-container";
pub const ALL_GROUPS_CONTAINER_SELECTOR: &str = ".day-groups-container";
pub const DAY_RENDER_READY_SELECTOR: &str = ".day-grid .day-slot";
pub const ALL_GROUPS_RENDER_READY_SELECTOR: &str = "#matrix tbody tr";
pub const SNAPSHOT_ALL_GROUPS_RENDER_READY_SELECTOR: &str = "#matrix tbody";

const MYKOLAIV_REGION_ID: &str = "mykolaiv_obl";
const MYKOLAIV_TEMPLATE_FILE_NAME: &str = "mykolaiv-day-template.html";
const ALL_GROUPS_TEMPLATE_FILE_NAME: &str = "day-groups-template.html";
const NUMERIC_ALL_GROUPS_TEMPLATE_FILE_NAME: &str = "day-groups-numeric-template.html";

/// Matches RFC 3986 unreserved characters (C# `Uri.EscapeDataString`).
const URI_DATA_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Per-render options for [`DayTemplateRenderer`] (worker).
#[derive(Debug, Clone)]
pub struct DayRenderOptions {
    pub template_directory: String,
    pub template_file_name: String,
    pub schedule_image_template_id: String,
    pub custom_image_template_html: Option<String>,
    pub browser_cache_directory: String,
    pub render_timeout_seconds: u64,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub device_scale_factor: f64,
    pub temporary_schedule: bool,
    pub highlight_current_time: bool,
    pub time_zone_id: String,
    pub schedule_changes: Option<BTreeMap<String, ScheduleDayChanges>>,
    pub change_frame: Option<bool>,
    pub show_change_intervals: bool,
}

impl Default for DayRenderOptions {
    fn default() -> Self {
        Self {
            template_directory: "templates/html".to_owned(),
            template_file_name: "day-template.html".to_owned(),
            schedule_image_template_id: "standard".to_owned(),
            custom_image_template_html: None,
            browser_cache_directory: "browser-cache".to_owned(),
            render_timeout_seconds: 45,
            viewport_width: 860,
            viewport_height: 1400,
            device_scale_factor: 1.5,
            temporary_schedule: true,
            highlight_current_time: false,
            time_zone_id: "Europe/Kyiv".to_owned(),
            schedule_changes: None,
            change_frame: None,
            show_change_intervals: false,
        }
    }
}

impl From<&TelegramChannelOutageBotOptions> for DayRenderOptions {
    fn from(opts: &TelegramChannelOutageBotOptions) -> Self {
        Self {
            template_directory: opts.template_directory.clone(),
            template_file_name: opts.template_file_name.clone(),
            schedule_image_template_id: opts.schedule_image_template_id.clone(),
            custom_image_template_html: opts.custom_image_template_html.clone(),
            browser_cache_directory: opts.browser_cache_directory.clone(),
            render_timeout_seconds: u64::try_from(opts.render_timeout_seconds.max(5)).unwrap_or(45),
            viewport_width: u32::try_from(opts.viewport_width.max(320)).unwrap_or(860),
            viewport_height: u32::try_from(opts.viewport_height.max(320)).unwrap_or(1400),
            device_scale_factor: opts.device_scale_factor.max(1.0),
            temporary_schedule: opts.temporary_schedule,
            highlight_current_time: opts.highlight_current_time,
            time_zone_id: opts.time_zone_id.clone(),
            schedule_changes: None,
            change_frame: None,
            show_change_intervals: false,
        }
    }
}

impl DayRenderOptions {
    /// Derives isolated per-subscription render options without mutating global bot options.
    /// Mirrors `ScheduleImageTemplateOptions.ForSubscription`.
    #[must_use]
    pub fn for_subscription(
        base: &TelegramChannelOutageBotOptions,
        subscription: &ChannelSubscriptionState,
        changes: Option<BTreeMap<String, ScheduleDayChanges>>,
    ) -> Self {
        let mut snapshot = Self::from(base);
        let appearance = subscription.post_appearance_settings.as_ref();
        let (id, html) = ScheduleImageTemplates::normalize_subscription_template(
            appearance.map(|a| a.image_template_id.as_str()),
            appearance.and_then(|a| a.custom_image_template_html.as_deref()),
        );
        snapshot.schedule_image_template_id = id.to_owned();
        snapshot.custom_image_template_html = html;
        let show_changes = appearance.is_some_and(|a| a.show_schedule_changes);
        snapshot.change_frame = appearance.and_then(|a| a.change_frame);
        snapshot.show_change_intervals =
            show_changes && appearance.is_some_and(|a| a.show_change_intervals);
        snapshot.schedule_changes = if show_changes {
            changes.filter(|map| !map.is_empty())
        } else {
            None
        };
        snapshot
    }
}

/// Pool and queue configuration for [`DayTemplateRenderer`].
#[derive(Debug, Clone)]
pub struct DayTemplateRendererConfig {
    pub concurrency: usize,
    pub queue_capacity: usize,
    pub cache_entries: usize,
    pub cache_megabytes: usize,
    pub cache_minutes: u64,
    pub explicit_executable_override: Option<PathBuf>,
}

impl Default for DayTemplateRendererConfig {
    fn default() -> Self {
        Self {
            concurrency: 2,
            queue_capacity: 64,
            cache_entries: 512,
            cache_megabytes: 128,
            cache_minutes: 30,
            explicit_executable_override: None,
        }
    }
}

impl From<&TelegramChannelOutageBotOptions> for DayTemplateRendererConfig {
    fn from(opts: &TelegramChannelOutageBotOptions) -> Self {
        let concurrency =
            usize::try_from(opts.schedule_render_concurrency.clamp(1, 8)).unwrap_or(2);
        let queue_capacity =
            usize::try_from(opts.schedule_render_queue_capacity.max(1)).unwrap_or(64);
        Self {
            concurrency,
            queue_capacity: queue_capacity.max(concurrency),
            cache_entries: usize::try_from(opts.schedule_image_cache_entries.max(1)).unwrap_or(512),
            cache_megabytes: usize::try_from(opts.schedule_image_cache_megabytes.max(1))
                .unwrap_or(128),
            cache_minutes: u64::try_from(opts.schedule_image_cache_minutes.max(1)).unwrap_or(30),
            explicit_executable_override: None,
        }
    }
}

/// Request payload for [`DayTemplateRenderer::render_request`].
#[derive(Debug, Clone)]
pub struct DayRenderRequest<'a> {
    pub schedule_json: &'a str,
    pub group_key: Option<&'a str>,
    pub day_epoch: i64,
    pub address_label: &'a str,
    pub options: &'a DayRenderOptions,
    pub base_data_directory: &'a Path,
}

/// Parameters for computing a [`DayTemplateRenderer`] cache key.
#[derive(Debug, Clone)]
pub struct DayCacheKeyInput<'a> {
    pub schedule_json: &'a str,
    pub group_key: Option<&'a str>,
    pub day_epoch: i64,
    pub address_label: &'a str,
    pub options: &'a DayRenderOptions,
    pub template_path: &'a str,
    pub template_fingerprint: &'a str,
    pub now_utc: DateTime<Utc>,
}

/// Per-render options for [`ScheduleImageRenderer`] (WebApp).
#[derive(Debug, Clone)]
pub struct WebAppRenderOptions {
    pub data_directory: Option<PathBuf>,
    pub browser_cache_directory: String,
    pub template_directory: String,
    pub template_file_name: String,
    pub render_timeout_seconds: u64,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub device_scale_factor: f64,
    pub temporary_schedule: bool,
    pub highlight_current_time: bool,
    pub time_zone_id: String,
}

impl Default for WebAppRenderOptions {
    fn default() -> Self {
        Self {
            data_directory: None,
            browser_cache_directory: "browser-cache".to_owned(),
            template_directory: "templates/html".to_owned(),
            template_file_name: "day-template.html".to_owned(),
            render_timeout_seconds: 45,
            viewport_width: 860,
            viewport_height: 1400,
            device_scale_factor: 1.5,
            temporary_schedule: true,
            highlight_current_time: false,
            time_zone_id: "Europe/Kyiv".to_owned(),
        }
    }
}

impl From<&TelegramAddressWebAppOptions> for WebAppRenderOptions {
    fn from(opts: &TelegramAddressWebAppOptions) -> Self {
        Self {
            data_directory: if opts.data_directory.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(opts.data_directory.trim()))
            },
            browser_cache_directory: opts.browser_cache_directory.clone(),
            template_directory: opts.template_directory.clone(),
            template_file_name: opts.template_file_name.clone(),
            render_timeout_seconds: u64::try_from(opts.render_timeout_seconds.max(5)).unwrap_or(45),
            viewport_width: u32::try_from(opts.viewport_width.max(320)).unwrap_or(860),
            viewport_height: u32::try_from(opts.viewport_height.max(320)).unwrap_or(1400),
            device_scale_factor: opts.device_scale_factor.max(1.0),
            temporary_schedule: opts.temporary_schedule,
            highlight_current_time: opts.highlight_current_time,
            time_zone_id: opts.time_zone_id.clone(),
        }
    }
}

/// Request payload for [`ScheduleImageRenderer::render`].
#[derive(Debug, Clone)]
pub struct WebAppRenderRequest<'a> {
    pub schedule_json: &'a str,
    pub group_key: &'a str,
    pub day_epoch: i64,
    pub day_selector: &'a str,
    pub address_label: &'a str,
    pub options: &'a WebAppRenderOptions,
}

/// Parameters for computing a [`ScheduleImageRenderer`] cache key.
#[derive(Debug, Clone)]
pub struct WebAppCacheKeyInput<'a> {
    pub schedule_json: &'a str,
    pub group_key: &'a str,
    pub day_epoch: i64,
    pub day_selector: &'a str,
    pub address_label: &'a str,
    pub options: &'a WebAppRenderOptions,
    pub template_file_path: &'a str,
    pub template_fingerprint: &'a str,
    pub now_utc: DateTime<Utc>,
}

/// Options for [`ChromiumSnapshotRenderer`].
#[derive(Debug, Clone)]
pub struct SnapshotRenderOptions {
    pub template_directory: String,
    pub template_file_name: String,
    pub render_timeout_seconds: u64,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub device_scale_factor: f64,
}

impl Default for SnapshotRenderOptions {
    fn default() -> Self {
        Self {
            template_directory: "templates/html".to_owned(),
            template_file_name: "day-template.html".to_owned(),
            render_timeout_seconds: 45,
            viewport_width: 860,
            viewport_height: 1400,
            device_scale_factor: 1.5,
        }
    }
}

impl From<&GeneratorOptions> for SnapshotRenderOptions {
    fn from(opts: &GeneratorOptions) -> Self {
        Self {
            template_directory: opts.template_directory.clone(),
            template_file_name: opts.template_file_name.clone(),
            render_timeout_seconds: u64::try_from(opts.render_timeout_seconds.max(5)).unwrap_or(60),
            viewport_width: u32::try_from(opts.viewport_width.max(320)).unwrap_or(860),
            viewport_height: u32::try_from(opts.viewport_height.max(320)).unwrap_or(1400),
            device_scale_factor: opts.device_scale_factor.max(1.0),
        }
    }
}

/// Input payload for [`ChromiumSnapshotRenderer`].
#[derive(Debug, Clone)]
pub struct SnapshotRenderRequest {
    pub region_id: String,
    pub group_key: String,
    pub day_epoch: i64,
    pub is_tomorrow: bool,
    pub schedule_json: String,
}

/// Worker-side pooled `chrome-headless-shell` schedule renderer with single-flight dedup,
/// LRU PNG cache, custom template isolation, and single-retry crash recovery.
/// Mirrors `DayTemplateRenderer.cs` + `ChromiumDayTemplateRenderer.cs`.
pub struct DayTemplateRenderer {
    queue: Arc<DayImageRenderQueue>,
    concurrency: usize,
    shutdown: CancellationToken,
    pool_lock: AsyncMutex<()>,
    pool: Mutex<Option<Arc<HeadlessBrowserPool<CdpBrowser>>>>,
    executable_lock: AsyncMutex<()>,
    executable_path: Mutex<Option<PathBuf>>,
}

impl DayTemplateRenderer {
    pub fn new(config: DayTemplateRendererConfig) -> Result<Self> {
        let concurrency = config.concurrency.clamp(1, 8);
        let capacity = config.queue_capacity.max(concurrency);
        let max_entries = config.cache_entries.max(1);
        let max_bytes = config.cache_megabytes.max(1).saturating_mul(1024 * 1024);
        let ttl = Duration::from_secs(config.cache_minutes.max(1).saturating_mul(60));
        let queue = Arc::new(DayImageRenderQueue::new(
            concurrency,
            capacity,
            max_entries,
            max_bytes,
            ttl,
            None,
        )?);
        Ok(Self {
            queue,
            concurrency,
            shutdown: CancellationToken::new(),
            pool_lock: AsyncMutex::new(()),
            pool: Mutex::new(None),
            executable_lock: AsyncMutex::new(()),
            executable_path: Mutex::new(config.explicit_executable_override),
        })
    }

    /// Replace obsolete hours with a date-specific notice using the isolated renderer.
    pub async fn render_withdrawal(
        &self,
        day: chrono::NaiveDate,
        options: &DayRenderOptions,
        base: &Path,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let html = format!(
            r#"<!doctype html><html lang="uk"><meta charset="utf-8">
<style>
*{{box-sizing:border-box}}body{{margin:0;background:#f3f6fa;color:#13263c;font:28px/1.4 'Noto Sans',sans-serif;padding:24px}}
main{{border:1px solid #d8e0ea;border-radius:24px;background:white;padding:34px 42px}}
header{{display:flex;align-items:center;gap:14px;color:#49617c;font-weight:600}}
i{{width:18px;height:18px;border-radius:50%;background:#d88b0d}}
h1{{font-size:46px;line-height:1.25;margin:21px 0 12px}}p{{margin:0;color:#49617c}}
</style><main><header><i></i>Миколаївська область · {}</header><h1>Графік знято з публікації</h1><p>Попередні години відключень не підтверджені.</p></main></html>"#,
            day.format("%d.%m.%Y")
        );
        self.render_card(html, 320, options, base, cancel).await
    }

    /// Render self-contained cards in the isolated sandbox.
    pub async fn render_card(
        &self,
        html: String,
        height: u32,
        options: &DayRenderOptions,
        base: &Path,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let linked = self.linked_cancel(&cancel);
        let token = linked.token();
        let pool = self.get_browser_pool(options, base, token.clone()).await?;
        let lease = pool.acquire_browser(token.clone()).await?;
        let Some(browser) = lease.browser() else {
            lease.close().await;
            return Err(RenderError::TargetClosed(
                "No browser for status card".into(),
            ));
        };
        let vp = ViewportParams {
            width: 1000,
            height,
            scale: 1.0,
            timeout: Duration::from_secs(options.render_timeout_seconds.max(5)),
        };
        let result = render_custom_on_browser(
            &browser,
            &build_custom_template_url(None, 0, "", false, false),
            html,
            vp,
            &token,
        )
        .await;
        lease.close().await;
        result
    }

    /// Warms up the `chrome-headless-shell` browser pool by loading `about:blank`.
    pub async fn warm_up(
        &self,
        options: &DayRenderOptions,
        base_data_directory: &Path,
        cancel: CancellationToken,
    ) -> Result<()> {
        let timeout = Duration::from_secs(options.render_timeout_seconds.max(5));
        let linked_guard = self.linked_cancel(&cancel);
        let linked = linked_guard.token();
        let pool = self
            .get_browser_pool(options, base_data_directory, linked.clone())
            .await?;
        let lease = pool.acquire_page(linked.clone()).await?;
        let res = match lease.page() {
            Some(page) => {
                page.enable_page_and_runtime(&linked).await?;
                page.navigate_and_wait_load("about:blank", timeout, &linked)
                    .await
            }
            None => Err(RenderError::TargetClosed(
                "Acquired lease without page.".to_owned(),
            )),
        };
        lease.close().await;
        res?;
        info!(
            concurrency = self.concurrency,
            "Day template renderer browser pool warmed up."
        );
        Ok(())
    }

    /// Renders either a single-group (`group_key: Some(...)`) or all-groups (`group_key: None`) schedule PNG.
    pub async fn render_request(
        &self,
        request: &DayRenderRequest<'_>,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        if request.schedule_json.trim().is_empty() {
            return Err(RenderError::InvalidOption(
                "Schedule JSON cannot be empty.".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }

        let captured = request.options.clone();
        let static_html = Self::resolve_static_template_html(&captured);
        let is_custom = static_html.is_some();

        let (template_path_str, template_fp) = if is_custom {
            (String::new(), String::new())
        } else {
            let base = request.base_data_directory.to_path_buf();
            let opts_for_path = captured.clone();
            let json_for_path = request.schedule_json.to_owned();
            let all_groups = request.group_key.is_none();
            let path = tokio::task::spawn_blocking(move || {
                if all_groups {
                    Self::resolve_all_groups_template_path(&opts_for_path, Some(&base))
                } else {
                    resolve_day_template_path(
                        &opts_for_path.template_directory,
                        &opts_for_path.template_file_name,
                        &json_for_path,
                        Some(&base),
                    )
                }
            })
            .await
            .map_err(|err| RenderError::Io(std::io::Error::other(err)))??;
            let fp = TemplateAssetFingerprintCache::get_fingerprint(&path).await?;
            (path.to_string_lossy().into_owned(), fp)
        };

        let now = Utc::now();
        let cache_key = Self::build_cache_key(&DayCacheKeyInput {
            schedule_json: request.schedule_json,
            group_key: request.group_key,
            day_epoch: request.day_epoch,
            address_label: request.address_label,
            options: &captured,
            template_path: &template_path_str,
            template_fingerprint: &template_fp,
            now_utc: now,
        })?;

        let timeout = Duration::from_secs(captured.render_timeout_seconds.max(5));
        let pool_cancel = self.linked_cancel(&cancel);
        let pool = self
            .get_browser_pool(&captured, request.base_data_directory, pool_cancel.token())
            .await?;
        drop(pool_cancel);

        let job = PoolRenderJob {
            pool,
            schedule_json: request.schedule_json.to_owned(),
            group_key: request.group_key.map(ToOwned::to_owned),
            day_epoch: request.day_epoch,
            address_label: request.address_label.to_owned(),
            options: captured,
            static_html,
            template_path: PathBuf::from(template_path_str),
        };

        self.queue
            .render(&cache_key, timeout, cancel, move |deadline| async move {
                render_with_page_recovery(deadline.clone(), || {
                    let j = job.clone();
                    let tok = deadline.clone();
                    async move { render_day_via_pool(&j, tok).await }
                })
                .await
            })
            .await
    }

    pub async fn render_all_groups(
        &self,
        schedule_json: &str,
        day_epoch: i64,
        options: &DayRenderOptions,
        base_data_directory: &Path,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        self.render_request(
            &DayRenderRequest {
                schedule_json,
                group_key: None,
                day_epoch,
                address_label: "",
                options,
                base_data_directory,
            },
            cancel,
        )
        .await
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.queue.shutdown().await;
        let _guard = self.pool_lock.lock().await;
        let existing = self.pool.lock().take();
        if let Some(pool) = existing {
            pool.shutdown().await;
        }
    }

    /// Resolves static preset or custom HTML if configured, else `None` for built-in templates.
    #[must_use]
    pub fn resolve_static_template_html(options: &DayRenderOptions) -> Option<String> {
        if let Some(preset_html) =
            ScheduleImageTemplatePresets::try_get_html(Some(&options.schedule_image_template_id))
        {
            return Some(preset_html.to_owned());
        }
        if ScheduleImageTemplates::normalize_id(Some(&options.schedule_image_template_id))
            == "custom"
        {
            return Some(
                options
                    .custom_image_template_html
                    .clone()
                    .unwrap_or_default(),
            );
        }
        None
    }

    /// Extracts `{ group: [48 changes] }` for `window.__SCHEDULE_CHANGES__` injection.
    #[must_use]
    pub fn change_arrays(
        changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
    ) -> Option<BTreeMap<String, Vec<String>>> {
        let map = changes?;
        if map.is_empty() {
            return None;
        }
        Some(
            map.iter()
                .map(|(k, v)| (k.clone(), v.changes.clone()))
                .collect(),
        )
    }

    /// Computes the deterministic cache key matching `DayTemplateRenderer.BuildCacheKey`.
    pub fn build_cache_key(input: &DayCacheKeyInput<'_>) -> Result<String> {
        let image_template = ScheduleImageTemplates::get_identity(
            Some(&input.options.schedule_image_template_id),
            input.options.custom_image_template_html.as_deref(),
        )?;
        let kyiv_date = input
            .now_utc
            .with_timezone(&Kyiv)
            .format("%Y-%m-%d")
            .to_string();
        let highlight_minute = if input.options.highlight_current_time {
            input.now_utc.timestamp() / 60
        } else {
            0
        };
        let identity = serde_json::to_vec(&json!({
            "scheduleJson": input.schedule_json,
            "groupKey": input.group_key,
            "dayEpoch": input.day_epoch,
            "addressLabel": input.address_label,
            "templatePath": input.template_path,
            "templateFingerprint": input.template_fingerprint,
            "renderer": "Chromium",
            "imageTemplate": image_template,
            "ViewportWidth": input.options.viewport_width,
            "ViewportHeight": input.options.viewport_height,
            "DeviceScaleFactor": input.options.device_scale_factor,
            "TemporarySchedule": input.options.temporary_schedule,
            "HighlightCurrentTime": input.options.highlight_current_time,
            "TimeZoneId": input.options.time_zone_id,
            "changes": fingerprint_changes(input.options.schedule_changes.as_ref()),
            "changeFrame": input.options.change_frame,
            "showChangeIntervals": input.options.show_change_intervals,
            "kyivDate": kyiv_date,
            "highlightMinute": highlight_minute,
        }))?;
        Ok(hex::encode_upper(Sha256::digest(&identity)))
    }

    /// Resolves `day-groups-template.html` or `day-groups-numeric-template.html`.
    pub fn resolve_all_groups_template_path(
        options: &DayRenderOptions,
        base_directory: Option<&Path>,
    ) -> Result<PathBuf> {
        let layout = ScheduleImageTemplates::resolve_layout(
            Some(&options.schedule_image_template_id),
            options.custom_image_template_html.as_deref(),
        )?;
        let file_name = if layout == "numeric" {
            NUMERIC_ALL_GROUPS_TEMPLATE_FILE_NAME
        } else {
            ALL_GROUPS_TEMPLATE_FILE_NAME
        };
        resolve_template_in_directories(&options.template_directory, &[file_name], base_directory)
    }

    async fn get_browser_pool(
        &self,
        options: &DayRenderOptions,
        base_data_directory: &Path,
        cancel: CancellationToken,
    ) -> Result<Arc<HeadlessBrowserPool<CdpBrowser>>> {
        let _guard = self.pool_lock.lock().await;
        if self.shutdown.is_cancelled() {
            return Err(RenderError::QueueClosed);
        }
        if let Some(existing) = self.pool.lock().clone() {
            return Ok(existing);
        }
        let executable = self
            .ensure_executable_path(options, base_data_directory, cancel)
            .await?;
        let launch_timeout = Duration::from_secs(options.render_timeout_seconds.max(5));
        let pool = Arc::new(HeadlessBrowserPool::new(
            move |token| {
                let exe = executable.clone();
                Box::pin(async move { CdpBrowser::launch(&exe, launch_timeout, token).await })
            },
            1,
            Duration::from_secs(30 * 60),
            Duration::from_secs(2 * 60),
            self.concurrency,
        )?);
        *self.pool.lock() = Some(Arc::clone(&pool));
        Ok(pool)
    }

    async fn ensure_executable_path(
        &self,
        options: &DayRenderOptions,
        base_data_directory: &Path,
        cancel: CancellationToken,
    ) -> Result<PathBuf> {
        let existing_fast = self.executable_path.lock().clone();
        if let Some(existing) = existing_fast {
            let check = existing.clone();
            let exists = tokio::task::spawn_blocking(move || check.is_file())
                .await
                .unwrap_or(false);
            if exists {
                return Ok(existing);
            }
        }
        let _guard = self.executable_lock.lock().await;
        let existing_locked = self.executable_path.lock().clone();
        if let Some(existing) = existing_locked {
            let check = existing.clone();
            let exists = tokio::task::spawn_blocking(move || check.is_file())
                .await
                .unwrap_or(false);
            if exists {
                return Ok(existing);
            }
        }
        let cache_dir =
            resolve_relative_path(base_data_directory, &options.browser_cache_directory);
        let exe = BrowserCacheManager::ensure_headless_shell(&cache_dir, cancel).await?;
        *self.executable_path.lock() = Some(exe.clone());
        info!(executable = %exe.display(), "chrome-headless-shell ready for DayTemplateRenderer.");
        Ok(exe)
    }

    fn linked_cancel(&self, cancel: &CancellationToken) -> LinkedCancellationGuard {
        let child = self.shutdown.child_token();
        let src = cancel.clone();
        let dst = child.clone();
        let forwarder = tokio::spawn(async move {
            tokio::select! {
                () = src.cancelled() => dst.cancel(),
                () = dst.cancelled() => {}
            }
        });
        LinkedCancellationGuard {
            token: child,
            forwarder,
        }
    }
}

struct LinkedCancellationGuard {
    token: CancellationToken,
    forwarder: tokio::task::JoinHandle<()>,
}

impl LinkedCancellationGuard {
    fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for LinkedCancellationGuard {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

#[derive(Clone)]
struct PoolRenderJob {
    pool: Arc<HeadlessBrowserPool<CdpBrowser>>,
    schedule_json: String,
    group_key: Option<String>,
    day_epoch: i64,
    address_label: String,
    options: DayRenderOptions,
    static_html: Option<String>,
    template_path: PathBuf,
}

/// Retries a single time on a fresh page when encountering a recoverable crash/IO error
/// before the render deadline expires.
/// Mirrors `DayTemplateRenderer.RenderWithPageRecoveryAsync`.
pub async fn render_with_page_recovery<F, Fut>(
    deadline: CancellationToken,
    mut render_on_fresh_page: F,
) -> Result<Vec<u8>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<u8>>>,
{
    match render_on_fresh_page().await {
        Ok(bytes) => Ok(bytes),
        Err(err) if err.is_recoverable_render_failure() => {
            if deadline.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            warn!(error = %err, "Schedule render target closed unexpectedly; retrying once on fresh page.");
            render_on_fresh_page().await
        }
        Err(err) => Err(err),
    }
}

async fn render_day_via_pool(job: &PoolRenderJob, cancel: CancellationToken) -> Result<Vec<u8>> {
    let started = Instant::now();
    let normalized_json = normalize_schedule_json(&job.schedule_json)?;

    let viewport = ViewportParams {
        width: job.options.viewport_width.max(320),
        height: job.options.viewport_height.max(320),
        scale: job.options.device_scale_factor.max(1.0),
        timeout: Duration::from_secs(job.options.render_timeout_seconds.max(5)),
    };

    let bytes_res = if let Some(ref template_html) = job.static_html {
        let lease = job.pool.acquire_browser(cancel.clone()).await?;
        let Some(browser) = lease.browser() else {
            lease.close().await;
            return Err(RenderError::TargetClosed(
                "Pooled lease has no browser handle.".to_owned(),
            ));
        };
        let mut rendered_html = match CustomScheduleHtmlRenderer::render_with_intervals(
            template_html,
            &normalized_json,
            job.group_key.as_deref(),
            job.day_epoch,
            &job.address_label,
            job.options.schedule_changes.as_ref(),
            job.options.show_change_intervals,
        ) {
            Ok(html) => html,
            Err(err) => {
                lease.close().await;
                return Err(err);
            }
        };
        if let Some(frame) = job.options.change_frame {
            // The first stylesheet is the renderer's own DEFAULT_CSS.
            let css = format!(
                "html body{{--schedule-change-frame:{}!important}}",
                u8::from(frame)
            );
            rendered_html = rendered_html.replacen("<style>", &format!("<style>{css}"), 1);
        }
        let page_url = build_custom_template_url(
            job.group_key.as_deref(),
            job.day_epoch,
            &job.address_label,
            job.options.temporary_schedule,
            job.options.highlight_current_time,
        );
        let res =
            render_custom_on_browser(&browser, &page_url, rendered_html, viewport, &cancel).await;
        lease.close().await;
        res
    } else {
        let lease = job.pool.acquire_page(cancel.clone()).await?;
        let Some(page) = lease.page() else {
            lease.close().await;
            return Err(RenderError::TargetClosed(
                "Pooled lease has no page handle.".to_owned(),
            ));
        };
        let changes_json =
            match DayTemplateRenderer::change_arrays(job.options.schedule_changes.as_ref()) {
                Some(map) => match serde_json::to_string(&map) {
                    Ok(s) => Some(s),
                    Err(err) => {
                        lease.close().await;
                        return Err(err.into());
                    }
                },
                None => None,
            };
        let mut init_script = match build_builtin_init_script(
            &normalized_json,
            job.group_key.as_deref(),
            changes_json.as_deref(),
        ) {
            Ok(s) => s,
            Err(err) => {
                lease.close().await;
                return Err(err);
            }
        };
        init_script.push_str(if job.options.show_change_intervals {
            "window.__SHOW_CHANGE_INTERVALS__ = true;"
        } else {
            "window.__SHOW_CHANGE_INTERVALS__ = false;"
        });
        if job.options.change_frame == Some(true) {
            init_script.push_str("document.addEventListener('DOMContentLoaded',()=>document.documentElement.style.setProperty('--schedule-change-frame','1'),{once:true});");
        }
        let page_url = match job.group_key.as_deref() {
            None => {
                match build_all_groups_template_url(
                    &job.template_path,
                    &normalized_json,
                    job.day_epoch,
                ) {
                    Ok(u) => u,
                    Err(err) => {
                        lease.close().await;
                        return Err(err);
                    }
                }
            }
            Some(group) => match build_day_template_url(
                &job.template_path,
                group,
                job.day_epoch,
                "today",
                &job.address_label,
                job.options.temporary_schedule,
                job.options.highlight_current_time,
            ) {
                Ok(u) => u,
                Err(err) => {
                    lease.close().await;
                    return Err(err);
                }
            },
        };
        let builtin = BuiltinPageSpec {
            page_url: &page_url,
            init_script: &init_script,
            ready_selector: if job.group_key.is_none() {
                ALL_GROUPS_RENDER_READY_SELECTOR
            } else {
                DAY_RENDER_READY_SELECTOR
            },
            container_selector: if job.group_key.is_none() {
                ALL_GROUPS_CONTAINER_SELECTOR
            } else {
                DAY_CONTAINER_SELECTOR
            },
            viewport,
            run_render_ready_script: true,
        };
        let res = render_builtin_on_page(page, &builtin, &cancel).await;
        lease.close().await;
        res
    };

    let bytes = bytes_res?;
    info!(
        all_groups = job.group_key.is_none(),
        custom = job.static_html.is_some(),
        render_ms = started.elapsed().as_millis(),
        bytes = bytes.len(),
        "Schedule image rendered (chrome-headless-shell CDP)."
    );
    Ok(bytes)
}

#[derive(Clone, Copy)]
struct ViewportParams {
    width: u32,
    height: u32,
    scale: f64,
    timeout: Duration,
}

struct BuiltinPageSpec<'a> {
    page_url: &'a str,
    init_script: &'a str,
    ready_selector: &'a str,
    container_selector: &'a str,
    viewport: ViewportParams,
    run_render_ready_script: bool,
}

// Run in the trusted renderer after layout, without allowing scripts in user templates.
const JOIN_FRAMES: &str = concat!("(", include_str!("schedule-frames.js"), ")(document); true");

async fn render_builtin_on_page(
    page: &CdpPage,
    spec: &BuiltinPageSpec<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    let vp = spec.viewport;
    page.enable_page_and_runtime(cancel).await?;
    page.add_script_on_new_document(spec.init_script, cancel)
        .await?;
    page.set_viewport(vp.width, vp.height, vp.scale, cancel)
        .await?;
    page.navigate_and_wait_load(spec.page_url, vp.timeout, cancel)
        .await?;
    page.wait_for_visible_selector(spec.ready_selector, vp.timeout, cancel)
        .await?;
    if spec.run_render_ready_script {
        let _ = page
            .evaluate_json(RENDER_READY_SCRIPT, true, cancel)
            .await?;
    }

    let measured = page
        .evaluate_json(
            "Math.ceil(Math.max(document.body.scrollHeight, document.documentElement.scrollHeight))",
            false,
            cancel,
        )
        .await?
        .as_f64()
        .unwrap_or(0.0);
    if measured > f64::from(vp.height) {
        let max_h = vp.height.max(MAX_VIEWPORT_AUTO_EXPAND_HEIGHT);
        let new_h = ((measured as u32).saturating_add(8)).clamp(vp.height, max_h);
        page.set_viewport(vp.width, new_h, vp.scale, cancel).await?;
        let _ = page
            .evaluate_json(LAYOUT_READY_SCRIPT, true, cancel)
            .await?;
    }

    page.evaluate_json(JOIN_FRAMES, false, cancel).await?;
    let clip = page
        .measure_selector(spec.container_selector, cancel)
        .await?;
    page.capture_png(clip, cancel).await
}

async fn render_custom_on_browser(
    browser: &CdpBrowser,
    page_url: &str,
    rendered_html: String,
    vp: ViewportParams,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    let page = browser.create_isolated_page(cancel).await?;
    let outcome = async {
        page.set_viewport(vp.width, vp.height, vp.scale, cancel)
            .await?;
        page.configure_custom_sandbox(page_url, rendered_html, cancel)
            .await?;
        page.navigate_and_wait_load(page_url, vp.timeout, cancel)
            .await?;
        page.wait_for_visible_selector("body", vp.timeout, cancel)
            .await?;
        page.evaluate_json(JOIN_FRAMES, false, cancel).await?;
        let dims_val = page
            .evaluate_json(CUSTOM_DIMENSIONS_SCRIPT, false, cancel)
            .await?;
        let dims: Vec<f64> = dims_val
            .as_array()
            .map(|arr| arr.iter().map(|v| v.as_f64().unwrap_or(f64::NAN)).collect())
            .unwrap_or_default();
        let clip = validate_custom_document_dimensions(&dims, vp.scale)?;
        page.capture_png(Some(clip), cancel).await
    }
    .await;
    page.close_target().await;
    outcome
}

type WebAppBrowserPoolSlot = Option<(PathBuf, Arc<HeadlessBrowserPool<CdpBrowser>>)>;

/// WebApp-side schedule PNG renderer using [`ScheduleImageRenderQueue`] + [`BrowserRenderLifecycle`]
/// and `chrome-headless-shell` CDP.
///
/// Mirrors `ScheduleImageRenderer.cs` + `ChromiumScheduleImageRenderer.cs`.
pub struct ScheduleImageRenderer {
    queue: Arc<ScheduleImageRenderQueue>,
    clock: Arc<dyn RenderClock>,
    resolved_chrome: Arc<Mutex<Option<(PathBuf, PathBuf)>>>,
    pool: Arc<Mutex<WebAppBrowserPoolSlot>>,
    pool_lock: Arc<AsyncMutex<()>>,
    shutdown: CancellationToken,
}

impl ScheduleImageRenderer {
    pub fn new(clock: Option<Arc<dyn RenderClock>>) -> Result<Self> {
        let clock_ref = clock.unwrap_or_else(|| Arc::new(crate::queue::SystemRenderClock));
        let queue = Arc::new(ScheduleImageRenderQueue::new(
            Some(Arc::clone(&clock_ref)),
            2,
            8,
            64,
            32 * 1024 * 1024,
            Duration::from_secs(30),
        )?);
        Ok(Self {
            queue,
            clock: clock_ref,
            resolved_chrome: Arc::new(Mutex::new(None)),
            pool: Arc::new(Mutex::new(None)),
            pool_lock: Arc::new(AsyncMutex::new(())),
            shutdown: CancellationToken::new(),
        })
    }

    pub async fn render(
        &self,
        request: &WebAppRenderRequest<'_>,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        if request.schedule_json.trim().is_empty() {
            return Err(RenderError::InvalidOption(
                "Schedule JSON is empty.".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        if self.shutdown.is_cancelled() {
            return Err(RenderError::QueueClosed);
        }

        let captured = request.options.clone();
        let json_for_path = request.schedule_json.to_owned();
        let template_path = tokio::task::spawn_blocking(move || {
            resolve_day_template_path(
                &captured.template_directory,
                &captured.template_file_name,
                &json_for_path,
                captured.data_directory.as_deref(),
            )
        })
        .await
        .map_err(|err| RenderError::Io(std::io::Error::other(err)))??;

        let fp = TemplateAssetFingerprintCache::get_fingerprint(&template_path).await?;
        let now = self.clock.now_utc();
        let cache_key = Self::build_cache_key(&WebAppCacheKeyInput {
            schedule_json: request.schedule_json,
            group_key: request.group_key,
            day_epoch: request.day_epoch,
            day_selector: request.day_selector,
            address_label: request.address_label,
            options: request.options,
            template_file_path: &template_path.to_string_lossy(),
            template_fingerprint: &fp,
            now_utc: now,
        })?;

        let opts_owned = request.options.clone();
        let json_owned = request.schedule_json.to_owned();
        let group_owned = request.group_key.to_owned();
        let day_epoch = request.day_epoch;
        let day_sel_owned = request.day_selector.to_owned();
        let addr_owned = request.address_label.to_owned();
        let resolved_chrome = Arc::clone(&self.resolved_chrome);
        let pool_slot = Arc::clone(&self.pool);
        let pool_lock = Arc::clone(&self.pool_lock);
        let renderer_shutdown = self.shutdown.clone();

        self.queue
            .render(&cache_key, cancel, move |shutdown| async move {
                let base_dir = opts_owned
                    .data_directory
                    .clone()
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                let cache_dir =
                    resolve_relative_path(&base_dir, &opts_owned.browser_cache_directory);
                let render_timeout = Duration::from_secs(opts_owned.render_timeout_seconds.max(5));

                BrowserRenderLifecycle::run(
                    move |install_token| {
                        let cache_dir = cache_dir.clone();
                        let resolved = Arc::clone(&resolved_chrome);
                        async move {
                            let known = resolved.lock().clone();
                            if let Some((known_dir, known_exe)) = known {
                                if known_dir == cache_dir {
                                    let check = known_exe.clone();
                                    let exists =
                                        tokio::task::spawn_blocking(move || check.is_file())
                                            .await
                                            .unwrap_or(false);
                                    if exists {
                                        return Ok(known_exe.to_string_lossy().into_owned());
                                    }
                                }
                            }
                            let exe = BrowserCacheManager::ensure_headless_shell(
                                &cache_dir,
                                install_token,
                            )
                            .await?;
                            *resolved.lock() = Some((cache_dir, exe.clone()));
                            Ok(exe.to_string_lossy().into_owned())
                        }
                    },
                    move |executable_str, render_token| async move {
                        let exe = PathBuf::from(executable_str);
                        let pool = {
                            let _guard = tokio::select! {
                                () = render_token.cancelled() => return Err(RenderError::Cancelled),
                                g = pool_lock.lock() => g,
                            };
                            if renderer_shutdown.is_cancelled() {
                                return Err(RenderError::QueueClosed);
                            }
                            let existing = pool_slot.lock().clone();
                            match existing {
                                Some((ref known_exe, ref known_pool)) if *known_exe == exe => {
                                    Arc::clone(known_pool)
                                }
                                prev => {
                                    if let Some((_, old_pool)) = prev {
                                        old_pool.shutdown().await;
                                    }
                                    let exe_for_factory = exe.clone();
                                    let new_pool = Arc::new(HeadlessBrowserPool::new(
                                        move |token| {
                                            let launch_exe = exe_for_factory.clone();
                                            Box::pin(async move {
                                                CdpBrowser::launch(
                                                    &launch_exe,
                                                    render_timeout,
                                                    token,
                                                )
                                                .await
                                            })
                                        },
                                        0,
                                        Duration::from_secs(10 * 60),
                                        Duration::from_secs(2 * 60),
                                        1,
                                    )?);
                                    *pool_slot.lock() =
                                        Some((exe.clone(), Arc::clone(&new_pool)));
                                    new_pool
                                }
                            }
                        };

                        let normalized = normalize_schedule_json(&json_owned)?;
                        let init_script =
                            build_builtin_init_script(&normalized, Some(&group_owned), None)?;
                        let normalized_day = if day_sel_owned.eq_ignore_ascii_case("tomorrow") {
                            "tomorrow"
                        } else {
                            "today"
                        };
                        let page_url = build_day_template_url(
                            &template_path,
                            &group_owned,
                            day_epoch,
                            normalized_day,
                            &addr_owned,
                            opts_owned.temporary_schedule,
                            opts_owned.highlight_current_time,
                        )?;
                        let vp = ViewportParams {
                            width: opts_owned.viewport_width.max(320),
                            height: opts_owned.viewport_height.max(320),
                            scale: opts_owned.device_scale_factor.max(1.0),
                            timeout: render_timeout,
                        };

                        render_with_page_recovery(render_token.clone(), || {
                            let pool = Arc::clone(&pool);
                            let page_url = page_url.clone();
                            let init_script = init_script.clone();
                            let token = render_token.clone();
                            async move {
                                let lease = pool.acquire_page(token.clone()).await?;
                                let Some(page) = lease.page() else {
                                    lease.close().await;
                                    return Err(RenderError::TargetClosed(
                                        "Pooled lease has no page handle.".to_owned(),
                                    ));
                                };
                                let spec = BuiltinPageSpec {
                                    page_url: &page_url,
                                    init_script: &init_script,
                                    ready_selector: DAY_RENDER_READY_SELECTOR,
                                    container_selector: DAY_CONTAINER_SELECTOR,
                                    viewport: vp,
                                    run_render_ready_script: true,
                                };
                                let out = render_builtin_on_page(page, &spec, &token).await;
                                lease.close().await;
                                out
                            }
                        })
                        .await
                    },
                    render_timeout,
                    shutdown,
                )
                .await
            })
            .await
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.queue.shutdown().await;
        let _guard = self.pool_lock.lock().await;
        let existing = self.pool.lock().take();
        if let Some((_, pool)) = existing {
            pool.shutdown().await;
        }
    }

    /// Computes WebApp cache identity matching `ScheduleImageRenderer.BuildCacheKey`.
    pub fn build_cache_key(input: &WebAppCacheKeyInput<'_>) -> Result<String> {
        let highlight_minute = if input.options.highlight_current_time {
            input.now_utc.timestamp() / 60
        } else {
            0
        };
        let identity = serde_json::to_vec(&json!({
            "scheduleJson": input.schedule_json,
            "groupKey": input.group_key,
            "dayEpoch": input.day_epoch,
            "daySelector": input.day_selector,
            "addressLabel": input.address_label,
            "renderer": "Chromium",
            "ViewportWidth": input.options.viewport_width,
            "ViewportHeight": input.options.viewport_height,
            "DeviceScaleFactor": input.options.device_scale_factor,
            "TemporarySchedule": input.options.temporary_schedule,
            "HighlightCurrentTime": input.options.highlight_current_time,
            "TimeZoneId": input.options.time_zone_id,
            "templateFilePath": input.template_file_path,
            "templateFingerprint": input.template_fingerprint,
            "highlightMinute": highlight_minute,
        }))?;
        Ok(hex::encode_upper(Sha256::digest(&identity)))
    }
}

/// Snapshot generator renderer reusing a single `chrome-headless-shell` instance per CLI run.
/// Mirrors `DTEK.ScheduleSnapshotGenerator/Services/ChromiumSnapshotRenderer.cs`.
pub struct ChromiumSnapshotRenderer {
    executable_path: PathBuf,
    options: SnapshotRenderOptions,
    browser: AsyncMutex<Option<Arc<CdpBrowser>>>,
}

impl ChromiumSnapshotRenderer {
    #[must_use]
    pub fn new(executable_path: PathBuf, options: SnapshotRenderOptions) -> Self {
        Self {
            executable_path,
            options,
            browser: AsyncMutex::new(None),
        }
    }

    pub async fn render(
        &self,
        request: &SnapshotRenderRequest,
        template_file_path: &Path,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let day_param = if request.is_tomorrow {
            "tomorrow"
        } else {
            "today"
        };
        let page_url = build_day_template_url(
            template_file_path,
            &request.group_key,
            request.day_epoch,
            day_param,
            "",
            true,
            false,
        )?;
        let normalized = normalize_schedule_json(&request.schedule_json)?;
        let init_script = build_builtin_init_script(&normalized, Some(&request.group_key), None)?;
        self.render_page(
            &page_url,
            &init_script,
            DAY_RENDER_READY_SELECTOR,
            DAY_CONTAINER_SELECTOR,
            cancel,
        )
        .await
    }

    pub async fn render_all_groups(
        &self,
        request: &SnapshotRenderRequest,
        template_file_path: &Path,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let day_param = if request.is_tomorrow {
            "tomorrow"
        } else {
            "today"
        };
        let base_url = file_url_from_path(template_file_path)?;
        let page_url = format!(
            "{base_url}?day={}",
            utf8_percent_encode(day_param, URI_DATA_ENCODE_SET)
        );
        let normalized = normalize_schedule_json(&request.schedule_json)?;
        let init_script = build_builtin_init_script(&normalized, None, None)?;
        self.render_page(
            &page_url,
            &init_script,
            SNAPSHOT_ALL_GROUPS_RENDER_READY_SELECTOR,
            ALL_GROUPS_CONTAINER_SELECTOR,
            cancel,
        )
        .await
    }

    pub async fn shutdown(&self) {
        let mut guard = self.browser.lock().await;
        if let Some(browser) = guard.take() {
            browser.shutdown().await;
        }
    }

    async fn render_page(
        &self,
        page_url: &str,
        init_script: &str,
        ready_selector: &str,
        container_selector: &str,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let timeout = Duration::from_secs(self.options.render_timeout_seconds.max(5));
        let browser = self.get_or_launch_browser(timeout, cancel.clone()).await?;
        let page = browser.create_page(&cancel).await?;
        let spec = BuiltinPageSpec {
            page_url,
            init_script,
            ready_selector,
            container_selector,
            viewport: ViewportParams {
                width: self.options.viewport_width.max(320),
                height: self.options.viewport_height.max(320),
                scale: self.options.device_scale_factor.max(1.0),
                timeout,
            },
            run_render_ready_script: true,
        };
        let res = render_builtin_on_page(&page, &spec, &cancel).await;
        page.close_target().await;
        res
    }

    async fn get_or_launch_browser(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Arc<CdpBrowser>> {
        let mut guard = self.browser.lock().await;
        if let Some(existing) = guard.as_ref() {
            if existing.is_connected() {
                return Ok(Arc::clone(existing));
            }
        }
        let launched = CdpBrowser::launch(&self.executable_path, timeout, cancel).await?;
        *guard = Some(Arc::clone(&launched));
        Ok(launched)
    }

    /// Resolves the individual day template path for a snapshot region (`mykolaiv_obl` -> Mykolaiv template).
    pub fn resolve_day_template_path(
        &self,
        region_id: &str,
        base_directory: Option<&Path>,
    ) -> Result<PathBuf> {
        let default_file = if self.options.template_file_name.trim().is_empty() {
            "day-template.html"
        } else {
            self.options.template_file_name.trim()
        };
        let mut requested = Vec::with_capacity(2);
        if region_id.eq_ignore_ascii_case(MYKOLAIV_REGION_ID) {
            requested.push(MYKOLAIV_TEMPLATE_FILE_NAME);
        }
        requested.push(default_file);
        resolve_template_in_directories(
            &self.options.template_directory,
            &requested,
            base_directory,
        )
    }

    /// Resolves `day-groups-template.html` for snapshot all-groups rendering.
    pub fn resolve_all_groups_template_path(
        &self,
        base_directory: Option<&Path>,
    ) -> Result<PathBuf> {
        resolve_template_in_directories(
            &self.options.template_directory,
            &[ALL_GROUPS_TEMPLATE_FILE_NAME],
            base_directory,
        )
    }
}

/// Converts a filesystem path into a canonical `file://` URI string.
pub fn file_url_from_path(path: &Path) -> Result<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Url::from_file_path(&abs)
        .map(|u| u.to_string())
        .map_err(|()| {
            RenderError::InvalidOption(format!(
                "Could not convert template path '{}' to a file:// URL.",
                abs.display()
            ))
        })
}

/// Builds the `file://` URL with query parameters for single-group day templates.
pub fn build_day_template_url(
    template_file_path: &Path,
    group_key: &str,
    day_epoch: i64,
    day_selector: &str,
    address_label: &str,
    temporary_schedule: bool,
    highlight_current_time: bool,
) -> Result<String> {
    let base = file_url_from_path(template_file_path)?;
    Ok(format!(
        "{base}?day={}&address={}&temporary={}&highlightCurrentTime={}&gpv={}&dayEpoch={day_epoch}",
        utf8_percent_encode(day_selector, URI_DATA_ENCODE_SET),
        utf8_percent_encode(address_label, URI_DATA_ENCODE_SET),
        if temporary_schedule { "1" } else { "0" },
        if highlight_current_time { "1" } else { "0" },
        utf8_percent_encode(group_key, URI_DATA_ENCODE_SET),
    ))
}

/// Builds the `file://` URL with pinned `dayEpoch` and `day=today|tomorrow` fallback for all-groups templates.
pub fn build_all_groups_template_url(
    template_file_path: &Path,
    schedule_json: &str,
    day_epoch: i64,
) -> Result<String> {
    let base = file_url_from_path(template_file_path)?;
    let day = resolve_day_param(schedule_json, day_epoch);
    Ok(format!("{base}?day={day}&dayEpoch={day_epoch}"))
}

/// Builds the synthetic `https://schedule-template.invalid/render?...` URL intercepted by `Fetch.enable`.
#[must_use]
pub fn build_custom_template_url(
    group_key: Option<&str>,
    day_epoch: i64,
    address_label: &str,
    temporary_schedule: bool,
    highlight_current_time: bool,
) -> String {
    format!(
        "{CUSTOM_TEMPLATE_ORIGIN}/render?dayEpoch={day_epoch}&gpv={}&address={}&allGroups={}&temporary={}&highlightCurrentTime={}",
        utf8_percent_encode(group_key.unwrap_or(""), URI_DATA_ENCODE_SET),
        utf8_percent_encode(address_label, URI_DATA_ENCODE_SET),
        if group_key.is_none() { "1" } else { "0" },
        if temporary_schedule { "1" } else { "0" },
        if highlight_current_time { "1" } else { "0" },
    )
}

#[must_use]
pub fn resolve_day_param(schedule_json: &str, day_epoch: i64) -> &'static str {
    let Ok(val) = serde_json::from_str::<Value>(schedule_json) else {
        return "today";
    };
    let Some(today_node) = val.get("fact").and_then(|f| f.get("today")) else {
        return "today";
    };
    let today_epoch = match today_node {
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    if today_epoch > 0 && day_epoch != today_epoch {
        "tomorrow"
    } else {
        "today"
    }
}

pub fn resolve_day_template_path(
    template_directory: &str,
    template_file_name: &str,
    schedule_json: &str,
    base_directory: Option<&Path>,
) -> Result<PathBuf> {
    let default_file = if template_file_name.trim().is_empty() {
        "day-template.html"
    } else {
        template_file_name.trim()
    };
    let mut requested = Vec::with_capacity(2);
    if is_mykolaiv_schedule(schedule_json) {
        requested.push(MYKOLAIV_TEMPLATE_FILE_NAME);
    }
    requested.push(default_file);
    resolve_template_in_directories(template_directory, &requested, base_directory)
}

fn is_mykolaiv_schedule(schedule_json: &str) -> bool {
    if schedule_json.trim().is_empty() {
        return false;
    }
    let Ok(doc) = serde_json::from_str::<Value>(schedule_json) else {
        return false;
    };
    doc.get("regionId")
        .and_then(Value::as_str)
        .is_some_and(|id| id.trim().eq_ignore_ascii_case(MYKOLAIV_REGION_ID))
}

fn resolve_template_in_directories(
    configured_dir: &str,
    requested_files: &[&str],
    base_directory: Option<&Path>,
) -> Result<PathBuf> {
    let configured = if configured_dir.trim().is_empty() {
        "templates/html"
    } else {
        configured_dir.trim()
    };
    let base = base_directory
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let mut dirs = Vec::new();
    let cfg_path = PathBuf::from(configured);
    if cfg_path.is_absolute() {
        dirs.push(cfg_path);
    } else {
        dirs.push(base.join(configured));
        if let Ok(cwd) = std::env::current_dir() {
            dirs.push(cwd.join(configured));
        }
    }
    for rel in [
        "templates/html",
        "../templates/html",
        "../../templates/html",
        "../../../templates/html",
    ] {
        dirs.push(base.join(rel));
    }

    let mut seen = HashSet::new();
    let mut checked = Vec::new();
    for dir in dirs {
        let key = dir.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        for file_name in requested_files {
            let candidate = dir.join(file_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        checked.push(dir.display().to_string());
    }
    Err(RenderError::TemplateNotFound(format!(
        "Template files '{}' were not found. Checked directories: {}",
        requested_files.join("', '"),
        checked.join(", ")
    )))
}

fn resolve_relative_path(base_directory: &Path, path: &str) -> PathBuf {
    let candidate = PathBuf::from(path);
    if candidate.is_absolute() {
        candidate
    } else {
        base_directory.join(candidate)
    }
}
