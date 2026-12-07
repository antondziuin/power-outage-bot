use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use dtek_ai::{
    AssistantError as AiAssistantError, TemplateAssistantConfig, TemplateAssistantInput,
    TemplateAssistantService, TemplateAssistantUsageSnapshot,
};
use dtek_core::auth::{
    InitDataValidationConfig, TelegramWebAppInitDataValidator, TelegramWebAppLaunchToken,
};
use dtek_core::config::{
    TelegramAddressWebAppOptions, TelegramWebAppAuthOptions, TemplateAssistantOptions,
};
use dtek_net::{
    AddressCollector, AddressGroupRequest, CollectorError, CompositeAddressCollector,
    DataApiAddressClient, DtekRequestCoordinator, HouseCandidatesQuery, MykolaivClient,
    StreetCandidatesQuery,
};
use dtek_render::{
    PreviewCatalogOptions, PreviewSubscriptionInfo, RenderError, ScheduleHtmlTemplateValidator,
    ScheduleImageRenderer, ScheduleImageTemplates, ScheduleTemplatePreview,
    ScheduleTemplatePreviewCatalog, WebAppRenderOptions, WebAppRenderRequest, DEFAULT_CSS,
};
use dtek_storage::{
    SubscriptionPostSettingsInfo, TemplateAssistantQuotaConfig, TemplateAssistantQuotaStore,
};

use crate::backend::{
    AddressCatalogBackend, AddressGroupResolution, AddressLineDto, AssistantError,
    AssistantReplyDto, AssistantStatusDto, AssistantUsageDto, CatalogError, ImageRenderError,
    ScheduleImageBackend, ScheduleTemplatePreviewItem, TemplateAssistantBackend,
    TemplateCatalogBackend,
};
use crate::state::{AuthTokenVerifier, VerifiedLaunchIdentity};

/// RAII guard that cancels its [`CancellationToken`] when dropped (e.g., when Axum drops an
/// in-flight request future on HTTP client disconnect).
#[derive(Debug)]
pub struct CancelOnDrop(CancellationToken);

impl CancelOnDrop {
    pub fn new() -> Self {
        Self(CancellationToken::new())
    }

    pub fn token(&self) -> CancellationToken {
        self.0.clone()
    }
}

