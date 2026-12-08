use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::error::StorageResult;
use crate::sqlite::{normalize_db_path, open_rw_create, run_blocking};

/// Bounded interactive sync job payload (PascalCase JSON matching C# `InteractiveSyncJob`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InteractiveSyncJob {
    pub key: String,
    pub owner_user_id: i64,
    pub reply_chat_id: i64,
    pub subscription_id: Option<String>,
    pub target_fingerprint: Option<String>,
    pub initial_publication: bool,
    pub kind: String,
    #[serde(default)]
    pub attempts: i32,
    #[serde(default)]
    pub previous_group_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractiveSyncEnqueueResult {
    Added,
    AlreadyQueued,
    Full,
}

/// Bounded durable outbox (`interactive_sync_jobs`) in `state.db`; claimed work survives restart.
#[derive(Debug, Clone)]
pub struct InteractiveSyncQueueStore {
    gate: Arc<Mutex<()>>,
}

impl Default for InteractiveSyncQueueStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InteractiveSyncQueueStore {
    pub const CAPACITY: i64 = 256;

    pub fn new() -> Self {
        Self {
            gate: Arc::new(Mutex::new(())),
        }
    }

    pub async fn enqueue(
        &self,
        database_path: &Path,
        job: InteractiveSyncJob,
    ) -> StorageResult<InteractiveSyncEnqueueResult> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let res = Self::enqueue_in_tx(&tx, &job)?;
            tx.commit()?;
            Ok(res)
        })
        .await
    }

    /// Enlists a job enqueue inside a caller's SQLite transaction without committing independently.
    pub(crate) fn enqueue_in_tx(
        tx: &Transaction<'_>,
        job: &InteractiveSyncJob,
    ) -> StorageResult<InteractiveSyncEnqueueResult> {
        ensure_schema(tx)?;
        let existing: i64 = tx.query_row(
            "SELECT COUNT(*) FROM interactive_sync_jobs WHERE job_key = ?1;",
            params![job.key],
            |r| r.get(0),
        )?;
        if existing > 0 {
            return Ok(InteractiveSyncEnqueueResult::AlreadyQueued);
        }
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM interactive_sync_jobs;", [], |r| {
            r.get(0)
        })?;
        if count >= Self::CAPACITY {
            return Ok(InteractiveSyncEnqueueResult::Full);
        }
        let payload = serde_json::to_string(job)?;
        tx.execute(
            "INSERT INTO interactive_sync_jobs(job_key,payload,running,ready_at) VALUES(?1,?2,0,0);",
            params![job.key, payload],
        )?;
        Ok(InteractiveSyncEnqueueResult::Added)
    }

    pub async fn recover(&self, database_path: &Path) -> StorageResult<()> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            conn.execute(
                "UPDATE interactive_sync_jobs SET running = 0 WHERE running = 1;",
                [],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn claim(&self, database_path: &Path) -> StorageResult<Option<InteractiveSyncJob>> {
        self.claim_at(database_path, Utc::now()).await
    }

    pub async fn claim_at(
        &self,
        database_path: &Path,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<InteractiveSyncJob>> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            // Fast path when idle: avoid opening RW + running DDL + acquiring a SQLite
            // BEGIN IMMEDIATE write lock every 500ms when no job is ready.
            if !path.exists() {
                return Ok(None);
            }
            if let Ok(ro) = crate::sqlite::open_read_only(&path, 5_000) {
                let ready: Result<Option<i64>, rusqlite::Error> = ro
                    .query_row(
                        "SELECT 1 FROM interactive_sync_jobs
                         WHERE running = 0 AND ready_at <= ?1
                         LIMIT 1;",
                        params![now.timestamp()],
                        |r| r.get(0),
                    )
                    .optional();
                match ready {
                    Ok(None) => return Ok(None),
                    Ok(Some(_)) => {}
                    Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                        if msg.contains("no such table") =>
                    {
                        return Ok(None);
                    }
                    Err(_) => {}
                }
            }
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let payload: Option<String> = tx
                .query_row(
                    "SELECT payload FROM interactive_sync_jobs
                     WHERE running = 0 AND ready_at <= ?1
                     ORDER BY rowid LIMIT 1;",
                    params![now.timestamp()],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(payload) = payload else {
                return Ok(None);
            };
            let job: InteractiveSyncJob = serde_json::from_str(&payload)?;
            tx.execute(
                "UPDATE interactive_sync_jobs SET running = 1 WHERE job_key = ?1;",
                params![job.key],
            )?;
            tx.commit()?;
            Ok(Some(job))
        })
        .await
    }

    pub async fn finish(
        &self,
        database_path: &Path,
        job: InteractiveSyncJob,
        retry: bool,
    ) -> StorageResult<()> {
        self.finish_at(database_path, job, retry, Utc::now()).await
    }

    pub async fn finish_at(
        &self,
        database_path: &Path,
        job: InteractiveSyncJob,
        retry: bool,
        now: DateTime<Utc>,
    ) -> StorageResult<()> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            if retry {
                let mut next = job;
                next.attempts = next.attempts.saturating_add(1);
                let payload = serde_json::to_string(&next)?;
                let ready = (now + Duration::seconds(10)).timestamp();
                conn.execute(
                    "UPDATE interactive_sync_jobs SET running = 0, payload = ?1, ready_at = ?2
                     WHERE job_key = ?3;",
                    params![payload, ready, next.key],
                )?;
            } else {
                conn.execute(
                    "DELETE FROM interactive_sync_jobs WHERE job_key = ?1;",
                    params![job.key],
                )?;
            }
            Ok(())
        })
        .await
    }
}

fn ensure_schema(conn: &Connection) -> StorageResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS interactive_sync_jobs(
            job_key TEXT PRIMARY KEY,
            payload TEXT NOT NULL,
            running INTEGER NOT NULL,
            ready_at INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    let conn = open_rw_create(path, 5_000, false)?;
    ensure_schema(&conn)?;
    Ok(conn)
}
