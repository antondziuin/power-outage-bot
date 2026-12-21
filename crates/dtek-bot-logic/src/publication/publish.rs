//! Core day-schedule publication pipeline: personal & all-groups publishing, dedup & pending-send
//! guards, quiet-hours `disable_notification`, no-outages notices, in-place caption refresh,
//! photo regeneration, 403 blocked / missing-chat handling, and resolved-schedule audit persistence.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use parking_lot::RwLock;
use serde_json::Value;

use dtek_core::comparers::ordinal_ignore_case_eq;
use dtek_core::display::{
    DayCaptionBuildResult, ScheduleCaptionBuilder, ScheduleNotificationTimeHelper,
};
use dtek_core::models::{
    BotDataApiTelegramTransition, ChannelSubscriptionState, DayMessageState,
    DtekAddressLookupRequest, ResolvedAddressScheduleEntry, TelegramApiResult,
};
use dtek_core::schedule::{PublishDeduplicationHelper, ScheduleChangeBaseline};

use crate::error::{BotLogicError, BotResult};
use crate::outage_text::{
    build_advance_no_outages_notification_hash, build_advance_no_outages_notification_text,
    build_no_outages_notice_content_hash, build_no_outages_schedule_update_text,
    build_no_outages_today_notification_text, is_no_outages_notice_content_hash,
    normalize_outage_info_text, resolve_publish_day_label,
};
use crate::parsing::{sanitize_for_telegram_html, ALL_GROUPS_SENTINEL};
use crate::ports::{
    BotPorts, BotRuntimeConfig, EditPhotoMediaRequest, FunnelStage, SendLane, SendPhotoRequest,
    SendTextRequest,
};
use crate::publication::flow::{
    append_schedule_change_detail, bind_caption_hash, build_caption_frame, build_framed_caption,
    build_group_schedule_summaries_json, build_publication_png_file_name,
    compute_published_caption_hash, data_api_address_matches, data_api_subscription_to_lookup,
    has_schedule_image_template_changed, have_meaningful_group_schedule_changes,
    html_unescape_basic, image_template_operation_group_key, interactive_sync_target,
    is_caption_hash_bound_to, is_data_api_personal_address, is_delete_message_result_successful,
    is_edit_not_found_or_uneditable, is_expired_publication_day, is_legacy_schedule_hash_state,
    is_message_level_edit_rejection, is_message_not_modified, is_pending_advance_no_outages_notice,
    is_pending_initial_no_outages_notice, is_rate_limited, is_schedule_hash_equivalent,
    is_today_in_timezone, no_outages_operation_key, prepend_schedule_update_banner_with_group,
    publication_snapshot_fingerprint, read_retry_after, resolve_day_notification_reply_message_id,
    resolve_schedule_hash, CaptionRefresh, FramedCaptionInput, PendingPublishRollback,
    PublishResult, CAPTION_FRAME_DAY_LABEL,
};
use crate::state::{
    is_blocked_user_telegram_failure, is_subscription_recipient_blocked_in_state,
    telegram_publication_pause_reason, StateCommand, StateHandle,
    MISSING_TELEGRAM_CHAT_PAUSE_ERROR,
};

const CHAT_REJECTION_COOLDOWN_SECS: i64 = 10 * 60;
const MISSING_CHAT_NOTICE_RETRY_SECS: i64 = 60;

/// Thread-safe per-chat Telegram cooldown tracker (`_telegramChatCooldownUntil`).
#[derive(Debug, Default)]
pub struct ChatCooldownTracker {
    cooldowns: RwLock<HashMap<String, DateTime<Utc>>>,
    missing_chat_notice_retry_at: RwLock<HashMap<String, DateTime<Utc>>>,
}

impl ChatCooldownTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `chat_id` is currently in a cooldown window.
    #[must_use]
    pub fn is_cooling_down(&self, chat_id: &str, now_utc: DateTime<Utc>) -> bool {
        self.cooldowns
            .read()
            .get(chat_id)
            .is_some_and(|&until| until > now_utc)
    }

    /// Returns the cooldown deadline if active.
    #[must_use]
    pub fn cooldown_until(&self, chat_id: &str, now_utc: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.cooldowns
            .read()
            .get(chat_id)
            .copied()
            .filter(|&until| until > now_utc)
    }

    /// Starts or extends a per-chat cooldown based on Telegram's `retry_after` or `fallback`.
    pub fn start_cooldown(
        &self,
        chat_id: &str,
        result: &TelegramApiResult,
        now_utc: DateTime<Utc>,
        fallback: Option<Duration>,
    ) {
        let raw_delay = read_retry_after(result)
            .or(fallback)
            .unwrap_or_else(|| Duration::seconds(30));
        let delay = Duration::seconds(raw_delay.num_seconds().clamp(1, 3600));
        let until = now_utc + delay;
        let mut map = self.cooldowns.write();
        map.entry(chat_id.to_string())
            .and_modify(|curr| {
                if until > *curr {
                    *curr = until;
                }
            })
            .or_insert(until);
    }

    /// Removes expired chat cooldown entries.
    pub fn prune(&self, now_utc: DateTime<Utc>) {
        self.cooldowns
            .write()
            .retain(|_, &mut until| until > now_utc);
        self.missing_chat_notice_retry_at
            .write()
            .retain(|_, &mut until| until > now_utc);
    }

    /// Checks and reserves a 1-minute retry window for missing-chat owner notifications.
    pub fn try_reserve_missing_chat_notice(
        &self,
        subscription_id: &str,
        now_utc: DateTime<Utc>,
    ) -> bool {
        let mut map = self.missing_chat_notice_retry_at.write();
        if map
            .get(subscription_id)
            .is_some_and(|&until| until > now_utc)
        {
            return false;
        }
        map.insert(
            subscription_id.to_string(),
            now_utc + Duration::seconds(MISSING_CHAT_NOTICE_RETRY_SECS),
        );
        true
    }

    /// Clears the retry guard after a missing-chat notice is delivered.
    pub fn clear_missing_chat_notice_retry(&self, subscription_id: &str) {
        self.missing_chat_notice_retry_at
            .write()
            .remove(subscription_id);
    }
}

/// One changed planned interval can be described without implying that a
/// possible outage has been confirmed or that the whole day was cancelled.
fn interval_change_line(old: &str, new: &str) -> Option<String> {
    fn intervals(summary: &str) -> Option<Vec<&str>> {
        let raw = summary.strip_prefix("відключення: ")?;
        let intervals: Vec<_> = raw.split(", ").collect();
        intervals
            .iter()
            .all(|slot| {
                slot.len() == 11
                    && slot.bytes().enumerate().all(|(i, b)| match i {
                        2 | 8 => b == b':',
                        5 => b == b'-',
                        _ => b.is_ascii_digit(),
                    })
            })
            .then_some(intervals)
    }
    let before = intervals(old)?;
    let after = intervals(new)?;
    let removed = before
        .iter()
        .filter(|t| !after.contains(t))
        .collect::<Vec<_>>();
    let added = after
        .iter()
        .filter(|t| !before.contains(t))
        .collect::<Vec<_>>();
    match (&removed[..], &added[..]) {
        ([was], [now]) if was[5..] == now[5..] => Some(format!(
            "Початок відключення о {} замість {}.",
            &now[..5],
            &was[..5]
        )),
        ([was], [now]) if was[..5] == now[..5] => Some(format!(
            "Планове завершення о {} замість {}.",
            &now[6..],
            &was[6..]
        )),
        ([was], [now]) => Some(format!("Було {was} → стало {now}.")),
        ([], [now]) => Some(format!("Додано відключення {now}.")),
        ([was], []) => Some(format!("Прибрано інтервал {was}.")),
        _ => None,
    }
}

const TEXT_FALLBACK_FRAME: &str = "text|";

/// The same pre-send check, deduplication key, and post-send receipt apply to
/// both media and the human-readable schedule used when the renderer fails.
async fn send_schedule(
    ctx: &PublishContext<'_>,
    request: SendPhotoRequest,
    text_fallback: bool,
    can_send: &(dyn Fn() -> bool + Send + Sync),
) -> BotResult<TelegramApiResult> {
    if text_fallback {
        super::health::record_text_fallback();
        let text = SendTextRequest {
            chat_id: request.chat_id,
            text: request.caption,
            lane: request.lane,
            remove_reply_keyboard: false,
            message_thread_id: request.message_thread_id,
            disable_notification: request.disable_notification,
            reply_to_message_id: request.reply_to_message_id,
        };
        ctx.ports
            .telegram
            .send_publication_text(&ctx.config.bot.bot_token, text, can_send)
            .await
    } else {
        ctx.ports
            .telegram
            .send_publication_photo(&ctx.config.bot.bot_token, request, can_send)
            .await
    }
}

fn is_superseded_response(res: &TelegramApiResult) -> bool {
    res.status_code == Some(409) && res.error_text.as_deref() == Some("publication_superseded")
}

/// Optional hook passed during regional fan-out to enforce chat minute quotas and count accepted sends.
pub trait RegionalQuotaHook: Send + Sync {
    fn record_render(&self, _elapsed: std::time::Duration) {}
    fn is_at_minute_limit(&self, chat_id: &str, now_utc: DateTime<Utc>) -> bool;
    fn record_accepted_send(&self, chat_id: &str, accepted_at_utc: DateTime<Utc>);
    fn is_current_version(&self) -> bool {
        true
    }
}

/// Shared execution context passed to publication functions.
#[derive(Clone, Copy)]
pub struct PublishContext<'a> {
    pub ports: &'a BotPorts,
    pub state: &'a StateHandle,
    pub config: &'a BotRuntimeConfig,
    pub cooldowns: &'a ChatCooldownTracker,
    pub lane: SendLane,
    pub now_utc: DateTime<Utc>,
    pub regional_quota: Option<&'a dyn RegionalQuotaHook>,
    pre_patch_fingerprint: Option<&'a str>,
}

impl<'a> PublishContext<'a> {
    #[must_use]
    pub fn new(
        ports: &'a BotPorts,
        state: &'a StateHandle,
        config: &'a BotRuntimeConfig,
        cooldowns: &'a ChatCooldownTracker,
        lane: SendLane,
        now_utc: DateTime<Utc>,
    ) -> Self {
        Self {
            ports,
            state,
            config,
            cooldowns,
            lane,
            now_utc,
            regional_quota: None,
            pre_patch_fingerprint: None,
        }
    }

    #[must_use]
    pub fn with_now_utc(mut self, now_utc: DateTime<Utc>) -> Self {
        self.now_utc = now_utc;
        self
    }

    #[must_use]
    pub fn with_regional_quota(mut self, hook: &'a dyn RegionalQuotaHook) -> Self {
        self.regional_quota = Some(hook);
        self
    }

    #[must_use]
    pub fn with_pre_patch_fingerprint(mut self, fingerprint: Option<&'a str>) -> Self {
        self.pre_patch_fingerprint = fingerprint;
        self
    }

    /// Checks whether a subscription snapshot is still enabled, unblocked, and unchanged in state.
    #[must_use]
    pub fn is_publication_snapshot_current(
        &self,
        subscription_id: &str,
        expected_fingerprint: &str,
        expected_user_revision: i64,
    ) -> bool {
        if !self.config.bot.enabled {
            return false;
        }
        if let Some(hook) = self.regional_quota {
            if !hook.is_current_version() {
                return false;
            }
        }
        let snap = self.state.snapshot();
        let Some(mut current) = snap.subscriptions.get(subscription_id).cloned() else {
            return false;
        };
        self.state.apply_live_publication_overlay(&mut current);
        let current_fp = publication_snapshot_fingerprint(&current);
        current.enabled
            && !is_subscription_recipient_blocked_in_state(&snap, &current, 0)
            && !self
                .ports
                .telegram
                .is_private_recipient_blocked(&self.config.bot.bot_token, current.owner_user_id)
            && (current_fp == expected_fingerprint
                || self.pre_patch_fingerprint.is_some_and(|pre| current_fp == pre))
            && self.state.data_api_user_revision(current.owner_user_id) == expected_user_revision
    }

    /// Checks whether a subscription target (`InteractiveSyncTarget`) is still current.
    #[must_use]
    pub fn is_requested_publication_current(
        &self,
        subscription_id: &str,
        expected_target: &str,
        expected_user_revision: i64,
    ) -> bool {
        if !self.config.bot.enabled {
            return false;
        }
        let snap = self.state.snapshot();
        let Some(mut current) = snap.subscriptions.get(subscription_id).cloned() else {
            return false;
        };
        self.state.apply_live_publication_overlay(&mut current);
        current.enabled
            && !is_subscription_recipient_blocked_in_state(&snap, &current, 0)
            && interactive_sync_target(&current) == expected_target
            && self.state.data_api_user_revision(current.owner_user_id) == expected_user_revision
    }

    fn is_at_minute_limit(&self, chat_id: &str) -> bool {
        self.regional_quota
            .is_some_and(|hook| hook.is_at_minute_limit(chat_id, self.now_utc))
    }

    fn record_accepted_send(&self, chat_id: &str) {
        if let Some(hook) = self.regional_quota {
            hook.record_accepted_send(chat_id, self.now_utc);
        }
    }
}

/// Checks whether a subscription still exists and passes optional Data API owner/address access checks.
pub async fn can_deliver_publication(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    expected_fingerprint: &str,
    expected_user_revision: i64,
    use_data_api_access_check: bool,
) -> BotResult<bool> {
    if !ctx.is_publication_snapshot_current(
        &subscription.subscription_id,
        expected_fingerprint,
        expected_user_revision,
    ) {
        return Ok(false);
    }

    if use_data_api_access_check && ctx.config.data_api_configured() {
        if let Some(api) = &ctx.ports.data_api {
            let allowed = check_data_api_publication_access(ctx, api.as_ref(), subscription).await;
            if !allowed {
                return Ok(false);
            }
        }
    }

    Ok(ctx.is_publication_snapshot_current(
        &subscription.subscription_id,
        expected_fingerprint,
        expected_user_revision,
    ))
}

