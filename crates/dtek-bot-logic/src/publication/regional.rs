//! Fast regional schedule watch, bounded fan-out passes, per-chat rate pacing (3s spacing,
//! 12 sends/min), delivery metric snapshots, and Data API change-feed hint dispatchers
//! (`RegionalPublication.cs`, `RegionalChangeHints.cs`, `AddressChangeHints.cs`, `DeliveryMetrics.cs`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde_json::Value;

use dtek_core::comparers::ordinal_ignore_case_eq;
use dtek_core::display::ScheduleCaptionBuilder;
use dtek_core::models::{
    ChannelSubscriptionState, DataApiSnapshotObservation, DtekDataApiSubscription,
    DtekRegionSnapshot, ScheduleDeliveryMetric,
};
use dtek_core::regions::source_id_for_region;
use dtek_core::schedule::{
    RegionalScheduleSignature, RegionalScheduleWatch, RegionalWatchObservation,
    RegionalWatchObservationKind,
};

use crate::error::BotResult;
use crate::fingerprints::sha256_lower;
use crate::outage_text::is_no_outages_notice_content_hash;
use crate::parsing::resolve_history_notification_decision;
use crate::ports::{BotPorts, BotRuntimeConfig, SendLane, SendTextRequest};
use crate::publication::flow::{
    append_daily_change_history_entry, build_schedule_change_notification,
    data_api_address_matches, data_api_region_to_legacy_snapshot,
    delivery_source_key,
    filter_meaningful_schedule_change_details, has_schedule_image_template_changed,
    interactive_sync_target, is_data_api_personal_address, is_mykolaiv_schedule_source,
    is_rate_limited, publication_notice_label, read_schedule_version_stamp,
    resolve_preferred_schedule_message_id, resolve_schedule_hash, resolve_target_day_epochs,
    ChangeHistoryInput, ScheduleChangeNotificationInput,
};
use crate::publication::house_outages::{
    process_house_outage_notification, HouseOutageCoordinator,
};
use crate::publication::publish::{
    handle_telegram_chat_failure, publish_all_groups_today_and_tomorrow,
    publish_today_and_tomorrow, ChatCooldownTracker, PublishContext, PublishDayOptions,
    RegionalQuotaHook,
};
use crate::publication::source_sync::{sync_subscription_batch, ConfirmedRegularPublication};
use crate::state::{StateCommand, StateHandle};

/// Minimum spacing between regional fan-out sends to the same chat (`RegionalPublication.cs:21`).
pub const REGIONAL_CHAT_SEND_SPACING: Duration = Duration::seconds(3);
/// Maximum regional fan-out sends per chat per rolling 60-second window (`RegionalPublication.cs:22`).
pub const REGIONAL_CHAT_SENDS_PER_MINUTE: usize = 12;
const REGIONAL_PROBE_MAX_BACKOFF_SECS: i64 = 10 * 60;
const REGIONAL_KEY_REFRESH_SECS: i64 = 10;

/// Input snapshot observation passed to [`RegionalWatchCoordinator::observe_regional_probe_result`].
#[derive(Debug, Clone, Copy)]
pub struct RegionalProbeObservation<'a> {
    pub key: &'a str,
    pub snapshot: &'a DtekRegionSnapshot,
    pub now_utc: DateTime<Utc>,
    pub reconcile_hint: bool,
}

/// Pushed Data API house-outage change hint passed to
/// [`RegionalWatchCoordinator::publish_address_house_change_hint`].
#[derive(Debug, Clone, Copy)]
pub struct AddressHouseChangeHint<'a> {
    pub address_id: &'a str,
    pub event_id: i64,
    pub now_utc: DateTime<Utc>,
}

/// Confirmation captured by the latest regular sync turn for one subscription.
#[derive(Debug, Clone)]
pub struct RegularPublicationConfirmation {
    pub target: String,
    pub owner_revision: i64,
    pub group_key: String,
    pub use_api: bool,
    pub data_obtained_at_utc: DateTime<Utc>,
    pub source_updated_at: Option<DateTime<Utc>>,
}

/// Probed copy of a regional schedule held atomically by a pass.
#[derive(Debug, Clone)]
pub struct RegionalPassData {
    pub schedule_json: String,
    pub source_updated_at: Option<DateTime<Utc>>,
    pub signature: RegionalScheduleSignature,
    pub api_snapshot: Option<DataApiSnapshotObservation>,
}

/// Maximum retry attempts per subscription inside a single regional pass before marking failed.
const MAX_REGIONAL_ITEM_RETRIES: u8 = 3;

/// One queued recipient in a [`RegionalPublicationPass`].
#[derive(Debug, Clone)]
pub struct RegionalPassItem {
    pub subscription_id: String,
    pub not_before_utc: DateTime<Utc>,
    pub retry_regular_turn: bool,
    pub attempts: u8,
}

/// Per-route probe state (`RegionalProbeState`).
#[derive(Debug, Clone)]
pub struct RegionalProbeState {
    pub region_id: String,
    pub use_api: bool,
    pub source_url: String,
    pub affiliation: Option<String>,
    pub include_city: bool,
    pub interval: Duration,
    pub next_due_utc: DateTime<Utc>,
    pub failure_backoff: Duration,
    pub newest_source_updated_at: Option<DateTime<Utc>>,
    pub suppressed_metric_fingerprint: Option<String>,
    pub newest_api_snapshot_id: i64,
    pub reconciled_hint_snapshot_id: i64,
    pub reconciled_hint_fingerprint: Option<String>,
    pub last_observed_schedule_json: Option<String>,
}

/// Active fan-out pass for a detected regional schedule change.
#[derive(Debug, Clone)]
pub struct RegionalPublicationPass {
    pub key: String,
    pub region_id: String,
    pub use_api: bool,
    pub detected_at_utc: DateTime<Utc>,
    pub data: RegionalPassData,
    pub queue: VecDeque<RegionalPassItem>,
    pub expected_count: usize,
    pub published: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub throttled: usize,
    pub superseded: usize,
    pub skipped: HashMap<String, usize>,
    pub first_published_utc: Option<DateTime<Utc>>,
    pub last_published_utc: Option<DateTime<Utc>>,
    pub confirm_cold_recipients: bool,
    pub unchanged_groups: HashMap<String, HashMap<String, String>>,
    pub update_id: String,
}

impl RegionalPublicationPass {
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.data.signature.fingerprint
    }

    pub fn record_skip(&mut self, reason: &str) {
        *self.skipped.entry(reason.to_string()).or_insert(0) += 1;
    }

    /// Converts the pass's current counters into a [`ScheduleDeliveryMetric`] snapshot.
    #[must_use]
    pub fn to_delivery_metric(
        &self,
        source_name: &str,
        status: &str,
        finished_at_utc: Option<DateTime<Utc>>,
    ) -> ScheduleDeliveryMetric {
        let first_ms = self
            .first_published_utc
            .map(|t| (t - self.detected_at_utc).num_milliseconds().max(0) as f64);
        let worst_ms = self
            .last_published_utc
            .map(|t| (t - self.detected_at_utc).num_milliseconds().max(0) as f64);
        ScheduleDeliveryMetric {
            source_key: delivery_source_key(&self.region_id),
            source_name: source_name.to_string(),
            update_id: self.update_id.clone(),
            detected_at_utc: self.detected_at_utc,
            source_updated_at_utc: self.data.source_updated_at,
            data_api_snapshot_id: self.data.api_snapshot.as_ref().map(|s| s.snapshot_id),
            data_api_observed_at_utc: self
                .data
                .api_snapshot
                .as_ref()
                .and_then(|s| s.observed_at_utc),
            finished_at_utc,
            status: status.to_string(),
            expected: self.expected_count as i32,
            delivered: self.published as i32,
            unchanged: self.unchanged as i32,
            failed: self.failed as i32,
            superseded: self.superseded as i32,
            excluded: 0,
            first_delivery_milliseconds: first_ms,
            worst_delivery_milliseconds: worst_ms,
            worst_queue_wait_milliseconds: None,
            stage_milliseconds: BTreeMap::new(),
        }
    }
}

/// Outcome of one candidate processed inside a regional fan-out slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionalCandidateOutcome {
    Published,
    Unchanged,
    Superseded,
    Throttled,
    Failed,
    FailedPermanent,
}

/// Shared rolling per-chat send timestamp tracker enforcing 3s spacing & 12 sends/min.
#[derive(Debug, Default)]
struct PerChatQuotaTracker {
    chat_sends: Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>,
}

impl PerChatQuotaTracker {
    fn is_at_minute_limit(&self, chat_id: &str, now_utc: DateTime<Utc>) -> bool {
        let mut map = self.chat_sends.lock();
        let Some(sends) = map.get_mut(chat_id) else {
            return false;
        };
        while sends
            .front()
            .is_some_and(|&ts| now_utc - ts >= Duration::minutes(1))
        {
            sends.pop_front();
        }
        sends.len() >= REGIONAL_CHAT_SENDS_PER_MINUTE
    }

