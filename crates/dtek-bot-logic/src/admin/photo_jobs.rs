//! Bulk schedule PNG refresh job (`admin:rephoto:*`).
//!
//! Captures immutable `AdminPhotoTarget` snapshots on the main `LocalSet` loop,
//! validates admin authorization & freshness before each target and day re-render,
//! regenerates PNGs on `SendLane::Background`, and reports progress/completion.
//!
//! Ported from `TelegramChannelOutageBotHostedService.AdminPhotoJobs.cs`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use chrono::Utc;
use serde_json::Value;
use tracing::warn;

use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{
    BotDataApiBinding, BotPersistentState, ChannelSubscriptionState, DayMessageState,
    DtekAddressLookupRequest, DtekRegionSnapshot,
};
use dtek_core::regions::source_id_for_region;
use dtek_core::schedule::{PublishDeduplicationHelper, ScheduleChangeBaseline};

use crate::admin::{is_message_not_modified, send_private_text_safe, AdminRuntime};
use crate::error::BotResult;
use crate::fingerprints::{
    data_api_settlement, interactive_sync_target_fingerprint, push_field_opt_str, push_field_str,
    sha256_upper,
};
use crate::outage_text::{
    is_no_outages_notice_content_hash, normalize_outage_info_text, resolve_publish_day_label,
};
use crate::parsing::build_png_file_name;
use crate::ports::{
    BotPorts, BotRuntimeConfig, DayRendererPort, EditPhotoMediaRequest, SendLane, SendPhotoRequest,
};
use crate::state::{BotRuntimeState, StateHandle};

/// Immutable snapshot of one published day message captured for bulk refresh.
#[derive(Debug, Clone)]
pub struct AdminPhotoDay {
    pub key: String,
    pub snapshot: DayMessageState,
}

/// Immutable snapshot of one enabled subscription and its day messages captured on the main loop.
#[derive(Debug, Clone)]
pub struct AdminPhotoTarget {
    pub subscription_id: String,
    pub snapshot: ChannelSubscriptionState,
    pub fingerprint: String,
    pub target_fingerprint: String,
    pub user_revision: i64,
    pub use_api: bool,
    pub personal: bool,
    pub binding: Option<BotDataApiBinding>,
    pub days: Vec<AdminPhotoDay>,
}

/// Counters returned by a bulk photo refresh job.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdminPhotoRefreshSummary {
    pub updated: usize,
    pub skipped: usize,
    pub failed: usize,
    pub stopped_by_auth: bool,
}

impl AdminPhotoRefreshSummary {
    #[must_use]
    pub fn format_message(&self) -> String {
        if self.stopped_by_auth {
            format!(
                "Оновлення картинок зупинено: доступ адміністратора або підключення бота змінилися. Оновлено: {}.",
                self.updated
            )
        } else {
            format!(
                "Оновлення картинок завершено. Оновлено: {}, пропущено: {}, помилок: {}.",
                self.updated, self.skipped, self.failed
            )
        }
    }
}

/// Computes a freshness fingerprint capturing publication identity & rendering settings.
#[must_use]
pub fn publication_snapshot_fingerprint(
    sub: &ChannelSubscriptionState,
    renderer: &dyn DayRendererPort,
) -> String {
    let target = interactive_sync_target_fingerprint(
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
    );
    let template_id = renderer.image_template_identity(sub);
    let appearance_json = sub
        .post_appearance_settings
        .as_ref()
        .and_then(|p| serde_json::to_string(p).ok())
        .unwrap_or_default();

    let mut buf = String::with_capacity(256);
    buf.push('{');
    push_field_str(&mut buf, true, "Target", &target);
    push_field_str(&mut buf, false, "AddressLabel", &sub.address_label);
    push_field_opt_str(&mut buf, false, "GroupKey", sub.group_key.as_deref());
    push_field_opt_str(&mut buf, false, "GroupLabel", sub.group_label.as_deref());
    push_field_str(&mut buf, false, "TemplateIdentity", &template_id);
    push_field_str(&mut buf, false, "Appearance", &appearance_json);
    buf.push('}');
    sha256_upper(buf.as_bytes())
}

