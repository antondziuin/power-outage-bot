use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::dotnet_compat::{format_dotnet_utc_o, parse_dotnet_datetime_utc};
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{normalize_db_path, open_rw_create, run_blocking};

const DEFAULT_COMMUNITY_CONFIG_KEY: &str = "default";

/// Persisted binding of the Telegram community forum group and its managed topics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommunityForumConfig {
    pub chat_id: String,
    pub chat_title: Option<String>,
    pub updates_thread_id: i32,
    pub problems_thread_id: i32,
    pub suggestions_thread_id: i32,
    pub chat_thread_id: i32,
    pub configured_by_user_id: i64,
    pub updated_at_utc: DateTime<Utc>,
}

/// Persisted record of an evaluated/published release announcement in the Updates topic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommunityReleaseAnnouncement {
    pub component: String,
    pub commit_sha: String,
    pub previous_commit_sha: Option<String>,
    pub status: String,
    pub telegram_message_id: Option<i32>,
    pub summary_html: Option<String>,
    pub announced_at_utc: DateTime<Utc>,
}

/// SQLite store for community forum configuration and automated release-notes history.
/// Lives inside `telegram-channel-outage-bot-state.db` (WAL mode + busy_timeout) so both
/// the running daemon and CLI `--announce-release` share state safely.
#[derive(Debug, Clone)]
pub struct CommunityForumStore {
    gate: Arc<Mutex<()>>,
}

