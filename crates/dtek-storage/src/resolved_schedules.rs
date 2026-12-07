use chrono::{DateTime, FixedOffset, Utc};
use dtek_core::models::{
    ResolvedAddressScheduleAddressStat, ResolvedAddressScheduleEntry,
    ResolvedAddressScheduleSubscriptionStat,
};
use parking_lot::Mutex;
use rusqlite::{params, types::ValueRef, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::dotnet_compat::{
    datetime_to_dotnet_utc_ticks, format_dotnet_fixed_o, format_dotnet_offset_o,
    parse_dotnet_datetime_or, sha256_hex_lower,
};
use crate::dta1::ResolvedAuditPayload;
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{
    configure_standard_connection, configure_wal_mode, ensure_column_exists, normalize_db_path,
    open_read_only, open_rw_create, register_audit_utc_ticks_udf, run_blocking,
    ProgressHandlerGuard,
};

const COMPACT_PAYLOAD_THRESHOLD_BYTES: usize = 256;

/// Persistent audit history store for `telegram-channel-outage-bot-resolved-schedules.db`.
#[derive(Debug, Clone)]
pub struct ResolvedAddressScheduleSqliteStore {
    compact_payloads_enabled: bool,
    compress_payloads_enabled: bool,
    initialized_databases: Arc<Mutex<HashSet<PathBuf>>>,
}

impl Default for ResolvedAddressScheduleSqliteStore {
    fn default() -> Self {
        Self::new(false, false)
    }
}

impl ResolvedAddressScheduleSqliteStore {
    pub const HISTORY_RETENTION_DAYS: i64 = 7;
    pub const SCHEDULE_PAYLOAD_RETENTION_INDEX: &'static str =
        "ix_resolved_audit_schedule_payload_hash";
    pub const LOOKUP_PAYLOAD_RETENTION_INDEX: &'static str =
        "ix_resolved_audit_lookup_payload_hash";

    pub fn new(compact_payloads_enabled: bool, compress_payloads_enabled: bool) -> Self {
        Self {
            compact_payloads_enabled,
            compress_payloads_enabled,
            initialized_databases: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub async fn append(
        &self,
        database_path: &Path,
        entry: ResolvedAddressScheduleEntry,
    ) -> StorageResult<()> {
        let captured_str = format_dotnet_offset_o(entry.captured_at_utc);
        self.append_with_formatted_timestamp(database_path, entry, captured_str)
            .await
    }

    /// Appends an entry while preserving a specific `FixedOffset` timestamp representation (matching C# `DateTimeOffset`).
    pub async fn append_with_offset(
        &self,
        database_path: &Path,
        entry: ResolvedAddressScheduleEntry,
        captured_at: DateTime<FixedOffset>,
    ) -> StorageResult<()> {
        let captured_str = format_dotnet_fixed_o(captured_at);
        self.append_with_formatted_timestamp(database_path, entry, captured_str)
            .await
    }

    async fn append_with_formatted_timestamp(
        &self,
        database_path: &Path,
        entry: ResolvedAddressScheduleEntry,
        captured_at_str: String,
    ) -> StorageResult<()> {
        let path = normalize_db_path(database_path)?;
        let compact = self.compact_payloads_enabled;
        let compress = self.compress_payloads_enabled;
        let init_set = Arc::clone(&self.initialized_databases);
        run_blocking(move || {
            ensure_database_ready_sync(&path, &init_set)?;
            let mut conn = open_rw_create(&path, 30_000, true)?;
            configure_standard_connection(&conn)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let (sched_inline, sched_hash) =
                store_payload(&tx, Some(entry.schedule_json.as_str()), compact, compress)?;
            let (lookup_inline, lookup_hash) =
                store_payload(&tx, entry.address_lookup_json.as_deref(), compact, compress)?;

            let schedule_json_col = if sched_hash.is_some() {
                ""
            } else {
                sched_inline.unwrap_or("")
            };

            tx.execute(
                "INSERT INTO resolved_address_schedules (
                    captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                    schedule_json, resolved_house_key, address_lookup_json, outage_info,
                    outage_sub_type, outage_start_date, outage_end_date, outage_update_timestamp,
                    schedule_payload_hash, address_lookup_payload_hash
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17);",
                params![
                    captured_at_str,
                    entry.region_id,
                    entry.subscription_key,
                    entry.city,
                    entry.street,
                    entry.house,
                    entry.group_key,
                    schedule_json_col,
                    entry.resolved_house_key,
                    lookup_inline,
                    entry.outage_info,
                    entry.outage_sub_type,
                    entry.outage_start_date,
                    entry.outage_end_date,
                    entry.outage_update_timestamp,
                    sched_hash,
                    lookup_hash,
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn load_recent(
        &self,
        database_path: &Path,
        limit: i64,
        subscription_key: Option<&str>,
    ) -> StorageResult<Vec<ResolvedAddressScheduleEntry>> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let path = normalize_db_path(database_path)?;
        let sub_filter = subscription_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let init_set = Arc::clone(&self.initialized_databases);
        run_blocking(move || {
            ensure_database_ready_sync(&path, &init_set)?;
            let conn = open_rw_create(&path, 30_000, true)?;
            configure_standard_connection(&conn)?;

            let mut result = Vec::with_capacity(usize::try_from(limit.min(256)).unwrap_or(0));
            if let Some(sub) = sub_filter {
                let mut stmt = conn.prepare(
                    "SELECT
                         entry_id, captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                         COALESCE(schedule_payload.payload_json, schedule_json),
                         resolved_house_key,
                         COALESCE(lookup_payload.payload_json, address_lookup_json),
                         outage_info, outage_sub_type, outage_start_date, outage_end_date, outage_update_timestamp
                     FROM resolved_address_schedules
                     LEFT JOIN resolved_address_schedule_payloads AS schedule_payload
                         ON schedule_payload.payload_hash = schedule_payload_hash
                     LEFT JOIN resolved_address_schedule_payloads AS lookup_payload
                         ON lookup_payload.payload_hash = address_lookup_payload_hash
                     WHERE subscription_key = ?1
                     ORDER BY entry_id DESC
                     LIMIT ?2;",
                )?;
                let mut rows = stmt.query(params![sub, limit])?;
                while let Some(row) = rows.next()? {
                    result.push(read_entry_row(row)?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT
                         entry_id, captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                         COALESCE(schedule_payload.payload_json, schedule_json),
                         resolved_house_key,
                         COALESCE(lookup_payload.payload_json, address_lookup_json),
                         outage_info, outage_sub_type, outage_start_date, outage_end_date, outage_update_timestamp
                     FROM resolved_address_schedules
                     LEFT JOIN resolved_address_schedule_payloads AS schedule_payload
                         ON schedule_payload.payload_hash = schedule_payload_hash
                     LEFT JOIN resolved_address_schedule_payloads AS lookup_payload
                         ON lookup_payload.payload_hash = address_lookup_payload_hash
                     ORDER BY entry_id DESC
                     LIMIT ?1;",
                )?;
                let mut rows = stmt.query(params![limit])?;
                while let Some(row) = rows.next()? {
                    result.push(read_entry_row(row)?);
                }
            }
            Ok(result)
        })
        .await
    }

    pub async fn load_subscription_stats(
        &self,
        database_path: &Path,
    ) -> StorageResult<Vec<ResolvedAddressScheduleSubscriptionStat>> {
        let path = normalize_db_path(database_path)?;
        let init_set = Arc::clone(&self.initialized_databases);
        run_blocking(move || {
            ensure_database_ready_sync(&path, &init_set)?;
            let conn = open_rw_create(&path, 30_000, true)?;
            configure_standard_connection(&conn)?;

            let mut stmt = conn.prepare(
                "SELECT
                     subscription_key,
                     COUNT(*) AS entry_count,
                     MIN(captured_at_utc) AS first_captured_at_utc,
                     MAX(captured_at_utc) AS last_captured_at_utc
                 FROM resolved_address_schedules
                 GROUP BY subscription_key
                 ORDER BY last_captured_at_utc DESC, subscription_key ASC;",
            )?;
            let mut rows = stmt.query([])?;
            let mut result = Vec::new();
            while let Some(row) = rows.next()? {
                let entry_count: i32 = row.get::<_, Option<i32>>(1)?.unwrap_or(0);
                if entry_count <= 0 {
                    continue;
                }
                let subscription_key: Option<String> = row.get(0)?;
                let first_raw: Option<String> = row.get(2)?;
                let last_raw: Option<String> = row.get(3)?;
                result.push(ResolvedAddressScheduleSubscriptionStat {
                    subscription_key: subscription_key.unwrap_or_default(),
                    entry_count,
                    first_captured_at_utc: parse_dotnet_datetime_or(
                        first_raw.as_deref(),
                        DateTime::<Utc>::UNIX_EPOCH,
                    ),
                    last_captured_at_utc: parse_dotnet_datetime_or(
                        last_raw.as_deref(),
                        DateTime::<Utc>::UNIX_EPOCH,
                    ),
                });
            }
            Ok(result)
        })
        .await
    }

    /// Lists exact stored address variants for replay menus without materializing schedule payloads.
    /// Read-only, disk-backed sorter (`temp_store=FILE`), interruptible via `sqlite3_progress_handler`.
    pub async fn load_replay_address_catalog(
        &self,
        database_path: &Path,
        cancel: CancellationToken,
    ) -> StorageResult<Vec<ResolvedAddressScheduleAddressStat>> {
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let path = normalize_db_path(database_path)?;
        run_blocking(move || {
            if cancel.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            if !path.exists() {
                return Ok(Vec::new());
            }
            let conn = open_read_only(&path, 5_000)?;
            let _guard = ProgressHandlerGuard::with_cancellation(&conn, 10_000, cancel.clone());
            conn.execute_batch(
                "PRAGMA foreign_keys=ON;
                 PRAGMA busy_timeout=5000;
                 PRAGMA temp_store=FILE;",
            )
            .map_err(|e| map_cancel(e, &cancel))?;

            let mut has_history_table = false;
            let mut has_resolved_house_key = false;
            {
                let mut stmt = conn
                    .prepare("PRAGMA table_info(resolved_address_schedules);")
                    .map_err(|e| map_cancel(e, &cancel))?;
                let mut rows = stmt.query([]).map_err(|e| map_cancel(e, &cancel))?;
                while let Some(row) = rows.next().map_err(|e| map_cancel(e, &cancel))? {
                    if cancel.is_cancelled() {
                        return Err(StorageError::Cancelled);
                    }
                    has_history_table = true;
                    let col_name: Option<String> = row.get(1)?;
                    if col_name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case("resolved_house_key"))
                    {
                        has_resolved_house_key = true;
                    }
                }
            }
            if !has_history_table {
                return Ok(Vec::new());
            }

            let resolved_house_col = if has_resolved_house_key {
                "resolved_house_key"
            } else {
                "NULL"
            };
            let sql = format!(
                "WITH address_history AS (
                     SELECT
                         subscription_key, region_id, city, street, house,
                         {resolved_house_col} AS resolved_house_key,
                         COUNT(*) AS entry_count,
                         MIN(entry_id) AS first_entry_id,
                         MAX(entry_id) AS last_entry_id
                     FROM resolved_address_schedules
                     GROUP BY subscription_key, region_id, city, street, house, {resolved_house_col}
                 )
                 SELECT
                     history.subscription_key, history.region_id, history.city, history.street,
                     history.house, history.resolved_house_key, history.entry_count,
                     history.first_entry_id, history.last_entry_id,
                     first_entry.captured_at_utc, last_entry.captured_at_utc
                 FROM address_history AS history
                 JOIN resolved_address_schedules AS first_entry ON first_entry.entry_id = history.first_entry_id
                 JOIN resolved_address_schedules AS last_entry ON last_entry.entry_id = history.last_entry_id
                 ORDER BY history.last_entry_id DESC;"
            );

            let mut stmt = conn.prepare(&sql).map_err(|e| map_cancel(e, &cancel))?;
            let mut rows = stmt.query([]).map_err(|e| map_cancel(e, &cancel))?;
            let mut result = Vec::new();
            while let Some(row) = rows.next().map_err(|e| map_cancel(e, &cancel))? {
                if cancel.is_cancelled() {
                    return Err(StorageError::Cancelled);
                }
                let first_raw: Option<String> = row.get(9)?;
                let last_raw: Option<String> = row.get(10)?;
                result.push(ResolvedAddressScheduleAddressStat {
                    subscription_key: row.get(0)?,
                    region_id: row.get(1)?,
                    city: row.get(2)?,
                    street: row.get(3)?,
                    house: row.get(4)?,
                    resolved_house_key: row.get(5)?,
                    entry_count: row.get(6)?,
                    first_entry_id: row.get(7)?,
                    last_entry_id: row.get(8)?,
                    first_captured_at_utc: parse_dotnet_datetime_or(
                        first_raw.as_deref(),
                        DateTime::<Utc>::UNIX_EPOCH,
                    ),
                    last_captured_at_utc: parse_dotnet_datetime_or(
                        last_raw.as_deref(),
                        DateTime::<Utc>::UNIX_EPOCH,
                    ),
                });
            }
            Ok(result)
        })
        .await
    }

    pub async fn load_by_subscription(
        &self,
        database_path: &Path,
        subscription_key: &str,
        captured_from_utc: Option<DateTime<Utc>>,
    ) -> StorageResult<Vec<ResolvedAddressScheduleEntry>> {
        let trimmed = subscription_key.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let path = normalize_db_path(database_path)?;
        let sub = trimmed.to_owned();
        let from_ticks = match captured_from_utc {
            Some(dt) => Some(datetime_to_dotnet_utc_ticks(dt).ok_or_else(|| {
                StorageError::InvalidArgument(
                    "captured_from_utc out of .NET ticks range.".to_owned(),
                )
            })?),
            None => None,
        };
        let init_set = Arc::clone(&self.initialized_databases);
        run_blocking(move || {
            ensure_database_ready_sync(&path, &init_set)?;
            let conn = open_rw_create(&path, 30_000, true)?;
            configure_standard_connection(&conn)?;

            let mut result = Vec::new();
            if let Some(ticks) = from_ticks {
                register_audit_utc_ticks_udf(&conn)?;
                let mut stmt = conn.prepare(
                    "SELECT
                         entry_id, captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                         COALESCE(schedule_payload.payload_json, schedule_json),
                         resolved_house_key,
                         COALESCE(lookup_payload.payload_json, address_lookup_json),
                         outage_info, outage_sub_type, outage_start_date, outage_end_date, outage_update_timestamp
                     FROM resolved_address_schedules
                     LEFT JOIN resolved_address_schedule_payloads AS schedule_payload
                         ON schedule_payload.payload_hash = schedule_payload_hash
                     LEFT JOIN resolved_address_schedule_payloads AS lookup_payload
                         ON lookup_payload.payload_hash = address_lookup_payload_hash
                     WHERE subscription_key = ?1 AND audit_utc_ticks(captured_at_utc) >= ?2
                     ORDER BY entry_id ASC;",
                )?;
                let mut rows = stmt.query(params![sub, ticks])?;
                while let Some(row) = rows.next()? {
                    result.push(read_entry_row(row)?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT
                         entry_id, captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                         COALESCE(schedule_payload.payload_json, schedule_json),
                         resolved_house_key,
                         COALESCE(lookup_payload.payload_json, address_lookup_json),
                         outage_info, outage_sub_type, outage_start_date, outage_end_date, outage_update_timestamp
                     FROM resolved_address_schedules
                     LEFT JOIN resolved_address_schedule_payloads AS schedule_payload
                         ON schedule_payload.payload_hash = schedule_payload_hash
                     LEFT JOIN resolved_address_schedule_payloads AS lookup_payload
                         ON lookup_payload.payload_hash = address_lookup_payload_hash
                     WHERE subscription_key = ?1
                     ORDER BY entry_id ASC;",
                )?;
                let mut rows = stmt.query(params![sub])?;
                while let Some(row) = rows.next()? {
                    result.push(read_entry_row(row)?);
                }
            }
            Ok(result)
        })
        .await
    }
}

fn store_payload<'a>(
    tx: &Transaction<'_>,
    json: Option<&'a str>,
    compact: bool,
    compress: bool,
) -> StorageResult<(Option<&'a str>, Option<String>)> {
    let Some(text) = json else {
        return Ok((None, None));
    };
    if !compact || text.len() < COMPACT_PAYLOAD_THRESHOLD_BYTES {
        return Ok((Some(text), None));
    }

    let bytes = text.as_bytes();
    let hash = sha256_hex_lower(bytes);

    let existing: Option<rusqlite::types::Value> = tx
        .query_row(
            "SELECT payload_json FROM resolved_address_schedule_payloads WHERE payload_hash = ?1;",
            params![hash],
            |r| r.get(0),
        )
        .optional()?;

    if let Some(val) = existing {
        let decoded = ResolvedAuditPayload::decode_value_ref(ValueRef::from(&val))?;
        if decoded != text {
            return Err(StorageError::InvalidData(
                "Resolved schedule payload hash does not identify the exact JSON.".to_owned(),
            ));
        }
        return Ok((None, Some(hash)));
    }

    let stored_val = if compress {
        ResolvedAuditPayload::compress(text)?.to_sql_value()
    } else {
        rusqlite::types::Value::Text(text.to_owned())
    };
    let utf8_len = i64::try_from(bytes.len()).map_err(|_| {
        StorageError::InvalidData("Resolved schedule payload exceeds i64 bytes.".to_owned())
    })?;
    tx.execute(
        "INSERT INTO resolved_address_schedule_payloads(payload_hash,payload_json,utf8_bytes)
         VALUES (?1,?2,?3);",
        params![hash, stored_val, utf8_len],
    )?;
    Ok((None, Some(hash)))
}

fn read_entry_row(row: &rusqlite::Row<'_>) -> StorageResult<ResolvedAddressScheduleEntry> {
    let captured_raw: Option<String> = row.get(1)?;
    let sched_val = row.get_ref(8)?;
    let schedule_json = match sched_val {
        ValueRef::Null => String::new(),
        other => ResolvedAuditPayload::decode_value_ref(other)?,
    };
    let lookup_val = row.get_ref(10)?;
    let address_lookup_json = match lookup_val {
        ValueRef::Null => None,
        other => Some(ResolvedAuditPayload::decode_value_ref(other)?),
    };
    Ok(ResolvedAddressScheduleEntry {
        entry_id: row.get(0)?,
        captured_at_utc: parse_dotnet_datetime_or(captured_raw.as_deref(), Utc::now()),
        region_id: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        subscription_key: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        city: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        street: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        house: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
        group_key: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
        schedule_json,
        resolved_house_key: row.get(9)?,
        address_lookup_json,
        outage_info: row.get(11)?,
        outage_sub_type: row.get(12)?,
        outage_start_date: row.get(13)?,
        outage_end_date: row.get(14)?,
        outage_update_timestamp: row.get(15)?,
    })
}

fn ensure_database_ready_sync(
    path: &Path,
    initialized: &Mutex<HashSet<PathBuf>>,
) -> StorageResult<()> {
    let mut guard = initialized.lock();
    if guard.contains(path) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = open_rw_create(path, 30_000, true)?;
    configure_standard_connection(&conn)?;
    configure_wal_mode(&conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS resolved_address_schedules (
             entry_id INTEGER PRIMARY KEY AUTOINCREMENT,
             captured_at_utc TEXT NOT NULL,
             region_id TEXT NOT NULL,
             subscription_key TEXT NOT NULL,
             city TEXT NOT NULL,
             street TEXT NOT NULL,
             house TEXT NOT NULL,
             group_key TEXT NOT NULL,
             schedule_json TEXT NOT NULL,
             resolved_house_key TEXT,
             address_lookup_json TEXT,
             outage_info TEXT,
             outage_sub_type TEXT,
             outage_start_date TEXT,
             outage_end_date TEXT,
             outage_update_timestamp TEXT
         );
         CREATE INDEX IF NOT EXISTS ix_resolved_address_schedules_captured_at
             ON resolved_address_schedules(captured_at_utc DESC);
         CREATE INDEX IF NOT EXISTS ix_resolved_address_schedules_subscription
             ON resolved_address_schedules(subscription_key);
         CREATE TABLE IF NOT EXISTS resolved_address_schedule_payloads (
             payload_hash TEXT PRIMARY KEY,
             payload_json TEXT NOT NULL,
             utf8_bytes INTEGER NOT NULL
         );",
    )?;

    ensure_column_exists(
        &conn,
        "resolved_address_schedules",
        "resolved_house_key",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "resolved_address_schedules",
        "address_lookup_json",
        "TEXT",
    )?;
    ensure_column_exists(&conn, "resolved_address_schedules", "outage_info", "TEXT")?;
    ensure_column_exists(
        &conn,
        "resolved_address_schedules",
        "outage_sub_type",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "resolved_address_schedules",
        "outage_start_date",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "resolved_address_schedules",
        "outage_end_date",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "resolved_address_schedules",
        "outage_update_timestamp",
        "TEXT",
    )?;
    ensure_column_exists(
        &conn,
        "resolved_address_schedules",
        "schedule_payload_hash",
        "TEXT REFERENCES resolved_address_schedule_payloads(payload_hash)",
    )?;
    ensure_column_exists(
        &conn,
        "resolved_address_schedules",
        "address_lookup_payload_hash",
        "TEXT REFERENCES resolved_address_schedule_payloads(payload_hash)",
    )?;

    conn.execute_batch(
        r#"CREATE INDEX IF NOT EXISTS "ix_resolved_audit_inline_payloads"
           ON "resolved_address_schedules"(entry_id)
           WHERE ("schedule_payload_hash" IS NULL AND typeof("schedule_json")='text' AND length(CAST("schedule_json" AS BLOB))>=256)
              OR ("address_lookup_payload_hash" IS NULL AND typeof("address_lookup_json")='text' AND length(CAST("address_lookup_json" AS BLOB))>=256);"#,
    )?;

    // Create payload retention indexes automatically on fresh/empty databases without blocking startup on large existing tables.
    let is_empty: bool = conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM resolved_address_schedules LIMIT 1);",
        [],
        |r| r.get(0),
    )?;
    if is_empty {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS ix_resolved_audit_schedule_payload_hash
                 ON resolved_address_schedules(schedule_payload_hash)
                 WHERE schedule_payload_hash IS NOT NULL;
             CREATE INDEX IF NOT EXISTS ix_resolved_audit_lookup_payload_hash
                 ON resolved_address_schedules(address_lookup_payload_hash)
                 WHERE address_lookup_payload_hash IS NOT NULL;",
        )?;
    }

    guard.insert(path.to_path_buf());
    Ok(())
}

fn map_cancel(err: rusqlite::Error, cancel: &CancellationToken) -> StorageError {
    let storage_err = StorageError::from(err);
    if storage_err.is_sqlite_interrupt() && cancel.is_cancelled() {
        StorageError::Cancelled
    } else {
        storage_err
    }
}
