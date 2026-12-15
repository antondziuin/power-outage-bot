use chrono::{DateTime, Duration, Utc};
use dtek_core::models::{
    BotDataApiBinding, BotDataApiBindingCutoverState, BotDataApiTelegramTransition,
    BotPersistentState, ChannelSubscriptionState, DayMessageState, PostAppearanceSettings,
    SetupSessionState, SetupStep, SetupWebAppPreferences, SourceSyncAlertState,
    SourceSyncRegionState, SubscriptionChangeHistoryItem, UserPreferencesState,
    WebAppSubmissionReceipt,
};
use parking_lot::Mutex as SyncMutex;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::bot_data_api_state::BotDataApiStateStore;
use crate::dotnet_compat::{
    format_dotnet_offset_o, parse_dotnet_datetime_or, parse_dotnet_datetime_utc, sha256_hex_upper,
};
use crate::error::{StorageError, StorageResult};
use crate::interactive_sync_queue::{
    InteractiveSyncEnqueueResult, InteractiveSyncJob, InteractiveSyncQueueStore,
};
use crate::post_settings::PostAppearanceSettingsDto;
use crate::sqlite::{
    configure_standard_connection, configure_wal_mode, ensure_column_exists, normalize_db_path,
    open_rw_create, run_blocking, table_exists,
};

/// Public half-hour slots for the selected groups only. No tenant identifiers,
/// house details or arbitrary database text leave this read-only projection.
pub async fn line_comparison_slots(
    path: &Path,
    region: &str,
    groups: &[String],
    now: DateTime<Utc>,
    tz: chrono_tz::Tz,
) -> StorageResult<BTreeMap<String, String>> {
    use dtek_core::time::local_day_epoch;
    let date = now.with_timezone(&tz).date_naive();
    let epoch = local_day_epoch(date, tz);
    // A fixed 48-cell scale would misrepresent a daylight-saving transition.
    if date
        .succ_opt()
        .is_none_or(|next| local_day_epoch(next, tz) - epoch != 86_400)
        || groups.is_empty()
        || groups.len() > 32
    {
        return Ok(BTreeMap::new());
    }
    let path = path.to_owned();
    let region = region.to_owned();
    let groups = groups.to_vec();
    run_blocking(move || {
        let conn = crate::sqlite::open_read_only(&path, 100)?;
        let mut query = conn.prepare(
            "SELECT d.published_group_key, d.published_schedule_halves_json, MAX(d.updated_at_utc)
             FROM subscriptions s JOIN subscription_day_messages d
               ON s.subscription_id = d.subscription_id
             WHERE s.region_id = ?1 AND d.day_epoch = ?2 AND d.message_id > 0
               AND s.enabled = 1 AND s.line_selection_needs_confirmation = 0
               AND s.is_all_groups_subscription = 0 AND COALESCE(s.last_sync_error,'') = ''
               AND d.pending_publish_operation_key IS NULL
               AND d.published_group_key = s.group_key
               AND (d.schedule_slots_summary LIKE 'відключення:%'
                    OR d.schedule_slots_summary LIKE 'можливі:%'
                    OR d.schedule_slots_summary = 'відключень за графіком не очікується')
             GROUP BY d.published_group_key, d.published_schedule_halves_json
             HAVING MAX(d.updated_at_utc) IS NOT NULL;",
        )?;
        let mut rows = query.query(params![region, epoch])?;
        let mut result = BTreeMap::new();
        let mut seen = HashSet::new();
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            if !groups.contains(&key) {
                continue;
            }
            let updated = row.get::<_, String>(2)?;
            let Some(at) = parse_dotnet_datetime_utc(&updated) else {
                continue;
            };
            if at > now || at < now - Duration::hours(6) {
                continue;
            }
            // If recent publications disagree, let the owner check the operator.
            if !seen.insert(key.clone()) {
                result.remove(&key);
                continue;
            }
            let encoded: String = row.get(1)?;
            if let Some(slots) = confirmed_half_hours(&encoded, &key) {
                result.insert(key, slots);
            }
        }
        Ok(result)
    })
    .await
}

fn confirmed_half_hours(encoded: &str, key: &str) -> Option<String> {
    let map = serde_json::from_str::<BTreeMap<String, String>>(encoded).ok()?;
    let slots = map.get(key)?;
    (slots.len() == 48 && slots.bytes().all(|b| matches!(b, b'0'..=b'2'))).then(|| slots.clone())
}

const DEFAULT_STATE_KEY: &str = "default";

const LIST_TYPE_CITY_CANDIDATES: i32 = 1;
const LIST_TYPE_STREET_CANDIDATES: i32 = 2;
const LIST_TYPE_HOUSE_CANDIDATES: i32 = 3;
const LIST_TYPE_CITY_CATALOG: i32 = 4;
const LIST_TYPE_STREET_CATALOG: i32 = 5;
const LIST_TYPE_HOUSE_CATALOG: i32 = 6;
const LIST_TYPE_GROUP_CANDIDATES: i32 = 7;

/// Statistics describing what the most recent state save wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BotStateSaveStatistics {
    pub full: bool,
    pub subscriptions: usize,
    pub subscriptions_written: usize,
}

#[derive(Debug, Default, Clone)]
struct SavedState {
    last_update_id: i64,
    finished_ahead_update_ids: String,
    telegram_polling_stream_version: i32,
    subscriptions: HashMap<String, SavedSubscription>,
    preferences: HashMap<String, String>,
    regions: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct SavedSubscription {
    whole: String,
    row: String,
    history: String,
    /// `None` when stored day rows are unknown and must be queried from SQLite.
    days: Option<HashMap<String, String>>,
}

impl SavedSubscription {
    fn unknown() -> Self {
        Self {
            whole: String::new(),
            row: String::new(),
            history: String::new(),
            days: None,
        }
    }
}

#[derive(Debug, Clone)]
struct SubscriptionWritePlan {
    row: bool,
    days: HashSet<String>,
    stale_days: Vec<String>,
    history: bool,
}

struct PendingSave {
    next: SavedState,
    sessions: HashMap<String, SetupSessionState>,
    receipts: Vec<WebAppSubmissionReceipt>,
    preferences: HashMap<String, UserPreferencesState>,
    subscriptions: HashMap<String, ChannelSubscriptionState>,
    subscription_plans: HashMap<String, SubscriptionWritePlan>,
    region_json: HashMap<String, String>,
    stale_preference_keys: Option<Vec<String>>,
    stale_subscription_ids: Option<Vec<String>>,
    stale_region_ids: Option<Vec<String>>,
    write_meta: bool,
}

/// Primary SQLite persistence store for `telegram-channel-outage-bot-state.db`.
/// Supports incremental diffed commits, atomic multi-table commits with Data API & sync queue,
/// legacy `bot_state` snapshot table migration, and legacy JSON file migration.
#[derive(Debug, Clone)]
pub struct BotStateSqliteStore {
    save_lock: Arc<AsyncMutex<()>>,
    initialized_databases: Arc<SyncMutex<HashSet<PathBuf>>>,
    saved_states: Arc<SyncMutex<HashMap<PathBuf, SavedState>>>,
    last_stats: Arc<SyncMutex<Option<BotStateSaveStatistics>>>,
}

impl Default for BotStateSqliteStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BotStateSqliteStore {
    pub fn new() -> Self {
        Self {
            save_lock: Arc::new(AsyncMutex::new(())),
            initialized_databases: Arc::new(SyncMutex::new(HashSet::new())),
            saved_states: Arc::new(SyncMutex::new(HashMap::new())),
            last_stats: Arc::new(SyncMutex::new(None)),
        }
    }

    pub fn last_save_statistics(&self) -> Option<BotStateSaveStatistics> {
        *self.last_stats.lock()
    }

    /// Loads state from SQLite; if normalized tables are empty, falls back to the legacy
    /// `bot_state` JSON snapshot table and migrates it once into normalized tables.
    pub async fn try_load_state(
        &self,
        database_path: &Path,
    ) -> StorageResult<Option<BotPersistentState>> {
        let path = normalize_db_path(database_path)?;
        {
            let _save_guard = self.save_lock.lock().await;
            self.saved_states.lock().remove(&path);
        }
        let init_set = Arc::clone(&self.initialized_databases);
        let path_for_load = path.clone();
        let (loaded, migrated_from_legacy, seeded_saved) = run_blocking(move || {
            ensure_database_ready_sync(&path_for_load, &init_set)?;
            let conn = open_rw_create(&path_for_load, 30_000, true)?;
            configure_standard_connection(&conn)?;
            let (loaded, migrated) = load_state_from_conn(&conn)?;
            let seeded = if let (Some(ref state), false) = (&loaded, migrated) {
                snapshot_changes_for_save(state, None).ok().map(|p| p.next)
            } else {
                None
            };
            Ok((loaded, migrated, seeded))
        })
        .await?;

        if let Some(saved) = seeded_saved {
            let _save_guard = self.save_lock.lock().await;
            self.saved_states.lock().insert(path.clone(), saved);
        }

        if let (Some(state), true) = (&loaded, migrated_from_legacy) {
            self.save_state(&path, state, None).await?;
        }
        Ok(loaded)
    }

    /// Attempts to read a legacy `telegram-channel-outage-bot-state.json` file (camelCase or PascalCase).
    pub async fn try_load_legacy_json_file(
        legacy_json_path: &Path,
    ) -> StorageResult<Option<BotPersistentState>> {
        let path = legacy_json_path.to_path_buf();
        run_blocking(move || {
            if !path.exists() {
                return Ok(None);
            }
            let raw = match std::fs::read_to_string(&path) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            };
            Ok(deserialize_legacy_state_json(&raw))
        })
        .await
    }

    /// Loads state from SQLite, falling back to one-time migration from legacy JSON file if SQLite is empty.
    pub async fn load_or_migrate_legacy_json(
        &self,
        database_path: &Path,
        legacy_json_path: &Path,
    ) -> StorageResult<Option<BotPersistentState>> {
        if let Some(state) = self.try_load_state(database_path).await? {
            return Ok(Some(state));
        }
        let Some(legacy) = Self::try_load_legacy_json_file(legacy_json_path).await? else {
            return Ok(None);
        };
        self.save_state(database_path, &legacy, None).await?;
        Ok(Some(legacy))
    }

    /// Saves bot persistent state incrementally (optionally enlisting a Data API Telegram status transition).
    pub async fn save_state(
        &self,
        database_path: &Path,
        state: &BotPersistentState,
        telegram_transition: Option<BotDataApiTelegramTransition>,
    ) -> StorageResult<()> {
        let _ = self
            .save_state_core(
                database_path,
                state,
                SaveExtras {
                    telegram_transition,
                    ..SaveExtras::default()
                },
            )
            .await?;
        Ok(())
    }

    /// Saves bot persistent state atomically with a Data API publication binding upsert.
    pub async fn save_publication_state(
        &self,
        database_path: &Path,
        state: &BotPersistentState,
        binding: Option<BotDataApiBinding>,
    ) -> StorageResult<Option<BotDataApiBinding>> {
        self.save_state_core(
            database_path,
            state,
            SaveExtras {
                binding,
                ..SaveExtras::default()
            },
        )
        .await
    }

    /// Saves bot persistent state atomically with automatic-group cutover preservation and an interactive sync job.
    pub async fn save_automatic_group_state(
        &self,
        database_path: &Path,
        state: &BotPersistentState,
        previous_cutover: Option<BotDataApiBindingCutoverState>,
        configuration_fingerprint: Option<String>,
        job: InteractiveSyncJob,
    ) -> StorageResult<()> {
        let _ = self
            .save_state_core(
                database_path,
                state,
                SaveExtras {
                    previous_cutover,
                    configuration_fingerprint,
                    interactive_job: Some(job),
                    ..SaveExtras::default()
                },
            )
            .await?;
        Ok(())
    }

    /// Commits only the Telegram polling cursor and `finished_ahead_update_ids` without touching other tables.
    pub async fn save_polling_cursor(
        &self,
        database_path: &Path,
        last_update_id: i64,
        telegram_polling_stream_version: i32,
        finished_ahead_update_ids: &BTreeSet<i64>,
    ) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        let finished_ahead = format_update_ids(finished_ahead_update_ids);
        let _save_guard = self.save_lock.lock().await;
        let init_set = Arc::clone(&self.initialized_databases);
        let path_clone = path.clone();
        let finished_clone = finished_ahead.clone();