async fn check_data_api_publication_access(
    ctx: &PublishContext<'_>,
    api: &dyn crate::ports::DataApiPort,
    sub: &ChannelSubscriptionState,
) -> bool {
    let routing = ctx.state.data_api_routing(ctx.config);
    if !crate::data_api::is_data_api_publication_active(ctx.config, &routing, sub, ctx.now_utc) {
        return true;
    }
    let db_path = ctx.config.state_db_path();
    let bot_id = routing.bot_id;
    if is_data_api_personal_address(sub) {
        let fallback_bindings = if routing.saved_bindings.is_empty() {
            Some(
                ctx.ports
                    .data_api_store
                    .get_bindings(&db_path, bot_id)
                    .await
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        let bindings = fallback_bindings
            .as_ref()
            .unwrap_or(&routing.saved_bindings);
        let Some(binding) = bindings.get(&sub.subscription_id) else {
            return false;
        };
        if binding.bot_id != bot_id || binding.telegram_user_id != sub.owner_user_id {
            return false;
        }
        match api
            .get_subscription(sub.owner_user_id, binding.user_subscription_id)
            .await
        {
            Ok(addr) => {
                addr.enabled && addr.monitoring_active && data_api_address_matches(sub, &addr)
            }
            Err(_) => false,
        }
    } else {
        match api.get_user(sub.owner_user_id).await {
            Ok(owner) => {
                owner.enabled
                    && owner
                        .telegram_blocked_at
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty())
            }
            Err(BotLogicError::DataApi {
                status_code: Some(404),
                ..
            }) => true,
            Err(_) => false,
        }
    }
}

/// Optional group-change and no-outages flags for [`publish_today_and_tomorrow`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PublishDayOptions<'a> {
    pub group_changed: bool,
    pub previous_group_key: Option<&'a str>,
    pub current_group_key: Option<&'a str>,
    pub publish_no_outages_today_notice: bool,
    pub fresh_outage_info: Option<&'a str>,
}

