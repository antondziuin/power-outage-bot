//! Concrete SQLite adapters implementing [`BotStateStorePort`], [`DataApiStateStorePort`],
//! and [`OperationalStoresPort`] over `dtek-storage`.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use dtek_core::models::{
    BotDataApiBinding, BotDataApiBindingCutoverState, BotDataApiBindingParity,
    BotDataApiBootstrapCheckpoint, BotDataApiBootstrapPhase, BotDataApiStatusClaim,
    BotDataApiTelegramTransition, BotPersistentState, ChannelSubscriptionState, DayMessageState,
    HouseOutageNotificationClaim, HouseOutageObservation, HouseOutageTargetReservationResult,
    ResolvedAddressScheduleAddressStat, ResolvedAddressScheduleEntry,
    ResolvedAddressScheduleSubscriptionStat, ScheduleDeliveryMetric,
    ScheduleDeliveryRecipientSnapshot, ScheduleReminderClaim, ScheduleReminderOccurrence,
};
use dtek_storage::dotnet_compat::{canonical_bootstrap_api_url, format_dotnet_utc_o};
use dtek_storage::{
    BotDataApiStateStore, BotStateSqliteStore, CommunityForumConfig, CommunityForumStore,
    DataApiChangeCursor as StorageChangeCursor, DataApiChangeHint as StorageChangeHint,
    DataApiChangeJob as StorageChangeJob, DataApiChangePage as StorageChangePage,
    HouseOutageNotificationStore, HouseOutageObserveRequest, InteractiveSyncEnqueueResult,
    InteractiveSyncJob as StorageInteractiveSyncJob, InteractiveSyncQueueStore,
    PostAppearanceLaunchRequest, PostAppearanceWebAppLaunchStore,
    ResolvedAddressScheduleSqliteStore, RetentionBatchOptions, SaveBindingReadinessRequest,
    ScheduleDeliveryMetricsStore, ScheduleReminderStore, StorageError,
    TelegramWebAppSubmissionStore, TemplateEditorGrantStore,
};
use rusqlite::{params, Connection, TransactionBehavior};
use uuid::Uuid;

use crate::adapters::CancelOnDrop;
use crate::error::{BotLogicError, BotResult};
use crate::ports::{
    BotStateStorePort, DataApiChangeCursor, DataApiChangeJob, DataApiChangePage,
    DataApiStateStorePort, InteractiveSyncEnqueueOutcome, InteractiveSyncJob,
    ObserveReferenceScheduleRequest, OperationalStoresPort, PostAppearanceLaunchRow,
    ReferenceScheduleNoticeClaim, RetentionPruneBatchResult, TemplateEditorGrantRow,
    WebAppSubmissionRow,
};

fn map_storage_err(err: StorageError) -> BotLogicError {
    match err {
        StorageError::Cancelled => BotLogicError::Cancelled,
        StorageError::InvalidArgument(msg) => BotLogicError::InvalidInput(msg),
        other => BotLogicError::Storage(other.to_string()),
    }
}

async fn run_sqlite_blocking<T, F>(f: F) -> BotResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> BotResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|err| BotLogicError::Storage(format!("SQLite worker task failed: {err}")))?
}

fn open_rw_sqlite(path: &Path, busy_timeout_ms: i64, foreign_keys: bool) -> BotResult<Connection> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| {
                BotLogicError::Storage(format!(
                    "Failed to create SQLite parent directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
    }
    let conn = Connection::open(path).map_err(|err| {
        BotLogicError::Storage(format!(
            "Failed to open SQLite database {}: {err}",
            path.display()
        ))
    })?;
    let fk = if foreign_keys { "ON" } else { "OFF" };
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout={busy_timeout_ms}; PRAGMA foreign_keys={fk};"
    ))
    .map_err(|err| BotLogicError::Storage(format!("Failed to configure SQLite pragmas: {err}")))?;
    Ok(conn)
}

/// Adapter wrapping [`BotStateSqliteStore`] for [`BotStateStorePort`].
#[derive(Debug, Clone, Default)]
pub struct SqliteBotStateStoreAdapter {
    store: BotStateSqliteStore,
}

impl SqliteBotStateStoreAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            store: BotStateSqliteStore::new(),
        }
    }

    #[must_use]
    pub fn with_store(store: BotStateSqliteStore) -> Self {
        Self { store }
    }

    #[must_use]
    pub fn inner(&self) -> &BotStateSqliteStore {
        &self.store
    }

    /// Loads state from SQLite or performs the one-time migration from a legacy JSON file.
    pub async fn load_or_migrate_legacy_json(
        &self,
        db_path: &Path,
        legacy_json_path: &Path,
    ) -> BotResult<Option<BotPersistentState>> {
        self.store
            .load_or_migrate_legacy_json(db_path, legacy_json_path)
            .await
            .map_err(map_storage_err)
    }

    /// Saves a single day row while keeping `BotStateSqliteStore`'s internal diff cache synchronized.
    pub async fn save_subscription_day(
        &self,
        db_path: &Path,
        subscription: &ChannelSubscriptionState,
        day_key: &str,
    ) -> BotResult<()> {
        let Some(day_state) = subscription.day_messages.get(day_key) else {
            return Err(BotLogicError::InvalidInput(
                "The publication day is no longer available.".to_owned(),
            ));
        };
        <Self as BotStateStorePort>::save_publication_day(
            self,
            db_path,
            &subscription.subscription_id,
            day_key,
            day_state,
        )
        .await
    }

    /// Saves bot state atomically with an optional Data API Telegram blocked/active transition.
    pub async fn save_state_with_transition(
        &self,
        db_path: &Path,
        state: &BotPersistentState,
        transition: Option<BotDataApiTelegramTransition>,
    ) -> BotResult<()> {
        self.store
            .save_state(db_path, state, transition)
            .await
            .map_err(map_storage_err)
    }
}

#[async_trait]
impl BotStateStorePort for SqliteBotStateStoreAdapter {
    async fn try_load_state(&self, db_path: &Path) -> BotResult<Option<BotPersistentState>> {
        self.store
            .try_load_state(db_path)
            .await
            .map_err(map_storage_err)
    }

    async fn save_state(&self, db_path: &Path, state: &BotPersistentState) -> BotResult<()> {
        self.store
            .save_state(db_path, state, None)
            .await
            .map_err(map_storage_err)
    }

    async fn save_polling_cursor(
        &self,
        db_path: &Path,
        last_update_id: i64,
        stream_version: i32,
        finished_ahead_ids: &[i64],
    ) -> BotResult<()> {
        let set: BTreeSet<i64> = finished_ahead_ids.iter().copied().collect();
        self.store
            .save_polling_cursor(db_path, last_update_id, stream_version, &set)
            .await
            .map_err(map_storage_err)
    }

    async fn save_publication_state(
        &self,
        db_path: &Path,
        state: &BotPersistentState,
        binding: Option<&BotDataApiBinding>,
    ) -> BotResult<Option<BotDataApiBinding>> {
        self.store
            .save_publication_state(db_path, state, binding.cloned())
            .await
            .map_err(map_storage_err)
    }

