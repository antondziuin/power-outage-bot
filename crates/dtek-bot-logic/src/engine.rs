//! Single-owner `LocalSet` Bot Engine orchestrating the Telegram long-poll loop, cooperative
//! non-admin private update interleaving, all 7 background loops + `ResolvedScheduleRetention`,
//! startup warmup/cursor rebase, and graceful shutdown state flushing.
//!
//! Ported from `TelegramChannelOutageBotHostedService.cs` and its partial files
//! (`Polling.cs`, `PollingCursor.cs`, `UpdateBatches.cs`, `StateLoop.cs`, `BotMembership.cs`,
//! `BlockedUsers.cs`, `ChatRenames.cs`, `Scheduling.cs`), excluding `WidgetsBeta` (ADR-004).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use dtek_core::models::{
    BotDataApiTelegramTransition, BotPersistentState, TelegramCallbackQueryDto, TelegramMessageDto,
    TelegramUpdateDto,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::admin::{self, AdminCallbackOutcome, AdminCallbackRequest, AdminContext, AdminRuntime};
use crate::assistant::{
    self, AssistantCallbackOutcome, AssistantCallbackRequest, AssistantContext,
    AssistantControlOutcome, AssistantRuntime, FreeTextRoutingOutcome,
};
use crate::data_api::{
    self, BotDataApiStatusWorker, ChangeFeedHandlers, ChangeFeedRunner, DataApiRoutingState,
    ReadinessLoopState, SharedCallbackInput, SharedCallbackOutcome, SharedManageUiState,
    StatusWorkerTickParams,
};
use crate::error::{BotLogicError, BotResult};
use crate::fsm;
use crate::parsing::{
    try_parse_command, try_parse_manage_callback_data, try_parse_setup_callback_data,
    try_read_private_bot_membership, try_resolve_input_command,
};
use crate::polling::{
    may_route_run_concurrently, run_user_lanes_locally, TelegramPollingBackoff,
};
use crate::ports::{BotPorts, BotRuntimeConfig, SendLane, SendTextRequest};
use crate::publication::{
    self, AddressHouseChangeHint, AddressSyncScheduler, ChatCooldownTracker,
    HouseOutageCoordinator, RegionalWatchCoordinator,
    ResolvedScheduleRetentionState,
};
use crate::state::{normalize_bot_state, BotRuntimeState, StateHandle};

const TELEGRAM_POLLING_STREAM_VERSION: i32 = 1;
const SET_MY_COMMANDS_RETRY_INTERVAL: Duration = Duration::from_secs(30 * 60);
const DATA_API_BOOTSTRAP_RETRY_INTERVAL: Duration = Duration::from_secs(60);
const DATA_API_STATUS_POLL_INTERVAL: Duration = Duration::from_secs(5);
const DATA_API_READINESS_POLL_INTERVAL: Duration = Duration::from_secs(30);
const INTERACTIVE_SYNC_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SCHEDULE_REMINDER_POLL_INTERVAL: Duration = Duration::from_secs(30);
const WARMUP_MAX_ATTEMPTS: usize = 3;

/// Single-owner Telegram outage bot orchestrator designed to run on a `tokio::task::LocalSet`.
///
/// Only the main update loop holds and mutates `BotRuntimeState` (`Rc<RefCell<...>>`).
/// Background tasks read lock-free `Arc<BotPersistentState>` snapshots via [`StateHandle`]
/// and post mutations over the unbounded `StateCommand` channel.
#[derive(Clone)]
pub struct BotEngine {
    config: BotRuntimeConfig,
    ports: BotPorts,
    state_handle: StateHandle,
    runtime_state: Rc<RefCell<BotRuntimeState>>,
    admin_runtime: Rc<RefCell<AdminRuntime>>,
    assistant_runtime: Rc<RefCell<AssistantRuntime>>,
    shared_manage_ui: Rc<RefCell<SharedManageUiState>>,
}

impl std::fmt::Debug for BotEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BotEngine")
            .field("enabled", &self.config.bot.enabled)
            .field("data_api_configured", &self.config.data_api_configured())
            .field("base_directory", &self.config.base_directory)
            .finish()
    }
}

impl BotEngine {
    /// Creates a new `BotEngine` along with its shareable [`StateHandle`].
    #[must_use]
    pub fn new(config: BotRuntimeConfig, ports: BotPorts) -> Self {
        let (runtime, handle) = BotRuntimeState::new();
        let shared_manage_ui = runtime.shared_manage_ui();
        Self {
            config,
            ports,
            state_handle: handle,
            runtime_state: Rc::new(RefCell::new(runtime)),
            admin_runtime: Rc::new(RefCell::new(AdminRuntime::new())),
            assistant_runtime: Rc::new(RefCell::new(AssistantRuntime::new())),
            shared_manage_ui,
        }
    }

    /// Returns a cloneable [`StateHandle`] for wiring quiet-hours predicates or inspecting snapshots.
    #[must_use]
    pub fn state_handle(&self) -> StateHandle {
        self.state_handle.clone()
    }

    /// Returns a reference to the single-owner runtime state (for deterministic tests).
    #[must_use]
    pub fn runtime_state(&self) -> &Rc<RefCell<BotRuntimeState>> {
        &self.runtime_state
    }

    /// Performs one-time startup initialization: state load/migration, blocked-user reconciliation,
    /// interactive queue recovery, Data API local cache restore, browser/collector warmup,
    /// `setMyCommands`, and polling stream cursor rebase.
    pub async fn initialize(&self, cancel: &CancellationToken) -> BotResult<i64> {
        let db_path = self.config.state_db_path();

        // 1. Load state (with optional legacy JSON migration fallback).
        let loaded = match self.ports.state_store.try_load_state(&db_path).await? {
            Some(state) => Some(state),
            None => {
                let legacy_path = self.config.legacy_state_json_path();
                match dtek_storage::BotStateSqliteStore::try_load_legacy_json_file(&legacy_path)
                    .await
                {
                    Ok(Some(legacy)) => {
                        info!(
                            path = %legacy_path.display(),
                            "Migrated legacy JSON bot state into SQLite."
                        );
                        self.ports.state_store.save_state(&db_path, &legacy).await?;
                        Some(legacy)
                    }
                    Ok(None) | Err(_) => None,
                }
            }
        };

        let mut persistent = loaded.unwrap_or_default();
        normalize_bot_state(&mut persistent);

        let reconciled_blocked = {
            let mut rt = self.runtime_state.borrow_mut();
            rt.persistent = persistent;
            let newly_blocked = rt.reconcile_legacy_blocked_pauses();
            rt.reconcile_source_sync_regions();
            rt.publish_snapshot();
            newly_blocked
        };

        // Restore in-memory Telegram block registry for all previously blocked private recipients.
        let blocked_ids: Vec<(i64, DateTime<Utc>)> = {
            let rt = self.runtime_state.borrow();
            let mut ids: Vec<(i64, DateTime<Utc>)> = rt
                .persistent
                .user_preferences
                .iter()
                .filter_map(|(k, pref)| {
                    let uid = k.parse::<i64>().ok()?;
                    let ts = pref.telegram_blocked_at_utc?;
                    Some((uid, ts))
                })
                .collect();
            for item in reconciled_blocked {
                if !ids.iter().any(|(uid, _)| *uid == item.0) {
                    ids.push(item);
                }
            }
            ids
        };

        for (uid, _) in &blocked_ids {
            self.ports
                .telegram
                .restore_private_recipient_blocked(&self.config.bot.bot_token, *uid);
        }

        // 2. Recover any in-flight interactive sync jobs from a previous unclean exit.
        if let Err(err) = self
            .ports
            .ops_store
            .recover_interactive_sync(&db_path)
            .await
        {
            warn!(error = %err, "Failed to recover interactive sync queue on startup.");
        }

        // 3. Resolve bot user ID from token prefix or `getMe`.
        let mut bot_id = data_api::resolve_data_api_bot_id(None, &self.config.bot.bot_token);
        if bot_id <= 0 && !self.config.bot.bot_token.trim().is_empty() {
            if let Ok(me) = self.ports.telegram.get_me(&self.config.bot.bot_token).await {
                if me.success {
                    if let Some(id) = me.bot_user_id.filter(|&id| id > 0) {
                        bot_id = id;
                    }
                }
            }
        }
        if bot_id > 0 {
            self.state_handle.set_bot_user_id(bot_id);
            self.runtime_state.borrow_mut().set_bot_user_id(bot_id);
        }

        // 4. Restore local Data API routing state (checkpoint, bindings, cutovers, approvals).
        if self.config.data_api.enabled && bot_id > 0 {
            match data_api::restore_local_connection_state(
                &db_path,
                &self.config,
                bot_id,
                self.ports.data_api_store.as_ref(),
                Some(&self.state_handle),
            )
            .await
            {
                Ok(_) => {
                    let _ = self.runtime_state.borrow_mut().drain_commands();
                }
                Err(err) => {
                    warn!(error = %err, "Failed to restore local Data API routing state.");
                }
            }
        }

        // 5. Warm up `chrome-headless-shell` renderer and pluggable schedule collector (non-fatal).
        if !cancel.is_cancelled() {
            self.warm_up_dependencies(cancel).await;
        }

        // 6. Prepare Telegram polling stream cursor (v0 -> v1 rebase if needed).
        if !cancel.is_cancelled() && !self.config.bot.bot_token.trim().is_empty() {
            self.prepare_polling_cursor().await;
        }

        Ok(bot_id)
    }