/// Publishes today and tomorrow schedules for a single-group or address subscription.
///
/// Faithfully ports `PublishTodayAndTomorrowAsync` (`HostedService.cs:6685-7438`) without WidgetsBeta.
pub async fn publish_today_and_tomorrow(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    schedule_json: &str,
    schedule_root: &Value,
    day_epochs: &[i64],
    tz: Tz,
    options: PublishDayOptions<'_>,
) -> BotResult<PublishResult> {
    let PublishDayOptions {
        group_changed,
        previous_group_key,
        current_group_key,
        publish_no_outages_today_notice,
        fresh_outage_info,
    } = options;
    let publication_fingerprint = publication_snapshot_fingerprint(subscription);
    let publication_target = interactive_sync_target(subscription);
    let publication_user_revision = ctx.state.data_api_user_revision(subscription.owner_user_id);
    let publication_chat_id = subscription.channel_chat_id.clone();
    let publication_thread_id = subscription.message_thread_id;

    if !ctx.is_publication_snapshot_current(
        &subscription.subscription_id,
        &publication_fingerprint,
        publication_user_revision,
    ) {
        return Ok(PublishResult::superseded());
    }

    let Some(publication_group_key) = subscription
        .group_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Ok(PublishResult::failed("Group key is empty."));
    };

    let state_db_path = ctx.config.state_db_path();
    let base_data_dir = ctx.config.resolved_data_dir();
    let template_identity = ctx.ports.renderer.image_template_identity(subscription);
    let pending_ttl =
        Duration::seconds(PublishDeduplicationHelper::DEFAULT_PENDING_OPERATION_TTL_SECS);

    let mut active_day_keys = HashSet::new();
    let mut unavailable_day_keys = Vec::new();
    let mut schedule_changed = false;
    let mut has_pending_publish = false;
    let mut schedule_change_details = Vec::new();
    let mut caption_refreshes = Vec::new();
    let mut main_message_published = false;
    let mut notification_reply_message_id: Option<i32> = None;

    for &day_epoch in day_epochs {
        if !ctx.is_publication_snapshot_current(
            &subscription.subscription_id,
            &publication_fingerprint,
            publication_user_revision,
        ) {
            return Ok(PublishResult::superseded());
        }

        let day_key = day_epoch.to_string();
        active_day_keys.insert(day_key.clone());

        let mut message_state = subscription.day_messages.get(&day_key).cloned();
        let previous_summary = message_state
            .as_ref()
            .map(|m| m.schedule_slots_summary.clone());
        let template_changed =
            has_schedule_image_template_changed(message_state.as_ref(), &template_identity);

        if let Some(ref mut ms) = message_state {
            if ms.message_id > 0 && ms.published_group_key.trim().is_empty() && group_changed {
                if let Some(prev_gk) = previous_group_key.filter(|s| !s.trim().is_empty()) {
                    ms.published_group_key = prev_gk.to_string();
                    persist_day_state_to_actor(ctx, subscription, &day_key, ms.clone());
                }
            }
        }

        let original_day_state = message_state.clone();
        let published_group_changed = group_changed
            || message_state.as_ref().is_some_and(|ms| {
                ms.message_id > 0
                    && !ms.published_group_key.trim().is_empty()
                    && !ordinal_ignore_case_eq(&ms.published_group_key, &publication_group_key)
            });

        let resolved_publish_day_label = resolve_publish_day_label(day_epoch, tz, ctx.now_utc);
        let publish_day_label = if message_state.is_none() {
            resolved_publish_day_label
        } else {
            None
        };
        let outage_info_for_caption: Option<String> = if resolved_publish_day_label
            == Some("На завтра")
            || !subscription.notify_on_outage_info_changes
        {
            None
        } else {
            fresh_outage_info.map(str::to_owned)
        };

        let caption_build = ScheduleCaptionBuilder::build_for_publication(
            schedule_root,
            &publication_group_key,
            day_epoch,
            publish_day_label,
            &super::public_address_label(subscription),
            subscription.group_label.as_deref(),
            outage_info_for_caption.as_deref(),
            tz,
            subscription.post_appearance_settings.as_ref(),
            subscription.is_group_only(),
        );

        let suitable = caption_build.has_schedule_data
            && caption_build.has_complete_schedule
            && !caption_build.reference_only;
        super::health::observe_schedule(
            ctx,
            subscription,
            day_epoch,
            suitable,
            caption_build.has_schedule_data,
        )
        .await;
        if !caption_build.has_schedule_data {
            unavailable_day_keys.push(day_key);
            continue;
        }

        let content_hash = caption_build.content_signature.clone();
        let schedule_hash = caption_build.schedule_signature.clone();
        let legacy_schedule_hash = caption_build.legacy_schedule_signature.clone();
        let previous_summary_norm = previous_summary.as_deref().map(str::trim).unwrap_or("");
        let current_summary_norm = caption_build.schedule_slots_summary.trim();
        let previous_schedule_hash = message_state
            .as_ref()
            .map(|m| resolve_schedule_hash(m).to_string());

        let confirmed = caption_build.has_complete_schedule && !caption_build.reference_only;
        let trust_changed_only = !published_group_changed
            && message_state.is_some()
            && previous_summary_norm != current_summary_norm
            && DayCaptionBuildResult::strip_status(previous_summary_norm)
                == DayCaptionBuildResult::strip_status(current_summary_norm);
        // Hold only a status change. Do not advance any published hash, summary
        // or image baseline until Telegram has a reason to receive an update.
        if caption_build.reference_only
            && (schedule_root["referenceReason"] == "pending"
                || (schedule_root["referenceReason"] == "queued_pending" && trust_changed_only))
            && !published_group_changed
            && !template_changed
            && message_state.as_ref().is_some_and(|ms| {
                ms.pending_publish_operation_key.as_deref().is_none_or(str::is_empty)
                    && (ms.message_id > 0 || is_no_outages_notice_content_hash(Some(&ms.content_hash)))
                    && is_schedule_hash_equivalent(
                        previous_schedule_hash.as_deref(),
                        &schedule_hash,
                        &legacy_schedule_hash,
                    )
            })
        {
            continue;
        }
        // Elapsed-slot correction guard: keep delivered message if future slots didn't change.
        if confirmed
            && !trust_changed_only
            && !template_changed
            && !published_group_changed
            && message_state.as_ref().is_some_and(|ms| {
                ms.message_id > 0
                    && ms.pending_publish_registered_at_utc.is_none()
                    && ms
                        .pending_publish_operation_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
            })
            && is_today_in_timezone(day_epoch, tz, ctx.now_utc)
            && (!ctx.config.bot.skip_publish_when_no_outages
                || ScheduleCaptionBuilder::any_group_has_outages_for_day(schedule_root, day_epoch))
            && !ScheduleNotificationTimeHelper::has_meaningful_change(
                previous_summary.as_deref(),
                Some(current_summary_norm),
                day_epoch,
                ctx.now_utc,
                tz,
            )
            && previous_summary_norm != current_summary_norm
        {
            if let Some(mut ms) = message_state {
                ms.content_hash = if is_no_outages_notice_content_hash(Some(&ms.content_hash)) {
                    build_no_outages_notice_content_hash(&content_hash)
                } else {
                    content_hash
                };
                ms.notification_hash = schedule_hash;
                ms.schedule_slots_summary = current_summary_norm.to_string();
                ms.updated_at_utc = ctx.now_utc;
                persist_day_state_to_actor(ctx, subscription, &day_key, ms);
            }
            continue;
        }

        // ── SkipPublishWhenNoOutages branch ──
        if !trust_changed_only
            && ctx.config.bot.skip_publish_when_no_outages
            && caption_build.confirms_no_outages()
        {
            let region_has_outages =
                ScheduleCaptionBuilder::any_group_has_outages_for_day(schedule_root, day_epoch);

            // 1. Advance tomorrow no-outages notice
            if resolved_publish_day_label == Some("На завтра")
                && message_state.as_ref().is_none_or(|ms| {
                    is_no_outages_notice_content_hash(Some(&ms.content_hash))
                        || is_pending_advance_no_outages_notice(Some(ms))
                })
            {
                let advance_hash = build_advance_no_outages_notification_hash(&schedule_hash);
                let already_sent = message_state
                    .as_ref()
                    .and_then(|ms| ms.advance_no_outages_notification_hash.as_deref())
                    == Some(advance_hash.as_str());
                if !already_sent && region_has_outages {
                    let advance_op =
                        no_outages_operation_key(subscription, &day_key, "advance", &schedule_hash);
                    if PublishDeduplicationHelper::should_skip_sending(
                        message_state.as_ref(),
                        &advance_op,
                        ctx.now_utc,
                        pending_ttl,
                    ) || ctx.is_at_minute_limit(&publication_chat_id)
                    {
                        has_pending_publish = true;
                        continue;
                    }

                    let mut staged = prepare_pending_no_outages_notice(
                        ctx,
                        subscription,
                        &day_key,
                        day_epoch,
                        message_state,
                        advance_op,
                    )
                    .await?;

                    let quiet = ctx.state.is_quiet_chat(&publication_chat_id, ctx.now_utc);
                    let advance_msg = build_advance_no_outages_notification_text(Some(
                        &super::public_address_label(subscription),
                    ));
                    let send_res = ctx
                        .ports
                        .telegram
                        .send_publication_text(
                            &ctx.config.bot.bot_token,
                            SendTextRequest {
                                chat_id: publication_chat_id.clone(),
                                text: advance_msg,
                                lane: ctx.lane,
                                remove_reply_keyboard: false,
                                reply_to_message_id: None,
                                message_thread_id: publication_thread_id,
                                disable_notification: quiet,
                            },
                            &|| {
                                ctx.is_publication_snapshot_current(
                                    &subscription.subscription_id,
                                    &publication_fingerprint,
                                    publication_user_revision,
                                )
                            },
                        )
                        .await?;

                    let Some(sent_id) =
                        send_res.message_id.filter(|id| send_res.success && *id > 0)
                    else {
                        return failed_no_outages_notice(
                            ctx,
                            subscription,
                            &day_key,
                            staged,
                            send_res,
                        )
                        .await;
                    };
                    ctx.record_accepted_send(&publication_chat_id);
                    record_first_delivery(ctx, subscription, suitable).await;

                    if !ctx.is_requested_publication_current(
                        &subscription.subscription_id,
                        &publication_target,
                        publication_user_revision,
                    ) {
                        return Ok(PublishResult::superseded());
                    }

                    staged.published_group_key = publication_group_key.clone();
                    staged.content_hash = build_no_outages_notice_content_hash(&content_hash);
                    staged.caption_hash = String::new();
                    staged.notification_hash = schedule_hash.clone();
                    staged.schedule_slots_summary = current_summary_norm.to_string();
                    staged.published_schedule_halves_json =
                        ScheduleChangeBaseline::encode(&ScheduleChangeBaseline::read_day_halves(
                            schedule_root,
                            day_epoch,
                            Some(&publication_group_key),
                        ));
                    staged.message_id = sent_id;
                    staged.advance_no_outages_notification_hash = Some(advance_hash);
                    PublishDeduplicationHelper::clear_pending_send(&mut staged);
                    staged.updated_at_utc = ctx.now_utc;
                    ctx.ports
                        .state_store
                        .save_publication_day(
                            &state_db_path,
                            &subscription.subscription_id,
                            &day_key,
                            &staged,
                        )
                        .await?;
                    persist_day_state_to_actor(ctx, subscription, &day_key, staged.clone());
                    message_state = Some(staged);
                }
            }

            // 2. Existing no-outages notice marker stays intact
            if let Some(mut ms) = message_state.clone() {
                if is_no_outages_notice_content_hash(Some(&ms.content_hash)) {
                    let marker_hash = build_no_outages_notice_content_hash(&content_hash);
                    let needs_refresh = ms.content_hash != marker_hash
                        || ms.notification_hash != schedule_hash
                        || ms.schedule_slots_summary.trim() != current_summary_norm
                        || ms
                            .pending_publish_operation_key
                            .as_deref()
                            .is_some_and(|k| !k.trim().is_empty())
                        || ms.pending_publish_registered_at_utc.is_some();
                    if needs_refresh {
                        ms.content_hash = marker_hash;
                        ms.notification_hash = schedule_hash;
                        ms.schedule_slots_summary = current_summary_norm.to_string();
                        PublishDeduplicationHelper::clear_pending_send(&mut ms);
                        ms.updated_at_utc = ctx.now_utc;
                        persist_day_state_to_actor(ctx, subscription, &day_key, ms);
                    }
                    continue;
                }
            }

            // 3. Initial "no outages today" notice (when explicitly requested or pending retry)
            let is_pending_initial = is_pending_initial_no_outages_notice(message_state.as_ref());
            if (message_state.is_none() || is_pending_initial)
                && (publish_no_outages_today_notice || is_pending_initial)
                && region_has_outages
                && is_today_in_timezone(day_epoch, tz, ctx.now_utc)
            {
                let initial_op =
                    no_outages_operation_key(subscription, &day_key, "initial", &schedule_hash);
                if ctx.is_at_minute_limit(&publication_chat_id)
                    || PublishDeduplicationHelper::should_skip_sending(
                        message_state.as_ref(),
                        &initial_op,
                        ctx.now_utc,
                        pending_ttl,
                    )
                {
                    has_pending_publish = true;
                    continue;
                }

                let mut staged = prepare_pending_no_outages_notice(
                    ctx,
                    subscription,
                    &day_key,
                    day_epoch,
                    message_state,
                    initial_op,
                )
                .await?;

                let quiet = ctx.state.is_quiet_chat(&publication_chat_id, ctx.now_utc);
                let msg = build_no_outages_today_notification_text(&super::public_address_label(
                    subscription,
                ));
                let send_res = ctx
                    .ports
                    .telegram
                    .send_publication_text(
                        &ctx.config.bot.bot_token,
                        SendTextRequest {
                            chat_id: publication_chat_id.clone(),
                            text: msg,
                            lane: ctx.lane,
                            remove_reply_keyboard: false,
                            reply_to_message_id: None,
                            message_thread_id: publication_thread_id,
                            disable_notification: quiet,
                        },
                        &|| {
                            ctx.is_publication_snapshot_current(
                                &subscription.subscription_id,
                                &publication_fingerprint,
                                publication_user_revision,
                            )
                        },
                    )
                    .await?;

                let Some(sent_msg_id) =
                    send_res.message_id.filter(|id| send_res.success && *id > 0)
                else {
                    return failed_no_outages_notice(ctx, subscription, &day_key, staged, send_res)
                        .await;
                };

                if sent_msg_id > 0 {
                    ctx.record_accepted_send(&publication_chat_id);
                    record_first_delivery(ctx, subscription, suitable).await;
                }

                if !ctx.is_requested_publication_current(
                    &subscription.subscription_id,
                    &publication_target,
                    publication_user_revision,
                ) {
                    return Ok(PublishResult::superseded());
                }

                staged.content_hash = build_no_outages_notice_content_hash(&content_hash);
                staged.caption_hash = String::new();
                staged.notification_hash = schedule_hash;
                staged.schedule_slots_summary = current_summary_norm.to_string();
                staged.published_schedule_halves_json =
                    ScheduleChangeBaseline::encode(&ScheduleChangeBaseline::read_day_halves(
                        schedule_root,
                        day_epoch,
                        Some(&publication_group_key),
                    ));
                PublishDeduplicationHelper::clear_pending_send(&mut staged);
                staged.message_id = sent_msg_id;
                staged.published_group_key = publication_group_key.clone();
                staged.updated_at_utc = ctx.now_utc;
                ctx.ports
                    .state_store
                    .save_publication_day(
                        &state_db_path,
                        &subscription.subscription_id,
                        &day_key,
                        &staged,
                    )
                    .await?;
                persist_day_state_to_actor(ctx, subscription, &day_key, staged);
                continue;
            }

            // 4. Region has no outages anywhere -> treat as unpublished, leave existing state untouched
            if message_state.is_some() && !region_has_outages {
                continue;
            }

            // 5. Previously published schedule now has no outages -> send update notice (or silent transition)
            if let Some(mut ms) = message_state {
                let update_op =
                    no_outages_operation_key(subscription, &day_key, "update", &schedule_hash);
                if subscription.notify_on_schedule_changes
                    && (PublishDeduplicationHelper::should_skip_sending(
                        Some(&ms),
                        &update_op,
                        ctx.now_utc,
                        pending_ttl,
                    ) || ctx.is_at_minute_limit(&publication_chat_id))
                {
                    has_pending_publish = true;
                    continue;
                }

                append_schedule_change_detail(
                    &mut schedule_change_details,
                    day_epoch,
                    resolved_publish_day_label,
                    tz,
                    previous_summary.as_deref(),
                    Some(&caption_build.schedule_slots_summary),
                );
                schedule_changed = true;

                // A cancellation already handles tomorrow's "no outages" state, including
                // when the subscriber opted out of changes. Do not announce it again.
                let handled_advance = (resolved_publish_day_label == Some("На завтра"))
                    .then(|| build_advance_no_outages_notification_hash(&schedule_hash));
                if subscription.notify_on_schedule_changes {
                    let prior_message_id = ms.message_id;
                    let mut staged = prepare_pending_no_outages_notice(
                        ctx,
                        subscription,
                        &day_key,
                        day_epoch,
                        Some(ms),
                        update_op,
                    )
                    .await?;

                    let quiet = ctx.state.is_quiet_chat(&publication_chat_id, ctx.now_utc);
                    let update_msg = build_no_outages_schedule_update_text(
                        Some(&super::public_address_label(subscription)),
                        resolved_publish_day_label,
                    );
                    let send_res = ctx
                        .ports
                        .telegram
                        .send_publication_text(
                            &ctx.config.bot.bot_token,
                            SendTextRequest {
                                chat_id: publication_chat_id.clone(),
                                text: update_msg,
                                lane: ctx.lane,
                                remove_reply_keyboard: false,
                                reply_to_message_id: None,
                                message_thread_id: publication_thread_id,
                                disable_notification: quiet,
                            },
                            &|| {
                                ctx.is_publication_snapshot_current(
                                    &subscription.subscription_id,
                                    &publication_fingerprint,
                                    publication_user_revision,
                                )
                            },
                        )
                        .await?;

                    let Some(new_msg_id) =
                        send_res.message_id.filter(|id| send_res.success && *id > 0)
                    else {
                        return failed_no_outages_notice(
                            ctx,
                            subscription,
                            &day_key,
                            staged,
                            send_res,
                        )
                        .await;
                    };

                    if new_msg_id > 0 {
                        ctx.record_accepted_send(&publication_chat_id);
                        record_first_delivery(ctx, subscription, suitable).await;
                    }

                    if !ctx.is_requested_publication_current(
                        &subscription.subscription_id,
                        &publication_target,
                        publication_user_revision,
                    ) {
                        return Ok(PublishResult::superseded());
                    }

                    staged.advance_no_outages_notification_hash = handled_advance;
                    staged.content_hash = build_no_outages_notice_content_hash(&content_hash);
                    staged.caption_hash = String::new();
                    staged.notification_hash = schedule_hash;
                    staged.schedule_slots_summary = current_summary_norm.to_string();
                    staged.published_schedule_halves_json =
                        ScheduleChangeBaseline::encode(&ScheduleChangeBaseline::read_day_halves(
                            schedule_root,
                            day_epoch,
                            Some(&publication_group_key),
                        ));
                    PublishDeduplicationHelper::clear_pending_send(&mut staged);
                    staged.message_id = new_msg_id;
                    staged.published_group_key = publication_group_key.clone();
                    staged.updated_at_utc = ctx.now_utc;
                    ctx.ports
                        .state_store
                        .save_publication_day(
                            &state_db_path,
                            &subscription.subscription_id,
                            &day_key,
                            &staged,
                        )
                        .await?;
                    persist_day_state_to_actor(ctx, subscription, &day_key, staged);
                    main_message_published = true;
                    if subscription.delete_old_message_on_schedule_update
                        && prior_message_id > 0
                        && prior_message_id != new_msg_id
                    {
                        delete_previous_message_or_warn(
                            ctx,
                            subscription,
                            &publication_chat_id,
                            prior_message_id,
                            true,
                        )
                        .await?;
                    }
                } else {
                    ms.advance_no_outages_notification_hash = handled_advance;
                    ms.content_hash = build_no_outages_notice_content_hash(&content_hash);
                    ms.caption_hash = String::new();
                    ms.notification_hash = schedule_hash;
                    ms.schedule_slots_summary = current_summary_norm.to_string();
                    ms.updated_at_utc = ctx.now_utc;
                    persist_day_state_to_actor(ctx, subscription, &day_key, ms);
                }
            }
            continue;
        }

        // ── Regular photo publish / caption-only edit path ──
        let op_group =
            image_template_operation_group_key(&publication_group_key, &template_identity);
        let publish_operation_key = PublishDeduplicationHelper::build_schedule_operation_key(
            &subscription.subscription_id,
            &publication_chat_id,
            &day_key,
            &op_group,
            &schedule_hash,
        );
        if PublishDeduplicationHelper::should_skip_sending(
            message_state.as_ref(),
            &publish_operation_key,
            ctx.now_utc,
            pending_ttl,
        ) {
            has_pending_publish = true;
            continue;
        }

        let can_detect_schedule_change = message_state
            .as_ref()
            .is_some_and(|ms| !is_legacy_schedule_hash_state(ms));
        let schedule_hash_unchanged = message_state.is_some()
            && is_schedule_hash_equivalent(
                previous_schedule_hash.as_deref(),
                &schedule_hash,
                &legacy_schedule_hash,
            );
        // A partial summary describes known outages, not which cells are unknown.
        // Reuse that photo only if the underlying slots are unchanged.
        let schedule_summary_unchanged = caption_build.has_complete_schedule
            && message_state.is_some()
            && previous_summary_norm == current_summary_norm;
        let day_schedule_changed = confirmed
            && !trust_changed_only
            && message_state.is_some()
            && can_detect_schedule_change
            && !is_schedule_hash_equivalent(
                previous_schedule_hash.as_deref(),
                &schedule_hash,
                &legacy_schedule_hash,
            );

        // Schedule unchanged -> keep photo, queue in-place caption edit if caption hash changed!
        if let Some(mut ms) = message_state.clone() {
            let no_pending = ms
                .pending_publish_operation_key
                .as_deref()
                .is_none_or(|k| k.trim().is_empty());
            if ms.message_id > 0
                && no_pending
                && !is_no_outages_notice_content_hash(Some(&ms.content_hash))
                && !template_changed
                && !published_group_changed
                && (schedule_hash_unchanged || schedule_summary_unchanged)
            {
                let current_caption_hash = bind_caption_hash(
                    ms.message_id,
                    &compute_published_caption_hash(
                        &caption_build,
                        outage_info_for_caption.as_deref(),
                        subscription.post_appearance_settings.as_ref(),
                    ),
                );
                if is_caption_hash_bound_to(&ms.caption_hash, ms.message_id)
                    && ms.caption_hash != current_caption_hash
                {
                    let mut appearance = subscription.post_appearance_settings.clone();
                    let frame =
                        if let Some(frame) = ms.caption_frame.strip_prefix(TEXT_FALLBACK_FRAME) {
                            let settings = appearance.get_or_insert_with(Default::default);
                            settings.show_outage_times_lines = true;
                            settings.show_date_line = true;
                            frame
                        } else {
                            &ms.caption_frame
                        };
                    if let Some(refreshed_caption) = build_framed_caption(&FramedCaptionInput {
                        frame,
                        schedule_root,
                        group_key: &publication_group_key,
                        day_epoch,
                        address_label: &super::public_address_label(subscription),
                        is_group_only: subscription.is_group_only(),
                        group_label: subscription.group_label.as_deref(),
                        outage_info_for_caption: outage_info_for_caption.as_deref(),
                        tz,
                        appearance: appearance.as_ref(),
                        now_utc: ctx.now_utc,
                    }) {
                        caption_refreshes.push(CaptionRefresh {
                            day_key: day_key.clone(),
                            message_id: ms.message_id,
                            caption: refreshed_caption,
                            caption_hash: current_caption_hash,
                            previous_caption_hash: ms.caption_hash.clone(),
                            frame: ms.caption_frame.clone(),
                            fingerprint: publication_fingerprint.clone(),
                        });
                    }
                }

                let needs_state_refresh = ms.content_hash != content_hash
                    || ms.notification_hash != schedule_hash
                    || ms.schedule_slots_summary.trim() != current_summary_norm
                    || ms
                        .pending_publish_operation_key
                        .as_deref()
                        .is_some_and(|k| !k.trim().is_empty())
                    || ms.pending_publish_registered_at_utc.is_some();
                if needs_state_refresh {
                    ms.content_hash = content_hash;
                    ms.notification_hash = schedule_hash;
                    ms.schedule_slots_summary = current_summary_norm.to_string();
                    PublishDeduplicationHelper::clear_pending_send(&mut ms);
                    ms.updated_at_utc = ctx.now_utc;
                    persist_day_state_to_actor(ctx, subscription, &day_key, ms);
                }
                continue;
            }
        }

        // Chat cooldown or per-minute regional quota guard
        if ctx
            .cooldowns
            .is_cooling_down(&publication_chat_id, ctx.now_utc)
            || ctx.is_at_minute_limit(&publication_chat_id)
        {
            has_pending_publish = true;
            continue;
        }

        // Render PNG
        let current_halves = ScheduleChangeBaseline::read_day_halves(
            schedule_root,
            day_epoch,
            Some(&publication_group_key),
        );
        let published_halves = ScheduleChangeBaseline::encode(&current_halves);
        let schedule_changes = if confirmed
            && subscription
                .post_appearance_settings
                .as_ref()
                .is_some_and(|p| p.show_schedule_changes)
        {
            ScheduleChangeBaseline::for_publication(
                message_state.as_ref(),
                &current_halves,
                Some(&publication_group_key),
                Some(current_summary_norm),
                published_group_changed,
            )
        } else {
            None
        };

        let render_started = std::time::Instant::now();
        let rendered = ctx
            .ports
            .renderer
            .render_personal(
                schedule_json,
                &publication_group_key,
                day_epoch,
                &super::flow::schedule_image_address(subscription, &publication_group_key),
                Some(subscription),
                schedule_changes.as_ref(),
                &ctx.config.bot,
                &base_data_dir,
            )
            .await;
        if let Some(hook) = ctx.regional_quota {
            hook.record_render(render_started.elapsed());
        }
        if matches!(&rendered, Ok(bytes) if bytes.is_empty())
            || matches!(&rendered, Err(err) if !err.is_cancelled())
        {
            super::health::render_failed();
        }
        let (png_bytes, text_fallback) = match rendered {
            Ok(bytes) if !bytes.is_empty() => (bytes, false),
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            _ if caption_build.has_complete_schedule && !caption_build.reference_only => {
                tracing::warn!("Schedule renderer unavailable, using verified text");
                (Vec::new(), true)
            }
            _ => {
                return Ok(PublishResult::failed(
                    "Не вдалося побудувати зображення. Графік ще не підтверджено.",
                ))
            }
        };

        if !ctx.is_publication_snapshot_current(
            &subscription.subscription_id,
            &publication_fingerprint,
            publication_user_revision,
        ) {
            return Ok(PublishResult::superseded());
        }

        let file_name = build_publication_png_file_name(&publication_group_key, day_epoch);
        let had_existing_message = message_state.as_ref().is_some_and(|m| {
            m.message_id > 0 || is_no_outages_notice_content_hash(Some(&m.content_hash))
        });
        let previous_message_id = message_state.as_ref().map(|m| m.message_id);
        let reply_to_message_id =
            if subscription.delete_old_message_on_schedule_update && had_existing_message {
                None
            } else {
                resolve_day_notification_reply_message_id(message_state.as_ref())
            };
        let frame_prev_group: Option<String> = message_state
            .as_ref()
            .map(|m| m.published_group_key.as_str())
            .filter(|s| !s.is_empty())
            .or(previous_group_key)
            .map(str::to_string);

        let show_update_banner = confirmed && had_existing_message && !trust_changed_only;
        let caption = if text_fallback {
            let mut appearance = subscription
                .post_appearance_settings
                .clone()
                .unwrap_or_default();
            appearance.show_outage_times_lines = true;
            appearance.show_date_line = true;
            ScheduleCaptionBuilder::build_for_publication(
                schedule_root,
                &publication_group_key,
                day_epoch,
                resolved_publish_day_label,
                &super::public_address_label(subscription),
                subscription.group_label.as_deref(),
                outage_info_for_caption.as_deref(),
                tz,
                Some(&appearance),
                subscription.is_group_only(),
            )
            .caption
        } else if show_update_banner {
            prepend_schedule_update_banner_with_group(
                &caption_build.caption,
                day_epoch,
                tz,
                ctx.now_utc,
                published_group_changed,
                frame_prev_group.as_deref(),
                current_group_key,
            )
        } else {
            caption_build.caption.clone()
        };

        let caption = if confirmed
            && day_schedule_changed
            && !published_group_changed
            && subscription
                .post_appearance_settings
                .as_ref()
                .is_none_or(|s| s.show_outage_times_lines)
        {
            ScheduleNotificationTimeHelper::describe_interval_shift(
                previous_summary_norm,
                current_summary_norm,
                day_epoch,
                ctx.now_utc,
                tz,
            )
            .or_else(|| interval_change_line(previous_summary_norm, current_summary_norm))
            .map(|line| format!("{line}\n{caption}"))
            .filter(|text| text.encode_utf16().count() <= 1024)
            .unwrap_or(caption)
        } else {
            caption
        };
        let pending_rollback = PendingPublishRollback::capture(message_state.as_ref());
        let staged = prepare_pending_publish_state(
            ctx,
            subscription,
            &day_key,
            day_epoch,
            message_state,
            publish_operation_key,
        )
        .await?;

        let quiet = !confirmed
            || trust_changed_only
            || ctx.state.is_quiet_chat(&publication_chat_id, ctx.now_utc);
        let send_res = send_schedule(
            ctx,
            SendPhotoRequest {
                chat_id: publication_chat_id.clone(),
                png_bytes,
                file_name,
                caption,
                lane: ctx.lane,
                message_thread_id: publication_thread_id,
                disable_notification: quiet,
                reply_to_message_id,
            },
            text_fallback,
            &|| {
                ctx.is_publication_snapshot_current(
                    &subscription.subscription_id,
                    &publication_fingerprint,
                    publication_user_revision,
                )
            },
        )
        .await?;

        let Some(new_msg_id) = send_res.message_id.filter(|&id| send_res.success && id > 0) else {
            handle_photo_publish_failure(
                ctx,
                subscription,
                &day_key,
                staged,
                &pending_rollback,
                &send_res,
                original_day_state.as_ref(),
            )
            .await?;
            if is_superseded_response(&send_res) {
                return Ok(PublishResult::superseded());
            }
            let err_msg = format!(
                "Telegram publish failed for day {day_key}. {}",
                send_res
                    .error_text
                    .as_deref()
                    .unwrap_or("Unknown Telegram API error.")
            );
            return Ok(PublishResult::telegram_failed(err_msg, send_res));
        };

        ctx.record_accepted_send(&publication_chat_id);
        record_first_delivery(ctx, subscription, suitable).await;

        if !ctx.is_requested_publication_current(
            &subscription.subscription_id,
            &publication_target,
            publication_user_revision,
        ) {
            return Ok(PublishResult::superseded());
        }

        main_message_published = true;
        let new_day_state = DayMessageState {
            day_epoch,
            message_id: new_msg_id,
            image_template_identity: template_identity.clone(),
            manual_reply_message_id: staged.manual_reply_message_id,
            content_hash,
            notification_hash: schedule_hash,
            schedule_slots_summary: caption_build.schedule_slots_summary.clone(),
            group_schedule_summaries_json: String::new(),
            published_schedule_halves_json: published_halves,
            published_group_key: publication_group_key.clone(),
            caption_hash: bind_caption_hash(
                new_msg_id,
                &compute_published_caption_hash(
                    &caption_build,
                    outage_info_for_caption.as_deref(),
                    subscription.post_appearance_settings.as_ref(),
                ),
            ),
            caption_frame: if text_fallback {
                format!("{TEXT_FALLBACK_FRAME}{}", super::CAPTION_FRAME_DAY_LABEL)
            } else {
                build_caption_frame(
                    !show_update_banner,
                    published_group_changed,
                    frame_prev_group.as_deref(),
                    current_group_key,
                )
            },
            pending_publish_operation_key: None,
            pending_publish_registered_at_utc: None,
            advance_no_outages_notification_hash: None,
            updated_at_utc: ctx.now_utc,
        };

        ctx.ports
            .state_store
            .save_publication_day(
                &state_db_path,
                &subscription.subscription_id,
                &day_key,
                &new_day_state,
            )
            .await?;
        persist_day_state_to_actor(ctx, subscription, &day_key, new_day_state.clone());

        if subscription.delete_old_message_on_schedule_update && had_existing_message {
            if let Some(old_id) = previous_message_id.filter(|&id| id > 0 && id != new_msg_id) {
                delete_previous_message_or_warn(
                    ctx,
                    subscription,
                    &publication_chat_id,
                    old_id,
                    true,
                )
                .await?;
            }
        }

        if day_schedule_changed {
            append_schedule_change_detail(
                &mut schedule_change_details,
                day_epoch,
                resolved_publish_day_label,
                tz,
                previous_summary.as_deref(),
                Some(&caption_build.schedule_slots_summary),
            );
            schedule_changed = true;
            if let Some(reply_id) = resolve_day_notification_reply_message_id(Some(&new_day_state))
            {
                notification_reply_message_id = Some(reply_id);
            }
        }
    }

    if !ctx.is_publication_snapshot_current(
        &subscription.subscription_id,
        &publication_fingerprint,
        publication_user_revision,
    ) {
        return Ok(PublishResult::superseded());
    }

    if !unavailable_day_keys.is_empty() && unavailable_day_keys.len() >= active_day_keys.len() {
        return Ok(PublishResult::source_failed(format!(
            "Schedule data is unavailable for day(s) {}.",
            unavailable_day_keys.join(", ")
        )));
    }

    if let Some(result) = correct_withdrawn_day(
        ctx,
        subscription,
        schedule_root,
        tz,
        &publication_fingerprint,
        publication_user_revision,
    )
    .await?
    {
        return Ok(result);
    }
    prune_expired_day_messages(ctx, subscription, &active_day_keys, tz);

    Ok(PublishResult::ok(
        schedule_changed,
        notification_reply_message_id,
        schedule_change_details,
        main_message_published,
        has_pending_publish,
        caption_refreshes,
    ))
}

