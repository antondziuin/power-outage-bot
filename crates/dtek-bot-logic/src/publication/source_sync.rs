//! Scheduled round-robin address sync batching (`AddressSyncScheduler`), missing-chat
//! reconciliation, region source-outage & recovery admin alerting (`SourceSync.cs`),
//! and batch sync orchestration (`sync_subscription_batch`, `run_scheduled_sync_tick`).

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

use dtek_core::comparers::ordinal_ignore_case_eq;
use dtek_core::config::TelegramChannelOutageBotOptions;
use dtek_core::models::{
    ChannelSubscriptionState, DtekAddressLookupDisposition, DtekAddressLookupRequest,
    DtekRegionSnapshot, ResolvedAddressScheduleEntry, SourceSyncAlertState, SourceSyncRegionState,
    TelegramApiResult,
};
use dtek_core::regions::source_id_for_region;

use crate::error::BotResult;
use crate::outage_text::{
    build_manual_group_label, build_outage_info_change_key, extract_outage_info_change_key,
    has_outage_info_changed, is_personal_tracking_inactive_error, is_source_sync_error,
    normalize_outage_info_text, OBSOLETE_GROUP_ERROR_PREFIX, SOURCE_SYNC_ERROR_PREFIX,
    STREET_SWAP_FAILURE_ERROR_PREFIX,
};
use crate::parsing::{
    build_manage_target_payload, resolve_history_notification_decision, sanitize_for_telegram_html,
};
use crate::ports::{BotPorts, BotRuntimeConfig, InlineButton, SendLane, SendTextRequest};
use crate::publication::flow::{
    append_daily_change_history_entry, build_outage_info_change_notification,
    build_relevant_schedule_for_group_log_json, build_schedule_change_notification,
    filter_meaningful_schedule_change_details, interactive_sync_target,
    is_data_api_personal_address, is_mykolaiv_schedule_source, is_rate_limited,
    normalize_error_text, prune_daily_change_history, publication_notice_label,
    publication_snapshot_fingerprint, read_schedule_version_stamp,
    resolve_preferred_schedule_message_id, resolve_target_day_epochs, truncate_text,
    ChangeHistoryInput, PublishResult, ScheduleChangeNotificationInput,
};
use crate::publication::publish::{
    append_resolved_schedule_audit, apply_blocked_user_transition, apply_caption_refreshes,
    deliver_missing_chat_owner_notice, handle_telegram_chat_failure, pause_inaccessible_target,
    publish_all_groups_today_and_tomorrow, publish_today_and_tomorrow, ChatCooldownTracker,
    PublishContext, PublishDayOptions,
};
use crate::state::{
    telegram_publication_pause_reason, StateCommand, StateHandle, SubscriptionSyncPatch,
    MISSING_TELEGRAM_CHAT_PAUSE_ERROR,
};

const TELEGRAM_TEXT_SAFE_MAX_LEN: usize = 3900;

/// One due scheduled sync batch produced by [`AddressSyncScheduler`].
#[derive(Debug, Clone)]
pub struct ScheduledAddressSyncBatch {
    pub key: String,
    pub subscriptions: Vec<ChannelSubscriptionState>,
    pub spacing: Duration,
}

/// Deterministic round-robin address batch scheduler (`AddressSyncScheduler.cs`).
#[derive(Debug, Default)]
pub struct AddressSyncScheduler {
    last_started_key: Option<String>,
    next_sync_utc: Option<DateTime<Utc>>,
}

impl AddressSyncScheduler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn next_sync_utc(&self) -> Option<DateTime<Utc>> {
        self.next_sync_utc
    }

    /// Returns the next due round-robin batch if `now_utc >= next_sync_utc`, or `None`.
    #[must_use]
    pub fn get_due_batch(
        &self,
        subscriptions: &[ChannelSubscriptionState],
        options: &TelegramChannelOutageBotOptions,
        now_utc: DateTime<Utc>,
    ) -> Option<ScheduledAddressSyncBatch> {
        if let Some(next_utc) = self.next_sync_utc {
            if now_utc < next_utc {
                return None;
            }
        }

        let mut grouped: BTreeMap<String, Vec<&ChannelSubscriptionState>> = BTreeMap::new();
        for sub in subscriptions.iter().filter(|s| s.enabled) {
            let key = build_batch_key(sub, options);
            grouped.entry(key).or_default().push(sub);
        }
        if grouped.is_empty() {
            return None;
        }

        let group_count = grouped.len();
        let selected_key = match &self.last_started_key {
            Some(last) => grouped
                .keys()
                .find(|k| k.as_str() > last.as_str())
                .or_else(|| grouped.keys().next())?
                .clone(),
            None => grouped.keys().next()?.clone(),
        };

        let subs = grouped
            .remove(&selected_key)
            .unwrap_or_default()
            .into_iter()
            .cloned()
            .collect();
        let interval_secs = f64::from(options.sync_interval_minutes.max(1)) * 60.0;
        let spacing_secs = (interval_secs / group_count as f64).max(1.0);
        let spacing = Duration::milliseconds((spacing_secs * 1000.0).round() as i64);

        Some(ScheduledAddressSyncBatch {
            key: selected_key,
            subscriptions: subs,
            spacing,
        })
    }

    /// Marks `batch` as started at `now_utc`, advancing `next_sync_utc`.
    pub fn mark_started(&mut self, batch: &ScheduledAddressSyncBatch, now_utc: DateTime<Utc>) {
        self.last_started_key = Some(batch.key.clone());
        self.next_sync_utc = Some(now_utc + batch.spacing);
    }

    /// Advances `next_sync_utc` when there are no enabled subscriptions to process.
    pub fn defer_empty(
        &mut self,
        options: &TelegramChannelOutageBotOptions,
        now_utc: DateTime<Utc>,
    ) {
        self.next_sync_utc =
            Some(now_utc + Duration::minutes(i64::from(options.sync_interval_minutes.max(1))));
    }
}

fn build_batch_key(
    sub: &ChannelSubscriptionState,
    options: &TelegramChannelOutageBotOptions,
) -> String {
    let region = normalize_lookup_part(&sub.region_id);
    if sub.is_all_groups_subscription
        || sub
            .manual_group_key
            .as_deref()
            .is_some_and(|m| !m.trim().is_empty())
    {
        return format!("{region}\x1fgroups");
    }

    let requires_city = !options
        .regions_without_city
        .iter()
        .any(|r| ordinal_ignore_case_eq(r.trim(), sub.region_id.trim()));
    let city = if requires_city {
        normalize_lookup_part(&sub.city)
    } else {
        String::new()
    };

    let per_house = options
        .region_sources
        .get(sub.region_id.trim())
        .is_some_and(|url| is_mykolaiv_schedule_source(Some(url)));
    let house = if per_house {
        normalize_lookup_part(&sub.house)
            .replace(' ', "")
            .replace('-', "/")
    } else {
        String::new()
    };

    let street = normalize_lookup_part(&sub.street);
    format!("{region}\x1faddress\x1f{city}\x1f{street}\x1f{house}")
}

fn normalize_lookup_part(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase()
        .replace('\\', "/")
}

/// Confirmed publication record returned from a regular sync batch for regional watch coordination.
#[derive(Debug, Clone)]
pub struct ConfirmedRegularPublication {
    pub subscription_id: String,
    pub target: String,
    pub owner_revision: i64,
    pub group_key: String,
    pub use_api: bool,
    pub data_obtained_at_utc: DateTime<Utc>,
    pub source_updated_at: Option<DateTime<Utc>>,
}

/// Summary report returned from [`sync_subscription_batch`] / [`run_scheduled_sync_tick`].
#[derive(Debug, Clone, Default)]
pub struct SyncBatchReport {
    pub batch_ran: bool,
    pub completed: bool,
    pub processed: usize,
    pub failed: usize,
    pub data_api_rate_limited: bool,
    pub notified: usize,
    pub changed_groups: usize,
    pub changed_schedules: usize,
    pub changed_outage_infos: usize,
    pub confirmed: Vec<ConfirmedRegularPublication>,
}

/// Runs one scheduled sync tick: reconciles missing chats, picks the next due batch from
/// `scheduler`, syncs it, and flushes admin source-sync alerts (`Scheduling.cs:28-67`).
pub async fn run_scheduled_sync_tick(
    ports: &BotPorts,
    state: &StateHandle,
    config: &BotRuntimeConfig,
    cooldowns: &ChatCooldownTracker,
    scheduler: &mut AddressSyncScheduler,
    now_utc: DateTime<Utc>,
) -> BotResult<SyncBatchReport> {
    if !config.bot.enabled || config.bot.bot_token.trim().is_empty() {
        return Ok(SyncBatchReport::default());
    }

    let ctx = PublishContext::new(
        ports,
        state,
        config,
        cooldowns,
        SendLane::Background,
        now_utc,
    );
    reconcile_missing_subscription_chats(&ctx).await?;

    let enabled = state.enabled_subscriptions_snapshot();
    let Some(batch) = scheduler.get_due_batch(&enabled, &config.bot, now_utc) else {
        if enabled.is_empty() {
            flush_source_sync_alerts(&ctx).await?;
            scheduler.defer_empty(&config.bot, now_utc);
        }
        return Ok(SyncBatchReport::default());
    };

    scheduler.mark_started(&batch, now_utc);
    let mut report = sync_subscription_batch(
        &ctx,
        &batch.subscriptions,
        &enabled,
        false,
        config.data_api_configured(),
    )
    .await?;
    report.batch_ran = true;
    Ok(report)
}

/// Reconciles legacy saved missing-chat errors and delivers any pending missing-chat owner notices
/// (`MissingChats.cs:62-109`).
pub async fn reconcile_missing_subscription_chats(ctx: &PublishContext<'_>) -> BotResult<usize> {
    let snap = ctx.state.snapshot();
    let mut handled = 0;

    for sub in snap.subscriptions.values() {
        if sub.enabled {
            if let Some(reason) = saved_pause_reason(sub.last_sync_error.as_deref()) {
                pause_inaccessible_target(ctx, sub, reason).await?;
                handled += 1;
            }
            continue;
        }
        if matches!(
            sub.last_sync_error.as_deref(),
            Some(
                MISSING_TELEGRAM_CHAT_PAUSE_ERROR | crate::state::TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR
            )
        ) && sub.last_owner_notified_sync_error != sub.last_sync_error
        {
            deliver_missing_chat_owner_notice(ctx, sub).await?;
            handled += 1;
        }
    }

    Ok(handled)
}