    fn record_send(&self, chat_id: &str, now_utc: DateTime<Utc>) {
        let mut map = self.chat_sends.lock();
        map.entry(chat_id.to_string())
            .or_default()
            .push_back(now_utc);
    }

    fn try_get_delay(
        &self,
        chat_id: &str,
        cooldowns: &ChatCooldownTracker,
        now_utc: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let mut not_before = now_utc;
        if let Some(cd) = cooldowns.cooldown_until(chat_id, now_utc) {
            if cd > not_before {
                not_before = cd;
            }
        }
        let mut map = self.chat_sends.lock();
        if let Some(sends) = map.get_mut(chat_id) {
            while sends
                .front()
                .is_some_and(|&ts| now_utc - ts >= Duration::minutes(1))
            {
                sends.pop_front();
            }
            if sends.len() >= REGIONAL_CHAT_SENDS_PER_MINUTE {
                if let Some(&oldest) = sends.front() {
                    let free_at = oldest + Duration::minutes(1);
                    if free_at > not_before {
                        not_before = free_at;
                    }
                }
            }
            if let Some(&latest) = sends.back() {
                let spaced = latest + REGIONAL_CHAT_SEND_SPACING;
                if spaced > not_before {
                    not_before = spaced;
                }
            }
        }
        (not_before > now_utc).then_some(not_before)
    }

    fn prune(&self, now_utc: DateTime<Utc>) {
        let mut map = self.chat_sends.lock();
        map.retain(|_, sends| {
            while sends
                .front()
                .is_some_and(|&ts| now_utc - ts >= Duration::minutes(1))
            {
                sends.pop_front();
            }
            !sends.is_empty()
        });
    }
}

struct CoordinatorQuotaHook {
    tracker: Arc<PerChatQuotaTracker>,
}

impl RegionalQuotaHook for CoordinatorQuotaHook {
    fn is_at_minute_limit(&self, chat_id: &str, now_utc: DateTime<Utc>) -> bool {
        self.tracker.is_at_minute_limit(chat_id, now_utc)
    }

    fn record_accepted_send(&self, chat_id: &str, accepted_at_utc: DateTime<Utc>) {
        self.tracker.record_send(chat_id, accepted_at_utc);
    }
}

/// Coordinator for fast regional schedule probing, bounded fan-out bursts, per-chat pacing,
/// delivery metrics, and Data API change-feed hints (`RegionalPublication.cs`).
pub struct RegionalWatchCoordinator {
    watch: RegionalScheduleWatch,
    probe_states: HashMap<String, RegionalProbeState>,
    pending_passes: HashMap<String, RegionalPublicationPass>,
    regular_confirmations: HashMap<String, RegularPublicationConfirmation>,
    quota: Arc<PerChatQuotaTracker>,
    cooldowns: ChatCooldownTracker,
    next_key_refresh_utc: Option<DateTime<Utc>>,
}

