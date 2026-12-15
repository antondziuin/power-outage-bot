use chrono::{DateTime, Duration, Utc};
use dtek_core::models::{
    BotDataApiBinding, BotDataApiBindingCutoverState, BotDataApiBindingParity,
    BotDataApiBootstrapCheckpoint, BotDataApiBootstrapPhase, BotDataApiStatusClaim,
    BotDataApiTelegramTransition,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use uuid::Uuid;

use crate::dotnet_compat::{
    canonical_bootstrap_api_url, format_dotnet_utc_o, parse_dotnet_datetime_utc,
    push_dotnet_json_string, sha256_hex_lower, sha256_hex_upper, validate_telegram_id,
};
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{normalize_db_path, open_read_only, open_rw_create, run_blocking};

const COMPLETED_STATUS_RETENTION_DAYS: i64 = 30;
const REFERENCE_SCHEDULE_NOTICE_DELAY_DAYS: i64 = 1;
const MAX_BOOTSTRAP_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceScheduleNotice {
    pub binding: BotDataApiBinding,
    pub group_key: String,
    pub line_id: Option<String>,
    pub previous_line_count: i32,
    pub line_selection_needs_confirmation: bool,
    pub selected_line_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceScheduleNoticeClaim {
    pub notice_key: String,
    pub lease_token: String,
    pub notice: ReferenceScheduleNotice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObserveReferenceScheduleRequest {
    pub api_base_url: String,
    pub binding: BotDataApiBinding,
    pub reference_group: Option<String>,
    pub now_utc: DateTime<Utc>,
    pub cooldown: Duration,
    pub selected_line_id: Option<String>,
    pub previous_line_count: i32,
    pub line_selection_needs_confirmation: bool,
    pub selected_line_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveBindingReadinessRequest {
    pub api_base_url: String,
    pub expected_binding: BotDataApiBinding,
    pub configuration_fingerprint: String,
    pub ready: bool,
    pub reason: String,
    pub checked_at_utc: DateTime<Utc>,
    pub parity: Option<BotDataApiBindingParity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataApiChangeCursor {
    pub epoch: i64,
    pub regional: i64,
    pub address: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiChangeHint {
    pub target: String,
    pub version: i64,
    pub observed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiChangePage {
    pub cursor: DataApiChangeCursor,
    pub reset: bool,
    pub regions: Vec<DataApiChangeHint>,
    pub addresses: Vec<DataApiChangeHint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiChangeJob {
    pub target: String,
    pub version: i64,
    pub lease: String,
    pub attempt: i32,
}

/// PascalCase wire representation of `BotDataApiBinding` inside `bot_data_api_address_fallback_notices.payload_json`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BindingWire {
    bot_id: i64,
    legacy_subscription_id: String,
    telegram_user_id: i64,
    user_subscription_id: i64,
    address_id: Option<String>,
    source_id: String,
    settlement: String,
    street: String,
    building: String,
    last_synchronized_at_utc: DateTime<Utc>,
    mapping_generation: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ReferenceScheduleNoticeWire {
    binding: BindingWire,
    group_key: String,
    #[serde(default)]
    line_id: Option<String>,
    #[serde(default)]
    previous_line_count: i32,
    #[serde(default)]
    line_selection_needs_confirmation: bool,
    #[serde(default)]
    selected_line_missing: bool,
}

impl From<&ReferenceScheduleNotice> for ReferenceScheduleNoticeWire {
    fn from(n: &ReferenceScheduleNotice) -> Self {
        Self {
            binding: BindingWire {
                bot_id: n.binding.bot_id,
                legacy_subscription_id: n.binding.legacy_subscription_id.clone(),
                telegram_user_id: n.binding.telegram_user_id,
                user_subscription_id: n.binding.user_subscription_id,
                address_id: n.binding.address_id.clone(),
                source_id: n.binding.source_id.clone(),
                settlement: n.binding.settlement.clone(),
                street: n.binding.street.clone(),
                building: n.binding.building.clone(),
                last_synchronized_at_utc: n.binding.last_synchronized_at_utc,
                mapping_generation: n.binding.mapping_generation.clone(),
            },
            group_key: n.group_key.clone(),
            line_id: n.line_id.clone(),
            previous_line_count: n.previous_line_count,
            line_selection_needs_confirmation: n.line_selection_needs_confirmation,
            selected_line_missing: n.selected_line_missing,
        }
    }
}

impl From<ReferenceScheduleNoticeWire> for ReferenceScheduleNotice {
    fn from(w: ReferenceScheduleNoticeWire) -> Self {
        Self {
            binding: BotDataApiBinding {
                bot_id: w.binding.bot_id,
                legacy_subscription_id: w.binding.legacy_subscription_id,
                telegram_user_id: w.binding.telegram_user_id,
                user_subscription_id: w.binding.user_subscription_id,
                address_id: w.binding.address_id,
                source_id: w.binding.source_id,
                settlement: w.binding.settlement,
                street: w.binding.street,
                building: w.binding.building,
                last_synchronized_at_utc: w.binding.last_synchronized_at_utc,
                mapping_generation: w.binding.mapping_generation,
            },
            group_key: w.group_key,
            line_id: w.line_id,
            previous_line_count: w.previous_line_count,
            line_selection_needs_confirmation: w.line_selection_needs_confirmation,
            selected_line_missing: w.selected_line_missing,
        }
    }
}

/// Additive DTEK Data API state store in `telegram-channel-outage-bot-state.db`:
/// bindings + triggers, telegram status outbox, bootstrap checkpoint, cutover readiness,
/// change feed cursor/inbox, reference notices, operator approvals, and regional activations.
#[derive(Debug, Default, Clone)]
pub struct BotDataApiStateStore;

impl BotDataApiStateStore {
    pub fn new() -> Self {
        Self
    }

    // =========================================================================
    // Bindings & Status Outbox (`BotDataApiStateStore.cs`)
    // =========================================================================

    pub async fn get_bindings(
        &self,
        database_path: &Path,
        bot_id: i64,
    ) -> StorageResult<Vec<BotDataApiBinding>> {
        validate_telegram_id(bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            ensure_schema_outer(&mut conn)?;
            let mut stmt = conn.prepare(
                "SELECT legacy_subscription_id,telegram_user_id,user_subscription_id,address_id,source_id,
                        settlement,street,building,last_synchronized_at_utc,mapping_generation
                 FROM bot_data_api_bindings
                 WHERE bot_id = ?1
                 ORDER BY legacy_subscription_id COLLATE BINARY;",
            )?;
            let mut rows = stmt.query(params![bot_id])?;
            let mut result = Vec::new();
            while let Some(row) = rows.next()? {
                let sync_raw: String = row.get(8)?;
                result.push(BotDataApiBinding {
                    bot_id,
                    legacy_subscription_id: row.get(0)?,
                    telegram_user_id: row.get(1)?,
                    user_subscription_id: row.get(2)?,
                    address_id: row.get(3)?,
                    source_id: row.get(4)?,
                    settlement: row.get(5)?,
                    street: row.get(6)?,
                    building: row.get(7)?,
                    last_synchronized_at_utc: parse_time(&sync_raw)?,
                    mapping_generation: row.get(9)?,
                });
            }
            Ok(result)
        })
        .await
    }

    pub async fn put_bindings(
        &self,
        database_path: &Path,
        bindings: Vec<BotDataApiBinding>,
    ) -> StorageResult<()> {
        let mut seen = HashSet::new();
        for b in &bindings {
            validate_binding(b)?;
            if !seen.insert((b.bot_id, b.legacy_subscription_id.clone())) {
                return Err(StorageError::InvalidArgument(
                    "One batch cannot map the same bot publication twice.".to_owned(),
                ));
            }
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            for b in &bindings {
                upsert_binding_row(&tx, b)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn put_binding(
        &self,
        database_path: &Path,
        binding: BotDataApiBinding,
    ) -> StorageResult<()> {
        self.put_bindings(database_path, vec![binding]).await
    }

    /// Backfills a previously `NULL` `address_id` on an existing binding (and its matching
    /// cutover row, if any) without rotating `mapping_generation` or invalidating an active
    /// cutover.
    pub async fn backfill_binding_address_id(
        &self,
        database_path: &Path,
        bot_id: i64,
        legacy_subscription_id: &str,
        address_id: &str,
    ) -> StorageResult<bool> {
        validate_telegram_id(bot_id)?;
        let legacy_id = legacy_subscription_id.trim().to_owned();
        let addr_id = address_id.trim().to_owned();
        if legacy_id.is_empty() || addr_id.is_empty() {
            return Ok(false);
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            let updated = tx.execute(
                "UPDATE bot_data_api_bindings
                 SET address_id = ?1
                 WHERE bot_id = ?2 AND legacy_subscription_id = ?3
                   AND (address_id IS NULL OR address_id = '');",
                params![addr_id, bot_id, legacy_id],
            )?;
            if updated > 0 {
                tx.execute(
                    "UPDATE bot_data_api_binding_cutovers
                     SET address_id = ?1
                     WHERE bot_id = ?2 AND legacy_subscription_id = ?3
                       AND (address_id IS NULL OR address_id = '');",
                    params![addr_id, bot_id, legacy_id],
                )?;
            }
            tx.commit()?;
            Ok(updated > 0)
        })
        .await
    }

    /// Enlists a binding upsert inside a caller's state transaction and returns the persisted `mapping_generation`.
    pub(crate) fn put_binding_in_tx(
        tx: &Transaction<'_>,
        binding: &BotDataApiBinding,
    ) -> StorageResult<BotDataApiBinding> {
        validate_binding(binding)?;
        ensure_schema_in_tx(tx)?;
        upsert_binding_row(tx, binding)?;
        let generation: Option<String> = tx
            .query_row(
                "SELECT mapping_generation FROM bot_data_api_bindings
                 WHERE bot_id = ?1 AND legacy_subscription_id = ?2;",
                params![binding.bot_id, binding.legacy_subscription_id],
                |r| r.get(0),
            )
            .optional()?;
        let generation = generation.ok_or_else(|| {
            StorageError::InvalidState("The publication mapping was not saved.".to_owned())
        })?;
        let mut updated = binding.clone();
        updated.mapping_generation = generation;
        Ok(updated)
    }

    pub async fn remove_binding(
        &self,
        database_path: &Path,
        bot_id: i64,
        legacy_subscription_id: &str,
    ) -> StorageResult<()> {
        validate_telegram_id(bot_id)?;
        if legacy_subscription_id.is_empty() {
            return Err(StorageError::InvalidArgument(
                "legacy_subscription_id is required.".to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        let legacy = legacy_subscription_id.to_owned();
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            ensure_schema_outer(&mut conn)?;
            conn.execute(
                "DELETE FROM bot_data_api_bindings WHERE bot_id = ?1 AND legacy_subscription_id = ?2;",
                params![bot_id, legacy],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn enqueue_status(
        &self,
        database_path: &Path,
        transition: BotDataApiTelegramTransition,
    ) -> StorageResult<i64> {
        validate_transition(&transition)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let generation = Self::enqueue_status_in_tx(&tx, &transition)?;
            tx.commit()?;
            Ok(generation)
        })
        .await
    }

    /// Enlists a Telegram block/unblock status transition in a caller's state transaction.
    pub(crate) fn enqueue_status_in_tx(
        tx: &Transaction<'_>,
        transition: &BotDataApiTelegramTransition,
    ) -> StorageResult<i64> {
        validate_transition(transition)?;
        ensure_schema_in_tx(tx)?;
        let current: Option<(i64, i64)> = tx
            .query_row(
                "SELECT generation,blocked FROM bot_data_api_telegram_status
                 WHERE bot_id = ?1 AND telegram_user_id = ?2;",
                params![transition.bot_id, transition.telegram_user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let mut previous_generation: i64 = 0;
        if let Some((gen, blocked_int)) = current {
            previous_generation = gen;
            if (blocked_int != 0) == transition.blocked {
                return Ok(previous_generation);
            }
        }
        let generation = previous_generation
            .checked_add(1)
            .ok_or_else(|| StorageError::InvalidState("Status generation overflow.".to_owned()))?;
        let blocked_flag: i64 = if transition.blocked { 1 } else { 0 };
        let at_str = format_dotnet_utc_o(transition.occurred_at_utc);
        tx.execute(
            "INSERT INTO bot_data_api_telegram_status (bot_id,telegram_user_id,generation,blocked,occurred_at_utc)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(bot_id,telegram_user_id) DO UPDATE SET
                 generation = excluded.generation,
                 blocked = excluded.blocked,
                 occurred_at_utc = excluded.occurred_at_utc;",
            params![
                transition.bot_id,
                transition.telegram_user_id,
                generation,
                blocked_flag,
                at_str,
            ],
        )?;
        tx.execute(
            "INSERT INTO bot_data_api_status_outbox (
                 bot_id,telegram_user_id,generation,blocked,occurred_at_utc,pending,attempts,next_retry_at_utc
             ) VALUES (?1,?2,?3,?4,?5,1,0,?5);",
            params![
                transition.bot_id,
                transition.telegram_user_id,
                generation,
                blocked_flag,
                at_str,
            ],
        )?;
        Ok(generation)
    }

    pub async fn try_claim_next_status(
        &self,
        database_path: &Path,
        bot_id: i64,
        now_utc: DateTime<Utc>,
        lease_duration: Option<Duration>,
    ) -> StorageResult<Option<BotDataApiStatusClaim>> {
        validate_telegram_id(bot_id)?;
        let lease = lease_duration.unwrap_or_else(|| Duration::minutes(2));
        if lease <= Duration::zero() || lease > Duration::hours(1) {
            return Err(StorageError::InvalidArgument(
                "lease_duration must be in (0, 1h].".to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            let now_str = format_dotnet_utc_o(now_utc);
            let row = tx
                .query_row(
                    "SELECT o.telegram_user_id,o.generation,o.blocked,o.occurred_at_utc,o.attempts
                     FROM bot_data_api_status_outbox o
                     WHERE o.bot_id = ?1 AND o.pending = 1 AND o.next_retry_at_utc <= ?2
                       AND (o.lease_until_utc IS NULL OR o.lease_until_utc <= ?2)
                       AND NOT EXISTS (
                           SELECT 1 FROM bot_data_api_status_outbox older
                           WHERE older.bot_id = o.bot_id
                             AND older.telegram_user_id = o.telegram_user_id
                             AND older.pending = 1
                             AND older.generation < o.generation
                       )
                     ORDER BY o.next_retry_at_utc, o.telegram_user_id, o.generation
                     LIMIT 1;",
                    params![bot_id, now_str],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i32>(4)?,
                        ))
                    },
                )
                .optional()?;

            let claim = match row {
                None => None,
                Some((telegram_user_id, generation, blocked_int, occurred_raw, attempts)) => {
                    let lease_token = Uuid::new_v4().simple().to_string();
                    let lease_until_utc = now_utc + lease;
                    let until_str = format_dotnet_utc_o(lease_until_utc);
                    tx.execute(
                        "UPDATE bot_data_api_status_outbox
                         SET lease_token = ?1, lease_until_utc = ?2
                         WHERE bot_id = ?3 AND telegram_user_id = ?4 AND generation = ?5 AND pending = 1;",
                        params![lease_token, until_str, bot_id, telegram_user_id, generation],
                    )?;
                    Some(BotDataApiStatusClaim {
                        bot_id,
                        telegram_user_id,
                        generation,
                        blocked: blocked_int != 0,
                        occurred_at_utc: parse_time(&occurred_raw)?,
                        attempts,
                        lease_token,
                        lease_until_utc,
                    })
                }
            };
            tx.commit()?;
            Ok(claim)
        })
        .await
    }

    pub async fn complete_status(
        &self,
        database_path: &Path,
        claim: BotDataApiStatusClaim,
        now_utc: Option<DateTime<Utc>>,
    ) -> StorageResult<bool> {
        let bot_id = claim.bot_id;
        let completed = self
            .finish_status_claim(database_path, claim, None, None)
            .await?;
        let path = normalize_db_path(database_path)?;
        let cutoff = format_dotnet_utc_o(
            now_utc.unwrap_or_else(Utc::now) - Duration::days(COMPLETED_STATUS_RETENTION_DAYS),
        );
        // Best-effort cleanup of old delivered outbox rows; busy DB must not fail already-delivered status.
        let _ = run_blocking(move || {
            let conn = open_rw_create(&path, 10_000, false)?;
            let _ = conn.execute(
                "DELETE FROM bot_data_api_status_outbox
                 WHERE bot_id = ?1 AND pending = 0 AND occurred_at_utc < ?2;",
                params![bot_id, cutoff],
            );
            Ok(())
        })
        .await;
        Ok(completed)
    }

    pub async fn retry_status(
        &self,
        database_path: &Path,
        claim: BotDataApiStatusClaim,
        retry_at_utc: DateTime<Utc>,
        classification: &str,
    ) -> StorageResult<bool> {
        let safe_err = if is_safe_classification(classification) {
            classification.to_owned()
        } else {
            "delivery_failed".to_owned()
        };
        self.finish_status_claim(database_path, claim, Some(retry_at_utc), Some(safe_err))
            .await
    }

    async fn finish_status_claim(
        &self,
        database_path: &Path,
        claim: BotDataApiStatusClaim,
        retry_at_utc: Option<DateTime<Utc>>,
        classification: Option<String>,
    ) -> StorageResult<bool> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            ensure_schema_outer(&mut conn)?;
            let updated = match retry_at_utc {
                None => conn.execute(
                    "UPDATE bot_data_api_status_outbox
                     SET pending = 0, lease_token = NULL, lease_until_utc = NULL, last_error = NULL
                     WHERE bot_id = ?1 AND telegram_user_id = ?2 AND generation = ?3
                       AND pending = 1 AND lease_token = ?4;",
                    params![
                        claim.bot_id,
                        claim.telegram_user_id,
                        claim.generation,
                        claim.lease_token
                    ],
                )?,
                Some(retry_dt) => conn.execute(
                    "UPDATE bot_data_api_status_outbox
                     SET attempts = attempts + 1, next_retry_at_utc = ?1, last_error = ?2,
                         lease_token = NULL, lease_until_utc = NULL
                     WHERE bot_id = ?3 AND telegram_user_id = ?4 AND generation = ?5
                       AND pending = 1 AND lease_token = ?6;",
                    params![
                        format_dotnet_utc_o(retry_dt),
                        classification.unwrap_or_else(|| "delivery_failed".to_owned()),
                        claim.bot_id,
                        claim.telegram_user_id,
                        claim.generation,
                        claim.lease_token
                    ],
                )?,
            };
            Ok(updated == 1)
        })
        .await
    }

    // =========================================================================
    // Bootstrap Checkpoint (`BotDataApiStateStore.Bootstrap.cs`)
    // =========================================================================

    pub async fn get_bootstrap(
        &self,
        database_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> StorageResult<Option<BotDataApiBootstrapCheckpoint>> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        validate_telegram_id(bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            if !path.exists() {
                return Ok(None);
            }
            let conn = open_read_only(&path, 10_000)?;
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='bot_data_api_bootstrap';",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Ok(None);
            }
            read_bootstrap(&conn, &api, bot_id)
        })
        .await
    }

    pub async fn get_or_create_bootstrap(
        &self,
        database_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        pending_snapshot_json: String,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<BotDataApiBootstrapCheckpoint> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        validate_telegram_id(bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_bootstrap_schema(&tx)?;
            if let Some(existing) = read_bootstrap(&tx, &api, bot_id)? {
                tx.commit()?;
                return Ok(existing);
            }
            let payload_bytes = pending_snapshot_json.as_bytes();
            if payload_bytes.len() > MAX_BOOTSTRAP_PAYLOAD_BYTES {
                return Err(StorageError::InvalidArgument(
                    "Initial API snapshot exceeds the local bootstrap payload limit.".to_owned(),
                ));
            }
            let parsed: serde_json::Value =
                serde_json::from_str(&pending_snapshot_json).map_err(|_| {
                    StorageError::InvalidArgument(
                        "Initial API snapshot must be a valid JSON object.".to_owned(),
                    )
                })?;
            if !parsed.is_object() {
                return Err(StorageError::InvalidArgument(
                    "Initial API snapshot must be a JSON object.".to_owned(),
                ));
            }

            let checkpoint = BotDataApiBootstrapCheckpoint {
                format_version: 1,
                api_base_url: api.clone(),
                bot_id,
                bootstrap_id: Uuid::new_v4().hyphenated().to_string(),
                snapshot_hash: sha256_hex_lower(payload_bytes),
                pending_snapshot_json,
                phase: BotDataApiBootstrapPhase::Pending,
                created_at_utc: now_utc,
                registered_at_utc: None,
                activated_at_utc: None,
                submission_attempts: 0,
                last_submission_at_utc: None,
            };
            tx.execute(
                "INSERT INTO bot_data_api_bootstrap (
                     api_base_url,bot_id,format_version,bootstrap_id,snapshot_hash,
                     pending_snapshot_json,phase,created_at_utc
                 ) VALUES (?1,?2,1,?3,?4,?5,'pending',?6);",
                params![
                    checkpoint.api_base_url,
                    checkpoint.bot_id,
                    checkpoint.bootstrap_id,
                    checkpoint.snapshot_hash,
                    checkpoint.pending_snapshot_json,
                    format_dotnet_utc_o(checkpoint.created_at_utc),
                ],
            )?;
            tx.commit()?;
            Ok(checkpoint)
        })
        .await
    }

    pub async fn complete_bootstrap_registration(
        &self,
        database_path: &Path,
        expected: BotDataApiBootstrapCheckpoint,
        bindings: Vec<BotDataApiBinding>,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<BotDataApiBootstrapCheckpoint> {
        let api = canonical_bootstrap_api_url(&expected.api_base_url)?;
        validate_telegram_id(expected.bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_bootstrap_schema(&tx)?;
            let current = read_bootstrap(&tx, &api, expected.bot_id)?.ok_or_else(|| {
                StorageError::InvalidState(
                    "The pending bootstrap checkpoint does not exist.".to_owned(),
                )
            })?;
            validate_bootstrap_fence(&current, &expected)?;
            if current.phase != BotDataApiBootstrapPhase::Pending {
                tx.commit()?;
                return Ok(current);
            }

            let mut seen = HashSet::new();
            for b in &bindings {
                validate_binding(b)?;
                if b.bot_id != current.bot_id || !seen.insert(b.legacy_subscription_id.clone()) {
                    return Err(StorageError::InvalidState(
                        "Bootstrap mappings must belong to this bot and contain unique legacy IDs."
                            .to_owned(),
                    ));
                }
            }
            ensure_schema_in_tx(&tx)?;
            for b in &bindings {
                put_bootstrap_binding(&tx, b)?;
            }
            let updated = tx.execute(
                "UPDATE bot_data_api_bootstrap SET phase='registered', registered_at_utc = ?1
                 WHERE api_base_url = ?2 AND bot_id = ?3 AND bootstrap_id = ?4
                   AND snapshot_hash = ?5 AND phase = 'pending';",
                params![
                    format_dotnet_utc_o(now_utc),
                    api,
                    expected.bot_id,
                    expected.bootstrap_id,
                    expected.snapshot_hash,
                ],
            )?;
            if updated != 1 {
                return Err(StorageError::InvalidState(
                    "Bootstrap checkpoint changed before local registration committed.".to_owned(),
                ));
            }
            tx.commit()?;
            let mut res = current;
            res.phase = BotDataApiBootstrapPhase::Registered;
            res.registered_at_utc = Some(now_utc);
            Ok(res)
        })
        .await
    }

    pub async fn mark_bootstrap_submission(
        &self,
        database_path: &Path,
        expected: BotDataApiBootstrapCheckpoint,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<BotDataApiBootstrapCheckpoint> {
        let api = canonical_bootstrap_api_url(&expected.api_base_url)?;
        validate_telegram_id(expected.bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_bootstrap_schema(&tx)?;
            let current = read_bootstrap(&tx, &api, expected.bot_id)?.ok_or_else(|| {
                StorageError::InvalidState("The pending bootstrap checkpoint does not exist.".to_owned())
            })?;
            validate_bootstrap_fence(&current, &expected)?;
            if current.phase != BotDataApiBootstrapPhase::Pending {
                return Err(StorageError::InvalidState(
                    "A completed registration cannot be submitted again.".to_owned(),
                ));
            }
            let attempts = current.submission_attempts.checked_add(1).ok_or_else(|| {
                StorageError::InvalidState("Submission attempts overflow.".to_owned())
            })?;
            let updated = tx.execute(
                "UPDATE bot_data_api_bootstrap SET submission_attempts = ?1, last_submission_at_utc = ?2
                 WHERE api_base_url = ?3 AND bot_id = ?4 AND bootstrap_id = ?5
                   AND snapshot_hash = ?6 AND phase = 'pending';",
                params![
                    attempts,
                    format_dotnet_utc_o(now_utc),
                    api,
                    expected.bot_id,
                    expected.bootstrap_id,
                    expected.snapshot_hash,
                ],
            )?;
            if updated != 1 {
                return Err(StorageError::InvalidState(
                    "Bootstrap checkpoint changed before submission was marked.".to_owned(),
                ));
            }
            tx.commit()?;
            let mut res = current;
            res.submission_attempts = attempts;
            res.last_submission_at_utc = Some(now_utc);
            Ok(res)
        })
        .await
    }

    pub async fn activate_bootstrap(
        &self,
        database_path: &Path,
        expected: BotDataApiBootstrapCheckpoint,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<BotDataApiBootstrapCheckpoint> {
        let api = canonical_bootstrap_api_url(&expected.api_base_url)?;
        validate_telegram_id(expected.bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_bootstrap_schema(&tx)?;
            let current = read_bootstrap(&tx, &api, expected.bot_id)?.ok_or_else(|| {
                StorageError::InvalidState("The bootstrap checkpoint does not exist.".to_owned())
            })?;
            validate_bootstrap_fence(&current, &expected)?;
            if current.phase == BotDataApiBootstrapPhase::Pending {
                return Err(StorageError::InvalidState(
                    "API registration must complete before activating shared schedules.".to_owned(),
                ));
            }
            if current.phase == BotDataApiBootstrapPhase::Active {
                tx.commit()?;
                return Ok(current);
            }
            let updated = tx.execute(
                "UPDATE bot_data_api_bootstrap SET phase='active', activated_at_utc = ?1
                 WHERE api_base_url = ?2 AND bot_id = ?3 AND bootstrap_id = ?4
                   AND snapshot_hash = ?5 AND phase = 'registered';",
                params![
                    format_dotnet_utc_o(now_utc),
                    api,
                    expected.bot_id,
                    expected.bootstrap_id,
                    expected.snapshot_hash,
                ],
            )?;
            if updated != 1 {
                return Err(StorageError::InvalidState(
                    "Bootstrap checkpoint changed before activation committed.".to_owned(),
                ));
            }
            tx.commit()?;
            let mut res = current;
            res.phase = BotDataApiBootstrapPhase::Active;
            res.activated_at_utc = Some(now_utc);
            Ok(res)
        })
        .await
    }

    pub async fn discard_rejected_bootstrap(
        &self,
        database_path: &Path,
        expected: BotDataApiBootstrapCheckpoint,
    ) -> StorageResult<bool> {
        let api = canonical_bootstrap_api_url(&expected.api_base_url)?;
        validate_telegram_id(expected.bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_bootstrap_schema(&tx)?;
            let deleted = tx.execute(
                "DELETE FROM bot_data_api_bootstrap
                 WHERE api_base_url = ?1 AND bot_id = ?2 AND phase = 'pending'
                   AND format_version = ?3 AND bootstrap_id = ?4 AND snapshot_hash = ?5
                   AND pending_snapshot_json = ?6 AND submission_attempts = ?7 AND submission_attempts <= 1;",
                params![
                    api,
                    expected.bot_id,
                    expected.format_version,
                    expected.bootstrap_id,
                    expected.snapshot_hash,
                    expected.pending_snapshot_json,
                    expected.submission_attempts,
                ],
            )?;
            tx.commit()?;
            Ok(deleted == 1)
        })
        .await
    }

    // =========================================================================
    // Cutover Readiness (`BotDataApiStateStore.Cutover.cs`)
    // =========================================================================

    pub(crate) fn preserve_automatic_group_cutover_in_tx(
        tx: &Transaction<'_>,
        previous: &BotDataApiBindingCutoverState,
        fingerprint: &str,
    ) -> StorageResult<()> {
        validate_cutover_binding(&previous.binding, fingerprint)?;
        let activated = previous.activated_at_utc.ok_or_else(|| {
            StorageError::InvalidState("An active provider approval is required.".to_owned())
        })?;
        let updated = tx.execute(
            "UPDATE bot_data_api_binding_cutovers SET configuration_fingerprint = ?1
             WHERE api_base_url = ?2 AND bot_id = ?3 AND legacy_subscription_id = ?4
               AND configuration_fingerprint = ?5 AND activated_at_utc = ?6 AND ready = 1
               AND mapping_generation = ?7 AND telegram_user_id = ?8 AND user_subscription_id = ?9
               AND address_id IS ?10 AND source_id = ?11 AND settlement = ?12 AND street = ?13 AND building = ?14
               AND EXISTS (
                   SELECT 1 FROM bot_data_api_bindings b
                   WHERE b.bot_id = ?3 AND b.legacy_subscription_id = ?4
                     AND b.mapping_generation = ?7 AND b.telegram_user_id = ?8 AND b.user_subscription_id = ?9
                     AND b.address_id IS ?10 AND b.source_id = ?11 AND b.settlement = ?12 AND b.street = ?13 AND b.building = ?14
               );",
            params![
                fingerprint,
                previous.api_base_url,
                previous.binding.bot_id,
                previous.binding.legacy_subscription_id,
                previous.configuration_fingerprint,
                format_dotnet_utc_o(activated),
                previous.binding.mapping_generation,
                previous.binding.telegram_user_id,
                previous.binding.user_subscription_id,
                previous.binding.address_id,
                previous.binding.source_id,
                previous.binding.settlement,
                previous.binding.street,
                previous.binding.building,
            ],
        )?;
        if updated != 1 {
            return Err(StorageError::InvalidState(
                "The provider approval changed while enabling automatic group selection."
                    .to_owned(),
            ));
        }
        Ok(())
    }

    pub async fn get_binding_cutovers(
        &self,
        database_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> StorageResult<Vec<BotDataApiBindingCutoverState>> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        validate_telegram_id(bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            if !path.exists() {
                return Ok(Vec::new());
            }
            let conn = open_read_only(&path, 10_000)?;
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='bot_data_api_binding_cutovers';",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Ok(Vec::new());
            }
            read_binding_cutovers(&conn, &api, bot_id, None)
        })
        .await
    }

    pub async fn save_binding_readiness(
        &self,
        database_path: &Path,
        req: SaveBindingReadinessRequest,
    ) -> StorageResult<bool> {
        let api = canonical_bootstrap_api_url(&req.api_base_url)?;
        validate_cutover_binding(&req.expected_binding, &req.configuration_fingerprint)?;
        if !is_safe_classification(&req.reason) {
            return Err(StorageError::InvalidArgument(
                "Readiness reason must be a bounded classification, never free-form provider data."
                    .to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            let b = &req.expected_binding;
            let p = req.parity.unwrap_or_default();
            let saved = tx.execute(
                "INSERT INTO bot_data_api_binding_cutovers (
                     api_base_url,bot_id,legacy_subscription_id,mapping_generation,
                     telegram_user_id,user_subscription_id,address_id,source_id,settlement,street,building,
                     configuration_fingerprint,ready,reason,last_checked_at_utc,
                     group_matched,outage_matched,today_matched,tomorrow_matched
                 )
                 SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19
                 FROM bot_data_api_bindings b
                 WHERE b.bot_id = ?2 AND b.legacy_subscription_id = ?3 AND b.mapping_generation = ?4
                   AND b.telegram_user_id = ?5 AND b.user_subscription_id = ?6 AND b.address_id IS ?7
                   AND b.source_id = ?8 AND b.settlement = ?9 AND b.street = ?10 AND b.building = ?11
                 ON CONFLICT(api_base_url,bot_id,legacy_subscription_id) DO UPDATE SET
                     mapping_generation = excluded.mapping_generation,
                     telegram_user_id = excluded.telegram_user_id,
                     user_subscription_id = excluded.user_subscription_id,
                     address_id = excluded.address_id,
                     source_id = excluded.source_id,
                     settlement = excluded.settlement,
                     street = excluded.street,
                     building = excluded.building,
                     configuration_fingerprint = excluded.configuration_fingerprint,
                     ready = excluded.ready,
                     reason = excluded.reason,
                     last_checked_at_utc = excluded.last_checked_at_utc,
                     group_matched = excluded.group_matched,
                     outage_matched = excluded.outage_matched,
                     today_matched = excluded.today_matched,
                     tomorrow_matched = excluded.tomorrow_matched,
                     activated_at_utc = CASE
                         WHEN configuration_fingerprint = excluded.configuration_fingerprint
                          AND mapping_generation = excluded.mapping_generation
                         THEN activated_at_utc ELSE NULL END
                 WHERE excluded.last_checked_at_utc >= last_checked_at_utc;",
                params![
                    api,
                    b.bot_id,
                    b.legacy_subscription_id,
                    b.mapping_generation,
                    b.telegram_user_id,
                    b.user_subscription_id,
                    b.address_id,
                    b.source_id,
                    b.settlement,
                    b.street,
                    b.building,
                    req.configuration_fingerprint,
                    if req.ready { 1i64 } else { 0i64 },
                    req.reason,
                    format_dotnet_utc_o(req.checked_at_utc),
                    nullable_flag(p.group_matched),
                    nullable_flag(p.outage_matched),
                    nullable_flag(p.today_matched),
                    nullable_flag(p.tomorrow_matched),
                ],
            )? == 1;
            tx.commit()?;
            Ok(saved)
        })
        .await
    }

    pub async fn activate_binding(
        &self,
        database_path: &Path,
        expected_bootstrap: BotDataApiBootstrapCheckpoint,
        expected_binding: BotDataApiBinding,
        configuration_fingerprint: String,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<Option<BotDataApiBindingCutoverState>> {
        let api = canonical_bootstrap_api_url(&expected_bootstrap.api_base_url)?;
        validate_cutover_binding(&expected_binding, &configuration_fingerprint)?;
        if expected_bootstrap.bot_id != expected_binding.bot_id {
            return Err(StorageError::InvalidArgument(
                "Publication and bootstrap must belong to the same bot.".to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            ensure_bootstrap_schema(&tx)?;
            let checkpoint = read_bootstrap(&tx, &api, expected_binding.bot_id)?.ok_or_else(|| {
                StorageError::InvalidState("The bootstrap checkpoint does not exist.".to_owned())
            })?;
            validate_bootstrap_fence(&checkpoint, &expected_bootstrap)?;
            if checkpoint.phase == BotDataApiBootstrapPhase::Pending {
                return Err(StorageError::InvalidState(
                    "API registration must complete before activating a publication.".to_owned(),
                ));
            }
            let b = &expected_binding;
            let updated = tx.execute(
                "UPDATE bot_data_api_binding_cutovers SET activated_at_utc = COALESCE(activated_at_utc, ?1)
                 WHERE api_base_url = ?2 AND bot_id = ?3 AND legacy_subscription_id = ?4
                   AND mapping_generation = ?5 AND configuration_fingerprint = ?6 AND ready = 1
                   AND telegram_user_id = ?7 AND user_subscription_id = ?8 AND address_id IS ?9
                   AND source_id = ?10 AND settlement = ?11 AND street = ?12 AND building = ?13
                   AND EXISTS (
                       SELECT 1 FROM bot_data_api_bindings b
                       WHERE b.bot_id = ?3 AND b.legacy_subscription_id = ?4
                         AND b.mapping_generation = ?5 AND b.telegram_user_id = ?7 AND b.user_subscription_id = ?8
                         AND b.address_id IS ?9 AND b.source_id = ?10 AND b.settlement = ?11
                         AND b.street = ?12 AND b.building = ?13
                   );",
                params![
                    format_dotnet_utc_o(now_utc),
                    api,
                    b.bot_id,
                    b.legacy_subscription_id,
                    b.mapping_generation,
                    configuration_fingerprint,
                    b.telegram_user_id,
                    b.user_subscription_id,
                    b.address_id,
                    b.source_id,
                    b.settlement,
                    b.street,
                    b.building,
                ],
            )?;
            if updated != 1 {
                tx.commit()?;
                return Ok(None);
            }
            let mut rows = read_binding_cutovers(
                &tx,
                &api,
                expected_binding.bot_id,
                Some(&expected_binding.legacy_subscription_id),
            )?;
            tx.commit()?;
            Ok(rows.pop())
        })
        .await
    }

    // =========================================================================
    // Change Feed (`BotDataApiStateStore.ChangeFeed.cs`)
    // =========================================================================

    pub async fn initialize_change_feed(&self, database_path: &Path) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_rw_create(&path, 10_000, false)?;
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS bot_change_cursor (
                     scope TEXT PRIMARY KEY,
                     epoch INTEGER NOT NULL,
                     regional INTEGER NOT NULL,
                     address INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS bot_change_inbox (
                     scope TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     target TEXT NOT NULL,
                     version INTEGER NOT NULL,
                     ready_at INTEGER NOT NULL DEFAULT 0,
                     lease TEXT,
                     attempts INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY (scope, kind, target, version)
                 );
                 CREATE INDEX IF NOT EXISTS ix_bot_change_inbox_due
                     ON bot_change_inbox(scope, kind, ready_at, version);",
            )?;
            crate::queue_alerts::init(&conn)
        })
        .await
    }

    pub async fn get_change_cursor(
        &self,
        database_path: &Path,
        scope: &str,
    ) -> StorageResult<Option<DataApiChangeCursor>> {
        let path = normalize_db_path(database_path)?;
        let scope_owned = scope.to_owned();
        run_blocking(move || {
            let conn = open_rw_create(&path, 10_000, false)?;
            read_change_cursor(&conn, &scope_owned)
        })
        .await
    }

    pub async fn save_change_page(
        &self,
        database_path: &Path,
        scope: &str,
        expected: Option<DataApiChangeCursor>,
        page: DataApiChangePage,
    ) -> StorageResult<bool> {
        let path = normalize_db_path(database_path)?;
        let scope_owned = scope.to_owned();
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if read_change_cursor(&tx, &scope_owned)? != expected {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO bot_change_cursor(scope,epoch,regional,address) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(scope) DO UPDATE SET
                     epoch = excluded.epoch,
                     regional = excluded.regional,
                     address = excluded.address;",
                params![
                    scope_owned,
                    page.cursor.epoch,
                    page.cursor.regional,
                    page.cursor.address
                ],
            )?;
            if let Some(exp) = expected {
                if page.reset
                    && (page.cursor.epoch != exp.epoch
                        || page.cursor.regional < exp.regional
                        || page.cursor.address < exp.address)
                {
                    tx.execute(
                        "DELETE FROM bot_change_inbox WHERE scope = ?1;",
                        params![scope_owned],
                    )?;
                }
            }
            save_change_hints(&tx, &scope_owned, "region", &page.regions)?;
            save_change_hints(&tx, &scope_owned, "address", &page.addresses)?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub async fn claim_change(
        &self,
        database_path: &Path,
        scope: &str,
        kind: &str,
        now: DateTime<Utc>,
    ) -> StorageResult<Option<DataApiChangeJob>> {
        let path = normalize_db_path(database_path)?;
        let scope_owned = scope.to_owned();
        let kind_owned = kind.to_owned();
        run_blocking(move || {
            let conn = open_rw_create(&path, 10_000, false)?;
            let lease = Uuid::new_v4().simple().to_string();
            let now_ms = now.timestamp_millis();
            let until_ms = (now + Duration::minutes(2)).timestamp_millis();
            let job = conn
                .query_row(
                    "UPDATE bot_change_inbox SET lease = ?1, ready_at = ?2, attempts = attempts + 1
                     WHERE rowid = (
                         SELECT j.rowid FROM bot_change_inbox j
                         WHERE j.scope = ?3 AND j.kind = ?4 AND j.ready_at <= ?5
                           AND NOT EXISTS (
                               SELECT 1 FROM bot_change_inbox peer
                               WHERE peer.scope = j.scope AND peer.kind = j.kind AND peer.target = j.target
                                 AND ((peer.lease IS NOT NULL AND peer.ready_at > ?5)
                                      OR (peer.version < j.version AND peer.ready_at <= ?5))
                           )
                         ORDER BY j.ready_at, j.version
                         LIMIT 1
                     )
                     RETURNING target, version, lease, attempts;",
                    params![lease, until_ms, scope_owned, kind_owned, now_ms],
                    |r| {
                        Ok(DataApiChangeJob {
                            target: r.get(0)?,
                            version: r.get(1)?,
                            lease: r.get(2)?,
                            attempt: r.get(3)?,
                        })
                    },
                )
                .optional()?;
            Ok(job)
        })
        .await
    }

    pub async fn finish_change(
        &self,
        database_path: &Path,
        scope: &str,
        kind: &str,
        job: DataApiChangeJob,
        retry_at: Option<DateTime<Utc>>,
    ) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        let scope_owned = scope.to_owned();
        let kind_owned = kind.to_owned();
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(time) = retry_at {
                tx.execute(
                    "UPDATE bot_change_inbox SET ready_at = ?1, lease = NULL
                     WHERE scope = ?2 AND kind = ?3 AND target = ?4 AND version = ?5 AND lease = ?6;",
                    params![
                        time.timestamp_millis(),
                        scope_owned,
                        kind_owned,
                        job.target,
                        job.version,
                        job.lease
                    ],
                )?;
            } else {
                if kind_owned == "address" {
                    // Atomically hand the schedule to the graph renderer so restart cannot lose it.
                    tx.execute(
                        "INSERT OR IGNORE INTO bot_change_inbox(scope,kind,target,version,enqueued_at)
                         SELECT scope,'address-graph',target,version,unixepoch()*1000 FROM bot_change_inbox
                         WHERE scope = ?1 AND kind = ?2 AND target = ?3 AND version = ?4 AND lease = ?5
                           AND NOT EXISTS (
                               SELECT 1 FROM bot_change_inbox graph
                               WHERE graph.scope = ?1 AND graph.kind = 'address-graph'
                                 AND graph.target = ?3 AND graph.version >= ?4
                           );",
                        params![scope_owned, kind_owned, job.target, job.version, job.lease],
                    )?;
                    tx.execute(
                        "DELETE FROM bot_change_inbox
                         WHERE scope = ?1 AND kind = 'address-graph' AND target = ?2
                           AND version < (
                               SELECT MAX(version) FROM bot_change_inbox
                               WHERE scope = ?1 AND kind = 'address-graph' AND target = ?2
                           )
                           AND lease IS NULL;",
                        params![scope_owned, job.target],
                    )?;
                }
                tx.execute(
                    "DELETE FROM bot_change_inbox
                     WHERE scope = ?1 AND kind = ?2 AND target = ?3 AND version = ?4 AND lease = ?5;",
                    params![scope_owned, kind_owned, job.target, job.version, job.lease],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn next_change_delay(
        &self,
        database_path: &Path,
        scope: &str,
        kind: &str,
        now: DateTime<Utc>,
    ) -> StorageResult<Duration> {
        let path = normalize_db_path(database_path)?;
        let scope_owned = scope.to_owned();
        let kind_owned = kind.to_owned();
        run_blocking(move || {
            let conn = open_rw_create(&path, 10_000, false)?;
            let next: Option<i64> = conn
                .query_row(
                    "SELECT MIN(MAX(j.ready_at, COALESCE((
                         SELECT MAX(peer.ready_at) FROM bot_change_inbox peer
                         WHERE peer.scope = j.scope AND peer.kind = j.kind
                           AND peer.target = j.target AND peer.lease IS NOT NULL
                     ), 0)))
                     FROM bot_change_inbox j
                     WHERE j.scope = ?1 AND j.kind = ?2;",
                    params![scope_owned, kind_owned],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let ms = match next {
                Some(due) => (due - now.timestamp_millis()).clamp(50, 20_000),
                None => 20_000,
            };
            Ok(Duration::milliseconds(ms))
        })
        .await
    }

    // =========================================================================
    // Reference Schedule Notices (`BotDataApiStateStore.ReferenceNotices.cs`)
    // =========================================================================

    /// Computes exact UPPERCASE SHA-256 notice key matching `BotDataApiStateStore.ReferenceNoticeKey`.
    pub fn reference_notice_key(
        api_base_url: &str,
        binding: &BotDataApiBinding,
    ) -> StorageResult<String> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        let mut json = String::with_capacity(256);
        json.push_str("{\"Api\":");
        push_dotnet_json_string(&mut json, &api);
        let _ = write!(
            json,
            ",\"BotId\":{},\"TelegramUserId\":{},\"SourceId\":",
            binding.bot_id, binding.telegram_user_id
        );
        push_dotnet_json_string(&mut json, &binding.source_id);
        json.push_str(",\"Settlement\":");
        push_dotnet_json_string(&mut json, &binding.settlement);
        json.push_str(",\"Street\":");
        push_dotnet_json_string(&mut json, &binding.street);
        json.push_str(",\"Building\":");
        push_dotnet_json_string(&mut json, &binding.building);
        json.push('}');
        Ok(sha256_hex_upper(json.as_bytes()))
    }

    pub async fn observe_reference_schedule(
        &self,
        database_path: &Path,
        req: ObserveReferenceScheduleRequest,
    ) -> StorageResult<()> {
        validate_binding(&req.binding)?;
        if req.cooldown < Duration::zero() {
            return Err(StorageError::InvalidArgument(
                "cooldown must be non-negative.".to_owned(),
            ));
        }
        let api = canonical_bootstrap_api_url(&req.api_base_url)?;
        let key = Self::reference_notice_key(&api, &req.binding)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            let is_reference = req.selected_line_missing
                || req
                    .reference_group
                    .as_deref()
                    .is_some_and(|g| !g.trim().is_empty());

            if is_reference {
                let mut due_at =
                    req.now_utc + Duration::days(REFERENCE_SCHEDULE_NOTICE_DELAY_DAYS);
                let prev_delivered: Option<String> = tx
                    .query_row(
                        "SELECT last_delivered_at_utc FROM bot_data_api_address_fallback_notices
                         WHERE notice_key = ?1;",
                        params![key],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(delivered_str) = prev_delivered {
                    let cooldown_until = parse_time(&delivered_str)? + req.cooldown;
                    if cooldown_until > due_at {
                        due_at = cooldown_until;
                    }
                }
                let mut notice_binding = req.binding.clone();
                notice_binding.legacy_subscription_id = "reference-notice".to_owned();
                notice_binding.mapping_generation = String::new();
                notice_binding.last_synchronized_at_utc = DateTime::<Utc>::UNIX_EPOCH;
                notice_binding.address_id = None;
                let notice = ReferenceScheduleNotice {
                    binding: notice_binding,
                    group_key: req.reference_group.unwrap_or_default(),
                    line_id: req.selected_line_id,
                    previous_line_count: req.previous_line_count,
                    line_selection_needs_confirmation: req.line_selection_needs_confirmation,
                    selected_line_missing: req.selected_line_missing,
                };
                let payload = serde_json::to_string(&ReferenceScheduleNoticeWire::from(&notice))?;
                tx.execute(
                    "INSERT INTO bot_data_api_address_fallback_notices
                         (notice_key,api_base_url,bot_id,payload_json,is_reference,pending,next_attempt_at_utc,first_unconfirmed_at_utc)
                     VALUES (?1,?2,?3,?4,1,1,?5,?6)
                     ON CONFLICT(notice_key) DO UPDATE SET
                         payload_json = excluded.payload_json,
                         is_reference = 1,
                         pending = CASE WHEN is_reference = 0 THEN 1 ELSE pending END,
                         next_attempt_at_utc = CASE
                             WHEN is_reference = 0 OR first_unconfirmed_at_utc IS NULL
                             THEN excluded.next_attempt_at_utc ELSE next_attempt_at_utc END,
                         first_unconfirmed_at_utc = CASE
                             WHEN is_reference = 0 OR first_unconfirmed_at_utc IS NULL
                             THEN excluded.first_unconfirmed_at_utc ELSE first_unconfirmed_at_utc END,
                         lease_token = CASE
                             WHEN payload_json <> excluded.payload_json OR is_reference = 0
                               OR first_unconfirmed_at_utc IS NULL
                             THEN NULL ELSE lease_token END;",
                    params![
                        key,
                        api,
                        req.binding.bot_id,
                        payload,
                        format_dotnet_utc_o(due_at),
                        format_dotnet_utc_o(req.now_utc),
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE bot_data_api_address_fallback_notices
                     SET is_reference = 0, pending = 0, lease_token = NULL, first_unconfirmed_at_utc = NULL
                     WHERE notice_key = ?1;",
                    params![key],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn claim_reference_schedule_notice(
        &self,
        database_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<Option<ReferenceScheduleNoticeClaim>> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            let now_str = format_dotnet_utc_o(now_utc);
            let cutoff_str =
                format_dotnet_utc_o(now_utc - Duration::days(REFERENCE_SCHEDULE_NOTICE_DELAY_DAYS));
            let row: Option<(String, String)> = tx
                .query_row(
                    "SELECT notice_key, payload_json FROM bot_data_api_address_fallback_notices
                     WHERE api_base_url = ?1 AND bot_id = ?2 AND pending = 1 AND is_reference = 1
                       AND next_attempt_at_utc <= ?3 AND first_unconfirmed_at_utc <= ?4
                     ORDER BY next_attempt_at_utc, notice_key
                     LIMIT 1;",
                    params![api, bot_id, now_str, cutoff_str],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            let claim = match row {
                None => None,
                Some((notice_key, payload_json)) => {
                    let wire: ReferenceScheduleNoticeWire = serde_json::from_str(&payload_json)?;
                    let lease_token = Uuid::new_v4().simple().to_string();
                    tx.execute(
                        "UPDATE bot_data_api_address_fallback_notices
                         SET lease_token = ?1, next_attempt_at_utc = ?2
                         WHERE notice_key = ?3;",
                        params![
                            lease_token,
                            format_dotnet_utc_o(now_utc + Duration::minutes(1)),
                            notice_key
                        ],
                    )?;
                    Some(ReferenceScheduleNoticeClaim {
                        notice_key,
                        lease_token,
                        notice: ReferenceScheduleNotice::from(wire),
                    })
                }
            };
            tx.commit()?;
            Ok(claim)
        })
        .await
    }

    pub async fn complete_reference_schedule_notice(
        &self,
        database_path: &Path,
        claim: ReferenceScheduleNoticeClaim,
        now_utc: DateTime<Utc>,
        delivered: bool,
    ) -> StorageResult<bool> {
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let conn = open_rw_create(&path, 10_000, false)?;
            let updated = if delivered {
                conn.execute(
                    "UPDATE bot_data_api_address_fallback_notices
                     SET pending = 0, lease_token = NULL,
                         last_delivered_at_utc = CASE
                             WHEN last_delivered_at_utc IS NULL OR last_delivered_at_utc < ?1
                             THEN ?1 ELSE last_delivered_at_utc END
                     WHERE notice_key = ?2;",
                    params![format_dotnet_utc_o(now_utc), claim.notice_key],
                )?
            } else {
                conn.execute(
                    "UPDATE bot_data_api_address_fallback_notices
                     SET next_attempt_at_utc = ?1, lease_token = NULL
                     WHERE notice_key = ?2 AND lease_token = ?3 AND is_reference = 1 AND pending = 1;",
                    params![
                        format_dotnet_utc_o(now_utc + Duration::minutes(10)),
                        claim.notice_key,
                        claim.lease_token
                    ],
                )?
            };
            Ok(updated == 1)
        })
        .await
    }

    pub async fn is_reference_schedule_notice_current(
        &self,
        database_path: &Path,
        claim: &ReferenceScheduleNoticeClaim,
    ) -> StorageResult<bool> {
        let path = normalize_db_path(database_path)?;
        let key = claim.notice_key.clone();
        let lease = claim.lease_token.clone();
        run_blocking(move || {
            let conn = open_rw_create(&path, 10_000, false)?;
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM bot_data_api_address_fallback_notices
                     WHERE notice_key = ?1 AND lease_token = ?2 AND pending = 1 AND is_reference = 1;",
                    params![key, lease],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
        .await
    }

    // =========================================================================
    // Operator Approvals & Regional Activations (`OperatorApprovals.cs`)
    // =========================================================================

    pub async fn get_operator_approvals(
        &self,
        database_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> StorageResult<HashMap<String, String>> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        validate_telegram_id(bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            ensure_schema_outer(&mut conn)?;
            let mut stmt = conn.prepare(
                "SELECT legacy_subscription_id,configuration_fingerprint
                 FROM bot_data_api_operator_approvals
                 WHERE api_base_url = ?1 AND bot_id = ?2;",
            )?;
            let mut rows = stmt.query(params![api, bot_id])?;
            let mut map = HashMap::new();
            while let Some(row) = rows.next()? {
                map.insert(row.get(0)?, row.get(1)?);
            }
            Ok(map)
        })
        .await
    }

    pub async fn save_operator_approvals(
        &self,
        database_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        approvals: HashMap<String, String>,
    ) -> StorageResult<()> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        validate_telegram_id(bot_id)?;
        for (k, v) in &approvals {
            if k.trim().is_empty() || v.len() != 64 || !v.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(StorageError::InvalidArgument(
                    "Invalid approval identity.".to_owned(),
                ));
            }
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            let now_str = format_dotnet_utc_o(Utc::now());
            for (legacy_id, fp) in &approvals {
                tx.execute(
                    "INSERT INTO bot_data_api_operator_approvals
                         (api_base_url,bot_id,legacy_subscription_id,configuration_fingerprint,approved_at_utc)
                     VALUES (?1,?2,?3,?4,?5)
                     ON CONFLICT(api_base_url,bot_id,legacy_subscription_id) DO UPDATE SET
                         configuration_fingerprint = excluded.configuration_fingerprint,
                         approved_at_utc = excluded.approved_at_utc;",
                    params![api, bot_id, legacy_id, fp, now_str],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn get_regional_activations(
        &self,
        database_path: &Path,
        api_base_url: &str,
        bot_id: i64,
    ) -> StorageResult<HashMap<String, String>> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        validate_telegram_id(bot_id)?;
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            ensure_schema_outer(&mut conn)?;
            let mut stmt = conn.prepare(
                "SELECT legacy_subscription_id,configuration_fingerprint
                 FROM bot_data_api_regional_activations
                 WHERE api_base_url = ?1 AND bot_id = ?2;",
            )?;
            let mut rows = stmt.query(params![api, bot_id])?;
            let mut map = HashMap::new();
            while let Some(row) = rows.next()? {
                map.insert(row.get(0)?, row.get(1)?);
            }
            Ok(map)
        })
        .await
    }

    pub async fn save_regional_activations(
        &self,
        database_path: &Path,
        api_base_url: &str,
        bot_id: i64,
        activations: HashMap<String, (String, String)>,
        now_utc: DateTime<Utc>,
    ) -> StorageResult<()> {
        let api = canonical_bootstrap_api_url(api_base_url)?;
        validate_telegram_id(bot_id)?;
        if activations.is_empty() {
            return Ok(());
        }
        for (k, (fp, reason)) in &activations {
            if k.trim().is_empty()
                || fp.len() != 64
                || !fp.bytes().all(|b| b.is_ascii_hexdigit())
                || reason.trim().is_empty()
            {
                return Err(StorageError::InvalidArgument(
                    "Invalid activation identity.".to_owned(),
                ));
            }
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            let mut conn = open_rw_create(&path, 10_000, false)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_schema_in_tx(&tx)?;
            let now_str = format_dotnet_utc_o(now_utc);
            for (legacy_id, (fp, reason)) in &activations {
                tx.execute(
                    "INSERT INTO bot_data_api_regional_activations
                         (api_base_url,bot_id,legacy_subscription_id,configuration_fingerprint,reason,activated_at_utc)
                     VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(api_base_url,bot_id,legacy_subscription_id) DO UPDATE SET
                         configuration_fingerprint = excluded.configuration_fingerprint,
                         reason = excluded.reason,
                         activated_at_utc = excluded.activated_at_utc;",
                    params![api, bot_id, legacy_id, fp, reason, now_str],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }
}

// =============================================================================
// Internal schema, trigger, and helper functions
// =============================================================================

fn ensure_schema_outer(conn: &mut Connection) -> StorageResult<()> {
    if is_schema_complete(conn)? {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_schema_in_tx(&tx)?;
    tx.commit()?;
    Ok(())
}

fn is_schema_complete(conn: &Connection) -> StorageResult<bool> {
    let ok: i64 = conn.query_row(
        "SELECT (SELECT count(*) FROM sqlite_master WHERE name IN (
                 'bot_data_api_bindings','bot_data_api_telegram_status','bot_data_api_status_outbox',
                 'bot_data_api_reference_notices','bot_data_api_operator_approvals',
                 'bot_data_api_regional_activations',
                 'bot_data_api_address_fallback_notices','bot_data_api_binding_cutovers',
                 'ix_bot_data_api_binding_owner','ix_bot_data_api_status_due','ix_bot_data_api_fallback_notice_due',
                 'bot_data_api_binding_generation_insert','bot_data_api_binding_cutover_delete',
                 'bot_data_api_binding_cutover_rebind')) = 14
             AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger'
                 AND name='bot_data_api_binding_cutover_rebind'
                 AND sql LIKE '%OLD.address_id IS NOT NULL AND OLD.address_id IS NOT NEW.address_id%')
             AND EXISTS(SELECT 1 FROM pragma_table_info('bot_data_api_bindings') WHERE name='mapping_generation')
             AND EXISTS(SELECT 1 FROM pragma_table_info('bot_data_api_address_fallback_notices')
                 WHERE name='first_unconfirmed_at_utc');",
        [],
        |r| r.get(0),
    )?;
    Ok(ok == 1)
}

fn ensure_schema_in_tx(tx: &Transaction<'_>) -> StorageResult<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS bot_data_api_bindings (
             bot_id INTEGER NOT NULL,
             legacy_subscription_id TEXT NOT NULL,
             telegram_user_id INTEGER NOT NULL,
             user_subscription_id INTEGER NOT NULL,
             address_id TEXT,
             source_id TEXT NOT NULL,
             settlement TEXT NOT NULL,
             street TEXT NOT NULL,
             building TEXT NOT NULL,
             last_synchronized_at_utc TEXT NOT NULL,
             mapping_generation TEXT NOT NULL DEFAULT '',
             PRIMARY KEY(bot_id, legacy_subscription_id)
         );
         CREATE INDEX IF NOT EXISTS ix_bot_data_api_binding_owner
             ON bot_data_api_bindings(bot_id, telegram_user_id);
         CREATE TABLE IF NOT EXISTS bot_data_api_telegram_status (
             bot_id INTEGER NOT NULL,
             telegram_user_id INTEGER NOT NULL,
             generation INTEGER NOT NULL,
             blocked INTEGER NOT NULL,
             occurred_at_utc TEXT NOT NULL,
             PRIMARY KEY(bot_id, telegram_user_id)
         );
         CREATE TABLE IF NOT EXISTS bot_data_api_status_outbox (
             bot_id INTEGER NOT NULL,
             telegram_user_id INTEGER NOT NULL,
             generation INTEGER NOT NULL,
             blocked INTEGER NOT NULL,
             occurred_at_utc TEXT NOT NULL,
             pending INTEGER NOT NULL,
             attempts INTEGER NOT NULL,
             next_retry_at_utc TEXT NOT NULL,
             lease_token TEXT,
             lease_until_utc TEXT,
             last_error TEXT,
             PRIMARY KEY(bot_id, telegram_user_id, generation)
         );
         CREATE INDEX IF NOT EXISTS ix_bot_data_api_status_due
             ON bot_data_api_status_outbox(bot_id, pending, next_retry_at_utc);
         CREATE TABLE IF NOT EXISTS bot_data_api_reference_notices (
             notice_key TEXT PRIMARY KEY,
             delivered_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS bot_data_api_operator_approvals (
             api_base_url TEXT NOT NULL,
             bot_id INTEGER NOT NULL,
             legacy_subscription_id TEXT NOT NULL,
             configuration_fingerprint TEXT NOT NULL,
             approved_at_utc TEXT NOT NULL,
             PRIMARY KEY(api_base_url, bot_id, legacy_subscription_id)
         );
         CREATE TABLE IF NOT EXISTS bot_data_api_regional_activations (
             api_base_url TEXT NOT NULL,
             bot_id INTEGER NOT NULL,
             legacy_subscription_id TEXT NOT NULL,
             configuration_fingerprint TEXT NOT NULL,
             reason TEXT NOT NULL,
             activated_at_utc TEXT NOT NULL,
             PRIMARY KEY(api_base_url, bot_id, legacy_subscription_id)
         );
         CREATE TABLE IF NOT EXISTS bot_data_api_address_fallback_notices (
             notice_key TEXT PRIMARY KEY,
             api_base_url TEXT NOT NULL,
             bot_id INTEGER NOT NULL,
             payload_json TEXT NOT NULL,
             is_reference INTEGER NOT NULL,
             pending INTEGER NOT NULL,
             last_delivered_at_utc TEXT,
             next_attempt_at_utc TEXT NOT NULL,
             lease_token TEXT,
             first_unconfirmed_at_utc TEXT
         );
         CREATE INDEX IF NOT EXISTS ix_bot_data_api_fallback_notice_due
             ON bot_data_api_address_fallback_notices(api_base_url, bot_id, pending, next_attempt_at_utc);",
    )?;

    ensure_binding_cutover_schema(tx)?;
    ensure_reference_notice_schema(tx)?;
    Ok(())
}

fn ensure_binding_cutover_schema(tx: &Transaction<'_>) -> StorageResult<()> {
    let has_gen: i64 = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bot_data_api_bindings') WHERE name='mapping_generation');",
        [],
        |r| r.get(0),
    )?;
    if has_gen == 0 {
        tx.execute_batch(
            "ALTER TABLE bot_data_api_bindings ADD COLUMN mapping_generation TEXT NOT NULL DEFAULT '';",
        )?;
    }
    tx.execute_batch(
        "UPDATE bot_data_api_bindings SET mapping_generation=lower(hex(randomblob(16))) WHERE mapping_generation='';
         CREATE TABLE IF NOT EXISTS bot_data_api_binding_cutovers (
             api_base_url TEXT NOT NULL,
             bot_id INTEGER NOT NULL,
             legacy_subscription_id TEXT NOT NULL,
             mapping_generation TEXT NOT NULL,
             telegram_user_id INTEGER NOT NULL,
             user_subscription_id INTEGER NOT NULL,
             address_id TEXT,
             source_id TEXT NOT NULL,
             settlement TEXT NOT NULL,
             street TEXT NOT NULL,
             building TEXT NOT NULL,
             configuration_fingerprint TEXT NOT NULL,
             ready INTEGER NOT NULL,
             reason TEXT NOT NULL,
             last_checked_at_utc TEXT NOT NULL,
             activated_at_utc TEXT,
             group_matched INTEGER,
             outage_matched INTEGER,
             today_matched INTEGER,
             tomorrow_matched INTEGER,
             PRIMARY KEY(api_base_url, bot_id, legacy_subscription_id)
         );
         CREATE TRIGGER IF NOT EXISTS bot_data_api_binding_generation_insert AFTER INSERT ON bot_data_api_bindings BEGIN
             DELETE FROM bot_data_api_binding_cutovers WHERE bot_id=NEW.bot_id AND legacy_subscription_id=NEW.legacy_subscription_id;
             UPDATE bot_data_api_bindings SET mapping_generation=lower(hex(randomblob(16)))
                 WHERE bot_id=NEW.bot_id AND legacy_subscription_id=NEW.legacy_subscription_id AND mapping_generation='';
         END;
         CREATE TRIGGER IF NOT EXISTS bot_data_api_binding_cutover_delete AFTER DELETE ON bot_data_api_bindings BEGIN
             DELETE FROM bot_data_api_binding_cutovers WHERE bot_id=OLD.bot_id AND legacy_subscription_id=OLD.legacy_subscription_id;
         END;
         DROP TRIGGER IF EXISTS bot_data_api_binding_cutover_rebind;
         CREATE TRIGGER bot_data_api_binding_cutover_rebind AFTER UPDATE OF
             telegram_user_id,user_subscription_id,address_id,source_id,settlement,street,building ON bot_data_api_bindings
             WHEN OLD.telegram_user_id IS NOT NEW.telegram_user_id OR OLD.user_subscription_id IS NOT NEW.user_subscription_id
                 OR (OLD.address_id IS NOT NULL AND OLD.address_id IS NOT NEW.address_id) OR OLD.source_id IS NOT NEW.source_id OR OLD.settlement IS NOT NEW.settlement
                 OR OLD.street IS NOT NEW.street OR OLD.building IS NOT NEW.building BEGIN
             DELETE FROM bot_data_api_binding_cutovers WHERE bot_id=OLD.bot_id AND legacy_subscription_id=OLD.legacy_subscription_id;
             UPDATE bot_data_api_bindings SET mapping_generation=lower(hex(randomblob(16)))
                 WHERE bot_id=NEW.bot_id AND legacy_subscription_id=NEW.legacy_subscription_id;
         END;",
    )?;
    Ok(())
}

