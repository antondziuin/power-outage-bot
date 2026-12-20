use chrono::{DateTime, Duration, Utc};
use dtek_core::models::{
    delivery_page_offset, DataApiSnapshotObservation, DeliveryHistoryPage, DeliveryRecipientsPage,
    DeliveryRecovery, ScheduleDeliveryMetric, ScheduleDeliveryObservation,
    ScheduleDeliveryRecipientExclusion, ScheduleDeliveryRecipientKey,
    ScheduleDeliveryRecipientProgress, ScheduleDeliveryRecipientSnapshot,
};
use parking_lot::Mutex as SyncMutex;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::dotnet_compat::{format_dotnet_offset_o, parse_dotnet_datetime_utc};
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{
    ensure_column_exists, normalize_db_path, open_read_only, open_rw_create, run_blocking,
};

#[derive(Debug, Clone)]
struct Baseline {
    days: BTreeMap<i64, String>,
    slots: String,
    stamp: Option<DateTime<Utc>>,
    active_id: Option<String>,
}

#[derive(Debug, Clone)]
struct Recipient {
    status: String,
    accepted_at_utc: Option<DateTime<Utc>>,
    first_accepted_at_utc: Option<DateTime<Utc>>,
    publication_key: Option<String>,
    progress: Option<ScheduleDeliveryRecipientProgress>,
}

#[derive(Debug, Clone)]
struct UpdateEntry {
    metric: ScheduleDeliveryMetric,
    sequence: i64,
    /// Case-insensitive lookup keyed by lowercase `subscription_id`, storing `(original_id, Recipient)`.
    recipients: HashMap<String, (String, Recipient)>,
    stages: BTreeMap<String, f64>,
}

#[derive(Debug, Default)]
struct MetricsMemory {
    baselines: HashMap<String, Baseline>,
    updates: HashMap<String, UpdateEntry>,
    loaded_path: Option<PathBuf>,
    sequence: i64,
}

/// PascalCase wire DTO for `schedule_delivery_updates.metric_json`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ScheduleDeliveryMetricWire {
    source_key: String,
    source_name: String,
    update_id: String,
    detected_at_utc: DateTime<Utc>,
    source_updated_at_utc: Option<DateTime<Utc>>,
    data_api_snapshot_id: Option<i64>,
    data_api_observed_at_utc: Option<DateTime<Utc>>,
    finished_at_utc: Option<DateTime<Utc>>,
    status: String,
    expected: i32,
    delivered: i32,
    unchanged: i32,
    failed: i32,
    superseded: i32,
    excluded: i32,
    first_delivery_milliseconds: Option<f64>,
    worst_delivery_milliseconds: Option<f64>,
    worst_queue_wait_milliseconds: Option<f64>,
    stage_milliseconds: BTreeMap<String, f64>,
    #[serde(default, skip_deserializing)]
    remaining: i32,
    #[serde(default, skip_deserializing)]
    is_complete: bool,
}

impl Default for ScheduleDeliveryMetricWire {
    fn default() -> Self {
        Self {
            source_key: String::new(),
            source_name: String::new(),
            update_id: String::new(),
            detected_at_utc: DateTime::<Utc>::UNIX_EPOCH,
            source_updated_at_utc: None,
            data_api_snapshot_id: None,
            data_api_observed_at_utc: None,
            finished_at_utc: None,
            status: "pending".to_owned(),
            expected: 0,
            delivered: 0,
            unchanged: 0,
            failed: 0,
            superseded: 0,
            excluded: 0,
            first_delivery_milliseconds: None,
            worst_delivery_milliseconds: None,
            worst_queue_wait_milliseconds: None,
            stage_milliseconds: BTreeMap::new(),
            remaining: 0,
            is_complete: false,
        }
    }
}

impl From<&ScheduleDeliveryMetric> for ScheduleDeliveryMetricWire {
    fn from(m: &ScheduleDeliveryMetric) -> Self {
        Self {
            source_key: m.source_key.clone(),
            source_name: m.source_name.clone(),
            update_id: m.update_id.clone(),
            detected_at_utc: m.detected_at_utc,
            source_updated_at_utc: m.source_updated_at_utc,
            data_api_snapshot_id: m.data_api_snapshot_id,
            data_api_observed_at_utc: m.data_api_observed_at_utc,
            finished_at_utc: m.finished_at_utc,
            status: m.status.clone(),
            expected: m.expected,
            delivered: m.delivered,
            unchanged: m.unchanged,
            failed: m.failed,
            superseded: m.superseded,
            excluded: m.excluded,
            first_delivery_milliseconds: m.first_delivery_milliseconds,
            worst_delivery_milliseconds: m.worst_delivery_milliseconds,
            worst_queue_wait_milliseconds: m.worst_queue_wait_milliseconds,
            stage_milliseconds: m.stage_milliseconds.clone(),
            remaining: m.remaining(),
            is_complete: m.is_complete(),
        }
    }
}

impl From<ScheduleDeliveryMetricWire> for ScheduleDeliveryMetric {
    fn from(w: ScheduleDeliveryMetricWire) -> Self {
        let mut metric = Self {
            source_key: w.source_key,
            source_name: w.source_name,
            update_id: w.update_id,
            detected_at_utc: w.detected_at_utc,
            source_updated_at_utc: w.source_updated_at_utc,
            data_api_snapshot_id: w.data_api_snapshot_id,
            data_api_observed_at_utc: w.data_api_observed_at_utc,
            finished_at_utc: w.finished_at_utc,
            status: w.status,
            expected: w.expected,
            delivered: w.delivered,
            unchanged: w.unchanged,
            failed: w.failed,
            superseded: w.superseded,
            excluded: w.excluded,
            first_delivery_milliseconds: w.first_delivery_milliseconds,
            worst_delivery_milliseconds: w.worst_delivery_milliseconds,
            worst_queue_wait_milliseconds: w.worst_queue_wait_milliseconds,
            stage_milliseconds: w.stage_milliseconds,
        };
        // Older workers marked a drained queue complete even when some recipients
        // had no result. Do not present these historical rows as successful.
        if metric.status == "completed" && !metric.is_complete() {
            metric.status = "partial".into();
        }
        metric
    }
}

/// PascalCase wire DTO for `schedule_delivery_recipients.progress_json`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RecipientProgressWire {
    attempts: i32,
    has_complete_attempt_history: bool,
    first_attempt_at_utc: Option<DateTime<Utc>>,
    last_attempt_at_utc: Option<DateTime<Utc>>,
    last_decision_at_utc: Option<DateTime<Utc>>,
    reason_code: String,
    last_error: Option<String>,
    retry_not_before_utc: Option<DateTime<Utc>>,
}

impl Default for RecipientProgressWire {
    fn default() -> Self {
        Self {
            attempts: 0,
            has_complete_attempt_history: true,
            first_attempt_at_utc: None,
            last_attempt_at_utc: None,
            last_decision_at_utc: None,
            reason_code: "queued".to_owned(),
            last_error: None,
            retry_not_before_utc: None,
        }
    }
}

impl From<&ScheduleDeliveryRecipientProgress> for RecipientProgressWire {
    fn from(p: &ScheduleDeliveryRecipientProgress) -> Self {
        Self {
            attempts: p.attempts,
            has_complete_attempt_history: p.has_complete_attempt_history,
            first_attempt_at_utc: p.first_attempt_at_utc,
            last_attempt_at_utc: p.last_attempt_at_utc,
            last_decision_at_utc: p.last_decision_at_utc,
            reason_code: p.reason_code.clone(),
            last_error: p.last_error.clone(),
            retry_not_before_utc: p.retry_not_before_utc,
        }
    }
}

impl From<RecipientProgressWire> for ScheduleDeliveryRecipientProgress {
    fn from(w: RecipientProgressWire) -> Self {
        Self {
            attempts: w.attempts,
            has_complete_attempt_history: w.has_complete_attempt_history,
            first_attempt_at_utc: w.first_attempt_at_utc,
            last_attempt_at_utc: w.last_attempt_at_utc,
            last_decision_at_utc: w.last_decision_at_utc,
            reason_code: w.reason_code,
            last_error: w.last_error,
            retry_not_before_utc: w.retry_not_before_utc,
        }
    }
}

/// Request arguments for `ScheduleDeliveryMetricsStore::observe`.
#[derive(Debug, Clone)]
pub struct ObserveDeliveryRequest {
    pub source_key: String,
    pub source_name: String,
    pub days: BTreeMap<i64, String>,
    pub slots: String,
    pub source_updated_at_utc: Option<DateTime<Utc>>,
    pub subscription_ids: Vec<String>,
    pub detected_at_utc: DateTime<Utc>,
    pub publication_keys: Option<HashMap<String, String>>,
    pub api_snapshot: Option<DataApiSnapshotObservation>,
}

/// Parameters for `ScheduleDeliveryMetricsStore::record_deferred`.
#[derive(Debug, Clone)]
pub struct RecordDeferredDelivery {
    pub subscription_id: String,
    pub reason: String,
    pub error: Option<String>,
    pub retry_not_before_utc: Option<DateTime<Utc>>,
    pub now_utc: DateTime<Utc>,
}

struct ProgressUpdateParams<'a> {
    subscription_id: &'a str,
    reason: &'a str,
    error: Option<&'a str>,
    retry_not_before_utc: Option<DateTime<Utc>>,
    now_utc: DateTime<Utc>,
    attempt: bool,
}

/// Outcome parameters for `ScheduleDeliveryMetricsStore::record_recipient`.
#[derive(Debug, Clone)]
pub struct RecordRecipientOutcome {
    pub subscription_id: String,
    pub success: bool,
    pub published: bool,
    pub superseded: bool,
    pub completed_at_utc: DateTime<Utc>,
}