impl Default for RegionalWatchCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl RegionalWatchCoordinator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            watch: RegionalScheduleWatch::new(),
            probe_states: HashMap::new(),
            pending_passes: HashMap::new(),
            regular_confirmations: HashMap::new(),
            quota: Arc::new(PerChatQuotaTracker::default()),
            cooldowns: ChatCooldownTracker::new(),
            next_key_refresh_utc: None,
        }
    }

    /// Canonical route key `"{REGION_UPPER}|api"` or `"{REGION_UPPER}|site"`.
    #[must_use]
    pub fn regional_key(region_id: &str, use_api: bool) -> String {
        format!(
            "{}{}",
            region_id.trim().to_ascii_uppercase(),
            if use_api { "|api" } else { "|site" }
        )
    }

    #[must_use]
    pub fn cooldowns(&self) -> &ChatCooldownTracker {
        &self.cooldowns
    }

    #[must_use]
    pub fn pending_pass_count(&self) -> usize {
        self.pending_passes.len()
    }

    #[must_use]
    pub fn pending_pass(&self, key: &str) -> Option<&RegionalPublicationPass> {
        self.pending_passes.get(key)
    }

    /// Records a regular sync confirmation so fast regional passes may republish this subscription.
    pub fn record_regular_confirmation(&mut self, confirmed: ConfirmedRegularPublication) {
        self.regular_confirmations.insert(
            confirmed.subscription_id,
            RegularPublicationConfirmation {
                target: confirmed.target,
                owner_revision: confirmed.owner_revision,
                group_key: confirmed.group_key,
                use_api: confirmed.use_api,
                data_obtained_at_utc: confirmed.data_obtained_at_utc,
                source_updated_at: confirmed.source_updated_at,
            },
        );
    }

    /// Records multiple regular confirmations from a `SyncBatchReport`.
    pub fn record_regular_confirmations(&mut self, list: Vec<ConfirmedRegularPublication>) {
        for c in list {
            self.record_regular_confirmation(c);
        }
    }

    /// Returns the earliest timestamp a regional fan-out message may be sent to `chat_id`,
    /// enforcing 3s spacing, 12 sends/min limit, and any active Telegram 429 cooldown.
    #[must_use]
    pub fn try_get_regional_chat_delay(
        &self,
        chat_id: &str,
        now_utc: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        self.quota.try_get_delay(chat_id, &self.cooldowns, now_utc)
    }

    /// Returns `true` when `chat_id` has reached the 12 sends/min rolling limit.
    #[must_use]
    pub fn is_chat_at_minute_limit(&self, chat_id: &str, now_utc: DateTime<Utc>) -> bool {
        self.quota.is_at_minute_limit(chat_id, now_utc)
    }

    /// Records `count` accepted sends to `chat_id` at `now_utc`.
    pub fn record_chat_sends(&self, chat_id: &str, count: usize, now_utc: DateTime<Utc>) {
        for _ in 0..count {
            self.quota.record_send(chat_id, now_utc);
        }
    }

    /// Clears all watched keys and queued passes (`ResetRegionalScheduleWatch`).
    pub fn reset(&mut self) {
        self.pending_passes.clear();
        for key in self.probe_states.keys().cloned().collect::<Vec<_>>() {
            self.watch.forget(&key);
        }
        self.probe_states.clear();
        self.next_key_refresh_utc = None;
    }

    /// Resets API-routed watch state and confirmations on Data API change-feed epoch reset
    /// (`RegionalChangeHints.cs:10-45`).
    pub fn reset_change_feed_publication_state(&mut self) {
        let api_keys: Vec<String> = self
            .probe_states
            .iter()
            .filter(|(_, st)| st.use_api)
            .map(|(k, _)| k.clone())
            .collect();
        for key in api_keys {
            self.probe_states.remove(&key);
            self.watch.forget(&key);
            self.pending_passes.remove(&key);
        }
        self.regular_confirmations.retain(|_, conf| !conf.use_api);
        self.next_key_refresh_utc = None;
    }

    /// Prunes stale confirmations, chat cooldowns, and rolling send timestamps.
    pub fn prune_memory(&mut self, enabled: &[ChannelSubscriptionState], now_utc: DateTime<Utc>) {
        let enabled_ids: HashSet<&str> =
            enabled.iter().map(|s| s.subscription_id.as_str()).collect();
        self.regular_confirmations
            .retain(|id, _| enabled_ids.contains(id.as_str()));
        self.cooldowns.prune(now_utc);
        self.quota.prune(now_utc);
    }

    /// Refreshes watched `(region_id, use_api)` probe keys from enabled subscriptions.
    pub fn refresh_probe_keys(
        &mut self,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        now_utc: DateTime<Utc>,
    ) {
        let enabled = state.enabled_subscriptions_snapshot();
        let mut desired: HashMap<String, RegionalProbeState> = HashMap::new();

        for sub in &enabled {
            let region_id = sub.region_id.trim();
            if region_id.is_empty() {
                continue;
            }
            let Some(source_url) = config
                .bot
                .region_sources
                .get(region_id)
                .filter(|u| !u.trim().is_empty())
            else {
                continue;
            };
            let use_api = config.data_api_configured() && source_id_for_region(region_id).is_some();
            if !use_api
                && !config.bot.fast_regional_publication_site_probe_enabled
                && !is_mykolaiv_schedule_source(Some(source_url))
            {
                continue;
            }
            let key = Self::regional_key(region_id, use_api);
            if desired.contains_key(&key) {
                continue;
            }
            let affiliation = config.bot.region_affiliations.get(region_id).cloned();
            let interval = resolve_regional_watch_interval(config, use_api, source_url);
            desired.insert(
                key,
                RegionalProbeState {
                    region_id: region_id.to_string(),
                    use_api,
                    source_url: source_url.clone(),
                    affiliation,
                    include_city: config.requires_city(region_id),
                    interval,
                    next_due_utc: now_utc,
                    failure_backoff: Duration::zero(),
                    newest_source_updated_at: None,
                    suppressed_metric_fingerprint: None,
                    newest_api_snapshot_id: 0,
                    reconciled_hint_snapshot_id: 0,
                    reconciled_hint_fingerprint: None,
                    last_observed_schedule_json: None,
                },
            );
        }

        let existing_keys: Vec<String> = self.probe_states.keys().cloned().collect();
        for key in existing_keys {
            let keep = match (self.probe_states.get_mut(&key), desired.get(&key)) {
                (Some(curr), Some(next))
                    if curr.source_url == next.source_url
                        && curr.affiliation == next.affiliation
                        && curr.include_city == next.include_city =>
                {
                    curr.interval = next.interval;
                    true
                }
                _ => false,
            };
            if !keep {
                self.probe_states.remove(&key);
                self.watch.forget(&key);
                self.pending_passes.remove(&key);
            }
        }

        let mut added: Vec<String> = desired
            .keys()
            .filter(|k| !self.probe_states.contains_key(*k))
            .cloned()
            .collect();
        added.sort();
        let added_count = added.len().max(1);
        for (idx, key) in added.into_iter().enumerate() {
            if let Some(mut st) = desired.remove(&key) {
                let offset_ms =
                    st.interval.num_milliseconds() * ((idx + 1) as i64) / (added_count as i64);
                st.next_due_utc = now_utc + Duration::milliseconds(offset_ms);
                self.probe_states.insert(key, st);
            }
        }

        self.prune_memory(&enabled, now_utc);
        self.next_key_refresh_utc = Some(now_utc + Duration::seconds(REGIONAL_KEY_REFRESH_SECS));
    }

    /// Probes every due region key and queues regional passes when changes are detected.
    ///
    /// Returns the number of probes executed.
    pub async fn probe_due_regions(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        now_utc: DateTime<Utc>,
    ) -> BotResult<usize> {
        if !config.bot.enabled
            || !config.bot.fast_regional_publication_enabled
            || config.bot.bot_token.trim().is_empty()
        {
            self.reset();
            return Ok(0);
        }

        if self.next_key_refresh_utc.is_none_or(|next| now_utc >= next) {
            self.refresh_probe_keys(state, config, now_utc);
        }

        let mut due: Vec<(String, RegionalProbeState)> = self
            .probe_states
            .iter()
            .filter(|(_, st)| st.next_due_utc <= now_utc)
            .map(|(k, st)| (k.clone(), st.clone()))
            .collect();
        due.sort_by_key(|(_, st)| st.next_due_utc);

        let mut probed = 0;
        let base_dir = config.resolved_data_dir();

        for (key, probe) in due {
            let snapshot = fetch_raw_regional_probe(ports, config, &probe, &base_dir).await;
            let _ = self
                .observe_regional_probe_result(
                    ports,
                    state,
                    config,
                    &RegionalProbeObservation {
                        key: &key,
                        snapshot: &snapshot,
                        now_utc,
                        reconcile_hint: false,
                    },
                )
                .await?;
            probed += 1;
        }

        Ok(probed)
    }

    /// Observes a fetched regional snapshot, updates [`RegionalScheduleWatch`], and queues/updates
    /// a [`RegionalPublicationPass`] when real schedule changes are detected.
    pub async fn observe_regional_probe_result(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        probe_obs: &RegionalProbeObservation<'_>,
    ) -> BotResult<bool> {
        let RegionalProbeObservation {
            key,
            snapshot,
            now_utc,
            reconcile_hint,
        } = *probe_obs;
        let Some(probe) = self.probe_states.get_mut(key) else {
            return Ok(false);
        };

        let mut failure: Option<String> = if snapshot.success {
            None
        } else {
            Some(
                snapshot
                    .error
                    .clone()
                    .unwrap_or_else(|| "source unavailable".into()),
            )
        };
        let schedule_json = snapshot
            .source_schedule_json
            .as_deref()
            .unwrap_or(&snapshot.schedule_json);

        let tz = config.time_zone();
        let mut signature: Option<RegionalScheduleSignature> = None;
        let mut source_updated_at: Option<DateTime<Utc>> = None;

        if failure.is_none() {
            match serde_json::from_str::<Value>(schedule_json) {
                Ok(root) => {
                    signature = RegionalScheduleWatch::compute_signature(&root, tz, now_utc);
                    source_updated_at =
                        read_schedule_version_stamp(&root, Some(&probe.source_url), tz, now_utc);
                    if signature.is_none() {
                        failure = Some("the schedule has no day data".into());
                    }
                }
                Err(_) => {
                    failure = Some("the schedule could not be parsed".into());
                }
            }
        }

        if failure.is_some() {
            let initial_backoff = if probe.use_api && probe.interval < Duration::seconds(30) {
                Duration::seconds(30)
            } else {
                probe.interval
            };
            probe.failure_backoff = if probe.failure_backoff <= Duration::zero() {
                initial_backoff
            } else {
                let doubled = probe.failure_backoff.num_seconds().saturating_mul(2);
                Duration::seconds(doubled.min(REGIONAL_PROBE_MAX_BACKOFF_SECS))
            };
            probe.next_due_utc = now_utc + probe.failure_backoff;
            return Ok(false);
        }

        let Some(signature) = signature else {
            return Ok(false);
        };

        probe.failure_backoff = Duration::zero();
        probe.next_due_utc = now_utc + probe.interval;

        if let Some(ref api_snap) = snapshot.source_api_snapshot {
            if api_snap.snapshot_id < probe.newest_api_snapshot_id {
                return Ok(false);
            }
            probe.newest_api_snapshot_id = api_snap.snapshot_id;
        }

        if let (Some(stamp), Some(newest)) = (source_updated_at, probe.newest_source_updated_at) {
            if stamp < newest {
                return Ok(true);
            }
        }

        if let Some(stamp) = source_updated_at {
            if probe
                .newest_source_updated_at
                .is_none_or(|known| stamp > known)
            {
                probe.newest_source_updated_at = Some(stamp);
            }
        }

        let mut observation = self.watch.observe(key, signature.clone(), now_utc);
        let pending_fp = self
            .pending_passes
            .get(key)
            .map(|p| (p.fingerprint().to_string(), p.confirm_cold_recipients));
        let previous_json = probe.last_observed_schedule_json.clone();
        probe.last_observed_schedule_json = Some(schedule_json.to_string());

        let can_narrow_groups = observation.kind == RegionalWatchObservationKind::Changed
            && !observation.slots_changed
            && pending_fp.is_none()
            && probe.suppressed_metric_fingerprint.is_none();

        if reconcile_hint
            && (matches!(
                observation.kind,
                RegionalWatchObservationKind::Seeded | RegionalWatchObservationKind::Reverted
            ) || (observation.kind == RegionalWatchObservationKind::Unchanged
                && (probe.reconciled_hint_fingerprint.as_deref()
                    != Some(signature.fingerprint.as_str())
                    || probe.suppressed_metric_fingerprint.is_some())))
            && pending_fp
                .as_ref()
                .is_none_or(|(fp, confirm)| fp != &signature.fingerprint || !*confirm)
        {
            observation.kind = RegionalWatchObservationKind::Changed;
        }

        match observation.kind {
            RegionalWatchObservationKind::Reverted => {
                probe.suppressed_metric_fingerprint = Some(signature.fingerprint.clone());
            }
            RegionalWatchObservationKind::Seeded | RegionalWatchObservationKind::Changed => {
                probe.suppressed_metric_fingerprint = None;
            }
            RegionalWatchObservationKind::Unchanged => {
                if probe.suppressed_metric_fingerprint.is_some() {
                    probe.suppressed_metric_fingerprint = Some(signature.fingerprint.clone());
                }
            }
        }

        let region_id = probe.region_id.clone();
        let use_api = probe.use_api;
        let data = RegionalPassData {
            schedule_json: schedule_json.to_string(),
            source_updated_at,
            signature: signature.clone(),
            api_snapshot: snapshot.source_api_snapshot.clone(),
        };

        match observation.kind {
            RegionalWatchObservationKind::Changed => {
                let confirm_cold =
                    reconcile_hint || pending_fp.as_ref().is_some_and(|(_, confirm)| *confirm);
                let prev_for_narrow = if can_narrow_groups {
                    previous_json.as_deref()
                } else {
                    None
                };
                self.create_regional_pass(
                    ports,
                    state,
                    config,
                    CreateRegionalPassParams {
                        key,
                        region_id: &region_id,
                        use_api,
                        data,
                        _observation: &observation,
                        now_utc,
                        previous_schedule_json: prev_for_narrow,
                        confirm_cold_recipients: confirm_cold,
                    },
                )
                .await?;
                if reconcile_hint {
                    if let Some(p) = self.probe_states.get_mut(key) {
                        p.reconciled_hint_fingerprint = Some(signature.fingerprint);
                    }
                }
                Ok(true)
            }
            RegionalWatchObservationKind::Reverted => {
                if let Some(pending) = self.pending_passes.get_mut(key) {
                    if pending.fingerprint() == signature.fingerprint {
                        adopt_regional_pass_copy(pending, data);
                    } else {
                        self.pending_passes.remove(key);
                    }
                }
                Ok(true)
            }
            RegionalWatchObservationKind::Seeded | RegionalWatchObservationKind::Unchanged => {
                if let Some(pending) = self.pending_passes.get_mut(key) {
                    if pending.fingerprint() == signature.fingerprint {
                        adopt_regional_pass_copy(pending, data);
                    } else if has_only_lost_days(&pending.data.signature, &signature) {
                        pending.data = data;
                    } else {
                        self.pending_passes.remove(key);
                    }
                }
                Ok(true)
            }
        }
    }

    async fn create_regional_pass(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        params: CreateRegionalPassParams<'_>,
    ) -> BotResult<()> {
        let CreateRegionalPassParams {
            key,
            region_id,
            use_api,
            data,
            _observation,
            now_utc,
            previous_schedule_json,
            confirm_cold_recipients,
        } = params;
        let enabled = state.enabled_subscriptions_snapshot();
        let members: Vec<ChannelSubscriptionState> = enabled
            .into_iter()
            .filter(|sub| {
                ordinal_ignore_case_eq(sub.region_id.trim(), region_id)
                    && (config.data_api_configured()
                        && source_id_for_region(&sub.region_id).is_some())
                        == use_api
            })
            .collect();

        let unchanged_groups =
            find_unchanged_regional_groups(previous_schedule_json, &data, &members);
        let update_id = sha256_lower(
            format!(
                "{}|{}|{}",
                delivery_source_key(region_id),
                data.signature.fingerprint,
                now_utc.timestamp()
            )
            .as_bytes(),
        );

        let mut pass = RegionalPublicationPass {
            key: key.to_string(),
            region_id: region_id.to_string(),
            use_api,
            detected_at_utc: now_utc,
            data,
            queue: VecDeque::new(),
            expected_count: members.len(),
            published: 0,
            unchanged: 0,
            failed: 0,
            throttled: 0,
            superseded: 0,
            skipped: HashMap::new(),
            first_published_utc: None,
            last_published_utc: None,
            confirm_cold_recipients,
            unchanged_groups,
            update_id,
        };

        let member_ids: HashSet<String> = members
            .iter()
            .map(|m| m.subscription_id.to_ascii_lowercase())
            .collect();
        let mut queued_ids: HashSet<String> = HashSet::new();

        // Keep unfinished tail at the front when superseding a pass
        if let Some(unfinished) = self.pending_passes.get(key) {
            for item in &unfinished.queue {
                let lower = item.subscription_id.to_ascii_lowercase();
                if member_ids.contains(&lower) && queued_ids.insert(lower) {
                    pass.queue.push_back(item.clone());
                }
            }
        }

        // Order changed groups before known-unchanged groups, then interleave by chat_id
        let mut ordered_members = members;
        ordered_members.sort_by_key(|sub| is_known_unchanged_group(&pass, sub, ports));

        let mut by_chat: BTreeMap<String, VecDeque<ChannelSubscriptionState>> = BTreeMap::new();
        for member in ordered_members {
            let lower = member.subscription_id.to_ascii_lowercase();
            if queued_ids.contains(&lower) {
                continue;
            }
            by_chat
                .entry(member.channel_chat_id.clone())
                .or_default()
                .push_back(member);
        }

        let mut queues: Vec<VecDeque<ChannelSubscriptionState>> = by_chat.into_values().collect();
        while queues.iter().any(|q| !q.is_empty()) {
            for q in &mut queues {
                if let Some(sub) = q.pop_front() {
                    pass.queue.push_back(RegionalPassItem {
                        subscription_id: sub.subscription_id,
                        not_before_utc: DateTime::<Utc>::UNIX_EPOCH,
                        retry_regular_turn: false,
                        attempts: 0,
                    });
                }
            }
        }

        let source_name = config.region_display_name(region_id);
        let metric = pass.to_delivery_metric(&source_name, "pending", None);
        let db_path = config.state_db_path();
        let _ = ports
            .ops_store
            .save_delivery_metric(&db_path, &metric)
            .await;

        self.pending_passes.insert(key.to_string(), pass);
        Ok(())
    }

    /// Runs up to 3 bounded regional fan-out slices within `regional_publication_burst_seconds`
    /// (`Scheduling.cs:7-26`). Returns `true` if any slice performed work.
    pub async fn run_regional_publication_burst(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        let budget = std::time::Duration::from_secs(
            config.bot.regional_publication_burst_seconds.clamp(1, 60) as u64,
        );
        let started = Instant::now();
        let mut did_work = false;

        for slice in 0..3 {
            if slice > 0 && started.elapsed() >= budget {
                break;
            }
            let slice_now_utc = now_utc
                + Duration::from_std(started.elapsed()).unwrap_or_else(|_| Duration::zero());
            if !self
                .run_regional_publication_slice(ports, state, config, slice_now_utc)
                .await?
            {
                break;
            }
            did_work = true;
            tokio::task::yield_now().await;
        }

        Ok(did_work)
    }

    /// Runs one bounded slice of the oldest pending regional pass (`RegionalPublication.cs:760-1018`).
    pub async fn run_regional_publication_slice(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        if self.pending_passes.is_empty() {
            return Ok(false);
        }
        if !config.bot.fast_regional_publication_enabled {
            self.pending_passes.clear();
            return Ok(false);
        }

        let mut keys_by_age: Vec<(String, DateTime<Utc>)> = self
            .pending_passes
            .iter()
            .map(|(k, p)| (k.clone(), p.detected_at_utc))
            .collect();
        keys_by_age.sort_by_key(|(_, detected)| *detected);

        for (key, _) in keys_by_age {
            if self
                .run_single_pass_slice(ports, state, config, &key, now_utc)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn run_single_pass_slice(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        key: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        let Some(mut pass) = self.pending_passes.remove(key) else {
            return Ok(false);
        };

        let tz = config.time_zone();
        let Ok(root) = serde_json::from_str::<Value>(&pass.data.schedule_json) else {
            return Ok(false);
        };
        let day_epochs = resolve_target_day_epochs(&root, tz, now_utc);
        if day_epochs.is_empty() {
            return Ok(false);
        }

        let enabled = state.enabled_subscriptions_snapshot();
        let mut active_count_by_chat: HashMap<String, usize> = HashMap::new();
        for s in &enabled {
            *active_count_by_chat
                .entry(s.channel_chat_id.to_ascii_lowercase())
                .or_insert(0) += 1;
        }

        let slice_limit = config.bot.regional_publication_slice_limit.clamp(1, 64) as usize;
        let slice_budget = std::time::Duration::from_secs(
            config.bot.regional_publication_slice_seconds.clamp(1, 30) as u64,
        );
        let started = Instant::now();
        let mut did_work = false;
        let mut published_in_slice = 0;
        let mut remaining = pass.queue.len();

        let quota_hook = CoordinatorQuotaHook {
            tracker: Arc::clone(&self.quota),
        };
        let mut newly_confirmed = Vec::new();
        {
            let ctx = PublishContext::new(
                ports,
                state,
                config,
                &self.cooldowns,
                SendLane::Background,
                now_utc,
            )
            .with_regional_quota(&quota_hook);

            while remaining > 0
                && published_in_slice < slice_limit
                && started.elapsed() < slice_budget
            {
                let Some(item) = pass.queue.pop_front() else {
                    break;
                };
                remaining -= 1;

                let item_now_utc = now_utc
                    + Duration::from_std(started.elapsed()).unwrap_or_else(|_| Duration::zero());
                if item.not_before_utc > item_now_utc {
                    pass.queue.push_back(item);
                    continue;
                }

                let Some(mut sub) = state.latest_subscription_for_publish(&item.subscription_id)
                else {
                    pass.record_skip("gone");
                    pass.superseded += 1;
                    did_work = true;
                    continue;
                };

                if let Some(not_before) =
                    self.try_get_regional_chat_delay(&sub.channel_chat_id, item_now_utc)
                {
                    pass.throttled += 1;
                    pass.queue.push_back(RegionalPassItem {
                        subscription_id: item.subscription_id,
                        not_before_utc: not_before,
                        retry_regular_turn: item.retry_regular_turn,
                        attempts: item.attempts,
                    });
                    continue;
                }

                let mut skip_reason = self.evaluate_regional_candidate(
                    &pass,
                    &sub,
                    &root,
                    &day_epochs,
                    config,
                    state,
                );

                // Cold recipient on replay hint: delegate to full regular turn
                if pass.confirm_cold_recipients
                    && (skip_reason == Some("unconfirmed")
                        || (item.retry_regular_turn
                            && !matches!(
                                skip_reason,
                                Some("gone" | "paused" | "region" | "route")
                            )))
                {
                    let item_ctx = ctx.with_now_utc(item_now_utc);
                    let report =
                        sync_subscription_batch(&item_ctx, &[sub], &enabled, false, pass.use_api)
                            .await?;
                    did_work = true;
                    let completed = report.completed;
                    newly_confirmed.extend(report.confirmed);
                    if !completed {
                        let next_attempts = item.attempts.saturating_add(1);
                        if next_attempts < MAX_REGIONAL_ITEM_RETRIES {
                            pass.queue.push_back(RegionalPassItem {
                                subscription_id: item.subscription_id,
                                not_before_utc: item_now_utc + Duration::seconds(30),
                                retry_regular_turn: true,
                                attempts: next_attempts,
                            });
                        } else {
                            pass.failed += 1;
                        }
                    } else {
                        pass.published += report.processed;
                    }
                    continue;
                }

                if skip_reason.is_none() && is_known_unchanged_group(&pass, &sub, ports) {
                    pass.unchanged += 1;
                    did_work = true;
                    continue;
                }

                let item_ctx = ctx.with_now_utc(item_now_utc);
                if skip_reason.is_none() {
                    skip_reason = evaluate_regional_house(&item_ctx, &pass, &sub).await;
                }

                if let Some(reason) = skip_reason {
                    pass.record_skip(reason);
                    did_work = true;
                    if reason == "house-unreadable" {
                        let next_attempts = item.attempts.saturating_add(1);
                        if next_attempts < MAX_REGIONAL_ITEM_RETRIES {
                            pass.queue.push_back(RegionalPassItem {
                                subscription_id: item.subscription_id,
                                not_before_utc: item_now_utc + Duration::seconds(30),
                                retry_regular_turn: item.retry_regular_turn,
                                attempts: next_attempts,
                            });
                        } else {
                            pass.failed += 1;
                        }
                    } else if matches!(reason, "paused" | "region" | "house-inactive") {
                        pass.superseded += 1;
                    }
                    continue;
                }

                let outcome = publish_regional_candidate(
                    &item_ctx,
                    &pass,
                    &mut sub,
                    &RegionalCandidateContext {
                        root: &root,
                        day_epochs: &day_epochs,
                        tz,
                        active_count_by_chat: &active_count_by_chat,
                        enabled_subscriptions: &enabled,
                    },
                )
                .await?;
                did_work = true;

                match outcome {
                    RegionalCandidateOutcome::Published => {
                        pass.published += 1;
                        if pass.first_published_utc.is_none() {
                            pass.first_published_utc = Some(item_now_utc);
                        }
                        pass.last_published_utc = Some(item_now_utc);
                        published_in_slice += 1;
                    }
                    RegionalCandidateOutcome::Unchanged => {
                        pass.unchanged += 1;
                    }
                    RegionalCandidateOutcome::Superseded => {
                        pass.record_skip("superseded");
                        pass.superseded += 1;
                    }
                    RegionalCandidateOutcome::Throttled => {
                        pass.throttled += 1;
                        let retry_at = self
                            .cooldowns
                            .cooldown_until(&sub.channel_chat_id, item_now_utc)
                            .unwrap_or_else(|| item_now_utc + Duration::seconds(30));
                        pass.queue.push_back(RegionalPassItem {
                            subscription_id: item.subscription_id,
                            not_before_utc: retry_at,
                            retry_regular_turn: item.retry_regular_turn,
                            attempts: item.attempts,
                        });
                    }
                    RegionalCandidateOutcome::Failed => {
                        let next_attempts = item.attempts.saturating_add(1);
                        if next_attempts < MAX_REGIONAL_ITEM_RETRIES {
                            pass.queue.push_back(RegionalPassItem {
                                subscription_id: item.subscription_id,
                                not_before_utc: item_now_utc + Duration::seconds(30),
                                retry_regular_turn: item.retry_regular_turn,
                                attempts: next_attempts,
                            });
                        } else {
                            pass.failed += 1;
                        }
                    }
                    RegionalCandidateOutcome::FailedPermanent => {
                        pass.failed += 1;
                    }
                }
            }
        }
        self.record_regular_confirmations(newly_confirmed);

        let finish_now_utc = now_utc
            + Duration::from_std(started.elapsed()).unwrap_or_else(|_| Duration::zero());
        let source_name = config.region_display_name(&pass.region_id);
        let db_path = config.state_db_path();
        if pass.queue.is_empty() {
            let status = if pass.failed > 0 {
                "partial"
            } else {
                "completed"
            };
            let metric = pass.to_delivery_metric(&source_name, status, Some(finish_now_utc));
            let _ = ports
                .ops_store
                .save_delivery_metric(&db_path, &metric)
                .await;
        } else {
            let metric = pass.to_delivery_metric(&source_name, "pending", None);
            let _ = ports
                .ops_store
                .save_delivery_metric(&db_path, &metric)
                .await;
            self.pending_passes.insert(key.to_string(), pass);
        }

        Ok(did_work)
    }

    /// Evaluates whether a subscription may be republished from its last confirmed state
    /// (`RegionalPublication.cs:1072-1126`). Returns `None` if eligible or the skip reason.
    #[must_use]
    pub fn evaluate_regional_candidate(
        &self,
        pass: &RegionalPublicationPass,
        subscription: &ChannelSubscriptionState,
        root: &Value,
        day_epochs: &[i64],
        config: &BotRuntimeConfig,
        state: &StateHandle,
    ) -> Option<&'static str> {
        if !subscription.enabled {
            return Some("paused");
        }
        if !ordinal_ignore_case_eq(subscription.region_id.trim(), &pass.region_id) {
            return Some("region");
        }
        let use_api =
            config.data_api_configured() && source_id_for_region(&subscription.region_id).is_some();
        if use_api != pass.use_api {
            return Some("route");
        }
        let Some(conf) = self
            .regular_confirmations
            .get(&subscription.subscription_id)
        else {
            return Some("unconfirmed");
        };
        if conf.use_api != pass.use_api
            || conf.target != interactive_sync_target(subscription)
            || conf.owner_revision != state.data_api_user_revision(subscription.owner_user_id)
            || !ordinal_ignore_case_eq(
                &conf.group_key,
                subscription.group_key.as_deref().unwrap_or(""),
            )
        {
            return Some("changed-since-confirmation");
        }

        if let (Some(conf_stamp), Some(pass_stamp)) =
            (conf.source_updated_at, pass.data.source_updated_at)
        {
            if conf_stamp != pass_stamp && conf_stamp > pass_stamp {
                return Some("regular-turn-newer");
            }
        } else if conf.data_obtained_at_utc >= pass.detected_at_utc {
            return Some("regular-turn-after-change");
        }

        if subscription
            .last_sync_error
            .as_deref()
            .is_some_and(|e| !e.trim().is_empty())
        {
            return Some("sync-error");
        }

        if !subscription.is_all_groups_subscription {
            let group_key = subscription
                .group_key
                .as_deref()
                .map(str::trim)
                .unwrap_or("");
            if group_key.is_empty() {
                return Some("no-group");
            }
            if let Some(manual) = subscription
                .manual_group_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !ordinal_ignore_case_eq(manual, group_key) {
                    return Some("group-transition");
                }
            } else if subscription.line_selection_needs_confirmation {
                return Some("line-confirmation");
            }
        }

        let has_any_published = subscription
            .day_messages
            .values()
            .any(|d| d.message_id > 0 || is_no_outages_notice_content_hash(Some(&d.content_hash)));
        if !has_any_published {
            return Some("not-published-yet");
        }

        if !subscription.is_all_groups_subscription {
            let gk = subscription.group_key.as_deref().unwrap_or("");
            if subscription.day_messages.values().any(|d| {
                d.message_id > 0
                    && !d.published_group_key.trim().is_empty()
                    && !ordinal_ignore_case_eq(&d.published_group_key, gk)
            }) {
                return Some("group-transition");
            }
        }

        if !has_regional_schedule_for(subscription, root, day_epochs) {
            return Some("no-regional-data");
        }

        None
    }

    // ── Change-Feed Hint Handlers (`RegionalChangeHints.cs` + `AddressChangeHints.cs`) ──

    /// Checks whether a regional hint needs a remote `get_region` fetch under short lock.
    ///
    /// Returns `Some(completed)` when no network fetch is required, or `None` when the caller
    /// must fetch `api.get_region(source_id)` (outside the coordinator mutex) and pass it to
    /// [`Self::apply_regional_change_hint`].
    pub fn prepare_regional_change_hint(
        &mut self,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        source_id: &str,
        snapshot_id: i64,
        now_utc: DateTime<Utc>,
    ) -> Option<bool> {
        if !config.bot.enabled
            || !config.bot.fast_regional_publication_enabled
            || !config.data_api_configured()
        {
            return Some(true);
        }
        if snapshot_id <= 0 || source_id.trim().is_empty() {
            return Some(false);
        }
        self.refresh_probe_keys(state, config, now_utc);
        let route_keys: Vec<String> = self
            .probe_states
            .iter()
            .filter(|(_, st)| st.use_api && source_id_for_region(&st.region_id) == Some(source_id))
            .map(|(k, _)| k.clone())
            .collect();

        if route_keys.iter().all(|k| {
            self.probe_states
                .get(k)
                .is_some_and(|s| s.reconciled_hint_snapshot_id >= snapshot_id)
        }) {
            return Some(
                route_keys
                    .iter()
                    .all(|k| !self.pending_passes.contains_key(k)),
            );
        }
        None
    }

    /// Reconciles a pre-fetched Data API region schedule for a regional change hint.
    #[allow(clippy::too_many_arguments)]
    pub async fn apply_regional_change_hint(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        source_id: &str,
        snapshot_id: i64,
        region: &dtek_core::models::DtekDataApiRegionSchedule,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        if region.snapshot_id < snapshot_id || region.is_stale {
            return Ok(false);
        }
        let route_keys: Vec<String> = self
            .probe_states
            .iter()
            .filter(|(_, st)| st.use_api && source_id_for_region(&st.region_id) == Some(source_id))
            .map(|(k, _)| k.clone())
            .collect();

        for key in &route_keys {
            let Some((region_id, affiliation, already_reconciled)) =
                self.probe_states.get(key).map(|st| {
                    (
                        st.region_id.clone(),
                        st.affiliation.clone(),
                        st.reconciled_hint_snapshot_id >= snapshot_id,
                    )
                })
            else {
                return Ok(false);
            };
            if already_reconciled {
                continue;
            }
            let empty_subs = HashMap::new();
            let snap = data_api_region_to_legacy_snapshot(
                &region_id,
                region,
                &[],
                &empty_subs,
                affiliation.as_deref(),
                None,
                false,
            );
            if !self
                .observe_regional_probe_result(
                    ports,
                    state,
                    config,
                    &RegionalProbeObservation {
                        key,
                        snapshot: &snap,
                        now_utc,
                        reconcile_hint: true,
                    },
                )
                .await?
            {
                return Ok(false);
            }
            if let Some(st) = self.probe_states.get_mut(key) {
                st.reconciled_hint_snapshot_id = region.snapshot_id;
            }
        }

        Ok(route_keys
            .iter()
            .all(|k| !self.pending_passes.contains_key(k)))
    }

    /// Processes a pushed Data API regional snapshot hint (`RegionalChangeHints.cs:104-148`).
    ///
    /// Returns `Ok(true)` once reconciled and no pending pass remains for matching routes.
    pub async fn publish_regional_change_hint(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        source_id: &str,
        snapshot_id: i64,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        let Some(api) = ports.data_api.as_deref() else {
            return Ok(!config.bot.enabled
                || !config.bot.fast_regional_publication_enabled
                || !config.data_api_configured());
        };
        if let Some(done) =
            self.prepare_regional_change_hint(state, config, source_id, snapshot_id, now_utc)
        {
            return Ok(done);
        }
        let region = api.get_region(source_id).await?;
        self.apply_regional_change_hint(
            ports,
            state,
            config,
            source_id,
            snapshot_id,
            &region,
            now_utc,
        )
        .await
    }

    /// Processes a pushed Data API house-outage change hint for an address (`AddressChangeHints.cs:18-46`).
    pub async fn publish_address_house_change_hint(
        &mut self,
        house_coordinator: &HouseOutageCoordinator,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        hint: &AddressHouseChangeHint<'_>,
    ) -> BotResult<bool> {
        publish_address_house_change_hint_unlocked(
            house_coordinator,
            &self.cooldowns,
            ports,
            state,
            config,
            hint,
        )
        .await
    }

    /// Processes a pushed Data API address graph change hint (`AddressChangeHints.cs:50-66`).
    pub async fn publish_address_change_hint(
        &mut self,
        ports: &BotPorts,
        state: &StateHandle,
        config: &BotRuntimeConfig,
        address_id: &str,
        event_id: i64,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        let (completed, confirmed) = collect_address_change_hint_report(
            &self.cooldowns,
            ports,
            state,
            config,
            address_id,
            event_id,
            now_utc,
        )
        .await?;
        self.record_regular_confirmations(confirmed);
        Ok(completed)
    }
}

