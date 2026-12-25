use super::composition::TEXT_FALLBACK_FRAME;
use super::decision::regional_selection;
use super::delivery::{
    correct_withdrawn_day, delete_previous_message_or_warn, is_superseded_response, send_schedule,
};
use super::persistence::{
    handle_photo_publish_failure, persist_day_state_to_actor, prepare_pending_publish_state,
    prune_expired_day_messages, record_first_delivery, save_day,
};
use super::PublishContext;
use crate::error::{BotLogicError, BotResult};
use crate::outage_text::{is_no_outages_notice_content_hash, resolve_publish_day_label};
use crate::parsing::ALL_GROUPS_SENTINEL;
use crate::ports::SendPhotoRequest;
use crate::publication::flow::{
    build_group_schedule_summaries_json, has_schedule_image_template_changed,
    have_meaningful_group_schedule_changes, html_unescape_basic,
    image_template_operation_group_key, interactive_sync_target, is_message_level_edit_rejection,
    is_message_not_modified, is_rate_limited, is_today_in_timezone,
    publication_snapshot_fingerprint, resolve_day_notification_reply_message_id,
    PendingPublishRollback, PublishResult,
};
use chrono::Duration;
use chrono_tz::Tz;
use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{ChannelSubscriptionState, DayMessageState};
use dtek_core::schedule::{PublishDeduplicationHelper, ScheduleChangeBaseline};
use serde_json::Value;
use std::collections::HashSet;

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
        crate::publication::health::observe_schedule(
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

        if ctx.should_defer_send(&publication_chat_id) {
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
                        .start_cooldown(&publication_chat_id, &edit, ctx.now_utc, None)
                        .await;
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
            crate::publication::health::render_failed();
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
        save_day(ctx, subscription, &day_key, new_day_state).await?;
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
