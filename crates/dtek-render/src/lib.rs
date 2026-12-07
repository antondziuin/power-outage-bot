//! Schedule HTML/CSS template validation, preset/concept/markup rendering, WebApp preview catalog,
//! and `chrome-headless-shell` CDP rendering pool and queues (ADR-003, ADR-006).

pub mod browser_cache;
pub mod cdp;
pub mod changes;
pub mod concept_renderer;
pub mod custom_renderer;
pub mod error;
pub mod fingerprint;
pub mod icons;
pub mod markup_renderer;
pub mod pool;
pub mod preview_catalog;
pub mod queue;
pub mod renderer;
pub mod styles;
pub mod templates;
pub mod validator;

pub use browser_cache::{
    ActiveProcessProbe, BrowserCacheEntry, BrowserCacheLock, BrowserCacheManager,
    BrowserCacheReport,
};
pub use cdp::{
    build_builtin_init_script, build_custom_fulfill_params, build_fail_request_params,
    build_launch_args, create_custom_template_clip, decide_custom_fetch, normalize_schedule_json,
    parse_cdp_message, parse_devtools_ws_url, validate_custom_document_dimensions, CaptureClip,
    CdpBrowser, CdpCommand, CdpEvent, CdpIncomingMessage, CdpPage, CdpProtocolError,
    CustomFetchDecision, CUSTOM_TEMPLATE_CSP, CUSTOM_TEMPLATE_ORIGIN, MAX_CUSTOM_TEMPLATE_HEIGHT,
    MAX_CUSTOM_TEMPLATE_PIXELS, MAX_CUSTOM_TEMPLATE_WIDTH,
};
pub use changes::{
    cell_change, cell_change_classes, change_kind_between, change_legend_html,
    changes_from_summaries, compare_halves, decode_halves, encode_halves, fingerprint_changes,
    half_change_classes, halves_from_summary, ScheduleDayChanges,
};
pub use concept_renderer::ScheduleConceptHtmlRenderer;
pub use custom_renderer::{
    append_interval_row, build_intervals, build_weekdays, format_ukrainian_date,
    format_ukrainian_weekday, hour_change, html_encode, interval_label, label_room, merge_states,
    slot_html, CustomScheduleHtmlRenderer, STANDARD_CORNER_HEADER,
};
pub use error::{RenderError, Result};
pub use fingerprint::TemplateAssetFingerprintCache;
pub use icons::ScheduleStateIcons;
pub use markup_renderer::{MarkupGroup, ScheduleMarkupRenderer};
pub use pool::{BrowserBackend, HeadlessBrowserPool, PooledPage, PooledPageLease};
pub use preview_catalog::{
    PreviewCatalogOptions, PreviewSubscriptionInfo, ScheduleTemplatePreview,
    ScheduleTemplatePreviewCatalog,
};
pub use queue::{
    BrowserRenderLifecycle, DayImageRenderQueue, RenderClock, ScheduleImageRenderQueue,
    SystemRenderClock,
};
pub use renderer::{
    build_all_groups_template_url, build_custom_template_url, build_day_template_url,
    file_url_from_path, render_with_page_recovery, resolve_day_param, resolve_day_template_path,
    ChromiumSnapshotRenderer, DayCacheKeyInput, DayRenderOptions, DayRenderRequest,
    DayTemplateRenderer, DayTemplateRendererConfig, ScheduleImageRenderer, SnapshotRenderOptions,
    SnapshotRenderRequest, WebAppCacheKeyInput, WebAppRenderOptions, WebAppRenderRequest,
    ALL_GROUPS_CONTAINER_SELECTOR, DAY_CONTAINER_SELECTOR,
};
pub use styles::DEFAULT_CSS;
pub use templates::{
    ScheduleImageTemplatePreset, ScheduleImageTemplatePresets, ScheduleImageTemplates,
};
pub use validator::ScheduleHtmlTemplateValidator;