fn ensure_reference_notice_schema(tx: &Transaction<'_>) -> StorageResult<()> {
    let has_col: i64 = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bot_data_api_address_fallback_notices') WHERE name='first_unconfirmed_at_utc');",
        [],
        |r| r.get(0),
    )?;
    if has_col == 0 {
        tx.execute_batch(
            "ALTER TABLE bot_data_api_address_fallback_notices ADD COLUMN first_unconfirmed_at_utc TEXT;",
        )?;
    }
    Ok(())
}

fn ensure_bootstrap_schema(tx: &Transaction<'_>) -> StorageResult<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS bot_data_api_bootstrap (
             api_base_url TEXT NOT NULL,
             bot_id INTEGER NOT NULL,
             format_version INTEGER NOT NULL,
             bootstrap_id TEXT NOT NULL,
             snapshot_hash TEXT NOT NULL,
             pending_snapshot_json TEXT NOT NULL,
             phase TEXT NOT NULL CHECK(phase IN ('pending','registered','active')),
             created_at_utc TEXT NOT NULL,
             registered_at_utc TEXT,
             activated_at_utc TEXT,
             submission_attempts INTEGER NOT NULL DEFAULT 0,
             last_submission_at_utc TEXT,
             PRIMARY KEY(api_base_url, bot_id)
         );",
    )?;
    let cols = bootstrap_columns(tx)?;
    if !cols.contains("submission_attempts") {
        tx.execute_batch(
            "ALTER TABLE bot_data_api_bootstrap ADD COLUMN submission_attempts INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    if !cols.contains("last_submission_at_utc") {
        tx.execute_batch(
            "ALTER TABLE bot_data_api_bootstrap ADD COLUMN last_submission_at_utc TEXT;",
        )?;
    }
    Ok(())
}

