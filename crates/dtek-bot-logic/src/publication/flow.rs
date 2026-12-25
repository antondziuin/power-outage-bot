//! Pure publication flow logic: existing publication matching, line hints, target day epochs,
//! caption hashing & framing, change-history formatting, schedule version stamps,
//! Data API schedule/house-outage adapters, and delivery diagnostics formatting.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Timelike, Utc};
use chrono_tz::Tz;
use serde_json::{json, Value};

use dtek_core::comparers::ordinal_ignore_case_eq;
use dtek_core::display::{
    DayCaptionBuildResult, ScheduleCaptionBuilder, ScheduleChangeTimeSnapshot,
    ScheduleNotificationTimeHelper,
};
use dtek_core::models::{
    ChannelSubscriptionState, DataApiSnapshotObservation, DayMessageState,
    DtekAddressLookupDisposition, DtekAddressLookupRequest, DtekAddressLookupResult,
    DtekDataApiRegionSchedule, DtekDataApiSubscription, DtekRegionSnapshot, HouseOutageObservation,
    PostAppearanceSettings, ScheduleDeliveryRecipientKey, SubscriptionChangeHistoryItem,
    TelegramApiResult,
};
use dtek_core::regions::{source_id_for_region, supports_address_collection};
use dtek_core::time::{format_dd_mm_yyyy, local_to_utc_lenient};

use crate::fingerprints::{
    data_api_settlement, house_outage_target_fingerprint, interactive_sync_target_fingerprint,
    manage_configuration_fingerprint, push_field_str, sha256_upper,
};
use crate::labels::{clean_button_text, fit_button_label};
use crate::outage_text::{
    attach_address_to_schedule_notification, build_manual_group_label,
    is_no_outages_notice_content_hash, normalize_outage_info_text,
    normalize_schedule_summary_for_strict_notification, try_extract_group_number,
};
use crate::parsing::{
    extract_outage_intervals, is_strict_gpv_key, sanitize_for_telegram_html,
    strip_outage_info_status_prefix,
};

pub const PUBLICATION_HINT_MAX_LENGTH: usize = 12;
pub const CAPTION_FRAME_DAY_LABEL: &str = "label";
pub const CAPTION_FRAME_UPDATE_BANNER: &str = "banner";
pub const CAPTION_FRAME_GROUP_CHANGE_PREFIX: &str = "group:";
pub const NO_OUTAGES_OPERATION_PREFIX: &str = "schedule:no-outages:";
pub const MYKOLAIV_SOURCE_HOST: &str = "off.energy.mk.ua";
pub const MAX_DAILY_HISTORY_ITEMS: usize = 200;

const MESSAGE_LEVEL_EDIT_REJECTIONS: &[&str] = &[
    "message to edit not found",
    "message can't be edited",
    "message_id_invalid",
    "message identifier is not specified",
    "there is no caption in the message",
    "caption is too long",
    "message caption is too long",
    "can't parse entities",
];

/// Detailed per-day change captured during publication for notifications and daily history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSlotsChangeDetail {
    pub day_epoch: i64,
    pub day_label: String,
    pub previous_schedule_slots_summary: Option<String>,
    pub current_schedule_slots_summary: Option<String>,
}

/// Deferred in-place caption edit for an already-published photo whose schedule did not change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionRefresh {
    pub day_key: String,
    pub message_id: i32,
    pub caption: String,
    pub caption_hash: String,
    pub previous_caption_hash: String,
    pub frame: String,
    pub fingerprint: String,
}

/// Outcome of publishing today and tomorrow for one subscription.
#[derive(Debug, Clone, Default)]
pub struct PublishResult {
    pub success: bool,
    pub is_source_failure: bool,
    pub is_superseded: bool,
    pub schedule_changed: bool,
    pub main_message_published: bool,
    pub has_pending_publish: bool,
    pub error: Option<String>,
    pub telegram_failure: Option<TelegramApiResult>,
    pub notification_reply_message_id: Option<i32>,
    pub schedule_change_details: Vec<ScheduleSlotsChangeDetail>,
    pub caption_refreshes: Vec<CaptionRefresh>,
}

impl PublishResult {
    #[must_use]
    pub fn ok(
        schedule_changed: bool,
        notification_reply_message_id: Option<i32>,
        schedule_change_details: Vec<ScheduleSlotsChangeDetail>,
        main_message_published: bool,
        has_pending_publish: bool,
        caption_refreshes: Vec<CaptionRefresh>,
    ) -> Self {
        Self {
            success: true,
            is_source_failure: false,
            is_superseded: false,
            schedule_changed,
            main_message_published,
            has_pending_publish,
            error: None,
            telegram_failure: None,
            notification_reply_message_id,
            schedule_change_details,
            caption_refreshes,
        }
    }

    #[must_use]
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn source_failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            is_source_failure: true,
            error: Some(error.into()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn telegram_failed(error: impl Into<String>, failure: TelegramApiResult) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            telegram_failure: Some(failure),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn superseded() -> Self {
        Self {
            success: false,
            is_superseded: true,
            ..Self::default()
        }
    }
}

/// Snapshot of pre-send day hashes for rolling back an explicitly rejected Telegram send.
#[derive(Debug, Clone, Default)]
pub struct PendingPublishRollback {
    pub had_state: bool,
    pub content_hash: String,
    pub notification_hash: String,
    pub schedule_slots_summary: String,
}

impl PendingPublishRollback {
    #[must_use]
    pub fn capture(message_state: Option<&DayMessageState>) -> Self {
        let Some(state) = message_state else {
            return Self::default();
        };
        if state
            .pending_publish_operation_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
        {
            Self {
                had_state: true,
                content_hash: String::new(),
                notification_hash: String::new(),
                schedule_slots_summary: String::new(),
            }
        } else {
            Self {
                had_state: true,
                content_hash: state.content_hash.clone(),
                notification_hash: state.notification_hash.clone(),
                schedule_slots_summary: state.schedule_slots_summary.clone(),
            }
        }
    }
}

/// Publication delivery status card view (`DeliveryView.cs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationDeliveryView {
    pub notice: Option<String>,
    pub buttons: Vec<Vec<(String, String)>>,
    pub back_button: Option<(String, String)>,
}

// ── PublicationFlow.cs ───────────────────────────────────────────────────────

fn publication_line_identity(line_id: Option<&str>) -> &str {
    match line_id.map(str::trim) {
        Some(line) if !line.is_empty() && !line.starts_with("reference-") => line,
        _ => "",
    }
}

fn publication_group_identity(group_key: Option<&str>) -> String {
    group_key
        .map(|g| g.trim().to_ascii_uppercase())
        .unwrap_or_default()
}

fn normalized_thread_id(thread_id: Option<i32>) -> Option<i32> {
    thread_id.filter(|&id| id > 0)
}

fn is_same_publication_target(
    local: &ChannelSubscriptionState,
    owner_id: i64,
    chat_id: &str,
    thread_id: Option<i32>,
    region_id: &str,
) -> bool {
    local.owner_user_id == owner_id
        && local.channel_chat_id == chat_id
        && normalized_thread_id(local.message_thread_id) == normalized_thread_id(thread_id)
        && ordinal_ignore_case_eq(&local.region_id, region_id)
}

struct HouseTargetKey<'a> {
    owner_id: i64,
    chat_id: &'a str,
    thread_id: Option<i32>,
    region_id: &'a str,
    city: &'a str,
    street: &'a str,
    house: &'a str,
}

fn is_same_house_target(local: &ChannelSubscriptionState, target: &HouseTargetKey<'_>) -> bool {
    is_same_publication_target(
        local,
        target.owner_id,
        target.chat_id,
        target.thread_id,
        target.region_id,
    ) && data_api_settlement(&local.region_id, &local.city)
        == data_api_settlement(target.region_id, target.city)
        && local.street == target.street
        && local.house == target.house
}

/// Query parameters for locating an existing publication (`PublicationFlow.cs:9-49`).
#[derive(Debug, Clone, Copy)]
pub struct PublicationLookupQuery<'a> {
    pub owner_id: i64,
    pub chat_id: &'a str,
    pub thread_id: Option<i32>,
    pub region_id: &'a str,
    pub city: &'a str,
    pub street: &'a str,
    pub house: &'a str,
    pub manual_group_key: Option<&'a str>,
    pub all_groups: bool,
    pub line_id: Option<&'a str>,
    pub selected_group_key: Option<&'a str>,
}

/// Finds an existing publication matching the exact owner, chat/topic, region, address,
/// manual group, and power-line identity (`PublicationFlow.cs:9-49`).
#[must_use]
pub fn find_existing_publication<'a>(
    subscriptions: &'a [ChannelSubscriptionState],
    query: &PublicationLookupQuery<'_>,
) -> Option<&'a ChannelSubscriptionState> {
    find_existing_publication_in(subscriptions.iter(), query)
}

pub(crate) fn find_existing_publication_in<'a>(
    subscriptions: impl Iterator<Item = &'a ChannelSubscriptionState>,
    query: &PublicationLookupQuery<'_>,
) -> Option<&'a ChannelSubscriptionState> {
    let PublicationLookupQuery {
        owner_id,
        chat_id,
        thread_id,
        region_id,
        city,
        street,
        house,
        manual_group_key,
        all_groups,
        line_id,
        selected_group_key,
    } = *query;
    let group_only = !all_groups && street.is_empty() && house.is_empty();
    let candidates: Vec<&ChannelSubscriptionState> = subscriptions
        .filter(|local| {
            if local.is_all_groups_subscription != all_groups {
                return false;
            }
            if all_groups || group_only {
                // The Mini App can supply a settlement, while the Telegram and GPT
                // group pickers do not. A group schedule belongs to its region.
                if !is_same_publication_target(local, owner_id, chat_id, thread_id, region_id) {
                    return false;
                }
                if all_groups {
                    return true;
                }
                if !local.street.trim().is_empty() || !local.house.trim().is_empty() {
                    return false;
                }
                let key = local
                    .manual_group_key
                    .as_deref()
                    .or(local.group_key.as_deref());
                return match (key, manual_group_key) {
                    (Some(a), Some(b)) => ordinal_ignore_case_eq(a, b),
                    (None, None) => true,
                    _ => false,
                };
            }
            is_same_house_target(
                local,
                &HouseTargetKey {
                    owner_id,
                    chat_id,
                    thread_id,
                    region_id,
                    city,
                    street,
                    house,
                },
            )
        })
        .collect();

    if all_groups || group_only {
        return candidates.first().copied();
    }

    let line = publication_line_identity(line_id);
    if !line.is_empty() {
        let group = publication_group_identity(selected_group_key);
        let same_group = |local: &&ChannelSubscriptionState| -> bool {
            !group.is_empty()
                && publication_group_identity(
                    local
                        .last_confirmed_group_key
                        .as_deref()
                        .or(local.group_key.as_deref()),
                ) == group
        };
        let same_line: Vec<&ChannelSubscriptionState> = candidates
            .iter()
            .copied()
            .filter(|local| publication_line_identity(Some(&local.selected_line_id)) == line)
            .collect();
        return same_line
            .iter()
            .find(|local| same_group(local))
            .copied()
            .or_else(|| candidates.iter().find(|local| same_group(local)).copied())
            .or_else(|| same_line.first().copied())
            .or_else(|| {
                candidates
                    .iter()
                    .find(|local| {
                        publication_line_identity(Some(&local.selected_line_id)).is_empty()
                    })
                    .copied()
            });
    }

    if let Some(manual) = manual_group_key.filter(|m| !m.trim().is_empty()) {
        if let Some(matched) = candidates.iter().find(|local| {
            local
                .manual_group_key
                .as_deref()
                .is_some_and(|m| ordinal_ignore_case_eq(m, manual))
        }) {
            return Some(*matched);
        }
    }

    candidates
        .iter()
        .find(|local| publication_line_identity(Some(&local.selected_line_id)).is_empty())
        .copied()
        .or_else(|| {
            (candidates.len() == 1)
                .then(|| candidates.first().copied())
                .flatten()
        })
}