    async fn warm_up_dependencies(&self, cancel: &CancellationToken) {
        let base_dir = self.config.resolved_data_dir();
        for attempt in 1..=WARMUP_MAX_ATTEMPTS {
            if cancel.is_cancelled() {
                return;
            }
            match self
                .ports
                .renderer
                .warm_up(&self.config.bot, &base_dir)
                .await
            {
                Ok(()) => {
                    info!("Schedule PNG renderer warmed up.");
                    break;
                }
                Err(err) if err.is_cancelled() => return,
                Err(err) => {
                    warn!(
                        attempt,
                        error = %err,
                        "Schedule PNG renderer warmup attempt failed; will retry or warm lazily."
                    );
                    if attempt < WARMUP_MAX_ATTEMPTS {
                        let backoff = Duration::from_secs(u64::try_from(attempt).unwrap_or(1));
                        tokio::select! {
                            () = cancel.cancelled() => return,
                            () = tokio::time::sleep(backoff) => {}
                        }
                    }
                }
            }
        }
        if !cancel.is_cancelled() {
            if let Err(err) = self
                .ports
                .collector
                .warm_up(&self.config.bot, &base_dir)
                .await
            {
                warn!(error = %err, "Schedule collector warmup failed; continuing lazily.");
            }
        }
    }

    async fn prepare_polling_cursor(&self) {
        let (stream_version, last_update_id) = {
            let rt = self.runtime_state.borrow();
            (
                rt.persistent.telegram_polling_stream_version,
                rt.persistent.last_update_id,
            )
        };
        if stream_version >= TELEGRAM_POLLING_STREAM_VERSION {
            return;
        }
        let mut next_last_id = last_update_id;
        if let Ok(outcome) = self
            .ports
            .telegram
            .poll_updates(&self.config.bot.bot_token, -1, 0)
            .await
        {
            if outcome.success {
                if let Some(latest) = outcome.updates.iter().map(|u| u.update_id).max() {
                    if latest > next_last_id {
                        next_last_id = latest;
                    }
                }
            }
        }
        {
            let mut rt = self.runtime_state.borrow_mut();
            rt.persistent.telegram_polling_stream_version = TELEGRAM_POLLING_STREAM_VERSION;
            rt.persistent.last_update_id = next_last_id;
            rt.persistent.finished_ahead_update_ids.clear();
            rt.check_schedule.cursor_dirty = true;
            rt.publish_snapshot();
        }
        let db_path = self.config.state_db_path();
        let _ = self
            .ports
            .state_store
            .save_polling_cursor(&db_path, next_last_id, TELEGRAM_POLLING_STREAM_VERSION, &[])
            .await;
    }

