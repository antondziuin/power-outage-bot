//! Scheduled 15/30-minute outage reminders (`ScheduleReminders.cs`).

use futures_util::future::join_all;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::OnceCell;

use chrono::{DateTime, Duration, Utc};

use dtek_core::models::{
    BotDataApiBinding, ChannelSubscriptionState, DtekDataApiRegionSchedule,
    DtekDataApiSubscription, ScheduleReminderOccurrence,
};
use dtek_core::regions::source_id_for_region;
use dtek_core::schedule::ScheduleReminderPlanner;

use crate::error::{BotLogicError, BotResult};
use crate::outage_text::build_schedule_reminder_text;
use crate::ports::{BotPorts, BotRuntimeConfig, DataApiPort, SendLane, SendTextRequest};
use crate::publication::flow::{
    data_api_address_matches, house_notice_retry_delay, house_outage_target,
    interactive_sync_target, is_data_api_personal_address, is_rate_limited, public_address_label,
    publication_notice_label, supports_schedule_reminders,
};
use crate::publication::publish::{
    handle_telegram_chat_failure, ChatCooldownTracker, PublishContext,
};
use crate::state::StateHandle;

// Bound the whole pipeline, including API preflight, while the Telegram
// transport still owns global/chat pacing and the final visibility guard.
const MAX_PARALLEL_CHATS: usize = 4;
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
/// Avoids re-fetching unchanged house/region schedules every 30s when the next scheduled outage
/// is far away, while guaranteeing immediate refresh on any change-feed event
/// (`StateHandle::schedule_change_epoch`), live re-verification within 90s of any reminder's
/// `due_at_utc()`, and a 5-minute safety backstop.
#[derive(Debug, Default)]
pub struct ReminderLoopCache {
    entries: HashMap<String, CachedReminderEntry>,
    // Resume after the throttled subscription for equal deadlines.
    resume_after: Option<String>,
    pause_until: Option<DateTime<Utc>>,
    outstanding: HashMap<String, DateTime<Utc>>,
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
        *self = Self::default();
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
    pub failed: usize,
    pub expired: usize,
    pub uncertain: usize,
    pub rate_limited: usize,
}

fn data_api_backoff(err: &BotLogicError) -> Option<Duration> {
    match err {
        BotLogicError::DataApi {
            status_code,
            classification,
            retry_after_secs,
            ..
        } if *status_code == Some(429) || classification == "rate_limited" => Some(
            Duration::seconds(retry_after_secs.unwrap_or(30).clamp(1, 86_400) as i64),
        ),
        _ => None,
    }
}

fn tick_now(start: DateTime<Utc>, timer: Instant) -> DateTime<Utc> {
    start + Duration::from_std(timer.elapsed()).unwrap_or_default()
}

impl ReminderLoopCache {
    fn order_by_deadline(&self, eligible: &mut [&ChannelSubscriptionState], now: DateTime<Utc>) {
        let oldest = now - Duration::seconds(ScheduleReminderPlanner::MAXIMUM_LATENESS_SECS);
        let approach = now + Duration::seconds(REMINDER_LIVE_APPROACH_WINDOW_SECS);
        eligible.sort_by_cached_key(|sub| {
            let id = &sub.subscription_id;
            let due = self
                .entries
                .get(id)
                .and_then(|entry| {
                    entry
                        .occurrences
                        .iter()
                        .map(ScheduleReminderOccurrence::due_at_utc)
                        .filter(|due| *due >= oldest && *due <= approach)
                        .min()
                })
                .unwrap_or(DateTime::<Utc>::MAX_UTC);
            let already_visited = self.resume_after.as_ref().is_some_and(|last| id <= last);
            (due, already_visited, id.clone())
        });
    }

    fn throttle(&mut self, id: &str, until: DateTime<Utc>) {
        self.resume_after = Some(id.to_owned());
        self.pause_until = Some(self.pause_until.map_or(until, |old| old.max(until)));
    }
}