/// Captures immutable `AdminPhotoTarget` snapshots for every enabled subscription with published days.
#[must_use]
pub fn capture_admin_photo_targets(
    state: &BotRuntimeState,
    state_handle: &StateHandle,
    config: &BotRuntimeConfig,
    renderer: &dyn DayRendererPort,
) -> Vec<AdminPhotoTarget> {
    let routing = crate::data_api::DataApiRoutingState::from_runtime(state, config);
    let now_utc = Utc::now();
    let mut targets = Vec::new();
    for row in state.persistent.subscriptions.values() {
        if !row.enabled || row.day_messages.is_empty() {
            continue;
        }
        let target_fp = interactive_sync_target_fingerprint(
            row.owner_user_id,
            &row.channel_chat_id,
            row.message_thread_id,
            &row.region_id,
            &row.city,
            &row.street,
            &row.house,
            row.manual_group_key.as_deref(),
            row.is_all_groups_subscription,
            &row.selected_line_id,
        );
        let pub_fp = publication_snapshot_fingerprint(row, renderer);
        let binding = routing.find_saved_binding(&row.subscription_id).cloned();
        let personal = crate::data_api::is_data_api_personal_address(config, &routing, row);
        let use_api =
            crate::data_api::is_data_api_publication_active(config, &routing, row, now_utc);

        let days: Vec<AdminPhotoDay> = row
            .day_messages
            .iter()
            .map(|(k, v)| AdminPhotoDay {
                key: k.clone(),
                snapshot: v.clone(),
            })
            .collect();

        targets.push(AdminPhotoTarget {
            subscription_id: row.subscription_id.clone(),
            snapshot: row.clone(),
            fingerprint: pub_fp,
            target_fingerprint: target_fp,
            user_revision: state_handle.data_api_user_revision(row.owner_user_id),
            use_api,
            personal,
            binding,
            days,
        });
    }
    targets.sort_by(|a, b| a.subscription_id.cmp(&b.subscription_id));
    targets
}

/// Freshness guard verifying that neither the subscription nor the specific day changed since capture.
#[must_use]
pub fn is_admin_photo_current(
    live_state: &BotPersistentState,
    state_handle: &StateHandle,
    target: &AdminPhotoTarget,
    day: Option<&AdminPhotoDay>,
    renderer: &dyn DayRendererPort,
) -> bool {
    let Some(mut live_owned) = live_state.subscriptions.get(&target.subscription_id).cloned()
    else {
        return false;
    };
    state_handle.apply_live_publication_overlay(&mut live_owned);
    let live = &live_owned;
    if !live.enabled {
        return false;
    }
    if state_handle.data_api_user_revision(live.owner_user_id) != target.user_revision {
        return false;
    }
    let live_target = interactive_sync_target_fingerprint(
        live.owner_user_id,
        &live.channel_chat_id,
        live.message_thread_id,
        &live.region_id,
        &live.city,
        &live.street,
        &live.house,
        live.manual_group_key.as_deref(),
        live.is_all_groups_subscription,
        &live.selected_line_id,
    );
    if live_target != target.target_fingerprint {
        return false;
    }
    if publication_snapshot_fingerprint(live, renderer) != target.fingerprint {
        return false;
    }
    if live.address_label != target.snapshot.address_label
        || live.group_label != target.snapshot.group_label
    {
        return false;
    }

    if let Some(d) = day {
        let Some(current_day) = live.day_messages.get(&d.key) else {
            return false;
        };
        if current_day.message_id != d.snapshot.message_id
            || current_day.day_epoch != d.snapshot.day_epoch
            || current_day.content_hash != d.snapshot.content_hash
            || current_day.caption_hash != d.snapshot.caption_hash
        {
            return false;
        }
    }

    true
}

