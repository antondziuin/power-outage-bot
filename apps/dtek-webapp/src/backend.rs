use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Serialize;

use dtek_storage::SubscriptionPostSettingsInfo;

/// Result of resolving an address into one or more outage lines/groups.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AddressLineDto {
    pub id: String,
    pub label: String,
    pub group_key: String,
    pub group_label: String,
}

#[derive(Debug, Clone, Default)]
pub struct AddressGroupResolution {
    pub resolved: bool,
    pub group_key: String,
    pub group_label: String,
    pub lines: Vec<AddressLineDto>,
    pub error: String,
}

/// Errors produced by catalog/address lookups mapped by the WebApp error pipeline.
#[derive(Debug, Clone)]
pub enum CatalogError {
    /// Upstream DTEK source unavailable -> 503 RFC 7807 with `Retry-After`.
    DtekSourceUnavailable { retry_after_seconds: u64 },
    /// Central Data API unavailable -> 503 RFC 7807 with `Retry-After` and `code`.
    DataApiUnavailable {
        code: String,
        retry_after_seconds: u64,
    },
    /// Non-503 upstream failure -> 502 Bad Gateway ProblemDetails.
    BadGateway(String),
}

/// Backend interface for region catalog & address-to-group resolution
/// (Data API + Mykolaiv HTTP + ADR-002 pluggable direct scraping hook).
#[async_trait]
pub trait AddressCatalogBackend: Send + Sync {
    async fn fetch_city_candidates(
        &self,
        region_id: &str,
        source_url: &str,
    ) -> Result<Vec<String>, CatalogError>;

    async fn fetch_street_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        include_city: bool,
        city: &str,
    ) -> Result<Vec<String>, CatalogError>;

    async fn fetch_house_candidates(
        &self,
        region_id: &str,
        source_url: &str,
        include_city: bool,
        city: &str,
        street: &str,
    ) -> Result<Vec<String>, CatalogError>;

    async fn resolve_address_group(
        &self,
        region_id: &str,
        source_url: &str,
        include_city: bool,
        city: &str,
        street: &str,
        house: &str,
    ) -> Result<AddressGroupResolution, CatalogError>;

    async fn fetch_group_candidates(
        &self,
        region_id: &str,
        source_url: &str,
    ) -> Result<Vec<String>, CatalogError>;
}

/// Errors from schedule image rendering (`GET /{p}/schedule-image`).
#[derive(Debug, Clone)]
pub enum ImageRenderError {
    /// Queue full -> 503 ProblemDetails + `Retry-After: 5`.
    Busy,
    /// Render failure -> 502 ProblemDetails.
    Failed(String),
}

/// Backend interface for rendering a schedule day PNG via `dtek-render` (`chrome-headless-shell`).
#[async_trait]
pub trait ScheduleImageBackend: Send + Sync {
    async fn render_day_png(
        &self,
        normalized_schedule_json: &str,
        group_key: &str,
        day_epoch: i64,
        day_selector: &str,
        address_label: &str,
    ) -> Result<Vec<u8>, ImageRenderError>;
}

/// Preview entry returned by `/post-settings`, `/template-editor/catalog`, and `/template-editor/subscription`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleTemplatePreviewItem {
    pub id: String,
    pub label: String,
    pub description: String,
    pub html: String,
    pub preview_html: Option<String>,
    pub preview_width: Option<i32>,
    pub preview_height: Option<i32>,
}

/// Backend interface wrapping `dtek-render`'s template validator & preview catalog.
#[async_trait]
pub trait TemplateCatalogBackend: Send + Sync {
    fn default_css(&self) -> &str;
    fn normalize_template_id(&self, raw: Option<&str>) -> String;
    fn validate_and_normalize_html(&self, html: &str) -> Result<String, String>;
    async fn build_preview_catalog(
        &self,
        info: &SubscriptionPostSettingsInfo,
    ) -> Vec<ScheduleTemplatePreviewItem>;
    fn is_retired(&self, preset_id: &str, info: &SubscriptionPostSettingsInfo) -> bool;
    fn unsuitable_for(
        &self,
        catalog: &[ScheduleTemplatePreviewItem],
        info: &SubscriptionPostSettingsInfo,
        group_count: Option<usize>,
    ) -> Vec<String>;
}

/// Usage metrics returned by GPT template assistant status & error/success payloads.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantUsageDto {
    pub daily_limit: i32,
    pub used_tokens: i64,
    pub remaining_tokens: i64,
    pub resets_at: DateTime<Utc>,
}

/// Status response for `GET /{p}/template-editor/assistant/status`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantStatusDto {
    pub enabled: bool,
    pub authenticated: bool,
    pub daily_limit: i32,
    pub used_tokens: i64,
    pub remaining_tokens: i64,
    pub resets_at: DateTime<Utc>,
}

/// Reply response for `POST /{p}/template-editor/assistant`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantReplyDto {
    pub message: String,
    pub html: String,
    pub usage: AssistantUsageDto,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
}

/// Error returned by `TemplateAssistantBackend`.
#[derive(Debug, Clone)]
pub enum AssistantError {
    Api {
        status_code: u16,
        code: String,
        message: String,
        usage: Option<AssistantUsageDto>,
    },
    StorageUnavailable,
}

/// Backend interface wrapping `dtek-ai::TemplateAssistantService`.
#[async_trait]
pub trait TemplateAssistantBackend: Send + Sync {
    async fn status(&self, user_id: Option<i64>) -> Result<AssistantStatusDto, AssistantError>;
    async fn generate(
        &self,
        user_id: i64,
        prompt: &str,
        html: &str,
        scope: &str,
    ) -> Result<AssistantReplyDto, AssistantError>;
}
