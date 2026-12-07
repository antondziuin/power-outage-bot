use rusqlite::{params, OptionalExtension};
use std::path::Path;

use crate::error::StorageResult;
use crate::sqlite::{normalize_db_path, open_read_only, run_blocking, table_exists};

/// Read-only live subscription ownership verifier used by `dtek-webapp` auth middleware.
/// Uses `COLLATE BINARY` on `subscription_id` and NEVER creates or modifies `state.db`.
#[derive(Debug, Default, Clone)]
pub struct TelegramWebAppSubscriptionOwnerStore;

impl TelegramWebAppSubscriptionOwnerStore {
    pub fn new() -> Self {
        Self
    }

    pub async fn is_owner(
        &self,
        database_path: &Path,
        subscription_id: &str,
        owner_user_id: i64,
    ) -> StorageResult<bool> {
        if owner_user_id <= 0 || subscription_id.trim().is_empty() || subscription_id.len() > 256 {
            return Ok(false);
        }
        let Ok(path) = normalize_db_path(database_path) else {
            return Ok(false);
        };
        let sub_id = subscription_id.to_owned();
        run_blocking(move || {
            if !path.exists() {
                return Ok(false);
            }
            let conn = open_read_only(&path, 5_000)?;
            if !table_exists(&conn, "subscriptions")? {
                return Ok(false);
            }
            // Live configured bot database only; exact binary match on subscription_id.
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM subscriptions
                     WHERE subscription_id = ?1 COLLATE BINARY AND owner_user_id = ?2
                     LIMIT 1;",
                    params![sub_id, owner_user_id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
        .await
    }
}
