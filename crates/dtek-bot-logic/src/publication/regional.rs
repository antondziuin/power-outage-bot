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
    ChannelSubscriptionState, DataApiSnapshotObservation, DeliveryRecovery,
    DtekDataApiSubscription, DtekRegionSnapshot, ScheduleDeliveryMetric,
    ScheduleDeliveryRecipientProgress, ScheduleDeliveryRecipientSnapshot,
};
use dtek_core::regions::source_id_for_region;
use dtek_core::schedule::{
    RegionalScheduleSignature, RegionalScheduleWatch, RegionalWatchObservation,
    RegionalWatchObservationKind,
};

use crate::error::BotResult;
use crate::outage_text::is_no_outages_notice_content_hash;
use crate::parsing::resolve_history_notification_decision;
use crate::ports::{BotPorts, BotRuntimeConfig, SendLane, SendTextRequest};
use crate::publication::flow::{
    append_daily_change_history_entry, build_schedule_change_notification,
    data_api_address_matches, data_api_region_to_legacy_snapshot, delivery_publication_key,
    delivery_source_key, filter_meaningful_schedule_change_details,
    has_schedule_image_template_changed, interactive_sync_target, is_data_api_personal_address,
    is_mykolaiv_schedule_source, is_rate_limited, publication_notice_label,
    publication_snapshot_fingerprint, read_schedule_version_stamp,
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
type RegionalEpoch = (u64, u64, u64);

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
    // Pin the generation of the fetch, never the generation of a later slice.
    source_epoch: Option<RegionalEpoch>,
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
    // Updated under the coordinator lock together with the required snapshot ID.
    prepared_epoch: Option<RegionalEpoch>,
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

impl RegionalProbeState {
    fn source_epoch(&self, state: &StateHandle) -> Option<RegionalEpoch> {
        source_id_for_region(&self.region_id)
            .filter(|_| self.use_api)
            .map(|source| state.scoped_reminder_epoch(source, false, None))
    }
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
    recipients: HashMap<String, ScheduleDeliveryRecipientSnapshot>,
    dirty: HashSet<String>,
    durable: bool,
    excluded: usize,
    worst_queue_ms: Option<f64>,
    stages: BTreeMap<String, f64>,
}

impl RegionalPublicationPass {
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.data.signature.fingerprint
    }

    pub fn record_skip(&mut self, reason: &str) {
        *self.skipped.entry(reason.to_string()).or_insert(0) += 1;
    }

    fn begin_attempt(&mut self, id: &str, at: DateTime<Utc>) {
        let Some(row) = self.recipients.get_mut(id) else {
            return;
        };
        let progress = &mut row.progress;
        progress.attempts = progress.attempts.saturating_add(1);
        if progress.first_attempt_at_utc.is_none() {
            progress.first_attempt_at_utc = Some(at);
            let wait = (at - self.detected_at_utc).num_milliseconds().max(0) as f64;
            self.worst_queue_ms = Some(self.worst_queue_ms.unwrap_or_default().max(wait));
        }
        progress.last_attempt_at_utc = Some(at);
    }

    fn record_acceptance(&mut self, id: &str, window: AcceptanceWindow) {
        let Some(first) = window.first else { return };
        let last = window.last.unwrap_or(first);
        self.first_published_utc = Some(self.first_published_utc.map_or(first, |ts| ts.min(first)));
        self.last_published_utc = Some(self.last_published_utc.map_or(last, |ts| ts.max(last)));
        if let Some(row) = self.recipients.get_mut(id) {
            row.first_accepted_at_utc.get_or_insert(first);
            row.accepted_at_utc = Some(last);
        }
    }

    /// A subscription contributes once when its work is settled, even if multiple
    /// days were sent or a previous attempt succeeded only for the first day.
    fn decide(
        &mut self,
        id: &str,
        status: &str,
        reason: &str,
        at: DateTime<Utc>,
        retry_at: Option<DateTime<Utc>>,
    ) {
        let Some(row) = self.recipients.get_mut(id) else {
            return;
        };
        if row.status != "pending" {
            return;
        }
        let (status, reason) = match (status, row.accepted_at_utc) {
            ("unchanged", Some(_)) => ("delivered", "delivered"),
            ("delivered", None) => ("failed", "unknown-send"),
            _ => (status, reason),
        };
        row.status = status.to_owned();
        row.progress.reason_code = reason.to_owned();
        row.progress.last_decision_at_utc = Some(at);
        row.progress.retry_not_before_utc = retry_at;
        self.dirty.insert(id.to_owned());
        match status {
            "delivered" => self.published += 1,
            "unchanged" => self.unchanged += 1,
            "failed" => self.failed += 1,
            "excluded" => self.excluded += 1,
            "superseded" => {
                self.superseded += 1;
                self.record_skip(reason);
            }
            _ => {}
        }
    }

    fn retry_or_fail(&mut self, mut item: RegionalPassItem, reason: &str, at: DateTime<Utc>) {
        item.attempts = item.attempts.saturating_add(1);
        if item.attempts >= MAX_REGIONAL_ITEM_RETRIES {
            self.decide(&item.subscription_id, "failed", reason, at, None);
            return;
        }
        item.not_before_utc = at + Duration::seconds(30);
        self.decide(
            &item.subscription_id,
            "pending",
            reason,
            at,
            Some(item.not_before_utc),
        );
        self.queue.push_back(item);
    }

    fn settle_pending(&mut self, reason: &str, at: DateTime<Utc>) {
        while let Some(item) = self.queue.pop_front() {
            self.decide(&item.subscription_id, "superseded", reason, at, None);
        }
    }

    /// Rehydrate only durable state. Schedule contents always come from a fresh
    /// source response; cold sync rechecks access and the existing send guard.
    fn resume(&mut self, saved: DeliveryRecovery) {
        let metric = saved.metric;
        self.update_id = metric.update_id;
        self.confirm_cold_recipients = true;
        self.detected_at_utc = metric.detected_at_utc;
        self.expected_count = saved.rows.len();
        self.worst_queue_ms = metric.worst_queue_wait_milliseconds;
        self.stages = metric.stage_milliseconds;
        self.durable = true;
        self.dirty.clear();
        self.recipients.clear();
        self.queue.clear();
        for row in saved.rows {
            let id = row.subscription_id.clone();
            match row.status.as_str() {
                "pending" => self.queue.push_back(RegionalPassItem {
                    subscription_id: id.clone(),
                    not_before_utc: row
                        .progress
                        .retry_not_before_utc
                        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
                    retry_regular_turn: true,
                    attempts: row
                        .progress
                        .attempts
                        .clamp(0, i32::from(MAX_REGIONAL_ITEM_RETRIES - 1))
                        as u8,
                }),
                "delivered" => self.published += 1,
                "unchanged" => self.unchanged += 1,
                "superseded" => self.superseded += 1,
                "excluded" => self.excluded += 1,
                _ => self.failed += 1,
            }
            if let Some(first) = row.first_accepted_at_utc.or(row.accepted_at_utc) {
                let last = row.accepted_at_utc.unwrap_or(first);
                self.first_published_utc =
                    Some(self.first_published_utc.map_or(first, |at| at.min(first)));
                self.last_published_utc =
                    Some(self.last_published_utc.map_or(last, |at| at.max(last)));
            }
            self.recipients.insert(id, row);
        }
    }

    async fn checkpoint(
        &mut self,
        ports: &BotPorts,
        config: &BotRuntimeConfig,
        status: &str,
        finished: Option<DateTime<Utc>>,
        deferred: &mut VecDeque<DeferredCheckpoint>,
    ) {
        let name = config.region_display_name(&self.region_id);
        let metric = self.to_delivery_metric(&name, status, finished);
        let changed: Vec<_> = self
            .dirty
            .iter()
            .filter_map(|id| self.recipients.get(id).cloned())
            .collect();
        let path = config.state_db_path();
        match ports
            .ops_store
            .save_delivery_pass(&path, &metric, &changed, self.fingerprint())
            .await
        {
            Ok(()) => {
                self.dirty.clear();
                self.durable = true;
            }
            Err(err) => {
                tracing::warn!(error_type = err.kind_name(), update_id = %metric.update_id, status = %metric.status, "Delivery checkpoint failed");
                // The pass itself retains pending deltas. Terminal snapshots
                // have no next slice and are retried independently of Telegram.
                if let Some(at) = finished {
                    deferred.push_back(DeferredCheckpoint {
                        metric,
                        changed,
                        retry_at: at + Duration::seconds(5),
                    });
                }
            }
        }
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
        let expected = self.expected_count.saturating_sub(self.excluded);
        let status = if status == "completed"
            && (self.published + self.unchanged != expected || self.failed > 0)
        {
            "partial"
        } else {
            status
        };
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
            expected: expected as i32,
            delivered: self.published as i32,
            unchanged: self.unchanged as i32,
            failed: self.failed as i32,
            superseded: self.superseded as i32,
            excluded: self.excluded as i32,
            first_delivery_milliseconds: first_ms,
            worst_delivery_milliseconds: worst_ms,
            worst_queue_wait_milliseconds: self.worst_queue_ms,
            stage_milliseconds: self.stages.clone(),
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
    UnknownSend,
    Blocked,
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

#[derive(Debug, Default, Clone, Copy)]
struct AcceptanceWindow {
    first: Option<DateTime<Utc>>,
    last: Option<DateTime<Utc>>,
}

/// Use the injected slice clock plus monotonic elapsed time. PublishContext.now_utc
/// is the start of the attempt, not when Telegram acknowledged the send.
struct CoordinatorQuotaHook<'a> {
    state: &'a StateHandle,
    source_epoch: Option<(&'static str, (u64, u64, u64))>,
    tracker: Arc<PerChatQuotaTracker>,
    started: Instant,
    origin: DateTime<Utc>,
    accepted: Mutex<AcceptanceWindow>,
    render: Mutex<std::time::Duration>,
}

impl CoordinatorQuotaHook<'_> {
    fn now(&self) -> DateTime<Utc> {
        self.origin + Duration::from_std(self.started.elapsed()).unwrap_or_default()
    }
}

impl RegionalQuotaHook for CoordinatorQuotaHook<'_> {
    fn record_render(&self, elapsed: std::time::Duration) {
        *self.render.lock() += elapsed;
    }

    fn is_current_version(&self) -> bool {
        self.source_epoch.is_none_or(|(source, epoch)| {
            self.state.scoped_reminder_epoch(source, false, None) == epoch
        })
    }

    fn is_at_minute_limit(&self, chat_id: &str, _now_utc: DateTime<Utc>) -> bool {
        self.tracker.is_at_minute_limit(chat_id, self.now())
    }

    fn record_accepted_send(&self, chat_id: &str, _attempt_at_utc: DateTime<Utc>) {
        let at = self.now();
        self.tracker.record_send(chat_id, at);
        let mut window = self.accepted.lock();
        window.first.get_or_insert(at);
        window.last = Some(at);
    }
}