/// Apply a regional selection before comparing, captioning or rendering.
/// The shared snapshot is never modified. Missing selected queues stay missing.
pub(crate) fn regional_selection(
    sub: &ChannelSubscriptionState,
    root: &Value,
) -> Option<(Value, String)> {
    let keys = &sub.post_appearance_settings.as_ref()?.selected_group_keys;
    if !sub.is_all_groups_subscription || keys.is_empty() {
        return None;
    }
    let selected: HashSet<&str> = keys.iter().map(String::as_str).collect();
    let mut filtered = root.clone();
    if let Some(days) = filtered
        .pointer_mut("/fact/data")
        .and_then(Value::as_object_mut)
    {
        for groups in days.values_mut().filter_map(Value::as_object_mut) {
            groups.retain(|key, _| selected.contains(key.as_str()));
        }
    }
    for path in ["/preset/data", "/preset/sch_names"] {
        if let Some(labels) = filtered.pointer_mut(path).and_then(Value::as_object_mut) {
            labels.retain(|key, _| selected.contains(key.as_str()));
        }
    }
    filtered
        .as_object_mut()?
        .insert("selectedGroupsOnly".into(), Value::Bool(true));
    let json = filtered.to_string();
    Some((filtered, json))
}

/// Publishes today and tomorrow schedules for an all-groups regional subscription.
///
/// Faithfully ports `PublishAllGroupsTodayAndTomorrowAsync` (`HostedService.cs:7440-7740`).
pub async fn publish_all_groups_today_and_tomorrow(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    schedule_json: &str,
    schedule_root: &Value,
    day_epochs: &[i64],
    tz: Tz,
) -> BotResult<PublishResult> {
    let filtered = regional_selection(subscription, schedule_root);
    let (schedule_root, schedule_json) = filtered
        .as_ref()
        .map_or((schedule_root, schedule_json), |(root, json)| {
            (root, json.as_str())
        });
    let publication_fingerprint = publication_snapshot_fingerprint(subscription);
    let publication_target = interactive_sync_target(subscription);
    let publication_user_revision = ctx.state.data_api_user_revision(subscription.owner_user_id);
    let publication_chat_id = subscription.channel_chat_id.clone();
    let publication_thread_id = subscription.message_thread_id;

    if !ctx.is_publication_snapshot_current(
        &subscription.subscription_id,
        &publication_fingerprint,
        publication_user_revision,
    ) {
        return Ok(PublishResult::superseded());
    }

    let state_db_path = ctx.config.state_db_path();
    let base_data_dir = ctx.config.resolved_data_dir();
    let region_label = ctx.config.region_display_name(&subscription.region_id);
    let template_identity = ctx.ports.renderer.image_template_identity(subscription);
    let pending_ttl =
        Duration::seconds(PublishDeduplicationHelper::DEFAULT_PENDING_OPERATION_TTL_SECS);

    let mut active_day_keys = HashSet::new();
    let mut unavailable_day_keys = Vec::new();
    let mut has_pending_publish = false;
    let mut main_message_published = false;

    for &day_epoch in day_epochs {
        if !ctx.is_publication_snapshot_current(
            &subscription.subscription_id,
            &publication_fingerprint,
            publication_user_revision,
        ) {
            return Ok(PublishResult::superseded());
        }

        let day_key = day_epoch.to_string();
        active_day_keys.insert(day_key.clone());

        let message_state = subscription.day_messages.get(&day_key).cloned();
        let original_day_state = message_state.clone();
        let template_changed =
            has_schedule_image_template_changed(message_state.as_ref(), &template_identity);
        let resolved_publish_day_label = resolve_publish_day_label(day_epoch, tz, ctx.now_utc);
        let publish_day_label = if message_state.is_none() {
            resolved_publish_day_label
        } else {
            None
        };

        let caption_build = ScheduleCaptionBuilder::build_all_groups(
            schedule_root,
            day_epoch,
            publish_day_label,
            &region_label,
            tz,
            subscription.post_appearance_settings.as_ref(),
        );

        let suitable = caption_build.has_schedule_data
            && caption_build.has_complete_schedule
            && !caption_build.reference_only;
        super::health::observe_schedule(
            ctx,
            subscription,
            day_epoch,
            suitable,
            caption_build.has_schedule_data,
        )
        .await;
        if !caption_build.has_schedule_data {
            unavailable_day_keys.push(day_key);
            continue;
        }

        let content_hash = caption_build.content_signature.clone();
        let schedule_hash = caption_build.schedule_signature.clone();
        let group_summaries_json =
            build_group_schedule_summaries_json(schedule_root, day_epoch, tz);

        // Elapsed-slot guard for all-groups today
        if !template_changed
            && message_state.as_ref().is_some_and(|ms| {
                ms.message_id > 0
                    && ms.pending_publish_registered_at_utc.is_none()
                    && ms
                        .pending_publish_operation_key
                        .as_deref()
                        .is_none_or(|k| k.trim().is_empty())
                    && ms.group_schedule_summaries_json != group_summaries_json
            })
            && is_today_in_timezone(day_epoch, tz, ctx.now_utc)
            && !have_meaningful_group_schedule_changes(
                message_state
                    .as_ref()
                    .map(|m| m.group_schedule_summaries_json.as_str()),
                &group_summaries_json,
                day_epoch,
                ctx.now_utc,
                tz,
            )
        {
            if let Some(mut ms) = message_state {
                ms.content_hash = content_hash;
                ms.notification_hash = schedule_hash;
                ms.schedule_slots_summary = caption_build.schedule_slots_summary;
                ms.group_schedule_summaries_json = group_summaries_json;
                ms.updated_at_utc = ctx.now_utc;
                persist_day_state_to_actor(ctx, subscription, &day_key, ms);
            }
            continue;
        }

        let op_group = image_template_operation_group_key(ALL_GROUPS_SENTINEL, &template_identity);
        let publish_operation_key = PublishDeduplicationHelper::build_schedule_operation_key(
            &subscription.subscription_id,
            &publication_chat_id,
            &day_key,
            &op_group,
            &schedule_hash,
        );
        if PublishDeduplicationHelper::should_skip_sending(
            message_state.as_ref(),
            &publish_operation_key,
            ctx.now_utc,
            pending_ttl,
        ) {
            has_pending_publish = true;
            continue;
        }

        // Unchanged all-groups schedule
        if let Some(mut ms) = message_state.clone() {
            let no_pending = ms
                .pending_publish_operation_key
                .as_deref()
                .is_none_or(|k| k.trim().is_empty());
            if ms.message_id > 0
                && no_pending
                && !is_no_outages_notice_content_hash(Some(&ms.content_hash))
                && !template_changed
                && ms.notification_hash == schedule_hash
                && ms.schedule_slots_summary.trim() == caption_build.schedule_slots_summary.trim()
            {
                let needs_refresh = ms.content_hash != content_hash
                    || ms.group_schedule_summaries_json != group_summaries_json
                    || ms.pending_publish_registered_at_utc.is_some();
                if needs_refresh {
                    ms.content_hash = content_hash;
                    ms.notification_hash = schedule_hash;
                    ms.schedule_slots_summary = caption_build.schedule_slots_summary;
                    ms.group_schedule_summaries_json = group_summaries_json;
                    PublishDeduplicationHelper::clear_pending_send(&mut ms);
                    ms.updated_at_utc = ctx.now_utc;
                    persist_day_state_to_actor(ctx, subscription, &day_key, ms);
                }
                continue;
            }
        }

        if ctx
            .cooldowns
            .is_cooling_down(&publication_chat_id, ctx.now_utc)
            || ctx.is_at_minute_limit(&publication_chat_id)
        {
            has_pending_publish = true;
            continue;
        }

        let current_halves =
            ScheduleChangeBaseline::read_day_halves(schedule_root, day_epoch, None);
        let published_halves = ScheduleChangeBaseline::encode(&current_halves);
        // An older worker marked valid regional posts as partial whenever the
        // provider's preset still listed retired queues. Repair only the caption
        // of the same photo, never resend an unchanged day as an outage update.
        if let Some(mut previous) = message_state.clone().filter(|ms| {
            !template_changed
                && suitable
                && ms.message_id > 0
                && ms.schedule_slots_summary == "неповний графік"
                && ms.caption_frame.is_empty()
                && ms.pending_publish_registered_at_utc.is_none()
                && ms
                    .pending_publish_operation_key
                    .as_deref()
                    .is_none_or(str::is_empty)
                && ms.group_schedule_summaries_json == group_summaries_json
                && ms.published_schedule_halves_json == published_halves
        }) {
            let current = || {
                ctx.is_publication_snapshot_current(
                    &subscription.subscription_id,
                    &publication_fingerprint,
                    publication_user_revision,
                ) && ctx
                    .state
                    .latest_subscription_for_publish(&subscription.subscription_id)
                    .and_then(|latest| latest.day_messages.get(&day_key).cloned())
                    .is_some_and(|day| {
                        day.message_id == previous.message_id
                            && day.notification_hash == previous.notification_hash
                            && day.pending_publish_registered_at_utc.is_none()
                            && day
                                .pending_publish_operation_key
                                .as_deref()
                                .is_none_or(str::is_empty)
                    })
            };
            if !current() {
                return Ok(PublishResult::superseded());
            }
            let edit = ctx
                .ports
                .telegram
                .edit_schedule_message(
                    &ctx.config.bot.bot_token,
                    dtek_net::telegram::ScheduleMessageEdit {
                        chat_id: &publication_chat_id,
                        message_id: previous.message_id,
                        body: &caption_build.caption,
                        as_text: false,
                    },
                    ctx.lane,
                    &current,
                )
                .await?;
            if is_superseded_response(&edit) || !current() {
                return Ok(PublishResult::superseded());
            }
            if !edit.success
                && !is_message_not_modified(&edit)
                && !is_message_level_edit_rejection(&edit)
            {
                if is_rate_limited(&edit) {
                    ctx.cooldowns
                        .start_cooldown(&publication_chat_id, &edit, ctx.now_utc, None);
                }
                return Ok(PublishResult::telegram_failed(
                    "Не вдалося оновити підпис графіка.".to_string(),
                    edit,
                ));
            }
            previous.content_hash = content_hash;
            previous.notification_hash = schedule_hash;
            previous.schedule_slots_summary = caption_build.schedule_slots_summary;
            previous.updated_at_utc = ctx.now_utc;
            persist_day_state_to_actor(ctx, subscription, &day_key, previous);
            continue;
        }
        let schedule_changes = if subscription
            .post_appearance_settings
            .as_ref()
            .is_some_and(|p| p.show_schedule_changes)
        {
            ScheduleChangeBaseline::for_publication(
                message_state.as_ref(),
                &current_halves,
                None,
                Some(&group_summaries_json),
                false,
            )
        } else {
            None
        };

        let render_started = std::time::Instant::now();
        let rendered = ctx
            .ports
            .renderer
            .render_all_groups(
                schedule_json,
                day_epoch,
                Some(subscription),
                schedule_changes.as_ref(),
                &ctx.config.bot,
                &base_data_dir,
            )
            .await;
        if let Some(hook) = ctx.regional_quota {
            hook.record_render(render_started.elapsed());
        }
        if matches!(&rendered, Ok(bytes) if bytes.is_empty())
            || matches!(&rendered, Err(err) if !err.is_cancelled())
        {
            super::health::render_failed();
        }
        let (png_bytes, text_fallback) = match rendered {
            Ok(bytes) if !bytes.is_empty() => (bytes, false),
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            _ if caption_build.has_complete_schedule && !caption_build.reference_only => {
                tracing::warn!("Schedule renderer unavailable, using verified text");
                (Vec::new(), true)
            }
            _ => {
                return Ok(PublishResult::failed(
                    "Не вдалося побудувати зображення. Графік ще не підтверджено.",
                ))
            }
        };

        if !ctx.is_publication_snapshot_current(
            &subscription.subscription_id,
            &publication_fingerprint,
            publication_user_revision,
        ) {
            return Ok(PublishResult::superseded());
        }

        let file_name = format!("all-groups-{day_epoch}.png");
        let had_existing_message = message_state.as_ref().is_some_and(|m| {
            m.message_id > 0 || is_no_outages_notice_content_hash(Some(&m.content_hash))
        });
        let previous_message_id = message_state.as_ref().map(|m| m.message_id);
        let reply_to_message_id =
            if subscription.delete_old_message_on_schedule_update && had_existing_message {
                None
            } else {
                resolve_day_notification_reply_message_id(message_state.as_ref())
            };
        let caption = if text_fallback {
            // Without the chart the caption is the only way to tell today
            // and tomorrow apart. Preserve the other visibility preferences.
            let mut appearance = subscription
                .post_appearance_settings
                .clone()
                .unwrap_or_default();
            appearance.show_date_line = true;
            let header = ScheduleCaptionBuilder::build_all_groups(
                schedule_root,
                day_epoch,
                resolved_publish_day_label,
                &region_label,
                tz,
                Some(&appearance),
            );
            ScheduleCaptionBuilder::all_groups_text_fallback(
                schedule_root,
                day_epoch,
                &header.caption,
            )
        } else if had_existing_message && caption_build.has_complete_schedule {
            ScheduleCaptionBuilder::escape_telegram_caption(&format!(
                "🔄 {}",
                html_unescape_basic(&caption_build.caption)
            ))
        } else {
            caption_build.caption.clone()
        };

        let pending_rollback = PendingPublishRollback::capture(message_state.as_ref());
        let staged = prepare_pending_publish_state(
            ctx,
            subscription,
            &day_key,
            day_epoch,
            message_state,
            publish_operation_key,
        )
        .await?;

        let quiet = !caption_build.has_complete_schedule
            || ctx.state.is_quiet_chat(&publication_chat_id, ctx.now_utc);
        let send_res = send_schedule(
            ctx,
            SendPhotoRequest {
                chat_id: publication_chat_id.clone(),
                png_bytes,
                file_name,
                caption,
                lane: ctx.lane,
                message_thread_id: publication_thread_id,
                disable_notification: quiet,
                reply_to_message_id,
            },
            text_fallback,
            &|| {
                ctx.is_publication_snapshot_current(
                    &subscription.subscription_id,
                    &publication_fingerprint,
                    publication_user_revision,
                )
            },
        )
        .await?;

        let Some(new_msg_id) = send_res.message_id.filter(|&id| send_res.success && id > 0) else {
            handle_photo_publish_failure(
                ctx,
                subscription,
                &day_key,
                staged,
                &pending_rollback,
                &send_res,
                original_day_state.as_ref(),
            )
            .await?;
            if is_superseded_response(&send_res) {
                return Ok(PublishResult::superseded());
            }
            let err_msg = format!(
                "Telegram publish failed for day {day_key}. {}",
                send_res
                    .error_text
                    .as_deref()
                    .unwrap_or("Unknown Telegram API error.")
            );
            return Ok(PublishResult::telegram_failed(err_msg, send_res));
        };

        ctx.record_accepted_send(&publication_chat_id);
        record_first_delivery(ctx, subscription, suitable).await;

        if !ctx.is_requested_publication_current(
            &subscription.subscription_id,
            &publication_target,
            publication_user_revision,
        ) {
            return Ok(PublishResult::superseded());
        }

        let new_day_state = DayMessageState {
            day_epoch,
            message_id: new_msg_id,
            image_template_identity: template_identity.clone(),
            manual_reply_message_id: staged.manual_reply_message_id,
            content_hash,
            notification_hash: schedule_hash,
            schedule_slots_summary: caption_build.schedule_slots_summary,
            group_schedule_summaries_json: group_summaries_json,
            published_schedule_halves_json: published_halves,
            published_group_key: String::new(),
            caption_hash: String::new(),
            caption_frame: if text_fallback {
                TEXT_FALLBACK_FRAME.to_string()
            } else {
                String::new()
            },
            pending_publish_operation_key: None,
            pending_publish_registered_at_utc: None,
            advance_no_outages_notification_hash: None,
            updated_at_utc: ctx.now_utc,
        };
        ctx.ports
            .state_store
            .save_publication_day(
                &state_db_path,
                &subscription.subscription_id,
                &day_key,
                &new_day_state,
            )
            .await?;
        persist_day_state_to_actor(ctx, subscription, &day_key, new_day_state);
        main_message_published = true;

        if subscription.delete_old_message_on_schedule_update && had_existing_message {
            if let Some(old_id) = previous_message_id.filter(|&id| id > 0 && id != new_msg_id) {
                delete_previous_message_or_warn(
                    ctx,
                    subscription,
                    &publication_chat_id,
                    old_id,
                    false,
                )
                .await?;
            }
        }
    }

    if !ctx.is_publication_snapshot_current(
        &subscription.subscription_id,
        &publication_fingerprint,
        publication_user_revision,
    ) {
        return Ok(PublishResult::superseded());
    }

    if !unavailable_day_keys.is_empty() && unavailable_day_keys.len() >= active_day_keys.len() {
        return Ok(PublishResult::source_failed(format!(
            "Schedule data is unavailable for day(s) {}.",
            unavailable_day_keys.join(", ")
        )));
    }

    if let Some(result) = correct_withdrawn_day(
        ctx,
        subscription,
        schedule_root,
        tz,
        &publication_fingerprint,
        publication_user_revision,
    )
    .await?
    {
        return Ok(result);
    }
    prune_expired_day_messages(ctx, subscription, &active_day_keys, tz);

    Ok(PublishResult::ok(
        false,
        None,
        Vec::new(),
        main_message_published,
        has_pending_publish,
        Vec::new(),
    ))
}

