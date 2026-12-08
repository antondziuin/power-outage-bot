//! Scheduled 15/30-minute outage reminders (`ScheduleReminders.cs`).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};

use dtek_core::models::{
    ChannelSubscriptionState, DtekDataApiRegionSchedule, DtekDataApiSubscription,
    ScheduleReminderOccurrence,
};
use dtek_core::regions::source_id_for_region;
use dtek_core::schedule::ScheduleReminderPlanner;

use crate::error::{BotLogicError, BotResult};
use crate::outage_text::build_schedule_reminder_text;
use crate::ports::{BotPorts, BotRuntimeConfig, DataApiPort, SendLane, SendTextRequest};
use crate::publication::flow::{
    data_api_address_matches, house_notice_retry_delay, house_outage_target,
    interactive_sync_target, is_data_api_personal_address, publication_notice_label,
    supports_schedule_reminders,
};
use crate::publication::publish::{
    handle_telegram_chat_failure, ChatCooldownTracker, PublishContext,
};
use crate::state::StateHandle;

const REMINDER_CACHE_BACKSTOP_SECS: u64 = 300;
const REMINDER_LIVE_APPROACH_WINDOW_SECS: i64 = 90;

#[derive(Debug, Clone)]
struct CachedReminderEntry {
    target: String,
    reminder_minutes: i32,
    user_revision: i64,
    scoped_epoch: (u64, u64, u64),
    fetched_at: std::time::Instant,
    occurrences: Vec<ScheduleReminderOccurrence>,
}

/// Cross-tick in-memory cache for [`run_schedule_reminder_tick_with_cache`].
///
/// Avoids re-fetching unchanged house/region schedules every 15s when the next scheduled outage
/// is far away, while guaranteeing immediate refresh on any change-feed event
/// (`StateHandle::schedule_change_epoch`), live re-verification within 90s of any reminder's
/// `due_at_utc()`, and a 5-minute safety backstop.
#[derive(Debug, Default)]
pub struct ReminderLoopCache {
    entries: HashMap<String, CachedReminderEntry>,
}

impl ReminderLoopCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

fn occurrences_same_keys(
    prev: &[ScheduleReminderOccurrence],
    next: &[ScheduleReminderOccurrence],
) -> bool {
    prev.len() == next.len()
        && prev
            .iter()
            .zip(next.iter())
            .all(|(a, b)| a.event_key() == b.event_key())
}

/// Outcome summary of one schedule-reminder tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScheduleReminderTickOutcome {
    pub checked: usize,
    pub sent: usize,
    pub retried: usize,
    pub released: usize,
}

/// Inspects enabled subscriptions with `reminder_minutes` in `{15, 30}`, computes upcoming
/// definite outage occurrences via [`ScheduleReminderPlanner`], claims due reminders via
/// `ops_store.observe_and_claim_reminder`, re-verifies freshness against central Data API,
/// delivers on [`SendLane::Background`], and acks/retries/releases cleanly.
pub async fn run_schedule_reminder_tick(
    ports: &BotPorts,
    state: &StateHandle,
    config: &BotRuntimeConfig,
    cooldowns: &ChatCooldownTracker,
    now_utc: DateTime<Utc>,
) -> BotResult<ScheduleReminderTickOutcome> {
    let mut cache = ReminderLoopCache::default();
    run_schedule_reminder_tick_with_cache(ports, state, config, cooldowns, &mut cache, now_utc)
        .await
}

