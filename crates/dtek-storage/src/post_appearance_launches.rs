use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::Path;

use crate::error::{StorageError, StorageResult};
use crate::sqlite::{
    normalize_db_path, open_read_only, open_rw_create, run_blocking, table_exists,
};

const LAUNCHES_TABLE: &str = "post_appearance_webapp_launches";

/// Stored one-use post-appearance WebApp launch capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostAppearanceWebAppLaunch {
    pub id: String,
    pub fingerprint: String,
    pub expires_at_utc: DateTime<Utc>,
    pub consumed: bool,
    pub canceled: bool,
    pub message_id: Option<i32>,
}

/// Parameters for issuing a one-use post appearance launch capability.
#[derive(Debug, Clone)]
pub struct PostAppearanceLaunchRequest {
    pub owner_id: i64,
    pub subscription_id: String,
    pub launch_id: String,
    pub fingerprint: String,
    pub expires_at: DateTime<Utc>,
    pub message_id: Option<i32>,
}

/// Worker-issued, one-use post appearance capabilities stored in `state.db`.
#[derive(Debug, Default, Clone)]
pub struct PostAppearanceWebAppLaunchStore;

impl PostAppearanceWebAppLaunchStore {
    pub fn new() -> Self {
        Self
    }

    pub async fn has_active(
        &self,
        database_path: &Path,
        now: DateTime<Utc>,
    ) -> StorageResult<bool> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            if !path.exists() {
                return Ok(false);
            }
            let conn = open_read_only(&path, 5_000)?;
            if !table_exists(&conn, LAUNCHES_TABLE)? {
                return Ok(false);
            }
            let exists: i64 = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM post_appearance_webapp_launches WHERE consumed = 0 AND expires_at > ?1);",
                params![now.timestamp()],
                |r| r.get(0),
            )?;
            Ok(exists != 0)
        })
        .await
    }

    pub async fn issue(
        &self,
        database_path: &Path,
        req: PostAppearanceLaunchRequest,
    ) -> StorageResult<Option<i32>> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let previous_message: Option<i32> = tx
                .query_row(
                    "SELECT message_id FROM post_appearance_webapp_launches
                     WHERE owner_id = ?1 AND subscription_id = ?2;",
                    params![req.owner_id, req.subscription_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            tx.execute(
                "INSERT INTO post_appearance_webapp_launches(
                     owner_id,subscription_id,launch_id,fingerprint,expires_at,consumed,message_id
                 ) VALUES(?1,?2,?3,?4,?5,0,?6)
                 ON CONFLICT(owner_id,subscription_id) DO UPDATE SET
                     launch_id = excluded.launch_id,
                     fingerprint = excluded.fingerprint,
                     expires_at = excluded.expires_at,
                     consumed = 0,
                     message_id = excluded.message_id;",
                params![
                    req.owner_id,
                    req.subscription_id,
                    req.launch_id,
                    req.fingerprint,
                    req.expires_at.timestamp(),
                    req.message_id
                ],
            )?;
            tx.commit()?;
            Ok(previous_message)
        })
        .await
    }

    pub async fn read(
        &self,
        database_path: &Path,
        owner_id: i64,
        subscription_id: &str,
    ) -> StorageResult<Option<PostAppearanceWebAppLaunch>> {
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let row = conn
                .query_row(
                    "SELECT launch_id,fingerprint,expires_at,consumed,message_id
                     FROM post_appearance_webapp_launches
                     WHERE owner_id = ?1 AND subscription_id = ?2;",
                    params![owner_id, sub_id],
                    |r| {
                        let id: String = r.get(0)?;
                        let fingerprint: String = r.get(1)?;
                        let expires_ts: i64 = r.get(2)?;
                        let consumed_state: i64 = r.get(3)?;
                        let message_id: Option<i32> = r.get(4)?;
                        Ok((id, fingerprint, expires_ts, consumed_state, message_id))
                    },
                )
                .optional()?;
            match row {
                None => Ok(None),
                Some((id, fingerprint, expires_ts, consumed_state, message_id)) => {
                    let expires_at_utc =
                        Utc.timestamp_opt(expires_ts, 0).single().ok_or_else(|| {
                            StorageError::InvalidData(
                                "Invalid launch expires_at timestamp.".to_owned(),
                            )
                        })?;
                    Ok(Some(PostAppearanceWebAppLaunch {
                        id,
                        fingerprint,
                        expires_at_utc,
                        consumed: consumed_state == 1,
                        canceled: consumed_state == 2,
                        message_id,
                    }))
                }
            }
        })
        .await
    }

    pub async fn set_message(
        &self,
        database_path: &Path,
        owner_id: i64,
        subscription_id: &str,
        launch_id: &str,
        message_id: i32,
    ) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        let launch_id = launch_id.to_owned();
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            conn.execute(
                "UPDATE post_appearance_webapp_launches SET message_id = ?1
                 WHERE owner_id = ?2 AND subscription_id = ?3 AND launch_id = ?4 AND consumed = 0;",
                params![message_id, owner_id, sub_id, launch_id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn consume(
        &self,
        database_path: &Path,
        owner_id: i64,
        subscription_id: &str,
        launch_id: &str,
    ) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        let launch_id = launch_id.to_owned();
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            conn.execute(
                "UPDATE post_appearance_webapp_launches SET consumed = 1
                 WHERE owner_id = ?1 AND subscription_id = ?2 AND launch_id = ?3;",
                params![owner_id, sub_id, launch_id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn cancel_owner(
        &self,
        database_path: &Path,
        owner_id: i64,
    ) -> StorageResult<Vec<i32>> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut messages = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT message_id FROM post_appearance_webapp_launches
                     WHERE owner_id = ?1 AND consumed = 0 AND message_id IS NOT NULL;",
                )?;
                let mut rows = stmt.query(params![owner_id])?;
                while let Some(row) = rows.next()? {
                    messages.push(row.get(0)?);
                }
            }
            tx.execute(
                "UPDATE post_appearance_webapp_launches SET consumed = 2
                 WHERE owner_id = ?1 AND consumed = 0;",
                params![owner_id],
            )?;
            tx.commit()?;
            Ok(messages)
        })
        .await
    }
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    let conn = open_rw_create(path, 15_000, false)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS post_appearance_webapp_launches(
            owner_id INTEGER NOT NULL,
            subscription_id TEXT NOT NULL,
            launch_id TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            expires_at INTEGER NOT NULL,
            consumed INTEGER NOT NULL,
            message_id INTEGER,
            PRIMARY KEY(owner_id, subscription_id)
        );",
    )?;
    Ok(conn)
}