    async fn save_publication_day(
        &self,
        db_path: &Path,
        subscription_id: &str,
        day_key: &str,
        day_state: &DayMessageState,
    ) -> BotResult<()> {
        if subscription_id.trim().is_empty() || day_key.trim().is_empty() {
            return Err(BotLogicError::InvalidInput(
                "subscription_id and day_key are required.".to_owned(),
            ));
        }
        self.store
            .save_publication_day(db_path, subscription_id, day_key, day_state)
            .await
            .map_err(map_storage_err)
    }

    async fn delete_publication_day(
        &self,
        db_path: &Path,
        subscription_id: &str,
        day_key: &str,
    ) -> BotResult<()> {
        if subscription_id.trim().is_empty() || day_key.trim().is_empty() {
            return Ok(());
        }
        self.store
            .delete_publication_day(db_path, subscription_id, day_key)
            .await
            .map_err(map_storage_err)
    }

    async fn has_accepted_webapp_submission(
        &self,
        db_path: &Path,
        user_id: i64,
        launch_id: &str,
        payload_hash: &str,
    ) -> BotResult<bool> {
        self.store
            .has_accepted_webapp_submission(db_path, user_id, launch_id, payload_hash)
            .await
            .map_err(map_storage_err)
    }

    async fn try_mark_assistant_first_delivery(
        &self,
        db_path: &Path,
        subscription_id: &str,
        funnel_id: &str,
        accepted_at_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        let Ok(parsed_uuid) = Uuid::parse_str(funnel_id.trim()) else {
            return Ok(false);
        };
        self.store
            .try_mark_assistant_first_delivery(
                db_path,
                subscription_id,
                parsed_uuid,
                accepted_at_utc,
            )
            .await
            .map_err(map_storage_err)
    }
}

/// Adapter wrapping [`BotDataApiStateStore`] for [`DataApiStateStorePort`].
#[derive(Debug, Clone, Default)]
pub struct SqliteDataApiStateStoreAdapter {
    store: BotDataApiStateStore,
}

impl SqliteDataApiStateStoreAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            store: BotDataApiStateStore::new(),
        }
    }

    #[must_use]
    pub fn inner(&self) -> &BotDataApiStateStore {
        &self.store
    }
}

fn phase_to_sql(phase: BotDataApiBootstrapPhase) -> &'static str {
    match phase {
        BotDataApiBootstrapPhase::Pending => "pending",
        BotDataApiBootstrapPhase::Registered => "registered",
        BotDataApiBootstrapPhase::Active => "active",
    }
}

fn parse_change_epoch(epoch: &str) -> i64 {
    epoch.trim().parse::<i64>().unwrap_or(0)
}

fn to_storage_cursor(cursor: &DataApiChangeCursor) -> StorageChangeCursor {
    StorageChangeCursor {
        epoch: parse_change_epoch(&cursor.epoch),
        regional: cursor.regional,
        address: cursor.address,
    }
}

fn from_storage_cursor(cursor: StorageChangeCursor) -> DataApiChangeCursor {
    DataApiChangeCursor {
        epoch: cursor.epoch.to_string(),
        regional: cursor.regional,
        address: cursor.address,
    }
}