/// Captures targets on the main loop and spawns a deduplicated background bulk photo refresh job.
pub fn queue_admin_photo_refresh(
    state: &Rc<RefCell<BotRuntimeState>>,
    state_handle: &StateHandle,
    admin: &Rc<RefCell<AdminRuntime>>,
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    admin_user_id: i64,
) -> bool {
    if !config.is_admin(admin_user_id) {
        return false;
    }

    let Some(guard) = admin.borrow().try_acquire_job_key("regenerate-photos") else {
        return false;
    };

    let targets = {
        let st = state.borrow();
        capture_admin_photo_targets(&st, state_handle, config, ports.renderer.as_ref())
    };

    let bg_ports = ports.clone();
    let bg_config = config.clone();
    let bg_handle = state_handle.clone();
    let handle = tokio::spawn(async move {
        let _guard = guard;
        let report = match regenerate_admin_photos_snapshot(
            &bg_ports,
            &bg_config,
            &bg_handle,
            admin_user_id,
            &targets,
        )
        .await
        {
            Ok(summary) => summary.format_message(),
            Err(err) => {
                warn!(error = %err, "Administrative bulk photo refresh failed");
                "Не вдалося завершити оновлення картинок. Перевірте журнал і повторіть спробу."
                    .to_string()
            }
        };
        if bg_config.is_admin(admin_user_id) {
            let _ = send_private_text_safe(&bg_ports, &bg_config, chat_id, &report).await;
        }
    });

    admin.borrow_mut().push_background_job(handle);
    true
}

/// Executes bulk PNG regeneration on `SendLane::Background` for a captured list of targets.
pub async fn regenerate_admin_photos_snapshot(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    state_handle: &StateHandle,
    admin_user_id: i64,
    targets: &[AdminPhotoTarget],
) -> BotResult<AdminPhotoRefreshSummary> {
    let mut summary = AdminPhotoRefreshSummary::default();

    for target in targets {
        if !config.is_admin(admin_user_id) {
            summary.stopped_by_auth = true;
            return Ok(summary);
        }

        let live_snapshot = state_handle.snapshot();
        if !is_admin_photo_current(
            &live_snapshot,
            state_handle,
            target,
            None,
            ports.renderer.as_ref(),
        ) {
            summary.skipped += target.days.len();
            continue;
        }

        let region_snapshot = read_admin_photo_schedule(ports, config, target).await;
        if !region_snapshot.success || region_snapshot.schedule_json.trim().is_empty() {
            summary.skipped += target.days.len();
            continue;
        }

        let Ok(schedule_doc) = serde_json::from_str::<Value>(&region_snapshot.schedule_json) else {
            summary.failed += target.days.len();
            continue;
        };

        for day in &target.days {
            if !config.is_admin(admin_user_id) {
                summary.stopped_by_auth = true;
                return Ok(summary);
            }
            let current_state = state_handle.snapshot();
            if !is_admin_photo_current(
                &current_state,
                state_handle,
                target,
                Some(day),
                ports.renderer.as_ref(),
            ) {
                summary.skipped += 1;
                continue;
            }
            if day.snapshot.day_epoch <= 0
                || is_no_outages_notice_content_hash(Some(&day.snapshot.content_hash))
            {
                summary.skipped += 1;
                continue;
            }

            match regenerate_single_photo_day(
                ports,
                config,
                state_handle,
                admin_user_id,
                DayRefreshInput {
                    target,
                    day,
                    snapshot: &region_snapshot,
                    schedule_doc: &schedule_doc,
                },
            )
            .await
            {
                Ok(DayRefreshOutcome::Updated) => summary.updated += 1,
                Ok(DayRefreshOutcome::Skipped) => summary.skipped += 1,
                Ok(DayRefreshOutcome::StoppedByAuth) => {
                    summary.stopped_by_auth = true;
                    return Ok(summary);
                }
                Ok(DayRefreshOutcome::Failed) | Err(_) => summary.failed += 1,
            }
        }

        tokio::task::yield_now().await;
    }

    Ok(summary)
}

enum DayRefreshOutcome {
    Updated,
    Skipped,
    Failed,
    StoppedByAuth,
}

struct DayRefreshInput<'a> {
    target: &'a AdminPhotoTarget,
    day: &'a AdminPhotoDay,
    snapshot: &'a DtekRegionSnapshot,
    schedule_doc: &'a Value,
}

