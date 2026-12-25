//! Single-owner `LocalSet` bot runtime state, copy-on-write snapshot publication,
//! background-to-main-loop `StateCommand` channel, quiet-hours snapshot cache,
//! blocked-user & missing-chat & chat-rename tracking, and state normalization.
//!
//! Architecture (replaces C# `UpdateInterleaver : SynchronizationContext` + `AsyncLocal`):
//! - ONLY the main update loop on the `tokio::task::LocalSet` owns and mutates `BotRuntimeState`
//!   (held in `Rc<RefCell<BotRuntimeState>>`, never borrowed across `.await`).
//! - Background loops read immutable `Arc<BotPersistentState>` snapshots from a `watch::Receiver`
//!   and post mutations via `StateHandle::post` / `StateHandle::call`, which wakes the main loop's
//!   `getUpdates` long poll via `Arc<Notify>` so mutations apply promptly without races.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Timelike, Utc};
use parking_lot::RwLock;
use rand::Rng;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use uuid::Uuid;

use dtek_core::models::{
    BotDataApiBinding, BotDataApiBindingCutoverState, BotDataApiBootstrapCheckpoint,
    BotPersistentState, ChannelSubscriptionState, DayMessageState, DtekDataApiSubscription,
    PostAppearanceSettings, QuietHoursRange, SetupSessionState, SetupStep, SourceSyncRegionState,
    SubscriptionChangeHistoryItem, TelegramChatDto, TelegramMessageDto, TelegramUpdateDto,
    WebAppSubmissionReceipt,
};

use crate::error::{BotLogicError, BotResult};
use crate::parsing::{is_within_quiet_hours, kind_token, try_resolve_input_command};
use crate::polling::{StateCheckSchedule, UpdateFailureTracker, UpdateRoute};
use crate::ports::BotRuntimeConfig;

/// Pause error recorded when Telegram returns 403 "bot was blocked by the user".
pub const BLOCKED_BY_USER_PAUSE_ERROR: &str = "Telegram: bot was blocked by the user.";

/// Pause error recorded when Telegram returns 400/403 "chat not found".
pub const TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR: &str =
    "Публікацію призупинено. Боту бракує прав на надсилання повідомлень у цей чат.";
pub const MISSING_TELEGRAM_CHAT_PAUSE_ERROR: &str = "Telegram: chat not found. Publication paused.";

/// Refresh cadence for the quiet-hours chat window snapshot (`QuietHours.cs:12`).
pub const QUIET_HOURS_REFRESH: Duration = Duration::from_secs(30);

/// Pending admin broadcast confirmation state.
#[derive(Debug, Clone)]
pub struct PendingAdminBroadcastState {
    pub awaiting_text: bool,
    pub message_text: String,
    pub created_at_utc: DateTime<Utc>,
}

/// Cached Telegram insights for one channel/group inspected in `/admin`.
#[derive(Debug, Clone)]
pub struct AdminChatInsights {
    pub fetched_at_utc: DateTime<Utc>,
    pub member_count: Option<i64>,
    pub username: Option<String>,
    pub title: Option<String>,
    pub failed: bool,
}

/// Boxed payload for [`StateCommand::UpdateDataApiCache`] to keep enum size compact.
#[derive(Debug, Default)]
pub struct DataApiCacheUpdate {
    pub checkpoint: Option<BotDataApiBootstrapCheckpoint>,
    pub saved_bindings: Option<HashMap<String, BotDataApiBinding>>,
    pub saved_binding_upsert: Option<BotDataApiBinding>,
    pub binding_cutovers: Option<HashMap<String, BotDataApiBindingCutoverState>>,
    pub cutover_upsert: Option<BotDataApiBindingCutoverState>,
    pub regional_activations: Option<HashMap<String, String>>,
    pub regional_activation: Option<(String, String)>,
    pub operator_approvals: Option<HashMap<String, String>>,
}

/// Lock-free snapshot of cached Data API routing metadata shared with background loops.
#[derive(Debug, Clone, Default)]
pub struct DataApiRoutingSnapshot {
    pub checkpoint: Option<BotDataApiBootstrapCheckpoint>,
    pub saved_bindings: HashMap<String, BotDataApiBinding>,
    pub binding_cutovers: HashMap<String, BotDataApiBindingCutoverState>,
    pub operator_approvals: HashMap<String, String>,
    pub regional_activations: HashMap<String, String>,
}

/// Targeted patch for background schedule/address sync metadata, preserving concurrent user
/// edits (`enabled`, `post_appearance_settings`, `day_messages`, and deletion tombstones).
#[derive(Debug, Clone)]
pub struct SubscriptionSyncPatch {
    pub subscription_id: String,
    pub expected_target: String,
    pub expected_owner_revision: i64,
    pub group_key: Option<String>,
    pub group_label: Option<String>,
    pub last_confirmed_group_key: Option<String>,
    pub last_confirmed_line_count: i32,
    pub line_selection_needs_confirmation: bool,
    pub selected_line_id: String,
    pub last_outage_info_text: Option<String>,
    pub last_outage_info_change_key: Option<String>,
    pub updated_at_utc: DateTime<Utc>,
}

/// Mutation commands sent from background loops to the single-owner update loop.
pub enum StateCommand {
    /// Replace or insert a subscription snapshot (copy-on-write).
    UpsertSubscription {
        subscription: Box<ChannelSubscriptionState>,
        reply: Option<oneshot::Sender<()>>,
    },
    /// Patch background-resolved group/line/outage fields if the subscription still exists
    /// and matches `expected_target` and `expected_owner_revision`.
    PatchSubscriptionSync(Box<SubscriptionSyncPatch>),
    /// Update a single day message on a subscription if it still exists and matches target.
    UpdateDayMessage {
        subscription_id: String,
        day_key: String,
        day_state: Box<DayMessageState>,
        reply: Option<oneshot::Sender<bool>>,
    },
    /// Remove specific obsolete or rolled-back day messages without overwriting user settings.
    RemoveDayMessages {
        subscription_id: String,
        day_keys: Vec<String>,
        updated_at_utc: DateTime<Utc>,
    },
    /// Prune expired daily change-history items on an existing subscription.
    PruneChangeHistory {
        subscription_id: String,
        tz: chrono_tz::Tz,
        now_utc: DateTime<Utc>,
    },
    /// Append a daily change-history entry on an existing subscription if target still matches.
    AppendChangeHistoryEntry {
        subscription_id: String,
        expected_target: String,
        entry: SubscriptionChangeHistoryItem,
        tz: chrono_tz::Tz,
        now_utc: DateTime<Utc>,
    },
    /// Record or clear sync error metadata on a subscription.
    SetSyncError {
        subscription_id: String,
        last_sync_error: Option<String>,
        last_owner_notified_sync_error: Option<String>,
        clear_owner_notified: bool,
    },
    /// Clear an obsolete `manual_group_key` on an address subscription so it returns to
    /// automatic group detection after an operator queue-scheme change.
    ClearObsoleteManualGroup {
        subscription_id: String,
        expected_target: String,
        updated_at_utc: DateTime<Utc>,
    },
    /// A late group-only warning must not mark a replacement group as obsolete.
    MarkObsoleteGroup {
        subscription_id: String,
        expected_target: String,
        marker: String,
        updated_at_utc: DateTime<Utc>,
    },
    /// Pause a subscription because Telegram reported the destination chat is missing.
    PauseMissingChat {
        subscription_id: String,
        expected_chat: String,
        expected_thread: Option<i32>,
        reason: &'static str,
        reply: Option<oneshot::Sender<bool>>,
    },
    /// Record that the missing-chat notice was delivered (or owner was blocked).
    MarkMissingChatNotified {
        subscription_id: String,
        expected_chat: String,
        reason: &'static str,
    },
    /// Mark a private recipient as blocked/unblocked and pause/resume their publications.
    ApplyBlockedTransition {
        user_id: i64,
        blocked: bool,
        occurred_at_utc: DateTime<Utc>,
        resume_publications: bool,
        reply: Option<oneshot::Sender<()>>,
    },
    /// Update `SourceSyncRegionState` for a region.
    UpsertSourceSyncRegion {
        region_id: String,
        state: SourceSyncRegionState,
    },
    /// Atomically mutate `source_sync_regions` on the single-owner loop without lost updates.
    /// Closure returns `true` iff persistent state actually changed.
    MutateSourceSyncRegion {
        mutate: Box<dyn FnOnce(&mut BotPersistentState) -> bool + Send>,
    },
    /// Record an assistant first-delivery timestamp on a subscription.
    MarkAssistantFirstDelivery {
        subscription_id: String,
        accepted_at_utc: DateTime<Utc>,
    },
    /// Update cached Data API bootstrap checkpoint & bindings/cutovers in runtime memory.
    UpdateDataApiCache(Box<DataApiCacheUpdate>),
    /// Increment a user's Data API revision counter (invalidating in-flight stale deliveries).
    BumpDataApiUserRevision { user_id: i64 },
    /// Mark state dirty and trigger an explicit save pass.
    RequestStateSave { reply: Option<oneshot::Sender<()>> },
}

/// Synchronous in-memory overlay of recent publication mutations (`day_messages` and sync
/// patches) applied before the single-owner loop drains `cmd_rx`.
///
/// Guarantees that a second publisher acquiring the per-subscription publication lock immediately
/// sees the `message_id`, `content_hash`, `notification_hash`, and metadata written by the
/// previous publisher, eliminating cross-loop race duplicates without blocking on the main loop.
#[derive(Default)]
struct LivePublicationOverlay {
    next_seq: u64,
    day_messages: HashMap<String, HashMap<String, (u64, Option<DayMessageState>)>>,
    sync_patches: HashMap<String, (u64, SubscriptionSyncPatch)>,
}

impl LivePublicationOverlay {
    fn apply(&self, sub: &mut ChannelSubscriptionState, owner_rev: i64) {
        if let Some((_, patch)) = self.sync_patches.get(&sub.subscription_id) {
            if crate::publication::flow::interactive_sync_target(sub) == patch.expected_target
                && owner_rev == patch.expected_owner_revision
            {
                sub.group_key = patch.group_key.clone();
                sub.group_label = patch.group_label.clone();
                sub.last_confirmed_group_key = patch.last_confirmed_group_key.clone();
                sub.last_confirmed_line_count = patch.last_confirmed_line_count;
                sub.line_selection_needs_confirmation = patch.line_selection_needs_confirmation;
                sub.selected_line_id = patch.selected_line_id.clone();
                sub.last_outage_info_text = patch.last_outage_info_text.clone();
                sub.last_outage_info_change_key = patch.last_outage_info_change_key.clone();
                sub.updated_at_utc = patch.updated_at_utc;
            }
        }
        if let Some(days) = self.day_messages.get(&sub.subscription_id) {
            for (day_key, (_, state_opt)) in days {
                match state_opt {
                    Some(ds) => {
                        sub.day_messages.insert(day_key.clone(), ds.clone());
                    }
                    None => {
                        sub.day_messages.remove(day_key);
                    }
                }
            }
        }
    }