/// Processes a pushed Data API house-outage change hint without acquiring `RegionalWatchCoordinator`'s mutex.
pub async fn publish_address_house_change_hint_unlocked(
    house_coordinator: &HouseOutageCoordinator,
    cooldowns: &ChatCooldownTracker,
    ports: &BotPorts,
    state: &StateHandle,
    config: &BotRuntimeConfig,
    hint: &AddressHouseChangeHint<'_>,
) -> BotResult<bool> {
    let AddressHouseChangeHint {
        address_id,
        event_id,
        now_utc,
    } = *hint;
    if !config.bot.enabled || !config.data_api_configured() {
        return Ok(false);
    }
    let Some(api) = ports.data_api.as_deref() else {
        return Ok(false);
    };
    let candidates = find_address_hint_candidates(ports, state, config, address_id).await?;
    let ctx = PublishContext::new(
        ports,
        state,
        config,
        cooldowns,
        SendLane::Background,
        now_utc,
    );

    let mut completed = true;
    for (sub, user_sub_id) in candidates {
        let expected_target = interactive_sync_target(&sub);
        match api.get_subscription(sub.owner_user_id, user_sub_id).await {
            Ok(personal) => {
                if !personal.enabled || !personal.monitoring_active {
                    continue;
                }
                if personal
                    .address_id
                    .as_deref()
                    .is_some_and(|aid| aid != address_id)
                {
                    continue;
                }
                if !process_house_outage_notification(
                    house_coordinator,
                    &ctx,
                    &sub,
                    &personal,
                    &expected_target,
                    Some(event_id),
                )
                .await?
                {
                    completed = false;
                }
            }
            Err(crate::error::BotLogicError::DataApi {
                status_code: Some(404),
                ..
            }) => {}
            Err(crate::error::BotLogicError::DataApi {
                status_code: Some(429),
                ..
            }) => {
                completed = false;
                break;
            }
            Err(crate::error::BotLogicError::DataApi {
                ref classification, ..
            }) if classification == "rate_limited" => {
                completed = false;
                break;
            }
            Err(_) => {
                completed = false;
            }
        }
    }
    Ok(completed)
}

