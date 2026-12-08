use std::time::Duration;

use http::{HeaderMap, StatusCode};

pub use dtek_core::models::telegram::{
    TelegramApiResult, TelegramCallbackQueryDto, TelegramChatDto, TelegramChatInfo,
    TelegramChatMemberCountInfo, TelegramChatMemberDto, TelegramChatMemberInfo,
    TelegramChatMemberUpdatedDto, TelegramForumTopicCreatedDto, TelegramForumTopicEditedDto,
    TelegramForumTopicInfo, TelegramMeInfo, TelegramMessageDto, TelegramMessageOriginDto,
    TelegramUpdateDto, TelegramUpdateEnvelope, TelegramUserDto, TelegramWebAppDataDto,
};

/// Returns the canonical 409 superseded result used when a queued publication photo is
/// superseded before HTTP transport starts.
pub fn publication_superseded_result() -> TelegramApiResult {
    TelegramApiResult::failed(
        Some(409),
        Some("publication_superseded".to_owned()),
        Some(r#"{"ok":false,"error_code":409,"description":"publication_superseded"}"#.to_owned()),
        true,
    )
}

/// Explicit request priority lane for `TelegramSendGate`, replacing C#'s `AsyncLocal<bool>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SendLane {
    /// Direct user replies and interactive callbacks; retains reserved head-of-line throughput
    /// and is never slowed by bot-wide background cooldowns.
    #[default]
    Interactive,
    /// Scheduled publications, reminders, notices, and bulk fan-out; stops short of the bot
    /// rate cap so interactive replies always retain reserved slots.
    Background,
}

/// Buffered HTTP response passed through `TelegramSendGate` and `TelegramRecipientBlockRegistry`.
#[derive(Debug, Clone)]
pub struct TelegramHttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl TelegramHttpResponse {
    pub fn new(status: StatusCode, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: body.into(),
        }
    }

    pub fn with_headers(status: StatusCode, headers: HeaderMap, body: impl Into<String>) -> Self {
        Self {
            status,
            headers,
            body: body.into(),
        }
    }
}

/// Safe polling outcome; never includes response bodies, tokens, or URLs.
#[derive(Debug, Clone)]
pub struct TelegramPollingResult {
    pub success: bool,
    pub updates: Vec<TelegramUpdateDto>,
    pub status_code: Option<u16>,
    pub failure_code: Option<String>,
    pub retry_after: Option<Duration>,
}

impl TelegramPollingResult {
    pub fn ok(updates: Vec<TelegramUpdateDto>, status_code: u16) -> Self {
        Self {
            success: true,
            updates,
            status_code: Some(status_code),
            failure_code: None,
            retry_after: None,
        }
    }

    pub fn failed(
        status_code: Option<u16>,
        failure_code: impl Into<String>,
        retry_after: Option<Duration>,
    ) -> Self {
        Self {
            success: false,
            updates: Vec::new(),
            status_code,
            failure_code: Some(failure_code.into()),
            retry_after,
        }
    }
}

/// Exponential polling backoff (1, 2, 4, 8, 16, 32, 60s cap) honoring longer Telegram `Retry-After`.
#[derive(Debug, Default, Clone)]
pub struct TelegramPollingBackoff {
    consecutive_failures: u32,
}

impl TelegramPollingBackoff {
    pub fn new() -> Self {
        Self {
            consecutive_failures: 0,
        }
    }

    pub fn get_delay(&mut self, result: &TelegramPollingResult) -> Duration {
        if result.success {
            self.consecutive_failures = 0;
            return Duration::ZERO;
        }

        self.consecutive_failures = (self.consecutive_failures.saturating_add(1)).min(7);
        let shift = self.consecutive_failures.saturating_sub(1);
        let exp_secs = 1u64.checked_shl(shift).unwrap_or(60).min(60);
        let delay = Duration::from_secs(exp_secs);
        match result.retry_after {
            Some(retry_after) if retry_after > delay => retry_after,
            _ => delay,
        }
    }
}

/// Inline keyboard button descriptor (label + value with `"url:"`, `"webapp:"`, or callback data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineKeyboardButton {
    pub label: String,
    pub value: String,
}

impl InlineKeyboardButton {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }

    pub fn callback(label: impl Into<String>, data: impl Into<String>) -> Self {
        Self::new(label, data)
    }

    pub fn url(label: impl Into<String>, https_url: impl Into<String>) -> Self {
        Self::new(label, format!("url:{}", https_url.into()))
    }

    pub fn web_app(label: impl Into<String>, web_app_url: impl Into<String>) -> Self {
        Self::new(label, format!("webapp:{}", web_app_url.into()))
    }
}

impl From<(String, String)> for InlineKeyboardButton {
    fn from((label, value): (String, String)) -> Self {
        Self { label, value }
    }
}

impl From<(&str, &str)> for InlineKeyboardButton {
    fn from((label, value): (&str, &str)) -> Self {
        Self {
            label: label.to_owned(),
            value: value.to_owned(),
        }
    }
}