    fn prune_through(&mut self, watermark: u64) {
        if watermark == 0 {
            return;
        }
        self.day_messages.retain(|_, days| {
            days.retain(|_, (seq, _)| *seq > watermark);
            !days.is_empty()
        });
        self.sync_patches.retain(|_, (seq, _)| *seq > watermark);
    }
}

#[derive(Default)]
struct ScopedChangeEpochs {
    by_region: HashMap<String, u64>,
    by_address: HashMap<String, u64>,
    any_address: u64,
}

/// Cloneable handle given to background loops for lock-free snapshot reads and state mutation posts.
#[derive(Clone)]
pub struct StateHandle {
    tx: mpsc::UnboundedSender<StateCommand>,
    wake: Arc<Notify>,
    snapshots: watch::Receiver<Arc<BotPersistentState>>,
    routing_snapshots: watch::Receiver<Arc<DataApiRoutingSnapshot>>,
    quiet_hours: Arc<QuietHoursCache>,
    data_api_revisions: Arc<RwLock<HashMap<i64, i64>>>,
    bot_user_id: Arc<RwLock<Option<i64>>>,
    publish_locks: Arc<RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    live_overlay: Arc<RwLock<LivePublicationOverlay>>,
    schedule_change_epoch: Arc<AtomicU64>,
    scoped_change_epochs: Arc<RwLock<ScopedChangeEpochs>>,
    pub(crate) dashboard: Arc<crate::status::Observations>,
    pub(crate) reference_delays: Arc<crate::publication::reference_delay::ReferenceDelays>,
    pub(crate) obsolete_groups: Arc<crate::publication::obsolete_groups::ObsoleteGroups>,
    confirmed_reference_addresses: Arc<parking_lot::Mutex<HashSet<(i64, i64)>>>,
}

impl StateHandle {
    /// Returns the latest immutable snapshot of `BotPersistentState`.
    #[must_use]
    pub fn snapshot(&self) -> Arc<BotPersistentState> {
        Arc::clone(&self.snapshots.borrow())
    }

    /// Returns the latest immutable snapshot of Data API routing metadata without cloning maps.
    #[must_use]
    pub fn data_api_routing_snapshot(&self) -> Arc<DataApiRoutingSnapshot> {
        Arc::clone(&self.routing_snapshots.borrow())
    }

    /// Returns the monotonic global epoch incremented on full change-feed resets or explicit
    /// global invalidations.
    #[must_use]
    pub fn schedule_change_epoch(&self) -> u64 {
        self.schedule_change_epoch.load(Ordering::Acquire)
    }