/// Processes a pushed Data API address graph change hint without holding `RegionalWatchCoordinator`'s mutex,
/// returning `(completed, confirmed_regular_publications)` so the caller can record confirmations under brief lock.
pub async fn collect_address_change_hint_report(
    cooldowns: &ChatCooldownTracker,
    ports: &BotPorts,
    state: &StateHandle,
    config: &BotRuntimeConfig,
    address_id: &str,
    _event_id: i64,
    now_utc: DateTime<Utc>,
) -> BotResult<(bool, Vec<ConfirmedRegularPublication>)> {
    if !config.bot.enabled || !config.data_api_configured() {
        return Ok((false, Vec::new()));
    }
    let candidates = find_address_hint_candidates(ports, state, config, address_id).await?;
    if candidates.is_empty() {
        return Ok((true, Vec::new()));
    }
    let subs: Vec<ChannelSubscriptionState> = candidates.into_iter().map(|(s, _)| s).collect();
    let enabled = state.enabled_subscriptions_snapshot();
    let ctx = PublishContext::new(
        ports,
        state,
        config,
        cooldowns,
        SendLane::Background,
        now_utc,
    );
    let report = sync_subscription_batch(&ctx, &subs, &enabled, false, true).await?;
    Ok((report.completed, report.confirmed))
}