/// Applies queued in-place caption edits (`CaptionRefresh.cs:147-247`).
///
/// Returns the number of captions successfully refreshed (or acknowledged as already matching).
pub async fn apply_caption_refreshes(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    refreshes: &[CaptionRefresh],
    expected_target: &str,
    expected_user_revision: i64,
) -> BotResult<usize> {
    let mut refreshed_count = 0;

    for refresh in refreshes {
        if !ctx.is_requested_publication_current(
            &subscription.subscription_id,
            expected_target,
            expected_user_revision,
        ) || !ctx.is_publication_snapshot_current(
            &subscription.subscription_id,
            &refresh.fingerprint,
            expected_user_revision,
        ) {
            return Ok(refreshed_count);
        }

        if ctx
            .cooldowns
            .is_cooling_down(&subscription.channel_chat_id, ctx.now_utc)
        {
            return Ok(refreshed_count);
        }

        if !is_caption_refresh_current(subscription, refresh) {
            continue;
        }

        let still_current = || {
            ctx.is_requested_publication_current(
                &subscription.subscription_id,
                expected_target,
                expected_user_revision,
            ) && ctx.is_publication_snapshot_current(
                &subscription.subscription_id,
                &refresh.fingerprint,
                expected_user_revision,
            ) && ctx
                .state
                .latest_subscription_for_publish(&subscription.subscription_id)
                .is_some_and(|latest| is_caption_refresh_current(&latest, refresh))
        };
        let res = ctx
            .ports
            .telegram
            .edit_schedule_message(
                &ctx.config.bot.bot_token,
                dtek_net::telegram::ScheduleMessageEdit {
                    chat_id: &subscription.channel_chat_id,
                    message_id: refresh.message_id,
                    body: &refresh.caption,
                    as_text: refresh.frame.starts_with(TEXT_FALLBACK_FRAME),
                },
                ctx.lane,
                &still_current,
            )
            .await?;
        if is_superseded_response(&res) || !still_current() {
            continue;
        }

        if !res.success
            && res.is_explicit_rejection
            && is_blocked_user_telegram_failure(
                &subscription.channel_chat_id,
                res.status_code,
                res.error_text.as_deref(),
            )
        {
            handle_telegram_chat_failure(ctx, subscription, &res).await?;
            return Ok(refreshed_count);
        }

        if res.success || is_message_not_modified(&res) {
            if let Some(mut day_state) = subscription.day_messages.get(&refresh.day_key).cloned() {
                day_state.caption_hash = refresh.caption_hash.clone();
                day_state.updated_at_utc = ctx.now_utc;
                persist_day_state_to_actor(ctx, subscription, &refresh.day_key, day_state);
            }
            refreshed_count += 1;
            continue;
        }

        if is_rate_limited(&res) {
            ctx.cooldowns
                .start_cooldown(&subscription.channel_chat_id, &res, ctx.now_utc, None);
            return Ok(refreshed_count);
        }

        if is_message_level_edit_rejection(&res) {
            if let Some(mut day_state) = subscription.day_messages.get(&refresh.day_key).cloned() {
                day_state.caption_hash = refresh.caption_hash.clone();
                day_state.updated_at_utc = ctx.now_utc;
                persist_day_state_to_actor(ctx, subscription, &refresh.day_key, day_state);
            }
            continue;
        }

        if res.is_explicit_rejection {
            handle_telegram_chat_failure(ctx, subscription, &res).await?;
            ctx.cooldowns.start_cooldown(
                &subscription.channel_chat_id,
                &res,
                ctx.now_utc,
                Some(Duration::seconds(CHAT_REJECTION_COOLDOWN_SECS)),
            );
            return Ok(refreshed_count);
        }

        return Ok(refreshed_count);
    }

    Ok(refreshed_count)
}