struct DeferredCheckpoint {
    metric: ScheduleDeliveryMetric,
    changed: Vec<ScheduleDeliveryRecipientSnapshot>,
    retry_at: DateTime<Utc>,
}

/// Coordinator for fast regional schedule probing, bounded fan-out bursts, per-chat pacing,
/// delivery metrics, and Data API change-feed hints (`RegionalPublication.cs`).
pub struct RegionalWatchCoordinator {
    watch: RegionalScheduleWatch,
    probe_states: HashMap<String, RegionalProbeState>,
    pending_passes: HashMap<String, RegionalPublicationPass>,
    retired_passes: Vec<RegionalPublicationPass>,
    deferred: VecDeque<DeferredCheckpoint>,
    regular_confirmations: HashMap<String, RegularPublicationConfirmation>,
    quota: Arc<PerChatQuotaTracker>,
    cooldowns: Arc<ChatCooldownTracker>,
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
        Self::with_cooldowns(Arc::new(ChatCooldownTracker::new()))
    }

    pub(crate) fn with_cooldowns(cooldowns: Arc<ChatCooldownTracker>) -> Self {
        Self {
            watch: RegionalScheduleWatch::new(),
            probe_states: HashMap::new(),
            pending_passes: HashMap::new(),
            retired_passes: Vec::new(),
            deferred: VecDeque::new(),
            regular_confirmations: HashMap::new(),
            quota: Arc::new(PerChatQuotaTracker::default()),
            cooldowns,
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
        self.retired_passes
            .extend(self.pending_passes.drain().map(|(_, pass)| pass));
        for key in self.probe_states.keys().cloned().collect::<Vec<_>>() {
            super::health::forget_probe(&key);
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
            super::health::forget_probe(&key);
            self.watch.forget(&key);
            self.retired_passes.extend(self.pending_passes.remove(&key));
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
                    prepared_epoch: source_id_for_region(region_id)
                        .filter(|_| use_api)
                        .map(|source| state.scoped_reminder_epoch(source, false, None)),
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
                super::health::forget_probe(&key);
                self.watch.forget(&key);
                self.retired_passes.extend(self.pending_passes.remove(&key));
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
        let started = Instant::now();
        let base_dir = config.resolved_data_dir();

        for (key, probe) in due {
            if probe.prepared_epoch != probe.source_epoch(state) {
                // A hint is waiting for this lock to set the new minimum snapshot.
                continue;
            }
            let snapshot = fetch_raw_regional_probe(ports, config, &probe, &base_dir).await;
            let _ = self
                .observe_regional_probe_result(
                    ports,
                    state,
                    config,
                    &RegionalProbeObservation {
                        key: &key,
                        snapshot: &snapshot,
                        now_utc: now_utc
                            + Duration::from_std(started.elapsed()).unwrap_or_default(),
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
        let source_epoch = probe.prepared_epoch;
        if probe.source_epoch(state) != source_epoch {
            return Ok(false);
        }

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
        let mut checked_root = None;
        let mut withdrawal_due = false;
        let mut signature: Option<RegionalScheduleSignature> = None;
        let mut source_updated_at: Option<DateTime<Utc>> = None;

        if failure.is_none() {
            match serde_json::from_str::<Value>(schedule_json) {
                Ok(root) => {
                    signature = RegionalScheduleWatch::compute_signature(&root, tz, now_utc);
                    // Missing days are normally ignored by the regional watch.
                    // Reconcile confirmed withdrawals even after a worker restart.
                    if let Some(key) = super::publish::withdrawn_day_key(&root, tz, now_utc)
                        .filter(|_| is_mykolaiv_schedule_source(Some(&probe.source_url)))
                    {
                        withdrawal_due = state.enabled_subscriptions_snapshot().iter().any(|sub| {
                            sub.region_id == probe.region_id
                                && sub.day_messages.get(&key).is_some_and(|d| d.message_id > 0)
                        });
                    }
                    source_updated_at =
                        read_schedule_version_stamp(&root, Some(&probe.source_url), tz, now_utc);
                    checked_root = Some(root);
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
            super::health::probe_result(key, now_utc, probe.interval, false);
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

        let snapshot_id = snapshot
            .source_api_snapshot
            .as_ref()
            .map_or(0, |s| s.snapshot_id);
        if snapshot_id < probe.newest_api_snapshot_id {
            super::health::probe_result(key, now_utc, probe.interval, false);
            return Ok(false);
        }
        probe.newest_api_snapshot_id = snapshot_id;

        if let (Some(stamp), Some(newest)) = (source_updated_at, probe.newest_source_updated_at) {
            if stamp < newest {
                super::health::probe_result(key, now_utc, probe.interval, false);
                return Ok(false);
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

        let mut recovery = None;
        let mut interrupted = false;
        if probe.last_observed_schedule_json.is_none() && !self.pending_passes.contains_key(key) {
            let path = config.state_db_path();
            if let Some(mut saved) = ports
                .ops_store
                .load_delivery_recovery(&path, &delivery_source_key(&probe.region_id))
                .await?
            {
                if saved
                    .metric
                    .data_api_snapshot_id
                    .zip(snapshot.source_api_snapshot.as_ref())
                    .is_some_and(|(old, new)| old > new.snapshot_id)
                    || saved
                        .metric
                        .source_updated_at_utc
                        .zip(source_updated_at)
                        .is_some_and(|(old, new)| old > new)
                {
                    super::health::probe_result(key, now_utc, probe.interval, false);
                    return Ok(false);
                }
                interrupted = true;
                let expected = saved.metric.expected.saturating_add(saved.metric.excluded);
                if saved.fingerprint == signature.fingerprint
                    && expected as usize == saved.rows.len()
                {
                    recovery = Some(saved);
                } else {
                    // Do not reuse recipient decisions from another revision.
                    // Keep the cursor recoverable until its replacement is durable.
                    for row in saved.rows.iter_mut().filter(|r| r.status == "pending") {
                        row.status = "superseded".into();
                        row.progress.reason_code = "newer-update".into();
                        row.progress.last_decision_at_utc = Some(now_utc);
                        row.progress.retry_not_before_utc = None;
                        saved.metric.superseded += 1;
                    }
                    saved.metric.status = "superseded".into();
                    saved.metric.finished_at_utc = Some(now_utc);
                    self.deferred.push_back(DeferredCheckpoint {
                        metric: saved.metric,
                        changed: saved.rows,
                        retry_at: now_utc,
                    });
                }
            }
        }
        if let Some(root) = checked_root {
            super::health::remember_schedule(key, root);
        }
        super::health::probe_result(key, now_utc, probe.interval, true);
        if withdrawal_due && !self.pending_passes.contains_key(key) {
            // Rebuild the baseline without the withdrawn day. Its return,
            // even with identical hours, must count as a new publication.
            self.watch.forget(key);
        }
        let mut observation = self.watch.observe(key, signature.clone(), now_utc);
        if interrupted {
            observation.kind = RegionalWatchObservationKind::Changed;
        }
        let pending_fp = self
            .pending_passes
            .get(key)
            .map(|p| (p.fingerprint().to_string(), p.confirm_cold_recipients));
        let previous_json = probe.last_observed_schedule_json.clone();
        probe.last_observed_schedule_json = Some(schedule_json.to_string());

        if withdrawal_due && pending_fp.is_none() {
            observation.kind = RegionalWatchObservationKind::Changed;
        }
        let can_narrow_groups = !withdrawal_due
            && observation.kind == RegionalWatchObservationKind::Changed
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
            source_epoch,
            schedule_json: schedule_json.to_string(),
            source_updated_at,
            signature: signature.clone(),
            api_snapshot: snapshot.source_api_snapshot.clone(),
        };

        match observation.kind {
            RegionalWatchObservationKind::Changed => {
                let confirm_cold = interrupted
                    || withdrawal_due
                    || reconcile_hint
                    || pending_fp.as_ref().is_some_and(|(_, confirm)| *confirm);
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
                        recovery,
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
                    } else if let Some(mut stale) = self.pending_passes.remove(key) {
                        stale.settle_pending("newer-update", now_utc);
                        stale
                            .checkpoint(
                                ports,
                                config,
                                "superseded",
                                Some(now_utc),
                                &mut self.deferred,
                            )
                            .await;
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
                    } else if let Some(mut stale) = self.pending_passes.remove(key) {
                        stale.settle_pending("newer-update", now_utc);
                        stale
                            .checkpoint(
                                ports,
                                config,
                                "superseded",
                                Some(now_utc),
                                &mut self.deferred,
                            )
                            .await;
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
            recovery,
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
        let update_id = uuid::Uuid::new_v4().simple().to_string();
        let recipients: HashMap<_, _> = members
            .iter()
            .map(|member| {
                let id = member.subscription_id.clone();
                (
                    id.clone(),
                    ScheduleDeliveryRecipientSnapshot {
                        subscription_id: id,
                        status: "pending".into(),
                        accepted_at_utc: None,
                        first_accepted_at_utc: None,
                        publication_key: Some(delivery_publication_key(member)),
                        progress: ScheduleDeliveryRecipientProgress::default(),
                    },
                )
            })
            .collect();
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
            dirty: recipients.keys().cloned().collect(),
            durable: false,
            recipients,
            excluded: 0,
            worst_queue_ms: None,
            stages: BTreeMap::new(),
        };

        let member_ids: HashSet<String> = members
            .iter()
            .map(|m| m.subscription_id.to_ascii_lowercase())
            .collect();
        let mut queued_ids: HashSet<String> = HashSet::new();

        // Keep unfinished tail at the front when superseding a pass
        if let Some(mut unfinished) = self.pending_passes.remove(key) {
            for item in &unfinished.queue {
                let lower = item.subscription_id.to_ascii_lowercase();
                if member_ids.contains(&lower) && queued_ids.insert(lower) {
                    pass.queue.push_back(RegionalPassItem {
                        attempts: 0,
                        not_before_utc: DateTime::<Utc>::UNIX_EPOCH,
                        ..item.clone()
                    });
                }
            }
            unfinished.settle_pending("newer-update", now_utc);
            let name = config.region_display_name(&unfinished.region_id);
            self.deferred.push_back(DeferredCheckpoint {
                metric: unfinished.to_delivery_metric(&name, "superseded", Some(now_utc)),
                changed: unfinished
                    .dirty
                    .iter()
                    .filter_map(|id| unfinished.recipients.get(id).cloned())
                    .collect(),
                retry_at: now_utc,
            });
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

        if let Some(saved) = recovery {
            pass.resume(saved);
        }
        if pass.queue.is_empty() {
            pass.checkpoint(
                ports,
                config,
                "completed",
                Some(now_utc),
                &mut self.deferred,
            )
            .await;
            return Ok(());
        }
        pass.checkpoint(ports, config, "pending", None, &mut self.deferred)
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
        if !config.bot.fast_regional_publication_enabled {
            self.retired_passes
                .extend(self.pending_passes.drain().map(|(_, pass)| pass));
        }
        let slice_clock = Instant::now();
        // Retry one terminal write per slice without re-enqueuing any recipient.
        if self
            .deferred
            .front()
            .is_some_and(|entry| entry.retry_at <= now_utc)
        {
            if let Some(mut entry) = self.deferred.pop_front() {
                if self.pending_passes.values().any(|p| {
                    !p.durable && delivery_source_key(&p.region_id) == entry.metric.source_key
                }) {
                    self.deferred.push_back(entry);
                } else if let Err(err) = ports
                    .ops_store
                    .save_delivery_checkpoint(
                        &config.state_db_path(),
                        &entry.metric,
                        &entry.changed,
                    )
                    .await
                {
                    tracing::warn!(
                        error_type = err.kind_name(),
                        "Deferred delivery checkpoint failed"
                    );
                    entry.retry_at = now_utc + Duration::seconds(30);
                    self.deferred.push_back(entry);
                }
            }
        }
        // Changes to routing or feed epochs are registered synchronously.
        // Persist their terminal state here, without returning them to the queue.
        for mut retired in std::mem::take(&mut self.retired_passes) {
            retired.settle_pending("watch-reset", now_utc);
            retired
                .checkpoint(
                    ports,
                    config,
                    "superseded",
                    Some(now_utc),
                    &mut self.deferred,
                )
                .await;
        }
        if self.pending_passes.is_empty() {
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
                .run_single_pass_slice(
                    ports,
                    state,
                    config,
                    &key,
                    now_utc + Duration::from_std(slice_clock.elapsed()).unwrap_or_default(),
                )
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

        let started = Instant::now();
        if !pass.durable {
            pass.checkpoint(ports, config, "pending", None, &mut self.deferred)
                .await;
            if !pass.durable {
                self.pending_passes.insert(key.to_owned(), pass);
                return Ok(false);
            }
        }
        let tz = config.time_zone();
        let root = serde_json::from_str::<Value>(&pass.data.schedule_json).unwrap_or(Value::Null);
        let day_epochs = resolve_target_day_epochs(&root, tz, now_utc);
        if day_epochs.is_empty() {
            pass.settle_pending("stale-schedule", now_utc);
            pass.checkpoint(
                ports,
                config,
                "superseded",
                Some(now_utc),
                &mut self.deferred,
            )
            .await;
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
        let mut did_work = false;
        let mut published_in_slice = 0;
        let mut remaining = pass.queue.len();

        // A change hint invalidates the source cache before waiting for this coordinator.
        // Carry the same revision through rendering and the Telegram send gate.
        let source_epoch = source_id_for_region(&pass.region_id).zip(pass.data.source_epoch);
        let mut newly_confirmed = Vec::new();
        while remaining > 0 && published_in_slice < slice_limit && started.elapsed() < slice_budget
        {
            let Some(mut item) = pass.queue.pop_front() else {
                break;
            };
            remaining -= 1;
            let hook = CoordinatorQuotaHook {
                state,
                source_epoch,
                tracker: Arc::clone(&self.quota),
                started,
                origin: now_utc,
                accepted: Mutex::default(),
                render: Mutex::default(),
            };
            if !hook.is_current_version() {
                pass.queue.push_front(item);
                break;
            }
            let at = hook.now();
            if item.not_before_utc > at {
                pass.queue.push_back(item);
                continue;
            }

            let id = &item.subscription_id;
            let Some(mut sub) = state.latest_subscription_for_publish(id) else {
                pass.decide(id, "superseded", "gone", at, None);
                did_work = true;
                continue;
            };
            if pass
                .recipients
                .get(id)
                .and_then(|row| row.publication_key.as_ref())
                .is_some_and(|key| *key != delivery_publication_key(&sub))
            {
                pass.decide(id, "superseded", "changed-target", at, None);
                did_work = true;
                continue;
            }
            if let Some(until) = self.try_get_regional_chat_delay(&sub.channel_chat_id, at) {
                pass.throttled += 1;
                let reason = if self.cooldowns.is_cooling_down(&sub.channel_chat_id, at) {
                    "telegram-cooldown"
                } else {
                    "chat-quota"
                };
                item.not_before_utc = until;
                pass.decide(id, "pending", reason, at, Some(until));
                pass.queue.push_back(item);
                continue;
            }

            did_work = true;
            pass.begin_attempt(id, at);
            let mut skip =
                self.evaluate_regional_candidate(&pass, &sub, &root, &day_epochs, config, state);
            let cold = pass.confirm_cold_recipients
                && (skip == Some("unconfirmed")
                    || (item.retry_regular_turn
                        && !matches!(skip, Some("gone" | "paused" | "region" | "route"))));
            let ctx = PublishContext::new(
                ports,
                state,
                config,
                &self.cooldowns,
                SendLane::Background,
                at,
            )
            .with_regional_quota(&hook);

            if !cold {
                if skip.is_none() && is_known_unchanged_group(&pass, &sub, ports) {
                    pass.decide(id, "unchanged", "unchanged", hook.now(), None);
                    continue;
                }
                if skip.is_none() {
                    let check = Instant::now();
                    skip = evaluate_regional_house(&ctx, &pass, &sub).await;
                    *pass.stages.entry("access".into()).or_default() +=
                        check.elapsed().as_secs_f64() * 1000.0;
                }
            }
            // A fresh regional change must not wait for the next scheduled
            // sweep just because the address now needs a qualified caption.
            let result = if cold || skip == Some("house-reference") {
                item.retry_regular_turn = true;
                sync_subscription_batch(
                    &ctx,
                    std::slice::from_ref(&sub),
                    &enabled,
                    false,
                    pass.use_api,
                )
                .await
                .map(|report| {
                    let confirmed = !report.confirmed.is_empty();
                    newly_confirmed.extend(report.confirmed);
                    if report.failed > 0 {
                        RegionalCandidateOutcome::Failed
                    } else if !report.completed {
                        // A pending send guard is not a failed attempt. Recheck
                        // after its cooldown instead of exhausting all retries.
                        RegionalCandidateOutcome::Throttled
                    } else if hook.accepted.lock().first.is_some() {
                        RegionalCandidateOutcome::Published
                    } else if confirmed {
                        RegionalCandidateOutcome::Unchanged
                    } else {
                        RegionalCandidateOutcome::Superseded
                    }
                })
            } else {
                if let Some(reason) = skip {
                    if reason == "house-unreadable" {
                        pass.retry_or_fail(item, reason, hook.now());
                    } else {
                        pass.decide(id, "superseded", reason, hook.now(), None);
                    }
                    continue;
                }
                publish_regional_candidate(
                    &ctx,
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
                .await
            };

            let finished = hook.now();
            let render_ms = hook.render.lock().as_secs_f64() * 1000.0;
            if render_ms > 0.0 {
                *pass.stages.entry("render".into()).or_default() += render_ms;
            }
            let window = *hook.accepted.lock();
            pass.record_acceptance(id, window);
            if window.first.is_some() {
                published_in_slice += 1;
            }
            if !hook.is_current_version()
                && window.last.is_none()
                && matches!(&result, Ok(RegionalCandidateOutcome::Superseded))
            {
                // Release the coordinator for the new hint. A hint can be a duplicate,
                // so keep the unsent item unless the pass is actually replaced.
                item.not_before_utc = finished + Duration::seconds(1);
                pass.decide(
                    id,
                    "pending",
                    "source-refresh",
                    finished,
                    Some(item.not_before_utc),
                );
                pass.queue.push_front(item);
                break;
            }
            match result {
                Ok(RegionalCandidateOutcome::Published | RegionalCandidateOutcome::Unchanged) => {
                    // Never infer Telegram acceptance from processed counts, cached message
                    // IDs, or the number of changed days. The hook is the only positive proof.
                    pass.decide(id, "unchanged", "unchanged", finished, None);
                }
                Ok(RegionalCandidateOutcome::Superseded) => {
                    let reason = if cold { "unconfirmed" } else { "superseded" };
                    pass.decide(id, "superseded", reason, finished, None);
                }
                Ok(RegionalCandidateOutcome::Throttled) => {
                    pass.throttled += 1;
                    let cooldown = self
                        .cooldowns
                        .cooldown_until(&sub.channel_chat_id, finished);
                    let retry = cooldown.unwrap_or_else(|| finished + Duration::seconds(30));
                    let reason = if cooldown.is_some() {
                        "rate-limited"
                    } else {
                        "pending-publication"
                    };
                    item.not_before_utc = retry;
                    pass.decide(id, "pending", reason, finished, Some(retry));
                    pass.queue.push_back(item);
                }
                Ok(RegionalCandidateOutcome::Blocked) => {
                    pass.decide(id, "excluded", "blocked", finished, None);
                }
                Ok(RegionalCandidateOutcome::FailedPermanent) => {
                    pass.decide(id, "failed", "telegram-error", finished, None);
                }
                Ok(RegionalCandidateOutcome::UnknownSend) => {
                    // The publication guard owns the uncertain interval. A retry at
                    // the next normal sync must recheck that guard before resending.
                    pass.decide(id, "failed", "unknown-send", finished, None);
                }
                Ok(RegionalCandidateOutcome::Failed) => {
                    pass.retry_or_fail(item, if cold { "sync-error" } else { "failed" }, finished);
                }
                Err(err) => {
                    // One failed SQLite/transport call must not discard the rest of the pass.
                    if let Some(row) = pass.recipients.get_mut(id) {
                        row.progress.last_error = Some(err.kind_name().to_owned());
                    }
                    if err.is_cancelled() {
                        pass.decide(id, "pending", "pending-publication", finished, None);
                        pass.queue.push_front(item);
                        pass.checkpoint(ports, config, "pending", None, &mut self.deferred)
                            .await;
                        self.pending_passes.insert(key.to_owned(), pass);
                        return Err(err);
                    }
                    tracing::warn!(
                        error_type = err.kind_name(),
                        "Regional delivery attempt failed"
                    );
                    if window.last.is_some() {
                        // Acknowledge the side effect, but surface failure to persist the result.
                        pass.decide(id, "failed", "post-send-error", finished, None);
                    } else {
                        pass.retry_or_fail(item, "delivery-exception", finished);
                    }
                }
            }
        }
        self.record_regular_confirmations(newly_confirmed);

        if pass.queue.is_empty() {
            let finished = now_utc + Duration::from_std(started.elapsed()).unwrap_or_default();
            pass.checkpoint(
                ports,
                config,
                "completed",
                Some(finished),
                &mut self.deferred,
            )
            .await;
        } else {
            if !pass.dirty.is_empty() {
                pass.checkpoint(ports, config, "pending", None, &mut self.deferred)
                    .await;
            }
            self.pending_passes.insert(key.to_owned(), pass);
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
        epoch: RegionalEpoch,
        now_utc: DateTime<Utc>,
    ) -> Option<bool> {
        if !config.bot.enabled
            || !config.bot.fast_regional_publication_enabled
            || !config.data_api_configured()
        {
            return Some(true);
        }
        if snapshot_id <= 0
            || source_id.trim().is_empty()
            || state.scoped_reminder_epoch(source_id, false, None) != epoch
        {
            return Some(false);
        }
        self.refresh_probe_keys(state, config, now_utc);
        let route_keys: Vec<String> = self
            .probe_states
            .iter()
            .filter(|(_, st)| st.use_api && source_id_for_region(&st.region_id) == Some(source_id))
            .map(|(k, _)| k.clone())
            .collect();

        // A concurrent poll must not re-enable an older snapshot while the
        // change-feed request is outside the coordinator lock.
        let mut needs_fetch = false;
        let mut pending = false;
        for key in &route_keys {
            let Some(probe) = self.probe_states.get_mut(key) else {
                continue;
            };
            probe.prepared_epoch = Some(epoch);
            probe.newest_api_snapshot_id = probe.newest_api_snapshot_id.max(snapshot_id);
            if probe.reconciled_hint_snapshot_id < snapshot_id {
                needs_fetch = true;
            } else if let Some(pass) = self.pending_passes.get_mut(key) {
                pending = true;
                // A retry of an already validated snapshot does not require
                // another API call, unless a newer revision is outstanding.
                if pass
                    .data
                    .api_snapshot
                    .as_ref()
                    .is_some_and(|s| s.snapshot_id >= probe.newest_api_snapshot_id)
                    && pass.data.source_epoch.is_some_and(|old| old.0 == epoch.0)
                {
                    pass.data.source_epoch = Some(epoch);
                } else {
                    needs_fetch = true;
                }
            }
        }
        (!needs_fetch).then_some(!pending)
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
        epoch: RegionalEpoch,
        region: &dtek_core::models::DtekDataApiRegionSchedule,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        if region.snapshot_id < snapshot_id
            || region.is_stale
            || state.scoped_reminder_epoch(source_id, false, None) != epoch
        {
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
            if already_reconciled && !self.pending_passes.contains_key(key) {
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
        let epoch = state.scoped_reminder_epoch(source_id, false, None);
        if let Some(done) =
            self.prepare_regional_change_hint(state, config, source_id, snapshot_id, epoch, now_utc)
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
            epoch,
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
                match process_house_outage_notification(
                    house_coordinator,
                    &ctx,
                    &sub,
                    &personal,
                    &expected_target,
                    Some(event_id),
                )
                .await
                {
                    Ok(done) => completed &= done,
                    Err(err) if err.is_cancelled() => return Err(err),
                    Err(err) => {
                        tracing::warn!(
                            error_type = err.kind_name(),
                            "Address notification deferred"
                        );
                        completed = false;
                    }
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
            Err(err) if err.is_cancelled() => return Err(err),
            Err(err) => {
                tracing::warn!(error_type = err.kind_name(), "Address lookup deferred");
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
    sync_address_hint_recipients(&ctx, &subs, &enabled).await
}

async fn sync_address_hint_recipients(
    ctx: &PublishContext<'_>,
    subs: &[ChannelSubscriptionState],
    enabled: &[ChannelSubscriptionState],
) -> BotResult<(bool, Vec<ConfirmedRegularPublication>)> {
    // A single address can feed several different chats. Keep successful
    // confirmations even if one target fails, and retry the hint via the feed.
    let mut completed = true;
    let mut confirmed = Vec::new();
    let started = Instant::now();
    for sub in subs {
        let now = ctx.now_utc + Duration::from_std(started.elapsed()).unwrap_or_default();
        let current = ctx.with_now_utc(now);
        match sync_subscription_batch(&current, std::slice::from_ref(sub), enabled, false, true)
            .await
        {
            Ok(report) => {
                completed &= report.completed;
                confirmed.extend(report.confirmed);
                if report.data_api_rate_limited {
                    break;
                }
            }
            Err(err) if err.is_cancelled() => return Err(err),
            Err(err) => {
                completed = false;
                tracing::warn!(
                    error_type = err.kind_name(),
                    "Address schedule sync deferred"
                );
                if super::source_sync::is_data_api_rate_limited_error(&err) {
                    break;
                }
            }
        }
    }
    Ok((completed, confirmed))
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
    if is_mykolaiv_schedule_source(Some(source_url)) {
        return Duration::seconds(dtek_net::mykolaiv::MYKOLAIV_CONFIRM_SECS);
    }
    let cache_secs = config.bot.dtek_schedule_cache_seconds.clamp(0, 60);
    let configured = if config.bot.regional_schedule_watch_seconds > 0 {
        config.bot.regional_schedule_watch_seconds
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
        && lookup.disposition == dtek_core::models::DtekAddressLookupDisposition::ReferenceOnly
    {
        return Some("house-reference");
    }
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
    recovery: Option<DeliveryRecovery>,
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
                fresh_outage_info: None,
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
                    .start_cooldown(&sub.channel_chat_id, failure, ctx.now_utc, None)
                    .await;
                return Ok(RegionalCandidateOutcome::Throttled);
            }
            if ctx.is_requested_publication_current(&sub.subscription_id, &target, user_revision) {
                let handled = handle_telegram_chat_failure(ctx, sub, failure).await?;
                if handled {
                    permanent = true;
                }
            }
            if crate::state::is_blocked_user_telegram_failure(
                &sub.channel_chat_id,
                failure.status_code,
                failure.error_text.as_deref(),
            ) {
                return Ok(RegionalCandidateOutcome::Blocked);
            }
            if !failure.is_explicit_rejection {
                return Ok(RegionalCandidateOutcome::UnknownSend);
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
            let expected = publication_snapshot_fingerprint(sub);
            let send_res = ctx
                .ports
                .telegram
                .send_publication_text(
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
                    &|| {
                        ctx.is_publication_snapshot_current(
                            &sub.subscription_id,
                            &expected,
                            user_revision,
                        )
                    },
                )
                .await?;
            if send_res.success && send_res.message_id.is_some_and(|id| id > 0) {
                if let Some(hook) = ctx.regional_quota {
                    hook.record_accepted_send(&sub.channel_chat_id, ctx.now_utc);
                }
                return Ok(RegionalCandidateOutcome::Published);
            }
            if send_res.status_code == Some(409)
                && send_res.error_text.as_deref() == Some("publication_superseded")
            {
                return Ok(RegionalCandidateOutcome::Superseded);
            }
            if is_rate_limited(&send_res) {
                ctx.cooldowns
                    .start_cooldown(&sub.channel_chat_id, &send_res, ctx.now_utc, None)
                    .await;
                return Ok(RegionalCandidateOutcome::Throttled);
            }
            if !send_res.is_explicit_rejection {
                return Ok(RegionalCandidateOutcome::UnknownSend);
            }
            if ctx.is_requested_publication_current(&sub.subscription_id, &target, user_revision) {
                handle_telegram_chat_failure(ctx, sub, &send_res).await?;
            }
            return Ok(RegionalCandidateOutcome::FailedPermanent);
        }
    }

    Ok(if sends > 0 {
        RegionalCandidateOutcome::Published
    } else {
        RegionalCandidateOutcome::Unchanged
    })
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    use crate::state::BotRuntimeState;
    use crate::test_doubles::MockBotHarness;
    use dtek_core::time::{local_day_epoch, KYIV_TZ};
    use serde_json::json;

    #[test]
    fn quota_times_start_at_acknowledgement_even_after_a_slow_request() {
        let origin = DateTime::<Utc>::UNIX_EPOCH;
        let (_runtime, state) = BotRuntimeState::new();
        let hook = CoordinatorQuotaHook {
            state: &state,
            source_epoch: Some((
                "dtek-kyiv",
                state.scoped_reminder_epoch("dtek-kyiv", false, None),
            )),
            tracker: Arc::default(),
            started: Instant::now() - std::time::Duration::from_secs(5),
            origin,
            accepted: Mutex::default(),
            render: Mutex::default(),
        };
        hook.record_accepted_send("test", origin);
        let first = hook.accepted.lock().first;
        assert!(first.is_some_and(|at| at >= origin + Duration::seconds(5)));
        hook.record_accepted_send("test", origin);
        let window = *hook.accepted.lock();
        assert_eq!(first, window.first);
        assert!(window.last >= window.first);
        state.bump_region_change_epoch("dtek-dnipro");
        assert!(hook.is_current_version());
        state.bump_region_change_epoch("dtek-kyiv");
        assert!(!hook.is_current_version());
    }

    fn setup_delivery_fixture(
        harness: &MockBotHarness,
        cfg: &mut BotRuntimeConfig,
        runtime: &mut BotRuntimeState,
    ) -> (DateTime<Utc>, DtekRegionSnapshot) {
        cfg.bot.enabled = true;
        cfg.bot.fast_regional_publication_enabled = true;
        cfg.bot.fast_regional_publication_site_probe_enabled = true;
        cfg.bot.regional_publication_slice_limit = 8;
        cfg.bot
            .region_sources
            .insert("kyiv".into(), "https://example.test".into());
        cfg.data_api.enabled = false;
        let now = DateTime::<Utc>::UNIX_EPOCH + Duration::days(20_000) + Duration::hours(7);
        let today = local_day_epoch(now.with_timezone(&KYIV_TZ).date_naive(), KYIV_TZ);
        let mut hours = serde_json::Map::new();
        let mut tz = serde_json::Map::new();
        for h in 0..24 {
            hours.insert(
                (h + 1).to_string(),
                json!(if h == 15 { "no" } else { "yes" }),
            );
            tz.insert(
                (h + 1).to_string(),
                json!([
                    format!("{h:02}-{:02}", h + 1),
                    format!("{h:02}:00"),
                    format!("{:02}:00", h + 1)
                ]),
            );
        }
        let root = json!({
            "fact": {"today": today, "data": {(today.to_string()): {"GPV1.1": hours}}},
            "preset": {"time_zone": tz, "sch_names": {"GPV1.1": "Група 1.1"}}
        });
        let snapshot = DtekRegionSnapshot::ok(root.to_string(), HashMap::new(), None, None);
        harness
            .collector
            .snapshots
            .lock()
            .insert("kyiv".into(), snapshot.clone());
        for id in ["1", "2", "3"] {
            let sub = ChannelSubscriptionState {
                subscription_id: id.to_owned(),
                owner_user_id: 42,
                channel_chat_id: format!("-10{id}"),
                region_id: "kyiv".into(),
                enabled: true,
                group_key: Some("GPV1.1".into()),
                manual_group_key: Some("GPV1.1".into()),
                ..Default::default()
            };
            runtime.persistent.subscriptions.insert(id.to_owned(), sub);
        }
        runtime.publish_snapshot();
        (now, snapshot)
    }

    #[tokio::test]
    async fn stale_slice_stays_paused_until_a_current_snapshot_arrives() -> anyhow::Result<()> {
        let harness = MockBotHarness::new();
        let ports = harness.ports();
        let mut cfg = BotRuntimeConfig::default();
        let (mut runtime, handle) = BotRuntimeState::new();
        let (now, snapshot) = setup_delivery_fixture(&harness, &mut cfg, &mut runtime);
        cfg.data_api.enabled = true;
        cfg.data_api.base_url = "https://example.test".into();
        cfg.data_api.service_token = "test".into();
        let key = RegionalWatchCoordinator::regional_key("kyiv", true);
        let source = "dtek-kyiv";
        let root: Value = serde_json::from_str(&snapshot.schedule_json)?;
        let mut region = dtek_core::models::DtekDataApiRegionSchedule {
            source_id: source.into(),
            snapshot_id: 1,
            fact: root["fact"].clone(),
            preset: root["preset"].clone(),
            observed_at: now.to_rfc3339(),
            ..Default::default()
        };
        let mut coord = RegionalWatchCoordinator::new();
        coord.refresh_probe_keys(&handle, &cfg, now);
        let before = handle.scoped_reminder_epoch(source, false, None);
        coord
            .apply_regional_change_hint(&ports, &handle, &cfg, source, 1, before, &region, now)
            .await?;
        let pass_id = coord.pending_passes[&key].update_id.clone();

        // The feed invalidates before waiting for the coordinator lock.
        handle.bump_region_change_epoch(source);
        assert!(
            !coord
                .run_regional_publication_burst(&ports, &handle, &cfg, now)
                .await?
        );
        assert_eq!(coord.pending_passes[&key].queue.len(), 3);
        assert!(harness.telegram.recorded_calls().is_empty());

        let current = handle.scoped_reminder_epoch(source, false, None);
        assert_eq!(
            coord.prepare_regional_change_hint(&handle, &cfg, source, 2, current, now),
            None
        );
        // Neither an old poll nor a request started before the hint may resume the pass.
        coord
            .apply_regional_change_hint(&ports, &handle, &cfg, source, 1, current, &region, now)
            .await?;
        region.snapshot_id = 2;
        coord
            .apply_regional_change_hint(&ports, &handle, &cfg, source, 2, before, &region, now)
            .await?;
        assert!(
            !coord
                .run_regional_publication_slice(&ports, &handle, &cfg, now)
                .await?
        );

        // A new snapshot with identical contents resumes the same pending recipients.
        coord
            .apply_regional_change_hint(&ports, &handle, &cfg, source, 2, current, &region, now)
            .await?;
        let pending = &coord.pending_passes[&key];
        assert_eq!(pending.update_id, pass_id);
        assert_eq!(pending.data.source_epoch, Some(current));
        assert_eq!(pending.queue.len(), 3);

        handle.bump_region_change_epoch(source);
        let duplicate = handle.scoped_reminder_epoch(source, false, None);
        assert_eq!(
            coord.prepare_regional_change_hint(&handle, &cfg, source, 2, duplicate, now),
            Some(false)
        );
        assert_eq!(
            coord.pending_passes[&key].data.source_epoch,
            Some(duplicate)
        );
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_pass_recovers_only_pending_and_retries_terminal_write(
    ) -> anyhow::Result<()> {
        use crate::adapters::SqliteOperationalStoresAdapter;
        let temp = tempfile::tempdir()?;
        let harness = MockBotHarness::new();
        let mut ports = harness.ports();
        ports.ops_store = Arc::new(SqliteOperationalStoresAdapter::default());
        let mut cfg = BotRuntimeConfig::default();
        let (mut runtime, handle) = BotRuntimeState::new();
        let (now, snapshot) = setup_delivery_fixture(&harness, &mut cfg, &mut runtime);
        cfg.bot.data_directory = temp.path().to_string_lossy().into_owned();
        cfg.bot.regional_publication_slice_limit = 1;
        let key = RegionalWatchCoordinator::regional_key("kyiv", false);
        let mut coord = RegionalWatchCoordinator::new();
        coord.refresh_probe_keys(&handle, &cfg, now);
        let observation = RegionalProbeObservation {
            key: &key,
            snapshot: &snapshot,
            now_utc: now,
            reconcile_hint: true,
        };
        coord
            .observe_regional_probe_result(&ports, &handle, &cfg, &observation)
            .await?;
        coord
            .run_regional_publication_slice(&ports, &handle, &cfg, now)
            .await?;
        let first = &coord.pending_passes[&key];
        assert_eq!((first.published, first.queue.len()), (1, 2));
        let update_id = first.update_id.clone();
        runtime.drain_commands();
        drop(coord);
        ports.ops_store = Arc::new(SqliteOperationalStoresAdapter::default());
        let mut resumed = RegionalWatchCoordinator::new();
        let then = now + Duration::seconds(15);
        resumed.refresh_probe_keys(&handle, &cfg, then);
        resumed
            .observe_regional_probe_result(
                &ports,
                &handle,
                &cfg,
                &RegionalProbeObservation {
                    now_utc: then,
                    reconcile_hint: false,
                    ..observation
                },
            )
            .await?;
        let recovered = &resumed.pending_passes[&key];
        assert_eq!(recovered.update_id, update_id);
        assert_eq!((recovered.published, recovered.queue.len()), (1, 2));
        let path = cfg.state_db_path();
        rusqlite::Connection::open(&path)?.execute_batch(
            "CREATE TRIGGER simulate_busy BEFORE UPDATE ON schedule_delivery_updates
             BEGIN SELECT RAISE(ABORT, 'simulated contention'); END;",
        )?;
        cfg.bot.regional_publication_slice_limit = 8;
        resumed
            .run_regional_publication_slice(&ports, &handle, &cfg, then)
            .await?;
        assert_eq!(resumed.pending_pass_count(), 0);
        assert_eq!(resumed.deferred.len(), 1);
        let sent = harness.telegram.recorded_calls().len();
        rusqlite::Connection::open(&path)?.execute_batch("DROP TRIGGER simulate_busy;")?;
        resumed
            .run_regional_publication_slice(&ports, &handle, &cfg, then + Duration::seconds(15))
            .await?;
        assert_eq!(sent, harness.telegram.recorded_calls().len());
        assert!(resumed.deferred.is_empty());
        let (metric, _) = ports
            .ops_store
            .load_delivery_update(&path, &update_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing delivery summary"))?;
        assert!(metric.is_complete());
        assert_eq!(metric.delivered, 3);
        assert!(ports
            .ops_store
            .load_delivery_recovery(&path, &metric.source_key)
            .await?
            .is_none());
        Ok(())
    }

    #[tokio::test]
    async fn address_hint_preserves_confirmations_after_one_sqlite_failure() -> BotResult<()> {
        let harness = MockBotHarness::new();
        let ports = harness.ports();
        let mut cfg = BotRuntimeConfig::default();
        let (mut runtime, handle) = BotRuntimeState::new();
        let (now, _) = setup_delivery_fixture(&harness, &mut cfg, &mut runtime);
        let cooldowns = ChatCooldownTracker::new();
        let ctx = PublishContext::new(&ports, &handle, &cfg, &cooldowns, SendLane::Background, now);
        let subs = ["1", "2", "3"].map(|id| runtime.persistent.subscriptions[id].clone());
        *harness.state_store.fail_delivery_once.lock() = Some("2".into());
        let (done, confirmed) = sync_address_hint_recipients(&ctx, &subs, &subs).await?;
        assert!(!done);
        let ids: Vec<_> = confirmed
            .iter()
            .map(|c| c.subscription_id.as_str())
            .collect();
        assert_eq!(ids, ["1", "3"]);
        runtime.drain_commands();
        let (done, confirmed) = sync_address_hint_recipients(&ctx, &subs, &subs).await?;
        assert!(done);
        assert_eq!(confirmed.len(), 3);
        let photos = harness
            .telegram
            .recorded_calls()
            .into_iter()
            .filter(|call| {
                matches!(
                    call,
                    crate::test_doubles::RecordedTelegramCall::SendPhoto { .. }
                )
            })
            .count();
        assert_eq!(photos, 3);
        Ok(())
    }

    #[tokio::test]
    async fn cold_sync_does_not_count_noop_as_sent_and_one_error_keeps_the_tail() -> BotResult<()> {
        let harness = MockBotHarness::new();
        let ports = harness.ports();
        let mut cfg = BotRuntimeConfig::default();
        let (mut runtime, handle) = BotRuntimeState::new();
        let (now, snapshot) = setup_delivery_fixture(&harness, &mut cfg, &mut runtime);
        let key = RegionalWatchCoordinator::regional_key("kyiv", false);
        *harness.state_store.fail_delivery_once.lock() = Some("2".into());
        for replay in [false, true] {
            let mut coord = RegionalWatchCoordinator::new();
            coord.refresh_probe_keys(&handle, &cfg, now);
            coord
                .observe_regional_probe_result(
                    &ports,
                    &handle,
                    &cfg,
                    &RegionalProbeObservation {
                        key: &key,
                        snapshot: &snapshot,
                        now_utc: now,
                        reconcile_hint: true,
                    },
                )
                .await?;
            assert_eq!(coord.pending_pass_count(), 1);
            coord
                .run_regional_publication_slice(&ports, &handle, &cfg, now)
                .await?;
            runtime.drain_commands();
            if !replay {
                let latest = harness.ops_store.delivery_metrics.lock().last().cloned();
                assert!(latest.is_some_and(|m| m.delivered == 2 && m.remaining() == 1));
                let pending = &coord.pending_passes[&key];
                assert_eq!(
                    pending.recipients["2"].progress.last_error.as_deref(),
                    Some("StorageError")
                );
                assert_eq!(pending.recipients["3"].status, "delivered");
                coord
                    .run_regional_publication_slice(
                        &ports,
                        &handle,
                        &cfg,
                        now + Duration::seconds(32),
                    )
                    .await?;
                runtime.drain_commands();
            }
            let metrics = harness.ops_store.delivery_metrics.lock();
            let last = &metrics[metrics.len() - 1];
            assert!(last.is_complete(), "{last:?}");
            assert_eq!(last.remaining(), 0);
            if replay {
                assert_eq!((last.delivered, last.unchanged), (0, 3));
                assert!(last.first_delivery_milliseconds.is_none());
            } else {
                assert_eq!((last.delivered, last.unchanged), (3, 0));
                let rows = harness.ops_store.delivery_rows.lock();
                let row = &rows[&last.update_id]["2"];
                assert_eq!(row.progress.attempts, 2);
                assert!(row.accepted_at_utc > row.progress.first_attempt_at_utc);
            }
        }
        Ok(())
    }
}