/// Durable, bounded supplier delivery history in `state.db` (100 updates retained per source).
#[derive(Debug, Clone)]
pub struct ScheduleDeliveryMetricsStore {
    gate: Arc<AsyncMutex<()>>,
    memory: Arc<SyncMutex<MetricsMemory>>,
}

impl Default for ScheduleDeliveryMetricsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ScheduleDeliveryMetricsStore {
    pub const HISTORY_PER_SOURCE: usize = 100;

    pub fn new() -> Self {
        Self {
            gate: Arc::new(AsyncMutex::new(())),
            memory: Arc::new(SyncMutex::new(MetricsMemory::default())),
        }
    }

    pub fn snapshot(&self) -> Vec<ScheduleDeliveryMetric> {
        let mem = self.memory.lock();
        let mut entries: Vec<&UpdateEntry> = mem.updates.values().collect();
        entries.sort_by(|a, b| {
            b.metric
                .detected_at_utc
                .cmp(&a.metric.detected_at_utc)
                .then_with(|| b.sequence.cmp(&a.sequence))
        });
        entries
            .into_iter()
            .map(|u| {
                let mut m = u.metric.clone();
                m.stage_milliseconds = u.stages.clone();
                m.worst_queue_wait_milliseconds = worst_queue_wait(u);
                m
            })
            .collect()
    }

    pub fn recipient_snapshot(&self, update_id: &str) -> Vec<ScheduleDeliveryRecipientSnapshot> {
        let mem = self.memory.lock();
        let Some(update) = mem.updates.get(update_id) else {
            return Vec::new();
        };
        update
            .recipients
            .values()
            .map(|(sub_id, r)| ScheduleDeliveryRecipientSnapshot {
                subscription_id: sub_id.clone(),
                status: r.status.clone(),
                accepted_at_utc: r.accepted_at_utc,
                first_accepted_at_utc: r.first_accepted_at_utc,
                progress: r
                    .progress
                    .clone()
                    .unwrap_or_else(|| ScheduleDeliveryRecipientProgress {
                        reason_code: "unknown".to_owned(),
                        has_complete_attempt_history: false,
                        ..ScheduleDeliveryRecipientProgress::default()
                    }),
                publication_key: r.publication_key.clone(),
            })
            .collect()
    }

    pub async fn initialize(&self, database_path: &Path) -> StorageResult<()> {
        let _gate = self.gate.lock().await;
        self.initialize_locked(database_path).await
    }

    /// Atomically checkpoint the worker's pass summary and only changed recipients.
    /// This path shares the C# wire schema without loading all historical rows on startup.
    pub async fn save_checkpoint(
        &self,
        database_path: &Path,
        metric: &ScheduleDeliveryMetric,
        changed: &[ScheduleDeliveryRecipientSnapshot],
    ) -> StorageResult<()> {
        self.save_pass(database_path, metric, changed, None).await
    }