async fn preflight<T>(call: impl std::future::Future<Output = BotResult<T>>) -> BotResult<T> {
    tokio::time::timeout(std::time::Duration::from_secs(5), call)
        .await
        .unwrap_or_else(|_| {
            Err(BotLogicError::DataApi {
                classification: "timeout".into(),
                status_code: None,
                retry_after_secs: None,
                message: "Reminder lookup timed out".into(),
            })
        })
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
/// 30-second ticks without sacrificing reminder timing or schedule freshness.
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

    crate::publication::health::reminder_tick_started();
    let tick_started = Instant::now();
    let enabled = state.enabled_subscriptions_snapshot();
    let mut eligible: Vec<&ChannelSubscriptionState> = enabled
        .iter()
        .filter(|sub| {
            matches!(sub.reminder_minutes, 15 | 30)
                && supports_schedule_reminders(sub)
                && source_id_for_region(&sub.region_id).is_some()
        })
        .collect();
    if eligible.is_empty() {
        cache.clear();
        return Ok(outcome);
    }
    let eligible_ids: HashSet<&str> = eligible
        .iter()
        .map(|s| s.subscription_id.as_str())
        .collect();
    cache
        .entries
        .retain(|id, _| eligible_ids.contains(id.as_str()));

    let max_lateness = Duration::seconds(ScheduleReminderPlanner::MAXIMUM_LATENESS_SECS);
    // Register the entire known backlog before any 429 can stop the loop. A
    // terminal occurrence is removed from this cache after processing.
    for local in &eligible {
        let id = &local.subscription_id;
        if let Some(cached) = cache.entries.get(id) {
            if cached.target != reminder_target_fingerprint(local)
                || cached.reminder_minutes != local.reminder_minutes
            {
                cache.outstanding.remove(id);
                continue;
            }
            if let Some(due) = cached
                .occurrences
                .iter()
                .map(ScheduleReminderOccurrence::due_at_utc)
                .filter(|due| *due <= now_utc && *due >= now_utc - max_lateness)
                .min()
            {
                cache.outstanding.insert(id.clone(), due + max_lateness);
            }
        }
    }
    cache.outstanding.retain(|id, deadline| {
        if !eligible_ids.contains(id.as_str()) {
            return false;
        }
        if *deadline < now_utc {
            outcome.expired += 1;
            crate::publication::health::reminder_missed();
            return false;
        }
        true
    });
    if cache.pause_until.is_some_and(|until| until > now_utc) {
        if outcome.expired > 0 {
            tracing::warn!(
                expired = outcome.expired,
                "Reminder deadlines expired during backoff"
            );
        }
        return Ok(outcome);
    }
    cache.order_by_deadline(&mut eligible, now_utc);
    cache.pause_until = None;
    cache.resume_after = None;

    let db_path = config.state_db_path();
    let bot_id = state.bot_user_id().unwrap_or(0);
    let routing_snap = state.data_api_routing_snapshot();
    let fallback_bindings = if routing_snap.saved_bindings.is_empty() {
        Some(ports.data_api_store.get_bindings(&db_path, bot_id).await?)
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
    let lookups = ReminderLookups::default();
    let tick = ReminderTick {
        base_ctx,
        api,
        tick_started,
        bot_id,
        bindings,
        enabled: &enabled,
        lookups: &lookups,
    };
    for batch in reminder_batches(&eligible, MAX_PARALLEL_CHATS) {
        let mut jobs = Vec::with_capacity(batch.len());
        for local in batch {
            let id = &local.subscription_id;
            let mut single = ReminderLoopCache::new();
            if let Some(row) = cache.entries.remove(id) {
                single.entries.insert(id.clone(), row);
            }
            if let Some(deadline) = cache.outstanding.remove(id) {
                single.outstanding.insert(id.clone(), deadline);
            }
            jobs.push(run_reminder_candidate(&tick, local, single));
        }
        // Settle all in-flight claims even on cancellation or a rate limit.
        // No further batch can start once a provider has requested backoff.
        for result in join_all(jobs).await {
            let (mut single, item) = result?;
            cache.entries.extend(single.entries);
            cache.outstanding.extend(single.outstanding);
            if let (Some(id), Some(until)) = (single.resume_after.take(), single.pause_until) {
                cache.throttle(&id, until);
            }
            outcome.checked += item.checked;
            outcome.sent += item.sent;
            outcome.retried += item.retried;
            outcome.released += item.released;
            outcome.failed += item.failed;
            outcome.expired += item.expired;
            outcome.uncertain += item.uncertain;
            outcome.rate_limited += item.rate_limited;
        }
        if cache.pause_until.is_some() {
            break;
        }
    }
    if outcome.failed + outcome.expired + outcome.uncertain + outcome.rate_limited > 0 {
        tracing::warn!(
            failed = outcome.failed,
            expired = outcome.expired,
            uncertain = outcome.uncertain,
            rate_limited = outcome.rate_limited,
            checked = outcome.checked,
            sent = outcome.sent,
            "Reminder tick exceptions"
        );
    }
    Ok(outcome)
}

fn reminder_batches<'a>(
    sorted: &[&'a ChannelSubscriptionState],
    width: usize,
) -> Vec<Vec<&'a ChannelSubscriptionState>> {
    // Keep a deadline-ordered head for each chat. Later topics in a chat
    // cannot overlap the first, nor can a large channel occupy all slots.
    let mut chats = HashMap::<_, VecDeque<usize>>::new();
    for (pos, sub) in sorted.iter().enumerate() {
        chats
            .entry(sub.channel_chat_id.to_ascii_lowercase())
            .or_default()
            .push_back(pos);
    }
    let mut ready = std::collections::BTreeMap::new();
    for mut queue in chats.into_values() {
        if let Some(pos) = queue.pop_front() {
            ready.insert(pos, queue);
        }
    }
    let mut batches = Vec::new();
    while !ready.is_empty() {
        let mut batch = Vec::new();
        let mut next = Vec::new();
        for _ in 0..width.max(1) {
            let Some((pos, mut queue)) = ready.pop_first() else {
                break;
            };
            batch.push(sorted[pos]);
            if let Some(later) = queue.pop_front() {
                next.push((later, queue));
            }
        }
        ready.extend(next);
        batches.push(batch);
    }
    batches
}