impl Default for CancelOnDrop {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Production [`AuthTokenVerifier`] backed by `dtek_core::auth` constant-time HMAC-SHA256
/// verification for both `X-Telegram-Init-Data` and `X-Telegram-Launch`.
#[derive(Clone)]
pub struct CoreAuthTokenVerifier {
    init_data_config: Option<InitDataValidationConfig>,
    launch_signing_key: Option<[u8; 32]>,
}

impl std::fmt::Debug for CoreAuthTokenVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreAuthTokenVerifier")
            .field(
                "init_data_config",
                &self.init_data_config.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "launch_signing_key",
                &self.launch_signing_key.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl CoreAuthTokenVerifier {
    pub fn from_options(options: &TelegramWebAppAuthOptions) -> Self {
        Self {
            init_data_config: options.to_init_data_config(),
            launch_signing_key: options.resolve_launch_signing_key(),
        }
    }
}

impl AuthTokenVerifier for CoreAuthTokenVerifier {
    fn has_valid_keys(&self) -> bool {
        self.init_data_config.is_some() && self.launch_signing_key.is_some()
    }

    fn validate_init_data(
        &self,
        raw: &str,
        now_utc: DateTime<Utc>,
    ) -> Option<(i64, DateTime<Utc>)> {
        let cfg = self.init_data_config.as_ref()?;
        let identity = TelegramWebAppInitDataValidator::try_validate(Some(raw), cfg, now_utc)?;
        Some((identity.user_id, identity.authenticated_at_utc))
    }

    fn validate_launch_token(
        &self,
        raw: &str,
        now_utc: DateTime<Utc>,
    ) -> Option<VerifiedLaunchIdentity> {
        let key = self.launch_signing_key.as_ref()?;
        let identity =
            TelegramWebAppLaunchToken::try_validate_with_key(Some(raw), key.as_slice(), now_utc)?;
        Some(VerifiedLaunchIdentity {
            user_id: identity.user_id,
            scope: identity.scope,
            subscription_id: identity.subscription_id,
            expires_at_utc: identity.expires_at_utc,
            launch_id: identity.launch_id,
        })
    }
}

/// Production [`ScheduleImageBackend`] backed by `dtek_render::ScheduleImageRenderer`
/// (`chrome-headless-shell` CDP only per ADR-003).
pub struct RenderScheduleImageBackend {
    renderer: Arc<ScheduleImageRenderer>,
    options: WebAppRenderOptions,
}

impl RenderScheduleImageBackend {
    pub fn new(
        renderer: Arc<ScheduleImageRenderer>,
        webapp_options: &TelegramAddressWebAppOptions,
        content_root: Option<PathBuf>,
    ) -> Self {
        let data_directory = if webapp_options.data_directory.trim().is_empty() {
            content_root
        } else {
            Some(PathBuf::from(webapp_options.data_directory.trim()))
        };
        let options = WebAppRenderOptions {
            data_directory,
            browser_cache_directory: webapp_options.browser_cache_directory.clone(),
            template_directory: webapp_options.template_directory.clone(),
            template_file_name: webapp_options.template_file_name.clone(),
            render_timeout_seconds: u64::try_from(webapp_options.render_timeout_seconds.max(5))
                .unwrap_or(45),
            viewport_width: u32::try_from(webapp_options.viewport_width.max(320)).unwrap_or(860),
            viewport_height: u32::try_from(webapp_options.viewport_height.max(320)).unwrap_or(1400),
            device_scale_factor: webapp_options.device_scale_factor.max(1.0),
            temporary_schedule: webapp_options.temporary_schedule,
            highlight_current_time: webapp_options.highlight_current_time,
            time_zone_id: webapp_options.time_zone_id.clone(),
        };
        Self { renderer, options }
    }

    pub async fn shutdown(&self) {
        self.renderer.shutdown().await;
    }
}

#[async_trait]
impl ScheduleImageBackend for RenderScheduleImageBackend {
    async fn render_day_png(
        &self,
        normalized_schedule_json: &str,
        group_key: &str,
        day_epoch: i64,
        day_selector: &str,
        address_label: &str,
    ) -> Result<Vec<u8>, ImageRenderError> {
        let req = WebAppRenderRequest {
            schedule_json: normalized_schedule_json,
            group_key,
            day_epoch,
            day_selector,
            address_label,
            options: &self.options,
        };
        let cancel = CancelOnDrop::new();
        self.renderer
            .render(&req, cancel.token())
            .await
            .map_err(|err| match err {
                RenderError::QueueBusy => ImageRenderError::Busy,
                other => ImageRenderError::Failed(other.to_string()),
            })
    }
}

/// Production [`TemplateCatalogBackend`] backed by `dtek_render::{ScheduleTemplatePreviewCatalog,
/// ScheduleHtmlTemplateValidator, ScheduleImageTemplates, DEFAULT_CSS}`.
#[derive(Debug, Clone)]
pub struct RenderTemplateCatalogBackend {
    catalog_options: PreviewCatalogOptions,
}

impl RenderTemplateCatalogBackend {
    pub fn from_options(
        webapp_options: &TelegramAddressWebAppOptions,
        content_root: Option<PathBuf>,
    ) -> Self {
        let mut catalog_options = PreviewCatalogOptions::from(webapp_options);
        if let Some(root) = content_root {
            if !PathBuf::from(&catalog_options.template_directory).is_absolute() {
                let candidate = root.join(&catalog_options.template_directory);
                if candidate.is_dir() {
                    catalog_options.base_directory = Some(root);
                }
            }
        }
        Self { catalog_options }
    }
}

fn to_preview_info(info: &SubscriptionPostSettingsInfo) -> PreviewSubscriptionInfo {
    PreviewSubscriptionInfo {
        region_id: if info.region_id.trim().is_empty() {
            None
        } else {
            Some(info.region_id.clone())
        },
        group_key: info.group_key.clone(),
        group_label: info.group_label.clone(),
        address_label: info.address_label.clone(),
        is_all_groups_subscription: info.is_all_groups_subscription,
        image_template_id: Some(info.settings.image_template_id.clone()),
    }
}

fn from_render_preview(item: ScheduleTemplatePreview) -> ScheduleTemplatePreviewItem {
    ScheduleTemplatePreviewItem {
        id: item.id,
        label: item.label,
        description: item.description,
        html: item.html,
        preview_html: item.preview_html,
        preview_width: item.preview_width,
        preview_height: item.preview_height,
    }
}

fn to_render_preview(item: &ScheduleTemplatePreviewItem) -> ScheduleTemplatePreview {
    ScheduleTemplatePreview {
        id: item.id.clone(),
        label: item.label.clone(),
        description: item.description.clone(),
        html: item.html.clone(),
        preview_html: item.preview_html.clone(),
        preview_width: item.preview_width,
        preview_height: item.preview_height,
    }
}

#[async_trait]
impl TemplateCatalogBackend for RenderTemplateCatalogBackend {
    fn default_css(&self) -> &str {
        DEFAULT_CSS
    }

    fn normalize_template_id(&self, raw: Option<&str>) -> String {
        ScheduleImageTemplates::normalize_id(raw).to_string()
    }

    fn validate_and_normalize_html(&self, html: &str) -> Result<String, String> {
        ScheduleHtmlTemplateValidator::validate_and_normalize(html).map_err(|e| e.to_string())
    }

    async fn build_preview_catalog(
        &self,
        info: &SubscriptionPostSettingsInfo,
    ) -> Vec<ScheduleTemplatePreviewItem> {
        let preview_info = to_preview_info(info);
        ScheduleTemplatePreviewCatalog::build_async(preview_info, self.catalog_options.clone())
            .await
            .into_iter()
            .map(from_render_preview)
            .collect()
    }

    fn is_retired(&self, preset_id: &str, info: &SubscriptionPostSettingsInfo) -> bool {
        ScheduleTemplatePreviewCatalog::is_retired(preset_id, &to_preview_info(info))
    }

    fn unsuitable_for(
        &self,
        catalog: &[ScheduleTemplatePreviewItem],
        info: &SubscriptionPostSettingsInfo,
        group_count: Option<usize>,
    ) -> Vec<String> {
        let converted: Vec<ScheduleTemplatePreview> =
            catalog.iter().map(to_render_preview).collect();
        ScheduleTemplatePreviewCatalog::unsuitable_for(
            &converted,
            &to_preview_info(info),
            group_count,
        )
    }
}

/// Production [`TemplateAssistantBackend`] backed by `dtek_ai::TemplateAssistantService` +
/// `dtek_storage::TemplateAssistantQuotaStore` + `dtek_render::ScheduleHtmlTemplateValidator`.
pub struct AiTemplateAssistantBackend {
    service: TemplateAssistantService,
    settings: TemplateAssistantConfig,
}

impl AiTemplateAssistantBackend {
    pub fn from_options(
        options: &TemplateAssistantOptions,
        data_directory: PathBuf,
    ) -> Result<Self, String> {
        let quota_cfg = TemplateAssistantQuotaConfig {
            data_directory,
            quota_database_file_name: options.quota_database_file_name.clone(),
            daily_token_limit: options.daily_token_limit,
            time_zone_id: options.time_zone_id.clone(),
        };
        let quota = Arc::new(TemplateAssistantQuotaStore::new(quota_cfg));
        let service =
            TemplateAssistantService::from_quota_store(quota).map_err(|e| e.to_string())?;
        Ok(Self {
            service,
            settings: TemplateAssistantConfig::from(options),
        })
    }
}

fn map_usage(u: TemplateAssistantUsageSnapshot) -> AssistantUsageDto {
    AssistantUsageDto {
        daily_limit: u.daily_limit,
        used_tokens: u.used_tokens,
        remaining_tokens: u.remaining_tokens,
        resets_at: u.resets_at,
    }
}

fn map_ai_error(err: AiAssistantError) -> AssistantError {
    match err {
        AiAssistantError::Template(te) => AssistantError::Api {
            status_code: te.status_code,
            code: te.code.to_string(),
            message: te.message,
            usage: te.usage.map(map_usage),
        },
        AiAssistantError::StorageUnavailable(_) => AssistantError::StorageUnavailable,
        AiAssistantError::Cancelled => AssistantError::Api {
            status_code: 503,
            code: "assistant_cancelled".to_string(),
            message: "Запит до GPT-помічника скасовано.".to_string(),
            usage: None,
        },
        other => {
            warn!(error = %other, "Template assistant backend error");
            AssistantError::Api {
                status_code: 503,
                code: "assistant_unavailable".to_string(),
                message: "GPT-помічник тимчасово недоступний. Спробуйте пізніше.".to_string(),
                usage: None,
            }
        }
    }
}

#[async_trait]
impl TemplateAssistantBackend for AiTemplateAssistantBackend {
    async fn status(&self, user_id: Option<i64>) -> Result<AssistantStatusDto, AssistantError> {
        let st = self
            .service
            .status(&self.settings, user_id)
            .await
            .map_err(map_ai_error)?;
        Ok(AssistantStatusDto {
            enabled: st.enabled,
            authenticated: st.authenticated,
            daily_limit: st.daily_limit,
            used_tokens: st.used_tokens,
            remaining_tokens: st.remaining_tokens,
            resets_at: st.resets_at,
        })
    }

    async fn generate(
        &self,
        user_id: i64,
        prompt: &str,
        html: &str,
        scope: &str,
    ) -> Result<AssistantReplyDto, AssistantError> {
        let input = TemplateAssistantInput {
            prompt: Some(prompt.to_string()),
            html: Some(html.to_string()),
            scope: Some(scope.to_string()),
        };
        let cancel = CancelOnDrop::new();
        let reply = self
            .service
            .generate(&self.settings, user_id, &input, cancel.token())
            .await
            .map_err(map_ai_error)?;
        Ok(AssistantReplyDto {
            message: reply.message,
            html: reply.html,
            usage: map_usage(reply.usage),
            input_tokens: reply.input_tokens,
            output_tokens: reply.output_tokens,
            total_tokens: reply.total_tokens,
        })
    }
}

/// Production [`AddressCatalogBackend`] backed by `dtek-net`'s [`AddressCollector`]
/// (`CompositeAddressCollector`: central Data API + Mykolaiv REST API + ADR-002 pluggable hook).
pub struct NetAddressCatalogBackend {
    collector: Arc<dyn AddressCollector>,
    options: TelegramAddressWebAppOptions,
}

impl NetAddressCatalogBackend {
    pub fn from_options(options: TelegramAddressWebAppOptions) -> Result<Self, String> {
        let coordinator = Arc::new(DtekRequestCoordinator::new());
        let data_api = DataApiAddressClient::create().map_err(|e| e.to_string())?;
        let mykolaiv =
            MykolaivClient::create(Some(Arc::clone(&coordinator))).map_err(|e| e.to_string())?;
        let collector: Arc<dyn AddressCollector> = Arc::new(CompositeAddressCollector::new(
            data_api,
            mykolaiv,
            coordinator,
        ));
        Ok(Self { collector, options })
    }

    pub fn with_collector(
        collector: Arc<dyn AddressCollector>,
        options: TelegramAddressWebAppOptions,
    ) -> Self {
        Self { collector, options }
    }
}

fn map_collector_error(err: CollectorError) -> CatalogError {
    match err {
        CollectorError::DataApi(api_err) => CatalogError::DataApiUnavailable {
            code: api_err.code,
            retry_after_seconds: api_err.retry_after_seconds.max(1),
        },
        CollectorError::SourceUnavailable(src_err) => {
            let secs = (src_err.retry_at_utc - Utc::now()).num_seconds();
            let retry_after = u64::try_from(secs.max(1)).unwrap_or(1);
            CatalogError::DtekSourceUnavailable {
                retry_after_seconds: retry_after,
            }
        }
        other => CatalogError::BadGateway(other.to_string()),
    }
}

#[async_trait]
impl AddressCatalogBackend for NetAddressCatalogBackend {
    async fn fetch_city_candidates(
        &self,
        region_id: &str,
        source_url: &str,
    ) -> Result<Vec<String>, CatalogError> {
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        let res = self
            .collector
            .fetch_city_candidates(region_id, source_url, &self.options, &token)
            .await
            .map_err(map_collector_error)?;
        if res.success {
            Ok(res.values)
        } else {
            Err(CatalogError::BadGateway(
                res.error
                    .unwrap_or_else(|| "Failed to load cities.".to_string()),
            ))
        }
    }

    async fn fetch_street_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        include_city: bool,
        city: &str,
    ) -> Result<Vec<String>, CatalogError> {
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        let query = StreetCandidatesQuery {
            region_id,
            source_url,
            include_city,
            city,
        };
        let res = self
            .collector
            .fetch_street_candidates(query, &self.options, &token)
            .await
            .map_err(map_collector_error)?;
        if res.success {
            Ok(res.values)
        } else {
            Err(CatalogError::BadGateway(
                res.error
                    .unwrap_or_else(|| "Failed to load streets.".to_string()),
            ))
        }
    }

    async fn fetch_house_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        include_city: bool,
        city: &str,
        street: &str,
    ) -> Result<Vec<String>, CatalogError> {
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        let query = HouseCandidatesQuery {
            region_id,
            source_url,
            include_city,
            city,
            street,
        };
        let res = self
            .collector
            .fetch_house_candidates(query, &self.options, &token)
            .await
            .map_err(map_collector_error)?;
        if res.success {
            Ok(res.houses)
        } else {
            Err(CatalogError::BadGateway(
                res.error
                    .unwrap_or_else(|| "Failed to load houses.".to_string()),
            ))
        }
    }