        let res = run_blocking(move || {
            ensure_database_ready_sync(&path_clone, &init_set)?;
            let mut conn = open_rw_create(&path_clone, 30_000, true)?;
            configure_standard_connection(&conn)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_state_meta(
                &tx,
                last_update_id,
                telegram_polling_stream_version,
                &finished_clone,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = res {
            self.saved_states.lock().remove(&path);
            return Err(err);
        }
        if let Some(saved) = self.saved_states.lock().get_mut(&path) {
            saved.last_update_id = last_update_id;
            saved.telegram_polling_stream_version = telegram_polling_stream_version;
            saved.finished_ahead_update_ids = finished_ahead;
        }
        Ok(())
    }

    /// Commits one `subscription_day_messages` row (`(subscription_id, day_key)`) without rewriting
    /// the parent `subscriptions` row, other subscriptions, or change history.
    pub async fn save_publication_day(
        &self,
        db_path: &Path,
        subscription_id: &str,
        day_key: &str,
        day_state: &DayMessageState,
    ) -> StorageResult<()> {
        if subscription_id.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "subscription_id is required.".to_owned(),
            ));
        }
        if day_key.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "day_key is required.".to_owned(),
            ));
        }
        let sub_id = subscription_id.to_owned();
        let day_key_owned = day_key.to_owned();
        let day_state_owned = day_state.clone();
        let day_hash = content_hash_json(day_state)?;
        let path = normalize_db_path(db_path)?;
        let _save_guard = self.save_lock.lock().await;
        let init_set = Arc::clone(&self.initialized_databases);
        let path_clone = path.clone();
        let sub_for_db = sub_id.clone();
        let day_for_db = day_key_owned.clone();

        let res = run_blocking(move || {
            ensure_database_ready_sync(&path_clone, &init_set)?;
            let mut conn = open_rw_create(&path_clone, 30_000, true)?;
            configure_standard_connection(&conn)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let sub_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM subscriptions WHERE subscription_id = ?1);",
                params![sub_for_db],
                |r| r.get(0),
            )?;
            if !sub_exists {
                return Err(StorageError::InvalidState(format!(
                    "Cannot save publication day for missing subscription {sub_for_db}."
                )));
            }
            upsert_subscription_day_message(&tx, &sub_for_db, &day_for_db, &day_state_owned)?;
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = res {
            if let Some(saved) = self.saved_states.lock().get_mut(&path) {
                saved
                    .subscriptions
                    .insert(sub_id, SavedSubscription::unknown());
            }
            return Err(err);
        }

        if let Some(saved) = self.saved_states.lock().get_mut(&path) {
            let updated = match saved.subscriptions.get(&sub_id) {
                Some(known) => match &known.days {
                    Some(existing_days) => {
                        let mut next_days = existing_days.clone();
                        next_days.insert(day_key_owned, day_hash);
                        SavedSubscription {
                            whole: String::new(),
                            row: known.row.clone(),
                            history: known.history.clone(),
                            days: Some(next_days),
                        }
                    }
                    None => SavedSubscription::unknown(),
                },
                None => SavedSubscription::unknown(),
            };
            saved.subscriptions.insert(sub_id, updated);
        }
        Ok(())
    }

    /// Deletes a single subscription day row (e.g., rolling back a failed initial pending send).
    pub async fn delete_publication_day(
        &self,
        database_path: &Path,
        subscription_id: &str,
        day_key: &str,
    ) -> StorageResult<()> {
        if subscription_id.trim().is_empty() || day_key.trim().is_empty() {
            return Ok(());
        }
        let path = normalize_db_path(database_path)?;
        let _save_guard = self.save_lock.lock().await;
        let init_set = Arc::clone(&self.initialized_databases);
        let sub_id = subscription_id.trim().to_owned();
        let day_key_owned = day_key.trim().to_owned();

        let path_clone = path.clone();
        let sub_for_db = sub_id.clone();
        let day_for_db = day_key_owned.clone();

        let res = run_blocking(move || {
            ensure_database_ready_sync(&path_clone, &init_set)?;
            let mut conn = open_rw_create(&path_clone, 30_000, true)?;
            configure_standard_connection(&conn)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM subscription_day_messages WHERE subscription_id = ?1 AND day_key = ?2;",
                params![sub_for_db, day_for_db],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = res {
            if let Some(saved) = self.saved_states.lock().get_mut(&path) {
                saved
                    .subscriptions
                    .insert(sub_id, SavedSubscription::unknown());
            }
            return Err(err);
        }

        if let Some(saved) = self.saved_states.lock().get_mut(&path) {
            let updated = match saved.subscriptions.get(&sub_id) {
                Some(known) => match &known.days {
                    Some(existing_days) => {
                        let mut next_days = existing_days.clone();
                        next_days.remove(&day_key_owned);
                        SavedSubscription {
                            whole: String::new(),
                            row: known.row.clone(),
                            history: known.history.clone(),
                            days: Some(next_days),
                        }
                    }
                    None => SavedSubscription::unknown(),
                },
                None => SavedSubscription::unknown(),
            };
            saved.subscriptions.insert(sub_id, updated);
        }
        Ok(())
    }

    /// Checks whether a WebApp submission receipt `(user_id, launch_id, payload_hash)` was already committed.
    pub async fn has_accepted_webapp_submission(
        &self,
        database_path: &Path,
        user_id: i64,
        launch_id: &str,
        payload_hash: &str,
    ) -> StorageResult<bool> {
        let path = normalize_db_path(database_path)?;
        let launch = launch_id.to_owned();
        let hash = payload_hash.to_owned();
        let init_set = Arc::clone(&self.initialized_databases);
        run_blocking(move || {
            ensure_database_ready_sync(&path, &init_set)?;
            let conn = open_rw_create(&path, 30_000, true)?;
            configure_standard_connection(&conn)?;
            if !table_exists(&conn, "accepted_webapp_submissions")? {
                return Ok(false);
            }
            let saved: Option<String> = conn
                .query_row(
                    "SELECT payload_hash FROM accepted_webapp_submissions
                     WHERE user_id = ?1 AND launch_id = ?2;",
                    params![user_id, launch],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(saved.as_deref() == Some(hash.as_str()))
        })
        .await
    }

    /// Marks the first assistant funnel delivery timestamp once (idempotent `WHERE assistant_first_delivery_at_utc IS NULL`).
    pub async fn try_mark_assistant_first_delivery(
        &self,
        database_path: &Path,
        subscription_id: &str,
        funnel_id: Uuid,
        accepted_at_utc: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        let funnel_str = funnel_id.hyphenated().to_string();
        let accepted_str = format_dotnet_offset_o(accepted_at_utc);
        let init_set = Arc::clone(&self.initialized_databases);
        run_blocking(move || {
            ensure_database_ready_sync(&path, &init_set)?;
            let conn = open_rw_create(&path, 30_000, true)?;
            configure_standard_connection(&conn)?;
            let updated = conn.execute(
                "UPDATE subscriptions SET assistant_first_delivery_at_utc = ?1
                 WHERE subscription_id = ?2 AND assistant_funnel_id = ?3
                   AND assistant_first_delivery_at_utc IS NULL;",
                params![accepted_str, sub_id, funnel_str],
            )?;
            Ok(updated == 1)
        })
        .await
    }

    /// Computes a deterministic UPPERCASE SHA-256 content hash of a `SetupSessionState`.
    pub fn setup_session_content_hash(session: &SetupSessionState) -> StorageResult<String> {
        let wire = SetupSessionHashWire::from(session);
        let mut bytes = serde_json::to_vec(&wire)?;
        if let Some(attempt) = &session.setup_attempt {
            bytes.extend_from_slice(attempt.id.as_bytes());
        }
        Ok(sha256_hex_upper(&bytes))
    }

    async fn save_state_core(
        &self,
        database_path: &Path,
        state: &BotPersistentState,
        extras: SaveExtras,
    ) -> StorageResult<Option<BotDataApiBinding>> {
        let SaveExtras {
            telegram_transition,
            binding,
            previous_cutover,
            configuration_fingerprint,
            interactive_job,
        } = extras;
        let path = normalize_db_path(database_path)?;
        let _save_guard = self.save_lock.lock().await;

        let saved_opt = self.saved_states.lock().get(&path).cloned();
        let was_full = saved_opt.is_none();
        let state_owned = state.clone();

        let init_set = Arc::clone(&self.initialized_databases);
        let path_clone = path.clone();

        let result = run_blocking(move || {
            let pending = snapshot_changes_for_save(&state_owned, saved_opt.as_ref())?;
            let total_subs = pending.next.subscriptions.len();
            let written_subs = pending.subscriptions.len();
            ensure_database_ready_sync(&path_clone, &init_set)?;
            let mut conn = open_rw_create(&path_clone, 30_000, true)?;
            configure_standard_connection(&conn)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            if let Some(job) = &interactive_job {
                if InteractiveSyncQueueStore::enqueue_in_tx(&tx, job)?
                    == InteractiveSyncEnqueueResult::Full
                {
                    return Err(StorageError::InvalidState(
                        "The interactive sync queue is full.".to_owned(),
                    ));
                }
            }
            if let Some(prev_cutover) = &previous_cutover {
                let fp = configuration_fingerprint.as_deref().ok_or_else(|| {
                    StorageError::InvalidArgument(
                        "configuration_fingerprint is required with previous_cutover.".to_owned(),
                    )
                })?;
                BotDataApiStateStore::preserve_automatic_group_cutover_in_tx(
                    &tx,
                    prev_cutover,
                    fp,
                )?;
            }

            if pending.write_meta {
                upsert_state_meta(
                    &tx,
                    pending.next.last_update_id,
                    pending.next.telegram_polling_stream_version,
                    &pending.next.finished_ahead_update_ids,
                )?;
            }
            sync_user_preferences(
                &tx,
                &pending.preferences,
                pending.stale_preference_keys.as_deref(),
            )?;
            sync_setup_sessions(&tx, &pending.sessions)?;
            sync_subscriptions(
                &tx,
                &pending.subscriptions,
                true,
                None,
                true,
                Some(&pending.subscription_plans),
                pending.stale_subscription_ids.as_deref(),
            )?;
            crate::setup_attempts::close_unused(&tx)?;
            sync_source_sync_regions(
                &tx,
                &pending.region_json,
                pending.stale_region_ids.as_deref(),
            )?;

            let saved_binding = match &binding {
                Some(b) => Some(BotDataApiStateStore::put_binding_in_tx(&tx, b)?),
                None => None,
            };
            if let Some(trans) = &telegram_transition {
                let _ = BotDataApiStateStore::enqueue_status_in_tx(&tx, trans)?;
            }
            write_webapp_receipts(&tx, &pending.receipts)?;

            tx.commit()?;
            Ok((saved_binding, pending.next, total_subs, written_subs))
        })
        .await;

        match result {
            Ok((saved_binding, next_saved, total_subs, written_subs)) => {
                self.saved_states.lock().insert(path, next_saved);
                *self.last_stats.lock() = Some(BotStateSaveStatistics {
                    full: was_full,
                    subscriptions: total_subs,
                    subscriptions_written: written_subs,
                });
                Ok(saved_binding)
            }
            Err(err) => {
                self.saved_states.lock().remove(&path);
                Err(err)
            }
        }
    }
}

// =============================================================================
// Incremental snapshot diffing
// =============================================================================

fn content_hash_json<T: Serialize>(value: &T) -> StorageResult<String> {
    let bytes = serde_json::to_vec(value)?;
    Ok(sha256_hex_upper(&bytes))
}

fn subscription_row_hash(sub: &ChannelSubscriptionState) -> StorageResult<String> {
    let mut copy = sub.clone();
    copy.day_messages.clear();
    copy.change_history.clear();
    content_hash_json(&copy)
}

fn snapshot_changes_for_save(
    state: &BotPersistentState,
    saved: Option<&SavedState>,
) -> StorageResult<PendingSave> {
    let mut next = SavedState {
        last_update_id: state.last_update_id,
        telegram_polling_stream_version: state.telegram_polling_stream_version,
        finished_ahead_update_ids: format_update_ids(&state.finished_ahead_update_ids),
        ..SavedState::default()
    };

    let write_meta = match saved {
        None => true,
        Some(s) => {
            s.last_update_id != next.last_update_id
                || s.telegram_polling_stream_version != next.telegram_polling_stream_version
                || s.finished_ahead_update_ids != next.finished_ahead_update_ids
        }
    };

    let mut preferences = HashMap::new();
    for (key, pref) in &state.user_preferences {
        let hash = content_hash_json(pref)?;
        let unchanged = saved
            .and_then(|s| s.preferences.get(key))
            .is_some_and(|old_h| old_h == &hash);
        next.preferences.insert(key.clone(), hash);
        if !unchanged {
            preferences.insert(key.clone(), pref.clone());
        }
    }

    let mut subscriptions = HashMap::new();
    let mut subscription_plans = HashMap::new();
    for (key, sub) in &state.subscriptions {
        let whole_hash = content_hash_json(sub)?;
        let old = saved.and_then(|s| s.subscriptions.get(key));
        if let Some(old_sub) = old {
            if old_sub.whole == whole_hash && !whole_hash.is_empty() {
                next.subscriptions.insert(key.clone(), old_sub.clone());
                continue;
            }
        }
        let mut days = HashMap::with_capacity(sub.day_messages.len());
        for (dk, dm) in &sub.day_messages {
            days.insert(dk.clone(), content_hash_json(dm)?);
        }
        let row_hash = subscription_row_hash(sub)?;
        let history_hash = content_hash_json(&sub.change_history)?;

        if let Some(old_sub) = old {
            if let Some(old_days) = &old_sub.days {
                let changed_days: HashSet<String> = days
                    .iter()
                    .filter(|(dk, dh)| old_days.get(*dk) != Some(*dh))
                    .map(|(dk, _)| dk.clone())
                    .collect();
                let stale_days: Vec<String> = old_days
                    .keys()
                    .filter(|dk| !days.contains_key(*dk))
                    .cloned()
                    .collect();
                subscription_plans.insert(
                    key.clone(),
                    SubscriptionWritePlan {
                        row: row_hash != old_sub.row,
                        days: changed_days,
                        stale_days,
                        history: history_hash != old_sub.history,
                    },
                );
            }
        }

        next.subscriptions.insert(
            key.clone(),
            SavedSubscription {
                whole: whole_hash,
                row: row_hash,
                history: history_hash,
                days: Some(days),
            },
        );
        subscriptions.insert(key.clone(), sub.clone());
    }

    let mut region_json = HashMap::new();
    for (region_id, region_state) in &state.source_sync_regions {
        let wire = SourceSyncRegionStateCamel::from(region_state);
        let json = serde_json::to_string(&wire)?;
        let hash = sha256_hex_upper(json.as_bytes());
        let unchanged = saved
            .and_then(|s| s.regions.get(region_id))
            .is_some_and(|old_h| old_h == &hash);
        next.regions.insert(region_id.clone(), hash);
        if !unchanged {
            region_json.insert(region_id.clone(), json);
        }
    }

    let (stale_preference_keys, stale_subscription_ids, stale_region_ids) = match saved {
        Some(s) => (
            Some(
                s.preferences
                    .keys()
                    .filter(|k| !next.preferences.contains_key(*k))
                    .cloned()
                    .collect(),
            ),
            Some(
                s.subscriptions
                    .keys()
                    .filter(|k| !next.subscriptions.contains_key(*k))
                    .cloned()
                    .collect(),
            ),
            Some(
                s.regions
                    .keys()
                    .filter(|k| !next.regions.contains_key(*k))
                    .cloned()
                    .collect(),
            ),
        ),
        None => (None, None, None),
    };

    Ok(PendingSave {
        next,
        sessions: state.setup_sessions.clone(),
        receipts: state.pending_web_app_receipts.values().cloned().collect(),
        preferences,
        subscriptions,
        subscription_plans,
        region_json,
        stale_preference_keys,
        stale_subscription_ids,
        stale_region_ids,
        write_meta,
    })
}

// =============================================================================
// SQLite Read/Write Implementation
// =============================================================================

fn load_state_from_conn(conn: &Connection) -> StorageResult<(Option<BotPersistentState>, bool)> {
    let mut state = BotPersistentState::default();
    let mut has_state = false;

    if let Some((last_update_id, stream_ver, finished_ahead)) = conn
        .query_row(
            "SELECT last_update_id, telegram_polling_stream_version, finished_ahead_update_ids
             FROM bot_state_meta WHERE state_key = ?1 LIMIT 1;",
            params![DEFAULT_STATE_KEY],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
    {
        state.last_update_id = last_update_id;
        state.telegram_polling_stream_version = stream_ver;
        state.finished_ahead_update_ids = parse_update_ids(&finished_ahead);
        has_state = true;
    }

    {
        let mut stmt = conn.prepare(
            "SELECT user_key, advanced_menu_enabled, assistant_mode_enabled, updated_at_utc,
                    widgets_beta_enabled, telegram_blocked_at_utc
             FROM user_preferences;",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let user_key: String = row.get(0)?;
            let updated_raw: Option<String> = row.get(3)?;
            let blocked_raw: Option<String> = row.get(5)?;
            state.user_preferences.insert(
                user_key,
                UserPreferencesState {
                    advanced_menu_enabled: read_bool(row, 1)?,
                    assistant_mode_enabled: read_bool(row, 2)?,
                    widgets_beta_enabled: read_bool(row, 4)?,
                    telegram_blocked_at_utc: blocked_raw
                        .as_deref()
                        .and_then(parse_dotnet_datetime_utc),
                    updated_at_utc: parse_dotnet_datetime_or(updated_raw.as_deref(), Utc::now()),
                },
            );
            has_state = true;
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT session_key, user_id, chat_id, step, region_id, city, street, house,
                    street_catalog_key, house_catalog_key, house_filter_query, house_page_index,
                    house_keyboard_message_id, await_channel_message_id, setup_webapp_message_id,
                    setup_webapp_keyboard_shown, editing_subscription_id, editing_channel_chat_id,
                    channel_link_code, updated_at_utc, group_only_setup, setup_manual_group_key,
                    setup_suggested_group_key, setup_webapp_launch_id, setup_webapp_launch_consumed,
                    setup_view_revision, binding_shared_address_id, manage_return_list_page,
                    setup_line_id, setup_line_label, setup_wizard_message_id, use_chat_fallback_mode,
                    assistant_address_target, webapp_preferences_json, assistant_funnel_id,
                    a.id, a.started_ms, a.route, a.outcome
             FROM setup_sessions LEFT JOIN setup_attempts a ON a.id=setup_sessions.setup_attempt_id;",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let session_key: String = row.get(0)?;
            let raw_step: i32 = row.get(3)?;
            let updated_raw: Option<String> = row.get(19)?;
            let prefs_raw: Option<String> = row.get(33)?;
            let funnel_raw: Option<String> = row.get(34)?;

            let session = SetupSessionState {
                user_id: row.get(1)?,
                chat_id: row.get(2)?,
                step: SetupStep::from_i32(raw_step).unwrap_or(SetupStep::AwaitRegion),
                region_id: row.get(4)?,
                city: row.get(5)?,
                street: row.get(6)?,
                house: row.get(7)?,
                street_catalog_key: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
                house_catalog_key: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
                house_filter_query: row.get::<_, Option<String>>(10)?.unwrap_or_default(),
                house_page_index: row.get(11)?,
                house_keyboard_message_id: row.get(12)?,
                await_channel_message_id: row.get(13)?,
                setup_web_app_message_id: row.get(14)?,
                setup_web_app_keyboard_shown: read_bool(row, 15)?,
                editing_subscription_id: row.get::<_, Option<String>>(16)?.unwrap_or_default(),
                editing_channel_chat_id: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                channel_link_code: row.get::<_, Option<String>>(18)?.unwrap_or_default(),
                updated_at_utc: parse_dotnet_datetime_or(updated_raw.as_deref(), Utc::now()),
                group_only_setup: read_bool(row, 20)?,
                setup_manual_group_key: row.get(21)?,
                setup_suggested_group_key: row.get(22)?,
                setup_web_app_launch_id: row.get(23)?,
                setup_web_app_launch_consumed: read_bool(row, 24)?,
                setup_view_revision: row.get(25)?,
                binding_shared_address_id: row.get(26)?,
                manage_return_list_page: row.get(27)?,
                setup_line_id: row.get(28)?,
                setup_line_label: row.get(29)?,
                setup_wizard_message_id: row.get(30)?,
                use_chat_fallback_mode: read_bool(row, 31)?,
                assistant_address_target: row.get(32)?,
                web_app_preferences: prefs_raw
                    .as_deref()
                    .and_then(try_deserialize_setup_webapp_prefs),
                assistant_funnel_id: funnel_raw,
                setup_attempt: crate::setup_attempts::read(row, 35)?,
                ..SetupSessionState::default()
            };
            state.setup_sessions.insert(session_key, session);
            has_state = true;
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT session_key, list_type, item_value
             FROM setup_session_list_items
             ORDER BY session_key, list_type, item_index;",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let session_key: String = row.get(0)?;
            let Some(session) = state.setup_sessions.get_mut(&session_key) else {
                continue;
            };
            let list_type: i32 = row.get(1)?;
            let item_value: String = row.get(2)?;
            if let Some(list) = setup_list_by_type(session, list_type) {
                list.push(item_value);
            }
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT subscription_id, channel_chat_id, message_thread_id, message_thread_name,
                    channel_display_name, owner_user_id, region_id, city, street, house,
                    address_label, group_key, group_label, manual_group_key,
                    is_all_groups_subscription, last_outage_info_text,
                    notify_on_schedule_changes, notify_on_outage_info_changes,
                    delete_old_message_on_schedule_update, enabled, created_at_utc, updated_at_utc,
                    last_sync_error, post_appearance_settings_json, last_owner_notified_sync_error,
                    dtek_outage_emergency_only, notify_on_restoration_time_changes,
                    reminder_minutes, reminder_configured_at_utc, selected_line_id,
                    last_confirmed_group_key, last_confirmed_line_count,
                    line_selection_needs_confirmation, assistant_funnel_id,
                    assistant_first_delivery_at_utc, a.id, a.started_ms, a.route, a.outcome
             FROM subscriptions LEFT JOIN setup_attempts a
                ON a.id=subscriptions.setup_attempt_id AND a.accepted_ms IS NULL;",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let subscription_id: String = row.get(0)?;
            let created_raw: Option<String> = row.get(20)?;
            let updated_raw: Option<String> = row.get(21)?;
            let appearance_raw: Option<String> = row.get(23)?;
            let reminder_cfg_raw: Option<String> = row.get(28)?;
            let funnel_raw: Option<String> = row.get(33)?;
            let first_del_raw: Option<String> = row.get(34)?;

            let mut sub = ChannelSubscriptionState {
                setup_attempt: crate::setup_attempts::read(row, 35)?,
                subscription_id: subscription_id.clone(),
                channel_chat_id: row.get(1)?,
                message_thread_id: row.get(2)?,
                message_thread_name: row.get(3)?,
                channel_display_name: row.get(4)?,
                owner_user_id: row.get(5)?,
                region_id: row.get(6)?,
                city: row.get(7)?,
                street: row.get(8)?,
                house: row.get(9)?,
                address_label: row.get(10)?,
                group_key: row.get(11)?,
                group_label: row.get(12)?,
                manual_group_key: row.get(13)?,
                is_all_groups_subscription: read_bool(row, 14)?,
                last_outage_info_text: row.get(15)?,
                notify_on_schedule_changes: read_bool(row, 16)?,
                notify_on_outage_info_changes: read_bool(row, 17)?,
                delete_old_message_on_schedule_update: read_bool(row, 18)?,
                enabled: read_bool(row, 19)?,
                created_at_utc: parse_dotnet_datetime_or(created_raw.as_deref(), Utc::now()),
                updated_at_utc: parse_dotnet_datetime_or(updated_raw.as_deref(), Utc::now()),
                last_sync_error: row.get(22)?,
                post_appearance_settings: appearance_raw
                    .as_deref()
                    .and_then(try_deserialize_post_appearance),
                last_owner_notified_sync_error: row.get(24)?,
                dtek_outage_emergency_only: read_bool(row, 25)?,
                notify_on_restoration_time_changes: read_bool(row, 26)?,
                reminder_minutes: ChannelSubscriptionState::normalize_reminder_minutes(
                    row.get(27)?,
                ),
                reminder_configured_at_utc: reminder_cfg_raw
                    .as_deref()
                    .and_then(parse_dotnet_datetime_utc),
                selected_line_id: row.get::<_, Option<String>>(29)?.unwrap_or_default(),
                last_confirmed_group_key: row.get(30)?,
                last_confirmed_line_count: row.get(31)?,
                line_selection_needs_confirmation: read_bool(row, 32)?,
                assistant_funnel_id: funnel_raw,
                assistant_first_delivery_at_utc: first_del_raw
                    .as_deref()
                    .and_then(parse_dotnet_datetime_utc),
                ..ChannelSubscriptionState::default()
            };
            sub.day_messages = BTreeMap::new();
            sub.change_history = Vec::new();
            state.subscriptions.insert(subscription_id, sub);
            has_state = true;
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT subscription_id, day_key, day_epoch, message_id, manual_reply_message_id,
                    content_hash, notification_hash, schedule_slots_summary,
                    pending_publish_operation_key, pending_publish_registered_at_utc,
                    advance_no_outages_notification_hash, updated_at_utc,
                    group_schedule_summaries_json, published_group_key, caption_hash,
                    caption_frame, image_template_identity, published_schedule_halves_json
             FROM subscription_day_messages;",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let sub_id: String = row.get(0)?;
            let Some(sub) = state.subscriptions.get_mut(&sub_id) else {
                continue;
            };
            let day_key: String = row.get(1)?;
            let pending_at_raw: Option<String> = row.get(9)?;
            let updated_raw: Option<String> = row.get(11)?;
            sub.day_messages.insert(
                day_key,
                DayMessageState {
                    day_epoch: row.get(2)?,
                    message_id: row.get(3)?,
                    manual_reply_message_id: row.get(4)?,
                    content_hash: row.get(5)?,
                    notification_hash: row.get(6)?,
                    schedule_slots_summary: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    pending_publish_operation_key: row.get(8)?,
                    pending_publish_registered_at_utc: pending_at_raw
                        .as_deref()
                        .and_then(parse_dotnet_datetime_utc),
                    advance_no_outages_notification_hash: row.get(10)?,
                    updated_at_utc: parse_dotnet_datetime_or(updated_raw.as_deref(), Utc::now()),
                    group_schedule_summaries_json: row
                        .get::<_, Option<String>>(12)?
                        .unwrap_or_default(),
                    published_group_key: row.get::<_, Option<String>>(13)?.unwrap_or_default(),
                    caption_hash: row.get::<_, Option<String>>(14)?.unwrap_or_default(),
                    caption_frame: row.get::<_, Option<String>>(15)?.unwrap_or_default(),
                    image_template_identity: row.get::<_, Option<String>>(16)?.unwrap_or_default(),
                    published_schedule_halves_json: row
                        .get::<_, Option<String>>(17)?
                        .unwrap_or_default(),
                },
            );
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT subscription_id, timestamp_utc, group_changed, schedule_changed,
                    outage_info_changed, summary
             FROM subscription_change_history
             ORDER BY subscription_id, history_index;",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let sub_id: String = row.get(0)?;
            let Some(sub) = state.subscriptions.get_mut(&sub_id) else {
                continue;
            };
            let ts_raw: Option<String> = row.get(1)?;
            sub.change_history.push(SubscriptionChangeHistoryItem {
                timestamp_utc: parse_dotnet_datetime_or(ts_raw.as_deref(), Utc::now()),
                group_changed: read_bool(row, 2)?,
                schedule_changed: read_bool(row, 3)?,
                outage_info_changed: read_bool(row, 4)?,
                summary: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            });
        }
    }

    {
        let mut stmt = conn.prepare("SELECT region_id, state_json FROM source_sync_regions;")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let region_id: String = row.get(0)?;
            let json: String = row.get(1)?;
            if let Some(region) = try_deserialize_source_sync_region(&json) {
                state.source_sync_regions.insert(region_id, region);
                has_state = true;
            }
        }
    }

    if has_state {
        return Ok((Some(state), false));
    }

    if let Some(legacy) = try_load_legacy_snapshot_table(conn)? {
        return Ok((Some(legacy), true));
    }

    Ok((None, false))
}

fn try_load_legacy_snapshot_table(conn: &Connection) -> StorageResult<Option<BotPersistentState>> {
    if !table_exists(conn, "bot_state")? {
        return Ok(None);
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT state_json FROM bot_state WHERE state_key = ?1 LIMIT 1;",
            params![DEFAULT_STATE_KEY],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    Ok(deserialize_legacy_state_json(&raw))
}

fn upsert_state_meta(
    tx: &Transaction<'_>,
    last_update_id: i64,
    telegram_polling_stream_version: i32,
    finished_ahead_update_ids: &str,
) -> StorageResult<()> {
    tx.execute(
        "INSERT INTO bot_state_meta (
             state_key, last_update_id, telegram_polling_stream_version, finished_ahead_update_ids, updated_at_utc
         ) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(state_key) DO UPDATE SET
             last_update_id = excluded.last_update_id,
             telegram_polling_stream_version = excluded.telegram_polling_stream_version,
             finished_ahead_update_ids = excluded.finished_ahead_update_ids,
             updated_at_utc = excluded.updated_at_utc;",
        params![
            DEFAULT_STATE_KEY,
            last_update_id,
            telegram_polling_stream_version,
            finished_ahead_update_ids,
            format_dotnet_offset_o(Utc::now()),
        ],
    )?;
    Ok(())
}

fn sync_user_preferences(
    tx: &Transaction<'_>,
    user_preferences: &HashMap<String, UserPreferencesState>,
    stale_user_keys: Option<&[String]>,
) -> StorageResult<()> {
    let mut existing_keys: HashSet<String> = match stale_user_keys {
        Some(stale) => stale.iter().cloned().collect(),
        None => {
            let mut stmt = tx.prepare("SELECT user_key FROM user_preferences;")?;
            let mut rows = stmt.query([])?;
            let mut set = HashSet::new();
            while let Some(r) = rows.next()? {
                set.insert(r.get::<_, String>(0)?);
            }
            set
        }
    };

    for (user_key, prefs) in user_preferences {
        existing_keys.remove(user_key);
        tx.execute(
            "INSERT INTO user_preferences (
                 user_key, advanced_menu_enabled, assistant_mode_enabled, updated_at_utc,
                 widgets_beta_enabled, telegram_blocked_at_utc
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(user_key) DO UPDATE SET
                 advanced_menu_enabled = excluded.advanced_menu_enabled,
                 assistant_mode_enabled = excluded.assistant_mode_enabled,
                 widgets_beta_enabled = excluded.widgets_beta_enabled,
                 telegram_blocked_at_utc = excluded.telegram_blocked_at_utc,
                 updated_at_utc = excluded.updated_at_utc;",
            params![
                user_key,
                bool_i64(prefs.advanced_menu_enabled),
                bool_i64(prefs.assistant_mode_enabled),
                format_dotnet_offset_o(prefs.updated_at_utc),
                bool_i64(prefs.widgets_beta_enabled),
                prefs.telegram_blocked_at_utc.map(format_dotnet_offset_o),
            ],
        )?;
    }
    for stale_key in existing_keys {
        tx.execute(
            "DELETE FROM user_preferences WHERE user_key = ?1;",
            params![stale_key],
        )?;
    }
    Ok(())
}

fn sync_setup_sessions(
    tx: &Transaction<'_>,
    sessions: &HashMap<String, SetupSessionState>,
) -> StorageResult<()> {
    let mut existing: HashMap<String, Option<String>> = HashMap::new();
    {
        let mut stmt = tx.prepare("SELECT session_key, content_hash FROM setup_sessions;")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            existing.insert(r.get(0)?, r.get(1)?);
        }
    }

    for (session_key, session) in sessions {
        let content_hash = BotStateSqliteStore::setup_session_content_hash(session)?;
        if let Some(stored_hash) = existing.remove(session_key) {
            if stored_hash.as_deref() == Some(content_hash.as_str()) {
                continue;
            }
        }
        let prefs_json = match &session.web_app_preferences {
            Some(p) => Some(serde_json::to_string(&SetupWebAppPreferencesCamel::from(
                p,
            ))?),
            None => None,
        };
        tx.execute(
            "INSERT INTO setup_sessions (
                 session_key, user_id, chat_id, step, region_id, city, street, house,
                 street_catalog_key, house_catalog_key, house_filter_query, house_page_index,
                 house_keyboard_message_id, await_channel_message_id, setup_webapp_message_id,
                 setup_webapp_keyboard_shown, editing_subscription_id, editing_channel_chat_id,
                 channel_link_code, updated_at_utc, group_only_setup, setup_manual_group_key,
                 setup_suggested_group_key, setup_webapp_launch_id, setup_webapp_launch_consumed,
                 setup_view_revision, binding_shared_address_id, manage_return_list_page,
                 setup_line_id, setup_line_label, setup_wizard_message_id, use_chat_fallback_mode,
                 assistant_address_target, webapp_preferences_json, assistant_funnel_id, content_hash
             ) VALUES (
                 ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,
                 ?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36
             )
             ON CONFLICT(session_key) DO UPDATE SET
                 user_id = excluded.user_id,
                 chat_id = excluded.chat_id,
                 step = excluded.step,
                 region_id = excluded.region_id,
                 city = excluded.city,
                 street = excluded.street,
                 house = excluded.house,
                 street_catalog_key = excluded.street_catalog_key,
                 house_catalog_key = excluded.house_catalog_key,
                 house_filter_query = excluded.house_filter_query,
                 house_page_index = excluded.house_page_index,
                 house_keyboard_message_id = excluded.house_keyboard_message_id,
                 await_channel_message_id = excluded.await_channel_message_id,
                 setup_webapp_message_id = excluded.setup_webapp_message_id,
                 setup_webapp_keyboard_shown = excluded.setup_webapp_keyboard_shown,
                 editing_subscription_id = excluded.editing_subscription_id,
                 editing_channel_chat_id = excluded.editing_channel_chat_id,
                 channel_link_code = excluded.channel_link_code,
                 group_only_setup = excluded.group_only_setup,
                 setup_manual_group_key = excluded.setup_manual_group_key,
                 setup_suggested_group_key = excluded.setup_suggested_group_key,
                 setup_webapp_launch_id = excluded.setup_webapp_launch_id,
                 setup_webapp_launch_consumed = excluded.setup_webapp_launch_consumed,
                 setup_view_revision = excluded.setup_view_revision,
                 binding_shared_address_id = excluded.binding_shared_address_id,
                 manage_return_list_page = excluded.manage_return_list_page,
                 setup_line_id = excluded.setup_line_id,
                 setup_line_label = excluded.setup_line_label,
                 setup_wizard_message_id = excluded.setup_wizard_message_id,
                 use_chat_fallback_mode = excluded.use_chat_fallback_mode,
                 assistant_address_target = excluded.assistant_address_target,
                 assistant_funnel_id = excluded.assistant_funnel_id,
                 webapp_preferences_json = excluded.webapp_preferences_json,
                 content_hash = excluded.content_hash,
                 updated_at_utc = excluded.updated_at_utc;",
            params![
                session_key,
                session.user_id,
                session.chat_id,
                session.step.as_i32(),
                session.region_id,
                session.city,
                session.street,
                session.house,
                session.street_catalog_key,
                session.house_catalog_key,
                session.house_filter_query,
                session.house_page_index,
                session.house_keyboard_message_id,
                session.await_channel_message_id,
                session.setup_web_app_message_id,
                bool_i64(session.setup_web_app_keyboard_shown),
                session.editing_subscription_id,
                session.editing_channel_chat_id,
                session.channel_link_code,
                format_dotnet_offset_o(session.updated_at_utc),
                bool_i64(session.group_only_setup),
                session.setup_manual_group_key,
                session.setup_suggested_group_key,
                session.setup_web_app_launch_id,
                bool_i64(session.setup_web_app_launch_consumed),
                session.setup_view_revision,
                session.binding_shared_address_id,
                session.manage_return_list_page,
                session.setup_line_id,
                session.setup_line_label,
                session.setup_wizard_message_id,
                bool_i64(session.use_chat_fallback_mode),
                session.assistant_address_target,
                prefs_json,
                session.assistant_funnel_id,
                content_hash,
            ],
        )?;

        crate::setup_attempts::open_session(tx, session_key, session)?;
        tx.execute(
            "DELETE FROM setup_session_list_items WHERE session_key = ?1;",
            params![session_key],
        )?;

        insert_setup_list(
            tx,
            session_key,
            LIST_TYPE_CITY_CANDIDATES,
            &session.city_candidates,
        )?;
        insert_setup_list(
            tx,
            session_key,
            LIST_TYPE_STREET_CANDIDATES,
            &session.street_candidates,
        )?;
        insert_setup_list(
            tx,
            session_key,
            LIST_TYPE_HOUSE_CANDIDATES,
            &session.house_candidates,
        )?;
        insert_setup_list(
            tx,
            session_key,
            LIST_TYPE_GROUP_CANDIDATES,
            &session.group_candidates,
        )?;
        insert_setup_list(
            tx,
            session_key,
            LIST_TYPE_CITY_CATALOG,
            &session.city_catalog,
        )?;
        insert_setup_list(
            tx,
            session_key,
            LIST_TYPE_STREET_CATALOG,
            &session.street_catalog,
        )?;
        insert_setup_list(
            tx,
            session_key,
            LIST_TYPE_HOUSE_CATALOG,
            &session.house_catalog,
        )?;
    }

    for stale_key in existing.keys() {
        tx.execute(
            "DELETE FROM setup_sessions WHERE session_key = ?1;",
            params![stale_key],
        )?;
    }
    Ok(())
}