type LookupMap<K, V> = parking_lot::Mutex<HashMap<K, Arc<OnceCell<BotResult<Arc<V>>>>>>;
type Epoch = (u64, u64, u64);

#[derive(Default)]
struct ReminderLookups {
    regions: LookupMap<(&'static str, Epoch), DtekDataApiRegionSchedule>,
    houses: LookupMap<(i64, i64, Epoch), DtekDataApiSubscription>,
}

// Only briefly lock the map, never the network operation. Errors are cached
// for this tick too, so a 429 cannot generate retries from sibling chats.
async fn lookup_once<K, V>(
    map: &LookupMap<K, V>,
    key: K,
    call: impl std::future::Future<Output = BotResult<V>>,
) -> BotResult<Arc<V>>
where
    K: Eq + std::hash::Hash,
{
    let cell = map.lock().entry(key).or_default().clone();
    match cell
        .get_or_init(|| async { preflight(call).await.map(Arc::new) })
        .await
    {
        Ok(value) => Ok(Arc::clone(value)),
        Err(err) if err.is_cancelled() => Err(BotLogicError::Cancelled),
        Err(err) => Err(BotLogicError::DataApi {
            classification: if data_api_backoff(err).is_some() {
                "rate_limited"
            } else {
                "lookup"
            }
            .into(),
            status_code: None,
            retry_after_secs: data_api_backoff(err).map(|d| d.num_seconds() as u64),
            message: "Reminder lookup failed".into(),
        }),
    }
}

struct ReminderTick<'a> {
    base_ctx: PublishContext<'a>,
    api: &'a dyn DataApiPort,
    tick_started: Instant,
    bot_id: i64,
    bindings: &'a HashMap<String, BotDataApiBinding>,
    enabled: &'a [ChannelSubscriptionState],
    lookups: &'a ReminderLookups,
}

