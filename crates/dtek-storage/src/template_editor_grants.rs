use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use std::path::Path;

use crate::dotnet_compat::{
    generate_base64url_token_32, is_well_formed_token_43, sha256_hex_upper,
};
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{
    normalize_db_path, open_read_only, open_rw_create, run_blocking, table_exists,
};

/// Inbox scope of submissions authorized by a template-editor grant instead of a Telegram launch token.
pub const TEMPLATE_EDITOR_SUBMISSION_SCOPE: &str = "template-editor";
pub const TEMPLATE_EDITOR_GRANTS_TABLE: &str = "template_editor_grants";
pub const TEMPLATE_EDITOR_GRANT_LIFETIME_HOURS: i64 = 24;
const MAXIMUM_GRANTS_PER_SUBSCRIPTION: i64 = 20;

/// Verified bot-issued template editor grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateEditorGrant {
    pub owner_user_id: i64,
    pub subscription_id: String,
    pub issued_at_utc: DateTime<Utc>,
    pub expires_at_utc: DateTime<Utc>,
}

/// Manages `template_editor_grants` in `telegram-channel-outage-bot-state.db`.
/// The worker writes grants; the WebApp only opens the DB read-only.
/// Only UPPERCASE SHA-256 hashes of tokens are stored.
#[derive(Debug, Default, Clone)]
pub struct TemplateEditorGrantStore;

impl TemplateEditorGrantStore {
    pub fn is_well_formed(token: &str) -> bool {
        is_well_formed_token_43(token)
    }

    /// Computes the UPPERCASE SHA-256 hex digest of a grant token (used both in DB and inbox `grantHash`).
    pub fn hash_token(token: &str) -> String {
        sha256_hex_upper(token.as_bytes())
    }

    /// Issues a new 24-hour template editor grant and returns the raw 43-character base64url token.
    pub async fn issue(
        database_path: &Path,
        owner_user_id: i64,
        subscription_id: &str,
        now: DateTime<Utc>,
    ) -> StorageResult<String> {
        if owner_user_id <= 0 {
            return Err(StorageError::InvalidArgument(
                "owner_user_id must be positive.".to_owned(),
            ));
        }
        if subscription_id.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "subscription_id is required.".to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        run_blocking(move || {
            let token = generate_base64url_token_32();
            let hash = Self::hash_token(&token);
            let now_ts = now.timestamp();
            let expires_ts = (now + Duration::hours(TEMPLATE_EDITOR_GRANT_LIFETIME_HOURS)).timestamp();

            let mut conn = open_rw_create(&path, 15_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS template_editor_grants(
                    token_hash TEXT NOT NULL PRIMARY KEY,
                    owner_id INTEGER NOT NULL,
                    subscription_id TEXT NOT NULL,
                    issued_at INTEGER NOT NULL,
                    expires_at INTEGER NOT NULL
                );",
            )?;
            tx.execute(
                "DELETE FROM template_editor_grants WHERE expires_at <= ?1;",
                params![now_ts],
            )?;
            tx.execute(
                "INSERT INTO template_editor_grants(token_hash,owner_id,subscription_id,issued_at,expires_at)
                 VALUES(?1,?2,?3,?4,?5);",
                params![hash, owner_user_id, sub_id, now_ts, expires_ts],
            )?;
            tx.execute(
                "DELETE FROM template_editor_grants
                 WHERE owner_id = ?1 AND subscription_id = ?2 AND token_hash NOT IN (
                     SELECT token_hash FROM template_editor_grants
                     WHERE owner_id = ?1 AND subscription_id = ?2
                     ORDER BY issued_at DESC, rowid DESC LIMIT ?3
                 );",
                params![owner_user_id, sub_id, MAXIMUM_GRANTS_PER_SUBSCRIPTION],
            )?;
            tx.commit()?;
            Ok(token)
        })
        .await
    }

    /// Finds an active grant by raw token (read-only; never creates or modifies `state.db`).
    pub async fn find(
        database_path: &Path,
        token: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<TemplateEditorGrant>> {
        let Some(token) = token else {
            return Ok(None);
        };
        if !Self::is_well_formed(token) {
            return Ok(None);
        }
        let hash = Self::hash_token(token);
        Self::find_by_hash(database_path, Some(&hash), now).await
    }

    /// Finds an active grant by its 64-char UPPERCASE SHA-256 hash (read-only).
    pub async fn find_by_hash(
        database_path: &Path,
        token_hash: Option<&str>,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<TemplateEditorGrant>> {
        let Some(hash) = token_hash else {
            return Ok(None);
        };
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
        {
            return Ok(None);
        }
        let path = normalize_db_path(database_path)?;
        let hash_owned = hash.to_owned();
        run_blocking(move || {
            if !path.exists() {
                return Ok(None);
            }
            let conn = open_read_only(&path, 5_000)?;
            if !table_exists(&conn, TEMPLATE_EDITOR_GRANTS_TABLE)? {
                return Ok(None);
            }
            let now_ts = now.timestamp();
            let row = conn
                .query_row(
                    "SELECT owner_id,subscription_id,issued_at,expires_at
                     FROM template_editor_grants
                     WHERE token_hash = ?1 AND expires_at > ?2;",
                    params![hash_owned, now_ts],
                    |r| {
                        let owner_user_id: i64 = r.get(0)?;
                        let subscription_id: String = r.get(1)?;
                        let issued_ts: i64 = r.get(2)?;
                        let expires_ts: i64 = r.get(3)?;
                        Ok((owner_user_id, subscription_id, issued_ts, expires_ts))
                    },
                )
                .optional()?;
            match row {
                None => Ok(None),
                Some((owner_user_id, subscription_id, issued_ts, expires_ts)) => {
                    let issued_at_utc =
                        Utc.timestamp_opt(issued_ts, 0).single().ok_or_else(|| {
                            StorageError::InvalidData(
                                "Invalid grant issued_at timestamp.".to_owned(),
                            )
                        })?;
                    let expires_at_utc =
                        Utc.timestamp_opt(expires_ts, 0).single().ok_or_else(|| {
                            StorageError::InvalidData(
                                "Invalid grant expires_at timestamp.".to_owned(),
                            )
                        })?;
                    Ok(Some(TemplateEditorGrant {
                        owner_user_id,
                        subscription_id,
                        issued_at_utc,
                        expires_at_utc,
                    }))
                }
            }
        })
        .await
    }
}
