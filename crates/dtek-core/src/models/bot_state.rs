use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::data_api::DtekDataApiDataStatus;
use crate::models::metrics::DataApiSnapshotObservation;

/// Persistent bot state matching `Models/BotState.cs` (`BotPersistentState`).
/// Uses PascalCase serde names so legacy `telegram-channel-outage-bot-state.json` deserializes directly.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct BotPersistentState {
    #[serde(skip)]
    pub pending_web_app_receipts: HashMap<String, WebAppSubmissionReceipt>,

    pub last_update_id: i64,

    #[serde(skip)]
    pub finished_ahead_update_ids: BTreeSet<i64>,

    pub telegram_polling_stream_version: i32,

    pub user_preferences: HashMap<String, UserPreferencesState>,
    pub setup_sessions: HashMap<String, SetupSessionState>,
    pub subscriptions: HashMap<String, ChannelSubscriptionState>,
    pub source_sync_regions: HashMap<String, SourceSyncRegionState>,
}

/// Per-user preferences (`UserPreferencesState`).
/// Note: `widgets_beta_enabled` is kept only as an inert schema/JSON compatibility field (ADR-004).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserPreferencesState {
    pub advanced_menu_enabled: bool,
    pub assistant_mode_enabled: bool,
    pub widgets_beta_enabled: bool,
    pub telegram_blocked_at_utc: Option<DateTime<Utc>>,
    pub updated_at_utc: DateTime<Utc>,
}

impl Default for UserPreferencesState {
    fn default() -> Self {
        Self {
            advanced_menu_enabled: false,
            assistant_mode_enabled: false,
            widgets_beta_enabled: false,
            telegram_blocked_at_utc: None,
            updated_at_utc: Utc::now(),
        }
    }
}

/// Setup wizard step (`SetupStep`, values 1..=10 matching C# SQLite/JSON integers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(i32)]
pub enum SetupStep {
    #[default]
    AwaitRegion = 1,
    AwaitCity = 2,
    AwaitStreet = 3,
    AwaitHouse = 4,
    AwaitChannel = 5,
    AwaitAddressConfirmation = 6,
    AwaitRegionMode = 7,
    AwaitGroupOnly = 8,
    AwaitAddressGroupConfirmation = 9,
    AwaitAddressGroupSelection = 10,
}

impl SetupStep {
    pub fn as_i32(self) -> i32 {
        self as i32
    }

    pub fn from_i32(value: i32) -> Option<Self> {
        match value {
            1 => Some(Self::AwaitRegion),
            2 => Some(Self::AwaitCity),
            3 => Some(Self::AwaitStreet),
            4 => Some(Self::AwaitHouse),
            5 => Some(Self::AwaitChannel),
            6 => Some(Self::AwaitAddressConfirmation),
            7 => Some(Self::AwaitRegionMode),
            8 => Some(Self::AwaitGroupOnly),
            9 => Some(Self::AwaitAddressGroupConfirmation),
            10 => Some(Self::AwaitAddressGroupSelection),
            _ => None,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "AwaitRegion" => Some(Self::AwaitRegion),
            "AwaitCity" => Some(Self::AwaitCity),
            "AwaitStreet" => Some(Self::AwaitStreet),
            "AwaitHouse" => Some(Self::AwaitHouse),
            "AwaitChannel" => Some(Self::AwaitChannel),
            "AwaitAddressConfirmation" => Some(Self::AwaitAddressConfirmation),
            "AwaitRegionMode" => Some(Self::AwaitRegionMode),
            "AwaitGroupOnly" => Some(Self::AwaitGroupOnly),
            "AwaitAddressGroupConfirmation" => Some(Self::AwaitAddressGroupConfirmation),
            "AwaitAddressGroupSelection" => Some(Self::AwaitAddressGroupSelection),
            _ => None,
        }
    }
}

impl Serialize for SetupStep {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_i32(self.as_i32())
    }
}