    /// Signals background caches globally that upstream schedule data changed.
    pub fn bump_schedule_change_epoch(&self) -> u64 {
        self.schedule_change_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Signals that a specific region (`source_id`) changed without invalidating other regions.
    pub fn bump_region_change_epoch(&self, source_id: &str) -> u64 {
        let key = source_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            return self.bump_schedule_change_epoch();
        }
        let mut guard = self.scoped_change_epochs.write();
        let entry = guard.by_region.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Signals that a specific house (`address_id`) changed without invalidating unrelated houses.
    pub fn bump_address_change_epoch(&self, address_id: &str) -> u64 {
        let key = address_id.trim().to_string();
        if key.is_empty() {
            return self.bump_schedule_change_epoch();
        }
        let mut guard = self.scoped_change_epochs.write();
        guard.any_address = guard.any_address.saturating_add(1);
        let entry = guard.by_address.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Returns the composite change epoch `(global, region_epoch, address_epoch)` for a reminder
    /// subscription so unrelated address/region events never invalidate its cache.
    #[must_use]
    pub fn scoped_reminder_epoch(
        &self,
        source_id: &str,
        is_house: bool,
        address_id: Option<&str>,
    ) -> (u64, u64, u64) {
        let global = self.schedule_change_epoch();
        let region_key = source_id.trim().to_ascii_lowercase();
        let guard = self.scoped_change_epochs.read();
        let region_epoch = guard.by_region.get(&region_key).copied().unwrap_or(0);
        let address_epoch = if !is_house {
            0
        } else if let Some(aid) = address_id.map(str::trim).filter(|s| !s.is_empty()) {
            guard.by_address.get(aid).copied().unwrap_or(0)
        } else {
            guard.any_address
        };
        (global, region_epoch, address_epoch)
    }

    /// Returns `true` if `(owner_user_id, user_subscription_id)` was already observed as healthy
    /// and cleared in SQLite during this process lifetime.
    #[must_use]
    pub fn is_reference_address_confirmed(
        &self,
        owner_user_id: i64,
        user_subscription_id: i64,
    ) -> bool {
        self.confirmed_reference_addresses
            .lock()
            .contains(&(owner_user_id, user_subscription_id))
    }

    /// Updates the in-memory confirmed-healthy cache for `(owner_user_id, user_subscription_id)`.
    pub fn set_reference_address_confirmed(
        &self,
        owner_user_id: i64,
        user_subscription_id: i64,
        confirmed: bool,
    ) {
        let mut guard = self.confirmed_reference_addresses.lock();
        if confirmed {
            guard.insert((owner_user_id, user_subscription_id));
        } else {
            guard.remove(&(owner_user_id, user_subscription_id));
        }
    }

    /// Returns a lock-free snapshot of local Data API routing metadata (checkpoint, bindings,
    /// cutovers, operator approvals, and regional activations).
    #[must_use]
    pub fn data_api_routing(
        &self,
        config: &BotRuntimeConfig,
    ) -> crate::data_api::DataApiRoutingState {
        let snap = self.routing_snapshots.borrow();
        crate::data_api::DataApiRoutingState {
            bot_id: crate::data_api::resolve_data_api_bot_id(
                self.bot_user_id(),
                &config.bot.bot_token,
            ),
            checkpoint: snap.checkpoint.clone(),
            saved_bindings: snap.saved_bindings.clone(),
            binding_cutovers: snap.binding_cutovers.clone(),
            operator_approvals: snap.operator_approvals.clone(),
            regional_activations: snap.regional_activations.clone(),
        }
    }

    /// Returns a list of currently enabled subscriptions whose recipients are not blocked.
    #[must_use]
    pub fn enabled_subscriptions_snapshot(&self) -> Vec<ChannelSubscriptionState> {
        let state = self.snapshot();
        state
            .subscriptions
            .values()
            .filter(|sub| {
                sub.enabled && !is_subscription_recipient_blocked_in_state(&state, sub, 0)
            })
            .cloned()
            .collect()
    }

    /// Posts a fire-and-forget mutation to the single-owner update loop and wakes it immediately.
    pub fn post(&self, command: StateCommand) -> BotResult<()> {
        self.tx
            .send(command)
            .map_err(|_| BotLogicError::ActorClosed("state command receiver dropped".into()))?;
        self.wake.notify_one();
        Ok(())
    }

    /// Acquires the exclusive per-subscription publication lock shared across `ScheduledSync`,
    /// `RegionalScheduleWatch`, `InteractiveSync`, `DataApiChangeFeed`, and `AdminPhotoJobs`.
    pub async fn lock_subscription_publish(
        &self,
        subscription_id: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let existing = self.publish_locks.read().get(subscription_id).cloned();
        let mutex = match existing {
            Some(m) => m,
            None => {
                let mut map = self.publish_locks.write();
                Arc::clone(
                    map.entry(subscription_id.to_owned())
                        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
                )
            }
        };
        mutex.lock_owned().await
    }

    /// Records a `day_messages` update synchronously in the in-memory publication overlay and
    /// enqueues `StateCommand::UpdateDayMessage` for durable persistence on the main loop.
    pub fn record_day_message_update(
        &self,
        subscription_id: &str,
        day_key: &str,
        day_state: DayMessageState,
    ) -> BotResult<()> {
        {
            let mut overlay = self.live_overlay.write();
            overlay.next_seq = overlay.next_seq.saturating_add(1);
            let seq = overlay.next_seq;
            overlay
                .day_messages
                .entry(subscription_id.to_owned())
                .or_default()
                .insert(day_key.to_owned(), (seq, Some(day_state.clone())));
            self.tx
                .send(StateCommand::UpdateDayMessage {
                    subscription_id: subscription_id.to_owned(),
                    day_key: day_key.to_owned(),
                    day_state: Box::new(day_state),
                    reply: None,
                })
                .map_err(|_| BotLogicError::ActorClosed("state command receiver dropped".into()))?;
        }
        self.wake.notify_one();
        Ok(())
    }

    /// Records `day_messages` removals synchronously in the in-memory publication overlay and
    /// enqueues `StateCommand::RemoveDayMessages` for durable persistence on the main loop.
    pub fn record_day_messages_removed(
        &self,
        subscription_id: &str,
        day_keys: Vec<String>,
        updated_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        if day_keys.is_empty() {
            return Ok(());
        }
        {
            let mut overlay = self.live_overlay.write();
            overlay.next_seq = overlay.next_seq.saturating_add(1);
            let seq = overlay.next_seq;
            let entry = overlay
                .day_messages
                .entry(subscription_id.to_owned())
                .or_default();
            for key in &day_keys {
                entry.insert(key.clone(), (seq, None));
            }
            self.tx
                .send(StateCommand::RemoveDayMessages {
                    subscription_id: subscription_id.to_owned(),
                    day_keys,
                    updated_at_utc,
                })
                .map_err(|_| BotLogicError::ActorClosed("state command receiver dropped".into()))?;
        }
        self.wake.notify_one();
        Ok(())
    }

    /// Records a `SubscriptionSyncPatch` synchronously in the in-memory publication overlay and
    /// enqueues `StateCommand::PatchSubscriptionSync` for durable persistence on the main loop.
    pub fn record_subscription_sync_patch(&self, patch: SubscriptionSyncPatch) -> BotResult<()> {
        {
            let mut overlay = self.live_overlay.write();
            overlay.next_seq = overlay.next_seq.saturating_add(1);
            let seq = overlay.next_seq;
            overlay
                .sync_patches
                .insert(patch.subscription_id.clone(), (seq, patch.clone()));
            self.tx
                .send(StateCommand::PatchSubscriptionSync(Box::new(patch)))
                .map_err(|_| BotLogicError::ActorClosed("state command receiver dropped".into()))?;
        }
        self.wake.notify_one();
        Ok(())
    }

    /// Applies any not-yet-drained publication overlay mutations (`day_messages` and sync patches)
    /// onto `sub` in place.
    pub fn apply_live_publication_overlay(&self, sub: &mut ChannelSubscriptionState) {
        let owner_rev = self.data_api_user_revision(sub.owner_user_id);
        let overlay = self.live_overlay.read();
        overlay.apply(sub, owner_rev);
    }

    /// Returns the latest `ChannelSubscriptionState` for `subscription_id` with any not-yet-drained
    /// publication overlay mutations (`day_messages` and sync patches) merged on top.
    #[must_use]
    pub fn latest_subscription_for_publish(
        &self,
        subscription_id: &str,
    ) -> Option<ChannelSubscriptionState> {
        let mut sub = self
            .snapshot()
            .subscriptions
            .get(subscription_id)?
            .clone();
        self.apply_live_publication_overlay(&mut sub);
        Some(sub)
    }

    /// Sends a command and awaits acknowledgment from the single-owner loop.
    pub async fn upsert_subscription(
        &self,
        subscription: ChannelSubscriptionState,
    ) -> BotResult<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.post(StateCommand::UpsertSubscription {
            subscription: Box::new(subscription),
            reply: Some(reply_tx),
        })?;
        reply_rx
            .await
            .map_err(|_| BotLogicError::ActorClosed("state actor dropped reply".into()))
    }

    /// Returns `true` if `chat_id` is currently within its configured Kyiv quiet-hours window.
    #[must_use]
    pub fn is_quiet_chat(&self, chat_id: &str, now_utc: DateTime<Utc>) -> bool {
        // Publishers invalidate the table under the corresponding watch write lock.
        // Keep the read guard through a rebuild so an older scan cannot refill it later.
        let state = self.snapshots.borrow();
        self.quiet_hours.is_quiet_chat(chat_id, &state, now_utc)
    }

    /// Forces the quiet-hours cache to rebuild on the next send.
    pub fn invalidate_quiet_hours(&self) {
        self.quiet_hours.invalidate();
    }

    /// Reads the current Data API revision counter for `user_id`.
    #[must_use]
    pub fn data_api_user_revision(&self, user_id: i64) -> i64 {
        self.data_api_revisions
            .read()
            .get(&user_id)
            .copied()
            .unwrap_or(0)
    }

    /// Bumps the Data API revision counter for `user_id` atomically.
    pub fn bump_data_api_user_revision(&self, user_id: i64) -> i64 {
        let mut map = self.data_api_revisions.write();
        let entry = map.entry(user_id).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Reads the cached numeric Telegram bot user ID (if resolved via `getMe` or token prefix).
    #[must_use]
    pub fn bot_user_id(&self) -> Option<i64> {
        *self.bot_user_id.read()
    }

    /// Caches the numeric Telegram bot user ID.
    pub fn set_bot_user_id(&self, bot_id: i64) {
        if bot_id > 0 {
            *self.bot_user_id.write() = Some(bot_id);
        }
    }
}

/// A chat shares its sound policy across all active subscriptions and topics.
/// Fold adjacent, overlapping and overnight periods into the same 24 local hours
/// for the sender and the settings screen.
pub(crate) fn merge_quiet_hours(hours: &mut [bool; 24], settings: &PostAppearanceSettings) {
    for (start, end) in settings.quiet_ranges().take(QuietHoursRange::MAX_RANGES) {
        for (hour, quiet) in hours.iter_mut().enumerate() {
            *quiet |= is_within_quiet_hours(hour as u32, start, end);
        }
    }
}

/// Cached quiet-hours table per chat ID (`QuietHours.cs`).
#[derive(Default)]
pub struct QuietHoursCache {
    inner: RwLock<Option<QuietHoursSnapshot>>,
}

struct QuietHoursSnapshot {
    built_at: Instant,
    windows: HashMap<String, [bool; 24]>,
}

impl QuietHoursCache {
    /// Checks whether `chat_id` is currently inside any enabled quiet-hours window in Kyiv time.
    #[must_use]
    pub fn is_quiet_chat(
        &self,
        chat_id: &str,
        state: &BotPersistentState,
        now_utc: DateTime<Utc>,
    ) -> bool {
        let now_inst = Instant::now();
        let hour = now_utc.with_timezone(&dtek_core::time::KYIV_TZ).hour() as usize;
        let lookup = |snapshot: &QuietHoursSnapshot| {
            snapshot
                .windows
                .get(chat_id.trim())
                .is_some_and(|hours| hours[hour])
        };
        let fresh = |snapshot: &&QuietHoursSnapshot| {
            now_inst.saturating_duration_since(snapshot.built_at) < QUIET_HOURS_REFRESH
        };
        if let Some(snapshot) = self.inner.read().as_ref().filter(fresh) {
            return lookup(snapshot);
        }

        // Only one sender rebuilds the table. An invalidation between two reads
        // must never be mistaken for a chat with no quiet hours.
        let mut guard = self.inner.write();
        if let Some(snapshot) = guard.as_ref().filter(fresh) {
            return lookup(snapshot);
        }
        let mut windows = HashMap::new();
        for sub in state.subscriptions.values().filter(|s| s.enabled) {
            let Some(pa) = sub
                .post_appearance_settings
                .as_ref()
                .filter(|s| s.quiet_hours_enabled)
            else {
                continue;
            };
            let cid = sub.channel_chat_id.trim();
            if !cid.is_empty() {
                merge_quiet_hours(windows.entry(cid.to_string()).or_default(), pa);
            }
        }
        let snapshot = QuietHoursSnapshot {
            built_at: now_inst,
            windows,
        };
        lookup(guard.insert(snapshot))
    }

    /// Invalidates the cached snapshot immediately (e.g. after editing post settings).
    pub fn invalidate(&self) {
        *self.inner.write() = None;
    }
}

/// Complete mutable state owned EXCLUSIVELY by the single-owner `LocalSet` update loop.
pub struct BotRuntimeState {
    pub persistent: BotPersistentState,
    pub state_loaded: bool,
    pub state_dirty: bool,
    pub check_schedule: StateCheckSchedule,
    pub failure_tracker: UpdateFailureTracker,
    pub quarantined_update_kinds: HashSet<String>,

    // Runtime caches & UI state owned by the main update loop
    pub pending_admin_broadcasts: HashMap<i64, PendingAdminBroadcastState>,
    pub admin_chat_insights: HashMap<String, AdminChatInsights>,
    pub expanded_manage_settings: HashMap<i64, String>,
    pub data_api_legacy_manage_users: HashMap<i64, bool>,
    pub webapp_submission_retries: HashMap<(i64, String), (u32, DateTime<Utc>)>,
    pub recent_template_editor_grants: HashMap<String, (i64, String, DateTime<Utc>)>,
    pub missing_chat_notice_retry_at: HashMap<String, DateTime<Utc>>,
    pub active_queued_webapp_receipt: Option<WebAppSubmissionReceipt>,

    // Cached Data API local routing metadata
    pub data_api_checkpoint: Option<BotDataApiBootstrapCheckpoint>,
    pub data_api_saved_bindings: HashMap<String, BotDataApiBinding>,
    pub data_api_live_subscriptions: HashMap<String, DtekDataApiSubscription>,
    pub data_api_binding_cutovers: HashMap<String, BotDataApiBindingCutoverState>,
    pub data_api_operator_approvals: HashMap<String, String>,
    pub data_api_regional_activations: HashMap<String, String>,
    pub data_api_unconfirmed_house_catalogs: HashMap<String, HashSet<String>>,

    // Snapshot broadcaster & wake coordination
    snapshot_tx: watch::Sender<Arc<BotPersistentState>>,
    routing_tx: watch::Sender<Arc<DataApiRoutingSnapshot>>,
    cmd_rx: mpsc::UnboundedReceiver<StateCommand>,
    obsolete_groups: Arc<crate::publication::obsolete_groups::ObsoleteGroups>,
    wake: Arc<Notify>,
    quiet_hours: Arc<QuietHoursCache>,
    data_api_revisions: Arc<RwLock<HashMap<i64, i64>>>,
    bot_user_id: Arc<RwLock<Option<i64>>>,
    live_overlay: Arc<RwLock<LivePublicationOverlay>>,
    state_save_lock: Arc<tokio::sync::Mutex<()>>,
    shared_manage_ui: std::rc::Rc<std::cell::RefCell<crate::data_api::SharedManageUiState>>,
}

impl BotRuntimeState {
    /// Creates a new single-owner state paired with a cloneable `StateHandle` for background loops.
    #[must_use]
    pub fn new() -> (Self, StateHandle) {
        let persistent = BotPersistentState::default();
        let (snapshot_tx, snapshot_rx) = watch::channel(Arc::new(persistent.clone()));
        let (routing_tx, routing_rx) = watch::channel(Arc::new(DataApiRoutingSnapshot::default()));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let wake = Arc::new(Notify::new());
        let quiet_hours = Arc::new(QuietHoursCache::default());
        let data_api_revisions = Arc::new(RwLock::new(HashMap::new()));
        let bot_user_id = Arc::new(RwLock::new(None));
        let publish_locks = Arc::new(RwLock::new(HashMap::new()));
        let live_overlay = Arc::new(RwLock::new(LivePublicationOverlay::default()));

        let handle = StateHandle {
            tx: cmd_tx,
            wake: Arc::clone(&wake),
            snapshots: snapshot_rx,
            routing_snapshots: routing_rx,
            quiet_hours: Arc::clone(&quiet_hours),
            data_api_revisions: Arc::clone(&data_api_revisions),
            bot_user_id: Arc::clone(&bot_user_id),
            publish_locks,
            live_overlay: Arc::clone(&live_overlay),
            schedule_change_epoch: Arc::new(AtomicU64::new(1)),
            scoped_change_epochs: Arc::new(RwLock::new(ScopedChangeEpochs::default())),
            dashboard: Arc::default(),
            reference_delays: Arc::default(),
            obsolete_groups: Arc::default(),
            confirmed_reference_addresses: Arc::new(parking_lot::Mutex::new(HashSet::new())),
        };

        let runtime = Self {
            persistent,
            state_loaded: false,
            state_dirty: false,
            check_schedule: StateCheckSchedule::default(),
            failure_tracker: UpdateFailureTracker::default(),
            quarantined_update_kinds: HashSet::new(),
            pending_admin_broadcasts: HashMap::new(),
            admin_chat_insights: HashMap::new(),
            expanded_manage_settings: HashMap::new(),
            data_api_legacy_manage_users: HashMap::new(),
            webapp_submission_retries: HashMap::new(),
            recent_template_editor_grants: HashMap::new(),
            missing_chat_notice_retry_at: HashMap::new(),
            active_queued_webapp_receipt: None,
            data_api_checkpoint: None,
            data_api_saved_bindings: HashMap::new(),
            data_api_live_subscriptions: HashMap::new(),
            data_api_binding_cutovers: HashMap::new(),
            data_api_operator_approvals: HashMap::new(),
            data_api_regional_activations: HashMap::new(),
            data_api_unconfirmed_house_catalogs: HashMap::new(),
            snapshot_tx,
            routing_tx,
            cmd_rx,
            obsolete_groups: Arc::clone(&handle.obsolete_groups),
            wake,
            quiet_hours,
            data_api_revisions,
            bot_user_id,
            live_overlay,
            state_save_lock: Arc::new(tokio::sync::Mutex::new(())),
            shared_manage_ui: std::rc::Rc::new(std::cell::RefCell::new(
                crate::data_api::SharedManageUiState::default(),
            )),
        };

        (runtime, handle)
    }

    /// Returns the shared async lock serializing full-state SQLite writes across concurrent lanes.
    #[must_use]
    pub fn state_save_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.state_save_lock)
    }