async fn run_reminder_candidate(
    tick: &ReminderTick<'_>,
    local: &ChannelSubscriptionState,
    mut cache: ReminderLoopCache,
) -> BotResult<(ReminderLoopCache, ScheduleReminderTickOutcome)> {
    let ReminderTick {
        base_ctx,
        api,
        tick_started,
        bot_id,
        bindings,
        enabled,
        lookups,
    } = *tick;
    let now_utc = base_ctx.now_utc;
    let state = base_ctx.state;
    let mut outcome = ScheduleReminderTickOutcome {
        checked: 1,
        ..Default::default()
    };
    let max_lateness = Duration::seconds(ScheduleReminderPlanner::MAXIMUM_LATENESS_SECS);
    let tz = base_ctx.config.time_zone();
    let approach_window = Duration::seconds(REMINDER_LIVE_APPROACH_WINDOW_SECS);

    let expected_target = interactive_sync_target(local);
    let target_fp = reminder_target_fingerprint(local);
    let user_revision = state.data_api_user_revision(local.owner_user_id);
    let item_now_utc = tick_now(now_utc, tick_started);

    let is_house = is_data_api_personal_address(local)
        && local
            .manual_group_key
            .as_deref()
            .is_none_or(|m| m.trim().is_empty());
    let Some(source_id) = source_id_for_region(&local.region_id) else {
        return Ok((cache, outcome));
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
            return Ok((cache, outcome));
        }
        if cached.target == target_fp && cached.reminder_minutes == local.reminder_minutes {
            prev_occurrences_match = Some(true);
        }
    }

    let mut house = None;
    let mut region = None;
    let lookup = if is_house {
        let Some(binding) = binding_opt else {
            return Ok((cache, outcome));
        };
        if binding.bot_id != bot_id || binding.telegram_user_id != local.owner_user_id {
            return Ok((cache, outcome));
        }
        let key = (
            local.owner_user_id,
            binding.user_subscription_id,
            scoped_epoch,
        );
        lookup_once(&lookups.houses, key, async {
            if approaching_due_window {
                api.invalidate_subscription_cache(key.0, Some(key.1));
            }
            api.get_subscription(key.0, key.1).await
        })
        .await
        .map(|row| house = Some(row))
    } else {
        lookup_once(&lookups.regions, (source_id, scoped_epoch), async {
            if approaching_due_window {
                api.invalidate_region_cache(source_id);
            }
            api.get_region(source_id).await
        })
        .await
        .map(|row| region = Some(row))
    };
    if let Err(err) = lookup {
        if err.is_cancelled() {
            return Err(err);
        }
        if let Some(delay) = data_api_backoff(&err) {
            outcome.rate_limited += 1;
            cache.throttle(
                &local.subscription_id,
                tick_now(now_utc, tick_started) + delay,
            );
        } else {
            outcome.failed += 1;
        }
        return Ok((cache, outcome));
    }

    let item_now_utc = tick_now(now_utc, tick_started);
    let ctx = base_ctx.with_now_utc(item_now_utc);

    if !ctx.is_requested_publication_current(
        &local.subscription_id,
        &expected_target,
        user_revision,
    ) {
        return Ok((cache, outcome));
    }

    let house_ref = house.as_deref();
    let region_ref = region.as_deref();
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

    if !any_currently_due
        && cache
            .outstanding
            .remove(&local.subscription_id)
            .is_some_and(|deadline| deadline < item_now_utc)
    {
        crate::publication::health::reminder_missed();
        outcome.expired += 1;
    }

    // If SQLite already observed these exact occurrences and none is due right now,
    // skip the no-op `observe_and_claim_reminder` SQLite write.
    if same_as_prev && !any_currently_due {
        return Ok((cache, outcome));
    }

    if let Some(due) = occurrences
        .iter()
        .map(ScheduleReminderOccurrence::due_at_utc)
        .find(|due| *due <= item_now_utc && *due >= item_now_utc - max_lateness)
    {
        cache
            .outstanding
            .insert(local.subscription_id.clone(), due + max_lateness);
    }
    let step = process_schedule_reminder(
        &ctx,
        api,
        &ReminderCandidate {
            local,
            region: region_ref,
            house: house_ref,
            house_fresh_this_tick: approaching_due_window,
            occurrences: &occurrences,
            expected_target: &expected_target,
            user_revision,
            publications: enabled,
            clock: (now_utc, tick_started),
            scoped_epoch,
            address_id: binding_opt.and_then(|binding| binding.address_id.as_deref()),
        },
    )
    .await;

    match step {
        Ok(ReminderStepResult::Retried) => outcome.retried += 1,
        Ok(ReminderStepResult::Throttled(until)) => {
            outcome.rate_limited += 1;
            cache.throttle(&local.subscription_id, until);
            return Ok((cache, outcome));
        }
        Err(err) if err.is_cancelled() => return Err(err),
        Err(err) => {
            if let Some(delay) = data_api_backoff(&err) {
                outcome.rate_limited += 1;
                cache.throttle(
                    &local.subscription_id,
                    tick_now(now_utc, tick_started) + delay,
                );
                return Ok((cache, outcome));
            }
            outcome.failed += 1;
            tracing::warn!(
                error_type = err.kind_name(),
                "Reminder preflight or storage failed"
            );
        }
        Ok(done) => {
            cache.outstanding.remove(&local.subscription_id);
            if matches!(
                done,
                ReminderStepResult::Sent
                    | ReminderStepResult::Uncertain
                    | ReminderStepResult::Expired
            ) {
                if let Some(cached) = cache.entries.get_mut(&local.subscription_id) {
                    cached
                        .occurrences
                        .retain(|occ| occ.due_at_utc() > item_now_utc);
                }
            }
            match done {
                ReminderStepResult::Sent => outcome.sent += 1,
                ReminderStepResult::Released => outcome.released += 1,
                ReminderStepResult::Expired => {
                    crate::publication::health::reminder_missed();
                    outcome.expired += 1;
                }
                ReminderStepResult::Uncertain => outcome.uncertain += 1,
                _ => {}
            }
        }
    }
    Ok((cache, outcome))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReminderStepResult {
    None,
    Sent,
    Retried,
    Released,
    Expired,
    Uncertain,
    Throttled(DateTime<Utc>),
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
    region: Option<&'a DtekDataApiRegionSchedule>,
    house_fresh_this_tick: bool,
    occurrences: &'a [ScheduleReminderOccurrence],
    expected_target: &'a str,
    user_revision: i64,
    publications: &'a [ChannelSubscriptionState],
    clock: (DateTime<Utc>, Instant),
    scoped_epoch: (u64, u64, u64),
    address_id: Option<&'a str>,
}

