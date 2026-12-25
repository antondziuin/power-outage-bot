//! Per-bot Telegram publication pauses. Store only the chat and absolute expiry.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};

use crate::sqlite::{open_rw_create, run_blocking};
use crate::StorageResult;

#[derive(Debug, Clone)]
pub struct ChatCooldownStore {
    path: PathBuf,
    bot_id: i64,
}

impl ChatCooldownStore {
    /// Never assign an unresolved bot to a shared fallback identity.
    pub fn new(path: &Path, bot_id: i64) -> Option<Self> {
        (bot_id > 0).then(|| Self {
            path: path.to_owned(),
            bot_id,
        })
    }

    fn open(&self) -> StorageResult<Connection> {
        let db = open_rw_create(&self.path, 1_000, true)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS telegram_chat_cooldowns(
                bot_id INTEGER NOT NULL,
                chat_id TEXT NOT NULL,
                until_ms INTEGER NOT NULL,
                PRIMARY KEY(bot_id, chat_id)
            ) WITHOUT ROWID;",
        )?;
        Ok(db)
    }

    pub async fn load(&self, now: DateTime<Utc>) -> StorageResult<HashMap<String, DateTime<Utc>>> {
        let store = self.clone();
        run_blocking(move || {
            let db = store.open()?;
            db.execute(
                "DELETE FROM telegram_chat_cooldowns WHERE bot_id=?1 AND until_ms<=?2",
                params![store.bot_id, now.timestamp_millis()],
            )?;
            let mut query = db.prepare(
                "SELECT chat_id, until_ms FROM telegram_chat_cooldowns
                 WHERE bot_id=?1 AND until_ms>?2",
            )?;
            let mut rows = query.query(params![store.bot_id, now.timestamp_millis()])?;
            let mut active = HashMap::new();
            while let Some(row) = rows.next()? {
                if let Some(until) = DateTime::from_timestamp_millis(row.get(1)?) {
                    active.insert(row.get(0)?, until);
                }
            }
            Ok(active)
        })
        .await
    }

    /// Concurrent workers may finish in a different order than Telegram replied.
    pub async fn extend(&self, chat_id: &str, until: DateTime<Utc>) -> StorageResult<()> {
        let store = self.clone();
        let chat = chat_id.to_owned();
        run_blocking(move || {
            store.open()?.execute(
                "INSERT INTO telegram_chat_cooldowns(bot_id, chat_id, until_ms) VALUES(?1, ?2, ?3)
                 ON CONFLICT(bot_id, chat_id) DO UPDATE
                 SET until_ms=MAX(until_ms, excluded.until_ms)",
                params![store.bot_id, chat, until.timestamp_millis()],
            )?;
            Ok(())
        })
        .await
    }
}
