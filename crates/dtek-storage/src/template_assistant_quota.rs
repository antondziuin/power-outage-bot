use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::dotnet_compat::{quota_day_window, resolve_strict_timezone};
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{normalize_db_path, open_rw_create, run_blocking};
use crate::webapp_submissions::WEBAPP_INBOX_DIR_NAME;

/// Configuration required by `TemplateAssistantQuotaStore`.
#[derive(Debug, Clone)]
pub struct TemplateAssistantQuotaConfig {
    pub data_directory: PathBuf,
    pub quota_database_file_name: String,
    pub daily_token_limit: i32,
    pub time_zone_id: String,
}

impl Default for TemplateAssistantQuotaConfig {
    fn default() -> Self {
        Self {
            data_directory: PathBuf::from("."),
            quota_database_file_name: "template-assistant-quota.db".to_owned(),
            daily_token_limit: 100_000,
            time_zone_id: "Europe/Kyiv".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateAssistantUsage {
    pub daily_limit: i32,
    pub used_tokens: i64,
    pub remaining_tokens: i64,
    pub resets_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateAssistantReservation {
    pub id: String,
    pub user_id: i64,
    pub day: String,
    pub reserved_tokens: i64,
    pub resets_at: DateTime<Utc>,
}

/// Result of an atomic `try_reserve` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaReservationAttempt {
    pub reserved: bool,
    pub reservation: Option<TemplateAssistantReservation>,
    pub usage: TemplateAssistantUsage,
}

/// Serialized daily token quota store (`webapp-inbox/template-assistant-quota.db`).
/// Uses `BEGIN IMMEDIATE` transactions so concurrent instances cannot overspend a user's budget.
#[derive(Debug, Clone)]
pub struct TemplateAssistantQuotaStore {
    config: TemplateAssistantQuotaConfig,
}

impl TemplateAssistantQuotaStore {
    pub fn new(config: TemplateAssistantQuotaConfig) -> Self {
        Self { config }
    }

    fn effective_limit(&self) -> i32 {
        self.config.daily_token_limit.clamp(1, 10_000_000)
    }

    fn usage_for(&self, used: i64, resets_at: DateTime<Utc>) -> TemplateAssistantUsage {
        let limit = self.effective_limit();
        TemplateAssistantUsage {
            daily_limit: limit,
            used_tokens: used,
            remaining_tokens: (i64::from(limit) - used).max(0),
            resets_at,
        }
    }

    /// Computes anonymous usage (zero budget entitlement, valid reset window).
    pub fn anonymous_usage(&self, now_utc: DateTime<Utc>) -> StorageResult<TemplateAssistantUsage> {
        let tz = resolve_strict_timezone(&self.config.time_zone_id)?;
        let (_, resets_at) = quota_day_window(now_utc, tz)?;
        Ok(TemplateAssistantUsage {
            daily_limit: self.effective_limit(),
            used_tokens: 0,
            remaining_tokens: 0,
            resets_at,
        })
    }

    pub async fn get(
        &self,
        user_id: i64,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<TemplateAssistantUsage> {
        if user_id <= 0 {
            return Err(StorageError::InvalidArgument(
                "user_id must be positive.".to_owned(),
            ));
        }
        let tz = resolve_strict_timezone(&self.config.time_zone_id)?;
        let (day, resets_at) = quota_day_window(now_utc, tz)?;
        let db_path = resolve_quota_db_path(&self.config)?;
        let limit = self.effective_limit();
        run_blocking(move || {
            let conn = open_and_init(&db_path)?;
            let used: i64 = conn
                .query_row(
                    "SELECT used_tokens FROM template_assistant_usage WHERE user_id = ?1 AND day = ?2;",
                    params![user_id, day],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            Ok(TemplateAssistantUsage {
                daily_limit: limit,
                used_tokens: used,
                remaining_tokens: (i64::from(limit) - used).max(0),
                resets_at,
            })
        })
        .await
    }

    pub async fn try_reserve(
        &self,
        user_id: i64,
        tokens: i32,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<QuotaReservationAttempt> {
        if user_id <= 0 {
            return Err(StorageError::InvalidArgument(
                "user_id must be positive.".to_owned(),
            ));
        }
        if tokens <= 0 {
            return Err(StorageError::InvalidArgument(
                "tokens must be positive.".to_owned(),
            ));
        }
        let tz = resolve_strict_timezone(&self.config.time_zone_id)?;
        let (day, resets_at) = quota_day_window(now_utc, tz)?;
        let db_path = resolve_quota_db_path(&self.config)?;
        let limit = self.effective_limit();
        let tokens_i64 = i64::from(tokens);
        run_blocking(move || {
            let mut conn = open_and_init(&db_path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let used: i64 = tx
                .query_row(
                    "SELECT used_tokens FROM template_assistant_usage WHERE user_id = ?1 AND day = ?2;",
                    params![user_id, day],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let remaining = (i64::from(limit) - used).max(0);
            if tokens_i64 > remaining {
                tx.commit()?;
                return Ok(QuotaReservationAttempt {
                    reserved: false,
                    reservation: None,
                    usage: TemplateAssistantUsage {
                        daily_limit: limit,
                        used_tokens: used,
                        remaining_tokens: remaining,
                        resets_at,
                    },
                });
            }
            let id = Uuid::new_v4().simple().to_string();
            tx.execute(
                "INSERT INTO template_assistant_usage(user_id,day,used_tokens) VALUES(?1,?2,?3)
                 ON CONFLICT(user_id,day) DO UPDATE SET used_tokens = used_tokens + excluded.used_tokens;",
                params![user_id, day, tokens_i64],
            )?;
            tx.execute(
                "INSERT INTO template_assistant_reservations(id,user_id,day,reserved_tokens)
                 VALUES(?1,?2,?3,?4);",
                params![id, user_id, day, tokens_i64],
            )?;
            tx.commit()?;
            let next_used = used.saturating_add(tokens_i64);
            Ok(QuotaReservationAttempt {
                reserved: true,
                reservation: Some(TemplateAssistantReservation {
                    id,
                    user_id,
                    day,
                    reserved_tokens: tokens_i64,
                    resets_at,
                }),
                usage: TemplateAssistantUsage {
                    daily_limit: limit,
                    used_tokens: next_used,
                    remaining_tokens: (i64::from(limit) - next_used).max(0),
                    resets_at,
                },
            })
        })
        .await
    }

    pub async fn settle(
        &self,
        reservation: &TemplateAssistantReservation,
        actual_tokens: i64,
    ) -> StorageResult<()> {
        if actual_tokens < 0 || actual_tokens > reservation.reserved_tokens {
            return Err(StorageError::InvalidArgument(
                "actual_tokens must be between 0 and reserved_tokens.".to_owned(),
            ));
        }
        let db_path = resolve_quota_db_path(&self.config)?;
        let res = reservation.clone();
        run_blocking(move || {
            let mut conn = open_and_init(&db_path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let stored: Option<i64> = tx
                .query_row(
                    "SELECT reserved_tokens FROM template_assistant_reservations
                     WHERE id = ?1 AND user_id = ?2 AND day = ?3 AND actual_tokens IS NULL;",
                    params![res.id, res.user_id, res.day],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(reserved) = stored else {
                tx.commit()?;
                return Ok(());
            };
            if actual_tokens > reserved {
                return Err(StorageError::InvalidArgument(
                    "actual_tokens exceeds stored reservation.".to_owned(),
                ));
            }
            let refund = reserved - actual_tokens;
            tx.execute(
                "UPDATE template_assistant_usage SET used_tokens = used_tokens - ?1
                 WHERE user_id = ?2 AND day = ?3;",
                params![refund, res.user_id, res.day],
            )?;
            tx.execute(
                "DELETE FROM template_assistant_reservations
                 WHERE id = ?1 AND actual_tokens IS NULL;",
                params![res.id],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Returns usage helper for callers that already hold `used` and `resets_at`.
    pub fn build_usage(&self, used: i64, resets_at: DateTime<Utc>) -> TemplateAssistantUsage {
        self.usage_for(used, resets_at)
    }
}

fn resolve_quota_db_path(config: &TemplateAssistantQuotaConfig) -> StorageResult<PathBuf> {
    let filename = config.quota_database_file_name.as_str();
    let base_name = Path::new(filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if filename.trim().is_empty()
        || filename != base_name
        || filename.contains('/')
        || filename.contains('\\')
        || matches!(filename, "." | "..")
        || !filename.to_ascii_lowercase().ends_with(".db")
    {
        return Err(StorageError::InvalidState(
            "Template assistant quota database must be a .db filename.".to_owned(),
        ));
    }
    let root = normalize_db_path(&config.data_directory)?;
    Ok(root.join(WEBAPP_INBOX_DIR_NAME).join(filename))
}

fn open_and_init(path: &Path) -> StorageResult<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = open_rw_create(path, 30_000, false)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS template_assistant_usage(
            user_id INTEGER NOT NULL,
            day TEXT NOT NULL,
            used_tokens INTEGER NOT NULL CHECK(used_tokens >= 0),
            PRIMARY KEY(user_id, day)
        );
        CREATE TABLE IF NOT EXISTS template_assistant_reservations(
            id TEXT PRIMARY KEY,
            user_id INTEGER NOT NULL,
            day TEXT NOT NULL,
            reserved_tokens INTEGER NOT NULL CHECK(reserved_tokens > 0),
            actual_tokens INTEGER
        );",
    )?;
    Ok(conn)
}