/// Checks whether a legacy saved `last_sync_error` matches `"Telegram publish failed for day <epoch>. <missing chat>"`.
#[must_use]
pub fn is_saved_missing_telegram_chat_error(error: Option<&str>) -> bool {
    saved_pause_reason(error) == Some(MISSING_TELEGRAM_CHAT_PAUSE_ERROR)
}

fn saved_pause_reason(error: Option<&str>) -> Option<&'static str> {
    let rest = error?.strip_prefix("Telegram publish failed for day ")?;
    let (epoch, desc) = rest.split_once(". ")?;
    if epoch.parse::<i64>().is_ok_and(|e| e > 0) {
        telegram_publication_pause_reason(Some(400), Some(desc))
    } else {
        None
    }
}

/// Synchronizes a selected batch of subscriptions grouped by `(region_id, use_api)` (`HostedService.cs:5874-6665`).
pub async fn sync_subscription_batch(
    ctx: &PublishContext<'_>,
    subscriptions: &[ChannelSubscriptionState],
    all_enabled_subscriptions: &[ChannelSubscriptionState],
    publish_no_outages_today_notice: bool,
    prefer_data_api: bool,
) -> BotResult<SyncBatchReport> {
    let mut report = SyncBatchReport {
        batch_ran: true,
        completed: true,
        ..SyncBatchReport::default()
    };

    flush_source_sync_alerts(ctx).await?;

    let eligible: Vec<ChannelSubscriptionState> = subscriptions
        .iter()
        .filter(|s| s.enabled)
        .cloned()
        .collect();
    if eligible.is_empty() {
        return Ok(report);
    }

    let mut active_count_by_chat: HashMap<String, usize> = HashMap::new();
    for s in all_enabled_subscriptions.iter().filter(|s| s.enabled) {
        *active_count_by_chat
            .entry(s.channel_chat_id.to_ascii_lowercase())
            .or_insert(0) += 1;
    }

    let tz = ctx.config.time_zone();
    let base_data_dir = ctx.config.resolved_data_dir();
    let routing = ctx.state.data_api_routing(ctx.config);

    // Group by (region_id, use_api), isolating Data API personal addresses into single-row batches.
    let batches: Vec<crate::data_api::DataApiScheduleBatch> =
        if prefer_data_api && ctx.config.data_api_configured() && ctx.ports.data_api.is_some() {
            crate::data_api::group_data_api_schedule_batches(
                ctx.config,
                &routing,
                &eligible,
                ctx.now_utc,
            )
        } else {
            let mut legacy_grouped: BTreeMap<String, Vec<ChannelSubscriptionState>> =
                BTreeMap::new();
            for sub in eligible {
                legacy_grouped
                    .entry(sub.region_id.clone())
                    .or_default()
                    .push(sub);
            }
            legacy_grouped
                .into_iter()
                .map(
                    |(region_id, subscriptions)| crate::data_api::DataApiScheduleBatch {
                        region_id,
                        use_api: false,
                        subscriptions,
                    },
                )
                .collect()
        };

    let mut admin_street_swap_alerts: HashSet<String> = HashSet::new();

    for batch in batches {
        let crate::data_api::DataApiScheduleBatch {
            region_id,
            use_api,
            subscriptions: mut region_group,
        } = batch;
        let reset_observations = |subs: &[ChannelSubscriptionState]| {
            for sub in subs {
                ctx.state.obsolete_groups.reset(&sub.subscription_id);
            }
        };
        let Some(source_url) = ctx
            .config
            .bot
            .region_sources
            .get(&region_id)
            .filter(|u| !u.trim().is_empty())
            .cloned()
        else {
            reset_observations(&region_group);
            let err = format!(
                "Region '{region_id}' is missing in TelegramChannelOutageBot:RegionSources."
            );
            for sub in &mut region_group {
                report.failed += 1;
                set_subscription_source_error(ctx, &region_id, sub, &err);
            }
            continue;
        };

        let include_city = ctx.config.requires_city(&region_id);
        let region_affiliation = ctx
            .config
            .bot
            .region_affiliations
            .get(&region_id)
            .map(String::as_str);

        let mut requested_targets: HashMap<String, String> = HashMap::new();
        let mut requested_revisions: HashMap<String, i64> = HashMap::new();
        let mut lookups = Vec::new();
        for sub in &region_group {
            requested_targets.insert(sub.subscription_id.clone(), interactive_sync_target(sub));
            requested_revisions.insert(
                sub.subscription_id.clone(),
                ctx.state.data_api_user_revision(sub.owner_user_id),
            );
            if sub.enabled
                && sub
                    .manual_group_key
                    .as_deref()
                    .is_none_or(|m| m.trim().is_empty())
                && !sub.is_all_groups_subscription
            {
                lookups.push(DtekAddressLookupRequest {
                    subscription_key: sub.subscription_id.clone(),
                    city: if use_api {
                        crate::fingerprints::data_api_settlement(&region_id, &sub.city).to_string()
                    } else {
                        sub.city.clone()
                    },
                    street: sub.street.clone(),
                    house: sub.house.clone(),
                });
            }
        }

        let snapshot = fetch_routed_region_snapshot(
            ctx,
            &RoutedRegionFetchRequest {
                region_id: &region_id,
                source_url: &source_url,
                affiliation: region_affiliation,
                include_city,
                lookups: &lookups,
                region_group: &region_group,
                base_data_dir: &base_data_dir,
                routing: &routing,
                use_api,
            },
        )
        .await;

        let region_data_obtained_utc = ctx.now_utc;

        // Drop subscriptions whose target or revision changed while fetching.
        region_group.retain(|sub| {
            let Some(target) = requested_targets.get(&sub.subscription_id) else {
                return false;
            };
            let Some(&rev) = requested_revisions.get(&sub.subscription_id) else {
                return false;
            };
            ctx.is_requested_publication_current(&sub.subscription_id, target, rev)
        });
        if region_group.is_empty() {
            continue;
        }

        if !snapshot.success {
            reset_observations(&region_group);
            let err = snapshot
                .error
                .unwrap_or_else(|| format!("Failed to fetch region '{region_id}'."));
            if is_data_api_rate_limited_snapshot_error(&err) {
                tracing::warn!(
                    region_id = %region_id,
                    subscriptions = region_group.len(),
                    "Skipping source-unavailable alert for Data API rate_limited error; will retry."
                );
                report.failed += region_group.len();
                report.completed = false;
                report.data_api_rate_limited = true;
                continue;
            }
            for sub in &mut region_group {
                report.failed += 1;
                set_subscription_source_error(ctx, &region_id, sub, &err);
            }
            continue;
        }

        let Ok(schedule_root) = serde_json::from_str::<Value>(&snapshot.schedule_json) else {
            reset_observations(&region_group);
            let err = format!("Failed to parse schedule JSON for region '{region_id}'.");
            for sub in &mut region_group {
                report.failed += 1;
                set_subscription_source_error(ctx, &region_id, sub, &err);
            }
            continue;
        };

        let region_source_updated_at =
            read_schedule_version_stamp(&schedule_root, Some(&source_url), tz, ctx.now_utc);
        let day_epochs = resolve_target_day_epochs(&schedule_root, tz, ctx.now_utc);
        if day_epochs.is_empty() {
            reset_observations(&region_group);
            if use_api {
                let note = "Графік на сьогодні або завтра відсутній у джерелі (fact.data порожній або містить лише інші дати).";
                record_region_no_schedule_info(ctx, &region_id, note, &mut region_group);
                continue;
            }
            let err = format!("Region '{region_id}' does not contain day epochs in fact.data.");
            for sub in &mut region_group {
                report.failed += 1;
                set_subscription_source_error(ctx, &region_id, sub, &err);
            }
            continue;
        }

        clear_region_no_schedule_info(ctx, &region_id);
        if ctx.config.bot.status_dashboard_enabled
            && schedule_root
                .get("fact")
                .is_some_and(|f| crate::status::has_groups(f, ctx.now_utc))
        {
            crate::status::recover_region(ctx.state, &region_id, ctx.now_utc);
        }

        let mut manual_relevant_json_by_group: HashMap<String, String> = HashMap::new();
        let batch_started = std::time::Instant::now();

        'recipient: for sub in &mut region_group {
            let _publish_guard = ctx
                .state
                .lock_subscription_publish(&sub.subscription_id)
                .await;

            let expected_target = requested_targets
                .get(&sub.subscription_id)
                .cloned()
                .unwrap_or_else(|| interactive_sync_target(sub));
            let expected_rev = requested_revisions
                .get(&sub.subscription_id)
                .copied()
                .unwrap_or(0);
            if !ctx.is_requested_publication_current(
                &sub.subscription_id,
                &expected_target,
                expected_rev,
            ) {
                continue;
            }
            if let Some(fresh) = ctx
                .state
                .latest_subscription_for_publish(&sub.subscription_id)
            {
                if !fresh.enabled {
                    continue;
                }
                *sub = fresh;
            }

            let sub_now_utc = ctx.now_utc
                + Duration::from_std(batch_started.elapsed()).unwrap_or_else(|_| Duration::zero());
            let sub_ctx = ctx.with_now_utc(sub_now_utc);
            let ctx = &sub_ctx;

            if prune_daily_change_history(sub, tz, ctx.now_utc) {
                let _ = ctx.state.post(StateCommand::PruneChangeHistory {
                    subscription_id: sub.subscription_id.clone(),
                    tz,
                    now_utc: ctx.now_utc,
                });
            }

            if sub.is_all_groups_subscription {
                let pub_res = publish_all_groups_today_and_tomorrow(
                    ctx,
                    sub,
                    &snapshot.schedule_json,
                    &schedule_root,
                    &day_epochs,
                    tz,
                )
                .await?;
                if pub_res.is_superseded
                    || !ctx.is_requested_publication_current(
                        &sub.subscription_id,
                        &expected_target,
                        expected_rev,
                    )
                {
                    continue;
                }
                if !pub_res.success {
                    report.failed += 1;
                    set_publish_error(ctx, &region_id, sub, &pub_res, false).await?;
                    continue;
                }
                if pub_res.has_pending_publish {
                    report.completed = false;
                    let prev_err = sub.last_sync_error.clone();
                    record_subscription_source_recovery(ctx, &region_id, sub, prev_err.as_deref());
                } else {
                    let recovery_msg = format!(
                        "✅ Синхронізацію відновлено для {} ({}).",
                        sanitize_for_telegram_html(&sub.address_label),
                        sanitize_for_telegram_html(&sub.channel_display_name)
                    );
                    clear_subscription_sync_error(ctx, &region_id, sub, &recovery_msg).await?;
                }
                report.confirmed.push(ConfirmedRegularPublication {
                    subscription_id: sub.subscription_id.clone(),
                    target: expected_target,
                    owner_revision: expected_rev,
                    group_key: String::new(),
                    use_api,
                    data_obtained_at_utc: region_data_obtained_utc,
                    source_updated_at: region_source_updated_at,
                });
                report.processed += 1;
                continue;
            }

            let lookup = snapshot.address_results.get(&sub.subscription_id);
            if ctx.config.bot.status_dashboard_enabled
                && use_api
                && is_data_api_personal_address(sub)
            {
                ctx.state.dashboard.observe(sub, lookup, ctx.now_utc);
            }
            let reference_schedule = use_api
                && lookup.is_some_and(|l| {
                    l.success && l.disposition == DtekAddressLookupDisposition::ReferenceOnly
                });

            let mut manual_group_key = sub
                .manual_group_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            if let Some(manual) = manual_group_key.clone().filter(|manual| {
                is_group_obsolete_in_fact_and_preset(
                    schedule_root.get("fact").unwrap_or(&Value::Null),
                    schedule_root.get("preset"),
                    manual,
                    dtek_core::time::local_day_epoch(
                        ctx.now_utc.with_timezone(&tz).date_naive(),
                        tz,
                    ),
                )
            }) {
                // One timestamp per fetch, even if processing the batch takes minutes.
                // This group has no publishable rows on any day; leave existing posts intact.
                if !ctx.state.obsolete_groups.confirm(
                    &sub.subscription_id,
                    &expected_target,
                    region_data_obtained_utc,
                ) {
                    report.processed += 1;
                    continue;
                }
                if !sub.street.trim().is_empty() || !sub.house.trim().is_empty() {
                    auto_migrate_obsolete_address_manual_group(ctx, &region_id, sub, &manual)
                        .await?;
                    manual_group_key = None;
                    if lookup.is_none() {
                        // Next sync will resolve the address without the manual override.
                        report.processed += 1;
                        continue;
                    }
                } else {
                    notify_obsolete_group_only_subscription(ctx, &region_id, sub, &manual).await?;
                    report.processed += 1;
                    continue;
                }
            } else {
                ctx.state.obsolete_groups.reset(&sub.subscription_id);
            }

            let problem = lookup
                .filter(|_| reference_schedule && manual_group_key.is_none())
                .and_then(|l| {
                    use super::reference_delay::Reason;
                    let group = l.group_key.as_deref()?;
                    let queued = l.data_status.as_ref().is_some_and(|s| {
                        s.check_deferred.unwrap_or(s.reason_code.as_deref() == Some("provider_queue"))
                    });
                    let reason = if l.group_not_reported {
                        Reason::MissingGroup
                    } else if queued
                        && !sub.line_selection_needs_confirmation
                        && !l.requires_line_selection
                        && sub.last_confirmed_group_key.as_deref().is_some_and(|saved| {
                            !saved.is_empty() && ordinal_ignore_case_eq(saved, group)
                        })
                    {
                        Reason::Queued
                    } else {
                        Reason::Unavailable
                    };
                    Some((group, reason))
                });
            let reference_reason = ctx.state.reference_delays.observe(
                &sub.subscription_id,
                &expected_target,
                problem,
                ctx.now_utc,
            );

            if use_api
                && manual_group_key.is_none()
                && is_data_api_personal_address(sub)
                && lookup.is_none_or(|l| !l.success)
            {
                if lookup.is_some_and(|l| l.is_deferred()) {
                    continue;
                }
                let err = lookup
                    .and_then(|l| l.error.as_deref())
                    .unwrap_or("Джерело ще не підтвердило графік цієї адреси.");
                if is_personal_tracking_inactive_error(Some(err)) {
                    // Per-subscription cabinet pause/removal must NOT mark the whole region unavailable.
                    let prev = sub.last_sync_error.clone();
                    record_subscription_source_recovery(ctx, &region_id, sub, prev.as_deref());
                    let normalized = normalize_error_text(err);
                    if sub.last_sync_error.as_deref() != Some(normalized.as_str()) {
                        sub.last_sync_error = Some(normalized.clone());
                        sub.updated_at_utc = ctx.now_utc;
                        let _ = ctx.state.post(StateCommand::SetSyncError {
                            subscription_id: sub.subscription_id.clone(),
                            last_sync_error: Some(normalized),
                            last_owner_notified_sync_error: sub
                                .last_owner_notified_sync_error
                                .clone(),
                            clear_owner_notified: false,
                        });
                    }
                    continue;
                }
                report.failed += 1;
                if !ctx.config.bot.status_dashboard_enabled {
                    set_subscription_source_error(ctx, &region_id, sub, err);
                }
                continue;
            }

            let previous_group_key = sub.group_key.clone();
            let previous_outage_info =
                normalize_outage_info_text(sub.last_outage_info_text.as_deref());
            let previous_outage_change_key = sub
                .last_outage_info_change_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| extract_outage_info_change_key(previous_outage_info.as_deref()));

            let effective_group_key = if let Some(ref manual) = manual_group_key {
                Some(manual.clone())
            } else if let Some(gk) = lookup
                .filter(|l| l.success)
                .and_then(|l| l.group_key.as_deref())
                .filter(|g| !g.trim().is_empty())
            {
                Some(gk.to_string())
            } else if use_api {
                None
            } else {
                previous_group_key.clone()
            };

            let Some(effective_group_key) = effective_group_key else {
                let err = lookup
                    .and_then(|l| l.error.as_deref())
                    .unwrap_or("Unable to determine outage group for address.");
                notify_admins_about_street_swap_failure(
                    ctx,
                    &region_id,
                    sub,
                    err,
                    &mut admin_street_swap_alerts,
                )
                .await?;
                report.failed += 1;
                set_subscription_error(ctx, sub, err, false).await?;
                continue;
            };

            let group_changed = previous_group_key.as_deref().is_some_and(|prev| {
                !prev.trim().is_empty() && !ordinal_ignore_case_eq(prev, &effective_group_key)
            });

            let resolved_outage_info = if manual_group_key.is_some() || reference_schedule {
                None
            } else if lookup.is_some_and(|l| l.success) {
                normalize_outage_info_text(lookup.and_then(|l| l.outage_info.as_deref()))
            } else {
                previous_outage_info.clone()
            };
            let resolved_outage_change_key = if manual_group_key.is_some() || reference_schedule {
                None
            } else if lookup.is_some_and(|l| l.success) {
                build_outage_info_change_key(
                    lookup.and_then(|l| l.outage_sub_type.as_deref()),
                    lookup.and_then(|l| l.outage_end_date.as_deref()),
                )
            } else {
                previous_outage_change_key.clone()
            };
            let outage_info_changed = !reference_schedule
                && manual_group_key.is_none()
                && has_outage_info_changed(
                    previous_outage_change_key.as_deref(),
                    resolved_outage_change_key.as_deref(),
                    previous_outage_info.as_deref(),
                    resolved_outage_info.as_deref(),
                );

            let pre_patch_fp = publication_snapshot_fingerprint(sub);
            let new_group_key = Some(effective_group_key.clone());
            let mut new_last_confirmed_group_key = sub.last_confirmed_group_key.clone();
            let mut new_last_confirmed_line_count = sub.last_confirmed_line_count;
            let mut new_line_selection_needs_confirmation = sub.line_selection_needs_confirmation;
            let mut new_selected_line_id = sub.selected_line_id.clone();
            if use_api && manual_group_key.is_none() {
                if let Some(l) = lookup
                    .filter(|l| l.success && l.disposition == DtekAddressLookupDisposition::Normal)
                {
                    new_last_confirmed_group_key = l.group_key.clone();
                    new_last_confirmed_line_count = l.line_count;
                    new_line_selection_needs_confirmation = false;
                    if let Some(lid) = l.line_id.as_deref().filter(|s| !s.trim().is_empty()) {
                        new_selected_line_id = lid.to_string();
                    }
                }
            }
            let new_group_label = Some(if let Some(ref manual) = manual_group_key {
                build_manual_group_label(manual)
            } else {
                lookup
                    .and_then(|l| l.group_label.clone())
                    .or_else(|| sub.group_label.clone())
                    .unwrap_or_else(|| effective_group_key.clone())
            });
            let metadata_changed = sub.group_key != new_group_key
                || sub.group_label != new_group_label
                || sub.last_confirmed_group_key != new_last_confirmed_group_key
                || sub.last_confirmed_line_count != new_last_confirmed_line_count
                || sub.line_selection_needs_confirmation != new_line_selection_needs_confirmation
                || sub.selected_line_id != new_selected_line_id
                || sub.last_outage_info_text != resolved_outage_info
                || sub.last_outage_info_change_key != resolved_outage_change_key;
            if metadata_changed {
                sub.group_key = new_group_key;
                sub.last_confirmed_group_key = new_last_confirmed_group_key;
                sub.last_confirmed_line_count = new_last_confirmed_line_count;
                sub.line_selection_needs_confirmation = new_line_selection_needs_confirmation;
                sub.selected_line_id = new_selected_line_id;
                sub.group_label = new_group_label;
                sub.last_outage_info_text = resolved_outage_info.clone();
                sub.last_outage_info_change_key = resolved_outage_change_key.clone();
                sub.updated_at_utc = ctx.now_utc;

                // Persist updated group/line/outage metadata without overwriting concurrent user settings
                let _ = ctx
                    .state
                    .record_subscription_sync_patch(SubscriptionSyncPatch {
                        subscription_id: sub.subscription_id.clone(),
                        expected_target: expected_target.clone(),
                        expected_owner_revision: expected_rev,
                        group_key: sub.group_key.clone(),
                        group_label: sub.group_label.clone(),
                        last_confirmed_group_key: sub.last_confirmed_group_key.clone(),
                        last_confirmed_line_count: sub.last_confirmed_line_count,
                        line_selection_needs_confirmation: sub.line_selection_needs_confirmation,
                        selected_line_id: sub.selected_line_id.clone(),
                        last_outage_info_text: sub.last_outage_info_text.clone(),
                        last_outage_info_change_key: sub.last_outage_info_change_key.clone(),
                        updated_at_utc: ctx.now_utc,
                    });
            }

            // Manual-group resolved schedule audit entry
            if manual_group_key.is_some() {
                let norm_gk = effective_group_key.trim().to_string();
                let rel_json = manual_relevant_json_by_group
                    .entry(norm_gk.clone())
                    .or_insert_with(|| {
                        build_relevant_schedule_for_group_log_json(
                            &snapshot.schedule_json,
                            &norm_gk,
                        )
                        .unwrap_or_default()
                    })
                    .clone();
                if !rel_json.is_empty() {
                    let entry = ResolvedAddressScheduleEntry {
                        entry_id: 0,
                        captured_at_utc: ctx.now_utc,
                        region_id: region_id.clone(),
                        subscription_key: sub.subscription_id.clone(),
                        city: sub.city.clone(),
                        street: sub.street.clone(),
                        house: sub.house.clone(),
                        resolved_house_key: None,
                        group_key: norm_gk,
                        schedule_json: rel_json,
                        address_lookup_json: None,
                        outage_info: None,
                        outage_sub_type: None,
                        outage_start_date: None,
                        outage_end_date: None,
                        outage_update_timestamp: None,
                    };
                    let _ = append_resolved_schedule_audit(ctx, &entry).await;
                }
            }

            let publish_ctx = ctx.with_pre_patch_fingerprint(Some(&pre_patch_fp));
            // Do not mutate the region shared by other addresses in this batch.
            let qualified = reference_reason.map(|reason| {
                let mut root = schedule_root.clone();
                root["referenceOnly"] = Value::Bool(true);
                root["referenceReason"] = Value::from(reason);
                root
            });
            let pub_res = publish_today_and_tomorrow(
                &publish_ctx,
                sub,
                &snapshot.schedule_json,
                qualified.as_ref().unwrap_or(&schedule_root),
                &day_epochs,
                tz,
                PublishDayOptions {
                    group_changed,
                    previous_group_key: previous_group_key.as_deref(),
                    current_group_key: Some(&effective_group_key),
                    publish_no_outages_today_notice,
                    fresh_outage_info: lookup
                        .filter(|l| l.success)
                        .and(resolved_outage_info.as_deref()),
                },
            )
            .await?;

            if pub_res.is_superseded {
                continue;
            }
            if pub_res.has_pending_publish {
                report.completed = false;
            }
            if !pub_res.success {
                report.failed += 1;
                let suppress_recovery = lookup.is_some_and(|l| {
                    matches!(
                        l.disposition,
                        DtekAddressLookupDisposition::Retained
                            | DtekAddressLookupDisposition::ReferenceOnly
                    )
                }) && manual_group_key.is_none();
                set_publish_error(ctx, &region_id, sub, &pub_res, suppress_recovery).await?;
                continue;
            }

            let meaningful_details = filter_meaningful_schedule_change_details(
                &pub_res.schedule_change_details,
                ctx.now_utc,
                tz,
            );
            let schedule_changed_for_notifs = !meaningful_details.is_empty();
            if group_changed {
                report.changed_groups += 1;
            }
            if schedule_changed_for_notifs {
                report.changed_schedules += 1;
            }
            if outage_info_changed {
                report.changed_outage_infos += 1;
            }

            let decision = resolve_history_notification_decision(
                group_changed,
                schedule_changed_for_notifs,
                outage_info_changed,
                sub.notify_on_schedule_changes,
                sub.notify_on_outage_info_changes,
            );
            let notify_legacy_outage_info =
                decision.notify_outage_info && !is_data_api_personal_address(sub);

            if decision.should_append_history {
                append_daily_change_history_entry(
                    sub,
                    &ChangeHistoryInput {
                        group_changed: decision.group_changed_for_history,
                        schedule_changed: decision.schedule_changed_for_history,
                        outage_info_changed: decision.outage_info_changed_for_history,
                        previous_group_key: previous_group_key.as_deref(),
                        current_group_key: Some(&effective_group_key),
                        details: if decision.schedule_changed_for_history {
                            &meaningful_details
                        } else {
                            &[]
                        },
                        previous_outage_info: if decision.notify_outage_info {
                            previous_outage_info.as_deref()
                        } else {
                            None
                        },
                        current_outage_info: if decision.notify_outage_info {
                            resolved_outage_info.as_deref()
                        } else {
                            None
                        },
                    },
                    tz,
                    ctx.now_utc,
                );
                if let Some(entry) = sub.change_history.last().cloned() {
                    let _ = ctx.state.post(StateCommand::AppendChangeHistoryEntry {
                        subscription_id: sub.subscription_id.clone(),
                        expected_target: interactive_sync_target(sub),
                        entry,
                        tz,
                        now_utc: ctx.now_utc,
                    });
                }
            }

            let mut notified = decision.notify_schedule && pub_res.main_message_published;
            if notified {
                report.notified += 1;
            }
            let mut notices = Vec::new();

            let include_address = active_count_by_chat
                .get(&sub.channel_chat_id.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1;

            if decision.notify_schedule && !pub_res.main_message_published {
                let reply_to = pub_res
                    .notification_reply_message_id
                    .or_else(|| resolve_preferred_schedule_message_id(sub, &day_epochs));
                let notice_label = publication_notice_label(
                    sub,
                    Some(&effective_group_key),
                    all_enabled_subscriptions,
                );
                let msg = build_schedule_change_notification(&ScheduleChangeNotificationInput {
                    address_label: &notice_label,
                    include_address,
                    previous_group_key: previous_group_key.as_deref(),
                    current_group_key: Some(&effective_group_key),
                    group_changed: false,
                    schedule_changed: schedule_changed_for_notifs,
                    details: &meaningful_details,
                    now_utc: ctx.now_utc,
                    tz,
                });
                notices.push((msg, reply_to));
            }

            if notify_legacy_outage_info {
                let reply_to = pub_res
                    .notification_reply_message_id
                    .or_else(|| resolve_preferred_schedule_message_id(sub, &day_epochs));
                let msg = build_outage_info_change_notification(
                    &super::public_address_label(sub),
                    include_address,
                    previous_outage_info.as_deref(),
                    resolved_outage_info.as_deref(),
                );
                notices.push((msg, reply_to));
            }

            for (msg, reply_to) in notices {
                match notify_subscription_chat(&publish_ctx, sub, expected_rev, msg, reply_to).await
                {
                    Ok(NoticeResult::Sent) => {
                        if !notified {
                            report.notified += 1;
                            notified = true;
                        }
                    }
                    Ok(NoticeResult::Superseded) => continue 'recipient,
                    Ok(NoticeResult::Failed) => {
                        report.failed += 1;
                        continue 'recipient;
                    }
                    Err(err) if err.is_cancelled() => return Err(err),
                    Err(err) => {
                        tracing::warn!(error_type = err.kind_name(), "Subscription notice failed");
                        report.failed += 1;
                        continue 'recipient;
                    }
                }
            }

            if !pub_res.caption_refreshes.is_empty() {
                let post_patch_target = interactive_sync_target(sub);
                let active_target = if publish_ctx.is_requested_publication_current(
                    &sub.subscription_id,
                    &post_patch_target,
                    expected_rev,
                ) {
                    post_patch_target.as_str()
                } else {
                    expected_target.as_str()
                };
                let _ = apply_caption_refreshes(
                    &publish_ctx,
                    sub,
                    &pub_res.caption_refreshes,
                    active_target,
                    expected_rev,
                )
                .await?;
            }

            let is_retained_or_ref = lookup.is_some_and(|l| {
                matches!(
                    l.disposition,
                    DtekAddressLookupDisposition::Retained
                        | DtekAddressLookupDisposition::ReferenceOnly
                )
            }) && manual_group_key.is_none();

            if is_retained_or_ref {
                let prev_err = sub.last_sync_error.clone();
                record_subscription_source_recovery(ctx, &region_id, sub, prev_err.as_deref());
                if is_source_sync_error(prev_err.as_deref()) {
                    sub.updated_at_utc = ctx.now_utc;
                    let _ = ctx.state.post(StateCommand::SetSyncError {
                        subscription_id: sub.subscription_id.clone(),
                        last_sync_error: sub.last_sync_error.clone(),
                        last_owner_notified_sync_error: sub.last_owner_notified_sync_error.clone(),
                        clear_owner_notified: false,
                    });
                }
                report.processed += 1;
                continue;
            }

            if pub_res.has_pending_publish {
                let prev_err = sub.last_sync_error.clone();
                record_subscription_source_recovery(ctx, &region_id, sub, prev_err.as_deref());
            } else {
                let recovery_msg = format!(
                    "✅ Синхронізацію відновлено для адреси {} ({}).",
                    sanitize_for_telegram_html(&sub.address_label),
                    sanitize_for_telegram_html(&sub.channel_display_name)
                );
                clear_subscription_sync_error(ctx, &region_id, sub, &recovery_msg).await?;
            }

            if manual_group_key.is_some() || lookup.is_some_and(|l| l.success) {
                report.confirmed.push(ConfirmedRegularPublication {
                    subscription_id: sub.subscription_id.clone(),
                    target: interactive_sync_target(sub),
                    owner_revision: expected_rev,
                    group_key: effective_group_key,
                    use_api,
                    data_obtained_at_utc: region_data_obtained_utc,
                    source_updated_at: region_source_updated_at,
                });
            }

            report.processed += 1;
        }
    }

    flush_source_sync_alerts(ctx).await?;
    report.completed = report.completed && report.failed == 0;
    Ok(report)
}

