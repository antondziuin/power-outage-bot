//! Concrete `chrome-headless-shell` CDP schedule renderer adapter implementing
//! [`DayRendererPort`] over `dtek-render` (ADR-003).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use dtek_core::config::TelegramChannelOutageBotOptions;
use dtek_core::models::ChannelSubscriptionState;
use dtek_core::schedule::ScheduleDayChanges;
use dtek_render::{
    DayRenderOptions, DayRenderRequest, DayTemplateRenderer, DayTemplateRendererConfig,
    RenderError, ScheduleImageTemplates,
};

use crate::adapters::CancelOnDrop;
use crate::error::{BotLogicError, BotResult};
use crate::ports::DayRendererPort;

fn map_render_err(err: RenderError) -> BotLogicError {
    match err {
        RenderError::Cancelled => BotLogicError::Cancelled,
        RenderError::InvalidOption(msg) | RenderError::Validation(msg) => {
            BotLogicError::InvalidInput(msg)
        }
        other => BotLogicError::Render(other.to_string()),
    }
}

fn build_day_render_options(
    options: &TelegramChannelOutageBotOptions,
    subscription: Option<&ChannelSubscriptionState>,
    schedule_changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
) -> DayRenderOptions {
    match subscription {
        Some(sub) => DayRenderOptions::for_subscription(options, sub, schedule_changes.cloned()),
        None => {
            let mut opts = DayRenderOptions::from(options);
            opts.schedule_changes = schedule_changes.cloned().filter(|map| !map.is_empty());
            opts
        }
    }
}

/// Concrete [`DayRendererPort`] backed by `dtek-render::DayTemplateRenderer`.
#[derive(Clone)]
pub struct ChromiumDayRendererAdapter {
    renderer: Arc<DayTemplateRenderer>,
}

impl std::fmt::Debug for ChromiumDayRendererAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChromiumDayRendererAdapter")
            .finish_non_exhaustive()
    }
}

impl ChromiumDayRendererAdapter {
    pub fn new(options: &TelegramChannelOutageBotOptions) -> BotResult<Self> {
        let config = DayTemplateRendererConfig::from(options);
        Self::with_config(config)
    }

    pub fn with_config(config: DayTemplateRendererConfig) -> BotResult<Self> {
        let renderer = DayTemplateRenderer::new(config).map_err(map_render_err)?;
        Ok(Self {
            renderer: Arc::new(renderer),
        })
    }

    #[must_use]
    pub fn inner(&self) -> &DayTemplateRenderer {
        &self.renderer
    }

    pub async fn shutdown(&self) {
        self.renderer.shutdown().await;
    }
}

#[async_trait]
impl DayRendererPort for ChromiumDayRendererAdapter {
    async fn render_status(
        &self,
        html: String,
        options: &TelegramChannelOutageBotOptions,
        base: &Path,
    ) -> BotResult<Vec<u8>> {
        let cancel = CancelOnDrop::new();
        self.renderer
            .render_card(
                html,
                1500,
                &DayRenderOptions::from(options),
                base,
                cancel.token(),
            )
            .await
            .map_err(map_render_err)
    }

    async fn render_withdrawal(
        &self,
        day: chrono::NaiveDate,
        options: &TelegramChannelOutageBotOptions,
        base: &Path,
    ) -> BotResult<Option<Vec<u8>>> {
        let opts = DayRenderOptions::from(options);
        let cancel = CancelOnDrop::new();
        self.renderer
            .render_withdrawal(day, &opts, base, cancel.token())
            .await
            .map(Some)
            .map_err(map_render_err)
    }