    /// Returns the shared Data API manage UI state (per-user 429 cooldowns and pending confirmations).
    #[must_use]
    pub fn shared_manage_ui(
        &self,
    ) -> std::rc::Rc<std::cell::RefCell<crate::data_api::SharedManageUiState>> {
        std::rc::Rc::clone(&self.shared_manage_ui)
    }

    /// Returns the shared wake notifier (used to interrupt `getUpdates` when commands arrive).
    #[must_use]
    pub fn wake_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    /// Reads the cached numeric Telegram bot user ID.
    #[must_use]
    pub fn bot_user_id(&self) -> Option<i64> {
        *self.bot_user_id.read()
    }

    /// Increments the cached Data API revision counter for `user_id` (`InvalidateDataApiUser`).
    pub fn bump_data_api_user_revision(&self, user_id: i64) {
        let mut map = self.data_api_revisions.write();
        let entry = map.entry(user_id).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    /// Records unconfirmed house numbers for a setup house-catalog key (`DataApi.cs:587`),
    /// keeping the map bounded to prevent unbounded memory growth.
    pub fn remember_data_api_unconfirmed_houses(
        &mut self,
        key: String,
        unconfirmed: HashSet<String>,
    ) {
        const MAX_UNCONFIRMED_CATALOG_KEYS: usize = 256;
        if unconfirmed.is_empty() {
            self.data_api_unconfirmed_house_catalogs.remove(&key);
            return;
        }
        if self.data_api_unconfirmed_house_catalogs.len() >= MAX_UNCONFIRMED_CATALOG_KEYS
            && !self.data_api_unconfirmed_house_catalogs.contains_key(&key)
        {
            self.data_api_unconfirmed_house_catalogs.clear();
        }
        self.data_api_unconfirmed_house_catalogs
            .insert(key, unconfirmed);
    }

    /// Caches the numeric Telegram bot user ID.
    pub fn set_bot_user_id(&self, bot_id: i64) {
        if bot_id > 0 {
            *self.bot_user_id.write() = Some(bot_id);
        }
    }

    /// Publishes an immutable snapshot to all background loops.
    pub fn publish_snapshot(&self) {
        self.obsolete_groups.retain_current(&self.persistent);
        let next = Arc::new(self.persistent.clone());
        self.snapshot_tx.send_modify(|snapshot| {
            *snapshot = next;
            self.quiet_hours.invalidate();
        });
    }

    /// A thread-safe reader for queued Telegram actions. Subscribe before the first
    /// read and keep the overlay locked until both views have been combined.
    pub fn publication_reader(
        &self,
    ) -> impl Fn(&str) -> Option<ChannelSubscriptionState> + Send + Sync + 'static {
        let snapshots = self.snapshot_tx.subscribe();
        if self.snapshot_tx.receiver_count() == 1 {
            // An isolated runtime can have no background receiver yet.
            self.publish_snapshot();
        }
        let revisions = Arc::clone(&self.data_api_revisions);
        let overlay = Arc::clone(&self.live_overlay);
        move |id| {
            if snapshots.has_changed().is_err() {
                return None;
            }
            let changes = overlay.read();
            let mut sub = snapshots.borrow().subscriptions.get(id)?.clone();
            let revision = revisions
                .read()
                .get(&sub.owner_user_id)
                .copied()
                .unwrap_or_default();
            changes.apply(&mut sub, revision);
            Some(sub)
        }
    }

    /// Publishes an immutable Data API routing snapshot to all background loops.
    pub fn publish_routing_snapshot(&self) {
        let _ = self.routing_tx.send(Arc::new(DataApiRoutingSnapshot {
            checkpoint: self.data_api_checkpoint.clone(),
            saved_bindings: self.data_api_saved_bindings.clone(),
            binding_cutovers: self.data_api_binding_cutovers.clone(),
            operator_approvals: self.data_api_operator_approvals.clone(),
            regional_activations: self.data_api_regional_activations.clone(),
        }));
    }