/// Returns other power-line publications of the same house published to the same chat/topic.
#[must_use]
pub fn sibling_line_publications<'a>(
    publication: &ChannelSubscriptionState,
    publications: &'a [ChannelSubscriptionState],
) -> Vec<&'a ChannelSubscriptionState> {
    if publication.is_all_groups_subscription || publication.house.is_empty() {
        return Vec::new();
    }
    publications
        .iter()
        .filter(|other| {
            !other.is_all_groups_subscription
                && !ordinal_ignore_case_eq(&other.subscription_id, &publication.subscription_id)
                && is_same_house_target(
                    other,
                    &HouseTargetKey {
                        owner_id: publication.owner_user_id,
                        chat_id: &publication.channel_chat_id,
                        thread_id: publication.message_thread_id,
                        region_id: &publication.region_id,
                        city: &publication.city,
                        street: &publication.street,
                        house: &publication.house,
                    },
                )
        })
        .collect()
}

/// A hidden address must never reappear through an alternate publication path.
#[must_use]
pub fn public_address_label(sub: &ChannelSubscriptionState) -> String {
    let settings = sub.post_appearance_settings.as_ref();
    if settings.is_some_and(|s| !s.show_address_line) {
        return String::new();
    }
    settings
        .and_then(|s| s.custom_address_text.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| sub.address_label.trim())
        .to_owned()
}

/// Address for owner-only views that already display the subscription scope.
pub(crate) fn owner_location(sub: &ChannelSubscriptionState) -> &str {
    let address = sub.address_label.trim();
    if sub.is_all_groups_subscription {
        return address.strip_suffix(", всі групи").unwrap_or(address);
    }
    dtek_core::display::SubscriptionDisplayLabel::without_repeated_group(
        address,
        &build_manual_group_label(sub.manual_group_key.as_deref().unwrap_or_default()),
        sub.is_group_only(),
        None,
    )
}

/// Images have their own group heading, independent of the caption's group toggle.
pub(crate) fn schedule_image_address(sub: &ChannelSubscriptionState, group_key: &str) -> String {
    let label = public_address_label(sub);
    let appearance = sub.post_appearance_settings.as_ref();
    if label.is_empty() || !sub.is_group_only() {
        return label;
    }
    let has_heading = appearance.is_none_or(|settings| {
        dtek_render::ScheduleImageTemplates::has_group_heading(
            &settings.image_template_id,
            settings.custom_image_template_html.as_deref(),
        )
    });
    dtek_core::display::SubscriptionDisplayLabel::without_repeated_group(
        &label,
        &build_manual_group_label(group_key),
        has_heading,
        appearance,
    )
    .to_owned()
}

/// Formats the standalone notice label, disambiguating multi-line houses with their group label.
#[must_use]
pub fn publication_notice_label(
    publication: &ChannelSubscriptionState,
    group_key: Option<&str>,
    publications: &[ChannelSubscriptionState],
) -> String {
    let label = public_address_label(publication);
    if let Some(gk) = group_key.filter(|s| !s.trim().is_empty()) {
        if !sibling_line_publications(publication, publications).is_empty() {
            let group = build_manual_group_label(gk);
            return if label.is_empty() {
                group
            } else {
                format!("{label}, {group}")
            };
        }
    }
    label
}

/// Short button disambiguation hint for multi-line houses published to one chat/topic.
#[must_use]
pub fn publication_button_hint(
    publication: &ChannelSubscriptionState,
    publications: &[ChannelSubscriptionState],
) -> String {
    let siblings = sibling_line_publications(publication, publications);
    if siblings.is_empty() {
        return String::new();
    }
    let group = publication_group_hint(publication);
    let line = publication_line_identity(Some(&publication.selected_line_id));
    let hint = if !line.is_empty()
        && (group.is_empty()
            || siblings
                .iter()
                .any(|other| publication_group_hint(other) == group))
    {
        format!("лінія {line}")
    } else {
        group
    };
    fit_button_label(Some(&hint), PUBLICATION_HINT_MAX_LENGTH)
}

fn publication_group_hint(publication: &ChannelSubscriptionState) -> String {
    let group = publication
        .manual_group_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(publication.group_key.as_deref());
    let Some(g) = group.filter(|s| !s.trim().is_empty()) else {
        return String::new();
    };
    match try_extract_group_number(Some(g)) {
        Some(num) => format!("гр. {num}"),
        None => clean_button_text(Some(g)),
    }
}

// ── Target Fingerprints & Freshness ──────────────────────────────────────────

/// Computes the exact `InteractiveSyncTarget` SHA-256 fingerprint for `sub`.
#[must_use]
pub fn interactive_sync_target(sub: &ChannelSubscriptionState) -> String {
    interactive_sync_target_fingerprint(
        sub.owner_user_id,
        &sub.channel_chat_id,
        sub.message_thread_id,
        &sub.region_id,
        &sub.city,
        &sub.street,
        &sub.house,
        sub.manual_group_key.as_deref(),
        sub.is_all_groups_subscription,
        &sub.selected_line_id,
    )
}

/// Computes the exact `HouseOutageTarget` SHA-256 fingerprint for `sub`.
#[must_use]
pub fn house_outage_target(sub: &ChannelSubscriptionState) -> String {
    house_outage_target_fingerprint(
        sub.owner_user_id,
        &sub.channel_chat_id,
        sub.message_thread_id,
        &sub.region_id,
        &sub.city,
        &sub.street,
        &sub.house,
    )
}

/// Computes `PublicationSnapshotFingerprint` (`PublicationFreshness.cs:18-19`).
#[must_use]
pub fn publication_snapshot_fingerprint(sub: &ChannelSubscriptionState) -> String {
    let appearance_json =
        serde_json::to_string(&sub.post_appearance_settings).unwrap_or_else(|_| "null".into());
    let context = format!(
        "publication:{}:{appearance_json}",
        sub.group_key.as_deref().unwrap_or("")
    );
    let created = dtek_core::time::format_iso8601_o(sub.created_at_utc);
    let rem_cfg = sub
        .reminder_configured_at_utc
        .map(dtek_core::time::format_iso8601_o);
    manage_configuration_fingerprint(
        &context,
        &sub.subscription_id,
        sub.owner_user_id,
        &created,
        &sub.region_id,
        &sub.city,
        &sub.street,
        &sub.house,
        &sub.channel_chat_id,
        sub.message_thread_id,
        sub.is_all_groups_subscription,
        sub.manual_group_key.as_deref(),
        &sub.selected_line_id,
        sub.enabled,
        sub.notify_on_schedule_changes,
        sub.notify_on_outage_info_changes,
        sub.delete_old_message_on_schedule_update,
        sub.reminder_minutes,
        rem_cfg.as_deref(),
        sub.dtek_outage_emergency_only,
        sub.notify_on_restoration_time_changes,
    )
}

/// Canonical delivery source key for metrics (`DeliveryMetrics.cs:16-17`).
#[must_use]
pub fn delivery_source_key(region_id: &str) -> String {
    let trimmed = region_id.trim();
    source_id_for_region(trimmed)
        .map(str::to_string)
        .unwrap_or_else(|| trimmed.to_ascii_lowercase())
}

/// Canonical publication identity key for delivery metrics (`DeliveryMetrics.cs:19-23`).
#[must_use]
pub fn delivery_publication_key(sub: &ChannelSubscriptionState) -> String {
    let mut json = String::with_capacity(160);
    json.push('{');
    push_field_str(&mut json, true, "Target", &interactive_sync_target(sub));
    push_field_str(
        &mut json,
        false,
        "CreatedAtUtc",
        &dtek_core::time::format_iso8601_o(sub.created_at_utc),
    );
    json.push('}');
    sha256_upper(json.as_bytes())
}

/// Builds a `ScheduleDeliveryRecipientKey` for `sub`.
#[must_use]
pub fn delivery_recipient_key(sub: &ChannelSubscriptionState) -> ScheduleDeliveryRecipientKey {
    ScheduleDeliveryRecipientKey {
        source_key: delivery_source_key(&sub.region_id),
        subscription_id: sub.subscription_id.clone(),
        publication_key: delivery_publication_key(sub),
    }
}

/// Builds a no-outages dedup operation key (`NoOutagesDelivery.cs:9-11`).
#[must_use]
pub fn no_outages_operation_key(
    sub: &ChannelSubscriptionState,
    day_key: &str,
    kind: &str,
    schedule_hash: &str,
) -> String {
    let op = dtek_core::schedule::PublishDeduplicationHelper::build_operation_key(
        &sub.subscription_id,
        &sub.channel_chat_id,
        day_key,
        &format!("{}|{schedule_hash}", sub.group_key.as_deref().unwrap_or("")),
    );
    format!("{NO_OUTAGES_OPERATION_PREFIX}{kind}:{op}")
}

#[must_use]
pub fn is_pending_initial_no_outages_notice(state: Option<&DayMessageState>) -> bool {
    state
        .and_then(|s| s.pending_publish_operation_key.as_deref())
        .is_some_and(|k| k.starts_with("schedule:no-outages:initial:"))
}

#[must_use]
pub fn is_pending_advance_no_outages_notice(state: Option<&DayMessageState>) -> bool {
    state
        .and_then(|s| s.pending_publish_operation_key.as_deref())
        .is_some_and(|k| k.starts_with("schedule:no-outages:advance:"))
}

// ── Target Day Epochs & Calendar Helpers ─────────────────────────────────────