// ── Internal Regional Watch Helpers ──────────────────────────────────────────

async fn find_address_hint_candidates(
    ports: &BotPorts,
    state: &StateHandle,
    config: &BotRuntimeConfig,
    address_id: &str,
) -> BotResult<Vec<(ChannelSubscriptionState, i64)>> {
    let db_path = config.state_db_path();
    let bot_id =
        crate::data_api::resolve_data_api_bot_id(state.bot_user_id(), &config.bot.bot_token);
    let routing_snap = state.data_api_routing_snapshot();
    let fallback_bindings = if routing_snap.saved_bindings.is_empty() {
        Some(ports.data_api_store.get_bindings(&db_path, bot_id).await?)
    } else {
        None
    };
    let bindings = fallback_bindings
        .as_ref()
        .unwrap_or(&routing_snap.saved_bindings);
    let enabled = state.enabled_subscriptions_snapshot();

    let mut out = Vec::new();
    for sub in enabled {
        if !sub.enabled || !is_data_api_personal_address(&sub) {
            continue;
        }
        let Some(binding) = bindings.get(&sub.subscription_id) else {
            continue;
        };
        if binding.bot_id != bot_id
            || binding.telegram_user_id != sub.owner_user_id
            || binding.user_subscription_id <= 0
        {
            continue;
        }
        let binding_matches_addr = source_id_for_region(&sub.region_id)
            == Some(binding.source_id.as_str())
            && crate::fingerprints::data_api_settlement(&sub.region_id, &sub.city)
                == binding.settlement
            && sub.street == binding.street
            && sub.house == binding.building;
        if !binding_matches_addr {
            continue;
        }
        // Require an exact canonical address_id match so legacy NULL-address_id bindings
        // cannot fan out every incoming address event across unrelated subscriptions.
        if binding.address_id.as_deref() == Some(address_id) {
            out.push((sub, binding.user_subscription_id));
        }
    }
    Ok(out)
}

