use thiserror::Error;

/// Unified error type for all `dtek-storage` SQLite stores.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Blocking task join error: {0}")]
    Join(#[from] tokio::task::JoinError),

    #[error("Invalid argument: {0}")]
    InvalidArgument(String),

    #[error("Invalid state: {0}")]
    InvalidState(String),

    #[error("Invalid data: {0}")]
    InvalidData(String),

    #[error("Directory not found: {0}")]
    DirectoryNotFound(String),

    #[error("Time zone not found: {0}")]
    TimeZoneNotFound(String),

    #[error("Operation cancelled")]
    Cancelled,
}

pub type StorageResult<T> = Result<T, StorageError>;

impl StorageError {
    /// Returns the raw SQLite primary error code if this error wraps a `rusqlite::Error::SqliteFailure`.
    pub fn sqlite_error_code(&self) -> Option<i32> {
        match self {
            Self::Sqlite(rusqlite::Error::SqliteFailure(err, _)) => Some(err.extended_code & 0xFF),
            _ => None,
        }
    }

    pub fn is_sqlite_interrupt(&self) -> bool {
        self.sqlite_error_code() == Some(rusqlite::ffi::SQLITE_INTERRUPT)
    }

    pub fn is_sqlite_busy_or_locked(&self) -> bool {
        matches!(
            self.sqlite_error_code(),
            Some(rusqlite::ffi::SQLITE_BUSY | rusqlite::ffi::SQLITE_LOCKED)
        )
    }
}