fn is_caption_refresh_current(sub: &ChannelSubscriptionState, refresh: &CaptionRefresh) -> bool {
    let Some(current) = sub.day_messages.get(&refresh.day_key) else {
        return false;
    };
    current.message_id == refresh.message_id
        && is_caption_hash_bound_to(&current.caption_hash, current.message_id)
        && current.caption_hash == refresh.previous_caption_hash
        && current.caption_frame == refresh.frame
        && current.caption_hash != refresh.caption_hash
        && !is_no_outages_notice_content_hash(Some(&current.content_hash))
}

/// Counts returned by [`regenerate_subscription_day_photos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhotoRegenerationCounts {
    pub updated: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// Regenerates published day photos for a subscription (used by template-editor quiet-refresh and admin photo jobs).
///
/// Faithfully ports `RegenerateRoutedSubscriptionDayPhotosAsync` (`HostedService.cs:11655-11996`).
pub async fn regenerate_subscription_day_photos(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    schedule_json_opt: Option<&str>,
    schedule_root_opt: Option<&Value>,
    outage_info_for_caption_opt: Option<&str>,
    tz: Tz,
    edit_only: bool,
) -> BotResult<PhotoRegenerationCounts> {
    let mut counts = PhotoRegenerationCounts::default();
    let expected_target = interactive_sync_target(subscription);
    let user_revision = ctx.state.data_api_user_revision(subscription.owner_user_id);

    if (!subscription.is_all_groups_subscription
        && subscription
            .group_key
            .as_deref()
            .is_none_or(|g| g.trim().is_empty()))
        || subscription.channel_chat_id.trim().is_empty()
        || subscription.day_messages.is_empty()
    {
        return Ok(counts);
    }

    // Fetch schedule if caller did not supply one.
    let owned_schedule_json: String;
    let owned_schedule_root: Value;
    let owned_outage_info: Option<String>;

    let (effective_json, effective_root, effective_outage_info) = match (
        schedule_json_opt.filter(|s| !s.trim().is_empty()),
        schedule_root_opt,
    ) {
        (Some(json_str), Some(root_val)) => (json_str, root_val, outage_info_for_caption_opt),
        _ => {
            let lookups = if subscription
                .manual_group_key
                .as_deref()
                .is_none_or(|m| m.trim().is_empty())
                && !subscription.is_all_groups_subscription
                && (!subscription.city.trim().is_empty() || !subscription.street.trim().is_empty())
                && !subscription.house.trim().is_empty()
            {
                vec![DtekAddressLookupRequest {
                    subscription_key: subscription.subscription_id.clone(),
                    city: subscription.city.clone(),
                    street: subscription.street.clone(),
                    house: subscription.house.clone(),
                }]
            } else {
                Vec::new()
            };

            let snap = if let (true, Some(api), Some(source_id)) = (
                ctx.config.data_api_configured(),
                ctx.ports.data_api.as_deref(),
                dtek_core::regions::source_id_for_region(&subscription.region_id),
            ) {
                let region_sched = api.get_region(source_id).await?;
                let mut by_legacy_key = HashMap::new();
                if !lookups.is_empty() && subscription.owner_user_id > 0 {
                    let bot_id = crate::data_api::resolve_data_api_bot_id(
                        ctx.state.bot_user_id(),
                        &ctx.config.bot.bot_token,
                    );
                    let db_path = ctx.config.state_db_path();
                    if let Ok(mut bindings) = ctx
                        .ports
                        .data_api_store
                        .get_bindings(&db_path, bot_id)
                        .await
                    {
                        let binding = bindings.remove(&subscription.subscription_id).or_else(|| {
                            bindings
                                .into_iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case(&subscription.subscription_id))
                                .map(|(_, v)| v)
                        });
                        if let Some(binding) = binding {
                            if binding.telegram_user_id == subscription.owner_user_id
                                && binding.user_subscription_id > 0
                            {
                                if let Ok(addr) = api
                                    .get_subscription(
                                        subscription.owner_user_id,
                                        binding.user_subscription_id,
                                    )
                                    .await
                                {
                                    if addr.enabled
                                        && addr.monitoring_active
                                        && crate::data_api::data_api_address_matches(
                                            subscription,
                                            &addr,
                                        )
                                    {
                                        by_legacy_key
                                            .insert(subscription.subscription_id.clone(), addr);
                                    }
                                }
                            }
                        }
                    }
                }
                let mut preferred_groups = HashMap::new();
                preferred_groups.insert(
                    subscription.subscription_id.clone(),
                    subscription
                        .last_confirmed_group_key
                        .clone()
                        .or_else(|| subscription.group_key.clone()),
                );
                let mut preferred_line_ids = HashMap::new();
                preferred_line_ids.insert(
                    subscription.subscription_id.clone(),
                    (!subscription.selected_line_id.trim().is_empty())
                        .then(|| subscription.selected_line_id.clone()),
                );
                let mut previous_line_counts = HashMap::new();
                previous_line_counts.insert(
                    subscription.subscription_id.clone(),
                    subscription.last_confirmed_line_count,
                );
                let mut line_confirmations = HashMap::new();
                line_confirmations.insert(
                    subscription.subscription_id.clone(),
                    subscription.line_selection_needs_confirmation,
                );
                let affiliation = ctx
                    .config
                    .bot
                    .region_affiliations
                    .get(&subscription.region_id)
                    .map(String::as_str);
                crate::data_api::to_legacy_region_snapshot(
                    &subscription.region_id,
                    &region_sched,
                    &lookups,
                    &by_legacy_key,
                    &crate::data_api::RegionSnapshotHints {
                        region_affiliation: affiliation,
                        preferred_groups: Some(&preferred_groups),
                        include_reference_schedules: true,
                        preferred_line_ids: Some(&preferred_line_ids),
                        previous_line_counts: Some(&previous_line_counts),
                        line_selections_needing_confirmation: Some(&line_confirmations),
                    },
                    ctx.now_utc,
                )
            } else {
                let Some(source_url) = ctx
                    .config
                    .bot
                    .region_sources
                    .get(&subscription.region_id)
                    .filter(|u| !u.trim().is_empty())
                else {
                    counts.skipped = subscription.day_messages.len();
                    return Ok(counts);
                };
                let affiliation = ctx
                    .config
                    .bot
                    .region_affiliations
                    .get(&subscription.region_id)
                    .map(String::as_str);
                let include_city = ctx.config.requires_city(&subscription.region_id);
                let base_dir = ctx.config.resolved_data_dir();
                ctx.ports
                    .collector
                    .fetch_region_snapshot(
                        &subscription.region_id,
                        source_url,
                        affiliation,
                        include_city,
                        &lookups,
                        &ctx.config.bot,
                        &base_dir,
                    )
                    .await?
            };
            if !snap.success || snap.schedule_json.trim().is_empty() {
                counts.skipped = subscription.day_messages.len();
                return Ok(counts);
            }
            let Ok(parsed) = serde_json::from_str::<Value>(&snap.schedule_json) else {
                counts.skipped = subscription.day_messages.len();
                return Ok(counts);
            };
            let lookup_info = snap
                .address_results
                .get(&subscription.subscription_id)
                .and_then(|l| normalize_outage_info_text(l.outage_info.as_deref()));
            owned_outage_info = if subscription
                .manual_group_key
                .as_deref()
                .is_none_or(|m| m.trim().is_empty())
            {
                lookup_info
            } else {
                None
            };
            owned_schedule_json = snap.schedule_json;
            owned_schedule_root = parsed;
            (
                owned_schedule_json.as_str(),
                &owned_schedule_root,
                owned_outage_info.as_deref(),
            )
        }
    };

    if !ctx.is_requested_publication_current(
        &subscription.subscription_id,
        &expected_target,
        user_revision,
    ) {
        counts.skipped = subscription.day_messages.len();
        return Ok(counts);
    }

    let filtered = regional_selection(subscription, effective_root);
    let (effective_root, effective_json) = filtered
        .as_ref()
        .map_or((effective_root, effective_json), |(root, json)| {
            (root, json.as_str())
        });
    let publication_fingerprint = publication_snapshot_fingerprint(subscription);
    let base_data_dir = ctx.config.resolved_data_dir();
    let state_db_path = ctx.config.state_db_path();
    let template_identity = ctx.ports.renderer.image_template_identity(subscription);
    let day_entries: Vec<(String, DayMessageState)> = subscription
        .day_messages
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    for (day_key, mut day_state) in day_entries {
        if day_state.day_epoch <= 0
            || day_state.caption_frame.starts_with(TEXT_FALLBACK_FRAME)
            || is_no_outages_notice_content_hash(Some(&day_state.content_hash))
            || (edit_only && day_state.message_id <= 0)
        {
            counts.skipped += 1;
            continue;
        }

        let publish_day_label = resolve_publish_day_label(day_state.day_epoch, tz, ctx.now_utc);

        let (caption_build, png_bytes, file_name, regenerated_caption_hash) =
            if subscription.is_all_groups_subscription {
                let region_label = ctx.config.region_display_name(&subscription.region_id);
                let build = ScheduleCaptionBuilder::build_all_groups(
                    effective_root,
                    day_state.day_epoch,
                    publish_day_label,
                    &region_label,
                    tz,
                    subscription.post_appearance_settings.as_ref(),
                );
                if !build.has_schedule_data {
                    counts.skipped += 1;
                    continue;
                }
                let Ok(bytes) = ctx
                    .ports
                    .renderer
                    .render_all_groups(
                        effective_json,
                        day_state.day_epoch,
                        Some(subscription),
                        None,
                        &ctx.config.bot,
                        &base_data_dir,
                    )
                    .await
                else {
                    counts.failed += 1;
                    continue;
                };
                (
                    build,
                    bytes,
                    format!("all-groups-{}.png", day_state.day_epoch),
                    String::new(),
                )
            } else {
                let Some(group_key) = subscription.group_key.as_deref() else {
                    counts.skipped += 1;
                    continue;
                };
                let outage_info_for_day = if publish_day_label == Some("На завтра")
                    || !subscription.notify_on_outage_info_changes
                {
                    None
                } else {
                    effective_outage_info
                };
                let build = ScheduleCaptionBuilder::build_for_publication(
                    effective_root,
                    group_key,
                    day_state.day_epoch,
                    publish_day_label,
                    &super::public_address_label(subscription),
                    subscription.group_label.as_deref(),
                    outage_info_for_day,
                    tz,
                    subscription.post_appearance_settings.as_ref(),
                    subscription.is_group_only(),
                );
                if !build.has_schedule_data {
                    counts.skipped += 1;
                    continue;
                }
                let cap_hash = compute_published_caption_hash(
                    &build,
                    outage_info_for_day,
                    subscription.post_appearance_settings.as_ref(),
                );
                let Ok(bytes) = ctx
                    .ports
                    .renderer
                    .render_personal(
                        effective_json,
                        group_key,
                        day_state.day_epoch,
                        &super::flow::schedule_image_address(subscription, group_key),
                        Some(subscription),
                        None,
                        &ctx.config.bot,
                        &base_data_dir,
                    )
                    .await
                else {
                    counts.failed += 1;
                    continue;
                };
                (
                    build,
                    bytes,
                    build_publication_png_file_name(group_key, day_state.day_epoch),
                    cap_hash,
                )
            };

        let published_halves =
            ScheduleChangeBaseline::encode(&ScheduleChangeBaseline::read_day_halves(
                effective_root,
                day_state.day_epoch,
                if subscription.is_all_groups_subscription {
                    None
                } else {
                    subscription.group_key.as_deref()
                },
            ));
        let regenerated_group_summaries_json = if subscription.is_all_groups_subscription {
            build_group_schedule_summaries_json(effective_root, day_state.day_epoch, tz)
        } else {
            String::new()
        };

        if !ctx.is_publication_snapshot_current(
            &subscription.subscription_id,
            &publication_fingerprint,
            user_revision,
        ) {
            counts.skipped += 1;
            return Ok(counts);
        }

        let still_current = || {
            ctx.is_publication_snapshot_current(
                &subscription.subscription_id,
                &publication_fingerprint,
                user_revision,
            ) && ctx
                .state
                .latest_subscription_for_publish(&subscription.subscription_id)
                .is_some_and(|latest| {
                    latest.day_messages.get(&day_key).is_some_and(|current| {
                        current.message_id == day_state.message_id
                            && current.content_hash == day_state.content_hash
                            && current.caption_hash == day_state.caption_hash
                    })
                })
        };
        if day_state.message_id > 0 {
            let edit_res = ctx
                .ports
                .telegram
                .edit_publication_photo(
                    &ctx.config.bot.bot_token,
                    EditPhotoMediaRequest {
                        chat_id: subscription.channel_chat_id.clone(),
                        message_id: day_state.message_id,
                        png_bytes: png_bytes.clone(),
                        file_name: file_name.clone(),
                        caption: caption_build.caption.clone(),
                        lane: ctx.lane,
                    },
                    &still_current,
                )
                .await?;

            if is_superseded_response(&edit_res) || !still_current() {
                counts.skipped += 1;
                continue;
            }
            if edit_res.success || is_message_not_modified(&edit_res) {
                day_state.image_template_identity = template_identity.clone();
                day_state.content_hash = caption_build.content_signature.clone();
                day_state.notification_hash = caption_build.schedule_signature.clone();
                day_state.schedule_slots_summary = caption_build.schedule_slots_summary.clone();
                day_state.group_schedule_summaries_json = regenerated_group_summaries_json;
                day_state.published_group_key = subscription.group_key.clone().unwrap_or_default();
                day_state.published_schedule_halves_json = published_halves;
                day_state.caption_hash = if regenerated_caption_hash.is_empty() {
                    String::new()
                } else {
                    bind_caption_hash(day_state.message_id, &regenerated_caption_hash)
                };
                day_state.caption_frame = if regenerated_caption_hash.is_empty() {
                    String::new()
                } else {
                    CAPTION_FRAME_DAY_LABEL.to_string()
                };
                day_state.updated_at_utc = ctx.now_utc;
                ctx.ports
                    .state_store
                    .save_publication_day(
                        &state_db_path,
                        &subscription.subscription_id,
                        &day_key,
                        &day_state,
                    )
                    .await?;
                persist_day_state_to_actor(ctx, subscription, &day_key, day_state);
                counts.updated += 1;
                continue;
            }

            if !is_edit_not_found_or_uneditable(&edit_res) {
                counts.failed += 1;
                continue;
            }
        }

        if edit_only {
            counts.skipped += 1;
            continue;
        }

        let quiet = ctx
            .state
            .is_quiet_chat(&subscription.channel_chat_id, ctx.now_utc);
        let send_res = ctx
            .ports
            .telegram
            .send_publication_photo(
                &ctx.config.bot.bot_token,
                SendPhotoRequest {
                    chat_id: subscription.channel_chat_id.clone(),
                    png_bytes,
                    file_name,
                    caption: caption_build.caption,
                    lane: ctx.lane,
                    message_thread_id: subscription.message_thread_id,
                    disable_notification: quiet,
                    reply_to_message_id: None,
                },
                &still_current,
            )
            .await?;

        if is_superseded_response(&send_res) || !still_current() {
            counts.skipped += 1;
            continue;
        }
        if let Some(new_id) = send_res.message_id.filter(|&id| send_res.success && id > 0) {
            day_state.message_id = new_id;
            day_state.image_template_identity = template_identity.clone();
            day_state.content_hash = caption_build.content_signature;
            day_state.notification_hash = caption_build.schedule_signature;
            day_state.schedule_slots_summary = caption_build.schedule_slots_summary;
            day_state.group_schedule_summaries_json = regenerated_group_summaries_json;
            day_state.published_schedule_halves_json = published_halves;
            day_state.published_group_key = subscription.group_key.clone().unwrap_or_default();
            day_state.caption_hash = if regenerated_caption_hash.is_empty() {
                String::new()
            } else {
                bind_caption_hash(new_id, &regenerated_caption_hash)
            };
            day_state.caption_frame = if regenerated_caption_hash.is_empty() {
                String::new()
            } else {
                CAPTION_FRAME_DAY_LABEL.to_string()
            };
            day_state.updated_at_utc = ctx.now_utc;
            ctx.ports
                .state_store
                .save_publication_day(
                    &state_db_path,
                    &subscription.subscription_id,
                    &day_key,
                    &day_state,
                )
                .await?;
            persist_day_state_to_actor(ctx, subscription, &day_key, day_state);
            counts.updated += 1;
        } else {
            counts.failed += 1;
        }
    }

    Ok(counts)
}

