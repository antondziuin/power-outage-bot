use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use std::path::{Path, PathBuf};

use crate::dotnet_compat::sha256_hex_upper;
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{normalize_db_path, open_rw_create, run_blocking};
use crate::template_editor_grants::TEMPLATE_EDITOR_SUBMISSION_SCOPE;

pub const SUBMISSIONS_CATALOG_SCOPE: &str = "catalog";
pub const SUBMISSIONS_SUBSCRIPTION_SCOPE: &str = "subscription";
pub const LAUNCH_TOKEN_LIFETIME_SECONDS: i64 = 15 * 60;
pub const MAX_PAYLOAD_BYTES: usize = 8192;
/// A 256 KiB HTML file can expand sixfold when JSON escapes each character.
pub const MAX_SUBSCRIPTION_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
pub const STATUS_PENDING: &str = "pending";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_REJECTED: &str = "rejected";
pub const STATUS_EXPIRED: &str = "expired";
pub const WEBAPP_INBOX_DIR_NAME: &str = "webapp-inbox";
pub const WEBAPP_SUBMISSIONS_DB_FILE_NAME: &str = "webapp-submissions.db";
const MAX_PENDING_PER_USER: i64 = 16;
const EXPIRED_MESSAGE: &str = "Час підтвердження минув. Відкрийте форму з бота ще раз.";
const COLUMNS: &str =
    "user_id,launch_id,scope,subscription_id,payload_json,expires_at,created_at,status,message";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelegramWebAppSubmissionEnqueueResult {
    Accepted,
    AlreadyAccepted,
    Conflict,
    Busy,
}

/// Verified launch identity used when enqueueing a WebApp submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmissionLaunchIdentity {
    pub user_id: i64,
    pub launch_id: String,
    pub scope: String,
    pub subscription_id: String,
    pub expires_at_utc: DateTime<Utc>,
}

impl From<&dtek_core::auth::TelegramWebAppLaunchIdentity> for SubmissionLaunchIdentity {
    fn from(id: &dtek_core::auth::TelegramWebAppLaunchIdentity) -> Self {
        Self {
            user_id: id.user_id,
            launch_id: id.launch_id.clone(),
            scope: id.scope.clone(),
            subscription_id: id.subscription_id.clone(),
            expires_at_utc: id.expires_at_utc,
        }
    }
}

impl From<dtek_core::auth::TelegramWebAppLaunchIdentity> for SubmissionLaunchIdentity {
    fn from(id: dtek_core::auth::TelegramWebAppLaunchIdentity) -> Self {
        Self {
            user_id: id.user_id,
            launch_id: id.launch_id,
            scope: id.scope,
            subscription_id: id.subscription_id,
            expires_at_utc: id.expires_at_utc,
        }
    }
}

/// Stored submission row in `webapp-inbox/webapp-submissions.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramWebAppSubmission {
    pub user_id: i64,
    pub launch_id: String,
    pub scope: String,
    pub subscription_id: String,
    pub payload_json: String,
    pub expires_at_utc: DateTime<Utc>,
    pub created_at_utc: DateTime<Utc>,
    pub status: String,
    pub message: Option<String>,
}

/// Durable handoff store (`webapp-inbox/webapp-submissions.db`) shared between `dtek-webapp` and `dtek-worker`.
/// IMPORTANT: Never creates `webapp-inbox/` automatically — fails closed with `StorageError::DirectoryNotFound`
/// if the directory does not pre-exist.
#[derive(Debug, Default, Clone)]
pub struct TelegramWebAppSubmissionStore;

impl TelegramWebAppSubmissionStore {
    pub fn payload_limit_for_scope(scope: &str) -> usize {
        if scope == SUBMISSIONS_SUBSCRIPTION_SCOPE || scope == TEMPLATE_EDITOR_SUBMISSION_SCOPE {
            MAX_SUBSCRIPTION_PAYLOAD_BYTES
        } else {
            MAX_PAYLOAD_BYTES
        }
    }