async fn regenerate_single_photo_day(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    state_handle: &StateHandle,
    admin_user_id: i64,
    input: DayRefreshInput<'_>,
) -> BotResult<DayRefreshOutcome> {
    let DayRefreshInput {
        target,
        day,
        snapshot,
        schedule_doc,
    } = input;
    let row = &target.snapshot;
    let _publish_guard = state_handle
        .lock_subscription_publish(&row.subscription_id)
        .await;
    let tz = config.time_zone();
    let label = resolve_publish_day_label(day.snapshot.day_epoch, tz, Utc::now());
    let lookup = snapshot.address_results.get(&row.subscription_id);

    let has_manual_group = row
        .manual_group_key
        .as_deref()
        .is_some_and(|g| !g.trim().is_empty());

    // Do not publish a stale automatic group's picture if the supplier moved this address.
    if !row.is_all_groups_subscription && !has_manual_group {
        let valid_match = lookup.is_some_and(|res| {
            res.success
                && !res.requires_line_selection
                && res
                    .group_key
                    .as_deref()
                    .zip(row.group_key.as_deref())
                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        });
        if !valid_match {
            return Ok(DayRefreshOutcome::Skipped);
        }
    }

    let info =
        if row.notify_on_outage_info_changes && !has_manual_group && label != Some("На завтра")
        {
            normalize_outage_info_text(lookup.and_then(|l| l.outage_info.as_deref()))
                .or_else(|| row.last_outage_info_text.clone())
        } else {
            None
        };

    let group_key = row.group_key.as_deref().unwrap_or("");
    if !row.is_all_groups_subscription && group_key.trim().is_empty() {
        return Ok(DayRefreshOutcome::Skipped);
    }

    let public_address = crate::publication::public_address_label(row);
    let filtered = crate::publication::publish::regional_selection(row, schedule_doc);
    let (schedule_doc, regional_json) = filtered.as_ref().map_or(
        (schedule_doc, snapshot.schedule_json.as_str()),
        |(root, json)| (root, json.as_str()),
    );
    let caption = if row.is_all_groups_subscription {
        ScheduleCaptionBuilder::build_all_groups(
            schedule_doc,
            day.snapshot.day_epoch,
            label,
            &config.region_display_name(&row.region_id),
            tz,
            row.post_appearance_settings.as_ref(),
        )
    } else {
        ScheduleCaptionBuilder::build_for_publication(
            schedule_doc,
            group_key,
            day.snapshot.day_epoch,
            label,
            &public_address,
            row.group_label.as_deref(),
            info.as_deref(),
            tz,
            row.post_appearance_settings.as_ref(),
            row.is_group_only(),
        )
    };

    if !caption.has_schedule_data {
        return Ok(DayRefreshOutcome::Skipped);
    }

    let base_dir = config.resolved_data_dir();
    let png_bytes = if row.is_all_groups_subscription {
        ports
            .renderer
            .render_all_groups(
                regional_json,
                day.snapshot.day_epoch,
                Some(row),
                None,
                &config.bot,
                &base_dir,
            )
            .await?
    } else {
        ports
            .renderer
            .render_personal(
                &snapshot.schedule_json,
                group_key,
                day.snapshot.day_epoch,
                &crate::publication::flow::schedule_image_address(row, group_key),
                Some(row),
                None,
                &config.bot,
                &base_dir,
            )
            .await?
    };

    if !config.is_admin(admin_user_id) {
        return Ok(DayRefreshOutcome::StoppedByAuth);
    }
    let fresh_state = state_handle.snapshot();
    if !is_admin_photo_current(
        &fresh_state,
        state_handle,
        target,
        Some(day),
        ports.renderer.as_ref(),
    ) {
        return Ok(DayRefreshOutcome::Skipped);
    }

    let file_name = if row.is_all_groups_subscription {
        format!("all-groups-{}.png", day.snapshot.day_epoch)
    } else {
        build_png_file_name(group_key, day.snapshot.day_epoch)
    };

    let mut next = day.snapshot.clone();
    next.image_template_identity = ports.renderer.image_template_identity(row);
    let day_halves = ScheduleChangeBaseline::read_day_halves(
        schedule_doc,
        next.day_epoch,
        (!row.is_all_groups_subscription).then_some(group_key),
    );
    next.published_schedule_halves_json = ScheduleChangeBaseline::encode(&day_halves);

    let renderer = ports.renderer.as_ref();
    let still_current = || {
        config.is_admin(admin_user_id)
            && is_admin_photo_current(
                &state_handle.snapshot(),
                state_handle,
                target,
                Some(day),
                renderer,
            )
    };
    let mut needs_send = next.message_id <= 0;
    if !needs_send {
        let edited = ports
            .telegram
            .edit_publication_photo(
                &config.bot.bot_token,
                EditPhotoMediaRequest {
                    chat_id: row.channel_chat_id.clone(),
                    message_id: next.message_id,
                    png_bytes: png_bytes.clone(),
                    file_name: file_name.clone(),
                    caption: caption.caption.clone(),
                    lane: SendLane::Background,
                },
                &still_current,
            )
            .await?;
        if !still_current() {
            return Ok(DayRefreshOutcome::Skipped);
        }
        if !edited.success && !is_message_not_modified(&edited) {
            let err_lower = edited
                .error_text
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase();
            needs_send = err_lower.contains("message to edit not found")
                || err_lower.contains("message can't be edited");
            if !needs_send {
                return Ok(DayRefreshOutcome::Failed);
            }
        }
    }

    if needs_send {
        if !config.is_admin(admin_user_id) {
            return Ok(DayRefreshOutcome::StoppedByAuth);
        }
        let fresh_before_send = state_handle.snapshot();
        if !is_admin_photo_current(
            &fresh_before_send,
            state_handle,
            target,
            Some(day),
            ports.renderer.as_ref(),
        ) {
            return Ok(DayRefreshOutcome::Skipped);
        }

        let sent = ports
            .telegram
            .send_publication_photo(
                &config.bot.bot_token,
                SendPhotoRequest {
                    chat_id: row.channel_chat_id.clone(),
                    png_bytes,
                    file_name,
                    caption: caption.caption.clone(),
                    lane: SendLane::Background,
                    message_thread_id: row.message_thread_id,
                    disable_notification: state_handle
                        .is_quiet_chat(&row.channel_chat_id, Utc::now()),
                    reply_to_message_id: None,
                },
                &still_current,
            )
            .await?;

        let Some(mid) = sent.message_id.filter(|&id| sent.success && id > 0) else {
            return Ok(DayRefreshOutcome::Failed);
        };
        next.message_id = mid;
    }

    next.published_group_key = row.group_key.clone().unwrap_or_default();
    let refreshed_caption_hash = if row.is_all_groups_subscription {
        String::new()
    } else {
        crate::publication::compute_published_caption_hash(
            &caption,
            info.as_deref(),
            row.post_appearance_settings.as_ref(),
        )
    };
    next.caption_hash = if refreshed_caption_hash.is_empty() {
        String::new()
    } else {
        crate::publication::bind_caption_hash(next.message_id, &refreshed_caption_hash)
    };
    next.caption_frame = if refreshed_caption_hash.is_empty() {
        String::new()
    } else {
        crate::publication::CAPTION_FRAME_DAY_LABEL.to_string()
    };
    next.updated_at_utc = Utc::now();
    PublishDeduplicationHelper::clear_pending_send(&mut next);

    let final_state = state_handle.snapshot();
    if !is_admin_photo_current(
        &final_state,
        state_handle,
        target,
        Some(day),
        ports.renderer.as_ref(),
    ) {
        return Ok(DayRefreshOutcome::Skipped);
    }

    let _ = ports
        .state_store
        .save_publication_day(
            &config.state_db_path(),
            &row.subscription_id,
            &day.key,
            &next,
        )
        .await;

    let _ = state_handle.record_day_message_update(&row.subscription_id, &day.key, next);

    Ok(DayRefreshOutcome::Updated)
}