impl<'de> Deserialize<'de> for SetupStep {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = SetupStep;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("SetupStep integer (1..=10) or variant name")
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                i32::try_from(v)
                    .ok()
                    .and_then(SetupStep::from_i32)
                    .ok_or_else(|| E::custom("unknown SetupStep integer"))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                i32::try_from(v)
                    .ok()
                    .and_then(SetupStep::from_i32)
                    .ok_or_else(|| E::custom("unknown SetupStep integer"))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                SetupStep::from_name(v).ok_or_else(|| E::custom("unknown SetupStep name"))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Anonymous correlation key for a setup flow. No Telegram IDs or address data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupAttempt {
    pub id: String,
    pub started_ms: i64,
    pub route: String,
    pub edited: bool,
    #[serde(skip)]
    pub recorded: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl SetupAttempt {
    pub fn via(&mut self, session: &SetupSessionState) {
        self.route = if session.assistant_funnel_id.is_some() {
            "assistant"
        } else if session.web_app_preferences.is_some() || session.setup_web_app_launch_consumed {
            "web"
        } else if session.group_only_setup || !session.setup_manual_group_key.trim().is_empty() {
            "group"
        } else {
            "chat"
        }
        .into();
    }
}

/// Interactive setup wizard session (`SetupSessionState`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SetupSessionState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_attempt: Option<SetupAttempt>,
    pub user_id: i64,
    pub chat_id: i64,
    pub step: SetupStep,
    pub region_id: Option<String>,
    pub city: Option<String>,
    pub street: Option<String>,
    pub house: Option<String>,
    pub city_candidates: Vec<String>,
    pub street_candidates: Vec<String>,
    pub house_candidates: Vec<String>,
    pub group_candidates: Vec<String>,
    pub city_catalog: Vec<String>,
    pub street_catalog: Vec<String>,
    pub street_catalog_key: String,
    pub house_catalog: Vec<String>,
    pub house_catalog_key: String,
    pub house_filter_query: String,
    pub house_page_index: i32,
    pub house_keyboard_message_id: Option<i32>,
    pub setup_wizard_message_id: Option<i32>,
    pub await_channel_message_id: Option<i32>,
    pub setup_web_app_message_id: Option<i32>,
    pub setup_web_app_keyboard_shown: bool,
    pub setup_web_app_launch_id: String,
    pub setup_web_app_launch_consumed: bool,
    pub setup_view_revision: i64,
    pub use_chat_fallback_mode: bool,
    pub assistant_address_target: String,
    pub assistant_funnel_id: Option<String>,
    pub web_app_preferences: Option<SetupWebAppPreferences>,
    pub group_only_setup: bool,
    pub setup_manual_group_key: String,
    pub setup_suggested_group_key: String,
    pub setup_line_id: String,
    pub setup_line_label: String,
    pub editing_subscription_id: String,
    pub editing_channel_chat_id: String,
    pub binding_shared_address_id: i64,
    pub manage_return_list_page: i32,
    pub channel_link_code: String,
    pub updated_at_utc: DateTime<Utc>,
}

impl Default for SetupSessionState {
    fn default() -> Self {
        Self {
            setup_attempt: None,
            user_id: 0,
            chat_id: 0,
            step: SetupStep::AwaitRegion,
            region_id: None,
            city: None,
            street: None,
            house: None,
            city_candidates: Vec::new(),
            street_candidates: Vec::new(),
            house_candidates: Vec::new(),
            group_candidates: Vec::new(),
            city_catalog: Vec::new(),
            street_catalog: Vec::new(),
            street_catalog_key: String::new(),
            house_catalog: Vec::new(),
            house_catalog_key: String::new(),
            house_filter_query: String::new(),
            house_page_index: 0,
            house_keyboard_message_id: None,
            setup_wizard_message_id: None,
            await_channel_message_id: None,
            setup_web_app_message_id: None,
            setup_web_app_keyboard_shown: false,
            setup_web_app_launch_id: String::new(),
            setup_web_app_launch_consumed: false,
            setup_view_revision: 0,
            use_chat_fallback_mode: false,
            assistant_address_target: String::new(),
            assistant_funnel_id: None,
            web_app_preferences: None,
            group_only_setup: false,
            setup_manual_group_key: String::new(),
            setup_suggested_group_key: String::new(),
            setup_line_id: String::new(),
            setup_line_label: String::new(),
            editing_subscription_id: String::new(),
            editing_channel_chat_id: String::new(),
            binding_shared_address_id: 0,
            manage_return_list_page: 0,
            channel_link_code: String::new(),
            updated_at_utc: Utc::now(),
        }
    }
}

/// Notification subscription for a private chat or Telegram channel (`ChannelSubscriptionState`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ChannelSubscriptionState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_attempt: Option<SetupAttempt>,
    pub assistant_funnel_id: Option<String>,
    pub assistant_first_delivery_at_utc: Option<DateTime<Utc>>,
    pub subscription_id: String,
    pub channel_chat_id: String,
    pub message_thread_id: Option<i32>,
    pub message_thread_name: Option<String>,
    pub channel_display_name: String,
    pub owner_user_id: i64,
    pub region_id: String,
    pub city: String,
    pub street: String,
    pub house: String,
    pub address_label: String,
    pub group_key: Option<String>,
    pub group_label: Option<String>,
    pub manual_group_key: Option<String>,
    pub selected_line_id: String,
    pub last_confirmed_group_key: Option<String>,
    pub last_confirmed_line_count: i32,
    pub line_selection_needs_confirmation: bool,
    pub is_all_groups_subscription: bool,
    pub last_outage_info_text: Option<String>,
    pub last_outage_info_change_key: Option<String>,
    pub notify_on_schedule_changes: bool,
    pub notify_on_outage_info_changes: bool,
    pub dtek_outage_emergency_only: bool,
    pub notify_on_restoration_time_changes: bool,
    pub reminder_minutes: i32,
    pub reminder_configured_at_utc: Option<DateTime<Utc>>,
    pub delete_old_message_on_schedule_update: bool,
    pub enabled: bool,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
    pub last_sync_error: Option<String>,
    pub last_owner_notified_sync_error: Option<String>,
    pub post_appearance_settings: Option<PostAppearanceSettings>,
    pub day_messages: BTreeMap<String, DayMessageState>,
    pub change_history: Vec<SubscriptionChangeHistoryItem>,
}

