use dtek_core::models::{ChannelSubscriptionState, QuietHoursRange};
use rusqlite::{params, types::ValueRef};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::dotnet_compat::without_legacy_address_suffix;
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{normalize_db_path, open_read_only, run_blocking, table_exists};

fn default_true() -> bool {
    true
}

fn default_image_template_id() -> String {
    "standard".to_owned()
}

fn default_quiet_start() -> i32 {
    22
}

fn default_quiet_end() -> i32 {
    7
}

/// WebApp camelCase DTO for `subscriptions.post_appearance_settings_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostAppearanceSettingsDto {
    #[serde(default = "default_image_template_id")]
    pub image_template_id: String,
    #[serde(default)]
    pub custom_image_template_html: Option<String>,
    #[serde(default)]
    pub show_schedule_changes: bool,
    #[serde(default, alias = "ShowChangeIntervals")]
    pub show_change_intervals: bool,
    /// None respects the template. True frames cells, false underlines them.
    #[serde(default)]
    pub change_frame: Option<bool>,
    #[serde(default, alias = "QuietHoursEnabled")]
    pub quiet_hours_enabled: bool,
    #[serde(default = "default_true")]
    pub emergency_sound_enabled: bool,
    #[serde(default)]
    pub emergency_delete_minutes: u16,
    #[serde(default)]
    pub selected_group_keys: Vec<String>,
    #[serde(default = "default_quiet_start", alias = "QuietHoursStart")]
    pub quiet_hours_start: i32,
    #[serde(default = "default_quiet_end", alias = "QuietHoursEnd")]
    pub quiet_hours_end: i32,
    #[serde(default, alias = "QuietHoursRanges")]
    pub quiet_hours_ranges: Vec<QuietHoursRange>,
    #[serde(default = "default_true")]
    pub show_date_line: bool,
    #[serde(default = "default_true")]
    pub show_address_line: bool,
    #[serde(default = "default_true")]
    pub show_group_line: bool,
    #[serde(default = "default_true")]
    pub show_outage_times_lines: bool,
    #[serde(default = "default_true")]
    pub show_outage_info_line: bool,
    #[serde(default = "default_true")]
    pub show_update_time_line: bool,
    #[serde(default = "default_true")]
    pub show_weekday: bool,
    #[serde(default)]
    pub show_outage_duration: bool,
    #[serde(default)]
    pub show_total_outage_hours: bool,
    #[serde(default)]
    pub multiline_intervals: bool,
    #[serde(default)]
    pub blank_line_between_sections: bool,
    #[serde(default)]
    pub date_prefix: Option<String>,
    #[serde(default)]
    pub address_prefix: Option<String>,
    #[serde(default)]
    pub group_prefix: Option<String>,
    #[serde(default)]
    pub outage_prefix: Option<String>,
    #[serde(default)]
    pub possible_prefix: Option<String>,
    #[serde(default)]
    pub info_prefix: Option<String>,
    #[serde(default)]
    pub update_time_prefix: Option<String>,
    #[serde(default)]
    pub no_outage_prefix: Option<String>,
    #[serde(default)]
    pub no_data_prefix: Option<String>,
    #[serde(default)]
    pub total_outage_prefix: Option<String>,
    #[serde(default)]
    pub custom_address_text: Option<String>,
    #[serde(default)]
    pub header_text: Option<String>,
    #[serde(default)]
    pub footer_text: Option<String>,
}

impl PostAppearanceSettingsDto {
    pub(crate) fn sync_quiet_hours_legacy(&mut self) {
        if let Some(range) = self.quiet_hours_ranges.first() {
            self.quiet_hours_start = range.start;
            self.quiet_hours_end = range.end;
        }
    }
}