    async fn resolve_address_group(
        &self,
        region_id: &str,
        source_url: &str,
        include_city: bool,
        city: &str,
        street: &str,
        house: &str,
    ) -> Result<AddressGroupResolution, CatalogError> {
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        let req = AddressGroupRequest {
            region_id,
            source_url,
            include_city,
            city,
            street,
            house,
            options: &self.options,
        };
        let res = self
            .collector
            .resolve_address_group(&req, &token)
            .await
            .map_err(map_collector_error)?;
        Ok(AddressGroupResolution {
            resolved: res.resolved,
            group_key: res.group_key.unwrap_or_default(),
            group_label: res.group_label.unwrap_or_default(),
            lines: res
                .lines
                .into_iter()
                .map(|l| AddressLineDto {
                    id: l.id,
                    label: l.label,
                    group_key: l.group_key,
                    group_label: l.group_label,
                })
                .collect(),
            error: res.error.unwrap_or_default(),
        })
    }

    async fn fetch_group_candidates(
        &self,
        region_id: &str,
        source_url: &str,
    ) -> Result<Vec<String>, CatalogError> {
        let cancel = CancelOnDrop::new();
        let token = cancel.token();
        let res = self
            .collector
            .fetch_group_candidates(region_id, source_url, &self.options, &token)
            .await
            .map_err(map_collector_error)?;
        if res.success {
            Ok(res.group_keys)
        } else {
            Err(CatalogError::BadGateway(
                res.error
                    .unwrap_or_else(|| "Failed to load groups.".to_string()),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_on_drop_cancels_token_immediately() {
        let guard = CancelOnDrop::new();
        let token = guard.token();
        assert!(!token.is_cancelled());
        drop(guard);
        assert!(token.is_cancelled());
    }

    #[test]
    fn map_ai_error_hides_internal_details_on_fallback() {
        let mapped = map_ai_error(AiAssistantError::HttpClient(
            "secret-internal-tls-detail".to_string(),
        ));
        match mapped {
            AssistantError::Api {
                status_code,
                code,
                message,
                usage,
            } => {
                assert_eq!(status_code, 503);
                assert_eq!(code, "assistant_unavailable");
                assert!(!message.contains("secret-internal-tls-detail"));
                assert_eq!(
                    message,
                    "GPT-помічник тимчасово недоступний. Спробуйте пізніше."
                );
                assert!(usage.is_none());
            }
            AssistantError::StorageUnavailable => panic!("expected Api 503 error"),
        }
    }
}