/// Resolves local today and tomorrow Unix day epochs from `fact.data` (`HostedService.cs:15642-15690`).
///
/// Before 23:00 local time, tomorrow is skipped if no group has any scheduled outages,
/// matching the C# heuristic that all-`"yes"` before 23:00 means next-day schedule is not yet published.
#[must_use]
pub fn resolve_target_day_epochs(
    schedule_root: &Value,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> Vec<i64> {
    let mut result = Vec::new();
    let Some(data) = schedule_root
        .get("fact")
        .and_then(|f| f.get("data"))
        .and_then(Value::as_object)
    else {
        return result;
    };

    let now_local = now_utc.with_timezone(&tz);
    let today_date = now_local.date_naive();
    let tomorrow_date = today_date.succ_opt();

    let mut epochs: Vec<i64> = data
        .keys()
        .filter_map(|k| k.parse::<i64>().ok())
        .filter(|&e| e > 0)
        .collect();
    epochs.sort_unstable();
    epochs.dedup();

    for epoch in epochs {
        let Some(dt) = DateTime::<Utc>::from_timestamp(epoch, 0) else {
            continue;
        };
        let day = dt.with_timezone(&tz).date_naive();
        if day == today_date {
            result.push(epoch);
            continue;
        }
        if tomorrow_date != Some(day) {
            continue;
        }
        if now_local.hour() < 23
            && !ScheduleCaptionBuilder::any_group_has_outages_for_day(schedule_root, epoch)
        {
            continue;
        }
        result.push(epoch);
    }

    result
}

/// Returns `true` when `day_epoch` falls strictly before today in `tz`.
#[must_use]
pub fn is_expired_publication_day(day_epoch: i64, tz: Tz, now_utc: DateTime<Utc>) -> bool {
    let Some(dt) = DateTime::<Utc>::from_timestamp(day_epoch, 0) else {
        return true;
    };
    dt.with_timezone(&tz).date_naive() < now_utc.with_timezone(&tz).date_naive()
}

/// Returns `true` when `day_epoch` is today's calendar date in `tz`.
#[must_use]
pub fn is_today_in_timezone(day_epoch: i64, tz: Tz, now_utc: DateTime<Utc>) -> bool {
    let Some(dt) = DateTime::<Utc>::from_timestamp(day_epoch, 0) else {
        return false;
    };
    dt.with_timezone(&tz).date_naive() == now_utc.with_timezone(&tz).date_naive()
}

// ── Caption Hashing, Framing & Update Banners (`CaptionRefresh.cs`) ──────────

fn strip_date_first_updated_suffix(text: &str) -> String {
    // Matches `(?:\s*;\s*)?Оновлено:\s*\d{1,2}\.\d{1,2}\.\d{2,4}\s+\d{1,2}:\d{2}\s*$`
    let lower = text.to_lowercase();
    let Some(idx) = lower.rfind("оновлено:") else {
        return text.trim().trim_end_matches(';').trim().to_string();
    };
    let Some(tail) = lower.get(idx + "оновлено:".len()..).map(str::trim) else {
        return text.trim().trim_end_matches(';').trim().to_string();
    };
    // Verify tail looks like `dd.MM.yyyy HH:MM` (contains '.' and ':')
    let mut parts = tail.split_whitespace();
    let looks_date_first = match (parts.next(), parts.next(), parts.next()) {
        (Some(d), Some(t), None) => {
            d.contains('.')
                && d.split('.')
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                && t.contains(':')
                && t.split(':')
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        }
        _ => false,
    };
    if !looks_date_first {
        return text.trim().trim_end_matches(';').trim().to_string();
    }
    let prefix_chars = lower.get(..idx).map_or(0, |s| s.chars().count());
    let prefix: String = text.chars().take(prefix_chars).collect();
    prefix.trim().trim_end_matches(';').trim().to_string()
}

fn normalize_outage_info_for_caption_hash(info: Option<&str>) -> String {
    let norm = normalize_outage_info_text(info)
        .map(|s| strip_outage_info_status_prefix(&s))
        .unwrap_or_default();
    strip_date_first_updated_suffix(&norm)
}

/// Computes the editable caption hash for a published photo (`CaptionRefresh.cs:40-48`).
#[must_use]
pub fn compute_published_caption_hash(
    build: &DayCaptionBuildResult,
    outage_info_for_caption: Option<&str>,
    appearance: Option<&PostAppearanceSettings>,
) -> String {
    let default_appearance = PostAppearanceSettings::default();
    let settings = appearance.unwrap_or(&default_appearance);
    let shows_info = settings.show_outage_info_line
        && outage_info_for_caption.is_some_and(|s| !s.trim().is_empty());
    let info = if shows_info {
        normalize_outage_info_for_caption_hash(outage_info_for_caption)
    } else {
        String::new()
    };
    let payload = format!(
        "caption-v1\u{001f}{}\u{001f}{info}",
        build.caption_meta_signature
    );
    sha256_upper(payload.as_bytes())
}

/// Binds a caption hash to a specific Telegram `message_id`.
#[must_use]
pub fn bind_caption_hash(message_id: i32, caption_hash: &str) -> String {
    format!("{message_id}:{caption_hash}")
}

/// Returns `true` when `stored_caption_hash` is bound to `message_id`.
#[must_use]
pub fn is_caption_hash_bound_to(stored_caption_hash: &str, message_id: i32) -> bool {
    message_id > 0
        && !stored_caption_hash.is_empty()
        && stored_caption_hash.starts_with(&format!("{message_id}:"))
}

/// Records the framing style of a published photo caption (`label`, `banner`, or `group:old>new`).
#[must_use]
pub fn build_caption_frame(
    first_publication: bool,
    group_changed_banner: bool,
    previous_group_key: Option<&str>,
    current_group_key: Option<&str>,
) -> String {
    if first_publication {
        CAPTION_FRAME_DAY_LABEL.to_string()
    } else if group_changed_banner {
        format!(
            "{CAPTION_FRAME_GROUP_CHANGE_PREFIX}{}>{}",
            previous_group_key.unwrap_or("").trim(),
            current_group_key.unwrap_or("").trim()
        )
    } else {
        CAPTION_FRAME_UPDATE_BANNER.to_string()
    }
}

/// Prepends the schedule-update banner (`HostedService.cs:15826-15853`).
#[must_use]
pub fn prepend_schedule_update_banner_with_group(
    caption: &str,
    day_epoch: i64,
    tz: Tz,
    published_at_utc: DateTime<Utc>,
    group_changed: bool,
    previous_group_key: Option<&str>,
    current_group_key: Option<&str>,
) -> String {
    let day_label = resolve_update_day_label(day_epoch, tz, published_at_utc);
    let schedule_updated = format!("Оновлено графік відключень на {day_label}.");
    let prefix = if group_changed {
        let prev_text = format_group_value_for_ui(previous_group_key, "невідомо");
        let curr_text = format_group_value_for_ui(current_group_key, "невідомо");
        let group_change_text = if prev_text == curr_text {
            curr_text
        } else {
            format!("{prev_text} → {curr_text}")
        };
        format!("Змінилась група: {group_change_text}. {schedule_updated}")
    } else {
        schedule_updated
    };

    let decoded_caption = html_unescape_basic(caption.trim());
    let combined = if decoded_caption.is_empty() {
        prefix
    } else {
        format!("{prefix}\n\n{decoded_caption}")
    };
    ScheduleCaptionBuilder::escape_telegram_caption(&combined)
}

fn resolve_update_day_label(day_epoch: i64, tz: Tz, published_at_utc: DateTime<Utc>) -> String {
    let Some(target_dt) = DateTime::<Utc>::from_timestamp(day_epoch, 0) else {
        return String::new();
    };
    let target_day = target_dt.with_timezone(&tz).date_naive();
    let pub_day = published_at_utc.with_timezone(&tz).date_naive();
    match (target_day - pub_day).num_days() {
        0 => "сьогодні".to_string(),
        1 => "завтра".to_string(),
        _ => format_dd_mm_yyyy(target_day),
    }
}

/// Input parameters for rebuilding an existing photo caption in its original frame (`CaptionRefresh.cs:82-104`).
#[derive(Debug, Clone, Copy)]
pub struct FramedCaptionInput<'a> {
    pub frame: &'a str,
    pub schedule_root: &'a Value,
    pub group_key: &'a str,
    pub day_epoch: i64,
    pub address_label: &'a str,
    pub is_group_only: bool,
    pub group_label: Option<&'a str>,
    pub outage_info_for_caption: Option<&'a str>,
    pub tz: Tz,
    pub appearance: Option<&'a PostAppearanceSettings>,
    pub now_utc: DateTime<Utc>,
}

/// Rebuilds the caption of an existing photo in its original frame (`CaptionRefresh.cs:82-104`).
#[must_use]
pub fn build_framed_caption(input: &FramedCaptionInput<'_>) -> Option<String> {
    let FramedCaptionInput {
        frame,
        schedule_root,
        group_key,
        day_epoch,
        address_label,
        is_group_only,
        group_label,
        outage_info_for_caption,
        tz,
        appearance,
        now_utc,
    } = *input;
    if frame == CAPTION_FRAME_DAY_LABEL {
        let day_label = crate::outage_text::resolve_publish_day_label(day_epoch, tz, now_utc);
        return Some(
            ScheduleCaptionBuilder::build_for_publication(
                schedule_root,
                group_key,
                day_epoch,
                day_label,
                address_label,
                group_label,
                outage_info_for_caption,
                tz,
                appearance,
                is_group_only,
            )
            .caption,
        );
    }

    let plain = ScheduleCaptionBuilder::build_for_publication(
        schedule_root,
        group_key,
        day_epoch,
        None,
        address_label,
        group_label,
        outage_info_for_caption,
        tz,
        appearance,
        is_group_only,
    )
    .caption;

    if frame == CAPTION_FRAME_UPDATE_BANNER {
        return Some(prepend_schedule_update_banner_with_group(
            &plain, day_epoch, tz, now_utc, false, None, None,
        ));
    }

    if let Some(rest) = frame.strip_prefix(CAPTION_FRAME_GROUP_CHANGE_PREFIX) {
        let (prev, curr) = match rest.split_once('>') {
            Some((a, b)) => (Some(a), Some(b)),
            None => (Some(rest), None),
        };
        return Some(prepend_schedule_update_banner_with_group(
            &plain, day_epoch, tz, now_utc, true, prev, curr,
        ));
    }

    None
}

