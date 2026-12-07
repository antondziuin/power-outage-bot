//! Error types for `dtek-bot-logic`.

use thiserror::Error;

/// Top-level error type for bot business logic, state transitions, and background loops.
#[derive(Debug, Error)]
pub enum BotLogicError {
    /// Configuration is missing, invalid, or incomplete.
    #[error("configuration error: {0}")]
    Configuration(String),

    /// Storage or SQLite persistence failure.
    #[error("storage error: {0}")]
    Storage(String),

    /// Telegram Bot API transport or protocol error.
    #[error("telegram api error: {0}")]
    Telegram(String),

    /// Central DTEK Data API error.
    #[error("data api error ({classification}): {message}")]
    DataApi {
        /// Stable machine classification (e.g. `rate_limited`, `auth_failed`, `unavailable`).
        classification: String,
        /// Optional HTTP status code.
        status_code: Option<u16>,
        /// Optional Retry-After duration in seconds.
        retry_after_secs: Option<u64>,
        /// Human-safe error description (never contains secrets).
        message: String,
    },

    /// Schedule/address collector failure (Mykolaiv HTTP or pluggable collector).
    #[error("schedule collector error: {0}")]
    Collector(String),

    /// PNG schedule rendering failure.
    #[error("render error: {0}")]
    Render(String),

    /// AI / PowerMCP assistant error.
    #[error("assistant error: {0}")]
    Assistant(String),

    /// Invalid user/callback input or state transition.
    #[error("invalid state or input: {0}")]
    InvalidInput(String),

    /// Internal state actor channel closed during shutdown.
    #[error("state actor unavailable: {0}")]
    ActorClosed(String),

    /// Operation was cancelled (graceful shutdown or superseded request).
    #[error("operation cancelled")]
    Cancelled,

    /// Catch-all wrapped error from lower-level subsystems.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Convenience alias for results returned by `dtek-bot-logic`.
pub type BotResult<T> = Result<T, BotLogicError>;

impl BotLogicError {
    /// Returns `true` when the error represents explicit cancellation.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// Returns a safe, secret-free error kind label suitable for logs and operator output.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Configuration(_) => "ConfigurationError",
            Self::Storage(_) => "StorageError",
            Self::Telegram(_) => "TelegramError",
            Self::DataApi { .. } => "DtekDataApiError",
            Self::Collector(_) => "CollectorError",
            Self::Render(_) => "RenderError",
            Self::Assistant(_) => "AssistantError",
            Self::InvalidInput(_) => "InvalidInputError",
            Self::ActorClosed(_) => "ActorClosedError",
            Self::Cancelled => "OperationCancelled",
            Self::Other(_) => "InternalError",
        }
    }
}