    pub async fn save_pass(
        &self,
        database_path: &Path,
        metric: &ScheduleDeliveryMetric,
        changed: &[ScheduleDeliveryRecipientSnapshot],
        fingerprint: Option<&str>,
    ) -> StorageResult<()> {
        let fingerprint = fingerprint.map(str::to_owned);
        let _gate = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        let mut metric = metric.clone();
        if metric.status == "completed" && !metric.is_complete() {
            metric.status = "partial".into();
        }
        let changed = changed.to_vec();
        run_blocking(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // This diagnostic write shares the publication loop. Do not hold the
            // loop for the normal 30s busy timeout when a writer is contending.
            let mut conn = open_rw_create(&path, 500, true)?;
            ensure_delivery_schema(&conn)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            save_metric_snapshot(&tx, &metric)?;
            // A retry of a pending recipient must never reset the stall timer.
            let progress = changed.iter()
                .filter(|r| matches!(r.status.as_str(),"delivered" | "unchanged"))
                .filter_map(|r| r.accepted_at_utc.or(r.progress.last_decision_at_utc))
                .max();
            if let (Some(version), Some(at)) = (metric.data_api_snapshot_id,progress) {
                if tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('bot_change_inbox') WHERE name='progress_at')",[],|r|r.get::<_,bool>(0))? {
                    tx.execute("UPDATE bot_change_inbox SET progress_at=max(progress_at,?1)
                            WHERE kind='region' AND target=?2 AND version=?3 AND enqueued_at<=?1",
                        params![at.timestamp_millis(),metric.source_key,version])?;
                }
            }
            if let Some(fingerprint) = fingerprint.filter(|_| metric.status == "pending") {
                tx.execute(
                    "INSERT INTO schedule_delivery_recovery(source_key, update_id, fingerprint)
                     VALUES(?1,?2,?3) ON CONFLICT(source_key) DO UPDATE SET
                     update_id = excluded.update_id, fingerprint = excluded.fingerprint",
                    params![metric.source_key, metric.update_id, fingerprint],
                )?;
            }
            for row in changed {
                save_recipient(
                    &tx,
                    &metric.update_id,
                    &row.subscription_id,
                    &Recipient {
                        status: row.status,
                        accepted_at_utc: row.accepted_at_utc,
                        first_accepted_at_utc: row.first_accepted_at_utc,
                        publication_key: row.publication_key,
                        progress: Some(row.progress),
                    },
                )?;
            }
            // A checkpoint is not authorization to delete historical delivery data.
            // Bound the admin query separately from the retention policy.
            tx.commit()?;
            Ok(())
        })
        .await?;
        // A later stateful observe() must reload changes written through this path.
        self.memory.lock().loaded_path = None;
        Ok(())
    }

    // Keep counts, page contents and percentiles on the same SQLite snapshot.
    async fn read_page<T: Default + Send + 'static>(
        path: &Path,
        query: impl FnOnce(&rusqlite::Connection) -> StorageResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        let path = normalize_db_path(path)?;
        run_blocking(move || {
            if !path.try_exists()? {
                return Ok(T::default());
            }
            let conn = open_read_only(&path, 2_000)?;
            let tx = conn.unchecked_transaction()?;
            if !sqlite_table_exists(&tx, "schedule_delivery_updates")? {
                return Ok(T::default());
            }
            query(&tx)
        })
        .await
    }

    pub async fn load_recovery(
        path: &Path,
        source: &str,
    ) -> StorageResult<Option<DeliveryRecovery>> {
        let source = source.to_owned();
        Self::read_page(path, move |conn| {
            if !sqlite_table_exists(conn, "schedule_delivery_recovery")? {
                return Ok(None);
            }
            let data: Option<(String, String)> = conn
                .query_row(
                    "SELECT u.metric_json, r.fingerprint FROM schedule_delivery_recovery r
                         JOIN schedule_delivery_updates u ON u.update_id = r.update_id
                         WHERE r.source_key=?1 AND u.source_key=?1",
                    params![source],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((raw, fingerprint)) = data else {
                return Ok(None);
            };
            let metric =
                ScheduleDeliveryMetric::from(serde_json::from_str::<ScheduleDeliveryMetricWire>(&raw)?);
            if metric.status != "pending" || metric.finished_at_utc.is_some() {
                return Ok(None);
            }
            let mut stmt = conn.prepare("SELECT subscription_id,status,accepted_at_utc,first_accepted_at_utc,
                        publication_key,progress_json FROM schedule_delivery_recipients WHERE update_id=?1 ORDER BY rowid")?;
            let mut cursor = stmt.query(params![metric.update_id])?;
            let mut rows = Vec::new();
            while let Some(row) = cursor.next()? {
                rows.push(read_recipient(row)?);
            }
            Ok(Some(DeliveryRecovery {
                metric,
                rows,
                fingerprint,
            }))
        }).await
    }

    pub async fn overview(path: &Path) -> StorageResult<Vec<ScheduleDeliveryMetric>> {
        Self::read_page(path, |conn| {
            let mut stmt = conn.prepare(
                        "SELECT u.metric_json FROM (SELECT DISTINCT source_key FROM schedule_delivery_updates) AS keys
                         JOIN schedule_delivery_updates u ON u.rowid = (
                             SELECT v.rowid FROM schedule_delivery_updates v WHERE v.source_key=keys.source_key
                             ORDER BY v.detected_at_utc DESC,v.rowid DESC LIMIT 1
                         )
                         ORDER BY u.detected_at_utc DESC,u.rowid DESC")?;
            let mut cursor = stmt.query([])?;
            let mut metrics = Vec::new();
            while let Some(row) = cursor.next()? {
                metrics.push(
                    serde_json::from_str::<ScheduleDeliveryMetricWire>(&row.get::<_, String>(0)?)?.into(),
                );
            }
            Ok(metrics)
        }).await
    }

    pub async fn history_page(
        path: &Path,
        source: &str,
        page: usize,
        size: usize,
    ) -> StorageResult<DeliveryHistoryPage> {
        let source = source.to_owned();
        Self::read_page(path, move |conn| {
            let total:usize = conn.query_row(
                        "SELECT count(*) FROM (SELECT 1 FROM schedule_delivery_updates WHERE source_key=?1 LIMIT ?2)",
                        params![source, Self::HISTORY_PER_SOURCE], |r| r.get(0))?;
            let offset = delivery_page_offset(total, page, size);
            let mut stmt = conn.prepare(
                "SELECT metric_json FROM schedule_delivery_updates WHERE source_key=?1
                                 ORDER BY detected_at_utc DESC,rowid DESC LIMIT ?2 OFFSET ?3",
            )?;
            let mut cursor = stmt.query(params![source, size.min(total - offset), offset])?;
            let mut rows = Vec::new();
            while let Some(row) = cursor.next()? {
                rows.push(
                    serde_json::from_str::<ScheduleDeliveryMetricWire>(&row.get::<_, String>(0)?)?.into(),
                );
            }
            Ok(DeliveryHistoryPage { rows, total })
        }).await
    }

    pub async fn load_update(
        path: &Path,
        id: &str,
    ) -> StorageResult<Option<(ScheduleDeliveryMetric, usize)>> {
        let id = id.to_owned();
        Self::read_page(path, move |conn| {
            let row:Option<(String,usize)>=conn.query_row(
                        "SELECT metric_json, (SELECT COUNT(*) FROM schedule_delivery_updates v
                         WHERE v.source_key=u.source_key AND (v.detected_at_utc,v.rowid) > (u.detected_at_utc,u.rowid))
                         FROM schedule_delivery_updates u WHERE update_id=?1",
                        params![id], |row| Ok((row.get(0)?,row.get(1)?))).optional()?;
            let Some((raw, pos)) = row else {
                return Ok(None);
            };
            Ok(Some((
                serde_json::from_str::<ScheduleDeliveryMetricWire>(&raw)?.into(),
                pos,
            )))
        }).await
    }

    pub async fn recipient_page(
        path: &Path,
        metric: &ScheduleDeliveryMetric,
        all: bool,
        page: usize,
        size: usize,
    ) -> StorageResult<DeliveryRecipientsPage> {
        let id = metric.update_id.clone();
        let detected = metric.detected_at_utc;
        let legacy_id = id.clone();
        let page_result=Self::read_page(path,move |conn| {
            if !sqlite_table_exists(conn, "schedule_delivery_recipients")? {
                return Ok(Some(DeliveryRecipientsPage::default()));
            }
            let mut stmt=match conn.prepare("SELECT subscription_id,status,accepted_at_utc,first_accepted_at_utc,
                            publication_key,progress_json FROM schedule_delivery_recipients WHERE update_id=?1
                            AND (?2 OR status IN ('pending','failed','superseded'))
                            ORDER BY CASE status WHEN 'failed' THEN 0 WHEN 'pending' THEN 1 ELSE 2 END,
                            subscription_id COLLATE NOCASE,subscription_id LIMIT ?3 OFFSET ?4") {
                        Ok(s)=>s,
                        Err(rusqlite::Error::SqliteFailure(_,Some(msg))) if msg.contains("no such column") => return Ok(None),
                        Err(error)=>return Err(error.into()),
                    };
            let (saved,total):(usize,usize)=conn.query_row(
                        "SELECT count(*), count(CASE WHEN ?2 OR status IN ('pending','failed','superseded') THEN 1 END)
                         FROM schedule_delivery_recipients WHERE update_id=?1",
                        params![id,all],|r| Ok((r.get(0)?,r.get(1)?)))?;
            let offset = delivery_page_offset(total, page, size);
            let mut cursor = stmt.query(params![id, all, size.min(total - offset), offset])?;
            let mut rows = Vec::new();
            while let Some(row) = cursor.next()? {
                rows.push(read_recipient(row)?);
            }
            // Only the two nearest-rank timestamps cross the SQLite boundary.
            let mut ranks=conn.prepare("WITH times AS (
                        SELECT accepted_at_utc, ROW_NUMBER() OVER (ORDER BY accepted_at_utc) AS pos,
                        COUNT(*) OVER () AS n FROM schedule_delivery_recipients
                        WHERE update_id=?1 AND status='delivered' AND julianday(accepted_at_utc)>=julianday(?2))
                        SELECT n,accepted_at_utc FROM times WHERE pos IN ((n*50+99)/100,(n*95+99)/100) ORDER BY pos")?;
            let mut times = ranks.query(params![id, format_dotnet_offset_o(detected)])?;
            let mut percentiles = None;
            while let Some(row) = times.next()? {
                if let Some(value) = parse_dotnet_datetime_utc(&row.get::<_, String>(1)?) {
                    let ms = (value - detected).num_milliseconds().max(0) as f64;
                    let entry = percentiles.get_or_insert((row.get::<_, usize>(0)?, ms, ms));
                    entry.2 = ms;
                }
            }
            Ok(Some(DeliveryRecipientsPage {
                rows,
                total,
                saved,
                percentiles,
            }))
        }).await?;
        if let Some(result) = page_result {
            return Ok(result);
        }
        let legacy = Self::load_recipients_from_disk(path, &legacy_id).await?;
        Ok(DeliveryRecipientsPage::paged(
            legacy, detected, all, page, size,
        ))
    }

    /// Lightweight read-only query for the most recent `limit` delivery update summaries.
    ///
    /// Unlike `initialize()`, this reads ONLY `schedule_delivery_updates` without loading
    /// tens of thousands of `schedule_delivery_recipients` rows or taking DDL write locks.
    pub async fn load_recent_metrics_from_disk(
        database_path: &Path,
        limit: usize,
    ) -> StorageResult<Vec<ScheduleDeliveryMetric>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let path = normalize_db_path(database_path)?;
        if !path.exists() {
            return Ok(Vec::new());
        }
        run_blocking(move || load_recent_updates_read_only(&path, limit)).await
    }

    /// Lightweight read-only query for recipient diagnostics of a single `update_id`.
    ///
    /// Unlike `initialize()`, this queries ONLY rows matching `update_id` via its primary key
    /// instead of deserializing the entire `schedule_delivery_recipients` table.
    pub async fn load_recipients_from_disk(
        database_path: &Path,
        update_id: &str,
    ) -> StorageResult<Vec<ScheduleDeliveryRecipientSnapshot>> {
        let trimmed = update_id.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let path = normalize_db_path(database_path)?;
        if !path.exists() {
            return Ok(Vec::new());
        }
        let uid = trimmed.to_owned();
        let fallback_path = path.clone();
        match run_blocking(move || load_update_recipients_read_only(&path, &uid)).await {
            Ok(Some(rows)) => Ok(rows),
            Ok(None) => {
                // Legacy schema missing newer recipient columns; fall back to full migration path.
                let fresh = Self::new();
                fresh.initialize(&fallback_path).await?;
                Ok(fresh.recipient_snapshot(trimmed))
            }
            Err(err) => Err(err),
        }
    }

    async fn initialize_locked(&self, database_path: &Path) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        {
            let mem = self.memory.lock();
            if mem.loaded_path.as_deref() == Some(path.as_path()) {
                return Ok(());
            }
        }
        let path_clone = path.clone();
        let loaded = run_blocking(move || load_all_from_disk(&path_clone)).await?;
        let mut mem = self.memory.lock();
        mem.baselines = loaded.0;
        mem.updates = loaded.1;
        mem.sequence = loaded.2;
        mem.loaded_path = Some(path);
        Ok(())
    }

    pub async fn observe(
        &self,
        database_path: &Path,
        req: ObserveDeliveryRequest,
    ) -> StorageResult<Option<ScheduleDeliveryObservation>> {
        if req.days.is_empty() {
            return Ok(None);
        }
        let _gate = self.gate.lock().await;
        self.initialize_locked(database_path).await?;
        let path = normalize_db_path(database_path)?;

        let (original_baseline, previous_backup, created_id, to_persist) = {
            let mut mem = self.memory.lock();
            let original_baseline = mem.baselines.get(&req.source_key).cloned();
            let mut previous_backup: Option<(String, ScheduleDeliveryMetric)> = None;
            let mut created_update: Option<UpdateEntry> = None;
            let mut previous_update_to_save: Option<UpdateEntry> = None;

            let baseline = match mem.baselines.get(&req.source_key).cloned() {
                None => Baseline {
                    days: req.days.clone(),
                    slots: req.slots.clone(),
                    stamp: req.source_updated_at_utc,
                    active_id: None,
                },
                Some(known) => {
                    if let (Some(incoming), Some(newest)) = (req.source_updated_at_utc, known.stamp)
                    {
                        if incoming < newest {
                            return Ok(None);
                        }
                    }
                    let changed = req.slots != known.slots
                        || req
                            .days
                            .iter()
                            .any(|(day, hash)| known.days.get(day) != Some(hash));
                    if !changed {
                        if req.source_updated_at_utc == known.stamp
                            && req.days.len() == known.days.len()
                        {
                            return Ok(known.active_id.map(|id| ScheduleDeliveryObservation {
                                source_key: req.source_key,
                                update_id: id,
                            }));
                        }
                        Baseline {
                            days: req.days.clone(),
                            slots: known.slots,
                            stamp: req.source_updated_at_utc.or(known.stamp),
                            active_id: known.active_id,
                        }
                    } else {
                        let new_id = Uuid::new_v4().simple().to_string();
                        if let Some(active_id) = &known.active_id {
                            if let Some(prev) = mem.updates.get_mut(active_id) {
                                previous_backup = Some((active_id.clone(), prev.metric.clone()));
                                if prev.metric.finished_at_utc.is_none()
                                    && matches!(prev.metric.status.as_str(), "pending" | "partial")
                                {
                                    prev.metric.status = "superseded".to_owned();
                                    prev.metric.finished_at_utc = Some(req.detected_at_utc);
                                }
                                previous_update_to_save = Some(prev.clone());
                            }
                        }

                        mem.sequence = mem.sequence.saturating_add(1);
                        let seq = mem.sequence;
                        let mut recipients = HashMap::new();
                        let pub_keys_ci: HashMap<String, String> = req
                            .publication_keys
                            .as_ref()
                            .map(|m| {
                                m.iter()
                                    .map(|(k, v)| (k.to_lowercase(), v.clone()))
                                    .collect()
                            })
                            .unwrap_or_default();

                        for sub in &req.subscription_ids {
                            if sub.trim().is_empty() {
                                continue;
                            }
                            let key_ci = sub.to_lowercase();
                            if recipients.contains_key(&key_ci) {
                                continue;
                            }
                            let pub_key = pub_keys_ci
                                .get(&key_ci)
                                .filter(|k| !k.trim().is_empty())
                                .cloned();
                            recipients.insert(
                                key_ci,
                                (
                                    sub.clone(),
                                    Recipient {
                                        status: "pending".to_owned(),
                                        accepted_at_utc: None,
                                        first_accepted_at_utc: None,
                                        publication_key: pub_key,
                                        progress: Some(ScheduleDeliveryRecipientProgress {
                                            last_decision_at_utc: Some(req.detected_at_utc),
                                            ..ScheduleDeliveryRecipientProgress::default()
                                        }),
                                    },
                                ),
                            );
                        }

                        let expected = i32::try_from(recipients.len()).unwrap_or(i32::MAX);
                        let (status, finished_at_utc) = if expected == 0 {
                            ("completed".to_owned(), Some(req.detected_at_utc))
                        } else {
                            ("pending".to_owned(), None)
                        };

                        let observed_at = req
                            .api_snapshot
                            .as_ref()
                            .and_then(|s| s.observed_at_utc)
                            .filter(|&obs| obs <= req.detected_at_utc);

                        let entry = UpdateEntry {
                            metric: ScheduleDeliveryMetric {
                                source_key: req.source_key.clone(),
                                source_name: req.source_name.clone(),
                                update_id: new_id.clone(),
                                detected_at_utc: req.detected_at_utc,
                                source_updated_at_utc: req.source_updated_at_utc,
                                data_api_snapshot_id: req
                                    .api_snapshot
                                    .as_ref()
                                    .map(|s| s.snapshot_id),
                                data_api_observed_at_utc: observed_at,
                                finished_at_utc,
                                status,
                                expected,
                                delivered: 0,
                                unchanged: 0,
                                failed: 0,
                                superseded: 0,
                                excluded: 0,
                                first_delivery_milliseconds: None,
                                worst_delivery_milliseconds: None,
                                worst_queue_wait_milliseconds: None,
                                stage_milliseconds: BTreeMap::new(),
                            },
                            sequence: seq,
                            recipients,
                            stages: BTreeMap::new(),
                        };
                        mem.updates.insert(new_id.clone(), entry.clone());
                        created_update = Some(entry);
                        Baseline {
                            days: req.days.clone(),
                            slots: req.slots.clone(),
                            stamp: req.source_updated_at_utc,
                            active_id: Some(new_id),
                        }
                    }
                }
            };

            let created_id = created_update.as_ref().map(|u| u.metric.update_id.clone());
            mem.baselines
                .insert(req.source_key.clone(), baseline.clone());
            (
                original_baseline,
                previous_backup,
                created_id,
                (
                    req.source_key.clone(),
                    baseline,
                    previous_update_to_save,
                    created_update,
                ),
            )
        };

        let active_id_out = to_persist.1.active_id.clone();
        let source_key_out = to_persist.0.clone();
        let had_created = to_persist.3.is_some();

        let persist_result = run_blocking(move || {
            let (source_key, baseline, previous, created) = to_persist;
            let mut conn = open_rw_create(&path, 30_000, true)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            save_baseline(&tx, &source_key, &baseline)?;
            if let Some(prev) = &previous {
                save_metric(&tx, prev)?;
            }
            if let Some(created_u) = &created {
                save_metric(&tx, created_u)?;
                for (sub_id, recipient) in created_u.recipients.values() {
                    save_recipient(&tx, &created_u.metric.update_id, sub_id, recipient)?;
                }
                tx.execute(
                    "DELETE FROM schedule_delivery_updates
                     WHERE source_key = ?1 AND update_id NOT IN (
                         SELECT update_id FROM schedule_delivery_updates
                         WHERE source_key = ?1
                         ORDER BY detected_at_utc DESC, rowid DESC
                         LIMIT 100
                     );",
                    params![source_key],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = persist_result {
            let mut mem = self.memory.lock();
            match original_baseline {
                Some(orig) => {
                    mem.baselines.insert(source_key_out, orig);
                }
                None => {
                    mem.baselines.remove(&source_key_out);
                }
            }
            if let Some(cid) = created_id {
                mem.updates.remove(&cid);
            }
            if let Some((pid, prev_metric)) = previous_backup {
                if let Some(u) = mem.updates.get_mut(&pid) {
                    u.metric = prev_metric;
                }
            }
            mem.loaded_path = None;
            return Err(err);
        }

        if had_created {
            let mut mem = self.memory.lock();
            let mut same_source: Vec<(String, DateTime<Utc>, i64)> = mem
                .updates
                .values()
                .filter(|u| u.metric.source_key == source_key_out)
                .map(|u| {
                    (
                        u.metric.update_id.clone(),
                        u.metric.detected_at_utc,
                        u.sequence,
                    )
                })
                .collect();
            same_source.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
            for (stale_id, _, _) in same_source.into_iter().skip(Self::HISTORY_PER_SOURCE) {
                mem.updates.remove(&stale_id);
            }
        }

        Ok(active_id_out.map(|update_id| ScheduleDeliveryObservation {
            source_key: source_key_out,
            update_id,
        }))
    }

    pub fn record_accepted(
        &self,
        observation: Option<&ScheduleDeliveryObservation>,
        subscription_id: &str,
        accepted_at_utc: DateTime<Utc>,
    ) {
        let Some(obs) = observation else {
            return;
        };
        let mut mem = self.memory.lock();
        if let Some(update) = mem.updates.get_mut(&obs.update_id) {
            record_accepted_in_update(update, subscription_id, accepted_at_utc);
        }
    }

    pub fn record_stage(
        &self,
        observation: Option<&ScheduleDeliveryObservation>,
        stage: &str,
        elapsed: Duration,
    ) {
        let Some(obs) = observation else {
            return;
        };
        if elapsed < Duration::zero() {
            return;
        }
        let ms = (elapsed.num_nanoseconds().unwrap_or(0) as f64) / 1_000_000.0;
        let mut mem = self.memory.lock();
        if let Some(update) = mem.updates.get_mut(&obs.update_id) {
            if update.metric.finished_at_utc.is_none() {
                let entry = update.stages.entry(stage.to_owned()).or_insert(0.0);
                *entry += ms;
            }
        }
    }

    pub async fn record_accepted_async(
        &self,
        database_path: &Path,
        observation: Option<&ScheduleDeliveryObservation>,
        subscription_id: &str,
        accepted_at_utc: DateTime<Utc>,
    ) -> StorageResult<()> {
        let Some(obs) = observation else {
            return Ok(());
        };
        let _gate = self.gate.lock().await;
        self.initialize_locked(database_path).await?;
        let path = normalize_db_path(database_path)?;
        let key_ci = subscription_id.to_lowercase();

        let Some((prev_sub_id, prev_recipient, prev_metric, metric_snapshot, new_recipient)) = ({
            let mut mem = self.memory.lock();
            let Some(update) = mem.updates.get_mut(&obs.update_id) else {
                return Ok(());
            };
            let Some((stored_id, previous)) = update.recipients.get(&key_ci).cloned() else {
                return Ok(());
            };
            if is_final_recipient_status(&previous.status) {
                return Ok(());
            }
            let prev_metric = update.metric.clone();
            record_accepted_in_update(update, subscription_id, accepted_at_utc);
            let new_rec = update
                .recipients
                .get(&key_ci)
                .map(|(_, r)| r.clone())
                .unwrap_or_else(|| previous.clone());
            Some((
                stored_id,
                previous,
                prev_metric,
                build_metric_snapshot(update),
                new_rec,
            ))
        }) else {
            return Ok(());
        };

        let update_id = obs.update_id.clone();
        let sub_for_db = prev_sub_id.clone();
        let res = run_blocking(move || {
            let mut conn = open_rw_create(&path, 30_000, true)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            save_recipient(&tx, &update_id, &sub_for_db, &new_recipient)?;
            save_metric_snapshot(&tx, &metric_snapshot)?;
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = res {
            let mut mem = self.memory.lock();
            if let Some(u) = mem.updates.get_mut(&obs.update_id) {
                u.recipients.insert(key_ci, (prev_sub_id, prev_recipient));
                u.metric = prev_metric;
            }
            mem.loaded_path = None;
            return Err(err);
        }
        Ok(())
    }

    pub async fn record_recipient(
        &self,
        database_path: &Path,
        observation: Option<&ScheduleDeliveryObservation>,
        outcome: RecordRecipientOutcome,
    ) -> StorageResult<()> {
        let Some(obs) = observation else {
            return Ok(());
        };
        let _gate = self.gate.lock().await;
        self.initialize_locked(database_path).await?;
        let path = normalize_db_path(database_path)?;
        let key_ci = outcome.subscription_id.to_lowercase();

        let (stored_id, prev_recipient, prev_metric, metric_snapshot, new_recipient) =
            {
                let mut mem = self.memory.lock();
                let Some(update) = mem.updates.get_mut(&obs.update_id) else {
                    return Ok(());
                };
                let Some((stored_id, previous)) = update.recipients.get(&key_ci).cloned() else {
                    return Ok(());
                };
                if is_final_recipient_status(&previous.status) {
                    return Ok(());
                }
                let prev_metric = update.metric.clone();
                let status = if outcome.superseded {
                    "superseded"
                } else if outcome.success {
                    if outcome.published || previous.accepted_at_utc.is_some() {
                        "delivered"
                    } else {
                        "unchanged"
                    }
                } else {
                    "failed"
                };

                let mut progress = previous.progress.clone().unwrap_or_else(|| {
                    ScheduleDeliveryRecipientProgress {
                        has_complete_attempt_history: false,
                        ..ScheduleDeliveryRecipientProgress::default()
                    }
                });
                progress.reason_code = if matches!(status, "delivered" | "unchanged") {
                    status.to_owned()
                } else if !matches!(progress.reason_code.as_str(), "queued" | "publishing") {
                    progress.reason_code
                } else {
                    status.to_owned()
                };
                if status != "failed" {
                    progress.retry_not_before_utc = None;
                }
                progress.last_decision_at_utc = Some(outcome.completed_at_utc);

                let new_rec = Recipient {
                    status: status.to_owned(),
                    progress: Some(progress),
                    ..previous.clone()
                };
                update
                    .recipients
                    .insert(key_ci.clone(), (stored_id.clone(), new_rec.clone()));
                recalculate(update, outcome.completed_at_utc);
                (
                    stored_id,
                    previous,
                    prev_metric,
                    build_metric_snapshot(update),
                    new_rec,
                )
            };

        let update_id = obs.update_id.clone();
        let sub_for_db = stored_id.clone();
        let res = run_blocking(move || {
            let mut conn = open_rw_create(&path, 30_000, true)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            save_recipient(&tx, &update_id, &sub_for_db, &new_recipient)?;
            save_metric_snapshot(&tx, &metric_snapshot)?;
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = res {
            let mut mem = self.memory.lock();
            if let Some(u) = mem.updates.get_mut(&obs.update_id) {
                u.recipients.insert(key_ci, (stored_id, prev_recipient));
                u.metric = prev_metric;
            }
            mem.loaded_path = None;
            return Err(err);
        }
        Ok(())
    }

    pub async fn reconcile_recipients(
        &self,
        database_path: &Path,
        source_key: &str,
        enabled_subscription_ids: &[String],
        now_utc: DateTime<Utc>,
    ) -> StorageResult<()> {
        self.initialize(database_path).await?;
        let enabled: HashSet<String> = enabled_subscription_ids
            .iter()
            .map(|s| s.to_lowercase())
            .collect();
        let removed: Vec<(ScheduleDeliveryObservation, String)> = {
            let mem = self.memory.lock();
            mem.updates
                .values()
                .filter(|u| {
                    u.metric.source_key == source_key
                        && matches!(u.metric.status.as_str(), "pending" | "partial")
                })
                .flat_map(|u| {
                    let obs = ScheduleDeliveryObservation {
                        source_key: source_key.to_owned(),
                        update_id: u.metric.update_id.clone(),
                    };
                    u.recipients
                        .iter()
                        .filter(|(k_ci, (_, r))| {
                            matches!(r.status.as_str(), "pending" | "failed")
                                && !enabled.contains(*k_ci)
                        })
                        .map(move |(_, (sub_id, _))| (obs.clone(), sub_id.clone()))
                })
                .collect()
        };
        for (obs, sub_id) in removed {
            self.record_recipient(
                database_path,
                Some(&obs),
                RecordRecipientOutcome {
                    subscription_id: sub_id,
                    success: false,
                    published: false,
                    superseded: true,
                    completed_at_utc: now_utc,
                },
            )
            .await?;
        }
        Ok(())
    }

    pub async fn update_publication_key(
        &self,
        database_path: &Path,
        observation: Option<&ScheduleDeliveryObservation>,
        subscription_id: &str,
        expected_key: &str,
        new_key: &str,
    ) -> StorageResult<bool> {
        let Some(obs) = observation else {
            return Ok(false);
        };
        if expected_key.trim().is_empty() || new_key.trim().is_empty() {
            return Ok(false);
        }
        let _gate = self.gate.lock().await;
        self.initialize_locked(database_path).await?;
        let path = normalize_db_path(database_path)?;
        let key_ci = subscription_id.to_lowercase();

        let (stored_id, prev_recipient, new_recipient) = {
            let mut mem = self.memory.lock();
            let Some(update) = mem.updates.get_mut(&obs.update_id) else {
                return Ok(false);
            };
            if update.metric.source_key != obs.source_key
                || update.metric.status == "superseded"
                || update.metric.finished_at_utc.is_some()
            {
                return Ok(false);
            }
            let Some((stored_id, previous)) = update.recipients.get(&key_ci).cloned() else {
                return Ok(false);
            };
            if !matches!(previous.status.as_str(), "pending" | "failed")
                || previous.publication_key.as_deref() != Some(expected_key)
            {
                return Ok(false);
            }
            if expected_key == new_key {
                return Ok(true);
            }
            let next_rec = Recipient {
                publication_key: Some(new_key.to_owned()),
                ..previous.clone()
            };
            update
                .recipients
                .insert(key_ci.clone(), (stored_id.clone(), next_rec.clone()));
            (stored_id, previous, next_rec)
        };

        let update_id = obs.update_id.clone();
        let sub_for_db = stored_id.clone();
        let res = run_blocking(move || {
            let mut conn = open_rw_create(&path, 30_000, true)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            save_recipient(&tx, &update_id, &sub_for_db, &new_recipient)?;
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = res {
            let mut mem = self.memory.lock();
            if let Some(u) = mem.updates.get_mut(&obs.update_id) {
                u.recipients.insert(key_ci, (stored_id, prev_recipient));
            }
            mem.loaded_path = None;
            return Err(err);
        }
        Ok(true)
    }

    pub fn capture_blocked_recipients(
        &self,
        recipients: &[ScheduleDeliveryRecipientKey],
    ) -> Vec<ScheduleDeliveryRecipientExclusion> {
        let mem = self.memory.lock();
        let mut seen = HashSet::new();
        let mut captured = Vec::new();
        for key in recipients {
            if !seen.insert(key) {
                continue;
            }
            if let Some(ex) = try_capture_blocked(&mem, key, None, false) {
                captured.push(ex);
            }
        }
        captured
    }

    pub fn capture_blocked_publication_recipient(
        &self,
        observation: Option<&ScheduleDeliveryObservation>,
        key: &ScheduleDeliveryRecipientKey,
    ) -> Option<ScheduleDeliveryRecipientExclusion> {
        let obs = observation?;
        if obs.source_key != key.source_key {
            return None;
        }
        let mem = self.memory.lock();
        try_capture_blocked(&mem, key, Some(&obs.update_id), true)
    }

    pub async fn exclude_blocked_recipients(
        &self,
        database_path: &Path,
        exclusions: &[ScheduleDeliveryRecipientExclusion],
        now_utc: DateTime<Utc>,
    ) -> StorageResult<()> {
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for ex in exclusions {
            if seen.insert(ex.clone()) {
                unique.push(ex.clone());
            }
        }
        if unique.is_empty() {
            return Ok(());
        }

        let _gate = self.gate.lock().await;
        self.initialize_locked(database_path).await?;
        let path = normalize_db_path(database_path)?;

        let (prev_metrics, changes, updated_entries) = {
            let mut mem = self.memory.lock();
            let mut prev_metrics: HashMap<String, ScheduleDeliveryMetric> = HashMap::new();
            let mut changes: Vec<(String, String, String, Recipient, Recipient)> = Vec::new();

            for ex in &unique {
                if ex.publication_key.trim().is_empty() {
                    continue;
                }
                let Some(update) = mem.updates.get_mut(&ex.update_id) else {
                    continue;
                };
                if update.metric.source_key != ex.source_key || update.metric.status == "superseded"
                {
                    continue;
                }
                let key_ci = ex.subscription_id.to_lowercase();
                let Some((stored_id, prev_rec)) = update.recipients.get(&key_ci).cloned() else {
                    continue;
                };
                if prev_rec.publication_key.as_deref() != Some(ex.publication_key.as_str())
                    || !matches!(
                        prev_rec.status.as_str(),
                        "pending" | "failed" | "superseded"
                    )
                {
                    continue;
                }
                prev_metrics
                    .entry(ex.update_id.clone())
                    .or_insert_with(|| update.metric.clone());
                let mut progress = prev_rec.progress.clone().unwrap_or_default();
                progress.reason_code = "blocked".to_owned();
                progress.retry_not_before_utc = None;
                progress.last_decision_at_utc = Some(now_utc);
                let excluded_rec = Recipient {
                    status: "excluded".to_owned(),
                    progress: Some(progress),
                    ..prev_rec.clone()
                };
                update
                    .recipients
                    .insert(key_ci.clone(), (stored_id.clone(), excluded_rec.clone()));
                changes.push((
                    ex.update_id.clone(),
                    key_ci,
                    stored_id,
                    prev_rec,
                    excluded_rec,
                ));
            }

            if changes.is_empty() {
                return Ok(());
            }

            let mut updated_entries = Vec::new();
            for uid in prev_metrics.keys() {
                if let Some(u) = mem.updates.get_mut(uid) {
                    recalculate(u, now_utc);
                    recalculate_acceptance_times(u);
                    updated_entries.push(u.clone());
                }
            }
            (prev_metrics, changes, updated_entries)
        };

        let db_changes: Vec<(String, String, Recipient)> = changes
            .iter()
            .map(|(uid, _, sub_id, _, cur)| (uid.clone(), sub_id.clone(), cur.clone()))
            .collect();

        let res = run_blocking(move || {
            let mut conn = open_rw_create(&path, 30_000, true)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (uid, sub_id, rec) in &db_changes {
                save_recipient(&tx, uid, sub_id, rec)?;
            }
            for u in &updated_entries {
                save_metric(&tx, u)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = res {
            let mut mem = self.memory.lock();
            for (uid, key_ci, stored_id, prev_rec, _) in changes {
                if let Some(u) = mem.updates.get_mut(&uid) {
                    u.recipients.insert(key_ci, (stored_id, prev_rec));
                }
            }
            for (uid, prev_m) in prev_metrics {
                if let Some(u) = mem.updates.get_mut(&uid) {
                    u.metric = prev_m;
                }
            }
            mem.loaded_path = None;
            return Err(err);
        }
        Ok(())
    }

    pub async fn record_attempt(
        &self,
        database_path: &Path,
        observation: Option<&ScheduleDeliveryObservation>,
        subscription_id: &str,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<()> {
        self.record_progress(
            database_path,
            observation,
            ProgressUpdateParams {
                subscription_id,
                reason: "publishing",
                error: None,
                retry_not_before_utc: None,
                now_utc,
                attempt: true,
            },
        )
        .await
    }

    pub async fn record_deferred(
        &self,
        database_path: &Path,
        observation: Option<&ScheduleDeliveryObservation>,
        deferred: RecordDeferredDelivery,
    ) -> StorageResult<()> {
        self.record_progress(
            database_path,
            observation,
            ProgressUpdateParams {
                subscription_id: &deferred.subscription_id,
                reason: &deferred.reason,
                error: deferred.error.as_deref(),
                retry_not_before_utc: deferred.retry_not_before_utc,
                now_utc: deferred.now_utc,
                attempt: false,
            },
        )
        .await
    }

    async fn record_progress(
        &self,
        database_path: &Path,
        observation: Option<&ScheduleDeliveryObservation>,
        params_in: ProgressUpdateParams<'_>,
    ) -> StorageResult<()> {
        let Some(obs) = observation else {
            return Ok(());
        };
        let ProgressUpdateParams {
            subscription_id,
            reason,
            error,
            retry_not_before_utc,
            now_utc,
            attempt,
        } = params_in;
        let clean_reason: String = if reason.trim().is_empty() {
            "queued".to_owned()
        } else {
            reason.trim().chars().take(80).collect()
        };
        let clean_error: Option<String> = error.map(|e| e.chars().take(500).collect());

        let _gate = self.gate.lock().await;
        self.initialize_locked(database_path).await?;
        let path = normalize_db_path(database_path)?;
        let key_ci = subscription_id.to_lowercase();

        let (stored_id, prev_rec, prev_metric, metric_snapshot, new_rec) = {
            let mut mem = self.memory.lock();
            let Some(update) = mem.updates.get_mut(&obs.update_id) else {
                return Ok(());
            };
            if update.metric.source_key != obs.source_key || update.metric.finished_at_utc.is_some()
            {
                return Ok(());
            }
            let Some((stored_id, previous)) = update.recipients.get(&key_ci).cloned() else {
                return Ok(());
            };
            if is_final_recipient_status(&previous.status) {
                return Ok(());
            }
            let progress =
                previous
                    .progress
                    .clone()
                    .unwrap_or_else(|| ScheduleDeliveryRecipientProgress {
                        has_complete_attempt_history: false,
                        ..ScheduleDeliveryRecipientProgress::default()
                    });
            if !attempt
                && progress.reason_code == clean_reason
                && progress.retry_not_before_utc == retry_not_before_utc
                && (clean_error.is_none() || progress.last_error == clean_error)
            {
                return Ok(());
            }

            let prev_metric = update.metric.clone();
            let next_progress = ScheduleDeliveryRecipientProgress {
                attempts: if attempt {
                    progress.attempts.saturating_add(1)
                } else {
                    progress.attempts
                },
                has_complete_attempt_history: progress.has_complete_attempt_history,
                first_attempt_at_utc: if attempt && progress.has_complete_attempt_history {
                    progress.first_attempt_at_utc.or(Some(now_utc))
                } else {
                    progress.first_attempt_at_utc
                },
                last_attempt_at_utc: if attempt {
                    Some(now_utc)
                } else {
                    progress.last_attempt_at_utc
                },
                last_decision_at_utc: Some(now_utc),
                reason_code: clean_reason,
                last_error: clean_error.or(progress.last_error),
                retry_not_before_utc,
            };
            let next_rec = Recipient {
                progress: Some(next_progress),
                ..previous.clone()
            };
            update
                .recipients
                .insert(key_ci.clone(), (stored_id.clone(), next_rec.clone()));
            (
                stored_id,
                previous,
                prev_metric,
                build_metric_snapshot(update),
                next_rec,
            )
        };

        let update_id = obs.update_id.clone();
        let sub_for_db = stored_id.clone();
        let res = run_blocking(move || {
            let mut conn = open_rw_create(&path, 30_000, true)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            save_recipient(&tx, &update_id, &sub_for_db, &new_rec)?;
            save_metric_snapshot(&tx, &metric_snapshot)?;
            tx.commit()?;
            Ok(())
        })
        .await;

        if let Err(err) = res {
            let mut mem = self.memory.lock();
            if let Some(u) = mem.updates.get_mut(&obs.update_id) {
                u.recipients.insert(key_ci, (stored_id, prev_rec));
                u.metric = prev_metric;
            }
            mem.loaded_path = None;
            return Err(err);
        }
        Ok(())
    }
}

fn is_final_recipient_status(status: &str) -> bool {
    matches!(
        status,
        "delivered" | "unchanged" | "superseded" | "excluded"
    )
}

fn elapsed_ms(later: DateTime<Utc>, earlier: DateTime<Utc>) -> f64 {
    let diff = later - earlier;
    let ns = diff
        .num_nanoseconds()
        .unwrap_or_else(|| diff.num_milliseconds().saturating_mul(1_000_000));
    ((ns as f64) / 1_000_000.0).max(0.0)
}

fn record_accepted_in_update(
    update: &mut UpdateEntry,
    subscription_id: &str,
    accepted_at_utc: DateTime<Utc>,
) {
    let key_ci = subscription_id.to_lowercase();
    let Some((_, recipient)) = update.recipients.get_mut(&key_ci) else {
        return;
    };
    if is_final_recipient_status(&recipient.status) {
        return;
    }
    let first = match recipient.first_accepted_at_utc {
        Some(known_first) => Some(if accepted_at_utc < known_first {
            accepted_at_utc
        } else {
            known_first
        }),
        None => {
            if recipient.accepted_at_utc.is_none() {
                Some(accepted_at_utc)
            } else {
                None
            }
        }
    };
    let last = match recipient.accepted_at_utc {
        Some(known_last) if known_last > accepted_at_utc => known_last,
        _ => accepted_at_utc,
    };
    recipient.accepted_at_utc = Some(last);
    recipient.first_accepted_at_utc = first;

    if update.metric.excluded > 0 {
        recalculate_acceptance_times(update);
        return;
    }

    let elapsed = elapsed_ms(accepted_at_utc, update.metric.detected_at_utc);
    update.metric.first_delivery_milliseconds = Some(
        update
            .metric
            .first_delivery_milliseconds
            .map_or(elapsed, |prev| prev.min(elapsed)),
    );
    update.metric.worst_delivery_milliseconds = Some(
        update
            .metric
            .worst_delivery_milliseconds
            .map_or(elapsed, |prev| prev.max(elapsed)),
    );
}

fn recalculate(update: &mut UpdateEntry, now: DateTime<Utc>) {
    let mut delivered = 0i32;
    let mut unchanged = 0i32;
    let mut failed = 0i32;
    let mut superseded = 0i32;
    let mut excluded = 0i32;
    for (_, r) in update.recipients.values() {
        match r.status.as_str() {
            "delivered" => delivered += 1,
            "unchanged" => unchanged += 1,
            "failed" => failed += 1,
            "superseded" => superseded += 1,
            "excluded" => excluded += 1,
            _ => {}
        }
    }
    let total = i32::try_from(update.recipients.len()).unwrap_or(i32::MAX);
    let expected = total - excluded;
    let complete = delivered + unchanged == expected;
    let settled = delivered + unchanged + superseded == expected;
    let terminal = update.metric.status == "superseded";

    update.metric.expected = expected;
    update.metric.excluded = excluded;
    update.metric.delivered = delivered;
    update.metric.unchanged = unchanged;
    update.metric.failed = failed;
    update.metric.superseded = superseded;
    update.metric.status = if terminal {
        "superseded".to_owned()
    } else if complete {
        "completed".to_owned()
    } else if failed > 0 || superseded > 0 {
        "partial".to_owned()
    } else {
        "pending".to_owned()
    };
    update.metric.finished_at_utc = if terminal {
        update.metric.finished_at_utc
    } else if settled {
        Some(now)
    } else {
        None
    };
}

fn recalculate_acceptance_times(update: &mut UpdateEntry) {
    let accepted: Vec<&Recipient> = update
        .recipients
        .values()
        .map(|(_, r)| r)
        .filter(|r| r.status != "excluded" && r.accepted_at_utc.is_some())
        .collect();
    if accepted.is_empty() {
        update.metric.first_delivery_milliseconds = None;
        update.metric.worst_delivery_milliseconds = None;
        return;
    }
    let all_have_first = accepted.iter().all(|r| r.first_accepted_at_utc.is_some());
    update.metric.first_delivery_milliseconds = if all_have_first {
        accepted
            .iter()
            .filter_map(|r| r.first_accepted_at_utc)
            .min()
            .map(|min_dt| elapsed_ms(min_dt, update.metric.detected_at_utc))
    } else {
        None
    };
    update.metric.worst_delivery_milliseconds = accepted
        .iter()
        .filter_map(|r| r.accepted_at_utc)
        .max()
        .map(|max_dt| elapsed_ms(max_dt, update.metric.detected_at_utc));
}

fn worst_queue_wait(update: &UpdateEntry) -> Option<f64> {
    update
        .recipients
        .values()
        .map(|(_, r)| r)
        .filter(|r| r.status != "excluded")
        .filter_map(|r| r.progress.as_ref()?.first_attempt_at_utc)
        .map(|first| elapsed_ms(first, update.metric.detected_at_utc))
        .fold(None, |acc: Option<f64>, val| {
            Some(acc.map_or(val, |a| a.max(val)))
        })
}

fn try_capture_blocked(
    mem: &MetricsMemory,
    key: &ScheduleDeliveryRecipientKey,
    required_update_id: Option<&str>,
    include_failed: bool,
) -> Option<ScheduleDeliveryRecipientExclusion> {
    if key.publication_key.trim().is_empty() {
        return None;
    }
    let baseline = mem.baselines.get(&key.source_key)?;
    let active_id = baseline.active_id.as_ref()?;
    if let Some(req_id) = required_update_id {
        if active_id != req_id {
            return None;
        }
    }
    let update = mem.updates.get(active_id)?;
    if update.metric.status == "superseded" {
        return None;
    }
    let (stored_id, recipient) = update.recipients.get(&key.subscription_id.to_lowercase())?;
    if recipient.publication_key.as_deref() != Some(key.publication_key.as_str()) {
        return None;
    }
    if !(recipient.status == "pending" || (include_failed && recipient.status == "failed")) {
        return None;
    }
    Some(ScheduleDeliveryRecipientExclusion {
        source_key: key.source_key.clone(),
        update_id: active_id.clone(),
        subscription_id: stored_id.clone(),
        publication_key: key.publication_key.clone(),
    })
}

type LoadedMetricsState = (HashMap<String, Baseline>, HashMap<String, UpdateEntry>, i64);

fn ensure_delivery_schema(conn: &rusqlite::Connection) -> StorageResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schedule_delivery_baselines(
             source_key TEXT PRIMARY KEY,
             days_json TEXT NOT NULL,
             slots TEXT NOT NULL,
             stamp TEXT NULL,
             active_id TEXT NULL
         );
         CREATE TABLE IF NOT EXISTS schedule_delivery_updates(
             update_id TEXT PRIMARY KEY,
             source_key TEXT NOT NULL,
             detected_at_utc TEXT NOT NULL,
             metric_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS ix_schedule_delivery_source
             ON schedule_delivery_updates(source_key, detected_at_utc);
         CREATE TABLE IF NOT EXISTS schedule_delivery_recovery(
             source_key TEXT PRIMARY KEY,
             update_id TEXT NOT NULL REFERENCES schedule_delivery_updates(update_id) ON DELETE CASCADE,
             fingerprint TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS schedule_delivery_recipients(
             update_id TEXT NOT NULL REFERENCES schedule_delivery_updates(update_id) ON DELETE CASCADE,
             subscription_id TEXT NOT NULL,
             status TEXT NOT NULL,
             accepted_at_utc TEXT NULL,
             first_accepted_at_utc TEXT NULL,
             publication_key TEXT NULL,
             progress_json TEXT NULL,
             PRIMARY KEY(update_id, subscription_id)
         );",
    )?;
    ensure_column_exists(
        conn,
        "schedule_delivery_recipients",
        "first_accepted_at_utc",
        "TEXT NULL",
    )?;
    ensure_column_exists(
        conn,
        "schedule_delivery_recipients",
        "publication_key",
        "TEXT NULL",
    )?;
    ensure_column_exists(
        conn,
        "schedule_delivery_recipients",
        "progress_json",
        "TEXT NULL",
    )?;

    Ok(())
}

fn load_all_from_disk(path: &Path) -> StorageResult<LoadedMetricsState> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = open_rw_create(path, 30_000, true)?;
    ensure_delivery_schema(&conn)?;

    let mut baselines = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT source_key,days_json,slots,stamp,active_id FROM schedule_delivery_baselines;",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let source_key: String = row.get(0)?;
            let days_json: String = row.get(1)?;
            let days_str_map: BTreeMap<String, String> = serde_json::from_str(&days_json)?;
            let mut days = BTreeMap::new();
            for (k, v) in days_str_map {
                let epoch = k.parse::<i64>().map_err(|_| {
                    StorageError::InvalidData(format!("Invalid baseline day key: {k}"))
                })?;
                days.insert(epoch, v);
            }
            let slots: String = row.get(2)?;
            let stamp_raw: Option<String> = row.get(3)?;
            let stamp = match stamp_raw {
                Some(raw) => Some(parse_dotnet_datetime_utc(&raw).ok_or_else(|| {
                    StorageError::InvalidData(format!("Invalid baseline stamp: {raw}"))
                })?),
                None => None,
            };
            let active_id: Option<String> = row.get(4)?;
            baselines.insert(
                source_key,
                Baseline {
                    days,
                    slots,
                    stamp,
                    active_id,
                },
            );
        }
    }

    let mut updates = HashMap::new();
    let mut max_seq: i64 = 0;
    {
        let mut stmt = conn.prepare("SELECT rowid,metric_json FROM schedule_delivery_updates;")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let json: String = row.get(1)?;
            let wire: ScheduleDeliveryMetricWire = serde_json::from_str(&json)?;
            let metric = ScheduleDeliveryMetric::from(wire);
            let stages = metric.stage_milliseconds.clone();
            let uid = metric.update_id.clone();
            max_seq = max_seq.max(seq);
            updates.insert(
                uid,
                UpdateEntry {
                    metric,
                    sequence: seq,
                    recipients: HashMap::new(),
                    stages,
                },
            );
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT update_id,subscription_id,status,accepted_at_utc,first_accepted_at_utc,publication_key,progress_json
             FROM schedule_delivery_recipients;",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let uid: String = row.get(0)?;
            let Some(update) = updates.get_mut(&uid) else {
                continue;
            };
            let sub_id: String = row.get(1)?;
            let status: String = row.get(2)?;
            let accepted_raw: Option<String> = row.get(3)?;
            let first_raw: Option<String> = row.get(4)?;
            let publication_key: Option<String> = row.get(5)?;
            let progress_raw: Option<String> = row.get(6)?;

            let accepted_at_utc = match accepted_raw {
                Some(raw) => parse_dotnet_datetime_utc(&raw),
                None => None,
            };
            let first_accepted_at_utc = match first_raw {
                Some(raw) => parse_dotnet_datetime_utc(&raw),
                None => None,
            };
            let progress = match progress_raw {
                Some(raw) => {
                    let wire: RecipientProgressWire = serde_json::from_str(&raw)?;
                    Some(ScheduleDeliveryRecipientProgress::from(wire))
                }
                None => None,
            };
            update.recipients.insert(
                sub_id.to_lowercase(),
                (
                    sub_id,
                    Recipient {
                        status,
                        accepted_at_utc,
                        first_accepted_at_utc,
                        publication_key,
                        progress,
                    },
                ),
            );
        }
    }

    Ok((baselines, updates, max_seq))
}

fn sqlite_table_exists(conn: &rusqlite::Connection, table_name: &str) -> StorageResult<bool> {
    let exists: Option<i32> = conn
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1;")?
        .query_row(params![table_name], |row| row.get(0))
        .optional()?;
    Ok(exists.is_some())
}

fn load_recent_updates_read_only(
    path: &Path,
    limit: usize,
) -> StorageResult<Vec<ScheduleDeliveryMetric>> {
    let conn = open_read_only(path, 5_000)?;
    if !sqlite_table_exists(&conn, "schedule_delivery_updates")? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "WITH ranked AS (
           SELECT rowid AS seq,
                  ROW_NUMBER() OVER (PARTITION BY source_key ORDER BY detected_at_utc DESC, rowid DESC) AS rank
             FROM schedule_delivery_updates
         )
         SELECT u.rowid, u.metric_json FROM ranked AS r
         JOIN schedule_delivery_updates AS u ON u.rowid = r.seq
         WHERE r.rank <= ?1 ORDER BY u.detected_at_utc DESC, u.rowid DESC LIMIT ?2"
    )?;
    let mut rows = stmt.query(params![
        ScheduleDeliveryMetricsStore::HISTORY_PER_SOURCE as i64,
        i64::try_from(limit).unwrap_or(i64::MAX),
    ])?;
    let mut entries: Vec<(i64, ScheduleDeliveryMetric)> = Vec::new();
    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let json: String = row.get(1)?;
        let wire: ScheduleDeliveryMetricWire = serde_json::from_str(&json)?;
        entries.push((seq, ScheduleDeliveryMetric::from(wire)));
    }
    entries.sort_by(|a, b| {
        b.1.detected_at_utc
            .cmp(&a.1.detected_at_utc)
            .then_with(|| b.0.cmp(&a.0))
    });
    entries.truncate(limit);
    Ok(entries.into_iter().map(|(_, m)| m).collect())
}

fn read_recipient(row: &rusqlite::Row<'_>) -> StorageResult<ScheduleDeliveryRecipientSnapshot> {
    let sub_id: String = row.get(0)?;
    let status: String = row.get(1)?;
    let accepted_raw: Option<String> = row.get(2)?;
    let first_raw: Option<String> = row.get(3)?;
    let publication_key: Option<String> = row.get(4)?;
    let progress_raw: Option<String> = row.get(5)?;

    let accepted_at_utc = match accepted_raw {
        Some(raw) => parse_dotnet_datetime_utc(&raw),
        None => None,
    };
    let progress = match progress_raw {
        Some(raw) => {
            let wire: RecipientProgressWire = serde_json::from_str(&raw)?;
            ScheduleDeliveryRecipientProgress::from(wire)
        }
        None => ScheduleDeliveryRecipientProgress {
            reason_code: "unknown".to_owned(),
            has_complete_attempt_history: false,
            ..ScheduleDeliveryRecipientProgress::default()
        },
    };
    Ok(ScheduleDeliveryRecipientSnapshot {
        subscription_id: sub_id,
        status,
        accepted_at_utc,
        first_accepted_at_utc: first_raw.as_deref().and_then(parse_dotnet_datetime_utc),
        progress,
        publication_key,
    })
}

fn load_update_recipients_read_only(
    path: &Path,
    update_id: &str,
) -> StorageResult<Option<Vec<ScheduleDeliveryRecipientSnapshot>>> {
    let conn = open_read_only(path, 5_000)?;
    if !sqlite_table_exists(&conn, "schedule_delivery_recipients")? {
        return Ok(Some(Vec::new()));
    }
    let mut stmt = match conn.prepare(
        "SELECT subscription_id, status, accepted_at_utc, first_accepted_at_utc, publication_key, progress_json
         FROM schedule_delivery_recipients
         WHERE update_id = ?1;",
    ) {
        Ok(s) => s,
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
            if msg.contains("no such column") =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    };
    let mut rows = stmt.query(params![update_id])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        result.push(read_recipient(row)?);
    }
    Ok(Some(result))
}

fn save_baseline(tx: &Transaction<'_>, source_key: &str, value: &Baseline) -> StorageResult<()> {
    let days_str_map: BTreeMap<String, &str> = value
        .days
        .iter()
        .map(|(k, v)| (k.to_string(), v.as_str()))
        .collect();
    let days_json = serde_json::to_string(&days_str_map)?;
    let stamp = value.stamp.map(format_dotnet_offset_o);
    tx.execute(
        "INSERT INTO schedule_delivery_baselines VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(source_key) DO UPDATE SET
             days_json = excluded.days_json,
             slots = excluded.slots,
             stamp = excluded.stamp,
             active_id = excluded.active_id;",
        params![source_key, days_json, value.slots, stamp, value.active_id],
    )?;
    Ok(())
}

fn build_metric_snapshot(update: &UpdateEntry) -> ScheduleDeliveryMetric {
    let mut snapshot = update.metric.clone();
    snapshot.stage_milliseconds = update.stages.clone();
    snapshot.worst_queue_wait_milliseconds = worst_queue_wait(update);
    snapshot
}

fn save_metric(tx: &Transaction<'_>, update: &UpdateEntry) -> StorageResult<()> {
    let snapshot = build_metric_snapshot(update);
    save_metric_snapshot(tx, &snapshot)
}

fn save_metric_snapshot(
    tx: &Transaction<'_>,
    snapshot: &ScheduleDeliveryMetric,
) -> StorageResult<()> {
    let json = serde_json::to_string(&ScheduleDeliveryMetricWire::from(snapshot))?;
    let detected_str = format_dotnet_offset_o(snapshot.detected_at_utc);
    tx.execute(
        "INSERT INTO schedule_delivery_updates VALUES(?1,?2,?3,?4)
         ON CONFLICT(update_id) DO UPDATE SET metric_json = excluded.metric_json;",
        params![snapshot.update_id, snapshot.source_key, detected_str, json],
    )?;
    Ok(())
}

fn save_recipient(
    tx: &Transaction<'_>,
    update_id: &str,
    subscription_id: &str,
    recipient: &Recipient,
) -> StorageResult<()> {
    let accepted = recipient.accepted_at_utc.map(format_dotnet_offset_o);
    let first = recipient.first_accepted_at_utc.map(format_dotnet_offset_o);
    let progress = match &recipient.progress {
        Some(p) => Some(serde_json::to_string(&RecipientProgressWire::from(p))?),
        None => None,
    };
    tx.execute(
        "INSERT INTO schedule_delivery_recipients(
             update_id,subscription_id,status,accepted_at_utc,first_accepted_at_utc,publication_key,progress_json
         ) VALUES(?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(update_id,subscription_id) DO UPDATE SET
             status = excluded.status,
             accepted_at_utc = excluded.accepted_at_utc,
             first_accepted_at_utc = excluded.first_accepted_at_utc,
             publication_key = excluded.publication_key,
             progress_json = excluded.progress_json;",
        params![
            update_id,
            subscription_id,
            recipient.status,
            accepted,
            first,
            recipient.publication_key,
            progress,
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    #[tokio::test]
    async fn sql_pages_filter_before_limiting_and_include_unfiltered_percentiles(
    ) -> StorageResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("paged.db");
        let store = ScheduleDeliveryMetricsStore::new();
        let now = DateTime::<Utc>::UNIX_EPOCH + Duration::days(10);
        let mut metric = ScheduleDeliveryMetric::from(ScheduleDeliveryMetricWire {
            source_key: "one".into(),
            data_api_snapshot_id: Some(7),
            detected_at_utc: now,
            update_id: "first".into(),
            expected: 22,
            delivered: 20,
            failed: 1,
            status: "pending".into(),
            ..Default::default()
        });
        let rows: Vec<_> = (1..=22)
            .map(|n| ScheduleDeliveryRecipientSnapshot {
                subscription_id: format!("id-{n:02}"),
                status: match n {
                    21 => "pending",
                    22 => "failed",
                    _ => "delivered",
                }
                .into(),
                accepted_at_utc: (n <= 20).then_some(now + Duration::seconds(n)),
                first_accepted_at_utc: None,
                publication_key: None,
                progress: Default::default(),
            })
            .collect();
        {
            let db = rusqlite::Connection::open(&path)?;
            db.execute_batch("CREATE TABLE bot_change_inbox(kind TEXT,target TEXT,version INTEGER,enqueued_at INTEGER,progress_at INTEGER);
              INSERT INTO bot_change_inbox VALUES('region','one',7,1,0),('region','one',6,1,0),('address','one',7,1,0),('region','two',7,1,0);")?;
        }
        store
            .save_pass(&path, &metric, &rows, Some("revision"))
            .await?;
        {
            let db = rusqlite::Connection::open(&path)?;
            let sum: i64 =
                db.query_row("SELECT SUM(progress_at) FROM bot_change_inbox", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(sum, (now + Duration::seconds(20)).timestamp_millis());
        }
        let open =
            ScheduleDeliveryMetricsStore::recipient_page(&path, &metric, false, 0, 1).await?;
        assert_eq!((open.saved, open.total, open.rows.len()), (22, 2, 1));
        assert_eq!(open.rows[0].subscription_id, "id-22");
        assert_eq!(open.percentiles, Some((20, 10_000.0, 19_000.0)));
        let next =
            ScheduleDeliveryMetricsStore::recipient_page(&path, &metric, false, usize::MAX, 1)
                .await?;
        assert_eq!(next.rows[0].subscription_id, "id-21");
        let all = ScheduleDeliveryMetricsStore::recipient_page(&path, &metric, true, 1, 5).await?;
        assert_eq!((all.total, all.rows.len()), (22, 5));
        assert_eq!(all.rows[0].subscription_id, "id-04");
        metric.update_id = "second".into();
        store.save_checkpoint(&path, &metric, &[]).await?;
        metric.update_id = "other".into();
        metric.source_key = "two".into();
        store.save_checkpoint(&path, &metric, &[]).await?;
        let history = ScheduleDeliveryMetricsStore::history_page(&path, "one", 1, 1).await?;
        assert_eq!(history.total, 2);
        assert_eq!(history.rows[0].update_id, "first");
        let overview = ScheduleDeliveryMetricsStore::overview(&path).await?;
        assert_eq!(overview.len(), 2);
        assert_eq!(overview[1].update_id, "second");
        let update = ScheduleDeliveryMetricsStore::load_update(&path, "first").await?;
        assert!(update.is_some_and(|(_, index)| index == 1));
        Ok(())
    }

    #[tokio::test]
    async fn worker_checkpoint_keeps_recipient_deltas_and_rejects_false_completion(
    ) -> StorageResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("delivery.db");
        let store = ScheduleDeliveryMetricsStore::new();
        let now = DateTime::<Utc>::UNIX_EPOCH + Duration::days(7);
        let mut metric = ScheduleDeliveryMetric::from(ScheduleDeliveryMetricWire {
            source_key: "test".into(),
            detected_at_utc: now,
            update_id: "update".into(),
            expected: 2,
            status: "completed".into(),
            ..Default::default()
        });
        assert!(!metric.is_complete());
        let mut first = ScheduleDeliveryRecipientSnapshot {
            subscription_id: "a".into(),
            status: "pending".into(),
            publication_key: Some("target-a".into()),
            progress: ScheduleDeliveryRecipientProgress::default(),
            first_accepted_at_utc: None,
            accepted_at_utc: None,
        };
        let mut other = first.clone();
        other.subscription_id = "b".into();
        other.publication_key = Some("target-b".into());
        other.status = "unchanged".into();
        other.progress.reason_code = "unchanged".into();
        metric.unchanged = 1;
        metric.status = "completed".into();
        store
            .save_checkpoint(&path, &metric, &[first.clone(), other.clone()])
            .await?;
        let summary = ScheduleDeliveryMetricsStore::load_recent_metrics_from_disk(&path, 1).await?;
        assert_eq!(summary[0].status, "partial");
        assert_eq!(summary[0].remaining(), 1);

        first.first_accepted_at_utc = Some(now + Duration::seconds(2));
        first.accepted_at_utc = Some(now + Duration::seconds(5));
        first.status = "delivered".into();
        first.progress.reason_code = "delivered".into();
        first.progress.attempts = 2;
        metric.delivered = 1;
        metric.finished_at_utc = first.accepted_at_utc;

        // A failure after writing both the summary and row A must roll both
        // back. The next attempt should still be able to persist just row A.
        let trigger_path = path.clone();
        run_blocking(move || {
            open_rw_create(&trigger_path, 500, true)?.execute_batch(
                "CREATE TRIGGER reject_b BEFORE UPDATE ON schedule_delivery_recipients
                 WHEN NEW.subscription_id = 'b'
                 BEGIN SELECT RAISE(ABORT, 'reject second row'); END;",
            )?;
            Ok(())
        })
        .await?;
        assert!(store
            .save_checkpoint(&path, &metric, &[first.clone(), other.clone()])
            .await
            .is_err());
        let summary = ScheduleDeliveryMetricsStore::load_recent_metrics_from_disk(&path, 1).await?;
        assert_eq!(summary[0].remaining(), 1);
        let rows = ScheduleDeliveryMetricsStore::load_recipients_from_disk(&path, "update").await?;
        assert!(rows
            .iter()
            .any(|r| r.subscription_id == "a" && r.status == "pending"));

        store
            .save_checkpoint(&path, &metric, std::slice::from_ref(&first))
            .await?;

        let mut rows =
            ScheduleDeliveryMetricsStore::load_recipients_from_disk(&path, "update").await?;
        rows.sort_by(|a, b| a.subscription_id.cmp(&b.subscription_id));
        assert_eq!(rows, vec![first, other]);
        let summary = ScheduleDeliveryMetricsStore::load_recent_metrics_from_disk(&path, 1).await?;
        assert!(summary[0].is_complete());
        assert_eq!(summary[0].remaining(), 0);
        Ok(())
    }
}
