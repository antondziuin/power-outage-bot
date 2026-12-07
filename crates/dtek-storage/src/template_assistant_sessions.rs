use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};

use crate::dotnet_compat::{
    generate_base64url_token_32, is_well_formed_token_43, sha256_hex_upper,
};
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{
    normalize_db_path, open_read_only, open_rw_create, run_blocking, table_exists,
};
use crate::webapp_submissions::WEBAPP_INBOX_DIR_NAME;

pub const TEMPLATE_ASSISTANT_HEADER_NAME: &str = "X-Template-Assistant-Token";
pub const TEMPLATE_ASSISTANT_SESSIONS_DB_FILE_NAME: &str = "template-assistant-sessions.db";
pub const MAXIMUM_SESSIONS_PER_OWNER: i64 = 64;
pub const MAXIMUM_SESSIONS_GLOBAL: i64 = 100_000;
pub const SESSION_LIFETIME_HOURS: i64 = 12;

#[derive(Clone, PartialEq, Eq)]
pub struct TemplateAssistantSession {
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for TemplateAssistantSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TemplateAssistantSession")
            .field("token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateAssistantSessionIdentity {
    pub user_id: i64,
    pub created_at: DateTime<Utc>,
}

impl From<TemplateAssistantSessionIdentity> for dtek_core::auth::TelegramWebAppIdentity {
    fn from(id: TemplateAssistantSessionIdentity) -> Self {
        Self {
            user_id: id.user_id,
            authenticated_at_utc: id.created_at,
        }
    }
}

/// Private website GPT capability sessions (`webapp-inbox/template-assistant-sessions.db`).
/// Stores only 64-char UPPERCASE SHA-256 hashes of 43-char base64url tokens.
#[derive(Debug, Clone)]
pub struct TemplateAssistantSessionStore {
    data_directory: PathBuf,
}

impl TemplateAssistantSessionStore {
    pub fn new(data_directory: impl Into<PathBuf>) -> Self {
        Self {
            data_directory: data_directory.into(),
        }
    }

    pub fn database_path(&self) -> StorageResult<PathBuf> {
        let root = normalize_db_path(&self.data_directory)?;
        Ok(root
            .join(WEBAPP_INBOX_DIR_NAME)
            .join(TEMPLATE_ASSISTANT_SESSIONS_DB_FILE_NAME))
    }

    pub async fn create(
        &self,
        user_id: i64,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<TemplateAssistantSession>> {
        if user_id <= 0 {
            return Err(StorageError::InvalidArgument(
                "user_id must be positive.".to_owned(),
            ));
        }
        let path = self.database_path()?;
        run_blocking(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut conn = open_and_init(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now_ts = now.timestamp();
            tx.execute(
                "DELETE FROM template_assistant_sessions WHERE expires_at <= ?1;",
                params![now_ts],
            )?;
            // Evict only this owner's oldest capabilities beyond (MAXIMUM_SESSIONS_PER_OWNER - 1).
            tx.execute(
                "DELETE FROM template_assistant_sessions WHERE token_hash IN (
                     SELECT token_hash FROM template_assistant_sessions
                     WHERE owner_id = ?1
                     ORDER BY created_at DESC, rowid DESC
                     LIMIT -1 OFFSET ?2
                 );",
                params![user_id, MAXIMUM_SESSIONS_PER_OWNER - 1],
            )?;
            let total: i64 = tx.query_row(
                "SELECT COUNT(*) FROM template_assistant_sessions;",
                [],
                |r| r.get(0),
            )?;
            if total >= MAXIMUM_SESSIONS_GLOBAL {
                tx.commit()?;
                return Ok(None);
            }
            let token = generate_base64url_token_32();
            let hash = sha256_hex_upper(token.as_bytes());
            let expires_at = now + Duration::hours(SESSION_LIFETIME_HOURS);
            tx.execute(
                "INSERT INTO template_assistant_sessions(token_hash,owner_id,created_at,expires_at)
                 VALUES(?1,?2,?3,?4);",
                params![hash, user_id, now_ts, expires_at.timestamp()],
            )?;
            tx.commit()?;
            Ok(Some(TemplateAssistantSession { token, expires_at }))
        })
        .await
    }

    pub async fn read(
        &self,
        token: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<TemplateAssistantSessionIdentity>> {
        let Some(token) = token else {
            return Ok(None);
        };
        if !is_well_formed_token_43(token) {
            return Ok(None);
        }
        let path = self.database_path()?;
        let hash = sha256_hex_upper(token.as_bytes());
        run_blocking(move || {
            if !path.exists() {
                return Ok(None);
            }
            let conn = open_read_only(&path, 15_000)?;
            if !table_exists(&conn, "template_assistant_sessions")? {
                return Ok(None);
            }
            let row = conn
                .query_row(
                    "SELECT owner_id,created_at FROM template_assistant_sessions
                     WHERE token_hash = ?1 AND expires_at > ?2;",
                    params![hash, now.timestamp()],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?;
            match row {
                None => Ok(None),
                Some((user_id, created_ts)) => {
                    let created_at =
                        Utc.timestamp_opt(created_ts, 0).single().ok_or_else(|| {
                            StorageError::InvalidData(
                                "Invalid template assistant session created_at timestamp."
                                    .to_owned(),
                            )
                        })?;
                    Ok(Some(TemplateAssistantSessionIdentity {
                        user_id,
                        created_at,
                    }))
                }
            }
        })
        .await
    }
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    let conn = open_rw_create(path, 15_000, false)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS template_assistant_sessions(
            token_hash TEXT PRIMARY KEY,
            owner_id INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_template_assistant_sessions_owner
            ON template_assistant_sessions(owner_id, created_at);
        CREATE INDEX IF NOT EXISTS idx_template_assistant_sessions_expiry
            ON template_assistant_sessions(expires_at);",
    )?;
    Ok(conn)
}