impl Default for ChannelSubscriptionState {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            setup_attempt: None,
            assistant_funnel_id: None,
            assistant_first_delivery_at_utc: None,
            subscription_id: String::new(),
            channel_chat_id: String::new(),
            message_thread_id: None,
            message_thread_name: None,
            channel_display_name: String::new(),
            owner_user_id: 0,
            region_id: String::new(),
            city: String::new(),
            street: String::new(),
            house: String::new(),
            address_label: String::new(),
            group_key: None,
            group_label: None,
            manual_group_key: None,
            selected_line_id: String::new(),
            last_confirmed_group_key: None,
            last_confirmed_line_count: 0,
            line_selection_needs_confirmation: false,
            is_all_groups_subscription: false,
            last_outage_info_text: None,
            last_outage_info_change_key: None,
            notify_on_schedule_changes: true,
            notify_on_outage_info_changes: false,
            dtek_outage_emergency_only: false,
            notify_on_restoration_time_changes: true,
            reminder_minutes: 0,
            reminder_configured_at_utc: None,
            delete_old_message_on_schedule_update: false,
            enabled: true,
            created_at_utc: now,
            updated_at_utc: now,
            last_sync_error: None,
            last_owner_notified_sync_error: None,
            post_appearance_settings: None,
            day_messages: BTreeMap::new(),
            change_history: Vec::new(),
        }
    }
}

impl ChannelSubscriptionState {
    /// A manually selected queue can also override a real house's group.
    /// Only subscriptions without a street and a house use the synthetic region label.
    #[must_use]
    pub fn is_group_only(&self) -> bool {
        Self::is_group_only_location(
            self.is_all_groups_subscription,
            &self.street,
            &self.house,
            self.manual_group_key.as_deref(),
        )
    }