#[async_trait]
impl DataApiStateStorePort for SqliteDataApiStateStoreAdapter {
    async fn get_bootstrap(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> BotResult<Option<BotDataApiBootstrapCheckpoint>> {
        self.store
            .get_bootstrap(db_path, api_base_url, bot_id)
            .await
            .map_err(map_storage_err)
    }

    async fn save_bootstrap(
        &self,
        db_path: &Path,
        checkpoint: &BotDataApiBootstrapCheckpoint,
    ) -> BotResult<()> {
        let canonical_api =
            canonical_bootstrap_api_url(&checkpoint.api_base_url).map_err(map_storage_err)?;
        let path = db_path.to_path_buf();
        let cp = checkpoint.clone();
        run_sqlite_blocking(move || {
            let mut conn = open_rw_sqlite(&path, 10_000, false)?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|err| BotLogicError::Storage(err.to_string()))?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS bot_data_api_bootstrap (
                     api_base_url TEXT NOT NULL,
                     bot_id INTEGER NOT NULL,
                     format_version INTEGER NOT NULL,
                     bootstrap_id TEXT NOT NULL,
                     snapshot_hash TEXT NOT NULL,
                     pending_snapshot_json TEXT NOT NULL,
                     phase TEXT NOT NULL CHECK(phase IN ('pending','registered','active')),
                     created_at_utc TEXT NOT NULL,
                     registered_at_utc TEXT,
                     activated_at_utc TEXT,
                     submission_attempts INTEGER NOT NULL DEFAULT 0,
                     last_submission_at_utc TEXT,
                     PRIMARY KEY(api_base_url, bot_id)
                 );",
            )
            .map_err(|err| BotLogicError::Storage(err.to_string()))?;
            let mut cols = std::collections::HashSet::new();
            {
                let mut stmt = tx
                    .prepare("PRAGMA table_info(bot_data_api_bootstrap);")
                    .map_err(|err| BotLogicError::Storage(err.to_string()))?;
                let mut rows = stmt
                    .query([])
                    .map_err(|err| BotLogicError::Storage(err.to_string()))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|err| BotLogicError::Storage(err.to_string()))?
                {
                    if let Ok(name) = row.get::<_, String>(1) {
                        cols.insert(name.to_ascii_lowercase());
                    }
                }
            }
            if !cols.contains("submission_attempts") {
                tx.execute(
                    "ALTER TABLE bot_data_api_bootstrap ADD COLUMN submission_attempts INTEGER NOT NULL DEFAULT 0;",
                    [],
                )
                .map_err(|err| BotLogicError::Storage(err.to_string()))?;
            }
            if !cols.contains("last_submission_at_utc") {
                tx.execute(
                    "ALTER TABLE bot_data_api_bootstrap ADD COLUMN last_submission_at_utc TEXT;",
                    [],
                )
                .map_err(|err| BotLogicError::Storage(err.to_string()))?;
            }
            tx.execute(
                "INSERT INTO bot_data_api_bootstrap (
                     api_base_url, bot_id, format_version, bootstrap_id, snapshot_hash,
                     pending_snapshot_json, phase, created_at_utc, registered_at_utc,
                     activated_at_utc, submission_attempts, last_submission_at_utc
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(api_base_url, bot_id) DO UPDATE SET
                     format_version = excluded.format_version,
                     bootstrap_id = excluded.bootstrap_id,
                     snapshot_hash = excluded.snapshot_hash,
                     pending_snapshot_json = excluded.pending_snapshot_json,
                     phase = excluded.phase,
                     created_at_utc = excluded.created_at_utc,
                     registered_at_utc = excluded.registered_at_utc,
                     activated_at_utc = excluded.activated_at_utc,
                     submission_attempts = excluded.submission_attempts,
                     last_submission_at_utc = excluded.last_submission_at_utc;",
                params![
                    canonical_api,
                    cp.bot_id,
                    cp.format_version,
                    cp.bootstrap_id,
                    cp.snapshot_hash,
                    cp.pending_snapshot_json,
                    phase_to_sql(cp.phase),
                    format_dotnet_utc_o(cp.created_at_utc),
                    cp.registered_at_utc.map(format_dotnet_utc_o),
                    cp.activated_at_utc.map(format_dotnet_utc_o),
                    cp.submission_attempts,
                    cp.last_submission_at_utc.map(format_dotnet_utc_o),
                ],
            )
            .map_err(|err| BotLogicError::Storage(err.to_string()))?;
            tx.commit()
                .map_err(|err| BotLogicError::Storage(err.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn discard_rejected_bootstrap(
        &self,
        db_path: &Path,
        expected: &BotDataApiBootstrapCheckpoint,
    ) -> BotResult<bool> {
        self.store
            .discard_rejected_bootstrap(db_path, expected.clone())
            .await
            .map_err(map_storage_err)
    }

    async fn complete_bootstrap_registration(
        &self,
        db_path: &Path,
        expected: &BotDataApiBootstrapCheckpoint,
        bindings: &[BotDataApiBinding],
        now_utc: DateTime<Utc>,
    ) -> BotResult<BotDataApiBootstrapCheckpoint> {
        self.store
            .complete_bootstrap_registration(db_path, expected.clone(), bindings.to_vec(), now_utc)
            .await
            .map_err(map_storage_err)
    }

    async fn get_bindings(
        &self,
        db_path: &Path,
        bot_id: i64,
    ) -> BotResult<HashMap<String, BotDataApiBinding>> {
        let rows = self
            .store
            .get_bindings(db_path, bot_id)
            .await
            .map_err(map_storage_err)?;
        Ok(rows
            .into_iter()
            .map(|b| (b.legacy_subscription_id.clone(), b))
            .collect())
    }

    async fn save_bindings(&self, db_path: &Path, bindings: &[BotDataApiBinding]) -> BotResult<()> {
        self.store
            .put_bindings(db_path, bindings.to_vec())
            .await
            .map_err(map_storage_err)
    }

    async fn backfill_binding_address_id(
        &self,
        db_path: &Path,
        bot_id: i64,
        legacy_subscription_id: &str,
        address_id: &str,
    ) -> BotResult<bool> {
        self.store
            .backfill_binding_address_id(db_path, bot_id, legacy_subscription_id, address_id)
            .await
            .map_err(map_storage_err)
    }

    async fn get_binding_cutovers(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> BotResult<Vec<BotDataApiBindingCutoverState>> {
        self.store
            .get_binding_cutovers(db_path, api_base_url, bot_id)
            .await
            .map_err(map_storage_err)
    }

    async fn save_binding_readiness(
        &self,
        db_path: &Path,
        api_base_url: &str,
        binding: &BotDataApiBinding,
        configuration_fingerprint: &str,
        ready: bool,
        reason: &str,
        parity: &BotDataApiBindingParity,
        checked_at_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        self.store
            .save_binding_readiness(
                db_path,
                SaveBindingReadinessRequest {
                    api_base_url: api_base_url.to_owned(),
                    expected_binding: binding.clone(),
                    configuration_fingerprint: configuration_fingerprint.to_owned(),
                    ready,
                    reason: reason.to_owned(),
                    checked_at_utc,
                    parity: Some(parity.clone()),
                },
            )
            .await
            .map_err(map_storage_err)
    }

    async fn activate_binding(
        &self,
        db_path: &Path,
        checkpoint: &BotDataApiBootstrapCheckpoint,
        binding: &BotDataApiBinding,
        configuration_fingerprint: &str,
        activated_at_utc: DateTime<Utc>,
    ) -> BotResult<Option<BotDataApiBindingCutoverState>> {
        self.store
            .activate_binding(
                db_path,
                checkpoint.clone(),
                binding.clone(),
                configuration_fingerprint.to_owned(),
                activated_at_utc,
            )
            .await
            .map_err(map_storage_err)
    }

    async fn get_operator_approvals(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> BotResult<HashMap<String, String>> {
        self.store
            .get_operator_approvals(db_path, api_base_url, bot_id)
            .await
            .map_err(map_storage_err)
    }

    async fn save_operator_approvals(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        approvals: &HashMap<String, String>,
    ) -> BotResult<()> {
        self.store
            .save_operator_approvals(db_path, api_base_url, bot_id, approvals.clone())
            .await
            .map_err(map_storage_err)
    }

    async fn get_regional_activations(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> BotResult<HashMap<String, String>> {
        self.store
            .get_regional_activations(db_path, api_base_url, bot_id)
            .await
            .map_err(map_storage_err)
    }

    async fn save_regional_activation(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        subscription_id: &str,
        fingerprint: &str,
    ) -> BotResult<()> {
        let mut map = HashMap::with_capacity(1);
        map.insert(
            subscription_id.to_owned(),
            (fingerprint.to_owned(), "regional_schedule_ready".to_owned()),
        );
        self.store
            .save_regional_activations(db_path, api_base_url, bot_id, map, Utc::now())
            .await
            .map_err(map_storage_err)
    }

    async fn enqueue_status_transition(
        &self,
        db_path: &Path,
        transition: &BotDataApiTelegramTransition,
    ) -> BotResult<()> {
        let _ = self
            .store
            .enqueue_status(db_path, transition.clone())
            .await
            .map_err(map_storage_err)?;
        Ok(())
    }

    async fn try_claim_next_status(
        &self,
        db_path: &Path,
        bot_id: i64,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<BotDataApiStatusClaim>> {
        self.store
            .try_claim_next_status(db_path, bot_id, now_utc, None)
            .await
            .map_err(map_storage_err)
    }

    async fn complete_status(
        &self,
        db_path: &Path,
        claim: &BotDataApiStatusClaim,
    ) -> BotResult<bool> {
        self.store
            .complete_status(db_path, claim.clone(), None)
            .await
            .map_err(map_storage_err)
    }

    async fn retry_status(
        &self,
        db_path: &Path,
        claim: &BotDataApiStatusClaim,
        retry_after_utc: DateTime<Utc>,
        error_classification: &str,
    ) -> BotResult<()> {
        let _ = self
            .store
            .retry_status(
                db_path,
                claim.clone(),
                retry_after_utc,
                error_classification,
            )
            .await
            .map_err(map_storage_err)?;
        Ok(())
    }

    async fn initialize_change_feed(&self, db_path: &Path) -> BotResult<()> {
        self.store
            .initialize_change_feed(db_path)
            .await
            .map_err(map_storage_err)
    }

    async fn get_change_cursor(
        &self,
        db_path: &Path,
        scope: &str,
    ) -> BotResult<Option<DataApiChangeCursor>> {
        let cursor = self
            .store
            .get_change_cursor(db_path, scope)
            .await
            .map_err(map_storage_err)?;
        Ok(cursor.map(from_storage_cursor))
    }

    async fn save_change_page(
        &self,
        db_path: &Path,
        scope: &str,
        previous: Option<&DataApiChangeCursor>,
        page: &DataApiChangePage,
    ) -> BotResult<bool> {
        let storage_page = StorageChangePage {
            cursor: to_storage_cursor(&page.cursor),
            reset: page.reset,
            regions: page
                .regions
                .iter()
                .map(|h| StorageChangeHint {
                    target: h.target.clone(),
                    version: h.version,
                    observed_at: h.observed_at,
                })
                .collect(),
            addresses: page
                .addresses
                .iter()
                .map(|h| StorageChangeHint {
                    target: h.target.clone(),
                    version: h.version,
                    observed_at: h.observed_at,
                })
                .collect(),
        };
        self.store
            .save_change_page(
                db_path,
                scope,
                previous.map(to_storage_cursor),
                storage_page,
            )
            .await
            .map_err(map_storage_err)
    }

    async fn record_change_fault(
        &self,
        db_path: &Path,
        scope: &str,
        job: Option<&DataApiChangeJob>,
        active: bool,
    ) -> BotResult<()> {
        let path = db_path.to_owned();
        let scope = scope.to_owned();
        let job = job.cloned();
        run_sqlite_blocking(move || {
            let db=open_rw_sqlite(&path,250,true)?;
            if let Some(job)=job {
                db.execute("UPDATE bot_change_inbox SET critical=?1 WHERE scope=?2 AND kind=?3 AND target=?4 AND version=?5 AND lease=?6",
                   rusqlite::params![active,scope,job.kind,job.target,job.version,job.lease_token])
            } else if active {
                db.execute("INSERT OR IGNORE INTO queue_feed_fault(scope) VALUES(?1)",[scope])
            } else {
                db.execute("DELETE FROM queue_feed_fault WHERE scope=?1",[scope])
            }.map_err(|e|BotLogicError::Storage(e.to_string()))?;
            Ok(())
        }).await
    }

    async fn claim_change(
        &self,
        db_path: &Path,
        scope: &str,
        kind: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<DataApiChangeJob>> {
        let job = self
            .store
            .claim_change(db_path, scope, kind, now_utc)
            .await
            .map_err(map_storage_err)?;
        Ok(job.map(|j| DataApiChangeJob {
            kind: kind.to_owned(),
            target: j.target,
            version: j.version,
            attempt: j.attempt,
            lease_token: j.lease,
        }))
    }

    async fn finish_change(
        &self,
        db_path: &Path,
        scope: &str,
        kind: &str,
        job: &DataApiChangeJob,
        retry_at_utc: Option<DateTime<Utc>>,
    ) -> BotResult<()> {
        let storage_job = StorageChangeJob {
            target: job.target.clone(),
            version: job.version,
            lease: job.lease_token.clone(),
            attempt: job.attempt,
        };
        self.store
            .finish_change(db_path, scope, kind, storage_job, retry_at_utc)
            .await
            .map_err(map_storage_err)
    }

    async fn next_change_delay(
        &self,
        db_path: &Path,
        scope: &str,
        kind: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Duration> {
        let delay = self
            .store
            .next_change_delay(db_path, scope, kind, now_utc)
            .await
            .map_err(map_storage_err)?;
        Ok(delay.to_std().unwrap_or(Duration::ZERO))
    }

    async fn observe_reference_schedule(
        &self,
        db_path: &Path,
        request: ObserveReferenceScheduleRequest,
    ) -> BotResult<()> {
        self.store
            .observe_reference_schedule(db_path, request)
            .await
            .map_err(map_storage_err)
    }

    async fn claim_reference_schedule_notice(
        &self,
        db_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<ReferenceScheduleNoticeClaim>> {
        self.store
            .claim_reference_schedule_notice(db_path, api_base_url, bot_id, now_utc)
            .await
            .map_err(map_storage_err)
    }

    async fn complete_reference_schedule_notice(
        &self,
        db_path: &Path,
        claim: &ReferenceScheduleNoticeClaim,
        now_utc: DateTime<Utc>,
        delivered: bool,
    ) -> BotResult<bool> {
        self.store
            .complete_reference_schedule_notice(db_path, claim.clone(), now_utc, delivered)
            .await
            .map_err(map_storage_err)
    }

    async fn is_reference_schedule_notice_current(
        &self,
        db_path: &Path,
        claim: &ReferenceScheduleNoticeClaim,
    ) -> BotResult<bool> {
        self.store
            .is_reference_schedule_notice_current(db_path, claim)
            .await
            .map_err(map_storage_err)
    }
}

/// Adapter bundling all operational SQLite stores behind [`OperationalStoresPort`].
#[derive(Debug, Clone)]
pub struct SqliteOperationalStoresAdapter {
    interactive_sync: InteractiveSyncQueueStore,
    reminders: ScheduleReminderStore,
    house_outages: HouseOutageNotificationStore,
    metrics: ScheduleDeliveryMetricsStore,
    launches: PostAppearanceWebAppLaunchStore,
    resolved_schedules: ResolvedAddressScheduleSqliteStore,
    community_forum: CommunityForumStore,
}

impl Default for SqliteOperationalStoresAdapter {
    fn default() -> Self {
        Self::new(false, false)
    }
}

impl SqliteOperationalStoresAdapter {
    #[must_use]
    pub fn new(compact_audit_payloads: bool, compress_audit_payloads: bool) -> Self {
        Self {
            interactive_sync: InteractiveSyncQueueStore::new(),
            reminders: ScheduleReminderStore::new(),
            house_outages: HouseOutageNotificationStore::new(),
            metrics: ScheduleDeliveryMetricsStore::new(),
            launches: PostAppearanceWebAppLaunchStore::new(),
            resolved_schedules: ResolvedAddressScheduleSqliteStore::new(
                compact_audit_payloads,
                compress_audit_payloads,
            ),
            community_forum: CommunityForumStore::new(),
        }
    }

    #[must_use]
    pub fn metrics_store(&self) -> &ScheduleDeliveryMetricsStore {
        &self.metrics
    }

    #[must_use]
    pub fn resolved_schedules_store(&self) -> &ResolvedAddressScheduleSqliteStore {
        &self.resolved_schedules
    }
}

fn to_storage_sync_job(job: &InteractiveSyncJob) -> StorageInteractiveSyncJob {
    StorageInteractiveSyncJob {
        key: job.dedup_key.clone(),
        owner_user_id: job.owner_user_id,
        reply_chat_id: job.reply_chat_id,
        subscription_id: job.subscription_id.clone(),
        target_fingerprint: job.target_fingerprint.clone(),
        initial_publication: job.initial_publication,
        kind: job.kind.clone(),
        attempts: job.attempts,
        previous_group_key: job.previous_group_key.clone(),
    }
}

fn from_storage_sync_job(job: StorageInteractiveSyncJob) -> InteractiveSyncJob {
    InteractiveSyncJob {
        id: 0,
        dedup_key: job.key,
        owner_user_id: job.owner_user_id,
        reply_chat_id: job.reply_chat_id,
        subscription_id: job.subscription_id,
        target_fingerprint: job.target_fingerprint,
        initial_publication: job.initial_publication,
        kind: job.kind,
        previous_group_key: job.previous_group_key,
        attempts: job.attempts,
    }
}

#[async_trait]
impl OperationalStoresPort for SqliteOperationalStoresAdapter {
    fn chat_cooldown_store(
        &self,
        db_path: &Path,
        bot_id: i64,
    ) -> Option<dtek_storage::telegram_cooldowns::ChatCooldownStore> {
        dtek_storage::telegram_cooldowns::ChatCooldownStore::new(db_path, bot_id)
    }

    async fn queue_notice(
        &self,
        path: &Path,
        scope: &str,
        recipient: &str,
        at: DateTime<Utc>,
        rejected: Option<dtek_storage::queue_alerts::Notice>,
    ) -> BotResult<Option<dtek_storage::queue_alerts::Notice>> {
        let (path, scope, recipient) = (path.to_owned(), scope.to_owned(), recipient.to_owned());
        run_sqlite_blocking(move || {
            let mut db = open_rw_sqlite(&path, 250, true)?;
            match rejected {
                Some(notice) => dtek_storage::queue_alerts::rejected(
                    &db,
                    &scope,
                    &recipient,
                    notice,
                    at.timestamp_millis(),
                )
                .map(|()| None),
                None => dtek_storage::queue_alerts::claim(
                    &mut db,
                    &scope,
                    &recipient,
                    at.timestamp_millis(),
                ),
            }
            .map_err(map_storage_err)
        })
        .await
    }

    async fn record_setup_progress(
        &self,
        path: &Path,
        id: &str,
        stage: dtek_storage::setup_attempts::Progress,
        at: DateTime<Utc>,
    ) -> BotResult<()> {
        let path = path.to_owned();
        let id = id.to_owned();
        run_sqlite_blocking(move || {
            let conn = open_rw_sqlite(&path, 250, true)?;
            dtek_storage::setup_attempts::progress(&conn, &id, stage, at.timestamp_millis())
                .map_err(|_| BotLogicError::Storage("Setup metrics unavailable".into()))
        })
        .await
    }

    async fn queue_health(
        &self,
        path: &Path,
        now: DateTime<Utc>,
    ) -> BotResult<Option<crate::ports::QueueHealth>> {
        let path = path.to_owned();
        run_sqlite_blocking(move || {
            let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|_| BotLogicError::Storage("Cannot read queue health".into()))?;
            conn.busy_timeout(std::time::Duration::from_millis(250))
                .map_err(|_| BotLogicError::Storage("Cannot set diagnostics timeout".into()))?;
            let setup = dtek_storage::setup_attempts::totals(&conn, (now-chrono::Duration::days(7)).timestamp_millis()).ok();
            let now = now.timestamp_millis();
            let totals = conn.query_row(
                "WITH notices AS (
                    SELECT COUNT(*) FILTER (WHERE h.ready_at <= ?1) AS due,
                           COUNT(*) FILTER (WHERE h.ready_at > ?1) AS deferred
                    FROM house_outage_notifications h
                    JOIN subscriptions s ON s.subscription_id=h.publication_id
                    WHERE h.pending_json IS NOT NULL AND h.uncertain_until<=?1
                      AND s.enabled=1 AND s.notify_on_outage_info_changes=1
                 )
                 SELECT COUNT(*), COALESCE(MAX(attempts), 0),
                    COALESCE(MAX(CASE WHEN MAX(ready_at,enqueued_at) BETWEEN 1 AND ?1
                        THEN (?1 - MAX(ready_at,enqueued_at)) / 1000 ELSE 0 END), 0),
                    (SELECT COUNT(*) FROM subscriptions WHERE enabled=0 AND last_sync_error IN (?2,?3)),
                    (SELECT due FROM notices), (SELECT deferred FROM notices),
                    COALESCE(SUM(MAX(attempts - 1, 0)), 0)
                 FROM bot_change_inbox",
                params![now, crate::state::MISSING_TELEGRAM_CHAT_PAUSE_ERROR, crate::state::TELEGRAM_CHAT_RIGHTS_PAUSE_ERROR],
                |row| Ok(crate::ports::QueueHealth {
                    setup,
                    pending:row.get(0)?, max_attempts:row.get(1)?, oldest_ready_secs:row.get(2)?,
                    lost_access:row.get(3)?, overdue_house:row.get(4)?,
                    deferred_house: row.get(5)?, retry_attempts: row.get(6)?,
                }),
            ).map_err(|_| BotLogicError::Storage("Queue diagnostics unavailable".into()))?;
            Ok(Some(totals))
        }).await
    }

    async fn enqueue_interactive_sync(
        &self,
        db_path: &Path,
        job: &InteractiveSyncJob,
    ) -> BotResult<InteractiveSyncEnqueueOutcome> {
        let outcome = self
            .interactive_sync
            .enqueue(db_path, to_storage_sync_job(job))
            .await
            .map_err(map_storage_err)?;
        Ok(match outcome {
            InteractiveSyncEnqueueResult::Added => InteractiveSyncEnqueueOutcome::Added,
            InteractiveSyncEnqueueResult::AlreadyQueued => {
                InteractiveSyncEnqueueOutcome::AlreadyQueued
            }
            InteractiveSyncEnqueueResult::Full => InteractiveSyncEnqueueOutcome::QueueFull,
        })
    }

    async fn recover_interactive_sync(&self, db_path: &Path) -> BotResult<()> {
        self.interactive_sync
            .recover(db_path)
            .await
            .map_err(map_storage_err)
    }

    async fn claim_interactive_sync(
        &self,
        db_path: &Path,
    ) -> BotResult<Option<InteractiveSyncJob>> {
        let claimed = self
            .interactive_sync
            .claim(db_path)
            .await
            .map_err(map_storage_err)?;
        Ok(claimed.map(from_storage_sync_job))
    }

    async fn finish_interactive_sync(
        &self,
        db_path: &Path,
        job: &InteractiveSyncJob,
        retry: bool,
    ) -> BotResult<()> {
        self.interactive_sync
            .finish(db_path, to_storage_sync_job(job), retry)
            .await
            .map_err(map_storage_err)
    }

    async fn observe_and_claim_reminder(
        &self,
        db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        occurrences: &[ScheduleReminderOccurrence],
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<ScheduleReminderClaim>> {
        self.reminders
            .observe_and_claim(
                db_path,
                publication_id,
                target_fingerprint,
                occurrences.to_vec(),
                now_utc,
            )
            .await
            .map_err(map_storage_err)
    }

    async fn mark_reminder_sending(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        self.reminders
            .mark_sending(db_path, claim.clone(), now_utc)
            .await
            .map_err(map_storage_err)
    }

    async fn acknowledge_reminder(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
    ) -> BotResult<()> {
        let _ = self
            .reminders
            .acknowledge(db_path, claim.clone())
            .await
            .map_err(map_storage_err)?;
        Ok(())
    }

    async fn retry_reminder(
        &self,
        db_path: &Path,
        claim: &ScheduleReminderClaim,
        retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        let _ = self
            .reminders
            .retry(db_path, claim.clone(), retry_at_utc)
            .await
            .map_err(map_storage_err)?;
        Ok(())
    }

    async fn observe_and_claim_house_outage(
        &self,
        db_path: &Path,
        publication_id: &str,
        target_fingerprint: &str,
        observation: Option<&HouseOutageObservation>,
        enabled: bool,
        now_utc: DateTime<Utc>,
        emergency_only: bool,
        notify_restoration_time_changes: bool,
    ) -> BotResult<Option<HouseOutageNotificationClaim>> {
        self.house_outages
            .observe_and_claim(
                db_path,
                HouseOutageObserveRequest {
                    publication_id: publication_id.to_owned(),
                    target: target_fingerprint.to_owned(),
                    observation: observation.cloned(),
                    enabled,
                    now: now_utc,
                    emergency_only,
                    notify_restoration_time_changes,
                },
            )
            .await
            .map_err(map_storage_err)
    }

    async fn due_house_outages(
        &self,
        db_path: &Path,
        now: DateTime<Utc>,
    ) -> BotResult<Vec<(String, String)>> {
        self.house_outages
            .due_targets(db_path, now)
            .await
            .map_err(map_storage_err)
    }

    async fn reserve_house_outage_target(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        now_utc: DateTime<Utc>,
    ) -> BotResult<HouseOutageTargetReservationResult> {
        self.house_outages
            .reserve_target(db_path, claim.clone(), now_utc)
            .await
            .map_err(map_storage_err)
    }

    fn notice_expiry_store(
        &self,
    ) -> Option<&dtek_storage::house_outage_notifications::HouseOutageNotificationStore> {
        Some(&self.house_outages)
    }

    async fn acknowledge_house_outage(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        expiry: Option<dtek_storage::house_outage_notifications::NoticeExpiry>,
    ) -> BotResult<()> {
        let _ = self
            .house_outages
            .acknowledge_with_expiry(db_path, claim.clone(), expiry)
            .await
            .map_err(map_storage_err)?;
        Ok(())
    }

    async fn acknowledge_house_outage_sibling(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
    ) -> BotResult<()> {
        let _ = self
            .house_outages
            .acknowledge_sibling_delivery(db_path, claim.clone())
            .await
            .map_err(map_storage_err)?;
        Ok(())
    }

    async fn retry_house_outage(
        &self,
        db_path: &Path,
        claim: &HouseOutageNotificationClaim,
        retry_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        let _ = self
            .house_outages
            .retry(db_path, claim.clone(), retry_at_utc)
            .await
            .map_err(map_storage_err)?;
        Ok(())
    }

    async fn save_delivery_pass(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
        changed: &[ScheduleDeliveryRecipientSnapshot],
        fingerprint: &str,
    ) -> BotResult<()> {
        self.metrics
            .save_pass(db_path, metric, changed, Some(fingerprint))
            .await
            .map_err(map_storage_err)
    }

    async fn load_delivery_recovery(
        &self,
        db_path: &Path,
        source: &str,
    ) -> BotResult<Option<dtek_core::models::DeliveryRecovery>> {
        ScheduleDeliveryMetricsStore::load_recovery(db_path, source)
            .await
            .map_err(map_storage_err)
    }

    async fn load_delivery_overview(
        &self,
        db_path: &Path,
    ) -> BotResult<Vec<ScheduleDeliveryMetric>> {
        ScheduleDeliveryMetricsStore::overview(db_path)
            .await
            .map_err(map_storage_err)
    }

    async fn load_delivery_history(
        &self,
        db_path: &Path,
        source: &str,
        page: usize,
        size: usize,
    ) -> BotResult<dtek_core::models::DeliveryHistoryPage> {
        ScheduleDeliveryMetricsStore::history_page(db_path, source, page, size)
            .await
            .map_err(map_storage_err)
    }

    async fn load_delivery_update(
        &self,
        db_path: &Path,
        id: &str,
    ) -> BotResult<Option<(ScheduleDeliveryMetric, usize)>> {
        ScheduleDeliveryMetricsStore::load_update(db_path, id)
            .await
            .map_err(map_storage_err)
    }

    async fn load_delivery_page(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
        all: bool,
        page: usize,
        size: usize,
    ) -> BotResult<dtek_core::models::DeliveryRecipientsPage> {
        ScheduleDeliveryMetricsStore::recipient_page(db_path, metric, all, page, size)
            .await
            .map_err(map_storage_err)
    }

    async fn save_delivery_metric(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
    ) -> BotResult<()> {
        self.save_delivery_checkpoint(db_path, metric, &[]).await
    }

    async fn save_delivery_checkpoint(
        &self,
        db_path: &Path,
        metric: &ScheduleDeliveryMetric,
        changed: &[ScheduleDeliveryRecipientSnapshot],
    ) -> BotResult<()> {
        self.metrics
            .save_checkpoint(db_path, metric, changed)
            .await
            .map_err(map_storage_err)
    }

    async fn load_recent_delivery_metrics(
        &self,
        db_path: &Path,
        limit: usize,
    ) -> BotResult<Vec<ScheduleDeliveryMetric>> {
        ScheduleDeliveryMetricsStore::load_recent_metrics_from_disk(db_path, limit)
            .await
            .map_err(map_storage_err)
    }

    async fn load_delivery_diagnostics(
        &self,
        db_path: &Path,
        _source_key: &str,
        update_id: &str,
    ) -> BotResult<Vec<ScheduleDeliveryRecipientSnapshot>> {
        ScheduleDeliveryMetricsStore::load_recipients_from_disk(db_path, update_id)
            .await
            .map_err(map_storage_err)
    }

    async fn has_active_post_appearance_launch(
        &self,
        db_path: &Path,
        now_utc: DateTime<Utc>,
    ) -> BotResult<bool> {
        self.launches
            .has_active(db_path, now_utc)
            .await
            .map_err(map_storage_err)
    }

    async fn issue_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
        fingerprint: &str,
        expires_at_utc: DateTime<Utc>,
        message_id: Option<i32>,
    ) -> BotResult<Option<i32>> {
        self.launches
            .issue(
                db_path,
                PostAppearanceLaunchRequest {
                    owner_id: user_id,
                    subscription_id: subscription_id.to_owned(),
                    launch_id: launch_id.to_owned(),
                    fingerprint: fingerprint.to_owned(),
                    expires_at: expires_at_utc,
                    message_id,
                },
            )
            .await
            .map_err(map_storage_err)
    }

    async fn read_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
    ) -> BotResult<Option<PostAppearanceLaunchRow>> {
        let row = self
            .launches
            .read(db_path, user_id, subscription_id)
            .await
            .map_err(map_storage_err)?;
        Ok(row.map(|r| PostAppearanceLaunchRow {
            id: r.id,
            user_id,
            subscription_id: subscription_id.to_owned(),
            fingerprint: r.fingerprint,
            expires_at_utc: r.expires_at_utc,
            message_id: r.message_id,
            consumed: r.consumed,
            canceled: r.canceled,
        }))
    }

    async fn consume_post_appearance_launch(
        &self,
        db_path: &Path,
        user_id: i64,
        subscription_id: &str,
        launch_id: &str,
    ) -> BotResult<()> {
        self.launches
            .consume(db_path, user_id, subscription_id, launch_id)
            .await
            .map_err(map_storage_err)
    }

    async fn cancel_owner_post_appearance_launches(
        &self,
        db_path: &Path,
        user_id: i64,
    ) -> BotResult<Vec<i32>> {
        self.launches
            .cancel_owner(db_path, user_id)
            .await
            .map_err(map_storage_err)
    }

    async fn issue_template_editor_grant(
        &self,
        db_path: &Path,
        owner_user_id: i64,
        subscription_id: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<String> {
        TemplateEditorGrantStore::issue(db_path, owner_user_id, subscription_id, now_utc)
            .await
            .map_err(map_storage_err)
    }

    async fn find_template_editor_grant_by_hash(
        &self,
        db_path: &Path,
        token_hash: &str,
        now_utc: DateTime<Utc>,
    ) -> BotResult<Option<TemplateEditorGrantRow>> {
        let grant = TemplateEditorGrantStore::find_by_hash(db_path, Some(token_hash), now_utc)
            .await
            .map_err(map_storage_err)?;
        Ok(grant.map(|g| TemplateEditorGrantRow {
            owner_user_id: g.owner_user_id,
            subscription_id: g.subscription_id,
            expires_at_utc: g.expires_at_utc,
        }))
    }

    async fn read_pending_webapp_submissions(
        &self,
        inbox_db_path: &Path,
        now_utc: DateTime<Utc>,
        limit: usize,
    ) -> BotResult<Vec<WebAppSubmissionRow>> {
        let max_count = i64::try_from(limit).unwrap_or(100);
        match TelegramWebAppSubmissionStore::read_pending(inbox_db_path, now_utc, max_count).await {
            Ok(rows) => Ok(rows
                .into_iter()
                .map(|r| WebAppSubmissionRow {
                    user_id: r.user_id,
                    launch_id: r.launch_id,
                    scope: r.scope,
                    subscription_id: r.subscription_id,
                    payload_json: r.payload_json,
                    expires_at_utc: r.expires_at_utc,
                })
                .collect()),
            Err(StorageError::DirectoryNotFound(_)) => Ok(Vec::new()),
            Err(err) => Err(map_storage_err(err)),
        }
    }

    async fn complete_webapp_submission(
        &self,
        inbox_db_path: &Path,
        user_id: i64,
        launch_id: &str,
        success: bool,
        message: &str,
        completed_at_utc: DateTime<Utc>,
    ) -> BotResult<()> {
        let msg = if message.trim().is_empty() {
            None
        } else {
            Some(message)
        };
        match TelegramWebAppSubmissionStore::complete(
            inbox_db_path,
            user_id,
            launch_id,
            success,
            msg,
            completed_at_utc,
        )
        .await
        {
            Ok(()) => Ok(()),
            Err(StorageError::DirectoryNotFound(_)) => Ok(()),
            Err(err) => Err(map_storage_err(err)),
        }
    }

    async fn append_resolved_schedule(
        &self,
        audit_db_path: &Path,
        entry: &ResolvedAddressScheduleEntry,
    ) -> BotResult<()> {
        self.resolved_schedules
            .append(audit_db_path, entry.clone())
            .await
            .map_err(map_storage_err)
    }

    async fn load_recent_resolved_schedules(
        &self,
        audit_db_path: &Path,
        limit: usize,
        subscription_key: Option<&str>,
    ) -> BotResult<Vec<ResolvedAddressScheduleEntry>> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.resolved_schedules
            .load_recent(audit_db_path, limit_i64, subscription_key)
            .await
            .map_err(map_storage_err)
    }

    async fn load_resolved_subscription_stats(
        &self,
        audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleSubscriptionStat>> {
        self.resolved_schedules
            .load_subscription_stats(audit_db_path)
            .await
            .map_err(map_storage_err)
    }

    async fn load_resolved_address_stats(
        &self,
        audit_db_path: &Path,
    ) -> BotResult<Vec<ResolvedAddressScheduleAddressStat>> {
        let cancel = CancelOnDrop::new();
        self.resolved_schedules
            .load_replay_address_catalog(audit_db_path, cancel.token())
            .await
            .map_err(map_storage_err)
    }

    async fn prune_resolved_schedule_history_batch(
        &self,
        audit_db_path: &Path,
        cutoff_utc: DateTime<Utc>,
        after_entry_id: i64,
        after_payload_hash: Option<&str>,
        batch_size: usize,
    ) -> BotResult<RetentionPruneBatchResult> {
        let opts = RetentionBatchOptions {
            cutoff_utc,
            after_entry_id,
            after_payload_hash: after_payload_hash.map(str::to_owned),
            batch_size: batch_size.clamp(1, 2000),
            maximum_duration: Duration::from_secs(2),
        };
        let cancel = CancelOnDrop::new();
        let batch = self
            .resolved_schedules
            .prune_history_batch(audit_db_path, opts, cancel.token())
            .await
            .map_err(map_storage_err)?;
        Ok(RetentionPruneBatchResult {
            deleted_rows: batch.deleted,
            deleted_payloads: batch.payloads_deleted,
            next_entry_id: batch.next_entry_id,
            next_payload_hash: batch.next_payload_hash,
            reached_end: batch.reached_end,
            deferred: batch.deferred,
            budget_exceeded: batch.budget_exceeded,
        })
    }

    async fn load_community_forum_config(
        &self,
        db_path: &Path,
    ) -> BotResult<Option<CommunityForumConfig>> {
        self.community_forum
            .load_config(db_path)
            .await
            .map_err(map_storage_err)
    }

    async fn save_community_forum_config(
        &self,
        db_path: &Path,
        config: &CommunityForumConfig,
    ) -> BotResult<()> {
        self.community_forum
            .save_config(db_path, config)
            .await
            .map_err(map_storage_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dtek_core::models::{
        BotDataApiBindingParity, BotDataApiBootstrapPhase, ChannelSubscriptionState,
    };
    use tempfile::TempDir;

    #[tokio::test]
    async fn queue_health_counts_deferred_notices_and_extra_claims_of_open_changes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let db = dir.path().join("state.db");
        let adapter = SqliteOperationalStoresAdapter::default();
        let now = DateTime::<Utc>::from_timestamp_millis(10_000).unwrap();
        let conn = Connection::open(&db)?;
        assert!(adapter.queue_health(&db, now).await.is_err());
        conn.execute_batch(
            "CREATE TABLE subscriptions(subscription_id, enabled, notify_on_outage_info_changes, last_sync_error);
             CREATE TABLE bot_change_inbox(attempts, ready_at, enqueued_at);
             CREATE TABLE house_outage_notifications(publication_id, pending_json, ready_at, uncertain_until);
             INSERT INTO subscriptions VALUES
             ('later',1,1,NULL), ('now',1,1,NULL), ('claimed',1,1,NULL), ('done',1,1,NULL),
             ('disabled',0,1,NULL), ('muted',1,0,NULL);
             INSERT INTO house_outage_notifications VALUES
             ('later','{}',10001,0), ('now','{}',10000,10000), ('claimed','{}',0,10001),
             ('done',NULL,11000,0), ('disabled','{}',11000,0), ('muted','{}',11000,0);",
        )?;
        let q = adapter.queue_health(&db, now).await.unwrap().unwrap();
        assert_eq!((q.overdue_house, q.deferred_house), (1, 1));
        assert_eq!((q.pending, q.retry_attempts), (0, 0));
        conn.execute_batch(
            "INSERT INTO bot_change_inbox VALUES (0,0,1), (1,0,1), (3,0,1), (4,12000,1);",
        )?;
        let later = now + chrono::Duration::milliseconds(1);
        let q = adapter.queue_health(&db, later).await.unwrap().unwrap();
        assert_eq!((q.overdue_house, q.deferred_house), (3, 0));
        assert_eq!((q.pending, q.retry_attempts), (4, 5));
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_state_and_day_roundtrip() -> BotResult<()> {
        let dir = TempDir::new().map_err(|e| BotLogicError::Storage(e.to_string()))?;
        let db_path = dir.path().join("state.db");
        let adapter = SqliteBotStateStoreAdapter::new();

        let mut state = BotPersistentState::default();
        let sub = ChannelSubscriptionState {
            subscription_id: "sub-1".to_owned(),
            owner_user_id: 42,
            channel_chat_id: "42".to_owned(),
            region_id: "kyiv".to_owned(),
            ..ChannelSubscriptionState::default()
        };
        state.subscriptions.insert("sub-1".to_owned(), sub);
        adapter.save_state(&db_path, &state).await?;

        let day = DayMessageState {
            day_epoch: 1_760_000_000,
            message_id: 777,
            content_hash: "abc".to_owned(),
            updated_at_utc: Utc::now(),
            ..DayMessageState::default()
        };
        adapter
            .save_publication_day(&db_path, "sub-1", "2026-01-01", &day)
            .await?;

        let loaded = adapter.try_load_state(&db_path).await?;
        let loaded = loaded.ok_or_else(|| BotLogicError::Storage("state missing".to_owned()))?;
        let loaded_sub = loaded
            .subscriptions
            .get("sub-1")
            .ok_or_else(|| BotLogicError::Storage("sub missing".to_owned()))?;
        let loaded_day = loaded_sub
            .day_messages
            .get("2026-01-01")
            .ok_or_else(|| BotLogicError::Storage("day missing".to_owned()))?;
        assert_eq!(loaded_day.message_id, 777);
        assert_eq!(loaded_day.content_hash, "abc");
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_data_api_and_ops_roundtrip() -> BotResult<()> {
        let dir = TempDir::new().map_err(|e| BotLogicError::Storage(e.to_string()))?;
        let state_db = dir.path().join("state.db");
        let audit_db = dir.path().join("resolved.db");

        let state_adapter = SqliteBotStateStoreAdapter::new();
        let mut state = BotPersistentState::default();
        let sub = ChannelSubscriptionState {
            subscription_id: "sub-2".to_owned(),
            owner_user_id: 1001,
            channel_chat_id: "1001".to_owned(),
            region_id: "kyiv".to_owned(),
            ..ChannelSubscriptionState::default()
        };
        state.subscriptions.insert("sub-2".to_owned(), sub);
        state_adapter.save_state(&state_db, &state).await?;

        let api_store = SqliteDataApiStateStoreAdapter::new();
        let cp = BotDataApiBootstrapCheckpoint {
            format_version: 1,
            api_base_url: "https://api.example.com".to_owned(),
            bot_id: 999,
            bootstrap_id: "boot-1".to_owned(),
            snapshot_hash: "a".repeat(64),
            pending_snapshot_json: "{}".to_owned(),
            phase: BotDataApiBootstrapPhase::Registered,
            created_at_utc: Utc::now(),
            registered_at_utc: Some(Utc::now()),
            activated_at_utc: None,
            submission_attempts: 1,
            last_submission_at_utc: Some(Utc::now()),
        };
        api_store.save_bootstrap(&state_db, &cp).await?;
        let loaded_cp = api_store
            .get_bootstrap(&state_db, "https://api.example.com", 999)
            .await?;
        assert!(loaded_cp.is_some());

        let binding = BotDataApiBinding {
            bot_id: 999,
            legacy_subscription_id: "sub-2".to_owned(),
            telegram_user_id: 1001,
            user_subscription_id: 55,
            address_id: Some("addr-1".to_owned()),
            source_id: "k".to_owned(),
            settlement: "Київ".to_owned(),
            street: "Хрещатик".to_owned(),
            building: "1".to_owned(),
            last_synchronized_at_utc: Utc::now(),
            mapping_generation: String::new(),
        };
        api_store.save_bindings(&state_db, &[binding]).await?;
        let bindings = api_store.get_bindings(&state_db, 999).await?;
        let saved = bindings
            .get("sub-2")
            .ok_or_else(|| BotLogicError::Storage("binding missing".to_owned()))?;
        assert!(!saved.mapping_generation.is_empty());

        let saved_ready = api_store
            .save_binding_readiness(
                &state_db,
                "https://api.example.com",
                saved,
                &"b".repeat(64),
                true,
                "matched",
                &BotDataApiBindingParity {
                    group_matched: Some(true),
                    outage_matched: Some(true),
                    today_matched: Some(true),
                    tomorrow_matched: Some(true),
                },
                Utc::now(),
            )
            .await?;
        assert!(saved_ready);

        let ops = SqliteOperationalStoresAdapter::new(true, true);
        let grant_token = ops
            .issue_template_editor_grant(&state_db, 1001, "sub-2", Utc::now())
            .await?;
        let hash = TemplateEditorGrantStore::hash_token(&grant_token);
        let found = ops
            .find_template_editor_grant_by_hash(&state_db, &hash, Utc::now())
            .await?;
        assert!(found.is_some());

        let missing_inbox = dir
            .path()
            .join("webapp-inbox")
            .join("webapp-submissions.db");
        let pending = ops
            .read_pending_webapp_submissions(&missing_inbox, Utc::now(), 10)
            .await?;
        assert!(pending.is_empty());

        let audit_entry = ResolvedAddressScheduleEntry {
            entry_id: 0,
            captured_at_utc: Utc::now(),
            region_id: "kyiv".to_owned(),
            subscription_key: "sub-2".to_owned(),
            city: "Київ".to_owned(),
            street: "Хрещатик".to_owned(),
            house: "1".to_owned(),
            group_key: "GPV1.1".to_owned(),
            schedule_json: "{}".to_owned(),
            resolved_house_key: Some("1".to_owned()),
            address_lookup_json: None,
            outage_info: None,
            outage_sub_type: None,
            outage_start_date: None,
            outage_end_date: None,
            outage_update_timestamp: None,
        };
        ops.append_resolved_schedule(&audit_db, &audit_entry)
            .await?;
        let recent = ops
            .load_recent_resolved_schedules(&audit_db, 5, Some("sub-2"))
            .await?;
        assert_eq!(recent.len(), 1);
        Ok(())
    }
}
