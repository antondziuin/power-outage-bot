use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};

use dtek_core::config::LoadedWebAppConfig;
use dtek_core::CoreError;
use dtek_storage::{
    PostSettingsStore, ResolvedAddressScheduleReadStore, TelegramWebAppSubscriptionOwnerStore,
    TemplateAssistantSessionStore,
};

use crate::backend::{
    AddressCatalogBackend, ScheduleImageBackend, TemplateAssistantBackend, TemplateCatalogBackend,
};
use crate::clock::Clock;
use crate::draft_store::TemplateEditorDraftStore;
use crate::rate_limit::{RateLimitConfig, WebAppRateLimiter};
use crate::region_groups::RegionGroupCatalog;

/// Verified Telegram launch capability identity (`TelegramWebAppLaunchIdentity`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedLaunchIdentity {
    pub user_id: i64,
    pub scope: String,
    pub subscription_id: String,
    pub expires_at_utc: DateTime<Utc>,
    pub launch_id: String,
}

/// Trait abstracting Telegram `initData` and bot-issued `launch` token verification
/// (wired to `dtek_core::auth` in production).
pub trait AuthTokenVerifier: Send + Sync {
    fn has_valid_keys(&self) -> bool;
    fn validate_init_data(&self, raw: &str, now_utc: DateTime<Utc>)
        -> Option<(i64, DateTime<Utc>)>;
    fn validate_launch_token(
        &self,
        raw: &str,
        now_utc: DateTime<Utc>,
    ) -> Option<VerifiedLaunchIdentity>;
}

/// Runtime configuration for `dtek-webapp` (mapped from `dtek_core::config::LoadedWebAppConfig`).
#[derive(Debug, Clone)]
pub struct WebAppRuntimeConfig {
    pub api_path_prefix: String,
    pub environment_name: String,
    pub auth_enabled: bool,
    pub data_directory: PathBuf,
    pub state_database_file_name: String,
    pub resolved_schedule_database_file_name: String,
    pub data_api_enabled: bool,
    pub restrict_history_database_paths: bool,
    pub time_zone_id: String,
    pub region_sources: BTreeMap<String, String>,
    pub region_affiliations: BTreeMap<String, String>,
    pub regions_without_city: Vec<String>,
    pub wwwroot_dir: PathBuf,
    pub rate_limit: RateLimitConfig,
}

impl WebAppRuntimeConfig {
    /// Builds runtime configuration from `.NET`-layered [`LoadedWebAppConfig`] including
    /// `TelegramWebAppRateLimit` binding and forced `restrict_history_database_paths` under auth.
    pub fn from_loaded(
        loaded: &LoadedWebAppConfig,
        wwwroot_dir: PathBuf,
    ) -> Result<Self, CoreError> {
        let mut rate_limit = RateLimitConfig::default();
        if let Some(rl) = loaded.raw.section("TelegramWebAppRateLimit") {
            rl.bind_bool("Enabled", &mut rate_limit.enabled)?;
            let mut rpm = i32::try_from(rate_limit.requests_per_minute).unwrap_or(120);
            rl.bind_i32("RequestsPerMinute", &mut rpm)?;
            rate_limit.requests_per_minute = u32::try_from(rpm.clamp(1, 60_000)).unwrap_or(120);

            let mut up_rpm = i32::try_from(rate_limit.upstream_requests_per_minute).unwrap_or(30);
            rl.bind_i32("UpstreamRequestsPerMinute", &mut up_rpm)?;
            rate_limit.upstream_requests_per_minute =
                u32::try_from(up_rpm.clamp(1, 60_000)).unwrap_or(30);
        }

        let data_dir = if loaded.webapp.data_directory.trim().is_empty() {
            crate::server::default_data_directory()
        } else {
            PathBuf::from(loaded.webapp.data_directory.trim())
        };

        Ok(Self {
            api_path_prefix: loaded.webapp.api_path_prefix.clone(),
            environment_name: loaded.environment.as_str().to_string(),
            auth_enabled: loaded.auth.enabled,
            data_directory: data_dir,
            state_database_file_name: loaded.webapp.state_database_file_name.clone(),
            resolved_schedule_database_file_name: loaded
                .webapp
                .resolved_address_schedule_database_file_name
                .clone(),
            data_api_enabled: loaded.webapp.data_api_enabled,
            restrict_history_database_paths: loaded.webapp.restrict_history_database_paths
                || loaded.auth.enabled,
            time_zone_id: loaded.webapp.time_zone_id.clone(),
            region_sources: loaded.webapp.region_sources.clone(),
            region_affiliations: loaded.webapp.region_affiliations.clone(),
            regions_without_city: loaded.webapp.regions_without_city.clone(),
            wwwroot_dir,
            rate_limit,
        })
    }

    pub fn normalized_api_prefix(&self) -> String {
        let trimmed = self.api_path_prefix.trim().trim_matches('/');
        if trimmed.is_empty() {
            "api".to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub fn state_database_path(&self) -> PathBuf {
        let file = Path::new(&self.state_database_file_name);
        if file.is_absolute() {
            file.to_path_buf()
        } else {
            self.data_directory.join(file)
        }
    }

    pub fn resolved_schedule_database_path(&self) -> PathBuf {
        let file_name = if self.resolved_schedule_database_file_name.trim().is_empty() {
            "telegram-channel-outage-bot-resolved-schedules.db"
        } else {
            self.resolved_schedule_database_file_name.trim()
        };
        let p = Path::new(file_name);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.data_directory.join(p)
        }
    }

    pub fn region_display_name(&self, region_id: &str) -> String {
        self.region_affiliations
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(region_id))
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| region_id.to_string())
    }

    pub fn known_region_keys(&self) -> Vec<String> {
        self.region_sources.keys().cloned().collect()
    }
}

/// Shared application state injected into Axum middleware and all 23 route handlers.
pub struct WebAppState {
    pub config: WebAppRuntimeConfig,
    pub clock: Arc<dyn Clock>,
    pub token_verifier: Arc<dyn AuthTokenVerifier>,
    pub owner_store: TelegramWebAppSubscriptionOwnerStore,
    pub post_settings_store: PostSettingsStore,
    pub resolved_schedule_store: ResolvedAddressScheduleReadStore,
    pub assistant_sessions: TemplateAssistantSessionStore,
    pub draft_store: Arc<TemplateEditorDraftStore>,
    pub region_groups: Arc<RegionGroupCatalog>,
    pub catalog_backend: Arc<dyn AddressCatalogBackend>,
    pub image_backend: Arc<dyn ScheduleImageBackend>,
    pub template_backend: Arc<dyn TemplateCatalogBackend>,
    pub assistant_backend: Arc<dyn TemplateAssistantBackend>,
    pub rate_limiter: Arc<WebAppRateLimiter>,
}