    async fn warm_up(
        &self,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<()> {
        let day_opts = DayRenderOptions::from(options);
        let cancel = CancelOnDrop::new();
        self.renderer
            .warm_up(&day_opts, base_data_dir, cancel.token())
            .await
            .map_err(map_render_err)
    }

    async fn render_personal(
        &self,
        schedule_json: &str,
        group_key: &str,
        day_epoch: i64,
        address_label: &str,
        subscription: Option<&ChannelSubscriptionState>,
        schedule_changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<Vec<u8>> {
        let day_opts = build_day_render_options(options, subscription, schedule_changes);
        let request = DayRenderRequest {
            schedule_json,
            group_key: Some(group_key),
            day_epoch,
            address_label,
            options: &day_opts,
            base_data_directory: base_data_dir,
        };
        let cancel = CancelOnDrop::new();
        self.renderer
            .render_request(&request, cancel.token())
            .await
            .map_err(map_render_err)
    }

    async fn render_all_groups(
        &self,
        schedule_json: &str,
        day_epoch: i64,
        subscription: Option<&ChannelSubscriptionState>,
        schedule_changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
        options: &TelegramChannelOutageBotOptions,
        base_data_dir: &Path,
    ) -> BotResult<Vec<u8>> {
        let day_opts = build_day_render_options(options, subscription, schedule_changes);
        let cancel = CancelOnDrop::new();
        self.renderer
            .render_all_groups(
                schedule_json,
                day_epoch,
                &day_opts,
                base_data_dir,
                cancel.token(),
            )
            .await
            .map_err(map_render_err)
    }

    fn validate_custom_html(&self, html: &str) -> Result<String, String> {
        ScheduleImageTemplates::validate_and_normalize_custom_html(html)
            .map_err(|err| err.to_string())
    }

    fn image_template_identity(&self, subscription: &ChannelSubscriptionState) -> String {
        let appearance = subscription.post_appearance_settings.as_ref();
        ScheduleImageTemplates::subscription_identity(
            appearance.map(|a| a.image_template_id.as_str()),
            appearance.and_then(|a| a.custom_image_template_html.as_deref()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dtek_core::models::PostAppearanceSettings;

    #[test]
    fn custom_html_validation_and_template_identity_work() -> BotResult<()> {
        let adapter =
            ChromiumDayRendererAdapter::with_config(DayTemplateRendererConfig::default())?;
        let mut sub = ChannelSubscriptionState::default();
        let default_id = adapter.image_template_identity(&sub);
        assert_eq!(default_id.len(), 64);

        sub.post_appearance_settings = Some(PostAppearanceSettings {
            image_template_id: "dark".to_owned(),
            ..PostAppearanceSettings::default()
        });
        let dark_id = adapter.image_template_identity(&sub);
        assert_eq!(dark_id.len(), 64);
        assert_ne!(default_id, dark_id);

        assert!(adapter
            .validate_custom_html("<script>alert(1)</script>")
            .is_err());
        Ok(())
    }

    #[test]
    fn build_day_render_options_forwards_schedule_changes_only_when_enabled() {
        let base = TelegramChannelOutageBotOptions::default();
        let mut changes = BTreeMap::new();
        let mut prev = vec!["yes".to_owned(); 48];
        prev[20] = "no".to_owned();
        let mut diff = vec![String::new(); 48];
        diff[20] = "removed".to_owned();
        diff[24] = "added".to_owned();
        changes.insert(
            "GPV1.1".to_owned(),
            ScheduleDayChanges {
                previous: prev,
                changes: diff,
            },
        );

        let sub_enabled = ChannelSubscriptionState {
            post_appearance_settings: Some(PostAppearanceSettings {
                show_schedule_changes: true,
                ..PostAppearanceSettings::default()
            }),
            ..ChannelSubscriptionState::default()
        };
        let enabled_opts = build_day_render_options(&base, Some(&sub_enabled), Some(&changes));
        assert_eq!(enabled_opts.schedule_changes.as_ref(), Some(&changes));

        let sub_disabled = ChannelSubscriptionState {
            post_appearance_settings: Some(PostAppearanceSettings {
                show_schedule_changes: false,
                ..PostAppearanceSettings::default()
            }),
            ..ChannelSubscriptionState::default()
        };
        let disabled_opts = build_day_render_options(&base, Some(&sub_disabled), Some(&changes));
        assert!(disabled_opts.schedule_changes.is_none());

        let empty: BTreeMap<String, ScheduleDayChanges> = BTreeMap::new();
        let empty_opts = build_day_render_options(&base, Some(&sub_enabled), Some(&empty));
        assert!(empty_opts.schedule_changes.is_none());

        let anon_opts = build_day_render_options(&base, None, Some(&changes));
        assert_eq!(anon_opts.schedule_changes.as_ref(), Some(&changes));
    }
}