    /// Drains and applies all queued background `StateCommand`s synchronously on the main loop.
    /// Returns `true` if any command explicitly requested an immediate state save.
    pub fn drain_commands(&mut self) -> bool {
        let mut save_requested = false;
        let mut mutated = false;
        let mut routing_mutated = false;
        let overlay_watermark = self.live_overlay.read().next_seq;

        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                StateCommand::UpsertSubscription {
                    subscription,
                    reply,
                } => {
                    self.persistent
                        .subscriptions
                        .insert(subscription.subscription_id.clone(), *subscription);
                    self.state_dirty = true;
                    self.quiet_hours.invalidate();
                    mutated = true;
                    if let Some(tx) = reply {
                        let _ = tx.send(());
                    }
                }
                StateCommand::PatchSubscriptionSync(patch) => {
                    let owner_rev = self
                        .persistent
                        .subscriptions
                        .get(&patch.subscription_id)
                        .map(|sub| {
                            self.data_api_revisions
                                .read()
                                .get(&sub.owner_user_id)
                                .copied()
                                .unwrap_or(0)
                        })
                        .unwrap_or(0);
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&patch.subscription_id)
                    {
                        if crate::publication::flow::interactive_sync_target(sub)
                            == patch.expected_target
                            && owner_rev == patch.expected_owner_revision
                        {
                            let changed = sub.group_key != patch.group_key
                                || sub.group_label != patch.group_label
                                || sub.last_confirmed_group_key != patch.last_confirmed_group_key
                                || sub.last_confirmed_line_count != patch.last_confirmed_line_count
                                || sub.line_selection_needs_confirmation
                                    != patch.line_selection_needs_confirmation
                                || sub.selected_line_id != patch.selected_line_id
                                || sub.last_outage_info_text != patch.last_outage_info_text
                                || sub.last_outage_info_change_key
                                    != patch.last_outage_info_change_key;
                            if changed {
                                sub.group_key = patch.group_key;
                                sub.group_label = patch.group_label;
                                sub.last_confirmed_group_key = patch.last_confirmed_group_key;
                                sub.last_confirmed_line_count = patch.last_confirmed_line_count;
                                sub.line_selection_needs_confirmation =
                                    patch.line_selection_needs_confirmation;
                                sub.selected_line_id = patch.selected_line_id;
                                sub.last_outage_info_text = patch.last_outage_info_text;
                                sub.last_outage_info_change_key = patch.last_outage_info_change_key;
                                sub.updated_at_utc = patch.updated_at_utc;
                                self.state_dirty = true;
                                mutated = true;
                            }
                        }
                    }
                }
                StateCommand::UpdateDayMessage {
                    subscription_id,
                    day_key,
                    day_state,
                    reply,
                } => {
                    let applied = if let Some(sub) =
                        self.persistent.subscriptions.get_mut(&subscription_id)
                    {
                        sub.day_messages.insert(day_key, *day_state);
                        sub.updated_at_utc = Utc::now();
                        self.state_dirty = true;
                        mutated = true;
                        true
                    } else {
                        false
                    };
                    if let Some(tx) = reply {
                        let _ = tx.send(applied);
                    }
                }
                StateCommand::RemoveDayMessages {
                    subscription_id,
                    day_keys,
                    updated_at_utc,
                } => {
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&subscription_id) {
                        let mut removed = false;
                        for key in &day_keys {
                            if sub.day_messages.remove(key).is_some() {
                                removed = true;
                            }
                        }
                        if removed {
                            sub.updated_at_utc = updated_at_utc;
                            self.state_dirty = true;
                            mutated = true;
                        }
                    }
                }
                StateCommand::PruneChangeHistory {
                    subscription_id,
                    tz,
                    now_utc,
                } => {
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&subscription_id) {
                        if crate::publication::flow::prune_daily_change_history(sub, tz, now_utc) {
                            self.state_dirty = true;
                            mutated = true;
                        }
                    }
                }
                StateCommand::AppendChangeHistoryEntry {
                    subscription_id,
                    expected_target,
                    entry,
                    tz,
                    now_utc,
                } => {
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&subscription_id) {
                        if crate::publication::flow::interactive_sync_target(sub) == expected_target
                        {
                            crate::publication::flow::prune_daily_change_history(sub, tz, now_utc);
                            sub.change_history.push(entry);
                            if sub.change_history.len()
                                > crate::publication::flow::MAX_DAILY_HISTORY_ITEMS
                            {
                                let remove = sub.change_history.len()
                                    - crate::publication::flow::MAX_DAILY_HISTORY_ITEMS;
                                sub.change_history.drain(0..remove);
                            }
                            self.state_dirty = true;
                            mutated = true;
                        }
                    }
                }
                StateCommand::SetSyncError {
                    subscription_id,
                    last_sync_error,
                    last_owner_notified_sync_error,
                    clear_owner_notified,
                } => {
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&subscription_id) {
                        let next_owner_notified = if clear_owner_notified {
                            None
                        } else if let Some(notified) = last_owner_notified_sync_error {
                            Some(notified)
                        } else {
                            sub.last_owner_notified_sync_error.clone()
                        };
                        if sub.last_sync_error != last_sync_error
                            || sub.last_owner_notified_sync_error != next_owner_notified
                        {
                            sub.last_sync_error = last_sync_error;
                            sub.last_owner_notified_sync_error = next_owner_notified;
                            sub.updated_at_utc = Utc::now();
                            self.state_dirty = true;
                            mutated = true;
                        }
                    }
                }
                StateCommand::MarkObsoleteGroup {
                    subscription_id,
                    expected_target,
                    marker,
                    updated_at_utc,
                } => {
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&subscription_id) {
                        if sub.enabled
                            && crate::publication::interactive_sync_target(sub) == expected_target
                            && (sub.last_sync_error.as_ref() != Some(&marker)
                                || sub.last_owner_notified_sync_error.as_ref() != Some(&marker))
                        {
                            sub.last_sync_error = Some(marker.clone());
                            sub.last_owner_notified_sync_error = Some(marker);
                            sub.updated_at_utc = updated_at_utc;
                            self.state_dirty = true;
                            mutated = true;
                        }
                    }
                }
                StateCommand::ClearObsoleteManualGroup {
                    subscription_id,
                    expected_target,
                    updated_at_utc,
                } => {
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&subscription_id) {
                        if sub.enabled
                            && crate::publication::interactive_sync_target(sub) == expected_target
                            && sub
                                .manual_group_key
                                .as_deref()
                                .is_some_and(|m| !m.trim().is_empty())
                        {
                            sub.manual_group_key = None;
                            sub.last_sync_error = None;
                            sub.last_owner_notified_sync_error = None;
                            sub.updated_at_utc = updated_at_utc;
                            let new_fp = crate::fingerprints::data_api_publication_config_fingerprint(
                                &sub.subscription_id,
                                sub.owner_user_id,
                                &sub.region_id,
                                &sub.city,
                                &sub.street,
                                &sub.house,
                                None,
                                sub.is_all_groups_subscription,
                            );
                            if let Some(cutover) =
                                self.data_api_binding_cutovers.get_mut(&subscription_id)
                            {
                                cutover.configuration_fingerprint = new_fp;
                                routing_mutated = true;
                            }
                            self.state_dirty = true;
                            mutated = true;
                        }
                    }
                }
                StateCommand::PauseMissingChat {
                    subscription_id,
                    expected_chat,
                    expected_thread,
                    reason,
                    reply,
                } => {
                    let paused = if let Some(sub) =
                        self.persistent.subscriptions.get_mut(&subscription_id)
                    {
                        if sub.enabled
                            && sub.channel_chat_id == expected_chat
                            && sub.message_thread_id == expected_thread
                        {
                            sub.enabled = false;
                            sub.last_sync_error = Some(reason.into());
                            sub.last_owner_notified_sync_error = None;
                            sub.updated_at_utc = Utc::now();
                            self.missing_chat_notice_retry_at.remove(&subscription_id);
                            self.state_dirty = true;
                            self.quiet_hours.invalidate();
                            mutated = true;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if let Some(tx) = reply {
                        let _ = tx.send(paused);
                    }
                }
                StateCommand::MarkMissingChatNotified {
                    subscription_id,
                    expected_chat,
                    reason,
                } => {
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&subscription_id) {
                        if !sub.enabled
                            && sub.channel_chat_id == expected_chat
                            && sub.last_sync_error.as_deref() == Some(reason)
                        {
                            sub.last_owner_notified_sync_error = Some(reason.into());
                            self.missing_chat_notice_retry_at.remove(&subscription_id);
                            self.state_dirty = true;
                            mutated = true;
                        }
                    }
                }
                StateCommand::ApplyBlockedTransition {
                    user_id,
                    blocked,
                    occurred_at_utc,
                    resume_publications,
                    reply,
                } => {
                    self.apply_blocked_user_transition(
                        user_id,
                        blocked,
                        occurred_at_utc,
                        resume_publications,
                    );
                    mutated = true;
                    if let Some(tx) = reply {
                        let _ = tx.send(());
                    }
                }
                StateCommand::UpsertSourceSyncRegion { region_id, state } => {
                    self.persistent.source_sync_regions.insert(region_id, state);
                    self.state_dirty = true;
                    mutated = true;
                }
                StateCommand::MutateSourceSyncRegion { mutate } => {
                    if mutate(&mut self.persistent) {
                        self.state_dirty = true;
                        mutated = true;
                    }
                }
                StateCommand::MarkAssistantFirstDelivery {
                    subscription_id,
                    accepted_at_utc,
                } => {
                    if let Some(sub) = self.persistent.subscriptions.get_mut(&subscription_id) {
                        if sub.assistant_first_delivery_at_utc.is_none() {
                            sub.assistant_first_delivery_at_utc = Some(accepted_at_utc);
                            self.state_dirty = true;
                            mutated = true;
                        }
                    }
                }
                StateCommand::UpdateDataApiCache(update) => {
                    let DataApiCacheUpdate {
                        checkpoint,
                        saved_bindings,
                        saved_binding_upsert,
                        binding_cutovers,
                        cutover_upsert,
                        regional_activations,
                        regional_activation,
                        operator_approvals,
                    } = *update;
                    if let Some(cp) = checkpoint {
                        self.data_api_checkpoint = Some(cp);
                    }
                    if let Some(bindings) = saved_bindings {
                        self.data_api_saved_bindings = bindings;
                    }
                    if let Some(binding) = saved_binding_upsert {
                        self.data_api_saved_bindings
                            .insert(binding.legacy_subscription_id.clone(), binding);
                    }
                    if let Some(cutovers) = binding_cutovers {
                        self.data_api_binding_cutovers = cutovers
                            .into_iter()
                            .filter(|(_, c)| c.activated_at_utc.is_some())
                            .collect();
                    }
                    if let Some(cutover) = cutover_upsert {
                        if cutover.activated_at_utc.is_some() {
                            self.data_api_binding_cutovers
                                .insert(cutover.binding.legacy_subscription_id.clone(), cutover);
                        }
                    }
                    if let Some(activations) = regional_activations {
                        self.data_api_regional_activations = activations;
                    }
                    if let Some((sub_id, fp)) = regional_activation {
                        self.data_api_regional_activations.insert(sub_id, fp);
                    }
                    if let Some(approvals) = operator_approvals {
                        self.data_api_operator_approvals = approvals;
                    }
                    routing_mutated = true;
                }
                StateCommand::BumpDataApiUserRevision { user_id } => {
                    let mut map = self.data_api_revisions.write();
                    let entry = map.entry(user_id).or_insert(0);
                    *entry = entry.saturating_add(1);
                }
                StateCommand::RequestStateSave { reply } => {
                    save_requested = true;
                    if let Some(tx) = reply {
                        let _ = tx.send(());
                    }
                }
            }
        }

        if mutated {
            self.publish_snapshot();
        }
        if routing_mutated {
            self.publish_routing_snapshot();
        }
        if overlay_watermark > 0 {
            self.live_overlay.write().prune_through(overlay_watermark);
        }
        save_requested
    }

    /// Applies an owner-wide blocked or unblocked transition in memory (`BlockedUsers.cs`).
    pub fn apply_blocked_user_transition(
        &mut self,
        user_id: i64,
        blocked: bool,
        occurred_at_utc: DateTime<Utc>,
        resume_publications: bool,
    ) {
        if user_id <= 0 {
            return;
        }
        let pref_key = user_id.to_string();
        let pref = self
            .persistent
            .user_preferences
            .entry(pref_key)
            .or_default();
        if blocked {
            if pref.telegram_blocked_at_utc.is_none() {
                pref.telegram_blocked_at_utc = Some(occurred_at_utc);
                pref.updated_at_utc = occurred_at_utc;
                self.state_dirty = true;
            }
            for sub in self.persistent.subscriptions.values_mut() {
                let targets_user = sub.owner_user_id == user_id
                    || sub.channel_chat_id.trim().parse::<i64>().ok() == Some(user_id);
                if targets_user && sub.enabled {
                    sub.enabled = false;
                    sub.last_sync_error = Some(BLOCKED_BY_USER_PAUSE_ERROR.to_string());
                    sub.updated_at_utc = occurred_at_utc;
                    self.state_dirty = true;
                }
            }
        } else {
            if pref.telegram_blocked_at_utc.is_some() {
                pref.telegram_blocked_at_utc = None;
                pref.updated_at_utc = occurred_at_utc;
                self.state_dirty = true;
            }
            if resume_publications {
                for sub in self.persistent.subscriptions.values_mut() {
                    let targets_user = sub.owner_user_id == user_id
                        || sub.channel_chat_id.trim().parse::<i64>().ok() == Some(user_id);
                    if targets_user && is_blocked_by_user_pause(sub) {
                        sub.enabled = true;
                        sub.last_sync_error = None;
                        sub.updated_at_utc = occurred_at_utc;
                        self.state_dirty = true;
                    }
                }
            }
        }
        self.quiet_hours.invalidate();
    }

    /// Classifies an incoming update for concurrency safety (`UpdateKinds.cs:43-65`).
    #[must_use]
    pub fn classify_update(&self, update: &TelegramUpdateDto) -> UpdateRoute {
        if update.my_chat_member.is_some() {
            return UpdateRoute {
                kind: "membership".to_string(),
                user_key: None,
            };
        }
        if let Some(cb) = &update.callback_query {
            let cb_user = private_chat_user(
                cb.message.as_ref().and_then(|m| m.chat.as_ref()),
                cb.from.as_ref(),
            );
            let prefix = kind_token(cb.data.as_deref(), ':');
            let kind = if prefix == "setup" && self.is_linking_channel(cb_user) {
                "callback:setup-channel".to_string()
            } else {
                format!("callback:{prefix}")
            };
            return UpdateRoute {
                kind,
                user_key: cb_user,
            };
        }
        if update.channel_post.is_some() || update.edited_channel_post.is_some() {
            return UpdateRoute {
                kind: "channel".to_string(),
                user_key: None,
            };
        }
        let Some(msg) = &update.message else {
            return UpdateRoute {
                kind: "other".to_string(),
                user_key: None,
            };
        };
        let Some(chat) = &msg.chat else {
            return UpdateRoute {
                kind: "other".to_string(),
                user_key: None,
            };
        };
        let Some(user) = private_chat_user(Some(chat), msg.from.as_ref()) else {
            return UpdateRoute {
                kind: "group".to_string(),
                user_key: None,
            };
        };
        if msg.forward_from_chat.is_some() || msg.forward_origin.is_some() {
            return UpdateRoute {
                kind: "message:forward".to_string(),
                user_key: Some(user),
            };
        }
        if msg
            .web_app_data
            .as_ref()
            .and_then(|w| w.data.as_deref())
            .is_some_and(|d| !d.trim().is_empty())
        {
            return UpdateRoute {
                kind: "message:webapp".to_string(),
                user_key: Some(user),
            };
        }
        if let Some((cmd, _)) = try_resolve_input_command(msg.text.as_deref().unwrap_or("")) {
            return UpdateRoute {
                kind: format!("message:{}", kind_token(Some(&cmd), ' ')),
                user_key: Some(user),
            };
        }
        if self.is_linking_channel(Some(user)) {
            return UpdateRoute {
                kind: "message:setup-channel".to_string(),
                user_key: Some(user),
            };
        }
        let kind = if self
            .persistent
            .setup_sessions
            .contains_key(&user.to_string())
        {
            "message:setup".to_string()
        } else {
            "message:text".to_string()
        };
        UpdateRoute {
            kind,
            user_key: Some(user),
        }
    }

    #[must_use]
    pub fn is_linking_channel(&self, user: Option<i64>) -> bool {
        let Some(id) = user else {
            return false;
        };
        self.persistent
            .setup_sessions
            .get(&id.to_string())
            .is_some_and(|s| s.step == SetupStep::AwaitChannel)
    }

    /// Advances `last_update_id` and prunes finished-ahead IDs `<= update_id`.
    pub fn advance_update_cursor(&mut self, update_id: i64) {
        if update_id <= self.persistent.last_update_id {
            return;
        }
        self.persistent.last_update_id = update_id;
        self.check_schedule.mark_update_processed();
        self.persistent
            .finished_ahead_update_ids
            .retain(|&id| id > update_id);
    }

    /// Advances cursor over the leading prefix of `ordered` IDs that are finished.
    pub fn advance_update_cursor_over_finished(&mut self, ordered_ids: &[i64]) {
        for &id in ordered_ids {
            if id <= self.persistent.last_update_id {
                continue;
            }
            if !self.persistent.finished_ahead_update_ids.contains(&id) {
                return;
            }
            self.advance_update_cursor(id);
        }
    }

    /// Clears finished-ahead IDs and failure tracking when switching bot tokens.
    pub fn forget_updates_finished_ahead(&mut self) {
        if !self.persistent.finished_ahead_update_ids.is_empty() {
            self.persistent.finished_ahead_update_ids.clear();
            self.check_schedule.cursor_dirty = true;
        }
        self.failure_tracker.reset();
    }

    /// Removes setup sessions whose `updated_at_utc` exceeded `session_timeout_minutes`.
    pub fn cleanup_expired_setup_sessions(
        &mut self,
        config: &BotRuntimeConfig,
        now_utc: DateTime<Utc>,
    ) {
        let timeout_mins = i64::from(config.bot.session_timeout_minutes.max(5));
        let cutoff = now_utc - chrono::Duration::minutes(timeout_mins);
        let before = self.persistent.setup_sessions.len();
        self.persistent
            .setup_sessions
            .retain(|_, session| session.updated_at_utc >= cutoff);
        if self.persistent.setup_sessions.len() != before {
            self.state_dirty = true;
        }
    }

    /// Generates a unique subscription ID (`"S" + 8 uppercase hex chars`, matching C# `CreateSubscriptionId`).
    #[must_use]
    pub fn create_subscription_id(&self) -> String {
        let used: HashSet<String> = self
            .persistent
            .subscriptions
            .keys()
            .map(|k| k.to_ascii_uppercase())
            .collect();
        let mut rng = rand::thread_rng();
        for _ in 0..100 {
            let val: u32 = rng.gen();
            let candidate = format!("S{val:08X}");
            if !used.contains(&candidate) {
                return candidate;
            }
        }
        let uuid_hex = Uuid::new_v4().simple().to_string().to_ascii_uppercase();
        format!("S{}", &uuid_hex[..12])
    }

    /// Generates a unique 6-digit numeric channel link code (`GenerateChannelLinkCode`).
    #[must_use]
    pub fn generate_channel_link_code(&self) -> String {
        let active: HashSet<String> = self
            .persistent
            .setup_sessions
            .values()
            .map(|s| s.channel_link_code.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        let mut rng = rand::thread_rng();
        for _ in 0..100 {
            let code = rng.gen_range(100_000..1_000_000).to_string();
            if !active.contains(&code) {
                return code;
            }
        }
        rng.gen_range(100_000_000..1_000_000_000).to_string()
    }

    /// Returns whether `user_id` has advanced menu enabled.
    #[must_use]
    pub fn is_advanced_menu_enabled(&self, user_id: i64) -> bool {
        self.persistent
            .user_preferences
            .get(&user_id.to_string())
            .is_some_and(|p| p.advanced_menu_enabled)
    }

    /// Sets `advanced_menu_enabled` for `user_id`.
    pub fn set_advanced_menu_enabled(&mut self, user_id: i64, enabled: bool) {
        let entry = self
            .persistent
            .user_preferences
            .entry(user_id.to_string())
            .or_default();
        if entry.advanced_menu_enabled != enabled {
            entry.advanced_menu_enabled = enabled;
            entry.updated_at_utc = Utc::now();
            self.state_dirty = true;
        }
    }

    /// Returns whether `user_id` is currently in GPT assistant mode.
    #[must_use]
    pub fn is_assistant_mode_enabled(&self, user_id: i64) -> bool {
        self.persistent
            .user_preferences
            .get(&user_id.to_string())
            .is_some_and(|p| p.assistant_mode_enabled)
    }

    /// Sets `assistant_mode_enabled` for `user_id`.
    pub fn set_assistant_mode_enabled(&mut self, user_id: i64, enabled: bool) {
        let key = user_id.to_string();
        if !enabled && !self.persistent.user_preferences.contains_key(&key) {
            return;
        }
        let entry = self.persistent.user_preferences.entry(key).or_default();
        if entry.assistant_mode_enabled != enabled {
            entry.assistant_mode_enabled = enabled;
            entry.updated_at_utc = Utc::now();
            self.state_dirty = true;
        }
    }

    /// Applies chat/topic rename detection from an incoming Telegram update (`ChatRenames.cs`).
    /// Returns the number of subscriptions updated.
    pub fn apply_chat_rename(&mut self, update: &TelegramUpdateDto) -> usize {
        let message = update
            .channel_post
            .as_ref()
            .or(update.edited_channel_post.as_ref())
            .or(update.message.as_ref());
        let chat = update
            .my_chat_member
            .as_ref()
            .and_then(|m| m.chat.as_ref())
            .or_else(|| message.and_then(|m| m.chat.as_ref()));
        let Some(chat) = chat else {
            return 0;
        };
        if chat
            .chat_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("private"))
        {
            return 0;
        }

        let chat_id = chat.id.to_string();
        let title = chat
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let msg_for_topic = if update.my_chat_member.is_none() {
            message
        } else {
            None
        };
        let topic_id = msg_for_topic.and_then(resolve_message_thread_id);
        let topic_name = msg_for_topic
            .and_then(|m| m.forum_topic_edited.as_ref())
            .and_then(|e| e.name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut renamed = 0;
        for sub in self.persistent.subscriptions.values_mut() {
            if sub.channel_chat_id != chat_id {
                continue;
            }
            let mut changed = false;
            if let Some(new_title) = title {
                if sub.channel_display_name != new_title {
                    sub.channel_display_name = new_title.to_string();
                    changed = true;
                }
            }
            if let (Some(new_topic), Some(tid)) = (topic_name, topic_id) {
                if sub.message_thread_id == Some(tid)
                    && sub.message_thread_name.as_deref() != Some(new_topic)
                {
                    sub.message_thread_name = Some(new_topic.to_string());
                    changed = true;
                }
            }
            if changed {
                renamed += 1;
            }
        }

        if renamed > 0 {
            self.state_dirty = true;
        }
        renamed
    }

    /// Touches `updated_at_utc` on a user's active setup session and marks state dirty.
    pub fn touch_setup_session(&mut self, user_id: i64) {
        if let Some(session) = self.persistent.setup_sessions.get_mut(&user_id.to_string()) {
            session.updated_at_utc = Utc::now();
            self.state_dirty = true;
        }
    }

    /// Upserts a setup session for `session.user_id` and marks state dirty.
    pub fn upsert_setup_session(&mut self, mut session: SetupSessionState) {
        session.updated_at_utc = Utc::now();
        if session.setup_attempt.is_none() {
            let mut attempt = dtek_core::models::SetupAttempt {
                id: uuid::Uuid::new_v4().simple().to_string(),
                started_ms: session.updated_at_utc.timestamp_millis(),
                edited: !session.editing_subscription_id.is_empty(),
                route: String::new(),
                recorded: Default::default(),
            };
            attempt.via(&session);
            session.setup_attempt = Some(attempt);
        }
        self.persistent
            .setup_sessions
            .insert(session.user_id.to_string(), session);
        self.state_dirty = true;
    }

    /// Stages the active queued WebApp submission receipt for atomic persistence with state.
    pub fn mark_pending_webapp_submission_accepted(&mut self) {
        if let Some(receipt) = self.active_queued_webapp_receipt.clone() {
            let key = format!("{}:{}", receipt.user_id, receipt.launch_id);
            self.persistent
                .pending_web_app_receipts
                .insert(key, receipt);
            self.state_dirty = true;
        }
    }

    /// Discards any staged WebApp receipt if the commit rolled back.
    pub fn discard_pending_webapp_submission_accepted(&mut self) {
        if let Some(receipt) = &self.active_queued_webapp_receipt {
            let key = format!("{}:{}", receipt.user_id, receipt.launch_id);
            self.persistent.pending_web_app_receipts.remove(&key);
        }
    }

    /// Returns all subscriptions owned by `user_id`, sorted deterministically by creation time then ID.
    #[must_use]
    pub fn owned_subscriptions(&self, user_id: i64) -> Vec<ChannelSubscriptionState> {
        let mut list: Vec<ChannelSubscriptionState> = self
            .persistent
            .subscriptions
            .values()
            .filter(|sub| sub.owner_user_id == user_id)
            .cloned()
            .collect();
        list.sort_by(|a, b| {
            a.created_at_utc
                .cmp(&b.created_at_utc)
                .then_with(|| a.subscription_id.cmp(&b.subscription_id))
        });
        list
    }

    /// Looks up a subscription owned by `user_id` by full `subscription_id` or compact selector (`~<hash>`).
    #[must_use]
    pub fn find_owned_subscription(
        &self,
        user_id: i64,
        key_or_selector: &str,
    ) -> Option<&ChannelSubscriptionState> {
        let selector = key_or_selector.trim();
        if selector.is_empty() {
            return None;
        }
        if let Some(sub) = self.persistent.subscriptions.get(selector) {
            if sub.owner_user_id == user_id {
                return Some(sub);
            }
        }
        self.persistent.subscriptions.values().find(|sub| {
            sub.owner_user_id == user_id
                && (sub.subscription_id.eq_ignore_ascii_case(selector)
                    || crate::parsing::compact_manage_selector(&sub.subscription_id) == selector)
        })
    }

    /// Returns `true` if `user_id` is currently marked as having blocked the bot.
    #[must_use]
    pub fn blocked_recipient_since(&self, user_id: i64) -> Option<DateTime<Utc>> {
        self.persistent
            .user_preferences
            .get(&user_id.to_string())
            .and_then(|p| p.telegram_blocked_at_utc)
    }

    /// Prunes stale `source_sync_regions` entries for regions with zero enabled subscriptions
    /// and removes disabled/deleted/non-source-error subscription IDs from `failing_subscription_ids`.
    pub fn reconcile_source_sync_regions(&mut self) -> bool {
        let mut changed = false;
        // Older workers promoted pending details of a single building to an outage
        // of the whole region. An emergency may keep that stale marker indefinitely.
        let pending = dtek_core::models::DtekAddressLookupResult::PENDING_ADDRESS_DETAILS;
        let prefix = crate::outage_text::SOURCE_SYNC_ERROR_PREFIX;
        let legacy = format!("{prefix}{pending}");
        for sub in self.persistent.subscriptions.values_mut() {
            if sub.last_sync_error.as_deref() == Some(legacy.as_str()) {
                sub.last_sync_error = sub
                    .last_owner_notified_sync_error
                    .clone()
                    .filter(|err| err != &legacy);
                changed = true;
            }
        }
        self.persistent.source_sync_regions.retain(|region_id, _| {
            let has_enabled = self
                .persistent
                .subscriptions
                .values()
                .any(|sub| sub.enabled && sub.region_id.eq_ignore_ascii_case(region_id));
            if !has_enabled {
                changed = true;
            }
            has_enabled
        });
        for (region_id, region) in &mut self.persistent.source_sync_regions {
            let before = region.failing_subscription_ids.len();
            region.failing_subscription_ids.retain(|id| {
                self.persistent.subscriptions.get(id).is_some_and(|sub| {
                    sub.enabled
                        && sub.region_id.eq_ignore_ascii_case(region_id)
                        && crate::outage_text::is_source_sync_error(sub.last_sync_error.as_deref())
                })
            });
            if region.failing_subscription_ids.len() != before {
                changed = true;
            }
            // Do not flush an old pending-address warning after restart. Preserve
            // the alert if a genuine failure is still affecting other subscriptions.
            if region.last_error.as_deref() == Some(pending)
                || region
                    .pending_alerts
                    .iter()
                    .any(|a| !a.is_recovery && a.error == pending)
            {
                let remaining = region.failing_subscription_ids.iter().find_map(|id| {
                    self.persistent
                        .subscriptions
                        .get(id)?
                        .last_sync_error
                        .as_deref()?
                        .strip_prefix(prefix)
                        .map(str::to_owned)
                });
                if region.last_error.as_deref() == Some(pending) {
                    region.last_error = remaining.clone();
                }
                region.pending_alerts.retain_mut(|alert| {
                    if alert.is_recovery || alert.error != pending {
                        return true;
                    }
                    let Some(error) = &remaining else {
                        return false;
                    };
                    alert.error.clone_from(error);
                    alert.subscription_count = region.failing_subscription_ids.len() as i32;
                    alert.message = None;
                    true
                });
                changed = true;
            }
            if region.is_unavailable && region.failing_subscription_ids.is_empty() {
                region.is_unavailable = false;
                region.unavailable_since_utc = None;
                region.last_error = None;
                changed = true;
            }
        }
        if changed {
            self.state_dirty = true;
        }
        changed
    }

    pub fn reconcile_legacy_blocked_pauses(&mut self) -> Vec<(i64, DateTime<Utc>)> {
        let mut blocked_users: BTreeSet<(i64, DateTime<Utc>)> = BTreeSet::new();
        let legacy: Vec<(i64, DateTime<Utc>)> = self
            .persistent
            .subscriptions
            .values()
            .filter(|sub| is_blocked_by_user_pause(sub))
            .filter_map(|sub| {
                let target = sub
                    .channel_chat_id
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .filter(|&id| id > 0)
                    .unwrap_or(sub.owner_user_id);
                (target > 0).then_some((target, sub.updated_at_utc))
            })
            .collect();

        for (uid, updated_at) in legacy {
            let entry = self
                .persistent
                .user_preferences
                .entry(uid.to_string())
                .or_default();
            if entry.telegram_blocked_at_utc.is_none() {
                entry.telegram_blocked_at_utc = Some(updated_at);
                self.state_dirty = true;
            }
        }

        for (key, pref) in &self.persistent.user_preferences {
            if let (Ok(uid), Some(blocked_at)) = (key.parse::<i64>(), pref.telegram_blocked_at_utc)
            {
                if uid > 0 {
                    blocked_users.insert((uid, blocked_at));
                }
            }
        }

        blocked_users.into_iter().collect()
    }
}

