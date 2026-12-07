use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use tokio_util::sync::CancellationToken;

use crate::dotnet_compat::{
    datetime_to_dotnet_utc_ticks, parse_dotnet_datetime_or, without_legacy_address_suffix,
};
use crate::dta1::ResolvedAuditPayload;
use crate::error::{StorageError, StorageResult};
use crate::sqlite::{
    normalize_db_path, open_read_only, register_audit_utc_ticks_udf, run_blocking, table_exists,
    ProgressHandlerGuard,
};

/// Current publication target read from `state.db` (`subscriptions`) by `dtek-webapp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentPublicationTarget {
    pub region_id: String,
    pub city: String,
    pub street: String,
    pub house: String,
    pub group_key: String,
    pub address_label: String,
}

impl CurrentPublicationTarget {
    pub fn matches(&self, snapshot: &ResolvedAddressScheduleSnapshot) -> bool {
        Self::canonical_region(&self.region_id)
            .eq_ignore_ascii_case(Self::canonical_region(&snapshot.region_id))
            && (Self::is_kyiv(&self.region_id) || self.city == snapshot.city)
            && self.street == snapshot.street
            && self.house == snapshot.house
            && if self.group_key.trim().is_empty() {
                !self.house.trim().is_empty()
            } else {
                self.group_key.eq_ignore_ascii_case(&snapshot.group_key)
            }
    }

    fn is_kyiv(region: &str) -> bool {
        region.eq_ignore_ascii_case("kyiv") || region.eq_ignore_ascii_case("k")
    }

    fn canonical_region(region: &str) -> &str {
        if Self::is_kyiv(region) {
            "kyiv"
        } else {
            region
        }
    }
}

/// Read-only snapshot row loaded by `dtek-webapp` from `resolved-schedules.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAddressScheduleSnapshot {
    pub entry_id: i64,
    pub captured_at_utc: DateTime<Utc>,
    pub region_id: String,
    pub subscription_id: String,
    pub city: String,
    pub street: String,
    pub house: String,
    pub group_key: String,
    pub schedule_json: String,
}

/// Strictly read-only schedule & publication reader for `dtek-webapp`.
/// NEVER creates missing databases or runs schema migrations.
#[derive(Debug, Default, Clone)]
pub struct ResolvedAddressScheduleReadStore;

impl ResolvedAddressScheduleReadStore {
    pub fn new() -> Self {
        Self
    }