    /// Also used when loading a partial subscription from a legacy settings database.
    pub fn is_group_only_location(
        all_groups: bool,
        street: &str,
        house: &str,
        manual_group: Option<&str>,
    ) -> bool {
        !all_groups
            && street.trim().is_empty()
            && house.trim().is_empty()
            && manual_group.is_some_and(|g| !g.trim().is_empty())
    }

    /// Normalizes reminder minutes matching C#'s property setter (`15 | 30`, otherwise `0`).
    pub fn normalize_reminder_minutes(value: i32) -> i32 {
        match value {
            15 | 30 => value,
            _ => 0,
        }
    }

    pub fn set_reminder_minutes(&mut self, value: i32) {
        self.reminder_minutes = Self::normalize_reminder_minutes(value);
    }
}

/// One local, half-open quiet period. An end before the start crosses midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHoursRange {
    #[serde(alias = "Start")]
    pub start: i32,
    #[serde(alias = "End")]
    pub end: i32,
}

impl QuietHoursRange {
    pub const MAX_RANGES: usize = 12;

    #[must_use]
    pub fn is_valid(self) -> bool {
        (0..=23).contains(&self.start) && (0..=23).contains(&self.end) && self.start != self.end
    }
}

/// Customizable post caption, image template, and quiet-hours settings (`PostAppearanceSettings`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PostAppearanceSettings {
    pub image_template_id: String,
    pub custom_image_template_html: Option<String>,
    pub show_schedule_changes: bool,
    /// Include the changed time ranges on the image, independently of the caption.
    #[serde(alias = "showChangeIntervals")]
    pub show_change_intervals: bool,
    /// None respects the template. True frames cells, false underlines them.
    #[serde(alias = "changeFrame")]
    pub change_frame: Option<bool>,
    pub emergency_sound_enabled: bool,
    #[serde(alias = "emergencyDeleteMinutes")]
    pub emergency_delete_minutes: u16,
    #[serde(alias = "selectedGroupKeys")]
    pub selected_group_keys: Vec<String>,
    #[serde(alias = "quietHoursEnabled")]
    pub quiet_hours_enabled: bool,
    #[serde(alias = "quietHoursStart")]
    pub quiet_hours_start: i32,
    #[serde(alias = "quietHoursEnd")]
    pub quiet_hours_end: i32,
    /// All periods, including the first. Older records have only the scalar pair.
    #[serde(alias = "quietHoursRanges", skip_serializing_if = "Vec::is_empty")]
    pub quiet_hours_ranges: Vec<QuietHoursRange>,
    pub show_date_line: bool,
    pub show_address_line: bool,
    pub show_group_line: bool,
    pub show_outage_times_lines: bool,
    pub show_outage_info_line: bool,
    pub show_update_time_line: bool,
    pub show_weekday: bool,
    pub show_outage_duration: bool,
    pub show_total_outage_hours: bool,
    pub multiline_intervals: bool,
    pub blank_line_between_sections: bool,
    pub date_prefix: Option<String>,
    pub address_prefix: Option<String>,
    pub group_prefix: Option<String>,
    pub outage_prefix: Option<String>,
    pub possible_prefix: Option<String>,
    pub info_prefix: Option<String>,
    pub update_time_prefix: Option<String>,
    pub no_outage_prefix: Option<String>,
    pub no_data_prefix: Option<String>,
    pub total_outage_prefix: Option<String>,
    pub custom_address_text: Option<String>,
    pub header_text: Option<String>,
    pub footer_text: Option<String>,
}

impl PostAppearanceSettings {
    /// Iterate in user order, even while quiet mode is disabled.
    pub fn quiet_ranges(&self) -> impl Iterator<Item = (i32, i32)> + '_ {
        self.quiet_hours_ranges
            .iter()
            .map(|range| (range.start, range.end))
            .chain(
                self.quiet_hours_ranges
                    .is_empty()
                    .then_some((self.quiet_hours_start, self.quiet_hours_end)),
            )
    }

    /// Keep readers that know only a single interval on the first configured period.
    pub fn sync_quiet_hours_legacy(&mut self) {
        if let Some(range) = self.quiet_hours_ranges.first() {
            self.quiet_hours_start = range.start;
            self.quiet_hours_end = range.end;
        }
    }
}