/// Returns `true` when `sub` was auto-paused specifically due to a 403 user block.
#[must_use]
pub fn is_blocked_by_user_pause(sub: &ChannelSubscriptionState) -> bool {
    !sub.enabled
        && sub
            .last_sync_error
            .as_deref()
            .is_some_and(|err| err.eq_ignore_ascii_case(BLOCKED_BY_USER_PAUSE_ERROR))
}

/// Checks if a subscription's owner or direct-chat recipient is marked blocked in `state`.
#[must_use]
pub fn is_subscription_recipient_blocked_in_state(
    state: &BotPersistentState,
    sub: &ChannelSubscriptionState,
    except_user_id: i64,
) -> bool {
    let is_user_blocked = |uid: i64| -> bool {
        uid > 0
            && uid != except_user_id
            && state
                .user_preferences
                .get(&uid.to_string())
                .and_then(|p| p.telegram_blocked_at_utc)
                .is_some()
    };
    if is_user_blocked(sub.owner_user_id) {
        return true;
    }
    if let Ok(chat_uid) = sub.channel_chat_id.trim().parse::<i64>() {
        if is_user_blocked(chat_uid) {
            return true;
        }
    }
    false
}

/// Only definite, chat-level send denials qualify. A failed edit/delete or a rate
/// limit does not establish loss of permission to publish new messages.
#[must_use]
pub fn telegram_publication_pause_reason(
    status: Option<u16>,
    text: Option<&str>,
) -> Option<&'static str> {
    if is_missing_telegram_chat_error(status, text) {
        return Some(MISSING_TELEGRAM_CHAT_PAUSE_ERROR);
    }
    if !matches!(status, Some(400 | 403)) {
        return None;
    }
    let raw = text?.trim().trim_end_matches('.').to_ascii_lowercase();
    let desc = raw
        .strip_prefix("bad request: ")
        .or_else(|| raw.strip_prefix("forbidden: "))
        .unwrap_or(&raw);
    matches!(
        desc,
        "need administrator rights in the channel chat"
            | "need administrator rights in the channel"
            | "need administrator rights in the chat"
            | "not enough rights to send text messages to the chat"
            | "not enough rights to send photos to the chat"
            | "not enough rights to send messages to the chat"
            | "bot is not a member of the channel chat"
            | "bot was kicked from the channel chat"
            | "bot was kicked from the supergroup chat"
            | "bot was kicked from the group chat"
            | "chat_write_forbidden"
    )
    .then_some(TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR)
}

