use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::dotnet_compat::{audit_timestamp_ticks, datetime_to_dotnet_utc_ticks};
use crate::error::{StorageError, StorageResult};
use crate::resolved_schedules::ResolvedAddressScheduleSqliteStore;
use crate::sqlite::{
    normalize_db_path, open_rw_existing, quote_sqlite_identifier, register_audit_utc_ticks_udf,
    run_blocking, MutProgressHandlerGuard,
};

/// Result of one bounded rolling-retention pruning batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedScheduleRetentionBatch {
    pub scanned: usize,
    pub deleted: usize,
    pub payloads_deleted: usize,
    pub next_entry_id: i64,
    pub next_payload_hash: Option<String>,
    pub reached_end: bool,
    pub deferred: bool,
    pub budget_exceeded: bool,
}

/// Parameters for `ResolvedAddressScheduleSqliteStore::prune_history_batch`.
#[derive(Debug, Clone)]
pub struct RetentionBatchOptions {
    pub cutoff_utc: DateTime<Utc>,
    pub after_entry_id: i64,
    pub after_payload_hash: Option<String>,
    pub batch_size: usize,
    pub maximum_duration: Duration,
}

impl RetentionBatchOptions {
    pub fn with_cutoff(cutoff_utc: DateTime<Utc>) -> Self {
        Self {
            cutoff_utc,
            after_entry_id: 0,
            after_payload_hash: None,
            batch_size: 500,
            maximum_duration: Duration::from_secs(2),
        }
    }
}

struct RetentionCandidate {
    id: i64,
    captured: Option<String>,
    subscription: String,
    region: String,
    city: String,
    street: String,
    house: String,
}

enum RetentionOutcome {
    Done(ResolvedScheduleRetentionBatch),
    BudgetExceeded,
}