fn insert_setup_list(
    tx: &Transaction<'_>,
    session_key: &str,
    list_type: i32,
    items: &[String],
) -> StorageResult<()> {
    for (idx, item) in items.iter().enumerate() {
        let idx_i64 = i64::try_from(idx).unwrap_or(i64::MAX);
        tx.execute(
            "INSERT INTO setup_session_list_items (session_key, list_type, item_index, item_value)
             VALUES (?1, ?2, ?3, ?4);",
            params![session_key, list_type, idx_i64, item],
        )?;
    }
    Ok(())
}

#[derive(Default)]
struct SaveExtras {
    telegram_transition: Option<BotDataApiTelegramTransition>,
    binding: Option<BotDataApiBinding>,
    previous_cutover: Option<BotDataApiBindingCutoverState>,
    configuration_fingerprint: Option<String>,
    interactive_job: Option<InteractiveSyncJob>,
}

fn sync_subscriptions(
    tx: &Transaction<'_>,
    subscriptions: &HashMap<String, ChannelSubscriptionState>,
    remove_missing_subscriptions: bool,
    publication_day_key: Option<&str>,
    synchronize_history: bool,
    plans: Option<&HashMap<String, SubscriptionWritePlan>>,
    stale_subscription_ids: Option<&[String]>,
) -> StorageResult<()> {
    let mut existing_sub_ids: HashSet<String> = match stale_subscription_ids {
        Some(stale) => stale.iter().cloned().collect(),
        None if remove_missing_subscriptions => {
            let mut stmt = tx.prepare("SELECT subscription_id FROM subscriptions;")?;
            let mut rows = stmt.query([])?;
            let mut set = HashSet::new();
            while let Some(r) = rows.next()? {
                set.insert(r.get::<_, String>(0)?);
            }
            set
        }
        None => HashSet::new(),
    };

    for (sub_id, sub) in subscriptions {
        existing_sub_ids.remove(sub_id);
        let plan = plans.and_then(|p| p.get(sub_id));

        if plan.is_none_or(|p| p.row) {
            let appearance_json = match &sub.post_appearance_settings {
                Some(s) => Some(serde_json::to_string(&PostAppearanceSettingsDto::from(s))?),
                None => None,
            };
            tx.execute(
                "INSERT INTO subscriptions (
                     subscription_id, channel_chat_id, message_thread_id, message_thread_name,
                     channel_display_name, owner_user_id, region_id, city, street, house,
                     address_label, group_key, group_label, manual_group_key,
                     is_all_groups_subscription, last_outage_info_text,
                     notify_on_schedule_changes, notify_on_outage_info_changes,
                     delete_old_message_on_schedule_update, enabled, created_at_utc, updated_at_utc,
                     last_sync_error, post_appearance_settings_json, last_owner_notified_sync_error,
                     dtek_outage_emergency_only, notify_on_restoration_time_changes,
                     reminder_minutes, reminder_configured_at_utc, selected_line_id,
                     last_confirmed_group_key, last_confirmed_line_count,
                     line_selection_needs_confirmation, assistant_funnel_id,
                     assistant_first_delivery_at_utc
                 ) VALUES (
                     ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,
                     ?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35
                 )
                 ON CONFLICT(subscription_id) DO UPDATE SET
                     channel_chat_id = excluded.channel_chat_id,
                     message_thread_id = excluded.message_thread_id,
                     message_thread_name = excluded.message_thread_name,
                     channel_display_name = excluded.channel_display_name,
                     owner_user_id = excluded.owner_user_id,
                     region_id = excluded.region_id,
                     city = excluded.city,
                     street = excluded.street,
                     house = excluded.house,
                     address_label = excluded.address_label,
                     group_key = excluded.group_key,
                     group_label = excluded.group_label,
                     manual_group_key = excluded.manual_group_key,
                     is_all_groups_subscription = excluded.is_all_groups_subscription,
                     last_outage_info_text = excluded.last_outage_info_text,
                     notify_on_schedule_changes = excluded.notify_on_schedule_changes,
                     notify_on_outage_info_changes = excluded.notify_on_outage_info_changes,
                     dtek_outage_emergency_only = excluded.dtek_outage_emergency_only,
                     notify_on_restoration_time_changes = excluded.notify_on_restoration_time_changes,
                     reminder_minutes = excluded.reminder_minutes,
                     reminder_configured_at_utc = excluded.reminder_configured_at_utc,
                     selected_line_id = excluded.selected_line_id,
                     last_confirmed_group_key = excluded.last_confirmed_group_key,
                     last_confirmed_line_count = excluded.last_confirmed_line_count,
                     line_selection_needs_confirmation = excluded.line_selection_needs_confirmation,
                     assistant_funnel_id = excluded.assistant_funnel_id,
                     assistant_first_delivery_at_utc = COALESCE(subscriptions.assistant_first_delivery_at_utc, excluded.assistant_first_delivery_at_utc),
                     delete_old_message_on_schedule_update = excluded.delete_old_message_on_schedule_update,
                     enabled = excluded.enabled,
                     created_at_utc = excluded.created_at_utc,
                     updated_at_utc = excluded.updated_at_utc,
                     last_sync_error = excluded.last_sync_error,
                     last_owner_notified_sync_error = excluded.last_owner_notified_sync_error,
                     post_appearance_settings_json = excluded.post_appearance_settings_json;",
                params![
                    sub_id,
                    sub.channel_chat_id,
                    sub.message_thread_id,
                    sub.message_thread_name,
                    sub.channel_display_name,
                    sub.owner_user_id,
                    sub.region_id,
                    sub.city,
                    sub.street,
                    sub.house,
                    sub.address_label,
                    sub.group_key,
                    sub.group_label,
                    sub.manual_group_key,
                    bool_i64(sub.is_all_groups_subscription),
                    sub.last_outage_info_text,
                    bool_i64(sub.notify_on_schedule_changes),
                    bool_i64(sub.notify_on_outage_info_changes),
                    bool_i64(sub.delete_old_message_on_schedule_update),
                    bool_i64(sub.enabled),
                    format_dotnet_offset_o(sub.created_at_utc),
                    format_dotnet_offset_o(sub.updated_at_utc),
                    sub.last_sync_error,
                    appearance_json,
                    sub.last_owner_notified_sync_error,
                    bool_i64(sub.dtek_outage_emergency_only),
                    bool_i64(sub.notify_on_restoration_time_changes),
                    ChannelSubscriptionState::normalize_reminder_minutes(sub.reminder_minutes),
                    sub.reminder_configured_at_utc.map(format_dotnet_offset_o),
                    sub.selected_line_id,
                    sub.last_confirmed_group_key,
                    sub.last_confirmed_line_count,
                    bool_i64(sub.line_selection_needs_confirmation),
                    sub.assistant_funnel_id,
                    sub.assistant_first_delivery_at_utc
                        .map(format_dotnet_offset_o),
                ],
            )?;
            if let Some(attempt) = &sub.setup_attempt {
                crate::setup_attempts::saved(tx, sub_id, attempt, Utc::now().timestamp_millis())?;
            }
        }

        let mut existing_day_keys: HashSet<String> = match plan {
            Some(p) => p.stale_days.iter().cloned().collect(),
            None if publication_day_key.is_none() => {
                let mut stmt = tx.prepare(
                    "SELECT day_key FROM subscription_day_messages WHERE subscription_id = ?1;",
                )?;
                let mut rows = stmt.query(params![sub_id])?;
                let mut set = HashSet::new();
                while let Some(r) = rows.next()? {
                    set.insert(r.get::<_, String>(0)?);
                }
                set
            }
            None => HashSet::new(),
        };

        for (day_key, dm) in &sub.day_messages {
            if let Some(only_day) = publication_day_key {
                if day_key != only_day {
                    continue;
                }
            }
            if let Some(p) = plan {
                if !p.days.contains(day_key) {
                    continue;
                }
            }
            existing_day_keys.remove(day_key);
            upsert_subscription_day_message(tx, sub_id, day_key, dm)?;
        }

        for stale_day in existing_day_keys {
            tx.execute(
                "DELETE FROM subscription_day_messages WHERE subscription_id = ?1 AND day_key = ?2;",
                params![sub_id, stale_day],
            )?;
        }

        if !synchronize_history || plan.is_some_and(|p| !p.history) {
            continue;
        }

        let mut existing_hist: HashSet<i32> = HashSet::new();
        {
            let mut stmt = tx.prepare(
                "SELECT history_index FROM subscription_change_history WHERE subscription_id = ?1;",
            )?;
            let mut rows = stmt.query(params![sub_id])?;
            while let Some(r) = rows.next()? {
                existing_hist.insert(r.get(0)?);
            }
        }
        for (idx, item) in sub.change_history.iter().enumerate() {
            let idx_i32 = i32::try_from(idx).unwrap_or(i32::MAX);
            existing_hist.remove(&idx_i32);
            tx.execute(
                "INSERT INTO subscription_change_history (
                     subscription_id, history_index, timestamp_utc,
                     group_changed, schedule_changed, outage_info_changed, summary
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(subscription_id, history_index) DO UPDATE SET
                     timestamp_utc = excluded.timestamp_utc,
                     group_changed = excluded.group_changed,
                     schedule_changed = excluded.schedule_changed,
                     outage_info_changed = excluded.outage_info_changed,
                     summary = excluded.summary;",
                params![
                    sub_id,
                    idx_i32,
                    format_dotnet_offset_o(item.timestamp_utc),
                    bool_i64(item.group_changed),
                    bool_i64(item.schedule_changed),
                    bool_i64(item.outage_info_changed),
                    item.summary,
                ],
            )?;
        }
        for stale_idx in existing_hist {
            tx.execute(
                "DELETE FROM subscription_change_history
                 WHERE subscription_id = ?1 AND history_index = ?2;",
                params![sub_id, stale_idx],
            )?;
        }
    }

    for stale_sub in existing_sub_ids {
        tx.execute(
            "DELETE FROM subscriptions WHERE subscription_id = ?1;",
            params![stale_sub],
        )?;
    }
    Ok(())
}