/// Checks if a Telegram API error indicates a missing chat (`400`/`403` `"chat not found"`).
#[must_use]
pub fn is_missing_telegram_chat_error(status_code: Option<u16>, error_text: Option<&str>) -> bool {
    if !matches!(status_code, Some(400 | 403)) {
        return false;
    }
    let desc = error_text.unwrap_or("").trim().trim_end_matches('.');
    desc.eq_ignore_ascii_case("chat not found")
        || desc.eq_ignore_ascii_case("Bad Request: chat not found")
        || desc.eq_ignore_ascii_case("Forbidden: chat not found")
}

/// Checks if a Telegram API error indicates the user blocked the bot (`403` private chat).
#[must_use]
pub fn is_blocked_user_telegram_failure(
    chat_id: &str,
    status_code: Option<u16>,
    error_text: Option<&str>,
) -> bool {
    let Ok(id) = chat_id.trim().parse::<i64>() else {
        return false;
    };
    id > 0
        && status_code == Some(403)
        && error_text
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("bot was blocked by the user")
}

/// Extracts a positive Telegram forum thread ID from a message.
#[must_use]
pub fn resolve_message_thread_id(message: &TelegramMessageDto) -> Option<i32> {
    message.message_thread_id.filter(|&id| id > 0)
}

/// Extracts a forum topic name from message creation/edit/reply metadata.
#[must_use]
pub fn resolve_message_thread_name(message: &TelegramMessageDto) -> Option<String> {
    resolve_message_thread_id(message)?;
    message
        .forum_topic_created
        .as_ref()
        .and_then(|t| t.name.as_deref())
        .or_else(|| {
            message
                .forum_topic_edited
                .as_ref()
                .and_then(|t| t.name.as_deref())
        })
        .or_else(|| {
            message
                .reply_to_message
                .as_deref()
                .and_then(|r| r.forum_topic_created.as_ref())
                .and_then(|t| t.name.as_deref())
        })
        .or_else(|| {
            message
                .reply_to_message
                .as_deref()
                .and_then(|r| r.forum_topic_edited.as_ref())
                .and_then(|t| t.name.as_deref())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Returns the user ID if `chat` is a private chat matching `from` (or `from` is absent).
#[must_use]
pub fn private_chat_user(
    chat: Option<&TelegramChatDto>,
    from: Option<&dtek_core::models::TelegramUserDto>,
) -> Option<i64> {
    let c = chat?;
    if c.id <= 0 {
        return None;
    }
    if !c
        .chat_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("private"))
    {
        return None;
    }
    if let Some(u) = from {
        if u.id != c.id {
            return None;
        }
    }
    Some(c.id)
}

/// Normalizes a freshly loaded `BotPersistentState` (`NormalizeState` in C#).
pub fn normalize_bot_state(state: &mut BotPersistentState) {
    for (id, sub) in &mut state.subscriptions {
        if sub.subscription_id.trim().is_empty() {
            sub.subscription_id = id.clone();
        }
        sub.reminder_minutes =
            ChannelSubscriptionState::normalize_reminder_minutes(sub.reminder_minutes);
        if sub.message_thread_id.is_some_and(|tid| tid <= 0) {
            sub.message_thread_id = None;
            sub.message_thread_name = None;
        }
        if let Some(pa) = &mut sub.post_appearance_settings {
            let had_ranges = !pa.quiet_hours_ranges.is_empty();
            pa.quiet_hours_ranges.retain(|range| range.is_valid());
            pa.quiet_hours_ranges.truncate(QuietHoursRange::MAX_RANGES);
            pa.sync_quiet_hours_legacy();
            if (had_ranges && pa.quiet_hours_ranges.is_empty())
                || !(QuietHoursRange {
                    start: pa.quiet_hours_start,
                    end: pa.quiet_hours_end,
                })
                .is_valid()
            {
                // A corrupt record must not silently mute unrelated hours.
                let defaults = PostAppearanceSettings::default();
                pa.quiet_hours_enabled = false;
                pa.quiet_hours_start = defaults.quiet_hours_start;
                pa.quiet_hours_end = defaults.quiet_hours_end;
            }
        }
    }
    state
        .finished_ahead_update_ids
        .retain(|&id| id > state.last_update_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn state_commands_mutate_and_publish_snapshot() {
        let (mut runtime, handle) = BotRuntimeState::new();
        let sub = ChannelSubscriptionState {
            subscription_id: "S00000001".into(),
            owner_user_id: 42,
            channel_chat_id: "42".into(),
            enabled: true,
            ..ChannelSubscriptionState::default()
        };

        handle
            .post(StateCommand::UpsertSubscription {
                subscription: Box::new(sub),
                reply: None,
            })
            .unwrap();

        assert!(runtime.persistent.subscriptions.is_empty());
        runtime.drain_commands();
        assert_eq!(runtime.persistent.subscriptions.len(), 1);
        assert_eq!(handle.snapshot().subscriptions.len(), 1);
    }

    #[test]
    fn blocked_transition_pauses_and_reengage_restores_only_auto_paused() {
        let (mut runtime, _handle) = BotRuntimeState::new();
        let sub_active = ChannelSubscriptionState {
            subscription_id: "S1".into(),
            owner_user_id: 77,
            channel_chat_id: "77".into(),
            enabled: true,
            ..ChannelSubscriptionState::default()
        };

        let sub_manual_pause = ChannelSubscriptionState {
            subscription_id: "S2".into(),
            owner_user_id: 77,
            channel_chat_id: "77".into(),
            enabled: false,
            last_sync_error: None,
            ..ChannelSubscriptionState::default()
        };

        runtime
            .persistent
            .subscriptions
            .insert("S1".into(), sub_active);
        runtime
            .persistent
            .subscriptions
            .insert("S2".into(), sub_manual_pause);

        let t1 = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
        runtime.apply_blocked_user_transition(77, true, t1, false);
        assert!(!runtime.persistent.subscriptions["S1"].enabled);
        assert!(is_blocked_by_user_pause(
            &runtime.persistent.subscriptions["S1"]
        ));
        assert!(!runtime.persistent.subscriptions["S2"].enabled);
        assert!(!is_blocked_by_user_pause(
            &runtime.persistent.subscriptions["S2"]
        ));

        let t2 = Utc.with_ymd_and_hms(2026, 6, 1, 11, 0, 0).unwrap();
        runtime.apply_blocked_user_transition(77, false, t2, true);
        assert!(runtime.persistent.subscriptions["S1"].enabled);
        assert!(!runtime.persistent.subscriptions["S2"].enabled);
    }

    #[test]
    fn quiet_hours_cache_respects_kyiv_window() {
        let (mut runtime, handle) = BotRuntimeState::new();
        let sub = ChannelSubscriptionState {
            subscription_id: "S1".into(),
            channel_chat_id: "-100123".into(),
            enabled: true,
            post_appearance_settings: Some(PostAppearanceSettings {
                quiet_hours_enabled: true,
                quiet_hours_start: 22,
                quiet_hours_end: 7,
                ..PostAppearanceSettings::default()
            }),
            ..ChannelSubscriptionState::default()
        };
        runtime.persistent.subscriptions.insert("S1".into(), sub);
        runtime.publish_snapshot();

        // 20:00 UTC in summer (Kyiv UTC+3) = 23:00 Kyiv -> quiet!
        let quiet_time = Utc.with_ymd_and_hms(2026, 6, 1, 20, 0, 0).unwrap();
        assert!(handle.is_quiet_chat("-100123", quiet_time));
        // 09:00 UTC = 12:00 Kyiv -> not quiet!
        let day_time = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
        assert!(!handle.is_quiet_chat("-100123", day_time));
    }

    #[test]
    fn quiet_hours_state_filters_invalid_periods_without_inventing_a_window() {
        let mut state = BotPersistentState::default();
        let invalid = QuietHoursRange { start: 14, end: 24 };
        let valid = QuietHoursRange { start: 13, end: 15 };
        for (id, ranges) in [
            ("mixed", vec![invalid, valid]),
            ("bad", vec![invalid]),
            ("extra", vec![valid; QuietHoursRange::MAX_RANGES + 1]),
        ] {
            state.subscriptions.insert(
                id.to_string(),
                ChannelSubscriptionState {
                    post_appearance_settings: Some(PostAppearanceSettings {
                        quiet_hours_enabled: true,
                        quiet_hours_ranges: ranges,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        normalize_bot_state(&mut state);
        let settings = |id: &str| {
            state.subscriptions[id]
                .post_appearance_settings
                .as_ref()
                .unwrap()
        };
        assert_eq!(settings("mixed").quiet_hours_ranges, [valid]);
        assert_eq!(settings("mixed").quiet_hours_start, valid.start);
        assert_eq!(settings("mixed").quiet_hours_end, valid.end);
        assert!(!settings("bad").quiet_hours_enabled);
        assert_eq!(
            settings("extra").quiet_hours_ranges.len(),
            QuietHoursRange::MAX_RANGES
        );
    }

    #[test]
    fn targeted_background_patches_preserve_user_edits_and_never_resurrect_deleted() {
        let (mut runtime, handle) = BotRuntimeState::new();
        let t0 = Utc
            .with_ymd_and_hms(2026, 6, 1, 9, 0, 0)
            .single()
            .unwrap_or_else(Utc::now);
        let mut sub = ChannelSubscriptionState {
            subscription_id: "S_RACE".into(),
            owner_user_id: 500,
            channel_chat_id: "500".into(),
            region_id: "kyiv".into(),
            street: "Хрещатик".into(),
            house: "1".into(),
            group_key: Some("GPV1.1".into()),
            enabled: true,
            ..ChannelSubscriptionState::default()
        };
        sub.day_messages.insert(
            "1000".into(),
            DayMessageState {
                day_epoch: 1000,
                message_id: 77,
                ..DayMessageState::default()
            },
        );
        let expected_target = crate::publication::flow::interactive_sync_target(&sub);
        let mut patched_sub = sub.clone();
        patched_sub.selected_line_id = "1".into();
        let post_patch_target = crate::publication::flow::interactive_sync_target(&patched_sub);
        runtime
            .persistent
            .subscriptions
            .insert("S_RACE".into(), sub);
        runtime.publish_snapshot();

        // User concurrently updates post_appearance_settings on the main loop while background sync runs.
        if let Some(live) = runtime.persistent.subscriptions.get_mut("S_RACE") {
            live.post_appearance_settings = Some(PostAppearanceSettings {
                quiet_hours_enabled: true,
                quiet_hours_start: 23,
                quiet_hours_end: 6,
                ..PostAppearanceSettings::default()
            });
        }

        assert!(handle
            .post(StateCommand::PatchSubscriptionSync(Box::new(
                SubscriptionSyncPatch {
                    subscription_id: "S_RACE".into(),
                    expected_target: expected_target.clone(),
                    expected_owner_revision: 0,
                    group_key: Some("GPV2.1".into()),
                    group_label: Some("Група 2.1".into()),
                    last_confirmed_group_key: Some("GPV2.1".into()),
                    last_confirmed_line_count: 1,
                    line_selection_needs_confirmation: false,
                    selected_line_id: "1".into(),
                    last_outage_info_text: Some("Екстрене".into()),
                    last_outage_info_change_key: Some("k1".into()),
                    updated_at_utc: t0,
                },
            )))
            .is_ok());
        assert!(handle
            .post(StateCommand::AppendChangeHistoryEntry {
                subscription_id: "S_RACE".into(),
                expected_target: post_patch_target,
                entry: SubscriptionChangeHistoryItem {
                    timestamp_utc: t0,
                    group_changed: true,
                    schedule_changed: false,
                    outage_info_changed: false,
                    summary: "група 1.1 -> 2.1".into(),
                },
                tz: dtek_core::time::KYIV_TZ,
                now_utc: t0,
            })
            .is_ok());
        runtime.drain_commands();

        let after = &runtime.persistent.subscriptions["S_RACE"];
        assert_eq!(after.group_key.as_deref(), Some("GPV2.1"));
        assert!(after
            .post_appearance_settings
            .as_ref()
            .is_some_and(|pa| pa.quiet_hours_enabled));
        assert_eq!(after.day_messages.len(), 1);
        assert_eq!(after.change_history.len(), 1);

        // User deletes subscription; queued background commands MUST NOT resurrect it!
        runtime.persistent.subscriptions.remove("S_RACE");
        assert!(handle
            .post(StateCommand::RemoveDayMessages {
                subscription_id: "S_RACE".into(),
                day_keys: vec!["1000".into()],
                updated_at_utc: t0,
            })
            .is_ok());
        assert!(handle
            .post(StateCommand::PatchSubscriptionSync(Box::new(
                SubscriptionSyncPatch {
                    subscription_id: "S_RACE".into(),
                    expected_target,
                    expected_owner_revision: 0,
                    group_key: Some("GPV3.1".into()),
                    group_label: None,
                    last_confirmed_group_key: None,
                    last_confirmed_line_count: 0,
                    line_selection_needs_confirmation: false,
                    selected_line_id: String::new(),
                    last_outage_info_text: None,
                    last_outage_info_change_key: None,
                    updated_at_utc: t0,
                },
            )))
            .is_ok());
        runtime.drain_commands();
        assert!(!runtime.persistent.subscriptions.contains_key("S_RACE"));
    }

    #[test]
    fn noop_sync_patch_and_set_sync_error_do_not_dirty_state() {
        let (mut runtime, handle) = BotRuntimeState::new();
        let t0 = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 6, 1, 10, 5, 0).unwrap();

        let mut sub = ChannelSubscriptionState {
            subscription_id: "S_NOOP".into(),
            owner_user_id: 42,
            region_id: "kyiv".into(),
            street: "Хрещатик".into(),
            house: "1".into(),
            group_key: Some("GPV1.1".into()),
            group_label: Some("Група 1.1".into()),
            last_confirmed_group_key: Some("GPV1.1".into()),
            last_confirmed_line_count: 1,
            selected_line_id: "1".into(),
            enabled: true,
            updated_at_utc: t0,
            ..ChannelSubscriptionState::default()
        };
        let target = crate::publication::interactive_sync_target(&sub);
        sub.last_sync_error = None;
        sub.last_owner_notified_sync_error = None;
        runtime.persistent.subscriptions.insert("S_NOOP".into(), sub);
        runtime.publish_snapshot();
        runtime.state_dirty = false;

        // Identical sync patch and clearing an already-empty error must be complete no-ops.
        handle
            .record_subscription_sync_patch(SubscriptionSyncPatch {
                subscription_id: "S_NOOP".into(),
                expected_target: target.clone(),
                expected_owner_revision: 0,
                group_key: Some("GPV1.1".into()),
                group_label: Some("Група 1.1".into()),
                last_confirmed_group_key: Some("GPV1.1".into()),
                last_confirmed_line_count: 1,
                line_selection_needs_confirmation: false,
                selected_line_id: "1".into(),
                last_outage_info_text: None,
                last_outage_info_change_key: None,
                updated_at_utc: t1,
            })
            .unwrap();
        handle
            .post(StateCommand::SetSyncError {
                subscription_id: "S_NOOP".into(),
                last_sync_error: None,
                last_owner_notified_sync_error: None,
                clear_owner_notified: true,
            })
            .unwrap();
        runtime.drain_commands();

        assert!(
            !runtime.state_dirty,
            "no-op patch and clear must not mark state dirty"
        );
        assert_eq!(runtime.persistent.subscriptions["S_NOOP"].updated_at_utc, t0);

        // Actual field change MUST mark state dirty and update `updated_at_utc`.
        handle
            .record_subscription_sync_patch(SubscriptionSyncPatch {
                subscription_id: "S_NOOP".into(),
                expected_target: target,
                expected_owner_revision: 0,
                group_key: Some("GPV2.1".into()),
                group_label: Some("Група 2.1".into()),
                last_confirmed_group_key: Some("GPV2.1".into()),
                last_confirmed_line_count: 1,
                line_selection_needs_confirmation: false,
                selected_line_id: "1".into(),
                last_outage_info_text: None,
                last_outage_info_change_key: None,
                updated_at_utc: t1,
            })
            .unwrap();
        runtime.drain_commands();
        assert!(runtime.state_dirty);
        assert_eq!(runtime.persistent.subscriptions["S_NOOP"].updated_at_utc, t1);
        assert_eq!(
            runtime.persistent.subscriptions["S_NOOP"]
                .group_key
                .as_deref(),
            Some("GPV2.1")
        );

        let e0 = handle.schedule_change_epoch();
        let e1 = handle.bump_schedule_change_epoch();
        assert_eq!(e1, e0 + 1);
        assert_eq!(handle.schedule_change_epoch(), e1);
    }
}