impl Default for PostAppearanceSettings {
    fn default() -> Self {
        Self {
            image_template_id: "standard".to_string(),
            custom_image_template_html: None,
            show_schedule_changes: false,
            show_change_intervals: false,
            change_frame: None,
            emergency_sound_enabled: true,
            emergency_delete_minutes: 0,
            selected_group_keys: Vec::new(),
            quiet_hours_enabled: false,
            quiet_hours_start: 22,
            quiet_hours_end: 7,
            quiet_hours_ranges: Vec::new(),
            show_date_line: true,
            show_address_line: true,
            show_group_line: true,
            show_outage_times_lines: true,
            show_outage_info_line: true,
            show_update_time_line: true,
            show_weekday: true,
            show_outage_duration: false,
            show_total_outage_hours: false,
            multiline_intervals: false,
            blank_line_between_sections: false,
            date_prefix: None,
            address_prefix: None,
            group_prefix: None,
            outage_prefix: None,
            possible_prefix: None,
            info_prefix: None,
            update_time_prefix: None,
            no_outage_prefix: None,
            no_data_prefix: None,
            total_outage_prefix: None,
            custom_address_text: None,
            header_text: None,
            footer_text: None,
        }
    }
}

/// Published day message state (`DayMessageState`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DayMessageState {
    pub image_template_identity: String,
    pub day_epoch: i64,
    pub message_id: i32,
    pub manual_reply_message_id: Option<i32>,
    pub content_hash: String,
    pub notification_hash: String,
    pub schedule_slots_summary: String,
    pub group_schedule_summaries_json: String,
    pub published_schedule_halves_json: String,
    pub published_group_key: String,
    pub caption_hash: String,
    pub caption_frame: String,
    pub pending_publish_operation_key: Option<String>,
    pub pending_publish_registered_at_utc: Option<DateTime<Utc>>,
    pub advance_no_outages_notification_hash: Option<String>,
    pub updated_at_utc: DateTime<Utc>,
}

impl Default for DayMessageState {
    fn default() -> Self {
        Self {
            image_template_identity: String::new(),
            day_epoch: 0,
            message_id: 0,
            manual_reply_message_id: None,
            content_hash: String::new(),
            notification_hash: String::new(),
            schedule_slots_summary: String::new(),
            group_schedule_summaries_json: String::new(),
            published_schedule_halves_json: String::new(),
            published_group_key: String::new(),
            caption_hash: String::new(),
            caption_frame: String::new(),
            pending_publish_operation_key: None,
            pending_publish_registered_at_utc: None,
            advance_no_outages_notification_hash: None,
            updated_at_utc: Utc::now(),
        }
    }
}

/// Subscription change history entry (`SubscriptionChangeHistoryItem`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SubscriptionChangeHistoryItem {
    pub timestamp_utc: DateTime<Utc>,
    pub group_changed: bool,
    pub schedule_changed: bool,
    pub outage_info_changed: bool,
    pub summary: String,
}

impl Default for SubscriptionChangeHistoryItem {
    fn default() -> Self {
        Self {
            timestamp_utc: Utc::now(),
            group_changed: false,
            schedule_changed: false,
            outage_info_changed: false,
            summary: String::new(),
        }
    }
}

/// WebApp setup preferences (`SetupWebAppPreferences`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SetupWebAppPreferences {
    pub destination: String,
    pub notify_on_schedule_changes: bool,
    pub notify_on_outage_info_changes: bool,
    pub dtek_outage_emergency_only: Option<bool>,
    pub reminder_minutes: i32,
    pub delete_old_message_on_schedule_update: bool,
    pub show_address_line: Option<bool>,
    pub custom_address_text: Option<String>,
    pub pending_private_setup_fingerprint: Option<String>,
}