/// Decodes basic HTML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&#39;`).
#[must_use]
pub fn html_unescape_basic(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

// ── Schedule Hash, Template Identity & Group Summaries ───────────────────────

#[must_use]
pub fn resolve_schedule_hash(day_message: &DayMessageState) -> &str {
    if !day_message.notification_hash.trim().is_empty() {
        &day_message.notification_hash
    } else {
        &day_message.content_hash
    }
}

#[must_use]
pub fn is_legacy_schedule_hash_state(day_message: &DayMessageState) -> bool {
    day_message.notification_hash.trim().is_empty()
        || day_message.notification_hash == day_message.content_hash
}

#[must_use]
pub fn is_schedule_hash_equivalent(
    previous_schedule_hash: Option<&str>,
    current_schedule_hash: &str,
    legacy_current_schedule_hash: &str,
) -> bool {
    let Some(prev) = previous_schedule_hash.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    prev == current_schedule_hash || prev == legacy_current_schedule_hash
}

#[must_use]
pub fn has_schedule_image_template_changed(
    previous: Option<&DayMessageState>,
    current_identity: &str,
) -> bool {
    let Some(prev) = previous else {
        return false;
    };
    if prev.message_id <= 0 || is_no_outages_notice_content_hash(Some(&prev.content_hash)) {
        return false;
    }
    let prev_id = if prev.image_template_identity.trim().is_empty() {
        "standard"
    } else {
        prev.image_template_identity.as_str()
    };
    prev_id != current_identity
}

#[must_use]
pub fn image_template_operation_group_key(group_key: &str, template_identity: &str) -> String {
    if template_identity.trim().is_empty() || template_identity == "standard" {
        group_key.to_string()
    } else {
        format!("{group_key}|image:{template_identity}")
    }
}

/// Builds PNG filename matching C# `BuildPngFileName` (`gpv3-2-day-d<epoch>.png`).
#[must_use]
pub fn build_publication_png_file_name(group_key: &str, day_epoch: i64) -> String {
    let safe_group = group_key.to_ascii_lowercase().replace('.', "-");
    format!("{safe_group}-day-d{day_epoch}.png")
}

/// Builds a JSON map of per-group slot summaries for all-groups change detection (`PublicationFreshness.cs:35-47`).
#[must_use]
pub fn build_group_schedule_summaries_json(schedule: &Value, day_epoch: i64, tz: Tz) -> String {
    let mut summaries: BTreeMap<String, String> = BTreeMap::new();
    let day_key = day_epoch.to_string();
    if let Some(groups) = schedule
        .get("fact")
        .and_then(|f| f.get("data"))
        .and_then(|d| d.get(&day_key))
        .and_then(Value::as_object)
    {
        for group_name in groups.keys() {
            let caption = ScheduleCaptionBuilder::build(
                schedule, group_name, day_epoch, None, "", None, None, tz, None,
            );
            summaries.insert(
                group_name.clone(),
                if caption.has_schedule_data {
                    caption.schedule_slots_summary
                } else {
                    String::new()
                },
            );
        }
    }
    serde_json::to_string(&summaries).unwrap_or_else(|_| "{}".into())
}

/// Returns `true` when any group's remaining (non-past) slots changed between two all-groups summaries.
#[must_use]
pub fn have_meaningful_group_schedule_changes(
    previous_json: Option<&str>,
    current_json: &str,
    day_epoch: i64,
    now_utc: DateTime<Utc>,
    tz: Tz,
) -> bool {
    let Some(prev_str) = previous_json.filter(|s| !s.trim().is_empty()) else {
        return true;
    };
    let Ok(previous) = serde_json::from_str::<HashMap<String, String>>(prev_str) else {
        return true;
    };
    let Ok(current) = serde_json::from_str::<HashMap<String, String>>(current_json) else {
        return true;
    };
    if current.is_empty() || previous.len() != current.len() {
        return true;
    }
    current
        .iter()
        .any(|(group, curr_val)| match previous.get(group) {
            None => true,
            Some(prev_val) => ScheduleNotificationTimeHelper::has_meaningful_change(
                Some(prev_val.as_str()),
                Some(curr_val.as_str()),
                day_epoch,
                now_utc,
                tz,
            ),
        })
}

// ── Telegram Result Classifiers ──────────────────────────────────────────────

#[must_use]
pub fn is_message_not_modified(result: &TelegramApiResult) -> bool {
    if result.success {
        return false;
    }
    contains_ci(result.error_text.as_deref(), "message is not modified")
        || contains_ci(result.response_body.as_deref(), "message is not modified")
}

#[must_use]
pub fn is_delete_message_result_successful(result: &TelegramApiResult) -> bool {
    // A missing post already satisfies the request. A refusal leaves it in the chat.
    result.success
        || contains_ci(result.error_text.as_deref(), "message to delete not found")
        || contains_ci(
            result.response_body.as_deref(),
            "message to delete not found",
        )
}

#[must_use]
pub fn is_message_level_edit_rejection(result: &TelegramApiResult) -> bool {
    if result.status_code != Some(400) {
        return false;
    }
    let desc = result.error_text.as_deref().unwrap_or("");
    MESSAGE_LEVEL_EDIT_REJECTIONS
        .iter()
        .any(|needle| contains_ci(Some(desc), needle))
}

#[must_use]
pub fn is_edit_not_found_or_uneditable(result: &TelegramApiResult) -> bool {
    if result.success {
        return false;
    }
    contains_ci(result.error_text.as_deref(), "message to edit not found")
        || contains_ci(result.response_body.as_deref(), "message to edit not found")
        || contains_ci(result.error_text.as_deref(), "message can't be edited")
        || contains_ci(result.response_body.as_deref(), "message can't be edited")
}

#[must_use]
pub fn is_rate_limited(result: &TelegramApiResult) -> bool {
    !result.success && dtek_net::telegram::is_rate_limited(result)
}

/// Uses the transport's bounded retry delay, falling back to Telegram's text description.
#[must_use]
pub fn read_retry_after(result: &TelegramApiResult) -> Option<Duration> {
    if let Some(delay) = dtek_net::telegram::read_result_retry_after(result) {
        return Duration::from_std(delay).ok();
    }
    if let Some(err) = result.error_text.as_deref() {
        let lower = err.to_ascii_lowercase();
        if let Some(idx) = lower.find("retry after ") {
            if let Some(tail) = lower.get(idx + 12..) {
                let digits: String = tail
                    .trim_start()
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                if let Ok(secs) = digits.parse::<i64>() {
                    if secs > 0 {
                        return Some(Duration::seconds(secs.min(86_400)));
                    }
                }
            }
        }
    }
    None
}

/// Computes bounded retry delay for rejected house-outage / reminder deliveries (`HouseOutageNotifications.cs:179-194`).
#[must_use]
pub fn house_notice_retry_delay(result: &TelegramApiResult) -> Duration {
    let mut secs = 30_i64;
    if let Some(retry) = read_retry_after(result) {
        if retry.num_seconds() > secs {
            secs = retry.num_seconds();
        }
    }
    Duration::seconds(secs.clamp(1, 86_400))
}

#[must_use]
pub fn contains_ci(text: Option<&str>, pattern: &str) -> bool {
    text.is_some_and(|t| {
        t.to_ascii_lowercase()
            .contains(&pattern.to_ascii_lowercase())
    })
}

// ── Schedule Change Details, Notifications & Daily Change History ────────────

pub fn append_schedule_change_detail(
    details: &mut Vec<ScheduleSlotsChangeDetail>,
    day_epoch: i64,
    publish_day_label: Option<&str>,
    tz: Tz,
    previous_summary: Option<&str>,
    current_summary: Option<&str>,
) {
    let day_label = match publish_day_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(lbl) => lbl.to_string(),
        None => DateTime::<Utc>::from_timestamp(day_epoch, 0)
            .map(|dt| format_dd_mm_yyyy(dt.with_timezone(&tz).date_naive()))
            .unwrap_or_else(|| day_epoch.to_string()),
    };
    details.push(ScheduleSlotsChangeDetail {
        day_epoch,
        day_label,
        previous_schedule_slots_summary: previous_summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        current_schedule_slots_summary: current_summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    });
}

/// Filters out changes where the remaining (non-past) slots did not change.
#[must_use]
pub fn filter_meaningful_schedule_change_details(
    details: &[ScheduleSlotsChangeDetail],
    now_utc: DateTime<Utc>,
    tz: Tz,
) -> Vec<ScheduleSlotsChangeDetail> {
    details
        .iter()
        .filter(|change| {
            let prev = ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                change.previous_schedule_slots_summary.as_deref(),
                change.day_epoch,
                now_utc,
                tz,
            );
            let curr = ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                change.current_schedule_slots_summary.as_deref(),
                change.day_epoch,
                now_utc,
                tz,
            );
            prev != curr
        })
        .cloned()
        .collect()
}

/// Attempts to build the concise "outages cancelled" notification text (`HostedService.cs:8471-8523`).
#[must_use]
pub fn try_build_schedule_cancellation_notification_text(
    details: &[ScheduleSlotsChangeDetail],
    now_utc: DateTime<Utc>,
    tz: Tz,
) -> Option<String> {
    if details.is_empty() {
        return None;
    }
    let mut ordered = details.to_vec();
    ordered.sort_by_key(|c| c.day_epoch);

    let mut day_labels = Vec::with_capacity(ordered.len());
    for change in &ordered {
        let prev_norm = normalize_schedule_summary_for_strict_notification(
            &ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                change.previous_schedule_slots_summary.as_deref(),
                change.day_epoch,
                now_utc,
                tz,
            ),
        );
        let curr_norm = normalize_schedule_summary_for_strict_notification(
            &ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                change.current_schedule_slots_summary.as_deref(),
                change.day_epoch,
                now_utc,
                tz,
            ),
        );
        let was_scheduled = !extract_outage_intervals(&prev_norm).is_empty();
        let none_now =
            curr_norm.eq_ignore_ascii_case("немає") || curr_norm.to_lowercase() == "немає";
        if !was_scheduled || !none_now {
            return None;
        }
        day_labels.push(change.day_label.clone());
    }

    let mut seen = HashSet::new();
    let mut unique_labels = Vec::new();
    for raw in day_labels {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed.strip_prefix("На ").unwrap_or(trimmed).to_string();
        if seen.insert(cleaned.clone()) {
            unique_labels.push(cleaned);
        }
    }
    if unique_labels.is_empty() {
        return None;
    }

    Some(if unique_labels.len() == 1 {
        let only = unique_labels.first().map(String::as_str).unwrap_or("");
        format!("✅ Графік погодинних відключень скасовано на {only}.")
    } else {
        format!(
            "✅ Графік погодинних відключень скасовано на дні: {}.",
            unique_labels.join(", ")
        )
    })
}

/// Input parameters for building a schedule-change notification message (`HostedService.cs:8258-8301`).
#[derive(Debug, Clone, Copy)]
pub struct ScheduleChangeNotificationInput<'a> {
    pub address_label: &'a str,
    pub include_address: bool,
    pub previous_group_key: Option<&'a str>,
    pub current_group_key: Option<&'a str>,
    pub group_changed: bool,
    pub schedule_changed: bool,
    pub details: &'a [ScheduleSlotsChangeDetail],
    pub now_utc: DateTime<Utc>,
    pub tz: Tz,
}

/// Builds a schedule-change notification message (`HostedService.cs:8258-8301`).
#[must_use]
pub fn build_schedule_change_notification(input: &ScheduleChangeNotificationInput<'_>) -> String {
    let ScheduleChangeNotificationInput {
        address_label,
        include_address,
        previous_group_key,
        current_group_key,
        group_changed,
        schedule_changed,
        details,
        now_utc,
        tz,
    } = *input;
    if group_changed {
        let msg = format!(
            "Група: {} → {}",
            format_group_value_for_ui(previous_group_key, "невідомо"),
            format_group_value_for_ui(current_group_key, "невідомо")
        );
        return attach_address_to_schedule_notification(&msg, address_label, include_address);
    }

    if !schedule_changed || details.is_empty() {
        return attach_address_to_schedule_notification(
            "Оновлено години відключень.",
            address_label,
            include_address,
        );
    }

    if let Some(cancel_msg) =
        try_build_schedule_cancellation_notification_text(details, now_utc, tz)
    {
        return attach_address_to_schedule_notification(
            &cancel_msg,
            address_label,
            include_address,
        );
    }

    let mut ordered = details.to_vec();
    ordered.sort_by_key(|c| c.day_epoch);
    let mut parts = Vec::with_capacity(ordered.len());
    for change in &ordered {
        let prev = normalize_schedule_summary_for_strict_notification(
            &ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                change.previous_schedule_slots_summary.as_deref(),
                change.day_epoch,
                now_utc,
                tz,
            ),
        );
        let curr = normalize_schedule_summary_for_strict_notification(
            &ScheduleNotificationTimeHelper::format_relevant_schedule_summary(
                change.current_schedule_slots_summary.as_deref(),
                change.day_epoch,
                now_utc,
                tz,
            ),
        );
        let shift = ScheduleNotificationTimeHelper::describe_interval_shift(
            change.previous_schedule_slots_summary.as_deref().unwrap_or_default(),
            change.current_schedule_slots_summary.as_deref().unwrap_or_default(),
            change.day_epoch,
            now_utc,
            tz,
        );
        let label = &change.day_label;
        parts.push(match shift {
            Some(explanation) => format!("{label}:\n{explanation}\nСтало: {curr}"),
            None => format!("{label}:\nБуло: {prev}\nСтало: {curr}"),
        });
    }
    let body = if parts.is_empty() {
        "Оновлено години відключень.".to_string()
    } else {
        parts.join("\n\n")
    };
    attach_address_to_schedule_notification(&body, address_label, include_address)
}