pub(super) fn is_data_api_rate_limited_error(err: &crate::error::BotLogicError) -> bool {
    matches!(
        err,
        crate::error::BotLogicError::DataApi {
            status_code: Some(429),
            ..
        }
    ) || matches!(
        err,
        crate::error::BotLogicError::DataApi { classification, .. }
            if classification == "rate_limited"
    )
}

fn is_data_api_rate_limited_snapshot_error(err: &str) -> bool {
    err.contains("(rate_limited)")
}

struct RoutedRegionFetchRequest<'a> {
    region_id: &'a str,
    source_url: &'a str,
    affiliation: Option<&'a str>,
    include_city: bool,
    lookups: &'a [DtekAddressLookupRequest],
    region_group: &'a [ChannelSubscriptionState],
    base_data_dir: &'a std::path::Path,
    routing: &'a crate::data_api::DataApiRoutingState,
    use_api: bool,
}

async fn fetch_routed_region_snapshot(
    ctx: &PublishContext<'_>,
    req: &RoutedRegionFetchRequest<'_>,
) -> DtekRegionSnapshot {
    let RoutedRegionFetchRequest {
        region_id,
        source_url,
        affiliation,
        include_city,
        lookups,
        region_group,
        base_data_dir,
        routing,
        use_api,
    } = *req;
    if use_api {
        if let (Some(api), Some(source_id)) = (&ctx.ports.data_api, source_id_for_region(region_id))
        {
            match api.get_region(source_id).await {
                Ok(region) => {
                    let mut by_legacy_key = HashMap::new();
                    let mut deferred = Vec::new();
                    let mut preferred_groups: HashMap<String, Option<String>> = HashMap::new();
                    let mut preferred_line_ids: HashMap<String, Option<String>> = HashMap::new();
                    let mut previous_line_counts: HashMap<String, i32> = HashMap::new();
                    let mut line_confirmations: HashMap<String, bool> = HashMap::new();
                    let db_path = ctx.config.state_db_path();
                    let bot_id = routing.bot_id;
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

                    for sub in region_group {
                        preferred_groups.insert(
                            sub.subscription_id.clone(),
                            sub.last_confirmed_group_key
                                .clone()
                                .or_else(|| sub.group_key.clone()),
                        );
                        preferred_line_ids.insert(
                            sub.subscription_id.clone(),
                            (!sub.selected_line_id.trim().is_empty())
                                .then(|| sub.selected_line_id.clone()),
                        );
                        previous_line_counts
                            .insert(sub.subscription_id.clone(), sub.last_confirmed_line_count);
                        line_confirmations.insert(
                            sub.subscription_id.clone(),
                            sub.line_selection_needs_confirmation,
                        );

                        let binding_opt = bindings.get(&sub.subscription_id).or_else(|| {
                            bindings
                                .iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case(&sub.subscription_id))
                                .map(|(_, v)| v)
                        });
                        if let Some(binding) = binding_opt {
                            if binding.bot_id == bot_id
                                && binding.telegram_user_id == sub.owner_user_id
                                && binding.user_subscription_id > 0
                            {
                                match api
                                    .get_subscription(
                                        sub.owner_user_id,
                                        binding.user_subscription_id,
                                    )
                                    .await
                                {
                                    Ok(addr) => {
                                        if binding
                                            .address_id
                                            .as_deref()
                                            .is_none_or(|a| a.trim().is_empty())
                                        {
                                            if let Some(addr_id) = addr
                                                .address_id
                                                .as_deref()
                                                .map(str::trim)
                                                .filter(|a| !a.is_empty())
                                            {
                                                if ctx
                                                    .ports
                                                    .data_api_store
                                                    .backfill_binding_address_id(
                                                        &db_path,
                                                        bot_id,
                                                        &sub.subscription_id,
                                                        addr_id,
                                                    )
                                                    .await
                                                    .is_ok()
                                                {
                                                    let mut updated = binding.clone();
                                                    updated.address_id = Some(addr_id.to_string());
                                                    let _ = ctx.state.post(
                                                        StateCommand::UpdateDataApiCache(Box::new(
                                                            crate::state::DataApiCacheUpdate {
                                                                saved_binding_upsert: Some(updated),
                                                                ..Default::default()
                                                            },
                                                        )),
                                                    );
                                                }
                                            }
                                        }
                                        let _ = crate::data_api::reference::observe_reference_address(
                                            &db_path,
                                            ctx.config,
                                            bot_id,
                                            sub.owner_user_id,
                                            &addr,
                                            Some(sub),
                                            Some(&region),
                                            ctx.ports,
                                            Some(ctx.state),
                                            ctx.now_utc,
                                        )
                                        .await;
                                        by_legacy_key.insert(sub.subscription_id.clone(), addr);
                                    }
                                    Err(crate::error::BotLogicError::DataApi {
                                        status_code: Some(404),
                                        ..
                                    }) => {}
                                    Err(_) if ctx.config.bot.status_dashboard_enabled => {
                                        // The regional document is valid. Missing personal data
                                        // stays local to this lookup; never fail the region.
                                        deferred.push(sub.subscription_id.clone());
                                    }
                                    Err(ref err) if is_data_api_rate_limited_error(err) => {
                                        if region_group.len() == 1 {
                                            return DtekRegionSnapshot::failed(format!(
                                                "Data API error: {err}"
                                            ));
                                        }
                                        break;
                                    }
                                    Err(err) if region_group.len() == 1 => {
                                        return DtekRegionSnapshot::failed(format!(
                                            "Data API error: {err}"
                                        ));
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                    }

                    let mut result = crate::data_api::to_legacy_region_snapshot(
                        region_id,
                        &region,
                        lookups,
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
                    );
                    for id in deferred {
                        result.address_results.insert(
                            id,
                            dtek_core::models::DtekAddressLookupResult {
                                disposition: DtekAddressLookupDisposition::Waiting,
                                ..Default::default()
                            },
                        );
                    }
                    return result;
                }
                Err(err) => {
                    return DtekRegionSnapshot::failed(format!("Data API error: {err}"));
                }
            }
        }
    }

    match ctx
        .ports
        .collector
        .fetch_region_snapshot(
            region_id,
            source_url,
            affiliation,
            include_city,
            lookups,
            &ctx.config.bot,
            base_data_dir,
        )
        .await
    {
        Ok(snap) => snap,
        Err(err) => DtekRegionSnapshot::failed(err.to_string()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum NoticeResult {
    Sent,
    Superseded,
    Failed,
}

async fn notify_subscription_chat(
    ctx: &PublishContext<'_>,
    sub: &ChannelSubscriptionState,
    expected_revision: i64,
    message: String,
    reply_to_message_id: Option<i32>,
) -> BotResult<NoticeResult> {
    let expected = publication_snapshot_fingerprint(sub);
    let label = super::public_address_label(sub);
    // The actor can still be applying this sync's own group change. Accept the
    // known pre/post-patch fingerprints, but never a different recipient or label.
    let can_send = || {
        ctx.is_publication_snapshot_current(&sub.subscription_id, &expected, expected_revision)
            && ctx
                .state
                .latest_subscription_for_publish(&sub.subscription_id)
                .is_some_and(|current| super::public_address_label(&current) == label)
    };
    let quiet = ctx.state.is_quiet_chat(&sub.channel_chat_id, ctx.now_utc);
    let started = std::time::Instant::now();
    let res = ctx
        .ports
        .telegram
        .send_publication_text(
            &ctx.config.bot.bot_token,
            SendTextRequest {
                chat_id: sub.channel_chat_id.clone(),
                text: message,
                lane: ctx.lane,
                remove_reply_keyboard: false,
                reply_to_message_id,
                message_thread_id: sub.message_thread_id,
                disable_notification: quiet,
            },
            &can_send,
        )
        .await?;
    let finished = ctx.now_utc + Duration::from_std(started.elapsed()).unwrap_or_default();
    if res.success && res.message_id.is_some_and(|id| id > 0) {
        if let Some(hook) = ctx.regional_quota {
            hook.record_accepted_send(&sub.channel_chat_id, finished);
        }
        return Ok(NoticeResult::Sent);
    }
    if res.status_code == Some(409) && res.error_text.as_deref() == Some("publication_superseded") {
        return Ok(NoticeResult::Superseded);
    }
    if is_rate_limited(&res) {
        ctx.cooldowns
            .start_cooldown(&sub.channel_chat_id, &res, finished, None)
            .await;
    } else {
        handle_telegram_chat_failure(ctx, sub, &res).await?;
    }
    Ok(NoticeResult::Failed)
}

// ── Error & SourceSync Bookkeeping (`SourceSync.cs` + `HostedService.cs:7872-8218`) ──

async fn set_publish_error(
    ctx: &PublishContext<'_>,
    region_id: &str,
    sub: &mut ChannelSubscriptionState,
    publish_result: &PublishResult,
    suppress_source_recovery: bool,
) -> BotResult<()> {
    let error = publish_result
        .error
        .as_deref()
        .unwrap_or("Unknown publish error.");

    if let Some(ref failure) = publish_result.telegram_failure {
        if handle_telegram_chat_failure(ctx, sub, failure).await? {
            return Ok(());
        }
        if is_rate_limited(failure) {
            ctx.cooldowns
                .start_cooldown(&sub.channel_chat_id, failure, ctx.now_utc, None)
                .await;
            return Ok(());
        }
    }

    if publish_result.is_source_failure {
        set_subscription_source_error(ctx, region_id, sub, error);
        return Ok(());
    }

    set_subscription_error(ctx, sub, error, suppress_source_recovery).await
}

async fn set_subscription_error(
    ctx: &PublishContext<'_>,
    sub: &mut ChannelSubscriptionState,
    error: &str,
    suppress_source_recovery: bool,
) -> BotResult<()> {
    let normalized = normalize_error_text(error);
    if is_source_sync_error(Some(&normalized)) {
        let region_id = sub.region_id.clone();
        set_subscription_source_error(ctx, &region_id, sub, &normalized);
        return Ok(());
    }

    if !suppress_source_recovery {
        let region_id = sub.region_id.clone();
        let prev = sub.last_sync_error.clone();
        record_subscription_source_recovery(ctx, &region_id, sub, prev.as_deref());
    }

    remember_owner_notified_sync_error(sub);
    let changed = sub.last_owner_notified_sync_error.as_deref() != Some(normalized.as_str());
    sub.last_sync_error = Some(normalized.clone());
    sub.last_owner_notified_sync_error = Some(normalized.clone());
    sub.updated_at_utc = ctx.now_utc;

    let _ = ctx.state.post(StateCommand::SetSyncError {
        subscription_id: sub.subscription_id.clone(),
        last_sync_error: Some(normalized.clone()),
        last_owner_notified_sync_error: Some(normalized.clone()),
        clear_owner_notified: false,
    });

    if changed && sub.owner_user_id > 0 {
        let owner_chat = sub.owner_user_id.to_string();
        let notice = crate::outage_text::describe_sync_error_for_owner(&normalized);
        let text = format!(
            "⚠️ {} ({})\n{}",
            sanitize_for_telegram_html(&sub.address_label),
            sanitize_for_telegram_html(&sub.channel_display_name),
            sanitize_for_telegram_html(&notice)
        );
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
        if !res.success
            && crate::state::is_blocked_user_telegram_failure(
                &owner_chat,
                res.status_code,
                res.error_text.as_deref(),
            )
        {
            apply_blocked_user_transition(ctx, sub.owner_user_id).await?;
        }
    }
    Ok(())
}

/// Only today's complete rows can justify resetting a manual choice. Presence
/// on any supplied day still vetoes migration, including a partial tomorrow.
///
/// Intentionally does NOT treat `preset.sch_names` as authoritative proof that a group is still
/// active: operators such as DTEK Dnipro (`48` preset names vs `18` live `GPV1.1..GPV18.1` groups)
/// and DTEK Kyiv (`120` preset names vs `60` live `GPV1.1..GPV60.1` groups) retain retired `*.2`
/// keys inside `preset.sch_names` and `preset.data` after migrating their queue grid.
/// Keep the 12-group minimum as an additional guard against truncated rosters.
#[must_use]
pub fn is_group_obsolete_in_fact_and_preset(
    fact: &Value,
    preset: Option<&Value>,
    group_key: &str,
    today_epoch: i64,
) -> bool {
    let wanted = group_key.trim();
    if wanted.is_empty() {
        return false;
    }
    let Some(days_obj) = fact.get("data").and_then(Value::as_object) else {
        return false;
    };
    let Some(today) = days_obj
        .get(&today_epoch.to_string())
        .and_then(Value::as_object)
    else {
        return false;
    };
    if today.len() < 12
        || days_obj
            .values()
            .filter_map(Value::as_object)
            .any(|rows| rows.keys().any(|key| ordinal_ignore_case_eq(key, wanted)))
    {
        return false;
    }
    today
        .keys()
        .all(|key| crate::parsing::is_strict_gpv_key(key))
        && dtek_core::display::has_complete_group_rows(today, preset)
}

async fn auto_migrate_obsolete_address_manual_group(
    ctx: &PublishContext<'_>,
    region_id: &str,
    sub: &mut ChannelSubscriptionState,
    old_manual_group: &str,
) -> BotResult<()> {
    let prev_err = sub.last_sync_error.clone();
    record_subscription_source_recovery(ctx, region_id, sub, prev_err.as_deref());
    let expected_target = interactive_sync_target(sub);
    sub.manual_group_key = None;
    sub.last_sync_error = None;
    sub.last_owner_notified_sync_error = None;
    sub.updated_at_utc = ctx.now_utc;

    ctx.state.post(StateCommand::ClearObsoleteManualGroup {
        subscription_id: sub.subscription_id.clone(),
        expected_target,
        updated_at_utc: ctx.now_utc,
    })?;

    if sub.owner_user_id > 0 {
        let owner_chat = sub.owner_user_id.to_string();
        let region_name = ctx.config.region_display_name(region_id);
        let old_label = build_manual_group_label(old_manual_group);
        let text = format!(
            "ℹ️ Оператор оновив схему черг у регіоні {}, тому вручну задана {} більше не існує в графіку.\n\nДля адреси {} ({}) автоматично увімкнено автовизначення черги за адресою.",
            sanitize_for_telegram_html(&region_name),
            sanitize_for_telegram_html(&old_label),
            sanitize_for_telegram_html(&sub.address_label),
            sanitize_for_telegram_html(&sub.channel_display_name),
        );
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
        if !res.success
            && crate::state::is_blocked_user_telegram_failure(
                &owner_chat,
                res.status_code,
                res.error_text.as_deref(),
            )
        {
            apply_blocked_user_transition(ctx, sub.owner_user_id).await?;
        }
    }
    Ok(())
}

async fn notify_obsolete_group_only_subscription(
    ctx: &PublishContext<'_>,
    region_id: &str,
    sub: &mut ChannelSubscriptionState,
    old_manual_group: &str,
) -> BotResult<()> {
    let prev_err = sub.last_sync_error.clone();
    record_subscription_source_recovery(ctx, region_id, sub, prev_err.as_deref());

    let old_label = build_manual_group_label(old_manual_group);
    let error_marker = format!(
        "{OBSOLETE_GROUP_ERROR_PREFIX}{old_label} більше не існує в оновленому графіку регіону."
    );
    let changed = sub.last_owner_notified_sync_error.as_deref() != Some(error_marker.as_str());
    sub.last_sync_error = Some(error_marker.clone());
    sub.last_owner_notified_sync_error = Some(error_marker.clone());
    sub.updated_at_utc = ctx.now_utc;

    ctx.state.post(StateCommand::MarkObsoleteGroup {
        subscription_id: sub.subscription_id.clone(),
        expected_target: interactive_sync_target(sub),
        marker: error_marker,
        updated_at_utc: ctx.now_utc,
    })?;

    if changed && sub.owner_user_id > 0 {
        let owner_chat = sub.owner_user_id.to_string();
        let region_name = ctx.config.region_display_name(region_id);
        let text = format!(
            "⚠️ {} • {} більше не існує.\n{} ({})\nОберіть нову групу, щоб знову отримувати графік.",
            sanitize_for_telegram_html(&region_name),
            sanitize_for_telegram_html(&old_label),
            sanitize_for_telegram_html(&sub.address_label),
            sanitize_for_telegram_html(&sub.channel_display_name),
        );
        let target = build_manage_target_payload(&sub.subscription_id, 0);
        let rows = vec![vec![InlineButton::callback(
            "🔢 Обрати нову групу",
            format!("manage:group_change:{target}"),
        )]];
        let res = ctx
            .ports
            .telegram
            .send_inline_keyboard(
                &ctx.config.bot.bot_token,
                sub.owner_user_id,
                &text,
                &rows,
                ctx.lane,
            )
            .await?;
        if !res.success
            && crate::state::is_blocked_user_telegram_failure(
                &owner_chat,
                res.status_code,
                res.error_text.as_deref(),
            )
        {
            apply_blocked_user_transition(ctx, sub.owner_user_id).await?;
        }
    }
    Ok(())
}

/// Marks a subscription with a source-side error (owner is NOT notified; tracked per region for admin alerts).
pub fn set_subscription_source_error(
    ctx: &PublishContext<'_>,
    region_id: &str,
    sub: &mut ChannelSubscriptionState,
    error: &str,
) {
    let normalized = normalize_error_text(error);
    let marked = if normalized.starts_with(SOURCE_SYNC_ERROR_PREFIX) {
        normalized.clone()
    } else {
        format!("{SOURCE_SYNC_ERROR_PREFIX}{normalized}")
    };
    remember_owner_notified_sync_error(sub);
    sub.last_sync_error = Some(marked.clone());
    sub.updated_at_utc = ctx.now_utc;

    let _ = ctx.state.post(StateCommand::SetSyncError {
        subscription_id: sub.subscription_id.clone(),
        last_sync_error: Some(marked.clone()),
        last_owner_notified_sync_error: sub.last_owner_notified_sync_error.clone(),
        clear_owner_notified: false,
    });

    if is_source_sync_error(Some(&marked)) {
        record_subscription_source_failure(ctx, region_id, &sub.subscription_id, &normalized);
    }
}

async fn clear_subscription_sync_error(
    ctx: &PublishContext<'_>,
    region_id: &str,
    sub: &mut ChannelSubscriptionState,
    owner_recovery_text: &str,
) -> BotResult<()> {
    remember_owner_notified_sync_error(sub);
    let prev_err = sub.last_sync_error.clone();
    let prev_owner_err = sub.last_owner_notified_sync_error.clone();
    record_subscription_source_recovery(ctx, region_id, sub, prev_err.as_deref());

    if prev_err.is_none() && prev_owner_err.is_none() {
        return Ok(());
    }

    sub.last_sync_error = None;
    sub.last_owner_notified_sync_error = None;
    sub.updated_at_utc = ctx.now_utc;

    let _ = ctx.state.post(StateCommand::SetSyncError {
        subscription_id: sub.subscription_id.clone(),
        last_sync_error: None,
        last_owner_notified_sync_error: None,
        clear_owner_notified: true,
    });

    if prev_owner_err
        .as_deref()
        .is_some_and(|e| !e.trim().is_empty())
        && sub.owner_user_id > 0
    {
        let owner_chat = sub.owner_user_id.to_string();
        let _ = ctx
            .ports
            .telegram
            .send_text(
                &ctx.config.bot.bot_token,
                SendTextRequest {
                    chat_id: owner_chat.clone(),
                    text: owner_recovery_text.to_string(),
                    lane: ctx.lane,
                    remove_reply_keyboard: false,
                    reply_to_message_id: None,
                    message_thread_id: None,
                    disable_notification: ctx.state.is_quiet_chat(&owner_chat, ctx.now_utc),
                },
            )
            .await?;
    }
    Ok(())
}

fn remember_owner_notified_sync_error(sub: &mut ChannelSubscriptionState) {
    if sub
        .last_owner_notified_sync_error
        .as_deref()
        .is_none_or(|e| e.trim().is_empty())
        && sub
            .last_sync_error
            .as_deref()
            .is_some_and(|e| !e.trim().is_empty() && !is_source_sync_error(Some(e)))
    {
        sub.last_owner_notified_sync_error = sub.last_sync_error.clone();
    }
}

/// Records a region-level source failure in `SourceSyncRegionState` (`SourceSync.cs:35-67`)
/// atomically on the single-owner loop so concurrent/batch failures never overwrite one another.
pub fn record_subscription_source_failure(
    ctx: &PublishContext<'_>,
    region_id: &str,
    subscription_id: &str,
    error: &str,
) {
    let key = region_id.trim().to_string();
    let sub_id = subscription_id.to_string();
    let err_str = error.to_string();
    let now_utc = ctx.now_utc;
    let _ = ctx.state.post(StateCommand::MutateSourceSyncRegion {
        mutate: Box::new(move |persistent| {
            let mut region = persistent
                .source_sync_regions
                .get(&key)
                .cloned()
                .unwrap_or_else(|| seed_source_sync_region(persistent, &key, false));

            if !region.is_unavailable {
                region.is_unavailable = true;
                region.unavailable_since_utc = Some(now_utc);
                region.affected_subscription_ids = region.failing_subscription_ids.clone();
                region.pending_alerts.push(SourceSyncAlertState {
                    is_recovery: false,
                    error: err_str.clone(),
                    subscription_count: 0,
                    created_at_utc: Some(now_utc),
                    message: None,
                    recipients_initialized: false,
                    pending_admin_user_ids: Vec::new(),
                });
            }

            region.last_error = Some(err_str.clone());
            region.failing_subscription_ids.insert(sub_id.clone());
            region.affected_subscription_ids.insert(sub_id);

            if let Some(alert) = region
                .pending_alerts
                .iter_mut()
                .rev()
                .find(|a| !a.is_recovery && a.message.is_none())
            {
                alert.error = err_str;
                alert.subscription_count = region.affected_subscription_ids.len() as i32;
            }

            persistent.source_sync_regions.insert(key, region);
            true
        }),
    });
}

/// Records source recovery for a subscription and queues an admin recovery alert when all
/// failing subscriptions in the region have recovered (`SourceSync.cs:96-149`).
pub fn record_subscription_source_recovery(
    ctx: &PublishContext<'_>,
    region_id: &str,
    sub: &mut ChannelSubscriptionState,
    previous_error: Option<&str>,
) {
    let key = region_id.trim().to_string();
    let sub_id = sub.subscription_id.clone();
    let previous_was_source_error = is_source_sync_error(previous_error);
    let now_utc = ctx.now_utc;

    if is_source_sync_error(sub.last_sync_error.as_deref()) {
        sub.last_sync_error = sub.last_owner_notified_sync_error.clone();
    }

    // Fast path: avoid posting a no-op command on every healthy subscription sync.
    if !previous_was_source_error {
        let snap = ctx.state.snapshot();
        if let Some(existing) = snap.source_sync_regions.get(&key) {
            if !existing.is_unavailable && !existing.failing_subscription_ids.contains(&sub_id) {
                return;
            }
        } else {
            return;
        }
    }

    let _ = ctx.state.post(StateCommand::MutateSourceSyncRegion {
        mutate: Box::new(move |persistent| {
            let mut region = match persistent.source_sync_regions.get(&key).cloned() {
                Some(r) => r,
                None => {
                    if !previous_was_source_error {
                        return false;
                    }
                    let mut legacy = seed_source_sync_region(persistent, &key, true);
                    legacy.failing_subscription_ids.insert(sub_id.clone());
                    legacy.affected_subscription_ids.insert(sub_id.clone());
                    legacy
                }
            };

            let removed_self = region.failing_subscription_ids.remove(&sub_id);
            let before_retain = region.failing_subscription_ids.len();
            region.failing_subscription_ids.retain(|id| {
                persistent.subscriptions.get(id).is_some_and(|existing| {
                    existing.enabled && ordinal_ignore_case_eq(&existing.region_id, &key)
                })
            });
            let pruned_stale = region.failing_subscription_ids.len() != before_retain;
            let mut changed = removed_self || pruned_stale || previous_was_source_error;

            if region.is_unavailable && region.failing_subscription_ids.is_empty() {
                changed = true;
                region.is_unavailable = false;
                region.unavailable_since_utc = None;
                region.last_error = None;
                if let Some(pos) = region
                    .pending_alerts
                    .iter()
                    .rposition(|a| !a.is_recovery && !a.recipients_initialized)
                {
                    region.pending_alerts.remove(pos);
                } else {
                    region.pending_alerts.push(SourceSyncAlertState {
                        is_recovery: true,
                        error: String::new(),
                        subscription_count: region.affected_subscription_ids.len() as i32,
                        created_at_utc: Some(now_utc),
                        message: None,
                        recipients_initialized: false,
                        pending_admin_user_ids: Vec::new(),
                    });
                }
            }

            if !changed {
                return false;
            }
            persistent.source_sync_regions.insert(key, region);
            true
        }),
    });
}

fn record_region_no_schedule_info(
    ctx: &PublishContext<'_>,
    region_id: &str,
    status_note: &str,
    region_group: &mut [ChannelSubscriptionState],
) {
    let key = region_id.trim().to_string();
    let note = status_note.to_string();
    let now_utc = ctx.now_utc;
    let sub_count = region_group.len() as i32;

    let _ = ctx.state.post(StateCommand::MutateSourceSyncRegion {
        mutate: Box::new(move |persistent| {
            let mut region = persistent
                .source_sync_regions
                .get(&key)
                .cloned()
                .unwrap_or_else(|| seed_source_sync_region(persistent, &key, false));
            region.last_status_note = Some(note);
            region.last_status_at_utc = Some(now_utc);
            region.last_status_subscription_count = sub_count;
            persistent.source_sync_regions.insert(key, region);
            true
        }),
    });

    for sub in region_group {
        remember_owner_notified_sync_error(sub);
        if is_source_sync_error(sub.last_sync_error.as_deref()) {
            let prev = sub.last_sync_error.clone();
            record_subscription_source_recovery(ctx, region_id.trim(), sub, prev.as_deref());
        }
    }
}

fn clear_region_no_schedule_info(ctx: &PublishContext<'_>, region_id: &str) {
    let key = region_id.trim().to_string();
    {
        let snap = ctx.state.snapshot();
        let needs_clear = snap.source_sync_regions.get(&key).is_some_and(|region| {
            region.last_status_note.is_some()
                || region.last_status_at_utc.is_some()
                || region.last_status_subscription_count != 0
        });
        if !needs_clear {
            return;
        }
    }
    let _ = ctx.state.post(StateCommand::MutateSourceSyncRegion {
        mutate: Box::new(move |persistent| {
            let Some(region) = persistent.source_sync_regions.get_mut(&key) else {
                return false;
            };
            if region.last_status_note.is_none()
                && region.last_status_at_utc.is_none()
                && region.last_status_subscription_count == 0
            {
                return false;
            }
            region.last_status_note = None;
            region.last_status_at_utc = None;
            region.last_status_subscription_count = 0;
            true
        }),
    });
}

fn seed_source_sync_region(
    snap: &dtek_core::models::BotPersistentState,
    region_id: &str,
    is_unavailable: bool,
) -> SourceSyncRegionState {
    let mut region = SourceSyncRegionState {
        is_unavailable,
        ..SourceSyncRegionState::default()
    };
    for sub in snap.subscriptions.values() {
        if sub.enabled
            && ordinal_ignore_case_eq(&sub.region_id, region_id)
            && is_source_sync_error(sub.last_sync_error.as_deref())
        {
            region
                .failing_subscription_ids
                .insert(sub.subscription_id.clone());
            region
                .affected_subscription_ids
                .insert(sub.subscription_id.clone());
        }
    }
    region
}

/// Flushes due region source-failure and recovery admin alerts (`SourceSync.cs:274-392`).
///
/// Returns the number of admin messages delivered during this flush.
pub async fn flush_source_sync_alerts(ctx: &PublishContext<'_>) -> BotResult<usize> {
    if ctx.config.bot.status_dashboard_enabled {
        if ctx
            .state
            .snapshot()
            .source_sync_regions
            .values()
            .any(|r| !r.pending_alerts.is_empty())
        {
            let _ = ctx.state.post(StateCommand::MutateSourceSyncRegion {
                mutate: Box::new(|state| {
                    for r in state.source_sync_regions.values_mut() {
                        r.pending_alerts.clear();
                    }
                    true
                }),
            });
        }
        return Ok(0);
    }
    let admin_ids: Vec<i64> = {
        let mut seen = HashSet::new();
        ctx.config
            .bot
            .admin_user_ids
            .iter()
            .copied()
            .filter(|&id| id != 0 && seen.insert(id))
            .collect()
    };
    if admin_ids.is_empty() {
        return Ok(0);
    }

    let alert_delay = Duration::minutes(i64::from(
        ctx.config.bot.source_sync_alert_delay_minutes.max(0),
    ));
    let snap = ctx.state.snapshot();
    let mut sent_total = 0;

    for (region_id, region_orig) in &snap.source_sync_regions {
        if region_orig.pending_alerts.is_empty() {
            continue;
        }
        let mut region = region_orig.clone();
        let mut region_mutated = false;
        let mut blocked_admins = HashSet::new();

        for alert in &mut region.pending_alerts {
            if !alert.is_recovery && !alert.recipients_initialized && alert_delay > Duration::zero()
            {
                let started = alert.created_at_utc.or(region.unavailable_since_utc);
                if let Some(since) = started {
                    if ctx.now_utc - since < alert_delay {
                        continue;
                    }
                }
            }

            if !alert.recipients_initialized {
                alert.pending_admin_user_ids = admin_ids.clone();
                alert.recipients_initialized = true;
                region_mutated = true;
            } else {
                let before = alert.pending_admin_user_ids.len();
                alert
                    .pending_admin_user_ids
                    .retain(|id| admin_ids.contains(id));
                if alert.pending_admin_user_ids.len() != before {
                    region_mutated = true;
                }
            }

            if alert.message.is_none() {
                let region_name = ctx.config.region_display_name(region_id);
                let msg = if alert.is_recovery {
                    build_source_sync_recovery_admin_notification(
                        &region_name,
                        region_id,
                        alert.subscription_count,
                    )
                } else {
                    build_source_sync_failure_admin_notification(
                        &region_name,
                        region_id,
                        &alert.error,
                        alert.subscription_count,
                    )
                };
                alert.message = Some(msg);
                region_mutated = true;
            }

            let recipients = alert.pending_admin_user_ids.clone();
            let message_body = alert.message.clone().unwrap_or_default();

            for admin_id in recipients {
                if blocked_admins.contains(&admin_id) {
                    continue;
                }
                let admin_chat = admin_id.to_string();
                let res = ctx
                    .ports
                    .telegram
                    .send_text(
                        &ctx.config.bot.bot_token,
                        SendTextRequest {
                            chat_id: admin_chat.clone(),
                            text: sanitize_for_telegram_html(&message_body),
                            lane: ctx.lane,
                            remove_reply_keyboard: false,
                            reply_to_message_id: None,
                            message_thread_id: None,
                            disable_notification: ctx.state.is_quiet_chat(&admin_chat, ctx.now_utc),
                        },
                    )
                    .await?;

                if !res.success {
                    if crate::state::is_blocked_user_telegram_failure(
                        &admin_chat,
                        res.status_code,
                        res.error_text.as_deref(),
                    ) {
                        apply_blocked_user_transition(ctx, admin_id).await?;
                    }
                    blocked_admins.insert(admin_id);
                    if is_permanent_admin_delivery_failure(&res) {
                        alert.pending_admin_user_ids.retain(|&id| id != admin_id);
                        region_mutated = true;
                    }
                    continue;
                }

                alert.pending_admin_user_ids.retain(|&id| id != admin_id);
                region_mutated = true;
                sent_total += 1;
            }
        }

        let before_alerts = region.pending_alerts.len();
        region
            .pending_alerts
            .retain(|a| !a.recipients_initialized || !a.pending_admin_user_ids.is_empty());
        if region.pending_alerts.len() != before_alerts {
            region_mutated = true;
        }

        if region_mutated {
            let key = region_id.clone();
            let orig_count = region_orig.pending_alerts.len();
            let updated_alerts = region.pending_alerts.clone();
            let _ = ctx.state.post(StateCommand::MutateSourceSyncRegion {
                mutate: Box::new(move |persistent| {
                    let Some(live) = persistent.source_sync_regions.get_mut(&key) else {
                        return false;
                    };
                    // Preserve any brand-new alerts appended concurrently while we were sending,
                    // while replacing the prefix snapshot we just processed.
                    let concurrent_tail = if live.pending_alerts.len() > orig_count {
                        live.pending_alerts[orig_count..].to_vec()
                    } else {
                        Vec::new()
                    };
                    live.pending_alerts = updated_alerts;
                    live.pending_alerts.extend(concurrent_tail);
                    live.pending_alerts.retain(|a| {
                        !a.recipients_initialized || !a.pending_admin_user_ids.is_empty()
                    });
                    true
                }),
            });
        }
    }

    Ok(sent_total)
}

#[must_use]
pub fn build_source_sync_failure_admin_notification(
    region_name: &str,
    region_id: &str,
    normalized_error: &str,
    subscription_count: i32,
) -> String {
    let text = format!(
        "⚠️ Джерело не надає графік.\n\
         Регіон: {}\n\
         Підписок зачеплено: {subscription_count}\n\
         Власникам підписок повідомлення не надсилаються.\n\
         Помилка: {normalized_error}",
        format_region_for_admin(region_name, region_id)
    );
    truncate_text(&text, TELEGRAM_TEXT_SAFE_MAX_LEN)
}

#[must_use]
pub fn build_source_sync_recovery_admin_notification(
    region_name: &str,
    region_id: &str,
    recovered_subscription_count: i32,
) -> String {
    format!(
        "✅ Джерело знову надає графік.\n\
         Регіон: {}\n\
         Відновлено підписок: {recovered_subscription_count}",
        format_region_for_admin(region_name, region_id)
    )
}

fn format_region_for_admin(region_name: &str, region_id: &str) -> String {
    if region_id.trim().is_empty() {
        return "<unknown>".to_string();
    }
    if region_name.trim().is_empty() || ordinal_ignore_case_eq(region_name, region_id) {
        region_id.to_string()
    } else {
        format!("{region_name} ({region_id})")
    }
}

fn is_permanent_admin_delivery_failure(result: &TelegramApiResult) -> bool {
    !result.success
        && !is_rate_limited(result)
        && (result.status_code == Some(403)
            || (result.status_code == Some(400)
                && result
                    .error_text
                    .as_deref()
                    .is_some_and(|e| e.to_ascii_lowercase().contains("chat not found"))))
}

async fn notify_admins_about_street_swap_failure(
    ctx: &PublishContext<'_>,
    region_id: &str,
    sub: &ChannelSubscriptionState,
    error: &str,
    dedup_keys: &mut HashSet<String>,
) -> BotResult<()> {
    let normalized = normalize_error_text(error);
    if !normalized.starts_with(STREET_SWAP_FAILURE_ERROR_PREFIX) {
        return Ok(());
    }
    if sub.last_sync_error.as_deref() == Some(normalized.as_str()) {
        return Ok(());
    }
    let alert_key = format!(
        "{}|{}|{}|{}|{}",
        region_id.trim(),
        sub.city.trim(),
        sub.street.trim(),
        sub.house.trim(),
        normalized.trim()
    );
    if !dedup_keys.insert(alert_key) {
        return Ok(());
    }

    let msg = truncate_text(
        &format!(
            "⚠️ DTEK: адреса не знайдена після retry з перевернутою вулицею.\n\
             Регіон: {}\n\
             Підписка: {}\n\
             Адреса: {}\n\
             Канал: {}\n\
             OwnerUserId: {}\n\
             Помилка: {normalized}",
            if region_id.trim().is_empty() {
                "<unknown>"
            } else {
                region_id.trim()
            },
            if sub.subscription_id.trim().is_empty() {
                "<unknown>"
            } else {
                sub.subscription_id.trim()
            },
            if sub.address_label.trim().is_empty() {
                "<unknown>"
            } else {
                sub.address_label.trim()
            },
            if sub.channel_display_name.trim().is_empty() {
                "<unknown>"
            } else {
                sub.channel_display_name.trim()
            },
            sub.owner_user_id
        ),
        TELEGRAM_TEXT_SAFE_MAX_LEN,
    );

    let mut seen = HashSet::new();
    for &admin_id in &ctx.config.bot.admin_user_ids {
        if admin_id == 0 || !seen.insert(admin_id) {
            continue;
        }
        let _ = ctx
            .ports
            .telegram
            .send_text(
                &ctx.config.bot.bot_token,
                SendTextRequest {
                    chat_id: admin_id.to_string(),
                    text: sanitize_for_telegram_html(&msg),
                    lane: ctx.lane,
                    remove_reply_keyboard: false,
                    reply_to_message_id: None,
                    message_thread_id: None,
                    disable_notification: false,
                },
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod notice_tests {
    use super::*;
    use crate::publication::publish::RegionalQuotaHook;
    use crate::state::BotRuntimeState;
    use crate::test_doubles::MockBotHarness;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountAcks(AtomicUsize);

    #[test]
    fn rate_limited_admin_notice_stays_pending() {
        let result = TelegramApiResult::failed(
            Some(403),
            None,
            Some(r#"{"ok":false,"error_code":429}"#.into()),
            true,
        );
        assert!(!is_permanent_admin_delivery_failure(&result));
        assert!(is_permanent_admin_delivery_failure(
            &TelegramApiResult::failed(Some(403), None, None, true,)
        ));
    }

    impl RegionalQuotaHook for CountAcks {
        fn is_at_minute_limit(&self, _: &str, _: DateTime<Utc>) -> bool {
            false
        }

        fn record_accepted_send(&self, _: &str, _: DateTime<Utc>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn standalone_notice_guards_visibility_and_only_counts_acknowledged_sends(
    ) -> BotResult<()> {
        let harness = MockBotHarness::new();
        let ports = harness.ports();
        let mut cfg = BotRuntimeConfig::default();
        cfg.bot.enabled = true;
        let (mut runtime, state) = BotRuntimeState::new();
        let sub = ChannelSubscriptionState {
            subscription_id: "sub".into(),
            owner_user_id: 42,
            enabled: true,
            channel_chat_id: "-10042".into(),
            address_label: "Original".into(),
            ..Default::default()
        };
        runtime
            .persistent
            .subscriptions
            .insert("sub".into(), sub.clone());
        runtime.publish_snapshot();
        let cooldowns = ChatCooldownTracker::new();
        let acks = CountAcks(AtomicUsize::new(0));
        let revision = state.data_api_user_revision(sub.owner_user_id);
        let ctx = PublishContext::new(
            &ports,
            &state,
            &cfg,
            &cooldowns,
            SendLane::Background,
            Utc::now(),
        )
        .with_regional_quota(&acks);
        let send = || notify_subscription_chat(&ctx, &sub, revision, "notice".into(), None);
        assert_eq!(send().await?, NoticeResult::Sent);
        let mut changed = sub.clone();
        changed.address_label = "New".into();
        runtime
            .persistent
            .subscriptions
            .insert("sub".into(), changed);
        runtime.publish_snapshot();
        assert_eq!(send().await?, NoticeResult::Superseded);
        assert_eq!(harness.telegram.recorded_calls().len(), 1);

        runtime
            .persistent
            .subscriptions
            .insert("sub".into(), sub.clone());
        runtime.publish_snapshot();
        harness
            .telegram
            .fail_chats_not_found
            .lock()
            .push(sub.channel_chat_id.clone());
        assert_eq!(send().await?, NoticeResult::Failed);
        assert_eq!(acks.0.load(Ordering::Relaxed), 1);
        Ok(())
    }
}