async fn process_schedule_reminder(
    ctx: &PublishContext<'_>,
    api: &dyn DataApiPort,
    candidate: &ReminderCandidate<'_>,
) -> BotResult<ReminderStepResult> {
    let ReminderCandidate {
        local,
        house,
        region,
        house_fresh_this_tick,
        occurrences,
        expected_target,
        user_revision,
        publications,
        clock,
        scoped_epoch,
        address_id,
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
                    Ok(ScheduleReminderPlanner::for_house(
                        local,
                        h,
                        tz,
                        ctx.now_utc,
                    ))
                } else {
                    api.invalidate_subscription_cache(local.owner_user_id, Some(h.id));
                    preflight(api.get_subscription(local.owner_user_id, h.id))
                        .await
                        .map(|curr| {
                            ScheduleReminderPlanner::for_house(local, &curr, tz, ctx.now_utc)
                        })
                }
            }
            _ => Ok(Vec::new()),
        }
    } else {
        match check_reminder_owner_access(api, local.owner_user_id).await {
            Err(err) => Err(err),
            Ok(false) => Ok(Vec::new()),
            Ok(true) => Ok(region
                .map(|region| ScheduleReminderPlanner::for_group(local, region, tz, ctx.now_utc))
                .unwrap_or_default()),
        }
    };

    let now = || tick_now(clock.0, clock.1);
    let latest = match latest_result {
        Ok(list) => list,
        Err(err) => {
            let retry = now() + data_api_backoff(&err).unwrap_or_default();
            if let Err(release) = ctx
                .ports
                .ops_store
                .retry_reminder(&db_path, &claim, retry)
                .await
            {
                tracing::warn!(
                    error_type = release.kind_name(),
                    "Reminder claim release failed"
                );
            }
            return Err(err);
        }
    };

    let actual = latest
        .into_iter()
        .find(|occ| occ.event_key() == claim.occurrence.event_key());

    let deadline = claim.occurrence.due_at_utc()
        + Duration::seconds(ScheduleReminderPlanner::MAXIMUM_LATENESS_SECS);
    let release = || async {
        let at = now();
        ctx.ports
            .ops_store
            .retry_reminder(&db_path, &claim, at)
            .await?;
        Ok(if at > deadline {
            ReminderStepResult::Expired
        } else {
            ReminderStepResult::Released
        })
    };
    let (Some(actual), Some(current), Some(source_id)) = (
        actual,
        ctx.state
            .latest_subscription_for_publish(&local.subscription_id),
        source_id_for_region(&local.region_id),
    ) else {
        return release().await;
    };
    let visible = public_address_label(&current);
    let can_send = || {
        let at = now();
        at <= deadline
            && at >= actual.due_at_utc()
            && at < actual.start_utc
            && ctx
                .state
                .scoped_reminder_epoch(source_id, use_house_planner, address_id)
                == scoped_epoch
            && ctx.is_requested_publication_current(
                &local.subscription_id,
                expected_target,
                user_revision,
            )
            && ctx
                .state
                .latest_subscription_for_publish(&local.subscription_id)
                .is_some_and(|curr| {
                    curr.reminder_minutes == claim.occurrence.minutes
                        && reminder_target_fingerprint(&curr) == target
                        && public_address_label(&curr) == visible
                        && curr
                            .reminder_configured_at_utc
                            .is_none_or(|cfg_at| cfg_at <= actual.due_at_utc())
                })
    };
    if !can_send() {
        return release().await;
    }
    if !ctx
        .ports
        .ops_store
        .mark_reminder_sending(&db_path, &claim, now())
        .await?
    {
        return Ok(if now() > deadline {
            ReminderStepResult::Expired
        } else {
            ReminderStepResult::Released
        });
    }
    let at = now();
    let label = publication_notice_label(&current, Some(&actual.group), publications);
    let text = build_schedule_reminder_text(&label, actual.start_utc, actual.end_utc, tz, at);
    let quiet = ctx.state.is_quiet_chat(&current.channel_chat_id, at);
    let res = match ctx
        .ports
        .telegram
        .send_publication_text(
            &ctx.config.bot.bot_token,
            SendTextRequest {
                chat_id: current.channel_chat_id.clone(),
                text,
                lane: SendLane::Background,
                remove_reply_keyboard: false,
                reply_to_message_id: None,
                message_thread_id: current.message_thread_id,
                disable_notification: quiet,
            },
            &can_send,
        )
        .await
    {
        Ok(res) => res,
        Err(err) if err.is_cancelled() => return Err(err),
        Err(err) => {
            tracing::warn!(
                error_type = err.kind_name(),
                "Telegram reminder result unknown"
            );
            return Ok(ReminderStepResult::Uncertain);
        }
    };
    if res.status_code == Some(409) && res.error_text.as_deref() == Some("publication_superseded") {
        return release().await;
    }

    if res.success && res.message_id.is_some_and(|id| id > 0) {
        ctx.ports
            .ops_store
            .acknowledge_reminder(&db_path, &claim)
            .await?;
        return Ok(ReminderStepResult::Sent);
    }

    let finished = now();
    let retry = finished + house_notice_retry_delay(&res);
    if is_rate_limited(&res) {
        ctx.cooldowns
            .start_cooldown(&local.channel_chat_id, &res, finished, None)
            .await;
        // A failed SQLite release must not hide a Telegram 429 and let the
        // remainder of this tick continue hitting the same limit.
        if res.is_explicit_rejection {
            if let Err(err) = ctx
                .ports
                .ops_store
                .retry_reminder(&db_path, &claim, retry)
                .await
            {
                if err.is_cancelled() {
                    return Err(err);
                }
                tracing::warn!(
                    error_type = err.kind_name(),
                    "Reminder backoff persistence failed"
                );
            }
        }
        return Ok(ReminderStepResult::Throttled(retry));
    }
    if res.is_explicit_rejection {
        ctx.ports
            .ops_store
            .retry_reminder(&db_path, &claim, retry)
            .await?;
    }

    if ctx.is_requested_publication_current(&local.subscription_id, expected_target, user_revision)
    {
        let _ = handle_telegram_chat_failure(ctx, local, &res).await?;
    }

    if !res.is_explicit_rejection {
        Ok(ReminderStepResult::Uncertain)
    } else {
        Ok(ReminderStepResult::Retried)
    }
}