/// Stateful variant of [`run_schedule_reminder_tick`] that reuses [`ReminderLoopCache`] across
/// 15-second ticks without sacrificing reminder timing or schedule freshness.
pub async fn run_schedule_reminder_tick_with_cache(
    ports: &BotPorts,
    state: &StateHandle,
    config: &BotRuntimeConfig,
    cooldowns: &ChatCooldownTracker,
    cache: &mut ReminderLoopCache,
    now_utc: DateTime<Utc>,
) -> BotResult<ScheduleReminderTickOutcome> {
    let mut outcome = ScheduleReminderTickOutcome::default();
    if !config.bot.enabled
        || config.bot.bot_token.trim().is_empty()
        || !config.data_api_configured()
    {
        return Ok(outcome);
    }
    let Some(api) = ports.data_api.as_deref() else {
        return Ok(outcome);
    };

    let enabled = state.enabled_subscriptions_snapshot();
    let eligible: Vec<&ChannelSubscriptionState> = enabled
        .iter()
        .filter(|sub| {
            matches!(sub.reminder_minutes, 15 | 30)
                && supports_schedule_reminders(sub)
                && source_id_for_region(&sub.region_id).is_some()
        })
        .collect();
    if eligible.is_empty() {
        cache.entries.clear();
        return Ok(outcome);
    }
    let eligible_ids: HashSet<&str> = eligible
        .iter()
        .map(|s| s.subscription_id.as_str())
        .collect();
    cache
        .entries
        .retain(|id, _| eligible_ids.contains(id.as_str()));

    let db_path = config.state_db_path();
    let bot_id = state.bot_user_id().unwrap_or(0);
    let routing_snap = state.data_api_routing_snapshot();
    let fallback_bindings = if routing_snap.saved_bindings.is_empty() {
        Some(
            ports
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
        .unwrap_or(&routing_snap.saved_bindings);

    let base_ctx = PublishContext::new(
        ports,
        state,
        config,
        cooldowns,
        SendLane::Background,
        now_utc,
    );
    let tick_started = std::time::Instant::now();
    let tz = config.time_zone();
    let max_lateness = Duration::seconds(ScheduleReminderPlanner::MAXIMUM_LATENESS_SECS);
    let approach_window = Duration::seconds(REMINDER_LIVE_APPROACH_WINDOW_SECS);

    let mut checked_regions: HashMap<String, DtekDataApiRegionSchedule> = HashMap::new();
    let mut failed_regions: HashSet<String> = HashSet::new();
    let mut checked_houses: HashMap<(i64, i64), DtekDataApiSubscription> = HashMap::new();
    let mut failed_houses: HashSet<(i64, i64)> = HashSet::new();

    for &local in &eligible {
        outcome.checked += 1;
        let expected_target = interactive_sync_target(local);
        let target_fp = reminder_target_fingerprint(local);
        let user_revision = state.data_api_user_revision(local.owner_user_id);
        let item_now_utc = now_utc
            + Duration::from_std(tick_started.elapsed()).unwrap_or_else(|_| Duration::zero());

        let is_house = is_data_api_personal_address(local)
            && local
                .manual_group_key
                .as_deref()
                .is_none_or(|m| m.trim().is_empty());
        let Some(source_id) = source_id_for_region(&local.region_id) else {
            continue;
        };
        let binding_opt = if is_house {
            bindings.get(&local.subscription_id)
        } else {
            None
        };
        let scoped_epoch = state.scoped_reminder_epoch(
            source_id,
            is_house,
            binding_opt.and_then(|b| b.address_id.as_deref()),
        );

        let mut approaching_due_window = false;
        let mut prev_occurrences_match: Option<bool> = None;
        if let Some(cached) = cache.entries.get(&local.subscription_id) {
            let needs_live = cached.occurrences.iter().any(|occ| {
                let due = occ.due_at_utc();
                due <= item_now_utc + approach_window && due >= item_now_utc - max_lateness
            });
            approaching_due_window = needs_live;
            if !needs_live
                && cached.target == target_fp
                && cached.reminder_minutes == local.reminder_minutes
                && cached.user_revision == user_revision
                && cached.scoped_epoch == scoped_epoch
                && cached.fetched_at.elapsed().as_secs() < REMINDER_CACHE_BACKSTOP_SECS
            {
                continue;
            }
            if cached.target == target_fp && cached.reminder_minutes == local.reminder_minutes {
                prev_occurrences_match = Some(true);
            }
        }

        let mut house_key: Option<(i64, i64)> = None;
        let mut region_key: Option<&'static str> = None;

        if is_house {
            let Some(binding) = binding_opt else {
                continue;
            };
            if binding.bot_id != bot_id || binding.telegram_user_id != local.owner_user_id {
                continue;
            }
            let key = (local.owner_user_id, binding.user_subscription_id);
            if failed_houses.contains(&key) {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(entry) = checked_houses.entry(key) {
                if approaching_due_window {
                    api.invalidate_subscription_cache(key.0, Some(key.1));
                }
                match api.get_subscription(key.0, key.1).await {
                    Ok(addr) => {
                        entry.insert(addr);
                    }
                    Err(BotLogicError::DataApi {
                        status_code: Some(429),
                        ..
                    }) => break,
                    Err(BotLogicError::DataApi { classification, .. })
                        if classification == "rate_limited" =>
                    {
                        break;
                    }
                    Err(_) => {
                        failed_houses.insert(key);
                        continue;
                    }
                }
            }
            house_key = Some(key);
        } else {
            let Some(source_id) = source_id_for_region(&local.region_id) else {
                continue;
            };
            if failed_regions.contains(source_id) {
                continue;
            }
            if !checked_regions.contains_key(source_id) {
                if approaching_due_window {
                    api.invalidate_region_cache(source_id);
                }
                match api.get_region(source_id).await {
                    Ok(fetched) => {
                        checked_regions.insert(source_id.to_string(), fetched);
                    }
                    Err(BotLogicError::DataApi {
                        status_code: Some(429),
                        ..
                    }) => break,
                    Err(BotLogicError::DataApi { classification, .. })
                        if classification == "rate_limited" =>
                    {
                        break;
                    }
                    Err(_) => {
                        failed_regions.insert(source_id.to_string());
                        continue;
                    }
                }
            }
            region_key = Some(source_id);
        }

        let item_now_utc = now_utc
            + Duration::from_std(tick_started.elapsed()).unwrap_or_else(|_| Duration::zero());
        let ctx = base_ctx.with_now_utc(item_now_utc);

        if !ctx.is_requested_publication_current(
            &local.subscription_id,
            &expected_target,
            user_revision,
        ) {
            continue;
        }

        let house_ref = house_key.and_then(|k| checked_houses.get(&k));
        let region_ref = region_key.and_then(|s| checked_regions.get(s));
        let occurrences = if is_house {
            match house_ref {
                Some(h) => ScheduleReminderPlanner::for_house(local, h, tz, item_now_utc),
                None => Vec::new(),
            }
        } else {
            match region_ref {
                Some(r) => ScheduleReminderPlanner::for_group(local, r, tz, item_now_utc),
                None => Vec::new(),
            }
        };

        let same_as_prev = prev_occurrences_match == Some(true)
            && cache
                .entries
                .get(&local.subscription_id)
                .is_some_and(|prev| occurrences_same_keys(&prev.occurrences, &occurrences));
        let any_currently_due = occurrences.iter().any(|occ| {
            let due = occ.due_at_utc();
            due <= item_now_utc && due >= item_now_utc - max_lateness
        });

        cache.entries.insert(
            local.subscription_id.clone(),
            CachedReminderEntry {
                target: target_fp,
                reminder_minutes: local.reminder_minutes,
                user_revision,
                scoped_epoch,
                fetched_at: std::time::Instant::now(),
                occurrences: occurrences.clone(),
            },
        );

        // If SQLite already observed these exact occurrences and none is due right now,
        // skip the no-op `observe_and_claim_reminder` SQLite write.
        if same_as_prev && !any_currently_due {
            continue;
        }

        let step = process_schedule_reminder(
            &ctx,
            api,
            &ReminderCandidate {
                local,
                house: house_ref,
                house_fresh_this_tick: approaching_due_window,
                occurrences: &occurrences,
                expected_target: &expected_target,
                user_revision,
                publications: &enabled,
            },
            &mut checked_regions,
        )
        .await;

        match step {
            Ok(ReminderStepResult::Sent) => outcome.sent += 1,
            Ok(ReminderStepResult::Retried) => outcome.retried += 1,
            Ok(ReminderStepResult::Released) => outcome.released += 1,
            Ok(ReminderStepResult::None) | Err(_) => {}
        }
    }

    Ok(outcome)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReminderStepResult {
    None,
    Sent,
    Retried,
    Released,
}

#[must_use]
pub fn reminder_target_fingerprint(local: &ChannelSubscriptionState) -> String {
    format!(
        "{}|{}|{}|{}",
        house_outage_target(local),
        local.manual_group_key.as_deref().unwrap_or(""),
        local.group_key.as_deref().unwrap_or(""),
        local.selected_line_id
    )
}

struct ReminderCandidate<'a> {
    local: &'a ChannelSubscriptionState,
    house: Option<&'a DtekDataApiSubscription>,
    house_fresh_this_tick: bool,
    occurrences: &'a [ScheduleReminderOccurrence],
    expected_target: &'a str,
    user_revision: i64,
    publications: &'a [ChannelSubscriptionState],
}

async fn process_schedule_reminder(
    ctx: &PublishContext<'_>,
    api: &dyn DataApiPort,
    candidate: &ReminderCandidate<'_>,
    checked_regions: &mut HashMap<String, DtekDataApiRegionSchedule>,
) -> BotResult<ReminderStepResult> {
    let ReminderCandidate {
        local,
        house,
        house_fresh_this_tick,
        occurrences,
        expected_target,
        user_revision,
        publications,
    } = *candidate;
    if !ctx.is_requested_publication_current(&local.subscription_id, expected_target, user_revision)
        || !supports_schedule_reminders(local)
        || !matches!(local.reminder_minutes, 15 | 30)
    {
        return Ok(ReminderStepResult::None);
    }

    let db_path = ctx.config.state_db_path();
    let target = reminder_target_fingerprint(local);
    let Some(claim) = ctx
        .ports
        .ops_store
        .observe_and_claim_reminder(
            &db_path,
            &local.subscription_id,
            &target,
            occurrences,
            ctx.now_utc,
        )
        .await?
    else {
        return Ok(ReminderStepResult::None);
    };

    let tz = ctx.config.time_zone();
    let use_house_planner = is_data_api_personal_address(local)
        && local
            .manual_group_key
            .as_deref()
            .is_none_or(|m| m.trim().is_empty());
    let latest_result: BotResult<Vec<ScheduleReminderOccurrence>> = if use_house_planner {
        match house {
            Some(h) if data_api_address_matches(local, h) => {
                if house_fresh_this_tick {
                    Ok(ScheduleReminderPlanner::for_house(local, h, tz, ctx.now_utc))
                } else {
                    api.invalidate_subscription_cache(local.owner_user_id, Some(h.id));
                    api.get_subscription(local.owner_user_id, h.id)
                        .await
                        .map(|curr| ScheduleReminderPlanner::for_house(local, &curr, tz, ctx.now_utc))
                }
            }
            _ => Ok(Vec::new()),
        }
    } else {
            let owner_allowed = check_reminder_owner_access(api, local.owner_user_id).await;
            if !owner_allowed {
                Ok(Vec::new())
            } else if let Some(source_id) = source_id_for_region(&local.region_id) {
                if let Some(cached) = checked_regions.get(source_id) {
                    Ok(ScheduleReminderPlanner::for_group(
                        local,
                        cached,
                        tz,
                        ctx.now_utc,
                    ))
                } else {
                    match api.get_region(source_id).await {
                        Ok(fetched) => {
                            let planned = ScheduleReminderPlanner::for_group(
                                local,
                                &fetched,
                                tz,
                                ctx.now_utc,
                            );
                            checked_regions.insert(source_id.to_string(), fetched);
                            Ok(planned)
                        }
                        Err(err) => Err(err),
                    }
                }
            } else {
                Ok(Vec::new())
            }
        };

    let latest = match latest_result {
        Ok(list) => list,
        Err(err) => {
            let _ = ctx
                .ports
                .ops_store
                .retry_reminder(&db_path, &claim, ctx.now_utc)
                .await;
            return Err(err);
        }
    };

    let actual = latest
        .into_iter()
        .find(|occ| occ.event_key() == claim.occurrence.event_key());

    let snap = ctx.state.snapshot();
    let current_sub = snap.subscriptions.get(&local.subscription_id);
    let max_lateness = Duration::seconds(ScheduleReminderPlanner::MAXIMUM_LATENESS_SECS);

    let still_valid = match (actual.as_ref(), current_sub) {
        (Some(occ), Some(curr)) => {
            occ.due_at_utc() <= ctx.now_utc
                && occ.due_at_utc() >= ctx.now_utc - max_lateness
                && occ.start_utc > ctx.now_utc
                && ctx.is_requested_publication_current(
                    &local.subscription_id,
                    expected_target,
                    user_revision,
                )
                && curr.reminder_minutes == claim.occurrence.minutes
                && source_id_for_region(&curr.region_id).is_some()
                && reminder_target_fingerprint(curr) == target
                && curr
                    .reminder_configured_at_utc
                    .is_none_or(|cfg_at| cfg_at <= occ.due_at_utc())
        }
        _ => false,
    };

    let Some(actual) = actual.filter(|_| still_valid) else {
        ctx.ports
            .ops_store
            .retry_reminder(&db_path, &claim, ctx.now_utc)
            .await?;
        return Ok(ReminderStepResult::Released);
    };

    let label = publication_notice_label(local, Some(&actual.group), publications);
    let text =
        build_schedule_reminder_text(&label, actual.start_utc, actual.end_utc, tz, ctx.now_utc);
    let quiet = ctx.state.is_quiet_chat(&local.channel_chat_id, ctx.now_utc);

    let res = ctx
        .ports
        .telegram
        .send_text(
            &ctx.config.bot.bot_token,
            SendTextRequest {
                chat_id: local.channel_chat_id.clone(),
                text,
                lane: SendLane::Background,
                remove_reply_keyboard: false,
                reply_to_message_id: None,
                message_thread_id: local.message_thread_id,
                disable_notification: quiet,
            },
        )
        .await?;

    if res.success && res.message_id.is_some_and(|id| id > 0) {
        ctx.ports
            .ops_store
            .acknowledge_reminder(&db_path, &claim)
            .await?;
        return Ok(ReminderStepResult::Sent);
    }

    if res.is_explicit_rejection {
        ctx.ports
            .ops_store
            .retry_reminder(
                &db_path,
                &claim,
                ctx.now_utc + house_notice_retry_delay(&res),
            )
            .await?;
    }

    if ctx.is_requested_publication_current(&local.subscription_id, expected_target, user_revision)
    {
        let _ = handle_telegram_chat_failure(ctx, local, &res).await?;
    }

    Ok(ReminderStepResult::Retried)
}

async fn check_reminder_owner_access(api: &dyn DataApiPort, owner_user_id: i64) -> bool {
    match api.get_user(owner_user_id).await {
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