fn sync_source_sync_regions(
    tx: &Transaction<'_>,
    region_json: &HashMap<String, String>,
    stale_region_ids: Option<&[String]>,
) -> StorageResult<()> {
    match stale_region_ids {
        None => {
            tx.execute("DELETE FROM source_sync_regions;", [])?;
        }
        Some(stale) => {
            for region_id in stale {
                tx.execute(
                    "DELETE FROM source_sync_regions WHERE region_id = ?1;",
                    params![region_id],
                )?;
            }
        }
    }
    for (region_id, json) in region_json {
        tx.execute(
            "INSERT INTO source_sync_regions (region_id, state_json) VALUES (?1, ?2)
             ON CONFLICT(region_id) DO UPDATE SET state_json = excluded.state_json;",
            params![region_id, json],
        )?;
    }
    Ok(())
}

fn write_webapp_receipts(
    tx: &Transaction<'_>,
    receipts: &[WebAppSubmissionReceipt],
) -> StorageResult<()> {
    if receipts.is_empty() {
        return Ok(());
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS accepted_webapp_submissions(
             user_id INTEGER NOT NULL,
             launch_id TEXT NOT NULL,
             payload_hash TEXT NOT NULL,
             accepted_at INTEGER NOT NULL,
             PRIMARY KEY(user_id, launch_id)
         );",
    )?;
    let cutoff = (Utc::now() - Duration::days(1)).timestamp();
    tx.execute(
        "DELETE FROM accepted_webapp_submissions WHERE accepted_at < ?1;",
        params![cutoff],
    )?;
    for receipt in receipts {
        tx.execute(
            "INSERT INTO accepted_webapp_submissions(user_id,launch_id,payload_hash,accepted_at)
             VALUES(?1,?2,?3,?4)
             ON CONFLICT(user_id,launch_id) DO NOTHING;",
            params![
                receipt.user_id,
                receipt.launch_id,
                receipt.payload_hash,
                receipt.accepted_at_utc.timestamp(),
            ],
        )?;
    }
    Ok(())
}