/// Handles 403 blocked-user and 400/403 missing-chat Telegram failures via `StateCommand`s.
///
/// Returns `true` when the error was handled as a blocked user or missing chat.
pub async fn handle_telegram_chat_failure(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    result: &TelegramApiResult,
) -> BotResult<bool> {
    if result.success {
        return Ok(false);
    }

    if is_blocked_user_telegram_failure(
        &subscription.channel_chat_id,
        result.status_code,
        result.error_text.as_deref(),
    ) {
        if let Ok(uid) = subscription.channel_chat_id.trim().parse::<i64>() {
            apply_blocked_user_transition(ctx, uid).await?;
            return Ok(true);
        }
    }

    if let Some(reason) =
        telegram_publication_pause_reason(result.status_code, result.error_text.as_deref())
    {
        pause_inaccessible_target(ctx, subscription, reason).await?;
        return Ok(true);
    }

    Ok(false)
}

/// Applies a blocked-user transition through `StateCommand::ApplyBlockedTransition` and queues Data API status.
pub async fn apply_blocked_user_transition(
    ctx: &PublishContext<'_>,
    user_id: i64,
) -> BotResult<()> {
    if user_id <= 0 {
        return Ok(());
    }
    ctx.ports
        .telegram
        .restore_private_recipient_blocked(&ctx.config.bot.bot_token, user_id);
    let _ = ctx.state.post(StateCommand::ApplyBlockedTransition {
        user_id,
        blocked: true,
        occurred_at_utc: ctx.now_utc,
        resume_publications: false,
        reply: None,
    });
    if ctx.config.data_api_configured() {
        if let Some(bot_id) = ctx.state.bot_user_id() {
            let db_path = ctx.config.state_db_path();
            let _ = ctx
                .ports
                .data_api_store
                .enqueue_status_transition(
                    &db_path,
                    &BotDataApiTelegramTransition {
                        bot_id,
                        telegram_user_id: user_id,
                        blocked: true,
                        occurred_at_utc: ctx.now_utc,
                    },
                )
                .await;
        }
    }
    Ok(())
}

/// Pauses a subscription whose destination Telegram chat was not found and notifies the owner once.
pub async fn pause_missing_subscription_chat(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
) -> BotResult<()> {
    pause_inaccessible_target(ctx, subscription, MISSING_TELEGRAM_CHAT_PAUSE_ERROR).await
}

pub(super) async fn pause_inaccessible_target(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    reason: &'static str,
) -> BotResult<()> {
    let id = &subscription.subscription_id;
    if !ctx.state.snapshot().subscriptions.get(id).is_some_and(|s| {
        s.enabled
            && s.channel_chat_id == subscription.channel_chat_id
            && s.message_thread_id == subscription.message_thread_id
    }) {
        return Ok(());
    }
    ctx.state.post(StateCommand::PauseMissingChat {
        subscription_id: id.clone(),
        expected_chat: subscription.channel_chat_id.clone(),
        expected_thread: subscription.message_thread_id,
        reason,
        reply: None,
    })?;
    let mut paused = subscription.clone();
    paused.last_sync_error = Some(reason.into());
    deliver_missing_chat_owner_notice(ctx, &paused).await
}

/// Delivers the owner notice for a subscription paused due to `MISSING_TELEGRAM_CHAT_PAUSE_ERROR`.
pub async fn deliver_missing_chat_owner_notice(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
) -> BotResult<()> {
    if subscription.owner_user_id <= 0 {
        return Ok(());
    }
    let rights = subscription.last_sync_error.as_deref()
        == Some(crate::state::TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR);
    let reason = if rights {
        crate::state::TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR
    } else {
        MISSING_TELEGRAM_CHAT_PAUSE_ERROR
    };
    if subscription.last_owner_notified_sync_error.as_deref() == Some(reason) {
        return Ok(());
    }
    if !ctx
        .cooldowns
        .try_reserve_missing_chat_notice(&subscription.subscription_id, ctx.now_utc)
    {
        return Ok(());
    }

    let explanation = if rights {
        "бот не має права надсилати повідомлення в цей чат або канал"
    } else {
        "Telegram не знаходить чат або канал"
    };
    let text = format!(
        "⏸ Публікацію графіків призупинено, бо {explanation}.\n\n\
         Адреса: {}\n\
         Чат: {}\n\n\
         Перевірте, що бот доданий до потрібного чату або каналу та має право надсилати повідомлення. \
         Відкрийте «Канали/групи» (/channels), оберіть потрібне підключення та увімкніть надсилання після відновлення доступу. \
         Якщо чат змінився, підключіть потрібний чат заново. Збережені адреси та історію повідомлень не видалено.",
        sanitize_for_telegram_html(&subscription.address_label),
        sanitize_for_telegram_html(&subscription.channel_display_name)
    );
    let owner_chat = subscription.owner_user_id.to_string();
    let res = ctx
        .ports
        .telegram
        .send_text(
            &ctx.config.bot.bot_token,
            SendTextRequest {
                chat_id: owner_chat.clone(),
                text,
                lane: ctx.lane,
                remove_reply_keyboard: false,
                reply_to_message_id: None,
                message_thread_id: None,
                disable_notification: ctx.state.is_quiet_chat(&owner_chat, ctx.now_utc),
            },
        )
        .await?;

    let owner_blocked =
        is_blocked_user_telegram_failure(&owner_chat, res.status_code, res.error_text.as_deref());
    if owner_blocked {
        apply_blocked_user_transition(ctx, subscription.owner_user_id).await?;
    }
    if res.success || owner_blocked {
        let _ = ctx.state.post(StateCommand::MarkMissingChatNotified {
            subscription_id: subscription.subscription_id.clone(),
            expected_chat: subscription.channel_chat_id.clone(),
            reason,
        });
        ctx.cooldowns
            .clear_missing_chat_notice_retry(&subscription.subscription_id);
    }
    Ok(())
}

/// Persists a resolved-schedule audit row if `audit_db_path != state_db_path`.
pub async fn append_resolved_schedule_audit(
    ctx: &PublishContext<'_>,
    entry: &ResolvedAddressScheduleEntry,
) -> BotResult<()> {
    let audit_path = ctx.config.resolved_schedules_db_path();
    let state_path = ctx.config.state_db_path();
    if paths_match_case_insensitive(&audit_path, &state_path) {
        return Err(BotLogicError::Configuration(
            "Audit history and bot state paths must be different.".into(),
        ));
    }
    ctx.ports
        .ops_store
        .append_resolved_schedule(&audit_path, entry)
        .await
}