impl Default for SetupWebAppPreferences {
    fn default() -> Self {
        Self {
            destination: "chat".to_string(),
            notify_on_schedule_changes: true,
            notify_on_outage_info_changes: false,
            dtek_outage_emergency_only: None,
            reminder_minutes: 0,
            delete_old_message_on_schedule_update: false,
            show_address_line: None,
            custom_address_text: None,
            pending_private_setup_fingerprint: None,
        }
    }
}

/// Subscription preferences returned to or applied from WebApp (`SubscriptionWebAppPreferences`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SubscriptionWebAppPreferences {
    pub enabled: bool,
    pub notify_on_schedule_changes: bool,
    pub notify_on_outage_info_changes: bool,
    pub dtek_outage_emergency_only: bool,
    pub notify_on_restoration_time_changes: bool,
    pub reminder_minutes: i32,
    pub delete_old_message_on_schedule_update: bool,
}

/// WebApp submission receipt (`WebAppSubmissionReceipt`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct WebAppSubmissionReceipt {
    pub user_id: i64,
    pub launch_id: String,
    pub payload_hash: String,
    pub accepted_at_utc: DateTime<Utc>,
}

/// Source sync health state per region (`SourceSyncRegionState`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SourceSyncRegionState {
    pub is_unavailable: bool,
    pub unavailable_since_utc: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub last_status_note: Option<String>,
    pub last_status_at_utc: Option<DateTime<Utc>>,
    pub last_status_subscription_count: i32,
    pub failing_subscription_ids: BTreeSet<String>,
    pub affected_subscription_ids: BTreeSet<String>,
    pub pending_alerts: Vec<SourceSyncAlertState>,
}

/// Pending admin alert for source unavailability/recovery (`SourceSyncAlertState`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SourceSyncAlertState {
    pub is_recovery: bool,
    pub error: String,
    pub subscription_count: i32,
    pub created_at_utc: Option<DateTime<Utc>>,
    pub message: Option<String>,
    pub recipients_initialized: bool,
    pub pending_admin_user_ids: Vec<i64>,
}

/// Address lookup request (`DtekAddressLookupRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DtekAddressLookupRequest {
    pub subscription_key: String,
    pub city: String,
    pub street: String,
    pub house: String,
}

/// Address lookup disposition (`DtekAddressLookupDisposition`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum DtekAddressLookupDisposition {
    #[default]
    Normal,
    Retained,
    Waiting,
    ReferenceOnly,
    EmergencyWithoutSchedule,
}

/// Address lookup result (`DtekAddressLookupResult`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DtekAddressLookupResult {
    pub line_id: Option<String>,
    pub line_count: i32,
    pub requires_line_selection: bool,
    pub group_key: Option<String>,
    pub group_label: Option<String>,
    pub outage_info: Option<String>,
    pub outage_sub_type: Option<String>,
    pub outage_start_date: Option<String>,
    pub outage_end_date: Option<String>,
    pub outage_update_timestamp: Option<String>,
    pub success: bool,
    pub error: Option<String>,
    pub disposition: DtekAddressLookupDisposition,
    /// Fresh operator response explicitly lacks a group for the selected address/line.
    #[serde(skip)]
    pub group_not_reported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_status: Option<DtekDataApiDataStatus>,
}

impl DtekAddressLookupResult {
    /// Also identifies a legacy source-error marker persisted by older workers.
    pub const PENDING_ADDRESS_DETAILS: &'static str =
        "Додаткові дані цієї адреси ще перевіряються.";

    pub fn is_deferred(&self) -> bool {
        matches!(
            self.disposition,
            DtekAddressLookupDisposition::Waiting
                | DtekAddressLookupDisposition::ReferenceOnly
                | DtekAddressLookupDisposition::EmergencyWithoutSchedule
        )
    }
}