async fn check_reminder_owner_access(api: &dyn DataApiPort, owner_user_id: i64) -> BotResult<bool> {
    match preflight(api.get_user(owner_user_id)).await {
        Ok(owner) => Ok(owner.enabled
            && owner
                .telegram_blocked_at
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())),
        Err(BotLogicError::DataApi {
            status_code: Some(404),
            ..
        }) => Ok(true),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::BotRuntimeState;
    use crate::test_doubles::{MockBotHarness, MockDataApiError};

    fn subscription(id: &str) -> ChannelSubscriptionState {
        ChannelSubscriptionState {
            subscription_id: id.into(),
            enabled: true,
            reminder_minutes: 15,
            region_id: "kyiv".into(),
            manual_group_key: Some("GPV1.1".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn parallel_reminders_bound_concurrency_and_serialize_topics() {
        use std::cell::Cell;
        let mut subs = ["a", "b", "c", "d", "e", "f", "g", "h"].map(subscription);
        for (n, sub) in subs.iter_mut().enumerate() {
            sub.channel_chat_id = format!("-{}", n / 2);
            sub.message_thread_id = Some(n as i32 + 1);
        }
        let ordered: Vec<_> = subs.iter().collect();
        for (width, expected_rounds) in [(1, 8), (MAX_PARALLEL_CHATS, 2)] {
            let rounds = reminder_batches(&ordered, width);
            assert_eq!(rounds.len(), expected_rounds);
            let active = Cell::new(0);
            let peak = Cell::new(0);
            let mut processed = HashSet::new();
            for round in rounds {
                let mut chats = HashSet::new();
                for sub in &round {
                    assert!(chats.insert(&sub.channel_chat_id));
                    assert!(processed.insert(&sub.subscription_id));
                }
                join_all(round.into_iter().map(|_| async {
                    active.set(active.get() + 1);
                    peak.set(peak.get().max(active.get()));
                    tokio::task::yield_now().await;
                    active.set(active.get() - 1);
                }))
                .await;
            }
            assert_eq!(peak.get(), width);
            assert_eq!(processed.len(), subs.len());
        }
    }

    #[tokio::test]
    async fn parallel_chats_share_preflight_even_on_failure() {
        let map = LookupMap::default();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let replies = join_all((0..4).map(|_| {
            lookup_once(&map, "region", async {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::task::yield_now().await;
                Err::<(), _>(BotLogicError::DataApi {
                    classification: "rate_limited".into(),
                    status_code: Some(429),
                    retry_after_secs: Some(90),
                    message: String::new(),
                })
            })
        }))
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(replies
            .iter()
            .all(|r| r.as_ref().err().and_then(data_api_backoff) == Some(Duration::seconds(90))));
    }

    #[test]
    fn deadline_order_rotates_equal_reminders_after_429() {
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let mut cache = ReminderLoopCache::new();
        let subs = ["a", "b", "c", "d"].map(subscription);
        for (index, delay) in [0, 0, -30, 240].into_iter().enumerate() {
            let sub = &subs[index];
            cache.entries.insert(
                sub.subscription_id.clone(),
                CachedReminderEntry {
                    target: reminder_target_fingerprint(sub),
                    reminder_minutes: 15,
                    user_revision: 0,
                    scoped_epoch: (0, 0, 0),
                    fetched_at: Instant::now(),
                    occurrences: vec![ScheduleReminderOccurrence {
                        group: "GPV1.1".into(),
                        start_utc: now + Duration::minutes(15) + Duration::seconds(delay),
                        end_utc: now + Duration::hours(1),
                        minutes: 15,
                    }],
                },
            );
        }
        cache.throttle("a", now);
        let mut ordered: Vec<_> = subs.iter().collect();
        cache.order_by_deadline(&mut ordered, now);
        assert_eq!(
            ordered
                .iter()
                .map(|s| s.subscription_id.as_str())
                .collect::<Vec<_>>(),
            ["c", "b", "a", "d"]
        );
    }

    #[tokio::test]
    async fn reminder_tick_honors_api_retry_after_and_reports_missed_deadline_once() -> BotResult<()>
    {
        let harness = MockBotHarness::new();
        let ports = harness.ports();
        let mut cfg = BotRuntimeConfig::default();
        cfg.bot.enabled = true;
        cfg.bot.bot_token = "mock".into();
        cfg.data_api.enabled = true;
        cfg.data_api.base_url = "https://example.test".into();
        cfg.data_api.service_token = "mock".into();
        let (mut runtime, state) = BotRuntimeState::new();
        runtime
            .persistent
            .subscriptions
            .insert("a".into(), subscription("a"));
        runtime.publish_snapshot();
        *harness.data_api.region_error.lock() = Some(MockDataApiError {
            classification: "rate_limited".into(),
            status_code: Some(429),
            retry_after_secs: Some(120),
            message: "slow down".into(),
        });
        let now = DateTime::<Utc>::UNIX_EPOCH;
        let mut cache = ReminderLoopCache::new();
        let cooldowns = ChatCooldownTracker::new();
        let first = run_schedule_reminder_tick_with_cache(
            &ports, &state, &cfg, &cooldowns, &mut cache, now,
        )
        .await?;
        assert_eq!(first.rate_limited, 1);
        cache
            .outstanding
            .insert("a".into(), now + Duration::seconds(90));
        for (seconds, expired) in [(30, 0), (91, 1), (105, 0)] {
            let tick = run_schedule_reminder_tick_with_cache(
                &ports,
                &state,
                &cfg,
                &cooldowns,
                &mut cache,
                now + Duration::seconds(seconds),
            )
            .await?;
            assert_eq!((tick.checked, tick.expired), (0, expired));
        }
        assert_eq!(harness.data_api.get_region_calls.lock().len(), 1);
        assert!(harness.telegram.recorded_calls().is_empty());
        Ok(())
    }
}