/// Checks if two paths refer to the same file path case-insensitively.
#[must_use]
pub fn paths_match_case_insensitive(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

// ── Internal Persistence Helpers ─────────────────────────────────────────────

async fn prepare_pending_no_outages_notice(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    day_epoch: i64,
    state: Option<DayMessageState>,
    operation_key: String,
) -> BotResult<DayMessageState> {
    let mut pending =
        PublishDeduplicationHelper::mark_pending_send(state, day_epoch, operation_key, ctx.now_utc);
    let db_path = ctx.config.state_db_path();
    if let Err(err) = ctx
        .ports
        .state_store
        .save_publication_day(&db_path, &subscription.subscription_id, day_key, &pending)
        .await
    {
        pending.pending_publish_registered_at_utc = None;
        return Err(err);
    }
    persist_day_state_to_actor(ctx, subscription, day_key, pending.clone());
    Ok(pending)
}

async fn failed_no_outages_notice(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    mut pending: DayMessageState,
    result: TelegramApiResult,
) -> BotResult<PublishResult> {
    if result.is_explicit_rejection {
        pending.pending_publish_registered_at_utc = None;
        let db_path = ctx.config.state_db_path();
        ctx.ports
            .state_store
            .save_publication_day(&db_path, &subscription.subscription_id, day_key, &pending)
            .await?;
        persist_day_state_to_actor(ctx, subscription, day_key, pending);
    }
    if is_superseded_response(&result) {
        return Ok(PublishResult::superseded());
    }
    let err_msg = format!(
        "Telegram publish failed for day {day_key}. {}",
        result
            .error_text
            .as_deref()
            .unwrap_or("Unknown Telegram API error.")
    );
    Ok(PublishResult::telegram_failed(err_msg, result))
}

async fn prepare_pending_publish_state(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    day_epoch: i64,
    message_state: Option<DayMessageState>,
    operation_key: String,
) -> BotResult<DayMessageState> {
    let pending = PublishDeduplicationHelper::mark_pending_send(
        message_state,
        day_epoch,
        operation_key,
        ctx.now_utc,
    );
    let db_path = ctx.config.state_db_path();
    ctx.ports
        .state_store
        .save_publication_day(&db_path, &subscription.subscription_id, day_key, &pending)
        .await?;
    persist_day_state_to_actor(ctx, subscription, day_key, pending.clone());
    Ok(pending)
}

async fn handle_photo_publish_failure(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    mut pending: DayMessageState,
    rollback: &PendingPublishRollback,
    send_res: &TelegramApiResult,
    _original_state: Option<&DayMessageState>,
) -> BotResult<()> {
    if !send_res.is_explicit_rejection {
        return Ok(());
    }
    if !rollback.had_state {
        let db_path = ctx.config.state_db_path();
        let _ = ctx
            .ports
            .state_store
            .delete_publication_day(&db_path, &subscription.subscription_id, day_key)
            .await;
        subscription.day_messages.remove(day_key);
        let _ = ctx.state.record_day_messages_removed(
            &subscription.subscription_id,
            vec![day_key.to_string()],
            ctx.now_utc,
        );
    } else {
        pending.content_hash = rollback.content_hash.clone();
        pending.notification_hash = rollback.notification_hash.clone();
        pending.schedule_slots_summary = rollback.schedule_slots_summary.clone();
        PublishDeduplicationHelper::clear_pending_send(&mut pending);
        let db_path = ctx.config.state_db_path();
        ctx.ports
            .state_store
            .save_publication_day(&db_path, &subscription.subscription_id, day_key, &pending)
            .await?;
        persist_day_state_to_actor(ctx, subscription, day_key, pending);
    }
    Ok(())
}

async fn delete_previous_message_or_warn(
    ctx: &PublishContext<'_>,
    subscription: &ChannelSubscriptionState,
    chat_id: &str,
    old_message_id: i32,
    warn_owner_on_failure: bool,
) -> BotResult<()> {
    let delete_res = ctx
        .ports
        .telegram
        .delete_message(&ctx.config.bot.bot_token, chat_id, old_message_id, ctx.lane)
        .await?;
    if !is_delete_message_result_successful(&delete_res) {
        tracing::warn!(
            status = ?delete_res.status_code,
            message_id = old_message_id,
            "Failed to delete previous schedule message"
        );
        if is_rate_limited(&delete_res) {
            ctx.cooldowns
                .start_cooldown(chat_id, &delete_res, ctx.now_utc, None);
        } else if warn_owner_on_failure && subscription.owner_user_id > 0 {
            let owner_chat = subscription.owner_user_id.to_string();
            let text = format!(
                "⚠️ Новий графік опубліковано, але попередній не вдалося видалити. Якщо він ще в чаті, видаліть його вручну.\n{} ({})",
                sanitize_for_telegram_html(&subscription.address_label),
                sanitize_for_telegram_html(&subscription.channel_display_name)
            );
            let _ = ctx
                .ports
                .telegram
                .send_text(
                    &ctx.config.bot.bot_token,
                    SendTextRequest {
                        chat_id: owner_chat.clone(),
                        text,
                        lane: ctx.lane,
                        remove_reply_keyboard: false,
                        reply_to_message_id: None,
                        message_thread_id: None,
                        disable_notification: ctx.state.is_quiet_chat(&owner_chat, ctx.now_utc),
                    },
                )
                .await;
        }
    }
    Ok(())
}

fn persist_day_state_to_actor(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    day_key: &str,
    day_state: DayMessageState,
) {
    subscription
        .day_messages
        .insert(day_key.to_string(), day_state.clone());
    subscription.updated_at_utc = ctx.now_utc;
    let _ = ctx
        .state
        .record_day_message_update(&subscription.subscription_id, day_key, day_state);
}

/// Never infer a withdrawal from a transport error or a filtered day.
/// A delayed pass must not withdraw today's schedule after midnight.
pub(super) fn withdrawn_day_key(root: &Value, tz: Tz, now: DateTime<Utc>) -> Option<String> {
    let epoch = root.get("mykolaivWithdrawnDay")?.as_i64()?;
    let date = now.with_timezone(&tz).date_naive().succ_opt()?;
    let day = dtek_core::time::local_day_epoch(date, tz);
    let days = root.get("fact")?.get("data")?.as_object()?;
    (day == epoch && !days.contains_key(&epoch.to_string())).then(|| epoch.to_string())
}

async fn correct_withdrawn_day(
    ctx: &PublishContext<'_>,
    sub: &mut ChannelSubscriptionState,
    root: &Value,
    tz: Tz,
    fingerprint: &str,
    revision: i64,
) -> BotResult<Option<PublishResult>> {
    let Some(key) = withdrawn_day_key(root, tz, ctx.now_utc) else {
        return Ok(None);
    };
    if !super::flow::is_mykolaiv_schedule_source(
        ctx.config
            .bot
            .region_sources
            .get(&sub.region_id)
            .map(String::as_str),
    ) {
        return Ok(None);
    }
    let Some(old) = sub
        .day_messages
        .get(&key)
        .cloned()
        .filter(|d| d.message_id > 0 && d.day_epoch.to_string() == key)
    else {
        return Ok(None);
    };
    if old.pending_publish_registered_at_utc.is_some_and(|t| {
        ctx.now_utc - t
            < Duration::seconds(PublishDeduplicationHelper::DEFAULT_PENDING_OPERATION_TTL_SECS)
    }) || ctx
        .cooldowns
        .is_cooling_down(&sub.channel_chat_id, ctx.now_utc)
    {
        return Ok(Some(PublishResult::ok(
            false,
            None,
            vec![],
            false,
            true,
            vec![],
        )));
    }
    let current = || {
        ctx.is_publication_snapshot_current(&sub.subscription_id, fingerprint, revision)
            && ctx
                .state
                .latest_subscription_for_publish(&sub.subscription_id)
                .and_then(|s| s.day_messages.get(&key).cloned())
                .is_some_and(|d| {
                    d.message_id == old.message_id
                        && d.content_hash == old.content_hash
                        && d.pending_publish_registered_at_utc
                            == old.pending_publish_registered_at_utc
                })
    };
    if !current() {
        return Ok(Some(PublishResult::superseded()));
    }
    let Some(day) = ctx.now_utc.with_timezone(&tz).date_naive().succ_opt() else {
        return Ok(None);
    };
    let body = format!(
        "⚠️ Миколаївобленерго прибрало графік на {}. Попередні години відключень більше не підтверджені. Повідомлю, коли з’явиться оновлений графік.",
        day.format("%d.%m.%Y")
    );
    let as_text = old.caption_frame.starts_with(TEXT_FALLBACK_FRAME)
        || is_no_outages_notice_content_hash(Some(&old.content_hash));
    let png = if as_text {
        None
    } else {
        match ctx
            .ports
            .renderer
            .render_withdrawal(day, &ctx.config.bot, &ctx.config.resolved_data_dir())
            .await
        {
            Ok(bytes) => bytes,
            Err(BotLogicError::Cancelled) => return Err(BotLogicError::Cancelled),
            Err(_) => {
                tracing::warn!("Withdrawal image unavailable, correcting caption");
                None
            }
        }
    };
    let replaced_image = png.is_some();
    let result = if let Some(png_bytes) = png {
        ctx.ports
            .telegram
            .edit_publication_photo(
                &ctx.config.bot.bot_token,
                EditPhotoMediaRequest {
                    chat_id: sub.channel_chat_id.clone(),
                    message_id: old.message_id,
                    png_bytes,
                    file_name: "schedule-withdrawn.png".into(),
                    caption: body.clone(),
                    lane: ctx.lane,
                },
                &current,
            )
            .await?
    } else {
        ctx.ports
            .telegram
            .edit_schedule_message(
                &ctx.config.bot.bot_token,
                dtek_net::telegram::ScheduleMessageEdit {
                    chat_id: &sub.channel_chat_id,
                    message_id: old.message_id,
                    body: &body,
                    as_text,
                },
                ctx.lane,
                &current,
            )
            .await?
    };
    if is_superseded_response(&result) || !current() {
        return Ok(Some(PublishResult::superseded()));
    }
    let missing = result.is_explicit_rejection
        && result
            .error_text
            .as_deref()
            .is_some_and(|e| e.to_ascii_lowercase().contains("message to edit not found"));
    if !result.success && !is_message_not_modified(&result) && !missing {
        if is_rate_limited(&result) {
            ctx.cooldowns
                .start_cooldown(&sub.channel_chat_id, &result, ctx.now_utc, None);
        }
        return Ok(Some(PublishResult::telegram_failed(
            "Could not correct withdrawn schedule",
            result,
        )));
    }
    // Retire only the active publication cursor. Keep the edited post in
    // Telegram and allow an identical schedule to be published again.
    ctx.ports
        .state_store
        .delete_publication_day(&ctx.config.state_db_path(), &sub.subscription_id, &key)
        .await?;
    sub.day_messages.remove(&key);
    sub.updated_at_utc = ctx.now_utc;
    let _ = ctx
        .state
        .record_day_messages_removed(&sub.subscription_id, vec![key], ctx.now_utc);
    tracing::info!(day = %day, as_text, missing, replaced_image, "Mykolaiv withdrawn day reconciled");
    Ok(None)
}

fn prune_expired_day_messages(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    active_day_keys: &HashSet<String>,
    tz: Tz,
) {
    let obsolete: Vec<String> = subscription
        .day_messages
        .iter()
        .filter(|(k, v)| {
            !active_day_keys.contains(*k)
                && is_expired_publication_day(v.day_epoch, tz, ctx.now_utc)
        })
        .map(|(k, _)| k.clone())
        .collect();
    if obsolete.is_empty() {
        return;
    }
    for key in &obsolete {
        subscription.day_messages.remove(key);
    }
    subscription.updated_at_utc = ctx.now_utc;
    let _ = ctx.state.record_day_messages_removed(
        &subscription.subscription_id,
        obsolete,
        ctx.now_utc,
    );
}

async fn record_first_delivery(
    ctx: &PublishContext<'_>,
    subscription: &mut ChannelSubscriptionState,
    suitable: bool,
) {
    if !suitable {
        return;
    }
    let accepted_at = Utc::now();
    super::health::record_progress(
        ctx,
        subscription,
        dtek_storage::setup_attempts::Progress::Accepted,
        accepted_at,
    )
    .await;
    let Some(funnel_id) = subscription
        .assistant_funnel_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return;
    };
    if subscription.assistant_first_delivery_at_utc.is_some() {
        return;
    }
    let db_path = ctx.config.state_db_path();
    if let Ok(true) = ctx
        .ports
        .state_store
        .try_mark_assistant_first_delivery(
            &db_path,
            &subscription.subscription_id,
            funnel_id,
            accepted_at,
        )
        .await
    {
        subscription.assistant_first_delivery_at_utc = Some(accepted_at);
        let _ = ctx.state.post(StateCommand::MarkAssistantFirstDelivery {
            subscription_id: subscription.subscription_id.clone(),
            accepted_at_utc: accepted_at,
        });
        let chat_id = subscription
            .channel_chat_id
            .trim()
            .parse::<i64>()
            .unwrap_or(subscription.owner_user_id);
        ctx.ports.assistant.log_funnel_event(
            FunnelStage::FirstDelivery,
            subscription.owner_user_id,
            chat_id,
            funnel_id,
            None,
            Some(&subscription.subscription_id),
            true,
        );
    }
}

/// Verifies a Data API personal address row for `subscription` using `data_api_subscription_to_lookup`.
#[must_use]
pub fn validate_personal_address_group(
    subscription: &ChannelSubscriptionState,
    personal: &dtek_core::models::DtekDataApiSubscription,
) -> Option<(String, String)> {
    let lookup = data_api_subscription_to_lookup(
        personal,
        subscription.group_key.as_deref(),
        Some(&subscription.selected_line_id),
        subscription.last_confirmed_line_count,
        subscription.line_selection_needs_confirmation,
    );
    if !lookup.success {
        return None;
    }
    let gk = lookup.group_key?;
    let gl = lookup.group_label.unwrap_or_else(|| gk.clone());
    Some((gk, gl))
}

#[cfg(test)]
mod change_line_tests {
    use super::interval_change_line;
    #[test]
    fn describes_only_clear_interval_differences() {
        let before = "відключення: 09:00-11:30, 18:30-20:00";
        let after = "відключення: 09:00-11:30, 18:00-20:00";
        assert_eq!(
            interval_change_line(before, after).as_deref(),
            Some("Початок відключення о 18:00 замість 18:30.")
        );
        assert!(interval_change_line(before, "можливі: 18:00-20:00").is_none());
        assert!(interval_change_line("неповний графік", after).is_none());
        assert!(interval_change_line(before, before).is_none());
    }
}