async fn fetch_raw_regional_probe(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    state: &RegionalProbeState,
    base_dir: &std::path::Path,
) -> DtekRegionSnapshot {
    if state.use_api {
        if let (Some(api), Some(source_id)) =
            (&ports.data_api, source_id_for_region(&state.region_id))
        {
            // Probes are the authoritative freshness check — always bypass the short-TTL region cache.
            api.invalidate_region_cache(source_id);
            return match api.get_region(source_id).await {
                Ok(region) => data_api_region_to_legacy_snapshot(
                    &state.region_id,
                    &region,
                    &[],
                    &HashMap::new(),
                    state.affiliation.as_deref(),
                    None,
                    false,
                ),
                Err(err) => DtekRegionSnapshot::failed(err.to_string()),
            };
        }
    }
    match ports
        .collector
        .fetch_region_snapshot(
            &state.region_id,
            &state.source_url,
            state.affiliation.as_deref(),
            state.include_city,
            &[],
            &config.bot,
            base_dir,
        )
        .await
    {
        Ok(snap) => snap,
        Err(err) => DtekRegionSnapshot::failed(err.to_string()),
    }
}

fn resolve_regional_watch_interval(
    config: &BotRuntimeConfig,
    use_api: bool,
    source_url: &str,
) -> Duration {
    if use_api {
        let cache_secs = config.data_api.schedule_cache_seconds.clamp(0, 30);
        let watch_secs = if config.bot.regional_schedule_watch_seconds > 0 {
            config.bot.regional_schedule_watch_seconds
        } else {
            15
        };
        return Duration::seconds(i64::from(watch_secs.max(cache_secs.max(5))));
    }
    let mykolaiv = is_mykolaiv_schedule_source(Some(source_url));
    let cache_secs = if mykolaiv {
        120
    } else {
        config.bot.dtek_schedule_cache_seconds.clamp(0, 60)
    };
    let configured = if config.bot.regional_schedule_watch_seconds > 0 {
        config.bot.regional_schedule_watch_seconds
    } else if mykolaiv {
        120
    } else {
        90
    };
    let minimum = cache_secs + 5;
    Duration::seconds(i64::from(configured.max(minimum)))
}

fn adopt_regional_pass_copy(pass: &mut RegionalPublicationPass, data: RegionalPassData) {
    let allow = match (data.source_updated_at, pass.data.source_updated_at) {
        (Some(adopted), Some(queued)) => adopted >= queued,
        _ => true,
    };
    if allow {
        pass.data = data;
    }
}

fn has_only_lost_days(
    queued: &RegionalScheduleSignature,
    probed: &RegionalScheduleSignature,
) -> bool {
    queued.slots_key == probed.slots_key
        && probed
            .day_hashes
            .iter()
            .all(|(epoch, hash)| queued.day_hashes.get(epoch) == Some(hash))
}

fn find_unchanged_regional_groups(
    previous_schedule_json: Option<&str>,
    data: &RegionalPassData,
    members: &[ChannelSubscriptionState],
) -> HashMap<String, HashMap<String, String>> {
    let mut unchanged = HashMap::new();
    let Some(prev_str) = previous_schedule_json else {
        return unchanged;
    };
    if data.signature.day_hashes.is_empty() {
        return unchanged;
    }
    let (Ok(before), Ok(after)) = (
        serde_json::from_str::<Value>(prev_str),
        serde_json::from_str::<Value>(&data.schedule_json),
    ) else {
        return unchanged;
    };
    let (Some(old_preset), Some(new_preset)) = (
        before.get("preset").and_then(Value::as_object),
        after.get("preset").and_then(Value::as_object),
    ) else {
        return unchanged;
    };
    for field in ["time_zone", "time_type", "sch_names"] {
        if old_preset.get(field) != new_preset.get(field) {
            return unchanged;
        }
    }
    let (Some(old_days), Some(new_days)) = (
        before
            .get("fact")
            .and_then(|f| f.get("data"))
            .and_then(Value::as_object),
        after
            .get("fact")
            .and_then(|f| f.get("data"))
            .and_then(Value::as_object),
    ) else {
        return unchanged;
    };

    let groups: HashSet<&str> = members
        .iter()
        .filter(|m| !m.is_all_groups_subscription)
        .filter_map(|m| m.group_key.as_deref())
        .collect();

    for group in groups {
        let mut hashes = HashMap::new();
        for &day in data.signature.day_hashes.keys() {
            let key = day.to_string();
            let old_hours = old_days.get(&key).and_then(|d| d.get(group));
            let new_hours = new_days.get(&key).and_then(|d| d.get(group));
            if old_hours.is_none()
                || new_hours.is_none_or(|v| !v.is_object())
                || old_hours != new_hours
            {
                break;
            }
            let sig = ScheduleCaptionBuilder::build(
                &after,
                group,
                day,
                None,
                "",
                None,
                None,
                chrono_tz::UTC,
                None,
            )
            .schedule_signature;
            hashes.insert(key, sig);
        }
        if hashes.len() == data.signature.day_hashes.len() {
            unchanged.insert(group.to_string(), hashes);
        }
    }

    unchanged
}

fn is_known_unchanged_group(
    pass: &RegionalPublicationPass,
    sub: &ChannelSubscriptionState,
    ports: &BotPorts,
) -> bool {
    if sub.is_all_groups_subscription {
        return false;
    }
    let Some(group) = sub.group_key.as_deref() else {
        return false;
    };
    let Some(hashes) = pass.unchanged_groups.get(group) else {
        return false;
    };
    let template_id = ports.renderer.image_template_identity(sub);
    hashes.iter().all(|(day_key, expected_hash)| {
        sub.day_messages.get(day_key).is_some_and(|posted| {
            posted.message_id > 0
                && posted.published_group_key == group
                && posted
                    .pending_publish_operation_key
                    .as_deref()
                    .is_none_or(|k| k.trim().is_empty())
                && !is_no_outages_notice_content_hash(Some(&posted.content_hash))
                && !has_schedule_image_template_changed(Some(posted), &template_id)
                && resolve_schedule_hash(posted) == expected_hash
        })
    })
}