/// Builds a legacy outage-info change notification (`HostedService.cs:8569-8580`).
#[must_use]
pub fn build_outage_info_change_notification(
    address_label: &str,
    include_address: bool,
    previous_outage_info: Option<&str>,
    current_outage_info: Option<&str>,
) -> String {
    let format_info = |val: Option<&str>| -> String {
        let raw = val
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("немає");
        format!(
            "\"{}\"",
            sanitize_for_telegram_html(&truncate_text(raw, 180))
        )
    };
    let prev = format_info(previous_outage_info);
    let curr = format_info(current_outage_info);
    if include_address {
        format!(
            "ℹ️ Для адреси {} змінилась додаткова інформація: {prev} → {curr}.",
            sanitize_for_telegram_html(address_label)
        )
    } else {
        format!("ℹ️ Змінилась додаткова інформація: {prev} → {curr}.")
    }
}

/// Prunes `subscription.change_history` to items from today's local date in `tz`.
pub fn prune_daily_change_history(
    subscription: &mut ChannelSubscriptionState,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> bool {
    let today = now_utc.with_timezone(&tz).date_naive();
    let orig_len = subscription.change_history.len();
    subscription
        .change_history
        .retain(|item| item.timestamp_utc.with_timezone(&tz).date_naive() == today);
    subscription
        .change_history
        .sort_by_key(|item| item.timestamp_utc);
    subscription.change_history.len() != orig_len
}

/// Input parameters describing a daily change-history entry (`HostedService.cs:8768-8808`).
#[derive(Debug, Clone, Copy)]
pub struct ChangeHistoryInput<'a> {
    pub group_changed: bool,
    pub schedule_changed: bool,
    pub outage_info_changed: bool,
    pub previous_group_key: Option<&'a str>,
    pub current_group_key: Option<&'a str>,
    pub details: &'a [ScheduleSlotsChangeDetail],
    pub previous_outage_info: Option<&'a str>,
    pub current_outage_info: Option<&'a str>,
}

/// Appends a daily change history entry and trims to 200 items (`HostedService.cs:8768-8808`).
pub fn append_daily_change_history_entry(
    subscription: &mut ChannelSubscriptionState,
    input: &ChangeHistoryInput<'_>,
    tz: Tz,
    now_utc: DateTime<Utc>,
) {
    prune_daily_change_history(subscription, tz, now_utc);
    let summary = build_change_history_summary_in_tz(input, tz);
    subscription
        .change_history
        .push(SubscriptionChangeHistoryItem {
            timestamp_utc: now_utc,
            group_changed: input.group_changed,
            schedule_changed: input.schedule_changed,
            outage_info_changed: input.outage_info_changed,
            summary,
        });
    if subscription.change_history.len() > MAX_DAILY_HISTORY_ITEMS {
        let remove = subscription.change_history.len() - MAX_DAILY_HISTORY_ITEMS;
        subscription.change_history.drain(0..remove);
    }
}

#[must_use]
pub fn build_change_history_summary(input: &ChangeHistoryInput<'_>) -> String {
    build_change_history_summary_in_tz(input, dtek_core::time::KYIV_TZ)
}

#[must_use]
pub fn build_change_history_summary_in_tz(input: &ChangeHistoryInput<'_>, tz: Tz) -> String {
    let ChangeHistoryInput {
        group_changed,
        schedule_changed,
        outage_info_changed,
        previous_group_key,
        current_group_key,
        details,
        previous_outage_info,
        current_outage_info,
    } = *input;
    let mut parts = Vec::new();
    if group_changed {
        parts.push(format!(
            "група {} -> {}",
            format_group_value_for_ui(previous_group_key, "невідомо"),
            format_group_value_for_ui(current_group_key, "невідомо")
        ));
    }
    if schedule_changed {
        if details.is_empty() {
            parts.push("години відключень".to_string());
        } else {
            let mut ordered = details.to_vec();
            ordered.sort_by_key(|c| c.day_epoch);
            let items: Vec<String> = ordered
                .into_iter()
                .map(|c| {
                    let lbl = if c.day_label.trim().is_empty() {
                        DateTime::<Utc>::from_timestamp(c.day_epoch, 0)
                            .map(|dt| format_dd_mm_yyyy(dt.with_timezone(&tz).date_naive()))
                            .unwrap_or_else(|| c.day_epoch.to_string())
                    } else {
                        c.day_label.trim().to_string()
                    };
                    let prev = normalize_schedule_summary_for_strict_notification(
                        c.previous_schedule_slots_summary
                            .as_deref()
                            .unwrap_or("невідомо"),
                    );
                    let curr = normalize_schedule_summary_for_strict_notification(
                        c.current_schedule_slots_summary
                            .as_deref()
                            .unwrap_or("невідомо"),
                    );
                    format!("{lbl}: {prev} -> {curr}")
                })
                .collect();
            parts.push(format!("години відключень: {}", items.join(", ")));
        }
    }
    if outage_info_changed {
        let prev = previous_outage_info
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("немає");
        let curr = current_outage_info
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("немає");
        parts.push(format!("дод. інформація: \"{prev}\" -> \"{curr}\""));
    }
    if parts.is_empty() {
        "Оновлення без зафіксованих змін.".to_string()
    } else {
        format!("Змінено: {}.", parts.join("; "))
    }
}

/// Extracts compact group-specific JSON payload for manual-group resolved-schedule audit logs.
#[must_use]
pub fn build_relevant_schedule_for_group_log_json(
    schedule_json: &str,
    group_key: &str,
) -> Option<String> {
    if schedule_json.trim().is_empty() || group_key.trim().is_empty() {
        return None;
    }
    let root: Value = serde_json::from_str(schedule_json).ok()?;
    let fact = root.get("fact")?.as_object()?;
    let fact_data = fact.get("data")?.as_object()?;

    let mut all_epochs: Vec<i64> = fact_data
        .keys()
        .filter_map(|k| k.parse::<i64>().ok())
        .filter(|&e| e > 0)
        .collect();
    all_epochs.sort_unstable();
    all_epochs.dedup();
    let &first_epoch = all_epochs.first()?;

    let today_from_fact = fact.get("today").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    });
    let today_epoch = today_from_fact
        .filter(|e| all_epochs.contains(e))
        .unwrap_or(first_epoch);

    let tomorrow_epoch = all_epochs
        .iter()
        .copied()
        .find(|&e| e > today_epoch)
        .or_else(|| all_epochs.iter().copied().find(|&e| e != today_epoch));

    let mut target_epochs = vec![today_epoch];
    if let Some(tom) = tomorrow_epoch {
        if tom > 0 && tom != today_epoch {
            target_epochs.push(tom);
        }
    }

    let mut day_schedules = serde_json::Map::new();
    for epoch in target_epochs {
        let key = epoch.to_string();
        if let Some(group_node) = fact_data
            .get(&key)
            .and_then(Value::as_object)
            .and_then(|day| day.get(group_key))
        {
            day_schedules.insert(key, group_node.clone());
        }
    }
    if day_schedules.is_empty() {
        return None;
    }

    let update_timestamp = read_json_scalar_str(&root, "updateTimestamp")
        .or_else(|| fact.get("update").and_then(json_value_scalar_str));
    let preset = root.get("preset").and_then(Value::as_object);
    let group_label = preset
        .and_then(|p| p.get("sch_names"))
        .and_then(Value::as_object)
        .and_then(|n| n.get(group_key))
        .and_then(Value::as_str);
    let time_zone_slots = preset
        .and_then(|p| p.get("time_zone"))
        .filter(|v| v.is_object())
        .cloned();
    let time_types = preset
        .and_then(|p| p.get("time_type"))
        .filter(|v| v.is_object())
        .cloned();

    let payload = json!({
        "groupKey": group_key,
        "groupLabel": group_label,
        "updateTimestamp": update_timestamp,
        "todayEpoch": today_epoch,
        "tomorrowEpoch": tomorrow_epoch.filter(|&e| e > 0),
        "daySchedules": day_schedules,
        "timeZoneSlots": time_zone_slots,
        "timeTypes": time_types,
    });
    serde_json::to_string(&payload).ok()
}

// ── Schedule Version Stamp (`RegionalPublication.cs:199-276`) ────────────────

/// Returns `true` when `source_url` targets Mykolaiv (`off.energy.mk.ua`).
#[must_use]
pub fn is_mykolaiv_schedule_source(source_url: Option<&str>) -> bool {
    let Some(raw) = source_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    url::Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .is_some_and(|host| host.eq_ignore_ascii_case(MYKOLAIV_SOURCE_HOST))
}

/// Reads the supplier's version stamp for ordering regional snapshots, returning `None`
/// for Mykolaiv or unreadable/far-future timestamps (`RegionalPublication.cs:199-276`).
#[must_use]
pub fn read_schedule_version_stamp(
    root: &Value,
    source_url: Option<&str>,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if is_mykolaiv_schedule_source(source_url) {
        return None;
    }
    read_schedule_source_update(root, tz, now_utc)
}

/// Parses supplier version stamp from OE metadata (`preset.schedule_source.updated_at`)
/// or `fact.update` / `preset.updateFact`.
#[must_use]
pub fn read_schedule_source_update(
    root: &Value,
    tz: Tz,
    now_utc: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let stamp = parse_schedule_source_update(root, tz)?;
    (stamp <= now_utc + Duration::days(1)).then_some(stamp)
}