    pub fn resolve_database_path(data_directory: &Path) -> StorageResult<PathBuf> {
        let base = normalize_db_path(data_directory)?;
        Ok(base
            .join(WEBAPP_INBOX_DIR_NAME)
            .join(WEBAPP_SUBMISSIONS_DB_FILE_NAME))
    }

    /// Computes UPPERCASE SHA-256 hex digest of a submission payload (matching C# `PayloadHash`).
    pub fn payload_hash(payload_json: &str) -> String {
        sha256_hex_upper(payload_json.as_bytes())
    }

    pub async fn enqueue(
        database_path: &Path,
        identity: SubmissionLaunchIdentity,
        payload_json: String,
        now: DateTime<Utc>,
    ) -> StorageResult<TelegramWebAppSubmissionEnqueueResult> {
        if payload_json.trim().is_empty()
            || identity.user_id <= 0
            || identity.launch_id.trim().is_empty()
            || identity.expires_at_utc <= now
            || identity.expires_at_utc > now + Duration::seconds(LAUNCH_TOKEN_LIFETIME_SECONDS + 30)
            || payload_json.len() > Self::payload_limit_for_scope(&identity.scope)
        {
            return Err(StorageError::InvalidArgument(
                "Invalid submission.".to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            cleanup(&tx, now)?;
            if let Some(existing) = find(&tx, identity.user_id, &identity.launch_id)? {
                let result = if existing.scope == identity.scope
                    && existing.subscription_id == identity.subscription_id
                    && Self::payload_hash(&existing.payload_json)
                        == Self::payload_hash(&payload_json)
                {
                    TelegramWebAppSubmissionEnqueueResult::AlreadyAccepted
                } else {
                    TelegramWebAppSubmissionEnqueueResult::Conflict
                };
                tx.commit()?;
                return Ok(result);
            }
            let pending_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM telegram_webapp_submissions
                 WHERE status = 'pending' AND user_id = ?1;",
                params![identity.user_id],
                |r| r.get(0),
            )?;
            if pending_count >= MAX_PENDING_PER_USER {
                tx.commit()?;
                return Ok(TelegramWebAppSubmissionEnqueueResult::Busy);
            }
            tx.execute(
                "INSERT INTO telegram_webapp_submissions
                     (user_id,launch_id,scope,subscription_id,payload_json,expires_at,created_at,status)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'pending');",
                params![
                    identity.user_id,
                    identity.launch_id,
                    identity.scope,
                    identity.subscription_id,
                    payload_json,
                    identity.expires_at_utc.timestamp(),
                    now.timestamp(),
                ],
            )?;
            tx.commit()?;
            Ok(TelegramWebAppSubmissionEnqueueResult::Accepted)
        })
        .await
    }

    pub async fn get(
        database_path: &Path,
        user_id: i64,
        launch_id: &str,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<TelegramWebAppSubmission>> {
        let path = normalize_db_path(database_path)?;
        let launch_id = launch_id.to_owned();
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            cleanup(&conn, now)?;
            find(&conn, user_id, &launch_id)
        })
        .await
    }

    pub async fn read_pending(
        database_path: &Path,
        now: DateTime<Utc>,
        max_count: i64,
    ) -> StorageResult<Vec<TelegramWebAppSubmission>> {
        let path = normalize_db_path(database_path)?;
        let limit = max_count.clamp(1, 100);
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            cleanup(&conn, now)?;
            let sql = format!(
                "SELECT {COLUMNS} FROM telegram_webapp_submissions
                 WHERE status = 'pending' AND expires_at > ?1
                 ORDER BY created_at, user_id, launch_id
                 LIMIT ?2;"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(params![now.timestamp(), limit])?;
            let mut submissions = Vec::new();
            while let Some(row) = rows.next()? {
                submissions.push(read_row(row)?);
            }
            Ok(submissions)
        })
        .await
    }

    pub async fn complete(
        database_path: &Path,
        user_id: i64,
        launch_id: &str,
        success: bool,
        message: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        let launch_id = launch_id.to_owned();
        let truncated_message: Option<String> = message.map(|m| m.chars().take(400).collect());
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let status = if success {
                STATUS_COMPLETED
            } else {
                STATUS_REJECTED
            };
            let success_flag: i64 = if success { 1 } else { 0 };
            // Expiry can race the worker committing its receipt, while a semantic rejection stays final.
            conn.execute(
                "UPDATE telegram_webapp_submissions
                 SET status = ?1, message = ?2, completed_at = ?3
                 WHERE user_id = ?4 AND launch_id = ?5 COLLATE BINARY
                   AND (status = 'pending' OR (?6 = 1 AND status = 'expired'));",
                params![
                    status,
                    truncated_message,
                    now.timestamp(),
                    user_id,
                    launch_id,
                    success_flag,
                ],
            )?;
            Ok(())
        })
        .await
    }
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    // Deployment creates and grants access only to this dedicated inbox directory.
    // Never create parent directories here.
    let parent_exists = path.parent().is_some_and(Path::is_dir);
    if !parent_exists {
        return Err(StorageError::DirectoryNotFound(
            "WebApp submission inbox directory does not exist.".to_owned(),
        ));
    }
    let conn = open_rw_create(path, 5_000, false)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS telegram_webapp_submissions(
            user_id INTEGER NOT NULL,
            launch_id TEXT NOT NULL COLLATE BINARY,
            scope TEXT NOT NULL,
            subscription_id TEXT NOT NULL COLLATE BINARY,
            payload_json TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            status TEXT NOT NULL CHECK(status IN ('pending','completed','rejected','expired')),
            message TEXT,
            completed_at INTEGER,
            PRIMARY KEY(user_id, launch_id)
        );
        CREATE INDEX IF NOT EXISTS ix_telegram_webapp_submissions_pending
            ON telegram_webapp_submissions(status, created_at);",
    )?;
    Ok(conn)
}