fn ensure_database_ready_sync(
    path: &Path,
    initialized: &SyncMutex<HashSet<PathBuf>>,
) -> StorageResult<()> {
    let mut guard = initialized.lock();
    if guard.contains(path) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = open_rw_create(path, 30_000, true)?;
    configure_standard_connection(&conn)?;
    configure_wal_mode(&conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS source_sync_regions (
             region_id TEXT PRIMARY KEY,
             state_json TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS bot_state_meta (
             state_key TEXT PRIMARY KEY,
             last_update_id INTEGER NOT NULL,
             updated_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS user_preferences (
             user_key TEXT PRIMARY KEY,
             advanced_menu_enabled INTEGER NOT NULL,
             assistant_mode_enabled INTEGER NOT NULL DEFAULT 0,
             widgets_beta_enabled INTEGER NOT NULL DEFAULT 0,
             updated_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS setup_sessions (
             session_key TEXT PRIMARY KEY,
             user_id INTEGER NOT NULL,
             chat_id INTEGER NOT NULL,
             step INTEGER NOT NULL,
             region_id TEXT,
             city TEXT,
             street TEXT,
             house TEXT,
             street_catalog_key TEXT NOT NULL,
             house_catalog_key TEXT NOT NULL,
             house_filter_query TEXT NOT NULL,
             house_page_index INTEGER NOT NULL,
             house_keyboard_message_id INTEGER,
             await_channel_message_id INTEGER,
             setup_webapp_message_id INTEGER,
             setup_webapp_keyboard_shown INTEGER NOT NULL,
             setup_webapp_launch_id TEXT NOT NULL DEFAULT '',
             setup_webapp_launch_consumed INTEGER NOT NULL DEFAULT 0,
             setup_view_revision INTEGER NOT NULL DEFAULT 0,
             binding_shared_address_id INTEGER NOT NULL DEFAULT 0,
             manage_return_list_page INTEGER NOT NULL DEFAULT 0,
             group_only_setup INTEGER NOT NULL DEFAULT 0,
             setup_manual_group_key TEXT NOT NULL DEFAULT '',
             setup_suggested_group_key TEXT NOT NULL DEFAULT '',
             editing_subscription_id TEXT NOT NULL,
             editing_channel_chat_id TEXT NOT NULL,
             channel_link_code TEXT NOT NULL,
             updated_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS setup_session_list_items (
             session_key TEXT NOT NULL,
             list_type INTEGER NOT NULL,
             item_index INTEGER NOT NULL,
             item_value TEXT NOT NULL,
             PRIMARY KEY (session_key, list_type, item_index),
             FOREIGN KEY (session_key) REFERENCES setup_sessions(session_key) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS ix_setup_session_list_items_session
             ON setup_session_list_items(session_key, list_type);
         CREATE TABLE IF NOT EXISTS subscriptions (
             subscription_id TEXT PRIMARY KEY,
             channel_chat_id TEXT NOT NULL,
             message_thread_id INTEGER,
             message_thread_name TEXT,
             channel_display_name TEXT NOT NULL,
             owner_user_id INTEGER NOT NULL,
             region_id TEXT NOT NULL,
             city TEXT NOT NULL,
             street TEXT NOT NULL,
             house TEXT NOT NULL,
             address_label TEXT NOT NULL,
             group_key TEXT,
             group_label TEXT,
             manual_group_key TEXT,
             last_outage_info_text TEXT,
             notify_on_schedule_changes INTEGER NOT NULL,
             notify_on_outage_info_changes INTEGER NOT NULL,
             delete_old_message_on_schedule_update INTEGER NOT NULL DEFAULT 0,
             enabled INTEGER NOT NULL,
             created_at_utc TEXT NOT NULL,
             updated_at_utc TEXT NOT NULL,
             last_sync_error TEXT
         );
         CREATE TABLE IF NOT EXISTS subscription_day_messages (
             subscription_id TEXT NOT NULL,
             day_key TEXT NOT NULL,
             day_epoch INTEGER NOT NULL,
             message_id INTEGER NOT NULL,
             manual_reply_message_id INTEGER,
             content_hash TEXT NOT NULL,
             notification_hash TEXT NOT NULL,
             schedule_slots_summary TEXT NOT NULL DEFAULT '',
             pending_publish_operation_key TEXT,
             pending_publish_registered_at_utc TEXT,
             advance_no_outages_notification_hash TEXT,
             updated_at_utc TEXT NOT NULL,
             PRIMARY KEY (subscription_id, day_key),
             FOREIGN KEY (subscription_id) REFERENCES subscriptions(subscription_id) ON DELETE CASCADE
         );
         CREATE TABLE IF NOT EXISTS subscription_change_history (
             subscription_id TEXT NOT NULL,
             history_index INTEGER NOT NULL,
             timestamp_utc TEXT NOT NULL,
             group_changed INTEGER NOT NULL,
             schedule_changed INTEGER NOT NULL,
             outage_info_changed INTEGER NOT NULL,
             summary TEXT NOT NULL,
             PRIMARY KEY (subscription_id, history_index),
             FOREIGN KEY (subscription_id) REFERENCES subscriptions(subscription_id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS ix_subscription_change_history_subscription
             ON subscription_change_history(subscription_id);",
    )?;

    // Exact additive column migrations matching BotStateSqliteStore.cs:1379-1511
    ensure_column_exists(
        &conn,
        "bot_state_meta",
        "telegram_polling_stream_version",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "bot_state_meta",
        "finished_ahead_update_ids",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "user_preferences",
        "assistant_mode_enabled",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "user_preferences",
        "widgets_beta_enabled",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "user_preferences",
        "telegram_blocked_at_utc",
        "TEXT NULL",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "graphic_format",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "widget_content_json",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "image_template_identity",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "published_schedule_halves_json",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "setup_webapp_launch_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "setup_webapp_launch_consumed",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "setup_view_revision",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "binding_shared_address_id",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "manage_return_list_page",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "dtek_outage_emergency_only",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "notify_on_restoration_time_changes",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "reminder_minutes",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(&conn, "subscriptions", "reminder_configured_at_utc", "TEXT")?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "group_only_setup",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "setup_manual_group_key",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "setup_suggested_group_key",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "schedule_slots_summary",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "group_schedule_summaries_json",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "published_group_key",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "caption_hash",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "caption_frame",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "manual_reply_message_id",
        "INTEGER",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "pending_publish_operation_key",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "pending_publish_registered_at_utc",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "subscription_day_messages",
        "advance_no_outages_notification_hash",
        "TEXT",
    )?;
    ensure_column_exists(&conn, "subscriptions", "message_thread_name", "TEXT")?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "delete_old_message_on_schedule_update",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "post_appearance_settings_json",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "is_all_groups_subscription",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "last_owner_notified_sync_error",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "selected_line_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(&conn, "subscriptions", "last_confirmed_group_key", "TEXT")?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "last_confirmed_line_count",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "line_selection_needs_confirmation",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "setup_line_id",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "setup_line_label",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "setup_wizard_message_id",
        "INTEGER",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "use_chat_fallback_mode",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        &conn,
        "setup_sessions",
        "assistant_address_target",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column_exists(&conn, "setup_sessions", "assistant_funnel_id", "TEXT NULL")?;
    ensure_column_exists(&conn, "setup_sessions", "setup_attempt_id", "TEXT NULL")?;
    ensure_column_exists(&conn, "subscriptions", "setup_attempt_id", "TEXT NULL")?;
    crate::setup_attempts::init(&conn)?;
    ensure_column_exists(&conn, "subscriptions", "assistant_funnel_id", "TEXT NULL")?;
    ensure_column_exists(
        &conn,
        "subscriptions",
        "assistant_first_delivery_at_utc",
        "TEXT NULL",
    )?;
    ensure_column_exists(&conn, "setup_sessions", "webapp_preferences_json", "TEXT")?;
    ensure_column_exists(&conn, "setup_sessions", "content_hash", "TEXT")?;

    conn.execute_batch(
        "UPDATE subscription_day_messages
         SET advance_no_outages_notification_hash = 'advance-no-outages:' || notification_hash
         WHERE (advance_no_outages_notification_hash IS NULL OR trim(advance_no_outages_notification_hash) = '')
           AND notification_hash IS NOT NULL
           AND trim(notification_hash) <> '';",
    )?;

    guard.insert(path.to_path_buf());
    Ok(())
}

// =============================================================================
// CamelCase Wire Adapters (100% C# LegacyStateJsonOptions / StateJsonOptions parity)
// =============================================================================

impl From<&PostAppearanceSettings> for PostAppearanceSettingsDto {
    fn from(s: &PostAppearanceSettings) -> Self {
        let mut settings = Self {
            image_template_id: s.image_template_id.clone(),
            custom_image_template_html: s.custom_image_template_html.clone(),
            show_schedule_changes: s.show_schedule_changes,
            change_frame: s.change_frame,
            show_change_intervals: s.show_change_intervals,
            quiet_hours_enabled: s.quiet_hours_enabled,
            emergency_sound_enabled: s.emergency_sound_enabled,
            emergency_delete_minutes: s.emergency_delete_minutes,
            selected_group_keys: s.selected_group_keys.clone(),
            quiet_hours_start: s.quiet_hours_start,
            quiet_hours_end: s.quiet_hours_end,
            quiet_hours_ranges: s.quiet_hours_ranges.clone(),
            show_date_line: s.show_date_line,
            show_address_line: s.show_address_line,
            show_group_line: s.show_group_line,
            show_outage_times_lines: s.show_outage_times_lines,
            show_outage_info_line: s.show_outage_info_line,
            show_update_time_line: s.show_update_time_line,
            show_weekday: s.show_weekday,
            show_outage_duration: s.show_outage_duration,
            show_total_outage_hours: s.show_total_outage_hours,
            multiline_intervals: s.multiline_intervals,
            blank_line_between_sections: s.blank_line_between_sections,
            date_prefix: s.date_prefix.clone(),
            address_prefix: s.address_prefix.clone(),
            group_prefix: s.group_prefix.clone(),
            outage_prefix: s.outage_prefix.clone(),
            possible_prefix: s.possible_prefix.clone(),
            info_prefix: s.info_prefix.clone(),
            update_time_prefix: s.update_time_prefix.clone(),
            no_outage_prefix: s.no_outage_prefix.clone(),
            no_data_prefix: s.no_data_prefix.clone(),
            total_outage_prefix: s.total_outage_prefix.clone(),
            custom_address_text: s.custom_address_text.clone(),
            header_text: s.header_text.clone(),
            footer_text: s.footer_text.clone(),
        };
        settings.sync_quiet_hours_legacy();
        settings
    }
}

impl From<PostAppearanceSettingsDto> for PostAppearanceSettings {
    fn from(d: PostAppearanceSettingsDto) -> Self {
        let mut settings = Self {
            image_template_id: d.image_template_id,
            custom_image_template_html: d.custom_image_template_html,
            show_schedule_changes: d.show_schedule_changes,
            change_frame: d.change_frame,
            show_change_intervals: d.show_change_intervals,
            quiet_hours_enabled: d.quiet_hours_enabled,
            emergency_sound_enabled: d.emergency_sound_enabled,
            emergency_delete_minutes: d.emergency_delete_minutes,
            selected_group_keys: d.selected_group_keys,
            quiet_hours_start: d.quiet_hours_start,
            quiet_hours_end: d.quiet_hours_end,
            quiet_hours_ranges: d.quiet_hours_ranges,
            show_date_line: d.show_date_line,
            show_address_line: d.show_address_line,
            show_group_line: d.show_group_line,
            show_outage_times_lines: d.show_outage_times_lines,
            show_outage_info_line: d.show_outage_info_line,
            show_update_time_line: d.show_update_time_line,
            show_weekday: d.show_weekday,
            show_outage_duration: d.show_outage_duration,
            show_total_outage_hours: d.show_total_outage_hours,
            multiline_intervals: d.multiline_intervals,
            blank_line_between_sections: d.blank_line_between_sections,
            date_prefix: d.date_prefix,
            address_prefix: d.address_prefix,
            group_prefix: d.group_prefix,
            outage_prefix: d.outage_prefix,
            possible_prefix: d.possible_prefix,
            info_prefix: d.info_prefix,
            update_time_prefix: d.update_time_prefix,
            no_outage_prefix: d.no_outage_prefix,
            no_data_prefix: d.no_data_prefix,
            total_outage_prefix: d.total_outage_prefix,
            custom_address_text: d.custom_address_text,
            header_text: d.header_text,
            footer_text: d.footer_text,
        };
        settings.sync_quiet_hours_legacy();
        settings
    }
}

fn default_chat_dest() -> String {
    "chat".to_owned()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SetupWebAppPreferencesCamel {
    #[serde(default = "default_chat_dest")]
    destination: String,
    #[serde(default = "default_true")]
    notify_on_schedule_changes: bool,
    notify_on_outage_info_changes: bool,
    dtek_outage_emergency_only: Option<bool>,
    reminder_minutes: i32,
    delete_old_message_on_schedule_update: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    show_address_line: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_address_text: Option<String>,
    pending_private_setup_fingerprint: Option<String>,
}

impl Default for SetupWebAppPreferencesCamel {
    fn default() -> Self {
        Self {
            destination: default_chat_dest(),
            notify_on_schedule_changes: true,
            notify_on_outage_info_changes: false,
            dtek_outage_emergency_only: None,
            reminder_minutes: 0,
            delete_old_message_on_schedule_update: false,
            show_address_line: None,
            custom_address_text: None,
            pending_private_setup_fingerprint: None,
        }
    }
}

impl From<&SetupWebAppPreferences> for SetupWebAppPreferencesCamel {
    fn from(p: &SetupWebAppPreferences) -> Self {
        Self {
            destination: p.destination.clone(),
            notify_on_schedule_changes: p.notify_on_schedule_changes,
            notify_on_outage_info_changes: p.notify_on_outage_info_changes,
            dtek_outage_emergency_only: p.dtek_outage_emergency_only,
            reminder_minutes: p.reminder_minutes,
            delete_old_message_on_schedule_update: p.delete_old_message_on_schedule_update,
            show_address_line: p.show_address_line,
            custom_address_text: p.custom_address_text.clone(),
            pending_private_setup_fingerprint: p.pending_private_setup_fingerprint.clone(),
        }
    }
}

impl From<SetupWebAppPreferencesCamel> for SetupWebAppPreferences {
    fn from(c: SetupWebAppPreferencesCamel) -> Self {
        Self {
            destination: c.destination,
            notify_on_schedule_changes: c.notify_on_schedule_changes,
            notify_on_outage_info_changes: c.notify_on_outage_info_changes,
            dtek_outage_emergency_only: c.dtek_outage_emergency_only,
            reminder_minutes: c.reminder_minutes,
            delete_old_message_on_schedule_update: c.delete_old_message_on_schedule_update,
            show_address_line: c.show_address_line,
            custom_address_text: c.custom_address_text,
            pending_private_setup_fingerprint: c.pending_private_setup_fingerprint,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SourceSyncAlertStateCamel {
    is_recovery: bool,
    error: String,
    subscription_count: i32,
    created_at_utc: Option<DateTime<Utc>>,
    message: Option<String>,
    recipients_initialized: bool,
    pending_admin_user_ids: Vec<i64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SourceSyncRegionStateCamel {
    is_unavailable: bool,
    unavailable_since_utc: Option<DateTime<Utc>>,
    last_error: Option<String>,
    last_status_note: Option<String>,
    last_status_at_utc: Option<DateTime<Utc>>,
    last_status_subscription_count: i32,
    failing_subscription_ids: BTreeSet<String>,
    affected_subscription_ids: BTreeSet<String>,
    pending_alerts: Vec<SourceSyncAlertStateCamel>,
}

impl From<&SourceSyncRegionState> for SourceSyncRegionStateCamel {
    fn from(r: &SourceSyncRegionState) -> Self {
        Self {
            is_unavailable: r.is_unavailable,
            unavailable_since_utc: r.unavailable_since_utc,
            last_error: r.last_error.clone(),
            last_status_note: r.last_status_note.clone(),
            last_status_at_utc: r.last_status_at_utc,
            last_status_subscription_count: r.last_status_subscription_count,
            failing_subscription_ids: r.failing_subscription_ids.clone(),
            affected_subscription_ids: r.affected_subscription_ids.clone(),
            pending_alerts: r
                .pending_alerts
                .iter()
                .map(|a| SourceSyncAlertStateCamel {
                    is_recovery: a.is_recovery,
                    error: a.error.clone(),
                    subscription_count: a.subscription_count,
                    created_at_utc: a.created_at_utc,
                    message: a.message.clone(),
                    recipients_initialized: a.recipients_initialized,
                    pending_admin_user_ids: a.pending_admin_user_ids.clone(),
                })
                .collect(),
        }
    }
}

impl From<SourceSyncRegionStateCamel> for SourceSyncRegionState {
    fn from(c: SourceSyncRegionStateCamel) -> Self {
        Self {
            is_unavailable: c.is_unavailable,
            unavailable_since_utc: c.unavailable_since_utc,
            last_error: c.last_error,
            last_status_note: c.last_status_note,
            last_status_at_utc: c.last_status_at_utc,
            last_status_subscription_count: c.last_status_subscription_count,
            failing_subscription_ids: c.failing_subscription_ids,
            affected_subscription_ids: c.affected_subscription_ids,
            pending_alerts: c
                .pending_alerts
                .into_iter()
                .map(|a| SourceSyncAlertState {
                    is_recovery: a.is_recovery,
                    error: a.error,
                    subscription_count: a.subscription_count,
                    created_at_utc: a.created_at_utc,
                    message: a.message,
                    recipients_initialized: a.recipients_initialized,
                    pending_admin_user_ids: a.pending_admin_user_ids,
                })
                .collect(),
        }
    }
}

/// CamelCase wire struct matching C# `SetupSessionContentHash` (`LegacyStateJsonOptions`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SetupSessionHashWire<'a> {
    user_id: i64,
    chat_id: i64,
    step: i32,
    region_id: Option<&'a str>,
    city: Option<&'a str>,
    street: Option<&'a str>,
    house: Option<&'a str>,
    city_candidates: &'a [String],
    street_candidates: &'a [String],
    house_candidates: &'a [String],
    group_candidates: &'a [String],
    city_catalog: &'a [String],
    street_catalog: &'a [String],
    street_catalog_key: &'a str,
    house_catalog: &'a [String],
    house_catalog_key: &'a str,
    house_filter_query: &'a str,
    house_page_index: i32,
    house_keyboard_message_id: Option<i32>,
    setup_wizard_message_id: Option<i32>,
    await_channel_message_id: Option<i32>,
    setup_web_app_message_id: Option<i32>,
    setup_web_app_keyboard_shown: bool,
    setup_web_app_launch_id: &'a str,
    setup_web_app_launch_consumed: bool,
    setup_view_revision: i64,
    use_chat_fallback_mode: bool,
    assistant_address_target: &'a str,
    assistant_funnel_id: Option<&'a str>,
    web_app_preferences: Option<SetupWebAppPreferencesCamel>,
    group_only_setup: bool,
    setup_manual_group_key: &'a str,
    setup_suggested_group_key: &'a str,
    setup_line_id: &'a str,
    setup_line_label: &'a str,
    editing_subscription_id: &'a str,
    editing_channel_chat_id: &'a str,
    #[serde(skip_serializing_if = "is_zero_i64")]
    binding_shared_address_id: i64,
    manage_return_list_page: i32,
    channel_link_code: &'a str,
    updated_at_utc: DateTime<Utc>,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

impl<'a> From<&'a SetupSessionState> for SetupSessionHashWire<'a> {
    fn from(s: &'a SetupSessionState) -> Self {
        Self {
            user_id: s.user_id,
            chat_id: s.chat_id,
            step: s.step.as_i32(),
            region_id: s.region_id.as_deref(),
            city: s.city.as_deref(),
            street: s.street.as_deref(),
            house: s.house.as_deref(),
            city_candidates: &s.city_candidates,
            street_candidates: &s.street_candidates,
            house_candidates: &s.house_candidates,
            group_candidates: &s.group_candidates,
            city_catalog: &s.city_catalog,
            street_catalog: &s.street_catalog,
            street_catalog_key: &s.street_catalog_key,
            house_catalog: &s.house_catalog,
            house_catalog_key: &s.house_catalog_key,
            house_filter_query: &s.house_filter_query,
            house_page_index: s.house_page_index,
            house_keyboard_message_id: s.house_keyboard_message_id,
            setup_wizard_message_id: s.setup_wizard_message_id,
            await_channel_message_id: s.await_channel_message_id,
            setup_web_app_message_id: s.setup_web_app_message_id,
            setup_web_app_keyboard_shown: s.setup_web_app_keyboard_shown,
            setup_web_app_launch_id: &s.setup_web_app_launch_id,
            setup_web_app_launch_consumed: s.setup_web_app_launch_consumed,
            setup_view_revision: s.setup_view_revision,
            use_chat_fallback_mode: s.use_chat_fallback_mode,
            assistant_address_target: &s.assistant_address_target,
            assistant_funnel_id: s.assistant_funnel_id.as_deref(),
            web_app_preferences: s
                .web_app_preferences
                .as_ref()
                .map(SetupWebAppPreferencesCamel::from),
            group_only_setup: s.group_only_setup,
            setup_manual_group_key: &s.setup_manual_group_key,
            setup_suggested_group_key: &s.setup_suggested_group_key,
            setup_line_id: &s.setup_line_id,
            setup_line_label: &s.setup_line_label,
            editing_subscription_id: &s.editing_subscription_id,
            editing_channel_chat_id: &s.editing_channel_chat_id,
            binding_shared_address_id: s.binding_shared_address_id,
            manage_return_list_page: s.manage_return_list_page,
            channel_link_code: &s.channel_link_code,
            updated_at_utc: s.updated_at_utc,
        }
    }
}

/// CamelCase legacy `BotPersistentState` reader (for `bot_state` snapshot table & `telegram-channel-outage-bot-state.json`).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LegacyUserPreferencesCamel {
    advanced_menu_enabled: bool,
    assistant_mode_enabled: bool,
    widgets_beta_enabled: bool,
    telegram_blocked_at_utc: Option<DateTime<Utc>>,
    updated_at_utc: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LegacySetupSessionCamel {
    user_id: i64,
    chat_id: i64,
    step: SetupStep,
    region_id: Option<String>,
    city: Option<String>,
    street: Option<String>,
    house: Option<String>,
    city_candidates: Vec<String>,
    street_candidates: Vec<String>,
    house_candidates: Vec<String>,
    group_candidates: Vec<String>,
    city_catalog: Vec<String>,
    street_catalog: Vec<String>,
    street_catalog_key: String,
    house_catalog: Vec<String>,
    house_catalog_key: String,
    house_filter_query: String,
    house_page_index: i32,
    house_keyboard_message_id: Option<i32>,
    setup_wizard_message_id: Option<i32>,
    await_channel_message_id: Option<i32>,
    setup_web_app_message_id: Option<i32>,
    setup_web_app_keyboard_shown: bool,
    setup_web_app_launch_id: String,
    setup_web_app_launch_consumed: bool,
    setup_view_revision: i64,
    use_chat_fallback_mode: bool,
    assistant_address_target: String,
    assistant_funnel_id: Option<String>,
    web_app_preferences: Option<SetupWebAppPreferencesCamel>,
    group_only_setup: bool,
    setup_manual_group_key: String,
    setup_suggested_group_key: String,
    setup_line_id: String,
    setup_line_label: String,
    editing_subscription_id: String,
    editing_channel_chat_id: String,
    binding_shared_address_id: i64,
    manage_return_list_page: i32,
    channel_link_code: String,
    updated_at_utc: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LegacyDayMessageCamel {
    image_template_identity: String,
    day_epoch: i64,
    message_id: i32,
    manual_reply_message_id: Option<i32>,
    content_hash: String,
    notification_hash: String,
    schedule_slots_summary: String,
    group_schedule_summaries_json: String,
    published_schedule_halves_json: String,
    published_group_key: String,
    caption_hash: String,
    caption_frame: String,
    pending_publish_operation_key: Option<String>,
    pending_publish_registered_at_utc: Option<DateTime<Utc>>,
    advance_no_outages_notification_hash: Option<String>,
    updated_at_utc: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LegacyChangeHistoryCamel {
    timestamp_utc: Option<DateTime<Utc>>,
    group_changed: bool,
    schedule_changed: bool,
    outage_info_changed: bool,
    summary: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LegacySubscriptionCamel {
    assistant_funnel_id: Option<String>,
    assistant_first_delivery_at_utc: Option<DateTime<Utc>>,
    subscription_id: String,
    channel_chat_id: String,
    message_thread_id: Option<i32>,
    message_thread_name: Option<String>,
    channel_display_name: String,
    owner_user_id: i64,
    region_id: String,
    city: String,
    street: String,
    house: String,
    address_label: String,
    group_key: Option<String>,
    group_label: Option<String>,
    manual_group_key: Option<String>,
    selected_line_id: String,
    last_confirmed_group_key: Option<String>,
    last_confirmed_line_count: i32,
    line_selection_needs_confirmation: bool,
    is_all_groups_subscription: bool,
    last_outage_info_text: Option<String>,
    last_outage_info_change_key: Option<String>,
    #[serde(default = "default_true")]
    notify_on_schedule_changes: bool,
    notify_on_outage_info_changes: bool,
    dtek_outage_emergency_only: bool,
    #[serde(default = "default_true")]
    notify_on_restoration_time_changes: bool,
    reminder_minutes: i32,
    reminder_configured_at_utc: Option<DateTime<Utc>>,
    delete_old_message_on_schedule_update: bool,
    #[serde(default = "default_true")]
    enabled: bool,
    created_at_utc: Option<DateTime<Utc>>,
    updated_at_utc: Option<DateTime<Utc>>,
    last_sync_error: Option<String>,
    last_owner_notified_sync_error: Option<String>,
    post_appearance_settings: Option<PostAppearanceSettingsDto>,
    day_messages: BTreeMap<String, LegacyDayMessageCamel>,
    change_history: Vec<LegacyChangeHistoryCamel>,
}

impl Default for LegacySubscriptionCamel {
    fn default() -> Self {
        Self {
            assistant_funnel_id: None,
            assistant_first_delivery_at_utc: None,
            subscription_id: String::new(),
            channel_chat_id: String::new(),
            message_thread_id: None,
            message_thread_name: None,
            channel_display_name: String::new(),
            owner_user_id: 0,
            region_id: String::new(),
            city: String::new(),
            street: String::new(),
            house: String::new(),
            address_label: String::new(),
            group_key: None,
            group_label: None,
            manual_group_key: None,
            selected_line_id: String::new(),
            last_confirmed_group_key: None,
            last_confirmed_line_count: 0,
            line_selection_needs_confirmation: false,
            is_all_groups_subscription: false,
            last_outage_info_text: None,
            last_outage_info_change_key: None,
            notify_on_schedule_changes: true,
            notify_on_outage_info_changes: false,
            dtek_outage_emergency_only: false,
            notify_on_restoration_time_changes: true,
            reminder_minutes: 0,
            reminder_configured_at_utc: None,
            delete_old_message_on_schedule_update: false,
            enabled: true,
            created_at_utc: None,
            updated_at_utc: None,
            last_sync_error: None,
            last_owner_notified_sync_error: None,
            post_appearance_settings: None,
            day_messages: BTreeMap::new(),
            change_history: Vec::new(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LegacyBotPersistentStateCamel {
    last_update_id: i64,
    telegram_polling_stream_version: i32,
    user_preferences: HashMap<String, LegacyUserPreferencesCamel>,
    setup_sessions: HashMap<String, LegacySetupSessionCamel>,
    subscriptions: HashMap<String, LegacySubscriptionCamel>,
    source_sync_regions: HashMap<String, SourceSyncRegionStateCamel>,
}

fn deserialize_legacy_state_json(raw: &str) -> Option<BotPersistentState> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    // Detect PascalCase vs camelCase root keys so both legacy C# camelCase JSON and PascalCase JSON work!
    let looks_pascal = obj.contains_key("LastUpdateId")
        || obj.contains_key("Subscriptions")
        || obj.contains_key("UserPreferences")
        || obj.contains_key("SetupSessions");
    if looks_pascal {
        let mut state = serde_json::from_value::<BotPersistentState>(val).ok()?;
        for settings in state
            .subscriptions
            .values_mut()
            .filter_map(|sub| sub.post_appearance_settings.as_mut())
        {
            settings.sync_quiet_hours_legacy();
        }
        return Some(state);
    }
    let camel = serde_json::from_value::<LegacyBotPersistentStateCamel>(val).ok()?;
    let now = Utc::now();
    let mut state = BotPersistentState {
        last_update_id: camel.last_update_id,
        telegram_polling_stream_version: camel.telegram_polling_stream_version,
        ..BotPersistentState::default()
    };
    for (k, v) in camel.user_preferences {
        state.user_preferences.insert(
            k,
            UserPreferencesState {
                advanced_menu_enabled: v.advanced_menu_enabled,
                assistant_mode_enabled: v.assistant_mode_enabled,
                widgets_beta_enabled: v.widgets_beta_enabled,
                telegram_blocked_at_utc: v.telegram_blocked_at_utc,
                updated_at_utc: v.updated_at_utc.unwrap_or(now),
            },
        );
    }
    for (k, s) in camel.setup_sessions {
        state.setup_sessions.insert(
            k,
            SetupSessionState {
                setup_attempt: None,
                user_id: s.user_id,
                chat_id: s.chat_id,
                step: s.step,
                region_id: s.region_id,
                city: s.city,
                street: s.street,
                house: s.house,
                city_candidates: s.city_candidates,
                street_candidates: s.street_candidates,
                house_candidates: s.house_candidates,
                group_candidates: s.group_candidates,
                city_catalog: s.city_catalog,
                street_catalog: s.street_catalog,
                street_catalog_key: s.street_catalog_key,
                house_catalog: s.house_catalog,
                house_catalog_key: s.house_catalog_key,
                house_filter_query: s.house_filter_query,
                house_page_index: s.house_page_index,
                house_keyboard_message_id: s.house_keyboard_message_id,
                setup_wizard_message_id: s.setup_wizard_message_id,
                await_channel_message_id: s.await_channel_message_id,
                setup_web_app_message_id: s.setup_web_app_message_id,
                setup_web_app_keyboard_shown: s.setup_web_app_keyboard_shown,
                setup_web_app_launch_id: s.setup_web_app_launch_id,
                setup_web_app_launch_consumed: s.setup_web_app_launch_consumed,
                setup_view_revision: s.setup_view_revision,
                use_chat_fallback_mode: s.use_chat_fallback_mode,
                assistant_address_target: s.assistant_address_target,
                assistant_funnel_id: s.assistant_funnel_id,
                web_app_preferences: s.web_app_preferences.map(SetupWebAppPreferences::from),
                group_only_setup: s.group_only_setup,
                setup_manual_group_key: s.setup_manual_group_key,
                setup_suggested_group_key: s.setup_suggested_group_key,
                setup_line_id: s.setup_line_id,
                setup_line_label: s.setup_line_label,
                editing_subscription_id: s.editing_subscription_id,
                editing_channel_chat_id: s.editing_channel_chat_id,
                binding_shared_address_id: s.binding_shared_address_id,
                manage_return_list_page: s.manage_return_list_page,
                channel_link_code: s.channel_link_code,
                updated_at_utc: s.updated_at_utc.unwrap_or(now),
            },
        );
    }
    for (k, sub) in camel.subscriptions {
        let mut day_messages = BTreeMap::new();
        for (dk, dm) in sub.day_messages {
            day_messages.insert(
                dk,
                DayMessageState {
                    image_template_identity: dm.image_template_identity,
                    day_epoch: dm.day_epoch,
                    message_id: dm.message_id,
                    manual_reply_message_id: dm.manual_reply_message_id,
                    content_hash: dm.content_hash,
                    notification_hash: dm.notification_hash,
                    schedule_slots_summary: dm.schedule_slots_summary,
                    group_schedule_summaries_json: dm.group_schedule_summaries_json,
                    published_schedule_halves_json: dm.published_schedule_halves_json,
                    published_group_key: dm.published_group_key,
                    caption_hash: dm.caption_hash,
                    caption_frame: dm.caption_frame,
                    pending_publish_operation_key: dm.pending_publish_operation_key,
                    pending_publish_registered_at_utc: dm.pending_publish_registered_at_utc,
                    advance_no_outages_notification_hash: dm.advance_no_outages_notification_hash,
                    updated_at_utc: dm.updated_at_utc.unwrap_or(now),
                },
            );
        }
        let change_history = sub
            .change_history
            .into_iter()
            .map(|h| SubscriptionChangeHistoryItem {
                timestamp_utc: h.timestamp_utc.unwrap_or(now),
                group_changed: h.group_changed,
                schedule_changed: h.schedule_changed,
                outage_info_changed: h.outage_info_changed,
                summary: h.summary,
            })
            .collect();
        state.subscriptions.insert(
            k,
            ChannelSubscriptionState {
                setup_attempt: None,
                assistant_funnel_id: sub.assistant_funnel_id,
                assistant_first_delivery_at_utc: sub.assistant_first_delivery_at_utc,
                subscription_id: sub.subscription_id,
                channel_chat_id: sub.channel_chat_id,
                message_thread_id: sub.message_thread_id,
                message_thread_name: sub.message_thread_name,
                channel_display_name: sub.channel_display_name,
                owner_user_id: sub.owner_user_id,
                region_id: sub.region_id,
                city: sub.city,
                street: sub.street,
                house: sub.house,
                address_label: sub.address_label,
                group_key: sub.group_key,
                group_label: sub.group_label,
                manual_group_key: sub.manual_group_key,
                selected_line_id: sub.selected_line_id,
                last_confirmed_group_key: sub.last_confirmed_group_key,
                last_confirmed_line_count: sub.last_confirmed_line_count,
                line_selection_needs_confirmation: sub.line_selection_needs_confirmation,
                is_all_groups_subscription: sub.is_all_groups_subscription,
                last_outage_info_text: sub.last_outage_info_text,
                last_outage_info_change_key: sub.last_outage_info_change_key,
                notify_on_schedule_changes: sub.notify_on_schedule_changes,
                notify_on_outage_info_changes: sub.notify_on_outage_info_changes,
                dtek_outage_emergency_only: sub.dtek_outage_emergency_only,
                notify_on_restoration_time_changes: sub.notify_on_restoration_time_changes,
                reminder_minutes: ChannelSubscriptionState::normalize_reminder_minutes(
                    sub.reminder_minutes,
                ),
                reminder_configured_at_utc: sub.reminder_configured_at_utc,
                delete_old_message_on_schedule_update: sub.delete_old_message_on_schedule_update,
                enabled: sub.enabled,
                created_at_utc: sub.created_at_utc.unwrap_or(now),
                updated_at_utc: sub.updated_at_utc.unwrap_or(now),
                last_sync_error: sub.last_sync_error,
                last_owner_notified_sync_error: sub.last_owner_notified_sync_error,
                post_appearance_settings: sub
                    .post_appearance_settings
                    .map(PostAppearanceSettings::from),
                day_messages,
                change_history,
            },
        );
    }
    for (k, r) in camel.source_sync_regions {
        state
            .source_sync_regions
            .insert(k, SourceSyncRegionState::from(r));
    }
    Some(state)
}

fn try_deserialize_post_appearance(json: &str) -> Option<PostAppearanceSettings> {
    if json.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<PostAppearanceSettingsDto>(json)
        .ok()
        .map(PostAppearanceSettings::from)
}

fn try_deserialize_setup_webapp_prefs(json: &str) -> Option<SetupWebAppPreferences> {
    if json.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<SetupWebAppPreferencesCamel>(json)
        .ok()
        .map(SetupWebAppPreferences::from)
}

fn try_deserialize_source_sync_region(json: &str) -> Option<SourceSyncRegionState> {
    if json.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<SourceSyncRegionStateCamel>(json)
        .ok()
        .map(SourceSyncRegionState::from)
}

fn setup_list_by_type(
    session: &mut SetupSessionState,
    list_type: i32,
) -> Option<&mut Vec<String>> {
    match list_type {
        LIST_TYPE_CITY_CANDIDATES => Some(&mut session.city_candidates),
        LIST_TYPE_STREET_CANDIDATES => Some(&mut session.street_candidates),
        LIST_TYPE_HOUSE_CANDIDATES => Some(&mut session.house_candidates),
        LIST_TYPE_GROUP_CANDIDATES => Some(&mut session.group_candidates),
        LIST_TYPE_CITY_CATALOG => Some(&mut session.city_catalog),
        LIST_TYPE_STREET_CATALOG => Some(&mut session.street_catalog),
        LIST_TYPE_HOUSE_CATALOG => Some(&mut session.house_catalog),
        _ => None,
    }
}

fn upsert_subscription_day_message(
    tx: &Transaction<'_>,
    sub_id: &str,
    day_key: &str,
    dm: &DayMessageState,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO subscription_day_messages (
             subscription_id, day_key, day_epoch, message_id, manual_reply_message_id,
             content_hash, notification_hash, schedule_slots_summary,
             pending_publish_operation_key, pending_publish_registered_at_utc,
             advance_no_outages_notification_hash, updated_at_utc,
             group_schedule_summaries_json, published_group_key, caption_hash,
             caption_frame, graphic_format, widget_content_json,
             image_template_identity, published_schedule_halves_json
         ) VALUES (
             ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,0,'',?17,?18
         )
         ON CONFLICT(subscription_id, day_key) DO UPDATE SET
             day_epoch = excluded.day_epoch,
             message_id = excluded.message_id,
             manual_reply_message_id = excluded.manual_reply_message_id,
             content_hash = excluded.content_hash,
             notification_hash = excluded.notification_hash,
             schedule_slots_summary = excluded.schedule_slots_summary,
             group_schedule_summaries_json = excluded.group_schedule_summaries_json,
             published_group_key = excluded.published_group_key,
             caption_hash = excluded.caption_hash,
             caption_frame = excluded.caption_frame,
             image_template_identity = excluded.image_template_identity,
             published_schedule_halves_json = excluded.published_schedule_halves_json,
             pending_publish_operation_key = excluded.pending_publish_operation_key,
             pending_publish_registered_at_utc = excluded.pending_publish_registered_at_utc,
             advance_no_outages_notification_hash = excluded.advance_no_outages_notification_hash,
             updated_at_utc = excluded.updated_at_utc;",
        params![
            sub_id,
            day_key,
            dm.day_epoch,
            dm.message_id,
            dm.manual_reply_message_id,
            dm.content_hash,
            dm.notification_hash,
            dm.schedule_slots_summary,
            dm.pending_publish_operation_key,
            dm.pending_publish_registered_at_utc
                .map(format_dotnet_offset_o),
            dm.advance_no_outages_notification_hash,
            format_dotnet_offset_o(dm.updated_at_utc),
            dm.group_schedule_summaries_json,
            dm.published_group_key,
            dm.caption_hash,
            dm.caption_frame,
            dm.image_template_identity,
            dm.published_schedule_halves_json,
        ],
    )?;
    Ok(())
}

fn format_update_ids(ids: &BTreeSet<i64>) -> String {
    let mut out = String::new();
    for (idx, id) in ids.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&id.to_string());
    }
    out
}

fn parse_update_ids(raw: &str) -> BTreeSet<i64> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<i64>().ok())
        .filter(|&id| id > 0)
        .collect()
}

fn read_bool(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<bool> {
    let val: Option<i64> = row.get(idx)?;
    Ok(val.unwrap_or(0) != 0)
}

fn bool_i64(b: bool) -> i64 {
    if b {
        1
    } else {
        0
    }
}
