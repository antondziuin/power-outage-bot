use thiserror::Error;

/// Unified error type for HTML/CSS validation, template rendering, browser cache/pool,
/// render queues, and Chrome DevTools Protocol (CDP) operations.
#[derive(Debug, Error)]
pub enum RenderError {
    #[error("{0}")]
    Validation(String),

    #[error("{0}")]
    TemplateNotFound(String),

    #[error("{0}")]
    InvalidOption(String),

    #[error("{0}")]
    InvalidBounds(String),

    #[error("{0}")]
    BrowserUnavailable(String),

    #[error("{0}")]
    PlatformNotSupported(String),

    #[error("CDP error: {0}")]
    Cdp(String),

    #[error("Browser target closed or crashed: {0}")]
    TargetClosed(String),

    #[error("The schedule image rendering queue is full.")]
    QueueBusy,

    #[error("The schedule image renderer or queue has been shut down.")]
    QueueClosed,

    #[error("Render operation was cancelled.")]
    Cancelled,

    #[error("Render operation timed out: {0}")]
    Timeout(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl RenderError {
    /// Returns `true` when a single retry on a fresh browser page is safe and appropriate
    /// (mirrors C# `DayTemplateRenderer.IsRecoverableRenderFailure`).
    #[must_use]
    pub fn is_recoverable_render_failure(&self) -> bool {
        matches!(self, Self::Io(_) | Self::TargetClosed(_))
    }
}

pub type Result<T> = std::result::Result<T, RenderError>;