impl ResolvedAddressScheduleSqliteStore {
    /// Time-bounded 7-day rolling retention pass preserving the newest row per subscription
    /// and the latest pre-cutoff baseline per `(subscription, region, city, street, house)` stream.
    pub async fn prune_history_batch(
        &self,
        database_path: &Path,
        options: RetentionBatchOptions,
        cancel: CancellationToken,
    ) -> StorageResult<ResolvedScheduleRetentionBatch> {
        if !(1..=2000).contains(&options.batch_size) || options.after_entry_id < 0 {
            return Err(StorageError::InvalidArgument(
                "batch_size must be in 1..=2000 and after_entry_id >= 0.".to_owned(),
            ));
        }
        if options.maximum_duration.is_zero() || options.maximum_duration > Duration::from_secs(10)
        {
            return Err(StorageError::InvalidArgument(
                "maximum_duration must be > 0 and <= 10s.".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }

        let path = normalize_db_path(database_path)?;
        let cutoff_ticks = datetime_to_dotnet_utc_ticks(options.cutoff_utc).ok_or_else(|| {
            StorageError::InvalidArgument("cutoff_utc out of .NET ticks range.".to_owned())
        })?;

        run_blocking(move || {
            if cancel.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            if !path.exists() {
                return Ok(ResolvedScheduleRetentionBatch {
                    scanned: 0,
                    deleted: 0,
                    payloads_deleted: 0,
                    next_entry_id: 0,
                    next_payload_hash: None,
                    reached_end: true,
                    deferred: false,
                    budget_exceeded: false,
                });
            }

            let deadline = Instant::now() + options.maximum_duration;
            let mut conn = open_rw_existing(&path, 50, true)?;
            register_audit_utc_ticks_udf(&conn)?;

            let mut guard = MutProgressHandlerGuard::with_cancellation_and_deadline(
                &mut conn,
                1_000,
                cancel.clone(),
                deadline,
            );

            match run_retention_batch(guard.conn_mut(), &options, cutoff_ticks, deadline, &cancel) {
                Ok(RetentionOutcome::Done(batch)) => Ok(batch),
                Ok(RetentionOutcome::BudgetExceeded) => {
                    if cancel.is_cancelled() {
                        return Err(StorageError::Cancelled);
                    }
                    Ok(ResolvedScheduleRetentionBatch {
                        scanned: 0,
                        deleted: 0,
                        payloads_deleted: 0,
                        next_entry_id: options.after_entry_id,
                        next_payload_hash: options.after_payload_hash,
                        reached_end: false,
                        deferred: true,
                        budget_exceeded: true,
                    })
                }
                Err(err) if err.is_sqlite_busy_or_locked() || err.is_sqlite_interrupt() => {
                    if cancel.is_cancelled() {
                        return Err(StorageError::Cancelled);
                    }
                    Ok(ResolvedScheduleRetentionBatch {
                        scanned: 0,
                        deleted: 0,
                        payloads_deleted: 0,
                        next_entry_id: options.after_entry_id,
                        next_payload_hash: options.after_payload_hash,
                        reached_end: false,
                        deferred: true,
                        budget_exceeded: err.is_sqlite_interrupt(),
                    })
                }
                Err(err) => Err(err),
            }
        })
        .await
    }
}

fn run_retention_batch(
    conn: &mut Connection,
    options: &RetentionBatchOptions,
    cutoff_ticks: i64,
    deadline: Instant,
    cancel: &CancellationToken,
) -> StorageResult<RetentionOutcome> {
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         PRAGMA busy_timeout=50;
         PRAGMA temp_store=FILE;",
    )?;

    let mut schema_tables = HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT name FROM sqlite_schema WHERE type='table';")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            schema_tables.insert(row.get::<_, String>(0)?);
        }
    }

    for forbidden in ["subscriptions", "user_preferences", "bot_state_meta"] {
        if schema_tables.contains(forbidden) {
            return Err(StorageError::InvalidState(
                "Audit retention refuses a bot state database.".to_owned(),
            ));
        }
    }

    if !schema_tables.contains("resolved_address_schedules") {
        return Ok(RetentionOutcome::Done(ResolvedScheduleRetentionBatch {
            scanned: 0,
            deleted: 0,
            payloads_deleted: 0,
            next_entry_id: 0,
            next_payload_hash: None,
            reached_end: true,
            deferred: false,
            budget_exceeded: false,
        }));
    }

    // Refuse any unknown foreign-key dependency pointing to history or shared payloads.
    for table in &schema_tables {
        let pragma = format!(
            "PRAGMA foreign_key_list({});",
            quote_sqlite_identifier(table)
        );
        let mut stmt = conn.prepare(&pragma)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let target: String = row.get(2)?;
            let from_col: String = row.get(3)?;
            let to_col: String = row.get(4)?;
            let bad_schedules_fk = target.eq_ignore_ascii_case("resolved_address_schedules");
            let bad_payloads_fk = target.eq_ignore_ascii_case("resolved_address_schedule_payloads")
                && (table != "resolved_address_schedules"
                    || !matches!(
                        from_col.as_str(),
                        "schedule_payload_hash" | "address_lookup_payload_hash"
                    )
                    || to_col != "payload_hash");
            if bad_schedules_fk || bad_payloads_fk {
                return Err(StorageError::InvalidState(
                    "Audit retention refuses an unknown history foreign-key dependency.".to_owned(),
                ));
            }
        }
    }

    let mut columns = HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(resolved_address_schedules);")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            columns.insert(row.get::<_, String>(1)?);
        }
    }
    let house_expr = if columns.contains("resolved_house_key") {
        "COALESCE(resolved_house_key,house)"
    } else {
        "house"
    };

    let trigger_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_schema
         WHERE type='trigger'
           AND tbl_name IN ('resolved_address_schedules','resolved_address_schedule_payloads');",
        [],
        |r| r.get(0),
    )?;
    if trigger_count != 0 {
        return Err(StorageError::InvalidState(
            "Audit retention refuses unexpected delete triggers.".to_owned(),
        ));
    }

    // Deferred transaction so live writers win immediately.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let batch_limit = i64::try_from(options.batch_size).unwrap_or(500);

    let mut candidates = Vec::new();
    {
        let sql = format!(
            "SELECT entry_id,captured_at_utc,subscription_key,region_id,city,street,{house_expr}
             FROM resolved_address_schedules
             WHERE entry_id > ?1
             ORDER BY entry_id
             LIMIT ?2;"
        );
        let mut stmt = tx.prepare(&sql)?;
        let mut rows = stmt.query(params![options.after_entry_id, batch_limit])?;
        while let Some(row) = rows.next()? {
            candidates.push(RetentionCandidate {
                id: row.get(0)?,
                captured: row.get(1)?,
                subscription: row.get(2)?,
                region: row.get(3)?,
                city: row.get(4)?,
                street: row.get(5)?,
                house: row.get(6)?,
            });
        }
    }

    let mut latest_by_sub: HashMap<String, i64> = HashMap::new();
    let mut baselines: HashMap<(String, String, String, String, String), i64> = HashMap::new();
    let mut deleted: usize = 0;

    let baseline_sql = format!(
        "SELECT entry_id FROM resolved_address_schedules
         WHERE subscription_key = ?1 COLLATE BINARY
           AND region_id = ?2 COLLATE BINARY
           AND city = ?3 COLLATE BINARY
           AND street = ?4 COLLATE BINARY
           AND {house_expr} = ?5 COLLATE BINARY
           AND audit_utc_ticks(captured_at_utc) < ?6
         ORDER BY audit_utc_ticks(captured_at_utc) DESC, entry_id DESC
         LIMIT 1;"
    );

    for candidate in &candidates {
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Ok(RetentionOutcome::BudgetExceeded);
        }
        let Some(captured_ticks) = candidate
            .captured
            .as_deref()
            .and_then(audit_timestamp_ticks)
        else {
            continue;
        };
        if captured_ticks >= cutoff_ticks {
            continue;
        }

        let latest_id = match latest_by_sub.get(&candidate.subscription) {
            Some(&id) => id,
            None => {
                let id: i64 = tx.query_row(
                    "SELECT MAX(entry_id) FROM resolved_address_schedules
                     WHERE subscription_key = ?1 COLLATE BINARY;",
                    params![candidate.subscription],
                    |r| r.get(0),
                )?;
                latest_by_sub.insert(candidate.subscription.clone(), id);
                id
            }
        };
        if candidate.id == latest_id {
            continue;
        }

        let stream_key = (
            candidate.subscription.clone(),
            candidate.region.clone(),
            candidate.city.clone(),
            candidate.street.clone(),
            candidate.house.clone(),
        );
        let baseline_id = match baselines.get(&stream_key) {
            Some(&id) => id,
            None => {
                let id: i64 = tx.query_row(
                    &baseline_sql,
                    params![
                        candidate.subscription,
                        candidate.region,
                        candidate.city,
                        candidate.street,
                        candidate.house,
                        cutoff_ticks
                    ],
                    |r| r.get(0),
                )?;
                baselines.insert(stream_key, id);
                id
            }
        };
        if candidate.id == baseline_id {
            continue;
        }

        let removed = tx.execute(
            "DELETE FROM resolved_address_schedules WHERE entry_id = ?1;",
            params![candidate.id],
        )?;
        deleted = deleted.saturating_add(removed);
    }

    let mut payloads_deleted: usize = 0;
    let mut next_payload_hash = options.after_payload_hash.clone();

    if schema_tables.contains("resolved_address_schedule_payloads")
        && columns.contains("schedule_payload_hash")
        && columns.contains("address_lookup_payload_hash")
        && has_retention_payload_indexes(&tx)?
    {
        let mut payloads = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT payload_hash FROM resolved_address_schedule_payloads
                 WHERE payload_hash > ?1
                 ORDER BY payload_hash
                 LIMIT ?2;",
            )?;
            let after = options.after_payload_hash.as_deref().unwrap_or("");
            let mut rows = stmt.query(params![after, batch_limit])?;
            while let Some(row) = rows.next()? {
                payloads.push(row.get::<_, String>(0)?);
            }
        }
        for hash in &payloads {
            if cancel.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Ok(RetentionOutcome::BudgetExceeded);
            }
            let removed = tx.execute(
                "DELETE FROM resolved_address_schedule_payloads
                 WHERE payload_hash = ?1
                   AND NOT EXISTS(SELECT 1 FROM resolved_address_schedules WHERE schedule_payload_hash IS NOT NULL AND schedule_payload_hash = ?1)
                   AND NOT EXISTS(SELECT 1 FROM resolved_address_schedules WHERE address_lookup_payload_hash IS NOT NULL AND address_lookup_payload_hash = ?1);",
                params![hash],
            )?;
            payloads_deleted = payloads_deleted.saturating_add(removed);
        }
        next_payload_hash = if payloads.len() < options.batch_size {
            None
        } else {
            payloads.last().cloned()
        };
    }

    if Instant::now() >= deadline {
        return Ok(RetentionOutcome::BudgetExceeded);
    }

    tx.commit()?;
    let entries_done = candidates.len() < options.batch_size;
    let next_entry_id = if entries_done {
        0
    } else {
        candidates.last().map_or(0, |c| c.id)
    };
    let reached_end = entries_done && next_payload_hash.is_none();

    Ok(RetentionOutcome::Done(ResolvedScheduleRetentionBatch {
        scanned: candidates.len(),
        deleted,
        payloads_deleted,
        next_entry_id,
        next_payload_hash,
        reached_end,
        deferred: false,
        budget_exceeded: false,
    }))
}

fn has_retention_payload_indexes(tx: &Transaction<'_>) -> StorageResult<bool> {
    for (index_name, expected_col) in [
        (
            ResolvedAddressScheduleSqliteStore::SCHEDULE_PAYLOAD_RETENTION_INDEX,
            "schedule_payload_hash",
        ),
        (
            ResolvedAddressScheduleSqliteStore::LOOKUP_PAYLOAD_RETENTION_INDEX,
            "address_lookup_payload_hash",
        ),
    ] {
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sqlite_schema
             WHERE type='index' AND tbl_name='resolved_address_schedules' AND name=?1;",
            params![index_name],
            |r| r.get(0),
        )?;
        if count != 1 {
            return Ok(false);
        }
        let pragma = format!(
            "PRAGMA index_info({});",
            quote_sqlite_identifier(index_name)
        );
        let mut stmt = tx.prepare(&pragma)?;
        let mut rows = stmt.query([])?;
        let Some(first) = rows.next()? else {
            return Ok(false);
        };
        let col_name: Option<String> = first.get(2)?;
        if col_name.as_deref() != Some(expected_col) {
            return Ok(false);
        }
        if rows.next()?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}