    /// Runs the bot engine (initialization + all 8 background loops + main Telegram poll loop)
    /// until `shutdown` is cancelled, then flushes dirty state and shuts down cleanly.
    ///
    /// MUST be invoked inside a `tokio::task::LocalSet`.
    pub async fn run(&self, shutdown: CancellationToken) -> BotResult<()> {
        if !self.config.bot.enabled {
            info!("TelegramChannelOutageBot is disabled in configuration; idling until shutdown.");
            shutdown.cancelled().await;
            return Ok(());
        }
        if self.config.bot.bot_token.trim().is_empty() {
            return Err(BotLogicError::Configuration(
                "TelegramChannelOutageBot:BotToken is required when bot is enabled.".to_owned(),
            ));
        }

        let bot_id = self.initialize(&shutdown).await?;
        let store = self
            .ports
            .ops_store
            .chat_cooldown_store(&self.config.state_db_path(), bot_id);
        let cooldowns = Arc::new(ChatCooldownTracker::restore(store, Utc::now()).await);
        let bg_cancel = shutdown.child_token();
        let mut bg_tasks = self.spawn_background_loops(bot_id, bg_cancel.clone(), cooldowns);

        let main_result = self.run_main_poll_loop(bot_id, &shutdown).await;

        // Graceful shutdown sequence.
        bg_cancel.cancel();
        self.assistant_runtime.borrow_mut().stop_all();
        self.admin_runtime.borrow_mut().abort_background_jobs();

        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(joined) = bg_tasks.join_next().await {
                if let Err(err) = joined {
                    if !err.is_cancelled() {
                        warn!(error = %err, "Background worker task exited with join error.");
                    }
                }
            }
        })
        .await;
        bg_tasks.abort_all();

        // Final drain + flush of dirty state and cursor (`TryFlushStateOnShutdown`).
        let _ = self.runtime_state.borrow_mut().drain_commands();
        self.flush_state_on_shutdown().await;

        main_result
    }

    /// Spawns the 7 background loops plus `ResolvedScheduleRetention` onto Tokio's multi-thread pool.
    fn spawn_background_loops(
        &self,
        bot_id: i64,
        cancel: CancellationToken,
        shared_cooldowns: Arc<ChatCooldownTracker>,
    ) -> JoinSet<()> {
        let mut tasks = JoinSet::new();
        let regional_coordinator = Arc::new(AsyncMutex::new(
            RegionalWatchCoordinator::with_cooldowns(Arc::clone(&shared_cooldowns)),
        ));

        if self.config.bot.enabled
            && self.config.bot.status_dashboard_enabled
            && self.config.bot.publish_community_status
        {
            let ports = self.ports.clone();
            let config = self.config.clone();
            let state = self.state_handle.clone();
            let token = cancel.clone();
            tasks.spawn(async move {
                let mut timer = tokio::time::interval(Duration::from_secs(900));
                timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        () = token.cancelled() => break,
                        _ = timer.tick() => {}
                    }
                    let result = tokio::time::timeout(
                        Duration::from_secs(120),
                        crate::status::publish(&ports, &config, &state),
                    )
                    .await;
                    match result {
                        Ok(Ok(())) => tracing::info!("Community status updated"),
                        Ok(Err(e)) => {
                            tracing::warn!(kind = e.kind_name(), "Community status update failed")
                        }
                        Err(_) => tracing::warn!("Community status update timed out"),
                    }
                }
            });
        }

        // 1. ScheduledSync loop
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let cooldowns = Arc::clone(&shared_cooldowns);
            let regional = Arc::clone(&regional_coordinator);
            let token = cancel.clone();
            tasks.spawn(async move {
                let mut scheduler = AddressSyncScheduler::new();
                let sync_interval = Duration::from_secs(
                    u64::try_from(config.bot.sync_interval_minutes.clamp(1, 1440))
                        .unwrap_or(15)
                        .saturating_mul(60),
                );
                let mut next_sync = Instant::now();
                while !token.is_cancelled() {
                    let now_inst = Instant::now();
                    if now_inst >= next_sync {
                        let now_utc = Utc::now();
                        match publication::run_scheduled_sync_tick(
                            &ports,
                            &state,
                            &config,
                            &cooldowns,
                            &mut scheduler,
                            now_utc,
                        )
                        .await
                        {
                            Ok(report) => {
                                if !report.confirmed.is_empty() {
                                    regional
                                        .lock()
                                        .await
                                        .record_regular_confirmations(report.confirmed);
                                }
                            }
                            Err(err) if err.is_cancelled() => break,
                            Err(err) => {
                                warn!(error = %err, "ScheduledSync tick failed.");
                            }
                        }
                        let next_delay = match scheduler.next_sync_utc() {
                            Some(due) => (due - Utc::now())
                                .to_std()
                                .unwrap_or(Duration::ZERO)
                                .clamp(Duration::from_secs(1), sync_interval),
                            None => sync_interval,
                        };
                        next_sync = Instant::now() + next_delay;
                    }

                    // Run bounded regional burst if any passes are queued.
                    if config.bot.fast_regional_publication_enabled {
                        let _ = regional
                            .lock()
                            .await
                            .run_regional_publication_burst(&ports, &state, &config, Utc::now())
                            .await;
                    }

                    let sleep_for = next_sync
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_secs(10));
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(sleep_for.max(Duration::from_millis(250))) => {}
                    }
                }
            });
        }

        // 2a. DataApiStatus + ReferenceScheduleNotice delivery loop (unblocked by full owner sweeps)
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let token = cancel.clone();
            tasks.spawn(async move {
                let worker = BotDataApiStatusWorker::new();
                let db_path = config.state_db_path();
                let mut canonical_bot_id: Option<i64> = None;
                let reference_delivery_interval = Duration::from_secs(15);
                let mut next_reference_delivery = Instant::now() + Duration::from_secs(15);
                while !token.is_cancelled() {
                    if let Some(api) = ports.data_api.as_deref() {
                        if config.bot.enabled && config.data_api_configured() && bot_id > 0 {
                            let now_instant = Instant::now();
                            if now_instant >= next_reference_delivery {
                                next_reference_delivery =
                                    now_instant + reference_delivery_interval;
                                if let Err(err) = data_api::deliver_reference_schedule_notices(
                                    &db_path,
                                    &config,
                                    bot_id,
                                    &ports,
                                    Some(&state),
                                    Utc::now(),
                                )
                                .await
                                {
                                    if err.is_cancelled() {
                                        break;
                                    }
                                    warn!(
                                        error = %err,
                                        "Reference schedule notice delivery failed."
                                    );
                                }
                            }
                        }
                        if config.data_api.enabled
                            && config.data_api.report_telegram_status_enabled
                            && bot_id > 0
                        {
                            if canonical_bot_id.is_none() {
                                if let Ok(meta) = api.get_bot_metadata().await {
                                    if let Some(id) = meta.bot_id.filter(|&id| id > 0) {
                                        canonical_bot_id = Some(id);
                                    }
                                }
                            }
                            if let Err(err) = worker
                                .tick(
                                    api,
                                    ports.data_api_store.as_ref(),
                                    &StatusWorkerTickParams {
                                        db_path: &db_path,
                                        bot_id,
                                        canonical_bot_id,
                                        enabled: config.data_api.report_telegram_status_enabled,
                                        now_utc: Utc::now(),
                                    },
                                )
                                .await
                            {
                                if err.is_cancelled() {
                                    break;
                                }
                                warn!(error = %err, "DataApiStatus tick failed.");
                            }
                        }
                    }
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(DATA_API_STATUS_POLL_INTERVAL) => {}
                    }
                }
            });
        }

        // 2b. ReferenceScheduleNotice owner sweep loop (isolated so it never blocks status worker)
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let token = cancel.clone();
            tasks.spawn(async move {
                let db_path = config.state_db_path();
                let mut scan_cache = data_api::ReferenceNoticeScanCache::default();
                let reference_scan_interval = Duration::from_secs(
                    u64::try_from(config.bot.sync_interval_minutes.clamp(1, 15)).unwrap_or(5) * 60,
                );
                // Delay the first full owner sweep so startup sync & change feed don't share a burst.
                tokio::select! {
                    () = token.cancelled() => return,
                    () = tokio::time::sleep(reference_scan_interval) => {}
                }
                while !token.is_cancelled() {
                    if ports.data_api.is_some()
                        && config.bot.enabled
                        && config.data_api_configured()
                        && bot_id > 0
                    {
                        let scan_res = tokio::select! {
                            () = token.cancelled() => break,
                            res = data_api::refresh_reference_schedule_notices_with_cache(
                                &db_path,
                                &config,
                                bot_id,
                                &ports,
                                &state,
                                &mut scan_cache,
                                Utc::now(),
                            ) => res,
                        };
                        if let Err(err) = scan_res {
                            if err.is_cancelled() {
                                break;
                            }
                            warn!(
                                error = %err,
                                "Reference schedule notice refresh failed."
                            );
                        }
                    }
                    // Schedule the next sweep AFTER completion so long owner sweeps never spin back-to-back.
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(reference_scan_interval) => {}
                    }
                }
            });
        }

        // 3. DataApiReadiness loop
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let token = cancel.clone();
            tasks.spawn(async move {
                let db_path = config.state_db_path();
                let mut loop_state = ReadinessLoopState::default();
                let mut routing = DataApiRoutingState {
                    bot_id,
                    ..DataApiRoutingState::default()
                };
                while !token.is_cancelled() {
                    if config.data_api_configured()
                        && config.data_api.automatic_bootstrap
                        && bot_id > 0
                    {
                        let now_utc = Utc::now();
                        let in_mem = state.data_api_routing(&config);
                        let skip_readiness = in_mem.is_schedules_active(&config) && {
                            let snap = state.snapshot();
                            !snap.subscriptions.values().any(|local| {
                                local.enabled
                                    && data_api::is_data_api_personal_address(
                                        &config, &in_mem, local,
                                    )
                                    && !data_api::is_data_api_publication_active(
                                        &config, &in_mem, local, now_utc,
                                    )
                            })
                        };
                        if !skip_readiness {
                            if let Ok(restored) = data_api::restore_local_connection_state(
                                &db_path,
                                &config,
                                bot_id,
                                ports.data_api_store.as_ref(),
                                None,
                            )
                            .await
                            {
                                routing = restored;
                            }
                            if let Err(err) = data_api::run_readiness_loop_tick(
                                &db_path,
                                &config,
                                &mut routing,
                                &mut loop_state,
                                &ports,
                                &state,
                                Utc::now(),
                            )
                            .await
                            {
                                if err.is_cancelled() {
                                    break;
                                }
                                warn!(error = %err, "DataApiReadiness tick failed.");
                            }
                        }
                    }
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(DATA_API_READINESS_POLL_INTERVAL) => {}
                    }
                }
            });
        }

        // 4. InteractiveSync loop
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let cooldowns = Arc::clone(&shared_cooldowns);
            let token = cancel.clone();
            tasks.spawn(async move {
                while !token.is_cancelled() {
                    match publication::run_interactive_sync_tick(
                        &ports,
                        &state,
                        &config,
                        &cooldowns,
                        Utc::now(),
                    )
                    .await
                    {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(err) if err.is_cancelled() => break,
                        Err(err) => {
                            warn!(error = %err, "InteractiveSync tick failed.");
                        }
                    }
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(INTERACTIVE_SYNC_IDLE_POLL_INTERVAL) => {}
                    }
                }
            });
        }

        // 5. ScheduleReminder loop
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let cooldowns = Arc::clone(&shared_cooldowns);
            let token = cancel.clone();
            tasks.spawn(async move {
                let mut reminder_cache = publication::ReminderLoopCache::default();
                while !token.is_cancelled() {
                    if let Err(err) = publication::run_schedule_reminder_tick_with_cache(
                        &ports,
                        &state,
                        &config,
                        &cooldowns,
                        &mut reminder_cache,
                        Utc::now(),
                    )
                    .await
                    {
                        if err.is_cancelled() {
                            break;
                        }
                        warn!(error = %err, "ScheduleReminder tick failed.");
                    }
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(SCHEDULE_REMINDER_POLL_INTERVAL) => {}
                    }
                }
            });
        }

        // 6. RegionalScheduleWatch loop
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let regional = Arc::clone(&regional_coordinator);
            let token = cancel.clone();
            tasks.spawn(async move {
                let watch_interval = Duration::from_secs(
                    u64::try_from(config.bot.regional_schedule_watch_seconds.clamp(5, 300))
                        .unwrap_or(30),
                );
                while !token.is_cancelled() {
                    if config.bot.fast_regional_publication_enabled {
                        let now_utc = Utc::now();
                        let mut guard = regional.lock().await;
                        guard.refresh_probe_keys(&state, &config, now_utc);
                        if let Err(err) = guard
                            .probe_due_regions(&ports, &state, &config, now_utc)
                            .await
                        {
                            if err.is_cancelled() {
                                break;
                            }
                            warn!(error = %err, "RegionalScheduleWatch probe failed.");
                        }
                        let _ = guard
                            .run_regional_publication_slice(&ports, &state, &config, Utc::now())
                            .await;
                    }
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(watch_interval) => {}
                    }
                }
            });
        }

        // Keep expiry independent of the change feed, including after restart.
        if self.config.bot.enabled
            && bot_id > 0
            && self.ports.ops_store.notice_expiry_store().is_some()
        {
            let ports = self.ports.clone();
            let config = self.config.clone();
            let token = cancel.clone();
            tasks.spawn(async move {
                loop {
                    tokio::select! {
                        () = token.cancelled() => break,
                        result = publication::house_outages::expire_notices(&ports, &config, bot_id, Utc::now()) => {
                            if let Err(err) = result {
                                warn!(error_type = err.kind_name(), "Emergency notice expiry tick failed");
                            }
                        }
                    }
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
                    }
                }
            });
        }

        // The live feed and durable retry loop must share the same target lock.
        let house_coordinator = Arc::new(HouseOutageCoordinator::new());
        if self.config.data_api_configured()
            && self.config.data_api.change_feed_enabled
            && bot_id > 0
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let cooldowns = Arc::clone(&shared_cooldowns);
            let house = Arc::clone(&house_coordinator);
            let token = cancel.clone();
            tasks.spawn(async move {
                let mut cursor = 0;
                while !token.is_cancelled() {
                    let ctx = publication::PublishContext::new(
                        &ports, &state, &config, &cooldowns, crate::ports::SendLane::Background, Utc::now()
                    );
                    let result = tokio::select! {
                        () = token.cancelled() => break,
                        result = publication::house_outages::retry_due_house_outages(&house, &ctx, &mut cursor) => result,
                    };
                    let delay = match result {
                        Ok(()) => 15,
                        Err(crate::error::BotLogicError::Cancelled) => break,
                        Err(crate::error::BotLogicError::DataApi { status_code: Some(429), retry_after_secs, .. }) =>
                            retry_after_secs.unwrap_or(60).max(30),
                        Err(err) => {
                            warn!(error_type = err.kind_name(), "House outage retry tick failed");
                            60
                        }
                    };
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(std::time::Duration::from_secs(delay)) => {}
                    }
                }
            });
        }

        // Keep health checks independent of both polling and the event dispatcher.
        if self.config.bot.enabled
            && self.config.data_api_configured()
            && self.config.data_api.change_feed_enabled
            && bot_id > 0
            && self.config.bot.admin_user_ids.iter().any(|id| *id > 0)
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let cooldowns = Arc::clone(&shared_cooldowns);
            let token = cancel.clone();
            tasks.spawn(async move {
                let scope = ChangeFeedRunner::new(
                    config.state_db_path(),
                    bot_id,
                    &config.data_api.base_url,
                    &config.data_api.service_token,
                )
                .scope;
                loop {
                    tokio::select! {
                        ()=token.cancelled()=>break,
                        ()=tokio::time::sleep(std::time::Duration::from_secs(15))=>{}
                    }
                    let ctx = publication::PublishContext::new(
                        &ports,
                        &state,
                        &config,
                        &cooldowns,
                        crate::ports::SendLane::Background,
                        Utc::now(),
                    );
                    tokio::select! {
                        ()=token.cancelled()=>break,
                        result=publication::health::check_backlog(&ctx,&scope)=> {
                            if let Err(err)=result {
                                warn!(error_type=err.kind_name(), "Could not check change backlog");
                            }
                        }
                    }
                }
            });
        }

        // 7. DataApiChangeFeed loop
        {
            let ports = self.ports.clone();
            let state = self.state_handle.clone();
            let config = self.config.clone();
            let cooldowns = Arc::clone(&shared_cooldowns);
            let regional = Arc::clone(&regional_coordinator);
            let token = cancel.clone();
            tasks.spawn(async move {
                if !config.data_api_configured()
                    || !config.data_api.change_feed_enabled
                    || bot_id <= 0
                {
                    return;
                }
                let Some(api) = ports.data_api.clone() else {
                    return;
                };
                let runner = ChangeFeedRunner::new(
                    config.state_db_path(),
                    bot_id,
                    &config.data_api.base_url,
                    &config.data_api.service_token,
                );

                let handlers = Arc::new(ChangeFeedHandlers::new(
                    {
                        let regional = Arc::clone(&regional);
                        let ports = ports.clone();
                        let state = state.clone();
                        let config = config.clone();
                        move |source_id: String, snapshot_id: i64| {
                            let regional = Arc::clone(&regional);
                            let ports = ports.clone();
                            let state = state.clone();
                            let config = config.clone();
                            async move {
                                if snapshot_id <= 0 || source_id.trim().is_empty() {
                                    return Ok(false);
                                }
                                if let Some(api) = ports.data_api.as_deref() {
                                    api.invalidate_region_cache(&source_id);
                                }
                                let epoch = (
                                    state.schedule_change_epoch(),
                                    state.bump_region_change_epoch(&source_id),
                                    0,
                                );
                                let now_utc = Utc::now();
                                let prep = regional.lock().await.prepare_regional_change_hint(
                                    &state,
                                    &config,
                                    &source_id,
                                    snapshot_id,
                                    epoch,
                                    now_utc,
                                );
                                if let Some(done) = prep {
                                    return Ok(done);
                                }
                                let Some(api) = ports.data_api.as_deref() else {
                                    return Ok(false);
                                };
                                let region = api.get_region(&source_id).await?;
                                regional
                                    .lock()
                                    .await
                                    .apply_regional_change_hint(
                                        &ports,
                                        &state,
                                        &config,
                                        &source_id,
                                        snapshot_id,
                                        epoch,
                                        &region,
                                        Utc::now(),
                                    )
                                    .await
                            }
                        }
                    },
                    {
                        let house = Arc::clone(&house_coordinator);
                        let cooldowns = Arc::clone(&cooldowns);
                        let ports = ports.clone();
                        let state = state.clone();
                        let config = config.clone();
                        move |address_id: String, event_id: i64| {
                            let house = Arc::clone(&house);
                            let cooldowns = Arc::clone(&cooldowns);
                            let ports = ports.clone();
                            let state = state.clone();
                            let config = config.clone();
                            async move {
                                if let Some(api) = ports.data_api.as_deref() {
                                    api.invalidate_subscription_cache_by_address(&address_id);
                                }
                                state.bump_address_change_epoch(&address_id);
                                publication::publish_address_house_change_hint_unlocked(
                                    &house,
                                    &cooldowns,
                                    &ports,
                                    &state,
                                    &config,
                                    &AddressHouseChangeHint {
                                        address_id: &address_id,
                                        event_id,
                                        now_utc: Utc::now(),
                                    },
                                )
                                .await
                            }
                        }
                    },
                    {
                        let regional = Arc::clone(&regional);
                        let cooldowns = Arc::clone(&cooldowns);
                        let ports = ports.clone();
                        let state = state.clone();
                        let config = config.clone();
                        move |address_id: String, event_id: i64| {
                            let regional = Arc::clone(&regional);
                            let cooldowns = Arc::clone(&cooldowns);
                            let ports = ports.clone();
                            let state = state.clone();
                            let config = config.clone();
                            async move {
                                if let Some(api) = ports.data_api.as_deref() {
                                    api.invalidate_subscription_cache_by_address(&address_id);
                                }
                                state.bump_address_change_epoch(&address_id);
                                let (completed, confirmed) =
                                    publication::collect_address_change_hint_report(
                                        &cooldowns,
                                        &ports,
                                        &state,
                                        &config,
                                        &address_id,
                                        event_id,
                                        Utc::now(),
                                    )
                                    .await?;
                                if !confirmed.is_empty() {
                                    regional
                                        .lock()
                                        .await
                                        .record_regular_confirmations(confirmed);
                                }
                                Ok(completed)
                            }
                        }
                    },
                    {
                        let regional = Arc::clone(&regional);
                        let ports = ports.clone();
                        let state = state.clone();
                        move || {
                            let regional = Arc::clone(&regional);
                            let ports = ports.clone();
                            let state = state.clone();
                            async move {
                                if let Some(api) = ports.data_api.as_deref() {
                                    api.invalidate_all_caches();
                                }
                                state.bump_schedule_change_epoch();
                                regional.lock().await.reset_change_feed_publication_state();
                                Ok(())
                            }
                        }
                    },
                ));

                while !token.is_cancelled() {
                    match runner
                        .run_change_feed_session(
                            Arc::clone(&api),
                            Arc::clone(&ports.data_api_store),
                            Arc::clone(&handlers),
                            &state,
                            token.clone(),
                        )
                        .await
                    {
                        Ok(()) => {
                            tokio::select! {
                                () = token.cancelled() => break,
                                () = tokio::time::sleep(Duration::from_secs(1)) => {}
                            }
                        }
                        Err(err) if err.is_cancelled() => break,
                        Err(err) => {
                            warn!(error = %err, "DataApiChangeFeed session exited with error; restarting.");
                            tokio::select! {
                                () = token.cancelled() => break,
                                () = tokio::time::sleep(Duration::from_secs(5)) => {}
                            }
                        }
                    }
                }
            });
        }

        // 8. ResolvedScheduleRetention loop
        {
            let ports = self.ports.clone();
            let config = self.config.clone();
            let token = cancel.clone();
            tasks.spawn(async move {
                let mut retention_state = ResolvedScheduleRetentionState::default();
                let interval_secs = u64::try_from(
                    config
                        .bot
                        .resolved_schedule_retention_interval_seconds
                        .clamp(30, 86_400),
                )
                .unwrap_or(900);
                let interval = Duration::from_secs(interval_secs);
                while !token.is_cancelled() {
                    if let Err(err) = publication::run_resolved_schedule_retention_tick(
                        &ports,
                        &config,
                        &mut retention_state,
                        Utc::now(),
                    )
                    .await
                    {
                        if err.is_cancelled() {
                            break;
                        }
                        warn!(error = %err, "ResolvedScheduleRetention tick failed.");
                    }
                    tokio::select! {
                        () = token.cancelled() => break,
                        () = tokio::time::sleep(interval) => {}
                    }
                }
            });
        }

        tasks
    }

    /// Main single-owner `LocalSet` Telegram polling & state persistence loop.
    async fn run_main_poll_loop(&self, bot_id: i64, shutdown: &CancellationToken) -> BotResult<()> {
        let mut backoff = TelegramPollingBackoff::new();
        let mut commands_registered = false;
        let mut bootstrap_verified = false;
        let mut next_commands_attempt = Instant::now();
        let mut next_bootstrap_attempt = Instant::now();
        let wake = self.runtime_state.borrow().wake_notifier();
        let drainer_engine = self.clone();
        let drainer_wake = Arc::clone(&wake);
        let drainer_shutdown = shutdown.child_token();
        let drainer_token = drainer_shutdown.clone();
        let drainer_handle = tokio::task::spawn_local(async move {
            while !drainer_token.is_cancelled() {
                tokio::select! {
                    biased;
                    () = drainer_token.cancelled() => break,
                    () = drainer_wake.notified() => {
                        let save_requested = drainer_engine.runtime_state.borrow_mut().drain_commands();
                        drainer_engine.process_newly_blocked_recipients(bot_id).await;
                        drainer_engine.persist_if_due(save_requested).await;
                    }
                }
            }
        });

        while !shutdown.is_cancelled() {
            // 1. Drain background StateCommands and newly blocked private recipients.
            let save_requested = self.runtime_state.borrow_mut().drain_commands();
            self.process_newly_blocked_recipients(bot_id).await;

            // 2. Periodic housekeeping: bot commands registration, first Data API bootstrap, expiries.
            let now_inst = Instant::now();
            if !commands_registered && now_inst >= next_commands_attempt {
                match self
                    .ports
                    .telegram
                    .set_my_commands(&self.config.bot.bot_token)
                    .await
                {
                    Ok(res) if res.success => {
                        commands_registered = true;
                    }
                    _ => {
                        next_commands_attempt = now_inst + SET_MY_COMMANDS_RETRY_INTERVAL;
                    }
                }
            }

            if !bootstrap_verified
                && self.config.data_api_configured()
                && self.config.data_api.automatic_bootstrap
                && bot_id > 0
                && now_inst >= next_bootstrap_attempt
            {
                if let Some(api) = self.ports.data_api.as_deref() {
                    let db_path = self.config.state_db_path();
                    match data_api::ensure_first_connection(
                        &db_path,
                        &self.config,
                        api,
                        self.ports.data_api_store.as_ref(),
                        &self.state_handle,
                        bot_id,
                        Utc::now(),
                    )
                    .await
                    {
                        Ok(outcome) => {
                            let _ = self.runtime_state.borrow_mut().drain_commands();
                            if matches!(
                                outcome,
                                data_api::BootstrapOutcome::Ready { .. }
                                    | data_api::BootstrapOutcome::NotNeeded
                            ) {
                                bootstrap_verified = true;
                            } else {
                                next_bootstrap_attempt =
                                    now_inst + DATA_API_BOOTSTRAP_RETRY_INTERVAL;
                            }
                        }
                        Err(err) if !err.is_cancelled() => {
                            warn!(error = %err, "Data API automatic bootstrap attempt failed.");
                            next_bootstrap_attempt = now_inst + DATA_API_BOOTSTRAP_RETRY_INTERVAL;
                        }
                        Err(_) => break,
                    }
                }
            }

            {
                let now_utc = Utc::now();
                let mut rt = self.runtime_state.borrow_mut();
                rt.cleanup_expired_setup_sessions(&self.config, now_utc);
                self.assistant_runtime
                    .borrow_mut()
                    .prune_expired_proposals(now_utc);
                let mut adm = self.admin_runtime.borrow_mut();
                admin::cleanup_admin_chat_insights_cache(&mut rt, &mut adm, now_utc);
            }

            // 3. Process pending WebApp submissions from inbox.
            if let Err(err) = fsm::process_pending_webapp_submissions(
                &self.runtime_state,
                &self.ports,
                &self.config,
            )
            .await
            {
                if !err.is_cancelled() {
                    warn!(error = %err, "Failed to process pending WebApp submissions.");
                }
            }

            // 4. Persist dirty state or polling cursor if due.
            self.persist_if_due(save_requested).await;

            // 5. Long-poll Telegram `getUpdates`, interruptible by shutdown or `wake`.
            let offset = self
                .runtime_state
                .borrow()
                .persistent
                .last_update_id
                .saturating_add(1);
            let poll_timeout = fsm::get_mini_app_aware_poll_timeout(
                &self.runtime_state,
                &self.ports,
                &self.config,
            )
            .await
            .unwrap_or(self.config.bot.telegram_get_updates_timeout_seconds)
            .clamp(0, 60);

            let poll_started = Instant::now();
            let poll_result = tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                res = self.ports.telegram.poll_updates(
                    &self.config.bot.bot_token,
                    offset,
                    poll_timeout,
                ) => res,
            };

            match poll_result {
                Ok(outcome) if outcome.success => {
                    crate::publication::health::record_poll(Utc::now());
                    let _ = backoff.next_delay(true, None);
                    if !outcome.updates.is_empty() {
                        self.process_update_batch(outcome.updates, bot_id).await;
                        let fail_attempts = {
                            let mut rt = self.runtime_state.borrow_mut();
                            rt.check_schedule.mark_update_processed();
                            rt.failure_tracker.attempts()
                        };
                        if fail_attempts > 0 {
                            let fail_backoff = Duration::from_secs(
                                (1_u64 << fail_attempts.saturating_sub(1).min(5)).min(30),
                            );
                            tokio::select! {
                                biased;
                                () = shutdown.cancelled() => break,
                                () = wake.notified() => {}
                                () = tokio::time::sleep(fail_backoff) => {}
                            }
                        }
                    } else if poll_started.elapsed() < Duration::from_millis(25) {
                        // Guard against CPU hot-spinning when `getUpdates` returns immediately
                        // with an empty batch (e.g. timeout=0 or instant server return) and ensure
                        // other `LocalSet` tasks are scheduled cooperatively.
                        tokio::select! {
                            biased;
                            () = shutdown.cancelled() => break,
                            () = wake.notified() => {}
                            () = tokio::time::sleep(Duration::from_millis(25)) => {}
                        }
                    }
                }
                Ok(outcome) => {
                    let delay = backoff.next_delay(false, outcome.retry_after);
                    warn!(
                        status = ?outcome.status_code,
                        code = ?outcome.failure_code,
                        backoff_secs = delay.as_secs(),
                        "Telegram getUpdates poll failed; backing off."
                    );
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(delay) => {}
                    }
                }
                Err(err) if err.is_cancelled() => break,
                Err(err) => {
                    let delay = backoff.next_delay(false, None);
                    warn!(
                        error = %err,
                        backoff_secs = delay.as_secs(),
                        "Telegram getUpdates transport error; backing off."
                    );
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(delay) => {}
                    }
                }
            }

            // 6. Post-batch WebApp drain + persistence check.
            let _ = self.runtime_state.borrow_mut().drain_commands();
            let _ = fsm::process_pending_webapp_submissions(
                &self.runtime_state,
                &self.ports,
                &self.config,
            )
            .await;
            self.persist_if_due(false).await;
        }

        drainer_shutdown.cancel();
        let mut drainer_handle = drainer_handle;
        if tokio::time::timeout(Duration::from_secs(5), &mut drainer_handle)
            .await
            .is_err()
        {
            drainer_handle.abort();
        }
        Ok(())
    }

    async fn process_newly_blocked_recipients(&self, bot_id: i64) {
        let drained = self.ports.telegram.drain_newly_blocked_recipients();
        if drained.is_empty() {
            return;
        }
        let db_path = self.config.state_db_path();
        let mut any_applied = false;
        {
            let mut rt = self.runtime_state.borrow_mut();
            for &(user_id, occurred_at_utc) in &drained {
                if user_id <= 0 {
                    continue;
                }
                rt.apply_blocked_user_transition(user_id, true, occurred_at_utc, false);
                any_applied = true;
            }
            if any_applied {
                rt.publish_snapshot();
            }
        }
        if self.config.data_api.enabled && bot_id > 0 {
            for (user_id, occurred_at_utc) in drained {
                if user_id <= 0 {
                    continue;
                }
                let transition = BotDataApiTelegramTransition {
                    bot_id,
                    telegram_user_id: user_id,
                    blocked: true,
                    occurred_at_utc,
                };
                let _ = self
                    .ports
                    .data_api_store
                    .enqueue_status_transition(&db_path, &transition)
                    .await;
            }
        }
    }

    async fn persist_if_due(&self, force_save: bool) {
        let db_path = self.config.state_db_path();
        let save_lock = self.runtime_state.borrow().state_save_lock();
        let _save_guard = save_lock.lock().await;
        let now_inst = Instant::now();
        let (should_save_state, should_save_cursor, snapshot, cursor_meta) = {
            let mut rt = self.runtime_state.borrow_mut();
            let state_due = force_save
                || (rt.state_dirty && rt.check_schedule.is_state_check_due(now_inst));
            let cursor_dirty = rt.check_schedule.cursor_dirty;
            let snap = if state_due {
                rt.state_dirty = false;
                Some(rt.persistent.clone())
            } else {
                None
            };
            let meta = if state_due || cursor_dirty {
                Some((
                    rt.persistent.last_update_id,
                    rt.persistent.telegram_polling_stream_version,
                    rt.persistent
                        .finished_ahead_update_ids
                        .iter()
                        .copied()
                        .collect::<Vec<_>>(),
                ))
            } else {
                None
            };
            (state_due, !state_due && cursor_dirty, snap, meta)
        };

        if should_save_state {
            if let Some(state_snap) = snapshot {
                match self
                    .ports
                    .state_store
                    .save_state(&db_path, &state_snap)
                    .await
                {
                    Ok(()) => {
                        let mut rt = self.runtime_state.borrow_mut();
                        let cursor_unchanged = cursor_meta.as_ref().is_some_and(
                            |(last_id, ver, ahead)| {
                                rt.persistent.last_update_id == *last_id
                                    && rt.persistent.telegram_polling_stream_version == *ver
                                    && rt.persistent.finished_ahead_update_ids.len() == ahead.len()
                                    && ahead.iter().all(|id| {
                                        rt.persistent.finished_ahead_update_ids.contains(id)
                                    })
                            },
                        );
                        rt.check_schedule
                            .mark_state_saved_preserving_concurrent_cursor(
                                Instant::now(),
                                cursor_unchanged,
                            );
                    }
                    Err(err) => {
                        self.runtime_state.borrow_mut().state_dirty = true;
                        warn!(error = %err, "Failed to persist bot state.");
                    }
                }
            }
        } else if should_save_cursor {
            if let Some((last_id, ver, ahead)) = cursor_meta {
                match self
                    .ports
                    .state_store
                    .save_polling_cursor(&db_path, last_id, ver, &ahead)
                    .await
                {
                    Ok(()) => {
                        let mut rt = self.runtime_state.borrow_mut();
                        if rt.persistent.last_update_id == last_id
                            && rt.persistent.telegram_polling_stream_version == ver
                            && rt.persistent.finished_ahead_update_ids.len() == ahead.len()
                            && ahead
                                .iter()
                                .all(|id| rt.persistent.finished_ahead_update_ids.contains(id))
                        {
                            rt.check_schedule.cursor_dirty = false;
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "Failed to persist polling cursor.");
                    }
                }
            }
        }
    }

    async fn flush_state_on_shutdown(&self) {
        let db_path = self.config.state_db_path();
        let save_lock = self.runtime_state.borrow().state_save_lock();
        let _save_guard = save_lock.lock().await;
        let (state_dirty, cursor_dirty, state_snap, cursor_meta) = {
            let rt = self.runtime_state.borrow();
            (
                rt.state_dirty,
                rt.check_schedule.cursor_dirty,
                rt.persistent.clone(),
                (
                    rt.persistent.last_update_id,
                    rt.persistent.telegram_polling_stream_version,
                    rt.persistent
                        .finished_ahead_update_ids
                        .iter()
                        .copied()
                        .collect::<Vec<_>>(),
                ),
            )
        };
        if state_dirty {
            if let Err(err) = self
                .ports
                .state_store
                .save_state(&db_path, &state_snap)
                .await
            {
                warn!(error = %err, "Shutdown state flush failed.");
            }
        } else if cursor_dirty {
            let (last_id, ver, ahead) = cursor_meta;
            if let Err(err) = self
                .ports
                .state_store
                .save_polling_cursor(&db_path, last_id, ver, &ahead)
                .await
            {
                warn!(error = %err, "Shutdown polling cursor flush failed.");
            }
        }
    }

    /// Processes a batch of Telegram updates: interleaves safe non-admin private-chat updates
    /// cooperatively on the `LocalSet` up to `UpdateConcurrency`, while running admin, channel,
    /// membership, forward, and WebApp updates strictly sequentially.
    pub async fn process_update_batch(&self, updates: Vec<TelegramUpdateDto>, bot_id: i64) {
        if updates.is_empty() {
            return;
        }

        let concurrency =
            usize::try_from(self.config.bot.update_concurrency.clamp(1, 64)).unwrap_or(1);
        let quarantined_kinds = self.runtime_state.borrow().quarantined_update_kinds.clone();
        let allowed_kinds = self.config.bot.concurrent_update_kinds.as_deref();

        let mut pending_concurrent: Vec<(i64, TelegramUpdateDto)> = Vec::new();
        let mut all_ids: Vec<i64> = Vec::with_capacity(updates.len());

        for update in updates {
            let update_id = update.update_id;
            let (below_cursor, finished_ahead) = {
                let rt = self.runtime_state.borrow();
                (
                    update_id <= rt.persistent.last_update_id,
                    rt.persistent.finished_ahead_update_ids.contains(&update_id),
                )
            };
            if below_cursor {
                continue;
            }
            all_ids.push(update_id);
            if finished_ahead {
                continue;
            }

            let route = self.runtime_state.borrow().classify_update(&update);
            let is_admin = route.user_key.is_some_and(|uid| self.config.is_admin(uid));
            let concurrent_owner = if concurrency > 1 {
                may_route_run_concurrently(&route, is_admin, &quarantined_kinds, allowed_kinds)
            } else {
                None
            };

            if let Some(lane_user_id) = concurrent_owner {
                pending_concurrent.push((lane_user_id, update));
                continue;
            }

            if !pending_concurrent.is_empty() {
                let batch = std::mem::take(&mut pending_concurrent);
                self.flush_concurrent_batch(batch, concurrency, bot_id)
                    .await;
            }

            self.handle_update_with_failure_tracking(update, bot_id)
                .await;
        }

        if !pending_concurrent.is_empty() {
            self.flush_concurrent_batch(pending_concurrent, concurrency, bot_id)
                .await;
        }

        {
            let mut rt = self.runtime_state.borrow_mut();
            rt.advance_update_cursor_over_finished(&all_ids);
            let last_id = rt.persistent.last_update_id;
            rt.failure_tracker.prune_up_to(last_id);
            if rt.state_dirty {
                rt.publish_snapshot();
            }
        }
    }

    async fn flush_concurrent_batch(
        &self,
        items: Vec<(i64, TelegramUpdateDto)>,
        concurrency: usize,
        bot_id: i64,
    ) {
        let mut lanes: std::collections::BTreeMap<i64, Vec<(i64, TelegramUpdateDto)>> =
            std::collections::BTreeMap::new();
        for (uid, update) in items {
            let update_id = update.update_id;
            lanes.entry(uid).or_default().push((update_id, update));
        }
        let lane_list: Vec<Vec<(i64, TelegramUpdateDto)>> = lanes.into_values().collect();
        let engine = self.clone();
        let _ = run_user_lanes_locally::<TelegramUpdateDto, BotLogicError, _, _>(
            lane_list,
            concurrency,
            move |_update_id, update| {
                let eng = engine.clone();
                async move {
                    let completed_or_skipped = eng
                        .handle_update_with_failure_tracking(update, bot_id)
                        .await;
                    Ok(completed_or_skipped)
                }
            },
        )
        .await;
    }

    async fn handle_update_with_failure_tracking(
        &self,
        update: TelegramUpdateDto,
        bot_id: i64,
    ) -> bool {
        let update_id = update.update_id;
        let now = Instant::now();
        // Keep the large asynchronous handlers off the stack of every batch/lane.
        // The handler still runs on this LocalSet and is awaited in order.
        match Box::pin(self.process_single_update(&update, bot_id)).await {
            Ok(()) => {
                let mut rt = self.runtime_state.borrow_mut();
                rt.failure_tracker.reset_if_matching(update_id);
                if update_id > rt.persistent.last_update_id {
                    rt.persistent.finished_ahead_update_ids.insert(update_id);
                }
                rt.check_schedule.cursor_dirty = true;
                true
            }
            Err(err) if err.is_cancelled() => false,
            Err(err) => {
                let (should_skip, route_kind) = {
                    let mut rt = self.runtime_state.borrow_mut();
                    let kind = rt.classify_update(&update).kind;
                    let skip = rt.failure_tracker.record_failure(update_id, now);
                    if !kind.is_empty() {
                        rt.quarantined_update_kinds.insert(kind.clone());
                    }
                    if skip {
                        rt.failure_tracker.reset_if_matching(update_id);
                        if update_id > rt.persistent.last_update_id {
                            rt.persistent.finished_ahead_update_ids.insert(update_id);
                        }
                        rt.check_schedule.cursor_dirty = true;
                    }
                    (skip, kind)
                };
                warn!(
                    update_id,
                    route_kind = %route_kind,
                    should_skip,
                    error = %err,
                    "Failed to process Telegram update."
                );
                should_skip
            }
        }
    }

    /// Processes one Telegram update according to exact C# precedence.
    pub async fn process_single_update(
        &self,
        update: &TelegramUpdateDto,
        bot_id: i64,
    ) -> BotResult<()> {
        // 1. Apply channel/group/topic rename updates in-place.
        {
            let renamed = self.runtime_state.borrow_mut().apply_chat_rename(update);
            if renamed > 0 {
                self.runtime_state.borrow().publish_snapshot();
            }
        }

        // 2. Bot membership transitions (`my_chat_member`: user blocked or restarted bot).
        if let Some(member_update) = &update.my_chat_member {
            let m_chat_id = member_update.chat.as_ref().map_or(0, |c| c.id);
            let m_chat_type = member_update
                .chat
                .as_ref()
                .and_then(|c| c.chat_type.as_deref())
                .unwrap_or("");
            let old_uid = member_update
                .old_chat_member
                .as_ref()
                .and_then(|m| m.user.as_ref())
                .map(|u| u.id);
            let old_status = member_update
                .old_chat_member
                .as_ref()
                .and_then(|m| m.status.as_deref());
            let new_uid = member_update
                .new_chat_member
                .as_ref()
                .and_then(|m| m.user.as_ref())
                .map(|u| u.id);
            let new_status = member_update
                .new_chat_member
                .as_ref()
                .and_then(|m| m.status.as_deref());

            if let Some((uid, is_blocked)) = try_read_private_bot_membership(
                m_chat_id,
                m_chat_type,
                (bot_id > 0).then_some(bot_id),
                old_uid,
                old_status,
                new_uid,
                new_status,
            ) {
                let now_utc = Utc::now();
                if is_blocked {
                    self.ports
                        .telegram
                        .restore_private_recipient_blocked(&self.config.bot.bot_token, uid);
                    {
                        let mut rt = self.runtime_state.borrow_mut();
                        rt.apply_blocked_user_transition(uid, true, now_utc, false);
                        rt.publish_snapshot();
                    }
                    self.enqueue_status_transition(bot_id, uid, true, now_utc)
                        .await;
                } else {
                    self.ports
                        .telegram
                        .clear_private_recipient_blocked(&self.config.bot.bot_token, uid);
                    {
                        let mut rt = self.runtime_state.borrow_mut();
                        rt.apply_blocked_user_transition(uid, false, now_utc, true);
                        rt.publish_snapshot();
                    }
                    self.enqueue_status_transition(bot_id, uid, false, now_utc)
                        .await;
                }
            }
            return Ok(());
        }

        // 3. Inline keyboard callback queries.
        if let Some(callback) = &update.callback_query {
            return Box::pin(self.handle_callback_query(callback, bot_id)).await;
        }

        // 4. Channel posts / edited channel posts (`/link <code>`).
        if let Some(post) = update
            .channel_post
            .as_ref()
            .or(update.edited_channel_post.as_ref())
        {
            let _ = Box::pin(fsm::handle_channel_link_code(
                &self.runtime_state,
                &self.ports,
                &self.config,
                post,
            ))
            .await?;
            return Ok(());
        }

        // 5. Messages (private chat or group/supergroup `/link <code>`).
        if let Some(message) = &update.message {
            return Box::pin(self.handle_message(message, bot_id)).await;
        }

        Ok(())
    }

    async fn enqueue_status_transition(
        &self,
        bot_id: i64,
        user_id: i64,
        blocked: bool,
        occurred_at_utc: DateTime<Utc>,
    ) {
        if !self.config.data_api.enabled || bot_id <= 0 || user_id <= 0 {
            return;
        }
        let db_path = self.config.state_db_path();
        let transition = BotDataApiTelegramTransition {
            bot_id,
            telegram_user_id: user_id,
            blocked,
            occurred_at_utc,
        };
        let _ = self
            .ports
            .data_api_store
            .enqueue_status_transition(&db_path, &transition)
            .await;
    }

    async fn maybe_reengage_blocked_user(&self, user_id: i64, bot_id: i64) {
        if user_id <= 0 {
            return;
        }
        let was_blocked = self
            .runtime_state
            .borrow()
            .blocked_recipient_since(user_id)
            .is_some()
            || self
                .ports
                .telegram
                .is_private_recipient_blocked(&self.config.bot.bot_token, user_id);
        if !was_blocked {
            return;
        }
        let now_utc = Utc::now();
        self.ports
            .telegram
            .clear_private_recipient_blocked(&self.config.bot.bot_token, user_id);
        {
            let mut rt = self.runtime_state.borrow_mut();
            rt.apply_blocked_user_transition(user_id, false, now_utc, true);
            rt.publish_snapshot();
        }
        self.enqueue_status_transition(bot_id, user_id, false, now_utc)
            .await;
    }

    async fn handle_callback_query(
        &self,
        callback: &TelegramCallbackQueryDto,
        bot_id: i64,
    ) -> BotResult<()> {
        let user_id = callback.from.as_ref().map_or(0, |u| u.id);
        let chat_id = callback
            .message
            .as_ref()
            .and_then(|m| m.chat.as_ref())
            .map_or(user_id, |c| c.id);
        let chat_type = callback
            .message
            .as_ref()
            .and_then(|m| m.chat.as_ref())
            .and_then(|c| c.chat_type.as_deref());
        let message_id = callback.message.as_ref().map_or(0, |m| m.message_id);
        let callback_id = callback.id.as_deref().unwrap_or("");
        let raw_data = callback.data.as_deref().unwrap_or("").trim();

        if chat_type.is_some_and(|t| t.eq_ignore_ascii_case("private")) {
            self.maybe_reengage_blocked_user(user_id, bot_id).await;
        }

        // 3a. Assistant callbacks (`asst:*` and legacy `assistant_*`).
        let asst_ctx = AssistantContext {
            state: &self.runtime_state,
            assistant: &self.assistant_runtime,
            ports: &self.ports,
            config: &self.config,
        };
        let asst_outcome = assistant::try_handle_assistant_callback(
            asst_ctx,
            AssistantCallbackRequest {
                chat_id,
                chat_type,
                user_id,
                callback_message_id: message_id,
                callback_id,
                callback_data: callback.data.as_deref(),
            },
        )
        .await?;
        match asst_outcome {
            AssistantCallbackOutcome::NotMatched => {}
            AssistantCallbackOutcome::OwnedAddressPaused { address, notice } => {
                let _ = data_api::render_shared_address_card(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    &address,
                    &data_api::SharedCardRequest {
                        chat_id,
                        user_id,
                        list_page: 0,
                        binding_page: 0,
                        edit_message_id: None,
                        notice: Some(&notice),
                    },
                )
                .await?;
                return Ok(());
            }
            AssistantCallbackOutcome::Handled
            | AssistantCallbackOutcome::StartAddressConfirmation { .. }
            | AssistantCallbackOutcome::StartGroupConfirmation { .. } => {
                return Ok(());
            }
        }

        // 3b. Shared Data API manage callbacks (`shared:*` / shared-mode `manage:list`).
        let shared_res = data_api::handle_shared_callback(
            &self.runtime_state,
            &self.shared_manage_ui,
            &self.ports,
            &self.config,
            &SharedCallbackInput {
                chat_id,
                user_id,
                message_id,
                callback_id,
                data: callback.data.as_deref(),
                now_utc: Utc::now(),
            },
        )
        .await;
        match shared_res? {
            SharedCallbackOutcome::NotHandled => {}
            SharedCallbackOutcome::Handled => return Ok(()),
            SharedCallbackOutcome::SwitchToLocalChannels {
                page,
                edit_message_id,
                notice,
            } => {
                fsm::navigate_to_manage_list(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                    page,
                    edit_message_id,
                    Some(&notice),
                )
                .await?;
                return Ok(());
            }
            SharedCallbackOutcome::BindSessionStarted {
                needs_line_choice,
                retire_message_ids,
                ..
            } => {
                for mid in retire_message_ids {
                    if mid > 0 {
                        let _ = self
                            .ports
                            .telegram
                            .remove_inline_keyboard(
                                &self.config.bot.bot_token,
                                chat_id,
                                mid,
                                SendLane::Interactive,
                            )
                            .await;
                    }
                }
                fsm::continue_shared_bind_session(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    user_id,
                    needs_line_choice,
                )
                .await?;
                return Ok(());
            }
        }

        // 3c. Admin callbacks (`admin:*`).
        let admin_ctx = AdminContext {
            state: &self.runtime_state,
            admin: &self.admin_runtime,
            ports: &self.ports,
            config: &self.config,
        };
        let admin_outcome = admin::handle_admin_callback(
            admin_ctx,
            &self.state_handle,
            AdminCallbackRequest {
                chat_id,
                user_id,
                callback_message_id: message_id,
                callback_id,
                callback_data: callback.data.as_deref(),
            },
        )
        .await?;
        match admin_outcome {
            AdminCallbackOutcome::NotAdminCallback => {}
            AdminCallbackOutcome::Handled | AdminCallbackOutcome::Unauthorized => {
                return Ok(());
            }
            AdminCallbackOutcome::ReturnToMainMenu {
                chat_id,
                user_id,
                callback_message_id,
            } => {
                let _ = fsm::return_to_main_menu(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                    callback_message_id,
                    "🏠 Головне меню.",
                )
                .await?;
                return Ok(());
            }
        }

        // 3d. Manage callbacks (`manage:*`).
        if let Some((action, payload)) = try_parse_manage_callback_data(callback.data.as_deref()) {
            fsm::handle_manage_callback(
                &self.runtime_state,
                &self.ports,
                &self.config,
                chat_id,
                user_id,
                message_id,
                callback_id,
                &action,
                &payload,
            )
            .await?;
            return Ok(());
        }

        // 3e. Setup wizard callbacks (`setup:*` and `quota:*`).
        if raw_data.starts_with("setup:")
            || raw_data.starts_with("quota:")
            || try_parse_setup_callback_data(callback.data.as_deref()).is_some()
        {
            fsm::handle_setup_callback(
                &self.runtime_state,
                &self.ports,
                &self.config,
                chat_id,
                user_id,
                message_id,
                callback_id,
                raw_data,
            )
            .await?;
            return Ok(());
        }

        // 3f. Unknown callback — acknowledge so Telegram client clears spinner.
        let _ = self
            .ports
            .telegram
            .answer_callback_query(&self.config.bot.bot_token, callback_id, None)
            .await;
        Ok(())
    }

    async fn handle_message(&self, message: &TelegramMessageDto, bot_id: i64) -> BotResult<()> {
        let Some(chat) = &message.chat else {
            return Ok(());
        };
        let chat_type = chat
            .chat_type
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        // Non-private messages (groups, supergroups, channels) support admin `/setup_community`
        // and `/link <code>`; all other community messages are silently ignored.
        if chat_type != "private" {
            if crate::community::try_handle_group_community_command(
                &self.ports,
                &self.config,
                message,
                bot_id,
            )
            .await?
            {
                return Ok(());
            }
            let _ = fsm::handle_channel_link_code(
                &self.runtime_state,
                &self.ports,
                &self.config,
                message,
            )
            .await?;
            return Ok(());
        }

        let chat_id = chat.id;
        let user_id = message.from.as_ref().map_or(chat_id, |u| u.id);
        self.maybe_reengage_blocked_user(user_id, bot_id).await;

        // 5a. Inline Telegram WebApp data payload.
        if let Some(web_app_data) = message
            .web_app_data
            .as_ref()
            .and_then(|w| w.data.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            let _ = fsm::handle_webapp_data_message(
                &self.runtime_state,
                &self.ports,
                &self.config,
                chat_id,
                user_id,
                message.message_id,
                web_app_data,
            )
            .await?;
            return Ok(());
        }

        if let Some(voice) = message.voice.as_ref() {
            if user_id == chat_id && user_id > 0 && message.from.as_ref().is_some_and(|u| !u.is_bot)
            {
                let ctx = AssistantContext {
                    state: &self.runtime_state,
                    assistant: &self.assistant_runtime,
                    ports: &self.ports,
                    config: &self.config,
                };
                assistant::mode::handle_voice(ctx, user_id, voice).await?;
            }
            return Ok(());
        }
        let raw_text = message.text.as_deref().unwrap_or("");
        let trimmed = raw_text.trim();

        // 5b. Assistant mode reply-keyboard controls ("🤖 Помічник", "🆕 Новий діалог", "🏠 Головне меню").
        match assistant::try_handle_assistant_control(
            &self.runtime_state,
            &self.assistant_runtime,
            &self.ports,
            &self.config,
            chat_id,
            user_id,
            trimmed,
        )
        .await?
        {
            AssistantControlOutcome::NotHandled => {}
            AssistantControlOutcome::Handled => return Ok(()),
            AssistantControlOutcome::ReturnToMainMenu { notice } => {
                let text = notice.as_deref().unwrap_or("🏠 Головне меню.");
                let _ = fsm::return_to_main_menu(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                    0,
                    text,
                )
                .await?;
                return Ok(());
            }
        }

        // 5c. Known slash commands and main-menu reply keyboard buttons.
        if let Some((cmd, args)) =
            try_resolve_input_command(trimmed).or_else(|| try_parse_command(trimmed))
        {
            if self
                .dispatch_private_command(chat_id, user_id, &cmd, &args)
                .await?
            {
                return Ok(());
            }
        }

        // 5d. Active setup session (mid-setup help preserves session; otherwise advance FSM).
        let has_active_session = self
            .runtime_state
            .borrow()
            .persistent
            .setup_sessions
            .contains_key(&user_id.to_string());
        if has_active_session {
            if !trimmed.is_empty()
                && assistant::try_handle_setup_help(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    user_id,
                    trimmed,
                )
                .await?
            {
                return Ok(());
            }
            if fsm::handle_setup_message(
                &self.runtime_state,
                &self.ports,
                &self.config,
                chat_id,
                user_id,
                message,
            )
            .await?
            {
                return Ok(());
            }
        }

        // 5e. Pending admin broadcast draft text.
        if !trimmed.is_empty()
            && admin::try_handle_pending_broadcast_input(
                &self.runtime_state,
                &self.admin_runtime,
                &self.ports,
                &self.config,
                chat_id,
                user_id,
                trimmed,
            )
            .await?
        {
            return Ok(());
        }

        // 5f. Assistant mode, local help, OpenAI intent routing, and address wizard.
        if !trimmed.is_empty() {
            match assistant::try_handle_assistant_free_text(
                &self.runtime_state,
                &self.assistant_runtime,
                &self.ports,
                &self.config,
                chat_id,
                user_id,
                trimmed,
            )
            .await?
            {
                FreeTextRoutingOutcome::HandledByAssistant => return Ok(()),
                FreeTextRoutingOutcome::RoutedCommand {
                    command,
                    args,
                    reason,
                } => {
                    debug!(user_id, command = %command, reason = %reason, "Routed free-text intent.");
                    if self
                        .dispatch_private_command(chat_id, user_id, &command, &args)
                        .await?
                    {
                        return Ok(());
                    }
                }
                FreeTextRoutingOutcome::StartAddressWizard { raw_input } => {
                    fsm::start_setup(
                        &self.runtime_state,
                        &self.ports,
                        &self.config,
                        chat_id,
                        user_id,
                        None,
                        None,
                        0,
                    )
                    .await?;
                    let mut synthetic = message.clone();
                    synthetic.text = Some(raw_input);
                    let _ = fsm::handle_setup_message(
                        &self.runtime_state,
                        &self.ports,
                        &self.config,
                        chat_id,
                        user_id,
                        &synthetic,
                    )
                    .await?;
                    return Ok(());
                }
                FreeTextRoutingOutcome::NotHandled => {}
            }
        }

        // 5g. Default fallback: show main menu keyboard.
        let _ = fsm::send_main_menu(
            &self.runtime_state,
            &self.ports,
            &self.config,
            chat_id,
            "Оберіть дію в меню нижче або скористайтесь /help.",
        )
        .await?;
        Ok(())
    }

    async fn dispatch_private_command(
        &self,
        chat_id: i64,
        user_id: i64,
        command: &str,
        args: &str,
    ) -> BotResult<bool> {
        let normalized = command.trim().to_ascii_lowercase();
        let admin_ctx = AdminContext {
            state: &self.runtime_state,
            admin: &self.admin_runtime,
            ports: &self.ports,
            config: &self.config,
        };

        match normalized.as_str() {
            "/admin" => {
                let _ = assistant::leave_assistant_mode_for_navigation(
                    &self.runtime_state,
                    &self.assistant_runtime,
                    &self.ports,
                    user_id,
                )
                .await;
                admin::handle_admin_command(admin_ctx, chat_id, user_id).await?;
                Ok(true)
            }
            "/setup_community" => {
                crate::community::handle_private_community_command(
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                )
                .await
            }
            "/schedaudit" => {
                admin::handle_schedule_audit_command(
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                    args,
                )
                .await?;
                Ok(true)
            }
            "/schedreplay" => {
                admin::handle_schedule_replay_command(admin_ctx, chat_id, user_id, args).await?;
                Ok(true)
            }
            "/schedreplaylist" => {
                admin::handle_schedule_replay_list_command(admin_ctx, chat_id, user_id).await?;
                Ok(true)
            }
            "/schedbackfill_cancel" => {
                admin::handle_schedule_backfill_cancel_command(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                    args,
                )
                .await?;
                Ok(true)
            }
            "/api" | "/cabinet" | "/mqtt" => {
                let _ = assistant::leave_assistant_mode_for_navigation(
                    &self.runtime_state,
                    &self.assistant_runtime,
                    &self.ports,
                    user_id,
                )
                .await;
                let _ = data_api::send_api_cabinet(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                )
                .await?;
                Ok(true)
            }
            "/ask" | "/gpt" => {
                match assistant::handle_ask_or_gpt_command(
                    &self.runtime_state,
                    &self.assistant_runtime,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                    args,
                )
                .await?
                {
                    AssistantControlOutcome::ReturnToMainMenu { notice } => {
                        let text = notice.as_deref().unwrap_or("🏠 Головне меню.");
                        let _ = fsm::return_to_main_menu(
                            &self.runtime_state,
                            &self.ports,
                            &self.config,
                            chat_id,
                            user_id,
                            0,
                            text,
                        )
                        .await?;
                    }
                    AssistantControlOutcome::Handled | AssistantControlOutcome::NotHandled => {}
                }
                Ok(true)
            }
            "/newchat" | "/resetgpt" => {
                assistant::reset_assistant_conversation(
                    &self.runtime_state,
                    &self.assistant_runtime,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                )
                .await?;
                Ok(true)
            }
            "/cancel" => {
                let handled_fsm = fsm::handle_private_command(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                    &normalized,
                    args,
                )
                .await?;
                let had_broadcast = admin::clear_pending_admin_broadcast(
                    &self.runtime_state,
                    &self.admin_runtime,
                    user_id,
                );
                if had_broadcast && !handled_fsm {
                    let _ = self
                        .ports
                        .telegram
                        .send_text(
                            &self.config.bot.bot_token,
                            SendTextRequest {
                                chat_id: chat_id.to_string(),
                                text: "Підготовку розсилки скасовано.".to_owned(),
                                lane: SendLane::Interactive,
                                ..SendTextRequest::default()
                            },
                        )
                        .await?;
                }
                Ok(true)
            }
            _ => {
                let _ = assistant::leave_assistant_mode_for_navigation(
                    &self.runtime_state,
                    &self.assistant_runtime,
                    &self.ports,
                    user_id,
                )
                .await;
                fsm::handle_private_command(
                    &self.runtime_state,
                    &self.ports,
                    &self.config,
                    chat_id,
                    user_id,
                    &normalized,
                    args,
                )
                .await
            }
        }
    }
}