impl Default for CommunityForumStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CommunityForumStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            gate: Arc::new(Mutex::new(())),
        }
    }

    /// Loads the configured community forum group, if any.
    pub async fn load_config(
        &self,
        database_path: &Path,
    ) -> StorageResult<Option<CommunityForumConfig>> {
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let row = conn
                .query_row(
                    "SELECT chat_id, chat_title, updates_thread_id, problems_thread_id,
                            suggestions_thread_id, chat_thread_id, configured_by_user_id, updated_at_utc
                     FROM community_forum_config
                     WHERE config_key = ?1;",
                    params![DEFAULT_COMMUNITY_CONFIG_KEY],
                    |r| {
                        let updated_raw: String = r.get(7)?;
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, i32>(2)?,
                            r.get::<_, i32>(3)?,
                            r.get::<_, i32>(4)?,
                            r.get::<_, i32>(5)?,
                            r.get::<_, i64>(6)?,
                            updated_raw,
                        ))
                    },
                )
                .optional()?;

            Ok(row.map(
                |(
                    chat_id,
                    chat_title,
                    updates_thread_id,
                    problems_thread_id,
                    suggestions_thread_id,
                    chat_thread_id,
                    configured_by_user_id,
                    updated_raw,
                )| CommunityForumConfig {
                    chat_id,
                    chat_title,
                    updates_thread_id,
                    problems_thread_id,
                    suggestions_thread_id,
                    chat_thread_id,
                    configured_by_user_id,
                    updated_at_utc: parse_dotnet_datetime_utc(&updated_raw)
                        .unwrap_or_else(Utc::now),
                },
            ))
        })
        .await
    }

    /// Upserts the community forum group binding and managed topic thread IDs.
    pub async fn save_config(
        &self,
        database_path: &Path,
        config: &CommunityForumConfig,
    ) -> StorageResult<()> {
        if config.chat_id.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "community chat_id must not be empty".to_owned(),
            ));
        }
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        let cfg = config.clone();
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let updated_str = format_dotnet_utc_o(cfg.updated_at_utc);
            tx.execute(
                "INSERT INTO community_forum_config(
                     config_key, chat_id, chat_title, updates_thread_id, problems_thread_id,
                     suggestions_thread_id, chat_thread_id, configured_by_user_id, updated_at_utc
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(config_key) DO UPDATE SET
                     chat_id = excluded.chat_id,
                     chat_title = excluded.chat_title,
                     updates_thread_id = excluded.updates_thread_id,
                     problems_thread_id = excluded.problems_thread_id,
                     suggestions_thread_id = excluded.suggestions_thread_id,
                     chat_thread_id = excluded.chat_thread_id,
                     configured_by_user_id = excluded.configured_by_user_id,
                     updated_at_utc = excluded.updated_at_utc;",
                params![
                    DEFAULT_COMMUNITY_CONFIG_KEY,
                    cfg.chat_id.trim(),
                    cfg.chat_title.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    cfg.updates_thread_id,
                    cfg.problems_thread_id,
                    cfg.suggestions_thread_id,
                    cfg.chat_thread_id,
                    cfg.configured_by_user_id,
                    updated_str,
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Looks up a previously evaluated/posted announcement for `(component, commit_sha)`.
    pub async fn get_announcement(
        &self,
        database_path: &Path,
        component: &str,
        commit_sha: &str,
    ) -> StorageResult<Option<CommunityReleaseAnnouncement>> {
        let comp = component.trim().to_ascii_lowercase();
        let sha = commit_sha.trim().to_ascii_lowercase();
        if comp.is_empty() || sha.is_empty() {
            return Ok(None);
        }
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let row = conn
                .query_row(
                    "SELECT component, commit_sha, previous_commit_sha, status,
                            telegram_message_id, summary_html, announced_at_utc
                     FROM community_release_announcements
                     WHERE component = ?1 AND commit_sha = ?2;",
                    params![comp, sha],
                    map_announcement_row,
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    /// Returns the most recently evaluated/posted release announcement for `component`.
    pub async fn get_latest_announcement(
        &self,
        database_path: &Path,
        component: &str,
    ) -> StorageResult<Option<CommunityReleaseAnnouncement>> {
        let comp = component.trim().to_ascii_lowercase();
        if comp.is_empty() {
            return Ok(None);
        }
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_and_init(&path)?;
            let row = conn
                .query_row(
                    "SELECT component, commit_sha, previous_commit_sha, status,
                            telegram_message_id, summary_html, announced_at_utc
                     FROM community_release_announcements
                     WHERE component = ?1
                     ORDER BY announced_at_utc DESC, rowid DESC
                     LIMIT 1;",
                    params![comp],
                    map_announcement_row,
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    /// Persists an evaluated or posted release announcement (idempotent upsert).
    pub async fn record_announcement(
        &self,
        database_path: &Path,
        announcement: &CommunityReleaseAnnouncement,
    ) -> StorageResult<()> {
        let comp = announcement.component.trim().to_ascii_lowercase();
        let sha = announcement.commit_sha.trim().to_ascii_lowercase();
        if comp.is_empty() || sha.is_empty() {
            return Err(StorageError::InvalidArgument(
                "component and commit_sha must not be empty".to_owned(),
            ));
        }
        let _guard = self.gate.lock().await;
        let path = normalize_db_path(database_path)?;
        let item = announcement.clone();
        run_blocking(move || {
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let announced_str = format_dotnet_utc_o(item.announced_at_utc);
            tx.execute(
                "INSERT INTO community_release_announcements(
                     component, commit_sha, previous_commit_sha, status,
                     telegram_message_id, summary_html, announced_at_utc
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(component, commit_sha) DO UPDATE SET
                     previous_commit_sha = excluded.previous_commit_sha,
                     status = excluded.status,
                     telegram_message_id = excluded.telegram_message_id,
                     summary_html = excluded.summary_html,
                     announced_at_utc = excluded.announced_at_utc;",
                params![
                    comp,
                    sha,
                    item.previous_commit_sha
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    item.status.trim(),
                    item.telegram_message_id,
                    item.summary_html.as_deref(),
                    announced_str,
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }
}

fn map_announcement_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CommunityReleaseAnnouncement> {
    let announced_raw: String = row.get(6)?;
    Ok(CommunityReleaseAnnouncement {
        component: row.get(0)?,
        commit_sha: row.get(1)?,
        previous_commit_sha: row.get(2)?,
        status: row.get(3)?,
        telegram_message_id: row.get(4)?,
        summary_html: row.get(5)?,
        announced_at_utc: parse_dotnet_datetime_utc(&announced_raw).unwrap_or_else(Utc::now),
    })
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    let conn = open_rw_create(path, 30_000, false)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS community_forum_config (
             config_key TEXT PRIMARY KEY,
             chat_id TEXT NOT NULL,
             chat_title TEXT NULL,
             updates_thread_id INTEGER NOT NULL,
             problems_thread_id INTEGER NOT NULL,
             suggestions_thread_id INTEGER NOT NULL,
             chat_thread_id INTEGER NOT NULL,
             configured_by_user_id INTEGER NOT NULL,
             updated_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS community_release_announcements (
             component TEXT NOT NULL,
             commit_sha TEXT NOT NULL,
             previous_commit_sha TEXT NULL,
             status TEXT NOT NULL,
             telegram_message_id INTEGER NULL,
             summary_html TEXT NULL,
             announced_at_utc TEXT NOT NULL,
             PRIMARY KEY (component, commit_sha)
         );
         CREATE INDEX IF NOT EXISTS ix_community_release_announcements_latest
             ON community_release_announcements(component, announced_at_utc DESC);",
    )?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use tempfile::TempDir;

    #[tokio::test]
    async fn saves_and_loads_community_forum_config() {
        let dir = TempDir::new().expect("tempdir");
        let db = dir.path().join("state.db");
        let store = CommunityForumStore::new();

        assert!(store.load_config(&db).await.expect("load empty").is_none());

        let now = Utc::now();
        let cfg = CommunityForumConfig {
            chat_id: "-1001234567890".to_owned(),
            chat_title: Some("Спільнота бота".to_owned()),
            updates_thread_id: 2,
            problems_thread_id: 3,
            suggestions_thread_id: 4,
            chat_thread_id: 5,
            configured_by_user_id: 42,
            updated_at_utc: now,
        };
        store.save_config(&db, &cfg).await.expect("save config");

        let loaded = store
            .load_config(&db)
            .await
            .expect("load config")
            .expect("config present");
        assert_eq!(loaded.chat_id, cfg.chat_id);
        assert_eq!(loaded.chat_title, cfg.chat_title);
        assert_eq!(loaded.updates_thread_id, 2);
        assert_eq!(loaded.problems_thread_id, 3);
        assert_eq!(loaded.suggestions_thread_id, 4);
        assert_eq!(loaded.chat_thread_id, 5);
        assert_eq!(loaded.configured_by_user_id, 42);
    }

    #[tokio::test]
    async fn tracks_and_deduplicates_release_announcements_by_component() {
        let dir = TempDir::new().expect("tempdir");
        let db = dir.path().join("state.db");
        let store = CommunityForumStore::new();
        let t0 = Utc::now() - Duration::minutes(10);
        let t1 = Utc::now();

        let first = CommunityReleaseAnnouncement {
            component: "bot".to_owned(),
            commit_sha: "aaaa1111".to_owned(),
            previous_commit_sha: None,
            status: "posted".to_owned(),
            telegram_message_id: Some(77),
            summary_html: Some("<b>Оновлення</b>".to_owned()),
            announced_at_utc: t0,
        };
        let second = CommunityReleaseAnnouncement {
            component: "bot".to_owned(),
            commit_sha: "bbbb2222".to_owned(),
            previous_commit_sha: Some("aaaa1111".to_owned()),
            status: "skipped_no_user_changes".to_owned(),
            telegram_message_id: None,
            summary_html: None,
            announced_at_utc: t1,
        };
        let api_first = CommunityReleaseAnnouncement {
            component: "api".to_owned(),
            commit_sha: "cccc3333".to_owned(),
            previous_commit_sha: None,
            status: "posted".to_owned(),
            telegram_message_id: Some(88),
            summary_html: Some("<b>API</b>".to_owned()),
            announced_at_utc: t0,
        };

        store.record_announcement(&db, &first).await.expect("rec1");
        store.record_announcement(&db, &second).await.expect("rec2");
        store
            .record_announcement(&db, &api_first)
            .await
            .expect("rec3");

        let latest_bot = store
            .get_latest_announcement(&db, "bot")
            .await
            .expect("latest bot")
            .expect("bot row");
        assert_eq!(latest_bot.commit_sha, "bbbb2222");
        assert_eq!(latest_bot.status, "skipped_no_user_changes");

        let latest_api = store
            .get_latest_announcement(&db, "api")
            .await
            .expect("latest api")
            .expect("api row");
        assert_eq!(latest_api.commit_sha, "cccc3333");
        assert_eq!(latest_api.telegram_message_id, Some(88));

        let found = store
            .get_announcement(&db, "BOT", "AAAA1111")
            .await
            .expect("get case-insensitive")
            .expect("found");
        assert_eq!(found.telegram_message_id, Some(77));
    }
}