impl Default for PostAppearanceSettingsDto {
    fn default() -> Self {
        Self {
            image_template_id: default_image_template_id(),
            custom_image_template_html: None,
            show_schedule_changes: false,
            show_change_intervals: false,
            change_frame: None,
            emergency_sound_enabled: true,
            emergency_delete_minutes: 0,
            selected_group_keys: Vec::new(),
            quiet_hours_enabled: false,
            quiet_hours_start: default_quiet_start(),
            quiet_hours_end: default_quiet_end(),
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionPreferencesDto {
    pub enabled: bool,
    pub notify_on_schedule_changes: bool,
    pub notify_on_outage_info_changes: bool,
    pub dtek_outage_emergency_only: bool,
    pub notify_on_restoration_time_changes: bool,
    pub reminder_minutes: i32,
    pub delete_old_message_on_schedule_update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionCapabilitiesDto {
    pub schedule_reminders: bool,
    pub house_outage_notifications: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionPostSettingsInfo {
    pub subscription_id: String,
    pub address_label: String,
    pub group_key: Option<String>,
    pub group_label: Option<String>,
    pub region_id: String,
    pub is_all_groups_subscription: bool,
    #[serde(default)]
    pub is_group_only_subscription: bool,
    pub settings: PostAppearanceSettingsDto,
    pub preferences: SubscriptionPreferencesDto,
    pub capabilities: SubscriptionCapabilitiesDto,
    pub destination_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostSettingsLoadResult {
    Success(Box<SubscriptionPostSettingsInfo>),
    DatabaseNotFound {
        database_path: PathBuf,
    },
    SubscriptionNotFound {
        database_path: PathBuf,
        requested_subscription_id: String,
    },
}

/// Rolling-upgrade tolerant read-only loader for `subscriptions` in `state.db`.
#[derive(Debug, Default, Clone)]
pub struct PostSettingsStore;

impl PostSettingsStore {
    pub fn new() -> Self {
        Self
    }

    pub fn is_dtek_region(region_id: &str) -> bool {
        matches!(
            region_id.to_ascii_lowercase().as_str(),
            "kyiv" | "k" | "kyiv_obl" | "dnipro" | "odesa" | "donetsk"
        )
    }

    pub async fn load(
        &self,
        database_path: &Path,
        subscription_id: &str,
    ) -> StorageResult<PostSettingsLoadResult> {
        if subscription_id.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "subscription_id is required.".to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        run_blocking(move || {
            if !path.exists() {
                return Ok(PostSettingsLoadResult::DatabaseNotFound {
                    database_path: path,
                });
            }
            let conn = open_read_only(&path, 5_000)?;
            conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA temp_store=MEMORY;")?;
            if !table_exists(&conn, "subscriptions")? {
                return Ok(PostSettingsLoadResult::SubscriptionNotFound {
                    database_path: path,
                    requested_subscription_id: sub_id,
                });
            }

            let mut stmt = conn.prepare(
                "SELECT * FROM subscriptions WHERE subscription_id = ?1 COLLATE BINARY LIMIT 1;",
            )?;
            let col_map: HashMap<String, usize> = stmt
                .column_names()
                .iter()
                .enumerate()
                .map(|(i, name)| ((*name).to_owned(), i))
                .collect();

            let mut rows = stmt.query(params![sub_id])?;
            let Some(row) = rows.next()? else {
                return Ok(PostSettingsLoadResult::SubscriptionNotFound {
                    database_path: path,
                    requested_subscription_id: sub_id,
                });
            };

            let text = |name: &str| -> String {
                col_map
                    .get(name)
                    .and_then(|&idx| row.get_ref(idx).ok())
                    .and_then(|v| match v {
                        ValueRef::Text(b) => std::str::from_utf8(b).ok().map(str::to_owned),
                        _ => None,
                    })
                    .unwrap_or_default()
            };
            let flag = |name: &str, fallback: bool| -> bool {
                col_map
                    .get(name)
                    .and_then(|&idx| row.get_ref(idx).ok())
                    .and_then(|v| match v {
                        ValueRef::Integer(n) => Some(n != 0),
                        _ => None,
                    })
                    .unwrap_or(fallback)
            };
            let number = |name: &str| -> i32 {
                col_map
                    .get(name)
                    .and_then(|&idx| row.get_ref(idx).ok())
                    .and_then(|v| match v {
                        ValueRef::Integer(n) => i32::try_from(n).ok(),
                        _ => None,
                    })
                    .unwrap_or(0)
            };

            let settings_json = text("post_appearance_settings_json");
            let mut settings = if settings_json.trim().is_empty() {
                PostAppearanceSettingsDto::default()
            } else {
                serde_json::from_str::<PostAppearanceSettingsDto>(&settings_json)
                    .unwrap_or_default()
            };

            settings.sync_quiet_hours_legacy();
            let region_id = text("region_id");
            let is_all_groups = flag("is_all_groups_subscription", false);
            let house = text("house");
            let street = text("street");
            let city = text("city");
            let channel_display_name = text("channel_display_name");
            let destination_label = if channel_display_name.trim().is_empty() {
                "Підключений чат".to_owned()
            } else {
                channel_display_name
            };

            let info = SubscriptionPostSettingsInfo {
                subscription_id: text("subscription_id"),
                address_label: without_legacy_address_suffix(&text("address_label")),
                group_key: Some(text("group_key")),
                group_label: Some(text("group_label")),
                region_id: region_id.clone(),
                is_all_groups_subscription: is_all_groups,
                is_group_only_subscription: ChannelSubscriptionState::is_group_only_location(
                    is_all_groups,
                    &street,
                    &house,
                    Some(&text("manual_group_key")),
                ),
                settings,
                preferences: SubscriptionPreferencesDto {
                    enabled: flag("enabled", true),
                    notify_on_schedule_changes: flag("notify_on_schedule_changes", true),
                    notify_on_outage_info_changes: flag("notify_on_outage_info_changes", false),
                    dtek_outage_emergency_only: flag("dtek_outage_emergency_only", false),
                    notify_on_restoration_time_changes: flag(
                        "notify_on_restoration_time_changes",
                        true,
                    ),
                    reminder_minutes: number("reminder_minutes"),
                    delete_old_message_on_schedule_update: flag(
                        "delete_old_message_on_schedule_update",
                        false,
                    ),
                },
                capabilities: SubscriptionCapabilitiesDto {
                    schedule_reminders: Self::is_dtek_region(&region_id) && !is_all_groups,
                    house_outage_notifications: Self::is_dtek_region(&region_id)
                        && !is_all_groups
                        && !house.trim().is_empty()
                        && (!street.trim().is_empty() || !city.trim().is_empty()),
                },
                destination_label,
            };

            Ok(PostSettingsLoadResult::Success(Box::new(info)))
        })
        .await
    }
}