fn bootstrap_columns(conn: &Connection) -> StorageResult<HashSet<String>> {
    let mut stmt = conn.prepare("PRAGMA table_info(bot_data_api_bootstrap);")?;
    let mut rows = stmt.query([])?;
    let mut cols = HashSet::new();
    while let Some(row) = rows.next()? {
        cols.insert(row.get::<_, String>(1)?);
    }
    Ok(cols)
}

fn read_bootstrap(
    conn: &Connection,
    api_base_url: &str,
    bot_id: i64,
) -> StorageResult<Option<BotDataApiBootstrapCheckpoint>> {
    let cols = bootstrap_columns(conn)?;
    let attempts_expr = if cols.contains("submission_attempts") {
        "submission_attempts"
    } else {
        "0"
    };
    let sub_at_expr = if cols.contains("last_submission_at_utc") {
        "last_submission_at_utc"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT format_version,bootstrap_id,snapshot_hash,pending_snapshot_json,phase,created_at_utc,
                registered_at_utc,activated_at_utc,{attempts_expr},{sub_at_expr}
         FROM bot_data_api_bootstrap
         WHERE api_base_url = ?1 AND bot_id = ?2;"
    );
    let row = conn
        .query_row(&sql, params![api_base_url, bot_id], |r| {
            Ok((
                r.get::<_, i32>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i32>(8)?,
                r.get::<_, Option<String>>(9)?,
            ))
        })
        .optional()?;
    let Some((
        format_version,
        bootstrap_id,
        snapshot_hash,
        pending_snapshot_json,
        phase_str,
        created_raw,
        reg_raw,
        act_raw,
        submission_attempts,
        last_sub_raw,
    )) = row
    else {
        return Ok(None);
    };
    if format_version != 1 {
        return Err(StorageError::InvalidState(
            "Unsupported durable bootstrap checkpoint version.".to_owned(),
        ));
    }
    let phase = match phase_str.as_str() {
        "pending" => BotDataApiBootstrapPhase::Pending,
        "registered" => BotDataApiBootstrapPhase::Registered,
        "active" => BotDataApiBootstrapPhase::Active,
        _ => {
            return Err(StorageError::InvalidState(
                "Invalid durable bootstrap checkpoint phase.".to_owned(),
            ));
        }
    };
    Ok(Some(BotDataApiBootstrapCheckpoint {
        format_version,
        api_base_url: api_base_url.to_owned(),
        bot_id,
        bootstrap_id,
        snapshot_hash,
        pending_snapshot_json,
        phase,
        created_at_utc: parse_time(&created_raw)?,
        registered_at_utc: reg_raw.as_deref().map(parse_time).transpose()?,
        activated_at_utc: act_raw.as_deref().map(parse_time).transpose()?,
        submission_attempts,
        last_submission_at_utc: last_sub_raw.as_deref().map(parse_time).transpose()?,
    }))
}

