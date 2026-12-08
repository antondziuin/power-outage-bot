use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::dotnet_compat::audit_timestamp_ticks;
use crate::error::{StorageError, StorageResult};

/// Runs a blocking SQLite operation on Tokio's blocking thread pool so async worker threads never block.
pub async fn run_blocking<F, T>(f: F) -> StorageResult<T>
where
    F: FnOnce() -> StorageResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).await?
}

/// Normalizes a non-empty database path into an absolute `PathBuf` (without requiring the file to exist).
pub fn normalize_db_path(database_path: &Path) -> StorageResult<PathBuf> {
    let raw = database_path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidArgument(
            "Database path is required.".to_owned(),
        ));
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Opens a SQLite connection with private cache (`SQLITE_OPEN_NO_MUTEX`, never `SHARED_CACHE`)
/// for read/write+create operations, applying WAL-safe per-connection performance pragmas
/// (`synchronous=NORMAL`, `temp_store=MEMORY`, 16 MiB page cache, 64 MiB mmap).
pub fn open_rw_create(
    path: &Path,
    busy_timeout_ms: u64,
    foreign_keys: bool,
) -> StorageResult<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    conn.set_prepared_statement_cache_capacity(128);
    let pragmas = if foreign_keys {
        "PRAGMA foreign_keys=ON;
         PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-16000;
         PRAGMA mmap_size=67108864;"
    } else {
        "PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-16000;
         PRAGMA mmap_size=67108864;"
    };
    conn.execute_batch(pragmas)?;
    Ok(conn)
}

/// Opens an existing SQLite database in read/write mode without creating a missing file.
pub fn open_rw_existing(
    path: &Path,
    busy_timeout_ms: u64,
    foreign_keys: bool,
) -> StorageResult<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    conn.set_prepared_statement_cache_capacity(128);
    let pragmas = if foreign_keys {
        "PRAGMA foreign_keys=ON;
         PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-16000;
         PRAGMA mmap_size=67108864;"
    } else {
        "PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-16000;
         PRAGMA mmap_size=67108864;"
    };
    conn.execute_batch(pragmas)?;
    Ok(conn)
}

/// Opens an existing SQLite database strictly read-only without creating or migrating anything.
pub fn open_read_only(path: &Path, busy_timeout_ms: u64) -> StorageResult<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    conn.set_prepared_statement_cache_capacity(128);
    conn.execute_batch(
        "PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-16000;
         PRAGMA mmap_size=67108864;",
    )?;
    Ok(conn)
}

/// Applies the standard connection pragmas (`foreign_keys=ON`, `temp_store=MEMORY`).
/// Note: does not override `busy_timeout` so the caller's configured timeout (e.g. 30s) is preserved.
pub fn configure_standard_connection(conn: &Connection) -> StorageResult<()> {
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         PRAGMA temp_store=MEMORY;",
    )?;
    Ok(())
}

/// Applies WAL journal mode and `synchronous=NORMAL`.
pub fn configure_wal_mode(conn: &Connection) -> StorageResult<()> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;",
    )?;
    Ok(())
}

/// Ensures an additive column exists on a statically named table (used for forward/backward schema compatibility).
pub fn ensure_column_exists(
    conn: &Connection,
    table_name: &'static str,
    column_name: &'static str,
    column_definition: &'static str,
) -> StorageResult<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table_name});"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let existing: Option<String> = row.get(1)?;
        if let Some(name) = existing {
            if name.eq_ignore_ascii_case(column_name) {
                return Ok(());
            }
        }
    }
    drop(rows);
    drop(stmt);
    conn.execute_batch(&format!(
        "ALTER TABLE {table_name} ADD COLUMN {column_name} {column_definition};"
    ))?;
    Ok(())
}

/// Registers the deterministic scalar SQLite UDF `audit_utc_ticks(text)` -> `INTEGER | NULL` (.NET UTC ticks).
pub fn register_audit_utc_ticks_udf(conn: &Connection) -> StorageResult<()> {
    conn.create_scalar_function(
        "audit_utc_ticks",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw: Option<String> = ctx.get(0).ok();
            Ok(raw.as_deref().and_then(audit_timestamp_ticks))
        },
    )?;
    Ok(())
}

/// RAII guard that registers `sqlite3_progress_handler` and guarantees clearing it on drop.
pub struct ProgressHandlerGuard<'a> {
    conn: &'a Connection,
}

impl<'a> ProgressHandlerGuard<'a> {
    /// Installs a progress handler that interrupts SQLite when `cancel` is triggered.
    pub fn with_cancellation(
        conn: &'a Connection,
        opcode_interval: i32,
        cancel: CancellationToken,
    ) -> Self {
        conn.progress_handler(opcode_interval, Some(move || cancel.is_cancelled()));
        Self { conn }
    }

    /// Installs a progress handler that interrupts SQLite on cancellation OR monotonic deadline expiry.
    pub fn with_cancellation_and_deadline(
        conn: &'a Connection,
        opcode_interval: i32,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Self {
        conn.progress_handler(
            opcode_interval,
            Some(move || cancel.is_cancelled() || Instant::now() >= deadline),
        );
        Self { conn }
    }
}

impl Drop for ProgressHandlerGuard<'_> {
    fn drop(&mut self) {
        self.conn.progress_handler(0, None::<fn() -> bool>);
    }
}

/// Mutable RAII guard that registers `sqlite3_progress_handler` while still permitting `&mut Connection`
/// (e.g. starting transactions) and guarantees clearing the handler on drop.
pub struct MutProgressHandlerGuard<'a> {
    conn: &'a mut Connection,
}

impl<'a> MutProgressHandlerGuard<'a> {
    pub fn with_cancellation_and_deadline(
        conn: &'a mut Connection,
        opcode_interval: i32,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Self {
        conn.progress_handler(
            opcode_interval,
            Some(move || cancel.is_cancelled() || Instant::now() >= deadline),
        );
        Self { conn }
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        self.conn
    }
}

impl Drop for MutProgressHandlerGuard<'_> {
    fn drop(&mut self) {
        self.conn.progress_handler(0, None::<fn() -> bool>);
    }
}

/// Quotes a SQLite identifier safely (`"` -> `""`).
pub fn quote_sqlite_identifier(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Returns `true` if a table with exact `name` exists in `sqlite_master`.
pub fn table_exists(conn: &Connection, name: &str) -> StorageResult<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1;",
        [name],
        |row| row.get(0),
    )?;
    Ok(count != 0)
}