fn has_regional_schedule_for(
    sub: &ChannelSubscriptionState,
    root: &Value,
    day_epochs: &[i64],
) -> bool {
    let Some(data) = root
        .get("fact")
        .and_then(|f| f.get("data"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    for &epoch in day_epochs {
        let Some(day) = data.get(&epoch.to_string()).and_then(Value::as_object) else {
            continue;
        };
        if sub.is_all_groups_subscription {
            if day
                .values()
                .any(|v| v.as_object().is_some_and(|o| !o.is_empty()))
            {
                return true;
            }
        } else if let Some(gk) = sub.group_key.as_deref().map(str::trim) {
            if day
                .get(gk)
                .and_then(Value::as_object)
                .is_some_and(|o| !o.is_empty())
            {
                return true;
            }
        }
    }
    false
}

async fn evaluate_regional_house(
    ctx: &PublishContext<'_>,
    pass: &RegionalPublicationPass,
    sub: &ChannelSubscriptionState,
) -> Option<&'static str> {
    if !ctx.config.data_api_configured() || !is_data_api_personal_address(sub) {
        return None;
    }
    let api = ctx.ports.data_api.as_deref()?;
    let db_path = ctx.config.state_db_path();
    let bot_id = crate::data_api::resolve_data_api_bot_id(
        ctx.state.bot_user_id(),
        &ctx.config.bot.bot_token,
    );
    let routing_snap = ctx.state.data_api_routing_snapshot();
    let fallback_bindings = if routing_snap.saved_bindings.is_empty() {
        match ctx
            .ports
            .data_api_store
            .get_bindings(&db_path, bot_id)
            .await
        {
            Ok(b) => Some(b),
            Err(_) => return Some("house-unreadable"),
        }
    } else {
        None
    };
    let bindings = fallback_bindings
        .as_ref()
        .unwrap_or(&routing_snap.saved_bindings);
    let Some(binding) = bindings.get(&sub.subscription_id) else {
        return Some("house-inactive");
    };
    let row: DtekDataApiSubscription = match api
        .get_subscription(sub.owner_user_id, binding.user_subscription_id)
        .await
    {
        Ok(r) => r,
        Err(_) => return Some("house-unreadable"),
    };
    if binding
        .address_id
        .as_deref()
        .is_none_or(|a| a.trim().is_empty())
    {
        if let Some(addr_id) = row
            .address_id
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            if ctx
                .ports
                .data_api_store
                .backfill_binding_address_id(&db_path, bot_id, &sub.subscription_id, addr_id)
                .await
                .is_ok()
            {
                let mut updated = binding.clone();
                updated.address_id = Some(addr_id.to_string());
                let _ = ctx.state.post(StateCommand::UpdateDataApiCache(Box::new(
                    crate::state::DataApiCacheUpdate {
                        saved_binding_upsert: Some(updated),
                        ..Default::default()
                    },
                )));
            }
        }
    }
    if !row.enabled || !row.monitoring_active || !data_api_address_matches(sub, &row) {
        return Some("house-inactive");
    }
    if !pass.use_api
        || sub
            .manual_group_key
            .as_deref()
            .is_some_and(|m| !m.trim().is_empty())
    {
        return None;
    }
    let lookup = crate::data_api::to_legacy_publication_lookup(
        &row,
        sub.last_confirmed_group_key
            .as_deref()
            .or(sub.group_key.as_deref()),
        Some(&sub.selected_line_id),
        true,
        sub.last_confirmed_line_count,
        sub.line_selection_needs_confirmation,
        ctx.now_utc,
    );
    if lookup.success
        && lookup.disposition == dtek_core::models::DtekAddressLookupDisposition::Normal
        && lookup
            .group_key
            .as_deref()
            .zip(sub.group_key.as_deref())
            .is_some_and(|(a, b)| ordinal_ignore_case_eq(a, b))
    {
        None
    } else {
        Some("house-not-confirmed")
    }
}

struct CreateRegionalPassParams<'a> {
    key: &'a str,
    region_id: &'a str,
    use_api: bool,
    data: RegionalPassData,
    _observation: &'a RegionalWatchObservation,
    now_utc: DateTime<Utc>,
    previous_schedule_json: Option<&'a str>,
    confirm_cold_recipients: bool,
}

struct RegionalCandidateContext<'a> {
    root: &'a Value,
    day_epochs: &'a [i64],
    tz: chrono_tz::Tz,
    active_count_by_chat: &'a HashMap<String, usize>,
    enabled_subscriptions: &'a [ChannelSubscriptionState],
}

async fn publish_regional_candidate(
    ctx: &PublishContext<'_>,
    pass: &RegionalPublicationPass,
    sub: &mut ChannelSubscriptionState,
    candidate_ctx: &RegionalCandidateContext<'_>,
) -> BotResult<RegionalCandidateOutcome> {
    let RegionalCandidateContext {
        root,
        day_epochs,
        tz,
        active_count_by_chat,
        enabled_subscriptions,
    } = *candidate_ctx;
    let _publish_guard = ctx
        .state
        .lock_subscription_publish(&sub.subscription_id)
        .await;

    let target = interactive_sync_target(sub);
    let user_revision = ctx.state.data_api_user_revision(sub.owner_user_id);
    if !ctx.is_requested_publication_current(&sub.subscription_id, &target, user_revision) {
        return Ok(RegionalCandidateOutcome::Superseded);
    }
    if let Some(fresh) = ctx
        .state
        .latest_subscription_for_publish(&sub.subscription_id)
    {
        if !fresh.enabled {
            return Ok(RegionalCandidateOutcome::Superseded);
        }
        *sub = fresh;
    }

    let message_ids_before: HashMap<String, i32> = sub
        .day_messages
        .iter()
        .map(|(k, v)| (k.clone(), v.message_id))
        .collect();

    let result = if sub.is_all_groups_subscription {
        publish_all_groups_today_and_tomorrow(
            ctx,
            sub,
            &pass.data.schedule_json,
            root,
            day_epochs,
            tz,
        )
        .await?
    } else {
        let gk = sub.group_key.clone();
        publish_today_and_tomorrow(
            ctx,
            sub,
            &pass.data.schedule_json,
            root,
            day_epochs,
            tz,
            PublishDayOptions {
                group_changed: false,
                previous_group_key: gk.as_deref(),
                current_group_key: gk.as_deref(),
                publish_no_outages_today_notice: false,
            },
        )
        .await?
    };

    let sends = sub
        .day_messages
        .iter()
        .filter(|(k, v)| {
            v.message_id > 0 && message_ids_before.get(*k).copied() != Some(v.message_id)
        })
        .count();

    if result.is_superseded {
        return Ok(RegionalCandidateOutcome::Superseded);
    }
    if result.has_pending_publish {
        return Ok(RegionalCandidateOutcome::Throttled);
    }
    if !result.success {
        let mut permanent = false;
        if let Some(ref failure) = result.telegram_failure {
            if is_rate_limited(failure) {
                ctx.cooldowns
                    .start_cooldown(&sub.channel_chat_id, failure, ctx.now_utc, None);
                return Ok(RegionalCandidateOutcome::Throttled);
            }
            if ctx.is_requested_publication_current(&sub.subscription_id, &target, user_revision) {
                let handled = handle_telegram_chat_failure(ctx, sub, failure).await?;
                if handled {
                    permanent = true;
                }
            }
            if matches!(failure.status_code, Some(400 | 403)) && failure.is_explicit_rejection {
                permanent = true;
            }
        }
        return Ok(if permanent {
            RegionalCandidateOutcome::FailedPermanent
        } else {
            RegionalCandidateOutcome::Failed
        });
    }

    if !sub.is_all_groups_subscription
        && ctx.is_requested_publication_current(&sub.subscription_id, &target, user_revision)
    {
        let meaningful = filter_meaningful_schedule_change_details(
            &result.schedule_change_details,
            ctx.now_utc,
            tz,
        );
        let schedule_changed = !meaningful.is_empty();
        let decision = resolve_history_notification_decision(
            false,
            schedule_changed,
            false,
            sub.notify_on_schedule_changes,
            sub.notify_on_outage_info_changes,
        );
        if decision.should_append_history {
            let gk = sub.group_key.clone();
            append_daily_change_history_entry(
                sub,
                &ChangeHistoryInput {
                    group_changed: false,
                    schedule_changed: decision.schedule_changed_for_history,
                    outage_info_changed: false,
                    previous_group_key: gk.as_deref(),
                    current_group_key: gk.as_deref(),
                    details: if decision.schedule_changed_for_history {
                        &meaningful
                    } else {
                        &[]
                    },
                    previous_outage_info: None,
                    current_outage_info: None,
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
        if decision.notify_schedule && !result.main_message_published {
            let include_address = active_count_by_chat
                .get(&sub.channel_chat_id.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1;
            let reply_to = result
                .notification_reply_message_id
                .or_else(|| resolve_preferred_schedule_message_id(sub, day_epochs));
            let label =
                publication_notice_label(sub, sub.group_key.as_deref(), enabled_subscriptions);
            let msg = build_schedule_change_notification(&ScheduleChangeNotificationInput {
                address_label: &label,
                include_address,
                previous_group_key: sub.group_key.as_deref(),
                current_group_key: sub.group_key.as_deref(),
                group_changed: false,
                schedule_changed,
                details: &meaningful,
                now_utc: ctx.now_utc,
                tz,
            });
            let quiet = ctx.state.is_quiet_chat(&sub.channel_chat_id, ctx.now_utc);
            let send_res = ctx
                .ports
                .telegram
                .send_text(
                    &ctx.config.bot.bot_token,
                    SendTextRequest {
                        chat_id: sub.channel_chat_id.clone(),
                        text: msg,
                        lane: SendLane::Background,
                        remove_reply_keyboard: false,
                        reply_to_message_id: reply_to,
                        message_thread_id: sub.message_thread_id,
                        disable_notification: quiet,
                    },
                )
                .await?;
            if !send_res.success {
                let _ = handle_telegram_chat_failure(ctx, sub, &send_res).await?;
            }
        }
    }

    Ok(if sends > 0 {
        RegionalCandidateOutcome::Published
    } else {
        RegionalCandidateOutcome::Unchanged
    })
}