async fn read_admin_photo_schedule(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    target: &AdminPhotoTarget,
) -> DtekRegionSnapshot {
    let row = &target.snapshot;
    let affiliation = config
        .bot
        .region_affiliations
        .get(&row.region_id)
        .map(String::as_str);
    let needs_address_lookup = !row.is_all_groups_subscription
        && row
            .manual_group_key
            .as_deref()
            .is_none_or(|g| g.trim().is_empty())
        && !row.house.trim().is_empty();

    if target.use_api {
        let Some(api) = &ports.data_api else {
            return DtekRegionSnapshot::failed("Data API client is unavailable.");
        };
        let Some(source_id) = source_id_for_region(&row.region_id) else {
            return DtekRegionSnapshot::failed("Region is not supported by Data API.");
        };

        let region = match api.get_region(source_id).await {
            Ok(r) => r,
            Err(err) => return DtekRegionSnapshot::failed(format!("Data API error: {err}")),
        };

        let lookups = if needs_address_lookup {
            vec![DtekAddressLookupRequest {
                subscription_key: row.subscription_id.clone(),
                city: data_api_settlement(&row.region_id, &row.city).to_string(),
                street: row.street.clone(),
                house: row.house.clone(),
            }]
        } else {
            Vec::new()
        };

        let mut by_legacy_key = HashMap::new();
        if target.personal || needs_address_lookup {
            let current_bot_id =
                crate::data_api::resolve_data_api_bot_id(None, &config.bot.bot_token);
            let resolved_binding = if let Some(b) = target.binding.clone() {
                (b.bot_id == current_bot_id).then_some(b)
            } else {
                ports
                    .data_api_store
                    .get_bindings(&config.state_db_path(), current_bot_id)
                    .await
                    .ok()
                    .and_then(|mut map| {
                        map.remove(&row.subscription_id).or_else(|| {
                            map.into_iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case(&row.subscription_id))
                                .map(|(_, v)| v)
                        })
                    })
            };

            if let Some(binding) = resolved_binding {
                if binding.telegram_user_id == row.owner_user_id && binding.user_subscription_id > 0
                {
                    match api
                        .get_subscription(row.owner_user_id, binding.user_subscription_id)
                        .await
                    {
                        Ok(addr) => {
                            if !addr.enabled
                                || !addr.monitoring_active
                                || !crate::data_api::data_api_address_matches(row, &addr)
                            {
                                return DtekRegionSnapshot::failed("Address is inactive.");
                            }
                            by_legacy_key.insert(row.subscription_id.clone(), addr);
                        }
                        Err(crate::error::BotLogicError::DataApi {
                            status_code: Some(404),
                            ..
                        }) => {}
                        Err(err) => {
                            return DtekRegionSnapshot::failed(format!("Data API error: {err}"));
                        }
                    }
                }
            }
        }

        let mut preferred_groups = HashMap::new();
        preferred_groups.insert(
            row.subscription_id.clone(),
            row.last_confirmed_group_key
                .clone()
                .or_else(|| row.group_key.clone()),
        );
        let mut preferred_line_ids = HashMap::new();
        preferred_line_ids.insert(
            row.subscription_id.clone(),
            (!row.selected_line_id.trim().is_empty()).then(|| row.selected_line_id.clone()),
        );
        let mut previous_line_counts = HashMap::new();
        previous_line_counts.insert(row.subscription_id.clone(), row.last_confirmed_line_count);
        let mut line_confirmations = HashMap::new();
        line_confirmations.insert(
            row.subscription_id.clone(),
            row.line_selection_needs_confirmation,
        );

        return crate::data_api::to_legacy_region_snapshot(
            &row.region_id,
            &region,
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
            Utc::now(),
        );
    }

    let Some(source_url) = config
        .bot
        .region_sources
        .get(&row.region_id)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return DtekRegionSnapshot::failed("Source is unavailable.");
    };

    let lookups = if needs_address_lookup {
        vec![DtekAddressLookupRequest {
            subscription_key: row.subscription_id.clone(),
            city: row.city.clone(),
            street: row.street.clone(),
            house: row.house.clone(),
        }]
    } else {
        Vec::new()
    };

    match ports
        .collector
        .fetch_region_snapshot(
            &row.region_id,
            source_url,
            affiliation,
            config.requires_city(&row.region_id),
            &lookups,
            &config.bot,
            &config.resolved_data_dir(),
        )
        .await
    {
        Ok(snap) => snap,
        Err(err) => DtekRegionSnapshot::failed(err.to_string()),
    }
}
