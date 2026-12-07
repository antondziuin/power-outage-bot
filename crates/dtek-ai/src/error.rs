//! Error types for `dtek-ai`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Quota usage snapshot mirrored from `TemplateAssistantQuotaStore` for API responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateAssistantUsageSnapshot {
    pub daily_limit: i32,
    pub used_tokens: i64,
    pub remaining_tokens: i64,
    pub resets_at: DateTime<Utc>,
}

/// Reservation token issued before dispatching a Responses API call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateAssistantReservationHandle {
    pub id: String,
    pub user_id: i64,
    pub day: String,
    pub reserved_tokens: i64,
    pub resets_at: DateTime<Utc>,
}

/// Errors produced by `TemplateAssistantService` with HTTP status, stable machine code,
/// Ukrainian user message, and optional quota usage snapshot.
#[derive(Debug, Error)]
#[error("{message}")]
pub struct TemplateAssistantError {
    pub status_code: u16,
    pub code: &'static str,
    pub message: String,
    pub usage: Option<TemplateAssistantUsageSnapshot>,
}

impl TemplateAssistantError {
    pub fn new(
        status_code: u16,
        code: &'static str,
        message: impl Into<String>,
        usage: Option<TemplateAssistantUsageSnapshot>,
    ) -> Self {
        Self {
            status_code,
            code,
            message: message.into(),
            usage,
        }
    }
}

/// Internal and external errors for OpenAI & PowerMCP assistant calls.
#[derive(Debug, Error)]
pub enum AssistantError {
    #[error("assistant request cancelled")]
    Cancelled,

    #[error("assistant context reset failed")]
    ContextResetFailed,

    #[error("MCP access verification failed")]
    McpAccessDenied,

    #[error("assistant protocol violation")]
    Protocol,

    #[error("HTTP client configuration failed: {0}")]
    HttpClient(String),

    #[error("storage backend unavailable: {0}")]
    StorageUnavailable(String),

    #[error("template assistant error: {0}")]
    Template(#[from] TemplateAssistantError),
}