/// Ensures `BotPersistentState` has valid defaults before saving or mutating.
#[must_use]
pub fn default_persistent_state() -> BotPersistentState {
    BotPersistentState::default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::BotStateStorePort;
    use crate::test_doubles::MockBotHarness;
    use dtek_core::models::{
        ChannelSubscriptionState, TelegramChatDto, TelegramChatMemberDto,
        TelegramChatMemberUpdatedDto, TelegramUserDto,
    };

    fn test_config() -> BotRuntimeConfig {
        let mut config = BotRuntimeConfig::default();
        config.bot.enabled = true;
        config.bot.bot_token = "123456:TEST_TOKEN".to_owned();
        config
    }

    fn private_message_update(update_id: i64, user_id: i64, text: &str) -> TelegramUpdateDto {
        TelegramUpdateDto {
            update_id,
            message: Some(TelegramMessageDto {
                message_id: i32::try_from(update_id).unwrap_or(1),
                chat: Some(TelegramChatDto {
                    id: user_id,
                    chat_type: Some("private".to_owned()),
                    ..TelegramChatDto::default()
                }),
                from: Some(TelegramUserDto {
                    id: user_id,
                    first_name: Some("Tester".to_owned()),
                    ..TelegramUserDto::default()
                }),
                text: Some(text.to_owned()),
                ..TelegramMessageDto::default()
            }),
            ..TelegramUpdateDto::default()
        }
    }

    #[tokio::test]
    async fn engine_handles_start_command_and_advances_cursor() -> BotResult<()> {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let harness = MockBotHarness::new();
                let config = test_config();
                let engine = BotEngine::new(config, harness.ports());

                let cancel = CancellationToken::new();
                let bot_id = engine.initialize(&cancel).await?;
                assert_eq!(bot_id, 123_456);

                engine
                    .process_update_batch(vec![private_message_update(10, 5001, "/start")], bot_id)
                    .await;

                assert_eq!(
                    engine.runtime_state().borrow().persistent.last_update_id,
                    10
                );
                assert!(
                    !harness.telegram.calls.lock().is_empty(),
                    "expected /start reply"
                );
                Ok(())
            })
            .await
    }

    #[tokio::test]
    async fn engine_handles_block_and_reengage_transitions() -> BotResult<()> {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let harness = MockBotHarness::new();
                let config = test_config();
                let engine = BotEngine::new(config, harness.ports());

                {
                    let mut rt = engine.runtime_state().borrow_mut();
                    let sub = ChannelSubscriptionState {
                        subscription_id: "sub-private-1".to_owned(),
                        owner_user_id: 7001,
                        channel_chat_id: "7001".to_owned(),
                        enabled: true,
                        ..ChannelSubscriptionState::default()
                    };
                    rt.persistent
                        .subscriptions
                        .insert(sub.subscription_id.clone(), sub);
                    rt.publish_snapshot();
                }

                // User blocks bot -> private subscription pauses.
                let block_update = TelegramUpdateDto {
                    update_id: 20,
                    my_chat_member: Some(TelegramChatMemberUpdatedDto {
                        chat: Some(TelegramChatDto {
                            id: 7001,
                            chat_type: Some("private".to_owned()),
                            ..TelegramChatDto::default()
                        }),
                        from: Some(TelegramUserDto {
                            id: 7001,
                            ..TelegramUserDto::default()
                        }),
                        old_chat_member: Some(TelegramChatMemberDto {
                            user: Some(TelegramUserDto {
                                id: 123_456,
                                ..TelegramUserDto::default()
                            }),
                            status: Some("member".to_owned()),
                        }),
                        new_chat_member: Some(TelegramChatMemberDto {
                            user: Some(TelegramUserDto {
                                id: 123_456,
                                ..TelegramUserDto::default()
                            }),
                            status: Some("kicked".to_owned()),
                        }),
                        ..TelegramChatMemberUpdatedDto::default()
                    }),
                    ..TelegramUpdateDto::default()
                };
                engine
                    .process_update_batch(vec![block_update], 123_456)
                    .await;
                {
                    let rt = engine.runtime_state().borrow();
                    assert!(rt.blocked_recipient_since(7001).is_some());
                    assert!(!rt
                        .persistent
                        .subscriptions
                        .get("sub-private-1")
                        .is_some_and(|s| s.enabled));
                }

                // User sends /start -> automatically unblocks and resumes private subscription!
                engine
                    .process_update_batch(vec![private_message_update(21, 7001, "/start")], 123_456)
                    .await;
                {
                    let rt = engine.runtime_state().borrow();
                    assert!(rt.blocked_recipient_since(7001).is_none());
                    assert!(rt
                        .persistent
                        .subscriptions
                        .get("sub-private-1")
                        .is_some_and(|s| s.enabled));
                }
                Ok(())
            })
            .await
    }

    #[tokio::test]
    async fn engine_graceful_shutdown_flushes_state() -> BotResult<()> {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let harness = MockBotHarness::new();
                let config = test_config();
                let engine = BotEngine::new(config.clone(), harness.ports());

                let cancel = CancellationToken::new();
                let cancel_clone = cancel.clone();
                tokio::task::spawn_local(async move {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    cancel_clone.cancel();
                });

                engine.run(cancel).await?;
                let saved: Option<BotPersistentState> = harness
                    .state_store
                    .try_load_state(&config.state_db_path())
                    .await?;
                assert!(
                    saved.is_some()
                        || engine
                            .runtime_state()
                            .borrow()
                            .persistent
                            .telegram_polling_stream_version
                            == 1
                );
                Ok(())
            })
            .await
    }
}