/// Region snapshot returned by schedule collectors (`DtekRegionSnapshot`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DtekRegionSnapshot {
    pub success: bool,
    pub error: Option<String>,
    pub schedule_json: String,
    pub source_schedule_json: Option<String>,
    pub source_api_snapshot: Option<DataApiSnapshotObservation>,
    pub address_results: HashMap<String, DtekAddressLookupResult>,
}

impl DtekRegionSnapshot {
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            ..Self::default()
        }
    }

    pub fn ok(
        schedule_json: String,
        address_results: HashMap<String, DtekAddressLookupResult>,
        source_schedule_json: Option<String>,
        source_api_snapshot: Option<DataApiSnapshotObservation>,
    ) -> Self {
        Self {
            success: true,
            error: None,
            schedule_json,
            source_schedule_json,
            source_api_snapshot,
            address_results,
        }
    }
}

/// Street catalog result (`DtekStreetCatalogResult`).
#[derive(Debug, Clone, Default)]
pub struct DtekStreetCatalogResult {
    pub success: bool,
    pub error: Option<String>,
    pub streets_by_city: HashMap<String, Vec<String>>,
}

/// House candidates result (`DtekHouseCandidatesResult`).
#[derive(Debug, Clone, Default)]
pub struct DtekHouseCandidatesResult {
    pub success: bool,
    pub error: Option<String>,
    pub houses: Vec<String>,
}

/// Generic value candidates result (`DtekValueCandidatesResult`).
#[derive(Debug, Clone, Default)]
pub struct DtekValueCandidatesResult {
    pub success: bool,
    pub error: Option<String>,
    pub values: Vec<String>,
}

/// Audit log row in `resolved_address_schedules` (`ResolvedAddressScheduleEntry`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ResolvedAddressScheduleEntry {
    pub entry_id: i64,
    pub captured_at_utc: DateTime<Utc>,
    pub region_id: String,
    pub subscription_key: String,
    pub city: String,
    pub street: String,
    pub house: String,
    pub resolved_house_key: Option<String>,
    pub group_key: String,
    pub schedule_json: String,
    pub address_lookup_json: Option<String>,
    pub outage_info: Option<String>,
    pub outage_sub_type: Option<String>,
    pub outage_start_date: Option<String>,
    pub outage_end_date: Option<String>,
    pub outage_update_timestamp: Option<String>,
}

/// Aggregated address stats from resolved-schedules DB (`ResolvedAddressScheduleAddressStat`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ResolvedAddressScheduleAddressStat {
    pub subscription_key: String,
    pub region_id: String,
    pub city: String,
    pub street: String,
    pub house: String,
    pub resolved_house_key: Option<String>,
    pub entry_count: i32,
    pub first_entry_id: i64,
    pub last_entry_id: i64,
    pub first_captured_at_utc: DateTime<Utc>,
    pub last_captured_at_utc: DateTime<Utc>,
}

/// Aggregated subscription stats from resolved-schedules DB (`ResolvedAddressScheduleSubscriptionStat`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ResolvedAddressScheduleSubscriptionStat {
    pub subscription_key: String,
    pub entry_count: i32,
    pub first_captured_at_utc: DateTime<Utc>,
    pub last_captured_at_utc: DateTime<Utc>,
}

/// Assistant address/group reply models (`AssistantAddressReply.cs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantAddressCandidate {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantGroupCandidate {
    pub source_id: String,
    pub group: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantAddressChoice {
    /// Concrete address candidate; `None` for clarification-only options (settlement or
    /// region), which are answered by re-asking the assistant with `follow_up`.
    #[serde(default)]
    pub address: Option<AssistantAddressCandidate>,
    pub label: String,
    /// Text submitted to the assistant when a clarification-only option is clicked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantAddressChoices {
    pub prompt: String,
    pub options: Vec<AssistantAddressChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantAddressReply {
    pub text: String,
    pub address: Option<AssistantAddressCandidate>,
    pub group: Option<AssistantGroupCandidate>,
    pub choices: Option<AssistantAddressChoices>,
    pub clear_previous_actions: bool,
}

/// Raw helper alias for opaque JSON payloads.
pub type JsonValue = Value;