    /// Reads the current publication target from `state.db` (`subscriptions`) with `COLLATE BINARY`.
    pub async fn load_current_publication(
        &self,
        state_database_path: &Path,
        subscription_id: &str,
        owner_user_id: Option<i64>,
    ) -> StorageResult<Option<CurrentPublicationTarget>> {
        if subscription_id.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "subscription_id is required.".to_owned(),
            ));
        }
        let path = normalize_db_path(state_database_path)?;
        let sub_id = subscription_id.to_owned();
        run_blocking(move || {
            if !path.exists() {
                return Ok(None);
            }
            let conn = open_read_only(&path, 5_000)?;
            conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA temp_store=MEMORY;")?;
            if !table_exists(&conn, "subscriptions")? {
                return Ok(None);
            }
            let row = conn
                .query_row(
                    "SELECT region_id, city, street, house,
                            COALESCE(NULLIF(manual_group_key, ''), group_key, ''), address_label
                     FROM subscriptions
                     WHERE subscription_id = ?1 COLLATE BINARY
                       AND (?2 IS NULL OR owner_user_id = ?2)
                     LIMIT 1;",
                    params![sub_id, owner_user_id],
                    |r| {
                        let region_id: Option<String> = r.get(0)?;
                        let city: Option<String> = r.get(1)?;
                        let street: Option<String> = r.get(2)?;
                        let house: Option<String> = r.get(3)?;
                        let group_key: Option<String> = r.get(4)?;
                        let address_label: Option<String> = r.get(5)?;
                        Ok(CurrentPublicationTarget {
                            region_id: region_id.unwrap_or_default(),
                            city: city.unwrap_or_default(),
                            street: street.unwrap_or_default(),
                            house: house.unwrap_or_default(),
                            group_key: group_key.unwrap_or_default(),
                            address_label: without_legacy_address_suffix(
                                address_label.as_deref().unwrap_or(""),
                            ),
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    /// Loads chronological history snapshots for `subscription_id` (optionally filtered by `captured_from_utc`).
    pub async fn load_by_subscription(
        &self,
        database_path: &Path,
        subscription_id: &str,
        captured_from_utc: Option<DateTime<Utc>>,
    ) -> StorageResult<Vec<ResolvedAddressScheduleSnapshot>> {
        if subscription_id.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "subscription_id is required.".to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        let from_ticks = match captured_from_utc {
            Some(dt) => Some(datetime_to_dotnet_utc_ticks(dt).ok_or_else(|| {
                StorageError::InvalidArgument(
                    "captured_from_utc out of .NET ticks range.".to_owned(),
                )
            })?),
            None => None,
        };
        run_blocking(move || {
            if !path.exists() {
                return Ok(Vec::new());
            }
            let conn = open_read_only(&path, 5_000)?;
            conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA temp_store=MEMORY;")?;
            if !table_exists(&conn, "resolved_address_schedules")? {
                return Ok(Vec::new());
            }
            if from_ticks.is_some() {
                register_audit_utc_ticks_udf(&conn)?;
            }
            let compact = supports_shared_payloads(&conn)?;
            let sql = if compact {
                "SELECT entry_id, captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                        COALESCE(shared_payload.payload_json, schedule_json)
                 FROM resolved_address_schedules
                 LEFT JOIN resolved_address_schedule_payloads AS shared_payload
                     ON shared_payload.payload_hash = schedule_payload_hash
                 WHERE subscription_key = ?1 COLLATE BINARY
                   AND (?2 IS NULL OR audit_utc_ticks(captured_at_utc) >= ?2)
                 ORDER BY entry_id ASC;"
            } else {
                "SELECT entry_id, captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                        schedule_json
                 FROM resolved_address_schedules
                 WHERE subscription_key = ?1 COLLATE BINARY
                   AND (?2 IS NULL OR audit_utc_ticks(captured_at_utc) >= ?2)
                 ORDER BY entry_id ASC;"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(params![sub_id, from_ticks])?;
            let mut result = Vec::new();
            while let Some(row) = rows.next()? {
                result.push(read_snapshot_row(row)?);
            }
            Ok(result)
        })
        .await
    }

    /// Loads the latest snapshot row for `subscription_id` (`ORDER BY entry_id DESC LIMIT 1`).
    pub async fn load_latest_by_subscription(
        &self,
        database_path: &Path,
        subscription_id: &str,
    ) -> StorageResult<Option<ResolvedAddressScheduleSnapshot>> {
        if subscription_id.trim().is_empty() {
            return Err(StorageError::InvalidArgument(
                "subscription_id is required.".to_owned(),
            ));
        }
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        run_blocking(move || {
            if !path.exists() {
                return Ok(None);
            }
            let conn = open_read_only(&path, 5_000)?;
            conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA temp_store=MEMORY;")?;
            if !table_exists(&conn, "resolved_address_schedules")? {
                return Ok(None);
            }
            let compact = supports_shared_payloads(&conn)?;
            let sql = if compact {
                "SELECT entry_id, captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                        COALESCE(shared_payload.payload_json, schedule_json)
                 FROM resolved_address_schedules
                 LEFT JOIN resolved_address_schedule_payloads AS shared_payload
                     ON shared_payload.payload_hash = schedule_payload_hash
                 WHERE subscription_key = ?1 COLLATE BINARY
                 ORDER BY entry_id DESC
                 LIMIT 1;"
            } else {
                "SELECT entry_id, captured_at_utc, region_id, subscription_key, city, street, house, group_key,
                        schedule_json
                 FROM resolved_address_schedules
                 WHERE subscription_key = ?1 COLLATE BINARY
                 ORDER BY entry_id DESC
                 LIMIT 1;"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query(params![sub_id])?;
            match rows.next()? {
                Some(row) => Ok(Some(read_snapshot_row(row)?)),
                None => Ok(None),
            }
        })
        .await
    }

    /// Loads the newest pre-cutoff baseline entry per address stream for `subscription_id`
    /// using the `audit_utc_ticks` UDF and `sqlite3_progress_handler` for cancellation.
    pub async fn load_boundary_baselines(
        &self,
        database_path: &Path,
        subscription_id: &str,
        cutoff_utc: DateTime<Utc>,
        cancel: CancellationToken,
    ) -> StorageResult<Vec<ResolvedAddressScheduleSnapshot>> {
        if cancel.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let path = normalize_db_path(database_path)?;
        let sub_id = subscription_id.to_owned();
        let cutoff_ticks = datetime_to_dotnet_utc_ticks(cutoff_utc).ok_or_else(|| {
            StorageError::InvalidArgument("cutoff_utc out of .NET ticks range.".to_owned())
        })?;
        run_blocking(move || {
            if cancel.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            if !path.exists() {
                return Ok(Vec::new());
            }
            let conn = open_read_only(&path, 5_000)?;
            conn.execute_batch("PRAGMA busy_timeout=5000; PRAGMA temp_store=MEMORY;")?;
            if !table_exists(&conn, "resolved_address_schedules")? {
                return Ok(Vec::new());
            }
            register_audit_utc_ticks_udf(&conn)?;

            let compact = supports_shared_payloads(&conn)?;
            let has_resolved_house: i64 = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('resolved_address_schedules') WHERE name='resolved_house_key');",
                [],
                |r| r.get(0),
            )?;

            let house_expr = if has_resolved_house == 1 {
                "COALESCE(resolved_house_key,house)"
            } else {
                "house"
            };
            let schedule_expr = if compact {
                "COALESCE(shared_payload.payload_json,r.schedule_json)"
            } else {
                "r.schedule_json"
            };
            let payload_join = if compact {
                "LEFT JOIN resolved_address_schedule_payloads shared_payload ON shared_payload.payload_hash=r.schedule_payload_hash"
            } else {
                ""
            };

            let sql = format!(
                "WITH previous AS (
                     SELECT entry_id, ROW_NUMBER() OVER (
                         PARTITION BY region_id COLLATE BINARY, city COLLATE BINARY, street COLLATE BINARY, {house_expr} COLLATE BINARY
                         ORDER BY audit_utc_ticks(captured_at_utc) DESC, entry_id DESC
                     ) AS position
                     FROM resolved_address_schedules
                     WHERE subscription_key = ?1 COLLATE BINARY
                       AND audit_utc_ticks(captured_at_utc) < ?2
                 )
                 SELECT r.entry_id, r.captured_at_utc, r.region_id, r.subscription_key,
                        r.city, r.street, r.house, r.group_key, {schedule_expr}
                 FROM previous
                 JOIN resolved_address_schedules r ON r.entry_id = previous.entry_id
                 {payload_join}
                 WHERE previous.position = 1
                 ORDER BY r.entry_id;"
            );

            let _guard = ProgressHandlerGuard::with_cancellation(&conn, 10_000, cancel.clone());
            let mut stmt = conn.prepare(&sql).map_err(|e| map_cancel(e, &cancel))?;
            let mut rows = stmt
                .query(params![sub_id, cutoff_ticks])
                .map_err(|e| map_cancel(e, &cancel))?;
            let mut result = Vec::new();
            while let Some(row) = rows.next().map_err(|e| map_cancel(e, &cancel))? {
                result.push(read_snapshot_row(row)?);
            }
            Ok(result)
        })
        .await
    }
}

fn supports_shared_payloads(conn: &Connection) -> StorageResult<bool> {
    let ok: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='resolved_address_schedule_payloads')
           AND EXISTS(SELECT 1 FROM pragma_table_info('resolved_address_schedules') WHERE name='schedule_payload_hash');",
        [],
        |r| r.get(0),
    )?;
    Ok(ok == 1)
}

fn read_snapshot_row(row: &rusqlite::Row<'_>) -> StorageResult<ResolvedAddressScheduleSnapshot> {
    let entry_id: i64 = row.get(0)?;
    let captured_raw: Option<String> = row.get(1)?;
    let region_id: Option<String> = row.get(2)?;
    let subscription_id: Option<String> = row.get(3)?;
    let city: Option<String> = row.get(4)?;
    let street: Option<String> = row.get(5)?;
    let house: Option<String> = row.get(6)?;
    let group_key: Option<String> = row.get(7)?;
    let schedule_val = row.get_ref(8)?;
    let schedule_json = match schedule_val {
        rusqlite::types::ValueRef::Null => String::new(),
        other => ResolvedAuditPayload::decode_value_ref(other)?,
    };
    Ok(ResolvedAddressScheduleSnapshot {
        entry_id,
        captured_at_utc: parse_dotnet_datetime_or(captured_raw.as_deref(), Utc::now()),
        region_id: region_id.unwrap_or_default(),
        subscription_id: subscription_id.unwrap_or_default(),
        city: city.unwrap_or_default(),
        street: street.unwrap_or_default(),
        house: house.unwrap_or_default(),
        group_key: group_key.unwrap_or_default(),
        schedule_json,
    })
}

fn map_cancel(err: rusqlite::Error, cancel: &CancellationToken) -> StorageError {
    let storage_err = StorageError::from(err);
    if storage_err.is_sqlite_interrupt() && cancel.is_cancelled() {
        StorageError::Cancelled
    } else {
        storage_err
    }
}