fn cleanup(conn: &Connection, now: DateTime<Utc>) -> StorageResult<()> {
    let cutoff = (now - Duration::days(1)).timestamp();
    let now_ts = now.timestamp();
    conn.execute(
        "DELETE FROM telegram_webapp_submissions WHERE expires_at < ?1;",
        params![cutoff],
    )?;
    conn.execute(
        "UPDATE telegram_webapp_submissions
         SET status = 'expired', message = ?1, completed_at = ?2
         WHERE status = 'pending' AND expires_at <= ?2;",
        params![EXPIRED_MESSAGE, now_ts],
    )?;
    Ok(())
}

fn find(
    conn: &Connection,
    user_id: i64,
    launch_id: &str,
) -> StorageResult<Option<TelegramWebAppSubmission>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM telegram_webapp_submissions
         WHERE user_id = ?1 AND launch_id = ?2 COLLATE BINARY
         LIMIT 1;"
    );
    conn.query_row(&sql, params![user_id, launch_id], read_row)
        .optional()
        .map_err(StorageError::from)
}

fn read_row(row: &Row<'_>) -> rusqlite::Result<TelegramWebAppSubmission> {
    let expires_ts: i64 = row.get(5)?;
    let created_ts: i64 = row.get(6)?;
    let expires_at_utc = Utc.timestamp_opt(expires_ts, 0).single().ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid expires_at",
            )),
        )
    })?;
    let created_at_utc = Utc.timestamp_opt(created_ts, 0).single().ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid created_at",
            )),
        )
    })?;
    Ok(TelegramWebAppSubmission {
        user_id: row.get(0)?,
        launch_id: row.get(1)?,
        scope: row.get(2)?,
        subscription_id: row.get(3)?,
        payload_json: row.get(4)?,
        expires_at_utc,
        created_at_utc,
        status: row.get(7)?,
        message: row.get(8)?,
    })
}