fn parse_schedule_source_update(root: &Value, tz: Tz) -> Option<DateTime<Utc>> {
    let obj = root.as_object()?;
    if let Some(source) = obj
        .get("preset")
        .and_then(Value::as_object)
        .and_then(|p| p.get("schedule_source"))
        .and_then(Value::as_object)
    {
        if matches!(
            source.get("name").and_then(Value::as_str),
            Some("OE_OUTAGE_DATA" | "eos_ua")
        ) {
            let updated = source
                .get("updated_at")
                .and_then(Value::as_str)
                .map(str::trim)?;
            if !updated.contains('T') || !has_explicit_utc_offset(updated) {
                return None;
            }
            return DateTime::parse_from_rfc3339(updated)
                .ok()
                .map(|dt| dt.with_timezone(&Utc));
        }
    }

    let raw = obj
        .get("fact")
        .and_then(Value::as_object)
        .and_then(|f| f.get("update"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("preset")
                .and_then(Value::as_object)
                .and_then(|p| p.get("updateFact"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })?;

    const FORMATS: &[&str] = &[
        "%d.%m.%Y %H:%M",
        "%d.%m.%Y %H:%M:%S",
        "%H:%M %d.%m.%Y",
        "%H:%M:%S %d.%m.%Y",
    ];
    for fmt in FORMATS {
        if let Ok(local) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(local_to_utc_lenient(local, tz));
        }
    }

    // Try flexible single-digit day/month/hour formats (`d.M.yyyy H:mm[:ss]` / `H:mm[:ss] d.M.yyyy`)
    if let Some(local) = parse_flexible_dotted_local_datetime(raw) {
        return Some(local_to_utc_lenient(local, tz));
    }

    // ISO-8601 with or without offset
    if raw.contains('T') || raw.contains(' ') {
        if has_explicit_utc_offset(raw) {
            if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
                return Some(dt.with_timezone(&Utc));
            }
        }
        for fmt in [
            "%Y-%m-%dT%H:%M:%S",
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%dT%H:%M",
            "%Y-%m-%d %H:%M",
        ] {
            if let Ok(local) = NaiveDateTime::parse_from_str(raw, fmt) {
                return Some(local_to_utc_lenient(local, tz));
            }
        }
    }

    None
}

fn has_explicit_utc_offset(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.last().is_some_and(|&b| b == b'Z' || b == b'z') {
        return true;
    }
    // +HH:MM or -HH:MM
    if let Some([sign, h1, h2, b':', m1, m2]) = bytes.last_chunk::<6>() {
        if matches!(sign, b'+' | b'-')
            && h1.is_ascii_digit()
            && h2.is_ascii_digit()
            && m1.is_ascii_digit()
            && m2.is_ascii_digit()
        {
            return true;
        }
    }
    // +HHMM or -HHMM
    if let Some([sign, h1, h2, m1, m2]) = bytes.last_chunk::<5>() {
        return matches!(sign, b'+' | b'-')
            && h1.is_ascii_digit()
            && h2.is_ascii_digit()
            && m1.is_ascii_digit()
            && m2.is_ascii_digit();
    }
    false
}

