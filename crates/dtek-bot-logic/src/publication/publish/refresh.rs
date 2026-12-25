use super::composition::TEXT_FALLBACK_FRAME;
use super::decision::{is_caption_refresh_current, regional_selection};
use super::delivery::{handle_telegram_chat_failure, is_superseded_response};
use super::persistence::{persist_day_state_to_actor, save_day};
use super::{PublishContext, CHAT_REJECTION_COOLDOWN_SECS};
use crate::error::BotResult;
use crate::outage_text::{
    is_no_outages_notice_content_hash, normalize_outage_info_text, resolve_publish_day_label,
};
use crate::ports::{EditPhotoMediaRequest, SendPhotoRequest};
use crate::publication::flow::{
    bind_caption_hash, build_group_schedule_summaries_json, build_publication_png_file_name,
    compute_published_caption_hash, interactive_sync_target, is_edit_not_found_or_uneditable,
    is_message_level_edit_rejection, is_message_not_modified, is_rate_limited,
    publication_snapshot_fingerprint, CaptionRefresh, CAPTION_FRAME_DAY_LABEL,
};
use crate::state::is_blocked_user_telegram_failure;
use chrono::Duration;
use chrono_tz::Tz;
use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{ChannelSubscriptionState, DayMessageState, DtekAddressLookupRequest};
use dtek_core::schedule::ScheduleChangeBaseline;
use serde_json::Value;
use std::collections::HashMap;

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
                .start_cooldown(&subscription.channel_chat_id, &res, ctx.now_utc, None)
                .await;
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
            ctx.cooldowns
                .start_cooldown(
                    &subscription.channel_chat_id,
                    &res,
                    ctx.now_utc,
                    Some(Duration::seconds(CHAT_REJECTION_COOLDOWN_SECS)),
                )
                .await;
            return Ok(refreshed_count);
        }

        return Ok(refreshed_count);
    }

    Ok(refreshed_count)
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
                        let binding =
                            bindings.remove(&subscription.subscription_id).or_else(|| {
                                bindings
                                    .into_iter()
                                    .find(|(k, _)| {
                                        k.eq_ignore_ascii_case(&subscription.subscription_id)
                                    })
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
                    &crate::publication::public_address_label(subscription),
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
                        &crate::publication::flow::schedule_image_address(subscription, group_key),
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
                save_day(ctx, subscription, &day_key, day_state).await?;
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
            save_day(ctx, subscription, &day_key, day_state).await?;
            counts.updated += 1;
        } else {
            counts.failed += 1;
        }
    }

    Ok(counts)
}