fn put_bootstrap_binding(tx: &Transaction<'_>, binding: &BotDataApiBinding) -> StorageResult<()> {
    let existing = tx
        .query_row(
            "SELECT telegram_user_id,user_subscription_id,address_id,source_id,settlement,street,building
             FROM bot_data_api_bindings WHERE bot_id = ?1 AND legacy_subscription_id = ?2;",
            params![binding.bot_id, binding.legacy_subscription_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    if let Some((owner, sub, addr, src, settlement, street, building)) = existing {
        let addr_conflict = addr
            .as_deref()
            .zip(binding.address_id.as_deref())
            .is_some_and(|(a, b)| a != b);
        if owner != binding.telegram_user_id
            || sub != binding.user_subscription_id
            || src != binding.source_id
            || settlement != binding.settlement
            || street != binding.street
            || building != binding.building
            || addr_conflict
        {
            return Err(StorageError::InvalidState(
                "Initial registration cannot overwrite an existing publication's canonical mapping."
                    .to_owned(),
            ));
        }
    }
    tx.execute(
        "INSERT INTO bot_data_api_bindings (
             bot_id,legacy_subscription_id,telegram_user_id,user_subscription_id,
             address_id,source_id,settlement,street,building,last_synchronized_at_utc
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(bot_id,legacy_subscription_id) DO UPDATE SET
             address_id = COALESCE(excluded.address_id, bot_data_api_bindings.address_id),
             last_synchronized_at_utc = excluded.last_synchronized_at_utc;",
        params![
            binding.bot_id,
            binding.legacy_subscription_id,
            binding.telegram_user_id,
            binding.user_subscription_id,
            binding.address_id,
            binding.source_id,
            binding.settlement,
            binding.street,
            binding.building,
            format_dotnet_utc_o(binding.last_synchronized_at_utc),
        ],
    )?;
    Ok(())
}

fn upsert_binding_row(tx: &Transaction<'_>, binding: &BotDataApiBinding) -> StorageResult<()> {
    tx.execute(
        "INSERT INTO bot_data_api_bindings (
             bot_id,legacy_subscription_id,telegram_user_id,user_subscription_id,
             address_id,source_id,settlement,street,building,last_synchronized_at_utc
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(bot_id,legacy_subscription_id) DO UPDATE SET
             telegram_user_id = excluded.telegram_user_id,
             user_subscription_id = excluded.user_subscription_id,
             address_id = excluded.address_id,
             source_id = excluded.source_id,
             settlement = excluded.settlement,
             street = excluded.street,
             building = excluded.building,
             last_synchronized_at_utc = excluded.last_synchronized_at_utc;",
        params![
            binding.bot_id,
            binding.legacy_subscription_id,
            binding.telegram_user_id,
            binding.user_subscription_id,
            binding.address_id,
            binding.source_id,
            binding.settlement,
            binding.street,
            binding.building,
            format_dotnet_utc_o(binding.last_synchronized_at_utc),
        ],
    )?;
    Ok(())
}

fn read_binding_cutovers(
    conn: &Connection,
    api_base_url: &str,
    bot_id: i64,
    legacy_subscription_id: Option<&str>,
) -> StorageResult<Vec<BotDataApiBindingCutoverState>> {
    let mut stmt = conn.prepare(
        "SELECT c.legacy_subscription_id,c.telegram_user_id,c.user_subscription_id,c.address_id,c.source_id,
                c.settlement,c.street,c.building,b.last_synchronized_at_utc,c.mapping_generation,c.configuration_fingerprint,
                c.ready,c.reason,c.last_checked_at_utc,c.activated_at_utc,
                c.group_matched,c.outage_matched,c.today_matched,c.tomorrow_matched
         FROM bot_data_api_binding_cutovers c
         JOIN bot_data_api_bindings b ON
             b.bot_id = c.bot_id AND b.legacy_subscription_id = c.legacy_subscription_id
             AND b.mapping_generation = c.mapping_generation
             AND b.telegram_user_id = c.telegram_user_id AND b.user_subscription_id = c.user_subscription_id
             AND b.address_id IS c.address_id AND b.source_id = c.source_id AND b.settlement = c.settlement
             AND b.street = c.street AND b.building = c.building
         WHERE c.api_base_url = ?1 AND c.bot_id = ?2
           AND (?3 IS NULL OR c.legacy_subscription_id = ?3)
         ORDER BY c.legacy_subscription_id COLLATE BINARY;",
    )?;
    let mut rows = stmt.query(params![api_base_url, bot_id, legacy_subscription_id])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let sync_raw: String = row.get(8)?;
        let checked_raw: String = row.get(13)?;
        let activated_raw: Option<String> = row.get(14)?;
        result.push(BotDataApiBindingCutoverState {
            api_base_url: api_base_url.to_owned(),
            binding: BotDataApiBinding {
                bot_id,
                legacy_subscription_id: row.get(0)?,
                telegram_user_id: row.get(1)?,
                user_subscription_id: row.get(2)?,
                address_id: row.get(3)?,
                source_id: row.get(4)?,
                settlement: row.get(5)?,
                street: row.get(6)?,
                building: row.get(7)?,
                last_synchronized_at_utc: parse_time(&sync_raw)?,
                mapping_generation: row.get(9)?,
            },
            configuration_fingerprint: row.get(10)?,
            ready: row.get::<_, i64>(11)? != 0,
            reason: row.get(12)?,
            last_checked_at_utc: parse_time(&checked_raw)?,
            activated_at_utc: activated_raw.as_deref().map(parse_time).transpose()?,
            parity: BotDataApiBindingParity {
                group_matched: row.get::<_, Option<i64>>(15)?.map(|v| v != 0),
                outage_matched: row.get::<_, Option<i64>>(16)?.map(|v| v != 0),
                today_matched: row.get::<_, Option<i64>>(17)?.map(|v| v != 0),
                tomorrow_matched: row.get::<_, Option<i64>>(18)?.map(|v| v != 0),
            },
        });
    }
    Ok(result)
}

fn read_change_cursor(
    conn: &Connection,
    scope: &str,
) -> StorageResult<Option<DataApiChangeCursor>> {
    conn.query_row(
        "SELECT epoch,regional,address FROM bot_change_cursor WHERE scope = ?1;",
        params![scope],
        |r| {
            Ok(DataApiChangeCursor {
                epoch: r.get(0)?,
                regional: r.get(1)?,
                address: r.get(2)?,
            })
        },
    )
    .optional()
    .map_err(StorageError::from)
}

fn save_change_hints(
    tx: &Transaction<'_>,
    scope: &str,
    kind: &str,
    hints: &[DataApiChangeHint],
) -> StorageResult<()> {
    for hint in hints {
        tx.execute(
            "INSERT OR IGNORE INTO bot_change_inbox(scope,kind,target,version,enqueued_at)
             VALUES(?1,?2,?3,?4,unixepoch()*1000);",
            params![scope, kind, hint.target, hint.version],
        )?;
        if kind == "region" {
            tx.execute(
                "DELETE FROM bot_change_inbox
                 WHERE scope = ?1 AND kind = ?2 AND target = ?3 AND version < ?4;",
                params![scope, kind, hint.target, hint.version],
            )?;
        }
    }
    Ok(())
}

fn validate_binding(binding: &BotDataApiBinding) -> StorageResult<()> {
    validate_telegram_id(binding.bot_id)?;
    validate_telegram_id(binding.telegram_user_id)?;
    if binding.legacy_subscription_id.is_empty()
        || binding.user_subscription_id <= 0
        || binding.source_id.is_empty()
        || binding.building.trim().is_empty()
        || (binding.settlement.is_empty() && binding.street.trim().is_empty())
    {
        return Err(StorageError::InvalidArgument(
            "A binding requires canonical IDs and exact provider address keys.".to_owned(),
        ));
    }
    Ok(())
}

fn validate_transition(transition: &BotDataApiTelegramTransition) -> StorageResult<()> {
    validate_telegram_id(transition.bot_id)?;
    validate_telegram_id(transition.telegram_user_id)?;
    Ok(())
}

fn validate_cutover_binding(
    binding: &BotDataApiBinding,
    configuration_fingerprint: &str,
) -> StorageResult<()> {
    validate_binding(binding)?;
    if !is_guid_n(&binding.mapping_generation)
        || !is_safe_configuration_fingerprint(configuration_fingerprint)
    {
        return Err(StorageError::InvalidArgument(
            "Cutover requires the current durable mapping incarnation and a SHA-256 configuration fingerprint."
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_bootstrap_fence(
    current: &BotDataApiBootstrapCheckpoint,
    expected: &BotDataApiBootstrapCheckpoint,
) -> StorageResult<()> {
    if expected.format_version != current.format_version
        || expected.bootstrap_id != current.bootstrap_id
        || expected.snapshot_hash != current.snapshot_hash
        || expected.pending_snapshot_json != current.pending_snapshot_json
    {
        return Err(StorageError::InvalidState(
            "Bootstrap acknowledgement does not match the immutable pending snapshot.".to_owned(),
        ));
    }
    Ok(())
}

fn is_safe_classification(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_safe_configuration_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_guid_n(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn nullable_flag(flag: Option<bool>) -> Option<i64> {
    flag.map(|b| if b { 1 } else { 0 })
}

fn parse_time(raw: &str) -> StorageResult<DateTime<Utc>> {
    parse_dotnet_datetime_utc(raw)
        .ok_or_else(|| StorageError::InvalidData(format!("Invalid UTC timestamp: {raw}")))
}