fn parse_flexible_dotted_local_datetime(raw: &str) -> Option<NaiveDateTime> {
    let mut parts = raw.split_whitespace();
    let first = parts.next()?;
    let second = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (date_str, time_str) = if first.contains('.') && second.contains(':') {
        (first, second)
    } else if first.contains(':') && second.contains('.') {
        (second, first)
    } else {
        return None;
    };
    let mut d = date_str.split('.');
    let day = d.next()?.parse::<u32>().ok()?;
    let month = d.next()?.parse::<u32>().ok()?;
    let year = d.next()?.parse::<i32>().ok()?;
    if d.next().is_some() {
        return None;
    }
    let mut t = time_str.split(':');
    let hour = t.next()?.parse::<u32>().ok()?;
    let min = t.next()?.parse::<u32>().ok()?;
    let sec = match t.next() {
        Some(s) => s.parse::<u32>().ok()?,
        None => 0,
    };
    if t.next().is_some() {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    date.and_hms_opt(hour, min, sec)
}

// ── Data API House Outage & Regional Snapshot Adapters ───────────────────────

/// Reads a fresh house-outage observation from a Data API subscription (`DtekDataApiHouseOutageAdapter.cs`).
#[must_use]
pub fn read_house_outage_observation(
    row: &DtekDataApiSubscription,
) -> Option<HouseOutageObservation> {
    if !row.enabled
        || !row.monitoring_active
        || row.is_stale
        || row.data_status.as_ref().map(|d| d.status.as_str()) != Some("current")
    {
        return None;
    }
    let last_checked = row.last_checked_at.as_deref()?;
    DateTime::parse_from_rfc3339(last_checked.trim()).ok()?;

    let state = row.state.as_ref()?.as_object()?;
    if state.get("address_available").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let address = state.get("address")?.as_object()?;
    if (
        json_obj_scalar(address, "source_id").as_deref(),
        json_obj_scalar(address, "settlement").as_deref(),
        json_obj_scalar(address, "street").as_deref(),
        json_obj_scalar(address, "building").as_deref(),
    ) != (
        Some(row.source_id.as_str()),
        Some(row.settlement.as_str()),
        Some(row.street.as_str()),
        Some(row.building.as_str()),
    ) {
        return None;
    }

    let outage = state.get("outage")?.as_object()?;
    let reported = outage.get("reported").and_then(Value::as_bool)?;
    let kind = json_obj_scalar(outage, "kind")?;
    let reason = json_obj_scalar(outage, "reason")?;
    let sub_type = json_obj_scalar(outage, "sub_type")?;
    let start = json_obj_scalar(outage, "start_text")?;
    let end = json_obj_scalar(outage, "end_text")?;

    if !matches!(
        kind.as_str(),
        "none" | "planned" | "emergency" | "stabilization" | "unknown"
    ) {
        return None;
    }

    if !reported {
        return (kind == "none").then(|| HouseOutageObservation {
            reported: false,
            kind: "none".to_string(),
            reason: String::new(),
            sub_type: String::new(),
            start_text: String::new(),
            end_text: String::new(),
        });
    }

    if kind == "none"
        || (sub_type.trim().is_empty() && start.trim().is_empty() && end.trim().is_empty())
    {
        return None;
    }

    Some(HouseOutageObservation {
        reported: true,
        kind,
        reason: reason.trim().to_string(),
        sub_type: sub_type.trim().to_string(),
        start_text: start.trim().to_string(),
        end_text: end.trim().to_string(),
    })
}

/// Checks whether a local subscription matches a Data API personal address row.
#[must_use]
pub fn data_api_address_matches(
    local: &ChannelSubscriptionState,
    address: &DtekDataApiSubscription,
) -> bool {
    source_id_for_region(&local.region_id) == Some(address.source_id.as_str())
        && data_api_settlement(&local.region_id, &local.city) == address.settlement
        && local.street == address.street
        && local.house == address.building
}

/// Returns `true` when `local` represents a personal DTEK address subscription (not all-groups / group-only).
#[must_use]
pub fn is_data_api_personal_address(local: &ChannelSubscriptionState) -> bool {
    !local.is_all_groups_subscription
        && supports_address_collection(Some(&local.region_id))
        && !local.street.trim().is_empty()
        && !local.house.trim().is_empty()
}

/// Returns `true` when `local` supports DTEK house-outage push notifications.
#[must_use]
pub fn supports_dtek_house_outage_notifications(local: &ChannelSubscriptionState) -> bool {
    is_data_api_personal_address(local)
        && local
            .manual_group_key
            .as_deref()
            .is_none_or(|m| m.trim().is_empty())
}

/// Returns `true` when `local` supports scheduled 15/30-minute outage reminders.
#[must_use]
pub fn supports_schedule_reminders(local: &ChannelSubscriptionState) -> bool {
    !local.is_all_groups_subscription && supports_address_collection(Some(&local.region_id))
}

/// Adapts a central Data API region schedule and optional address rows into a `DtekRegionSnapshot`.
#[must_use]
pub fn data_api_region_to_legacy_snapshot(
    region_id: &str,
    region: &DtekDataApiRegionSchedule,
    requests: &[DtekAddressLookupRequest],
    subscriptions_by_legacy_key: &HashMap<String, DtekDataApiSubscription>,
    region_affiliation: Option<&str>,
    preferred_groups: Option<&HashMap<String, String>>,
    include_reference_schedules: bool,
) -> DtekRegionSnapshot {
    if source_id_for_region(region_id) != Some(region.source_id.as_str())
        || !region.fact.is_object()
        || !region.preset.is_object()
    {
        return DtekRegionSnapshot::failed(
            "Не вдалося прочитати графік регіону. Повторимо перевірку автоматично.",
        );
    }
    if region.is_stale {
        return DtekRegionSnapshot::failed(
            "Збережений графік регіону застарів; очікуємо оновлення.",
        );
    }

    let mut results = HashMap::new();
    for req in requests {
        let Some(sub) = subscriptions_by_legacy_key.get(&req.subscription_key) else {
            results.insert(
                req.subscription_key.clone(),
                DtekAddressLookupResult {
                    success: false,
                    error: Some("Адресу ще не підключено до відстеження.".into()),
                    ..DtekAddressLookupResult::default()
                },
            );
            continue;
        };
        if (
            sub.source_id.as_str(),
            sub.settlement.as_str(),
            sub.street.as_str(),
            sub.building.as_str(),
        ) != (
            region.source_id.as_str(),
            data_api_settlement(region_id, &req.city),
            req.street.as_str(),
            req.house.as_str(),
        ) {
            results.insert(
                req.subscription_key.clone(),
                DtekAddressLookupResult {
                    success: false,
                    error: Some("Адресу ще не підключено до відстеження.".into()),
                    ..DtekAddressLookupResult::default()
                },
            );
            continue;
        }
        let pref_group = preferred_groups
            .and_then(|m| m.get(&req.subscription_key))
            .map(String::as_str);
        let mut res = if include_reference_schedules {
            data_api_subscription_to_publication_lookup(sub, pref_group, None, true, 0, false)
        } else {
            data_api_subscription_to_lookup(sub, pref_group, None, 0, false)
        };
        res.data_status = sub.data_status.clone();
        results.insert(req.subscription_key.clone(), res);
    }

    let aff = region_affiliation.unwrap_or(&region.affiliation);
    let schedule_json = json!({
        "regionId": region_id,
        "regionAffiliation": aff,
        "fact": region.fact,
        "preset": region.preset,
    })
    .to_string();

    let api_snapshot = (region.snapshot_id > 0).then(|| DataApiSnapshotObservation {
        snapshot_id: region.snapshot_id,
        observed_at_utc: DateTime::parse_from_rfc3339(region.observed_at.trim())
            .ok()
            .map(|dt| dt.with_timezone(&Utc)),
    });

    DtekRegionSnapshot::ok(
        schedule_json.clone(),
        results,
        Some(schedule_json),
        api_snapshot,
    )
}

/// Adapts one `DtekDataApiSubscription` to a strict `DtekAddressLookupResult` (`DtekDataApiScheduleAdapter.ToLegacyLookup`).
#[must_use]
pub fn data_api_subscription_to_lookup(
    subscription: &DtekDataApiSubscription,
    preferred_group_key: Option<&str>,
    preferred_line_id: Option<&str>,
    previous_line_count: i32,
    line_selection_needs_confirmation: bool,
) -> DtekAddressLookupResult {
    let failed = |msg: &str| DtekAddressLookupResult {
        success: false,
        error: Some(msg.to_string()),
        ..DtekAddressLookupResult::default()
    };
    let waiting = |msg: &str| DtekAddressLookupResult {
        success: false,
        error: Some(msg.to_string()),
        disposition: if subscription.schedule_fallback.is_none() {
            DtekAddressLookupDisposition::Waiting
        } else {
            DtekAddressLookupDisposition::ReferenceOnly
        },
        ..DtekAddressLookupResult::default()
    };

    if !subscription.enabled || !subscription.monitoring_active {
        return failed("Відстеження адреси призупинено.");
    }
    let Some(state) = subscription.state.as_ref().and_then(Value::as_object) else {
        return waiting("Очікуємо підтверджені дані цього будинку.");
    };
    let Some(address) = state.get("address").and_then(Value::as_object) else {
        return failed("Отримано стан іншої адреси.");
    };
    if (
        json_obj_scalar(address, "source_id").as_deref(),
        json_obj_scalar(address, "settlement").as_deref(),
        json_obj_scalar(address, "street").as_deref(),
        json_obj_scalar(address, "building").as_deref(),
    ) != (
        Some(subscription.source_id.as_str()),
        Some(subscription.settlement.as_str()),
        Some(subscription.street.as_str()),
        Some(subscription.building.as_str()),
    ) {
        return failed("Отримано стан іншої адреси.");
    }

    let Some(available) = state.get("address_available").and_then(Value::as_bool) else {
        return failed("Отримано неповний стан будинку.");
    };
    let Some(applicable) = state.get("schedule_applicable").and_then(Value::as_bool) else {
        return failed("Отримано неповний стан будинку.");
    };
    let Some(outage) = state.get("outage").and_then(Value::as_object) else {
        return failed("Отримано неповний стан будинку.");
    };

    if !available {
        return waiting("Постачальник тимчасово не підтверджує дані цього будинку.");
    }
    if !applicable {
        let emergency = state
            .get("schedule_status")
            .and_then(Value::as_object)
            .and_then(|s| json_obj_scalar(s, "reason"))
            .as_deref()
            == Some("emergency_without_hourly_schedule");
        return DtekAddressLookupResult {
            success: false,
            disposition: if emergency {
                DtekAddressLookupDisposition::EmergencyWithoutSchedule
            } else {
                DtekAddressLookupDisposition::Waiting
            },
            error: Some(
                "Постачальник не підтверджує застосовність погодинного графіка до цього будинку."
                    .into(),
            ),
            ..DtekAddressLookupResult::default()
        };
    }

    let retained = subscription.is_stale;
    if retained
        && (subscription.data_status.as_ref().map(|d| d.status.as_str()) != Some("retained")
            || subscription
                .telegram_compat
                .as_ref()
                .is_none_or(|c| c.version != 1 || !c.verified)
            || subscription
                .last_checked_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
                .is_none())
    {
        return waiting("Очікуємо підтвердження збережених даних будинку.");
    }

    let Some(all_lines) = state.get("lines").and_then(Value::as_array) else {
        return failed("Постачальник ще не підтвердив лінії живлення.");
    };

    let pref_line = preferred_line_id.map(str::trim).filter(|s| !s.is_empty());
    let candidates: Vec<&Value> = match pref_line {
        Some(lid) => all_lines
            .iter()
            .filter(|line| {
                line.as_object()
                    .and_then(|o| json_obj_scalar(o, "id"))
                    .as_deref()
                    == Some(lid)
            })
            .collect(),
        None => all_lines.iter().collect(),
    };
    if pref_line.is_some() && candidates.len() != 1 {
        return waiting("Постачальник поки не підтверджує вибрану лінію будинку.");
    }

    if let Some(status_val) = state.get("schedule_status") {
        let availability = status_val
            .as_object()
            .and_then(|o| json_obj_scalar(o, "availability"));
        if !matches!(
            availability.as_deref(),
            Some("available" | "context_only" | "unavailable" | "unknown")
        ) {
            return failed("Отримано некоректний стан погодинного графіка.");
        }
        if availability.as_deref() != Some("available") {
            return waiting("Погодинний графік будинку поки недоступний.");
        }
    }

    let mut groups: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut line_groups: Vec<(Option<String>, String)> = Vec::new();
    for line in &candidates {
        let Some(lo) = line.as_object() else {
            return failed("Не визначено групу однієї з ліній живлення.");
        };
        if lo
            .get("schedule")
            .and_then(Value::as_object)
            .and_then(|s| s.get("context_only"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            return waiting("Графік лінії зараз має лише довідковий характер.");
        }
        let Some(group) = json_obj_scalar(lo, "group").filter(|s| !s.trim().is_empty()) else {
            return waiting("Постачальник ще не підтвердив групу однієї з ліній живлення.");
        };
        groups
            .entry(group.clone())
            .or_insert_with(|| json_obj_scalar(lo, "group_name"));
        line_groups.push((json_obj_scalar(lo, "id"), group));
    }

    let normalized_pref = preferred_group_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|g| {
            let up = g.to_ascii_uppercase();
            if up.starts_with("GPV") {
                up
            } else {
                format!("GPV{up}")
            }
        });

    let single_line = (line_groups.len() == 1)
        .then(|| line_groups.first())
        .flatten();

    if pref_line.is_some()
        && (line_selection_needs_confirmation
            || (previous_line_count > 0 && previous_line_count != all_lines.len() as i32))
        && single_line
            .is_some_and(|(_, g)| normalized_pref.as_deref().is_some_and(|p| p != g.as_str()))
    {
        return DtekAddressLookupResult {
            success: false,
            disposition: DtekAddressLookupDisposition::Waiting,
            requires_line_selection: true,
            error: Some(
                "Перелік ліній будинку змінився; перевірте вибір лінії в налаштуваннях адреси."
                    .into(),
            ),
            ..DtekAddressLookupResult::default()
        };
    }

    let preferred_match = normalized_pref.as_deref().and_then(|p| {
        groups
            .keys()
            .find(|k| ordinal_ignore_case_eq(k, p))
            .cloned()
    });

    if groups.len() > 1 && preferred_match.is_none() && pref_line.is_none() {
        return failed(
            "Будинок має кілька груп живлення; окреме відображення ліній ще не підключене.",
        );
    }
    if groups.is_empty() {
        return waiting("Постачальник ще не підтвердив групу живлення цього будинку.");
    }

    let selected_group = if let Some((_, only_group)) = single_line.filter(|_| pref_line.is_some())
    {
        only_group.clone()
    } else if let Some(pref) = preferred_match {
        pref
    } else if let Some(first) = groups.keys().next() {
        first.clone()
    } else {
        return waiting("Постачальник ще не підтвердив групу живлення цього будинку.");
    };

    let matching_lines: Vec<&(Option<String>, String)> = line_groups
        .iter()
        .filter(|(_, g)| g == &selected_group)
        .collect();
    let line_id = if let Some((only_id, _)) = single_line.filter(|_| pref_line.is_some()) {
        only_id.clone()
    } else if matching_lines.len() == 1 {
        matching_lines.first().and_then(|(id, _)| id.clone())
    } else {
        None
    };

    let mut sub_type = json_obj_scalar(outage, "sub_type")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if sub_type.is_none()
        && subscription.id > 0
        && subscription
            .telegram_compat
            .as_ref()
            .is_none_or(|c| c.version != 1 || !c.verified)
    {
        return waiting(DtekAddressLookupResult::PENDING_ADDRESS_DETAILS);
    }
    if sub_type.is_none() {
        if let Some(compat) = subscription
            .telegram_compat
            .as_ref()
            .filter(|c| c.version == 1 && c.verified)
        {
            sub_type = compat
                .outage_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }
    let start = json_obj_scalar(outage, "start_text")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let end = json_obj_scalar(outage, "end_text")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let updated = json_obj_scalar(outage, "source_update")
        .or_else(|| json_obj_scalar(state, "source_update"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let outage_info = build_legacy_outage_info(
        sub_type.as_deref(),
        start.as_deref(),
        end.as_deref(),
        updated.as_deref(),
    );

    DtekAddressLookupResult {
        success: true,
        group_key: Some(selected_group.clone()),
        line_id,
        line_count: all_lines.len() as i32,
        requires_line_selection: false,
        group_not_reported: false,
        disposition: if retained {
            DtekAddressLookupDisposition::Retained
        } else {
            DtekAddressLookupDisposition::Normal
        },
        group_label: Some(build_manual_group_label(&selected_group)),
        outage_sub_type: sub_type,
        outage_start_date: start,
        outage_end_date: end,
        outage_update_timestamp: updated,
        outage_info,
        error: None,
        data_status: subscription.data_status.clone(),
    }
}

/// Publication lookup with optional saved-group / fallback reference graph (`ToLegacyPublicationLookup`).
#[must_use]
pub fn data_api_subscription_to_publication_lookup(
    subscription: &DtekDataApiSubscription,
    preferred_group_key: Option<&str>,
    preferred_line_id: Option<&str>,
    allow_saved_group_fallback: bool,
    previous_line_count: i32,
    line_selection_needs_confirmation: bool,
) -> DtekAddressLookupResult {
    let confirmed = data_api_subscription_to_lookup(
        subscription,
        preferred_group_key,
        preferred_line_id,
        previous_line_count,
        line_selection_needs_confirmation,
    );
    let reference_lookup =
        |group: &str, lid: Option<&str>, req_sel: bool| DtekAddressLookupResult {
            success: true,
            disposition: DtekAddressLookupDisposition::ReferenceOnly,
            line_id: lid.map(str::to_string),
            requires_line_selection: req_sel,
            group_key: Some(group.to_string()),
            group_label: Some(format!(
                "{} (довідковий графік)",
                build_manual_group_label(group)
            )),
            ..DtekAddressLookupResult::default()
        };

    if allow_saved_group_fallback
        && confirmed.success
        && confirmed.disposition == DtekAddressLookupDisposition::Retained
    {
        if let Some(gk) = confirmed.group_key.as_deref() {
            return reference_lookup(gk, confirmed.line_id.as_deref(), false);
        }
    }
    if confirmed.success
        || !confirmed.is_deferred()
        || confirmed.disposition == DtekAddressLookupDisposition::EmergencyWithoutSchedule
        || subscription
            .state
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|s| s.get("schedule_applicable"))
            .and_then(Value::as_bool)
            == Some(false)
    {
        return confirmed;
    }

    if allow_saved_group_fallback {
        if let Some(pref) = preferred_group_key.filter(|g| is_strict_gpv_key(g)) {
            return reference_lookup(pref, preferred_line_id, confirmed.requires_line_selection);
        }
    }

    if let Some(fb) = &subscription.schedule_fallback {
        if fb.status == "available"
            && fb.display_schedule
            && !fb.group_confirmed
            && fb.groups.len() == 1
            && fb.lines.len() == 1
        {
            if let (Some(group), Some(line)) = (fb.groups.first(), fb.lines.first()) {
                let context_only = line
                    .schedule
                    .as_object()
                    .and_then(|s| s.get("context_only"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let pref_ok = preferred_group_key
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none_or(|p| ordinal_ignore_case_eq(p, group));
                if is_strict_gpv_key(group) && line.group == *group && context_only && pref_ok {
                    return reference_lookup(
                        group,
                        preferred_line_id,
                        confirmed.requires_line_selection,
                    );
                }
            }
        }
    }

    confirmed
}

fn build_legacy_outage_info(
    sub_type: Option<&str>,
    start: Option<&str>,
    end: Option<&str>,
    updated: Option<&str>,
) -> Option<String> {
    if sub_type.is_none() && start.is_none() && end.is_none() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(s) = sub_type {
        parts.push(s.to_string());
    }
    if start.is_some() || end.is_some() {
        let range = format!("{} - {}", start.unwrap_or(""), end.unwrap_or(""))
            .trim()
            .trim_matches('-')
            .trim()
            .to_string();
        if !range.is_empty() {
            parts.push(range);
        }
    }
    if let Some(u) = updated {
        parts.push(format!("Оновлено: {u}"));
    }
    Some(parts.join("; "))
}

// ── Delivery Views & Diagnostics Formatting ──────────────────────────────────

/// Builds the manage-card delivery status view (`DeliveryView.cs:35-69`).
#[must_use]
pub fn build_publication_delivery_view(
    local: &ChannelSubscriptionState,
    address: Option<&DtekDataApiSubscription>,
    return_list_page: i32,
) -> PublicationDeliveryView {
    let page = return_list_page.max(0);
    let Some(address) = address else {
        return PublicationDeliveryView {
            notice: Some(
                "Збережену адресу не вдалося підтвердити. Перевірте «Адреси» перед увімкненням надсилання."
                    .into(),
            ),
            buttons: Vec::new(),
            back_button: Some(("⬅️ До адрес".into(), format!("shared:list:{page}"))),
        };
    };

    let back_button = Some((
        "⬅️ До адреси".into(),
        format!("shared:open:{}|{page}", address.id),
    ));
    let mut buttons = Vec::new();
    if !address.enabled {
        buttons.push(vec![(
            "▶️ Увімкнути адресу".into(),
            format!("shared:resume:{}|{page}", address.id),
        )]);
        let mut notice = "Адресу призупинено в усіх каналах, групах і сповіщеннях у боті. Увімкнення тільки цього підключення не відновить графіки.".to_string();
        if !local.enabled {
            notice.push_str(" Це підключення також призупинено окремо.");
        }
        return PublicationDeliveryView {
            notice: Some(notice),
            buttons,
            back_button,
        };
    }
    if !address.monitoring_active {
        return PublicationDeliveryView {
            notice: Some(
                "Збір даних адреси призупинено. Зверніться до адміністратора; налаштування цього підключення збережено."
                    .into(),
            ),
            buttons,
            back_button,
        };
    }
    let is_private = local
        .channel_chat_id
        .trim()
        .parse::<i64>()
        .is_ok_and(|id| id > 0);
    let notice = if local.enabled {
        if is_private {
            "Сповіщення в боті: увімкнено."
        } else {
            "Надсилання: увімкнено для цього підключення."
        }
    } else if is_private {
        "Сповіщення в боті: призупинено. Надсилання в канали й групи не змінено."
    } else {
        "Надсилання: призупинено лише для цього підключення. Збережена адреса та інші підключення не змінені."
    };
    PublicationDeliveryView {
        notice: Some(notice.into()),
        buttons,
        back_button,
    }
}

/// Maps internal delivery diagnostic reason codes to Ukrainian UI labels (`DeliveryDiagnostics.cs:48-69`).
#[must_use]
pub fn delivery_reason_label(reason: &str) -> &str {
    match reason {
        "queued" => "чекає черги",
        "unknown" => "причину ще не записано",
        "publishing" => "виконується спроба",
        "delivered" => "сповіщено",
        "unchanged" => "без змін",
        "failed" => "помилка доставки",
        "superseded" => "підключення змінилося",
        "blocked" => "користувач заблокував бота",
        "unknown-send" => "очікування після невизначеної відповіді Telegram",
        "chat-quota" | "same-chat-queue" => "ліміт повідомлень у чаті",
        "telegram-cooldown" => "пауза Telegram",
        "republish-cooldown" | "recently-published" => "пауза після попередньої публікації",
        "publication-lock" => "інша публікація вже виконується",
        "unconfirmed" | "changed-since-confirmation" => "очікує перевірки адреси",
        "regular-turn-newer" | "regular-turn-after-change" => "очікує звичайної перевірки адреси",
        "group-transition" | "line-confirmation" => "потрібне підтвердження групи або лінії",
        "house-not-confirmed" | "house_data_unconfirmed" | "awaiting_house_observation" => {
            "немає підтверджених даних будинку"
        }
        "street_data_unconfirmed" => "постачальник не підтвердив перелік будинків",
        "provider_backoff" => "пауза після збою постачальника",
        "collection_paused" => "збирання даних адреси призупинено",
        "house-unreadable" => "не вдалося прочитати дані будинку",
        "house-inactive" => "відстеження будинку призупинено",
        "no-regional-data" => "очікує графіка регіону",
        "provider_error" => "помилка постачальника",
        "observation_expired" => "дані адреси застаріли",
        "no-group" => "очікує визначення групи",
        "sync-error" => "потрібна повторна перевірка адреси",
        "not-published-yet" => "потрібна перша звичайна публікація",
        "paused" => "підписка на паузі",
        "gone" => "підписку видалено",
        "region" | "route" | "changed-target" => "підключення змінилося",
        "render-error" => "помилка генерації PNG",
        "telegram-error" => "помилка Telegram",
        "rate-limited" => "Telegram обмежив частоту",
        "data-unavailable" => "очікує даних джерела",
        "delivery-exception" => "помилка обробки доставки",
        "pending-publication" => "очікує наступної спроби публікації",
        other => other,
    }
}

/// Formats millisecond delivery durations for Ukrainian admin reports (`DeliveryMetrics.cs:354-360`).
#[must_use]
pub fn format_delivery_duration(milliseconds: Option<f64>) -> String {
    let Some(ms) = milliseconds else {
        return "—".to_string();
    };
    let clamped = ms.max(0.0);
    let total_secs = clamped / 1000.0;
    if total_secs >= 60.0 {
        let mins = (total_secs / 60.0).floor() as u64;
        let secs = (total_secs as u64) % 60;
        format!("{mins} хв {secs} с")
    } else if total_secs >= 1.0 {
        format!("{total_secs:.1} с")
    } else {
        format!("{clamped:.0} мс")
    }
}

#[must_use]
pub fn delivery_status_label(status: &str) -> &'static str {
    match status {
        "completed" => "завершено",
        "superseded" => "замінено новішим графіком",
        "partial" => "частину пропущено",
        _ => "триває",
    }
}

#[must_use]
pub fn delivery_stage_label(stage: &str) -> &str {
    match stage {
        "render" => "PNG/очікування",
        "prefetch" => "підготовка PNG",
        "access" => "доступ API",
        "save" => "БД",
        "send" => "Telegram",
        "fetch" => "дані",
        other => other,
    }
}

/// Truncates text cleanly without splitting HTML entities (`DeliveryDiagnostics.cs:73-88`).
#[must_use]
pub fn diagnostic_text(value: Option<&str>, limit: usize) -> String {
    let encoded = sanitize_for_telegram_html(&truncate_text(value.unwrap_or(""), limit));
    if encoded.chars().count() <= limit {
        return encoded;
    }
    if limit <= 1 {
        return "…".to_string();
    }
    let mut prefix: String = encoded.chars().take(limit - 1).collect();
    if let Some(amp) = prefix.rfind('&') {
        if prefix.get(amp..).is_some_and(|tail| !tail.contains(';')) {
            prefix.truncate(amp);
        }
    }
    let _ = write!(prefix, "…");
    prefix
}

// ── Small Shared Utilities ───────────────────────────────────────────────────

#[must_use]
pub fn format_group_value_for_ui(group_key: Option<&str>, fallback: &str) -> String {
    let Some(raw) = group_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_string();
    };
    build_manual_group_label(raw)
}

#[must_use]
pub fn resolve_subscription_group_text_for_ui(
    sub: &ChannelSubscriptionState,
    fallback: &str,
) -> String {
    let key = sub
        .manual_group_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(sub.group_key.as_deref())
        .or(sub.group_label.as_deref());
    format_group_value_for_ui(key, fallback)
}

#[must_use]
pub fn resolve_day_notification_reply_message_id(state: Option<&DayMessageState>) -> Option<i32> {
    let s = state?;
    s.manual_reply_message_id
        .filter(|&id| id > 0)
        .or_else(|| (s.message_id > 0).then_some(s.message_id))
}

#[must_use]
pub fn resolve_preferred_schedule_message_id(
    sub: &ChannelSubscriptionState,
    day_epochs: &[i64],
) -> Option<i32> {
    for &epoch in day_epochs {
        if let Some(id) =
            resolve_day_notification_reply_message_id(sub.day_messages.get(&epoch.to_string()))
        {
            return Some(id);
        }
    }
    sub.day_messages
        .values()
        .find_map(|s| resolve_day_notification_reply_message_id(Some(s)))
}

#[must_use]
pub fn truncate_text(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let trimmed = value.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    if max_chars <= 3 {
        return trimmed.chars().take(max_chars).collect();
    }
    let prefix: String = trimmed.chars().take(max_chars - 3).collect();
    format!("{prefix}...")
}

#[must_use]
pub fn normalize_error_text(error: &str) -> String {
    let collapsed: String = error.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_text(&collapsed, 500)
}

fn read_json_scalar_str(node: &Value, prop: &str) -> Option<String> {
    node.as_object()?.get(prop).and_then(json_value_scalar_str)
}

fn json_obj_scalar(obj: &serde_json::Map<String, Value>, prop: &str) -> Option<String> {
    obj.get(prop).and_then(json_value_scalar_str)
}

fn json_value_scalar_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(true) => Some("true".to_string()),
        Value::Bool(false) => Some("false".to_string()),
        _ => None,
    }
}

/// Converts a slice of `ScheduleSlotsChangeDetail` into `ScheduleChangeTimeSnapshot` for `ScheduleNotificationTimeHelper`.
#[must_use]
pub fn to_time_snapshots(details: &[ScheduleSlotsChangeDetail]) -> Vec<ScheduleChangeTimeSnapshot> {
    details
        .iter()
        .map(|d| ScheduleChangeTimeSnapshot {
            day_epoch: d.day_epoch,
            current_schedule_slots_summary: d.current_schedule_slots_summary.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_honors_telegram_rate_limit_even_when_http_status_differs() {
        let body = r#"{"ok":false,"error_code":429,"parameters":{"retry_after":90}}"#;
        let limited = TelegramApiResult::failed(
            Some(400),
            Some("Retry after 10".into()),
            Some(body.into()),
            true,
        );
        assert!(is_rate_limited(&limited));
        assert_eq!(house_notice_retry_delay(&limited), Duration::seconds(90));
        assert!(!is_rate_limited(&TelegramApiResult::ok(
            Some(200),
            Some(1),
            Some(body.into())
        )));
        assert!(!is_rate_limited(&TelegramApiResult::failed(
            Some(400),
            None,
            Some(r#"{"ok":false,"error_code":400}"#.into()),
            true
        )));
    }

    #[test]
    fn publication_retry_delay_uses_text_fallback_and_bounds_both_sources() {
        let limited = TelegramApiResult::failed(
            Some(429),
            Some("Too Many Requests: retry after 75 seconds".into()),
            Some(r#"{"parameters":{"retry_after":0}}"#.into()),
            true,
        );
        assert!(is_rate_limited(&limited));
        assert_eq!(read_retry_after(&limited), Some(Duration::seconds(75)));

        let huge = i64::MAX;
        let body = json!({"parameters": {"retry_after": huge}}).to_string();
        for (text, body) in [
            (None, Some(body)),
            (Some(format!("Retry after {huge}")), None),
        ] {
            let result = TelegramApiResult::failed(Some(429), text, body, true);
            assert_eq!(read_retry_after(&result), Some(Duration::days(1)));
        }
    }
}
