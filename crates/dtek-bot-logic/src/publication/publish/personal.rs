use super::composition::{personal_caption, PersonalCaption, TEXT_FALLBACK_FRAME};
use super::decision::only_status_changed;
use super::delivery::{
    correct_withdrawn_day, delete_previous_message_or_warn, is_superseded_response,
    send_no_outages, send_schedule,
};
use super::persistence::{
    failed_no_outages_notice, handle_photo_publish_failure, persist_day_state_to_actor,
    prepare_pending_publish_state, prune_expired_day_messages, record_first_delivery, save_day,
    save_unsent_notice,
};
use super::{PublishContext, PublishDayOptions};
use crate::error::{BotLogicError, BotResult};
use crate::outage_text::{
    build_advance_no_outages_notification_hash, build_advance_no_outages_notification_text,
    build_no_outages_notice_content_hash, build_no_outages_schedule_update_text,
    build_no_outages_today_notification_text, is_no_outages_notice_content_hash,
    resolve_publish_day_label,
};
use crate::ports::SendPhotoRequest;
use crate::publication::flow::{
    append_schedule_change_detail, bind_caption_hash, build_caption_frame, build_framed_caption,
    build_publication_png_file_name, compute_published_caption_hash,
    has_schedule_image_template_changed, image_template_operation_group_key,
    interactive_sync_target, is_caption_hash_bound_to, is_legacy_schedule_hash_state,
    is_pending_advance_no_outages_notice, is_pending_initial_no_outages_notice,
    is_schedule_hash_equivalent, is_today_in_timezone, no_outages_operation_key,
    publication_snapshot_fingerprint, resolve_day_notification_reply_message_id,
    resolve_schedule_hash, CaptionRefresh, FramedCaptionInput, PendingPublishRollback,
    PublishResult, CAPTION_FRAME_DAY_LABEL,
};
use chrono::Duration;
use chrono_tz::Tz;
use dtek_core::comparers::ordinal_ignore_case_eq;
use dtek_core::display::{ScheduleCaptionBuilder, ScheduleNotificationTimeHelper};
use dtek_core::models::{ChannelSubscriptionState, DayMessageState};
use dtek_core::schedule::{PublishDeduplicationHelper, ScheduleChangeBaseline};
use serde_json::Value;
use std::collections::HashSet;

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
            &crate::publication::public_address_label(subscription),
            subscription.group_label.as_deref(),
            outage_info_for_caption.as_deref(),
            tz,
            subscription.post_appearance_settings.as_ref(),
            subscription.is_group_only(),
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
        let legacy_schedule_hash = caption_build.legacy_schedule_signature.clone();
        let previous_summary_norm = previous_summary.as_deref().map(str::trim).unwrap_or("");
        let current_summary_norm = caption_build.schedule_slots_summary.trim();
        let previous_schedule_hash = message_state
            .as_ref()
            .map(|m| resolve_schedule_hash(m).to_string());

        let confirmed = caption_build.has_complete_schedule && !caption_build.reference_only;
        let trust_changed_only = only_status_changed(
            published_group_changed,
            previous_summary_norm,
            current_summary_norm,
        );
        // Hold only a status change. Do not advance any published hash, summary
        // or image baseline until Telegram has a reason to receive an update.
        if caption_build.reference_only
            && (schedule_root["referenceReason"] == "pending"
                || (schedule_root["referenceReason"] == "queued_pending" && trust_changed_only))
            && !published_group_changed
            && !template_changed
            && message_state.as_ref().is_some_and(|ms| {
                ms.pending_publish_operation_key
                    .as_deref()
                    .is_none_or(str::is_empty)
                    && (ms.message_id > 0
                        || is_no_outages_notice_content_hash(Some(&ms.content_hash)))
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
                    ) || ctx.should_defer_send(&publication_chat_id)
                    {
                        has_pending_publish = true;
                        continue;
                    }

                    let mut staged = prepare_pending_publish_state(
                        ctx,
                        subscription,
                        &day_key,
                        day_epoch,
                        message_state,
                        advance_op,
                    )
                    .await?;

                    let advance_msg = build_advance_no_outages_notification_text(Some(
                        &crate::publication::public_address_label(subscription),
                    ));
                    let send_res = send_no_outages(
                        ctx,
                        subscription,
                        &publication_fingerprint,
                        publication_user_revision,
                        advance_msg,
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
                    save_day(ctx, subscription, &day_key, staged.clone()).await?;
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

            // At midnight an unacknowledged advance is still the first notice
            // for this date. Respect its original guard, then retry as "today".
            let pending_advance = is_pending_advance_no_outages_notice(message_state.as_ref())
                && message_state.as_ref().is_some_and(|ms| ms.message_id <= 0);
            if ((message_state.is_none() && publish_no_outages_today_notice)
                || is_pending_initial_no_outages_notice(message_state.as_ref())
                || pending_advance)
                && region_has_outages
                && is_today_in_timezone(day_epoch, tz, ctx.now_utc)
            {
                let initial_op =
                    no_outages_operation_key(subscription, &day_key, "initial", &schedule_hash);
                let advance_op = pending_advance.then(|| {
                    no_outages_operation_key(subscription, &day_key, "advance", &schedule_hash)
                });
                if ctx.should_defer_send(&publication_chat_id)
                    || PublishDeduplicationHelper::should_skip_sending(
                        message_state.as_ref(),
                        advance_op.as_deref().unwrap_or(&initial_op),
                        ctx.now_utc,
                        pending_ttl,
                    )
                {
                    // Only setup sets publish_no_outages_today_notice. Keep the
                    // intent for scheduled sync even if setup ends during a 429.
                    // No Telegram request was made, so there is no unknown-send TTL.
                    if message_state.is_none() {
                        let deferred = DayMessageState {
                            day_epoch,
                            pending_publish_operation_key: Some(initial_op),
                            updated_at_utc: ctx.now_utc,
                            ..Default::default()
                        };
                        save_unsent_notice(ctx, subscription, &day_key, deferred).await?;
                    }
                    has_pending_publish = true;
                    continue;
                }

                let mut staged = prepare_pending_publish_state(
                    ctx,
                    subscription,
                    &day_key,
                    day_epoch,
                    message_state,
                    initial_op,
                )
                .await?;

                let msg = build_no_outages_today_notification_text(
                    &crate::publication::public_address_label(subscription),
                );
                let send_res = send_no_outages(
                    ctx,
                    subscription,
                    &publication_fingerprint,
                    publication_user_revision,
                    msg,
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
                save_day(ctx, subscription, &day_key, staged).await?;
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
                    ) || ctx.should_defer_send(&publication_chat_id))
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
                    let mut staged = prepare_pending_publish_state(
                        ctx,
                        subscription,
                        &day_key,
                        day_epoch,
                        Some(ms),
                        update_op,
                    )
                    .await?;

                    let update_msg = build_no_outages_schedule_update_text(
                        Some(&crate::publication::public_address_label(subscription)),
                        resolved_publish_day_label,
                    );
                    let send_res = send_no_outages(
                        ctx,
                        subscription,
                        &publication_fingerprint,
                        publication_user_revision,
                        update_msg,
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
                    save_day(ctx, subscription, &day_key, staged).await?;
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
                        address_label: &crate::publication::public_address_label(subscription),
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
        if ctx.should_defer_send(&publication_chat_id) {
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
                &crate::publication::flow::schedule_image_address(
                    subscription,
                    &publication_group_key,
                ),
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
        let caption = personal_caption(PersonalCaption {
            subscription,
            schedule_root,
            publication_group_key: &publication_group_key,
            day_epoch,
            resolved_publish_day_label,
            outage_info_for_caption: outage_info_for_caption.as_deref(),
            tz,
            now_utc: ctx.now_utc,
            base_caption: &caption_build.caption,
            text_fallback,
            show_update_banner,
            published_group_changed,
            frame_prev_group: frame_prev_group.as_deref(),
            current_group_key,
            confirmed,
            day_schedule_changed,
            previous_summary_norm,
            current_summary_norm,
        });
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
                format!("{TEXT_FALLBACK_FRAME}{}", CAPTION_FRAME_DAY_LABEL)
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

        save_day(ctx, subscription, &day_key, new_day_state.clone()).await?;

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
