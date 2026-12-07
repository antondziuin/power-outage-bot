//! Data transfer objects, configuration views, and clock abstraction for `dtek-ai`.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub use dtek_core::config::{TelegramChannelOutageBotOptions, TemplateAssistantOptions};
pub use dtek_core::models::{
    AssistantAddressCandidate, AssistantAddressChoice, AssistantAddressChoices,
    AssistantAddressReply, AssistantGroupCandidate,
};
pub use dtek_storage::AssistantStoredContext;

use crate::error::TemplateAssistantUsageSnapshot;

const REDACTED: &str = "[REDACTED]";

/// Helper constructor for text-only `AssistantAddressReply`.
pub fn text_only_reply(text: impl Into<String>) -> AssistantAddressReply {
    AssistantAddressReply {
        text: text.into(),
        address: None,
        group: None,
        choices: None,
        clear_previous_actions: false,
    }
}

/// Runtime OpenAI and PowerMCP assistant settings (mirrors `TelegramChannelOutageBotOptions`).
///
/// Implements a custom `Debug` formatter that redacts `open_ai_api_key` and `power_mcp_token`.
#[derive(Clone)]
pub struct OpenAiAssistantOptions {
    pub data_directory: PathBuf,
    pub open_ai_enabled: bool,
    pub open_ai_api_key: String,
    pub open_ai_model: String,
    pub open_ai_chat_completions_url: String,
    pub open_ai_timeout_seconds: i32,
    pub open_ai_temperature: f64,
    pub open_ai_max_tokens: i32,
    pub open_ai_assistant_enabled: bool,
    pub open_ai_assistant_max_input_chars: i32,
    pub open_ai_assistant_temperature: f64,
    pub open_ai_assistant_max_tokens: i32,
    pub power_mcp_url: String,
    pub power_mcp_token: String,
    pub power_mcp_timeout_seconds: i32,
    pub power_mcp_statistics_timeout_seconds: i32,
    pub open_ai_assistant_max_tool_rounds: i32,
    pub open_ai_assistant_max_tool_calls: i32,
    pub open_ai_assistant_history_turns: i32,
    pub open_ai_assistant_history_minutes: i32,
    pub open_ai_assistant_structured_context_hours: i32,
}

impl fmt::Debug for OpenAiAssistantOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiAssistantOptions")
            .field("data_directory", &self.data_directory)
            .field("open_ai_enabled", &self.open_ai_enabled)
            .field("open_ai_api_key", &REDACTED)
            .field("open_ai_model", &self.open_ai_model)
            .field(
                "open_ai_chat_completions_url",
                &self.open_ai_chat_completions_url,
            )
            .field("open_ai_timeout_seconds", &self.open_ai_timeout_seconds)
            .field("open_ai_temperature", &self.open_ai_temperature)
            .field("open_ai_max_tokens", &self.open_ai_max_tokens)
            .field("open_ai_assistant_enabled", &self.open_ai_assistant_enabled)
            .field(
                "open_ai_assistant_max_input_chars",
                &self.open_ai_assistant_max_input_chars,
            )
            .field(
                "open_ai_assistant_temperature",
                &self.open_ai_assistant_temperature,
            )
            .field(
                "open_ai_assistant_max_tokens",
                &self.open_ai_assistant_max_tokens,
            )
            .field("power_mcp_url", &self.power_mcp_url)
            .field("power_mcp_token", &REDACTED)
            .field("power_mcp_timeout_seconds", &self.power_mcp_timeout_seconds)
            .field(
                "power_mcp_statistics_timeout_seconds",
                &self.power_mcp_statistics_timeout_seconds,
            )
            .field(
                "open_ai_assistant_max_tool_rounds",
                &self.open_ai_assistant_max_tool_rounds,
            )
            .field(
                "open_ai_assistant_max_tool_calls",
                &self.open_ai_assistant_max_tool_calls,
            )
            .field(
                "open_ai_assistant_history_turns",
                &self.open_ai_assistant_history_turns,
            )
            .field(
                "open_ai_assistant_history_minutes",
                &self.open_ai_assistant_history_minutes,
            )
            .field(
                "open_ai_assistant_structured_context_hours",
                &self.open_ai_assistant_structured_context_hours,
            )
            .finish()
    }
}

impl Default for OpenAiAssistantOptions {
    fn default() -> Self {
        Self {
            data_directory: PathBuf::new(),
            open_ai_enabled: false,
            open_ai_api_key: String::new(),
            open_ai_model: "gpt-5.2".to_owned(),
            open_ai_chat_completions_url: "https://api.openai.com/v1/chat/completions".to_owned(),
            open_ai_timeout_seconds: 300,
            open_ai_temperature: 0.2,
            open_ai_max_tokens: 180,
            open_ai_assistant_enabled: true,
            open_ai_assistant_max_input_chars: 1000,
            open_ai_assistant_temperature: 0.25,
            open_ai_assistant_max_tokens: 900,
            power_mcp_url: "https://power-api-mcp.example.invalid/mcp".to_owned(),
            power_mcp_token: String::new(),
            power_mcp_timeout_seconds: 20,
            power_mcp_statistics_timeout_seconds: 30,
            open_ai_assistant_max_tool_rounds: 6,
            open_ai_assistant_max_tool_calls: 12,
            open_ai_assistant_history_turns: 4,
            open_ai_assistant_history_minutes: 20,
            open_ai_assistant_structured_context_hours: 24,
        }
    }
}

impl From<&TelegramChannelOutageBotOptions> for OpenAiAssistantOptions {
    fn from(o: &TelegramChannelOutageBotOptions) -> Self {
        Self {
            data_directory: PathBuf::from(o.data_directory.trim()),
            open_ai_enabled: o.open_ai_enabled,
            open_ai_api_key: o.open_ai_api_key.clone(),
            open_ai_model: o.open_ai_model.clone(),
            open_ai_chat_completions_url: o.open_ai_chat_completions_url.clone(),
            open_ai_timeout_seconds: o.open_ai_timeout_seconds,
            open_ai_temperature: o.open_ai_temperature,
            open_ai_max_tokens: o.open_ai_max_tokens,
            open_ai_assistant_enabled: o.open_ai_assistant_enabled,
            open_ai_assistant_max_input_chars: o.open_ai_assistant_max_input_chars,
            open_ai_assistant_temperature: o.open_ai_assistant_temperature,
            open_ai_assistant_max_tokens: o.open_ai_assistant_max_tokens,
            power_mcp_url: o.power_mcp_url.clone(),
            power_mcp_token: o.power_mcp_token.clone(),
            power_mcp_timeout_seconds: o.power_mcp_timeout_seconds,
            power_mcp_statistics_timeout_seconds: o.power_mcp_statistics_timeout_seconds,
            open_ai_assistant_max_tool_rounds: o.open_ai_assistant_max_tool_rounds,
            open_ai_assistant_max_tool_calls: o.open_ai_assistant_max_tool_calls,
            open_ai_assistant_history_turns: o.open_ai_assistant_history_turns,
            open_ai_assistant_history_minutes: o.open_ai_assistant_history_minutes,
            open_ai_assistant_structured_context_hours: o
                .open_ai_assistant_structured_context_hours,
        }
    }
}

/// Settings for `TemplateAssistantService` (mirrors `TemplateAssistantOptions`).
///
/// Implements a custom `Debug` formatter that redacts `api_key`.
#[derive(Clone)]
pub struct TemplateAssistantConfig {
    pub enabled: bool,
    pub api_key: String,
    pub model: String,
    pub daily_token_limit: i32,
    pub max_output_tokens: i32,
    pub timeout_seconds: i32,
    pub time_zone_id: String,
    pub quota_database_file_name: String,
}

impl fmt::Debug for TemplateAssistantConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemplateAssistantConfig")
            .field("enabled", &self.enabled)
            .field("api_key", &REDACTED)
            .field("model", &self.model)
            .field("daily_token_limit", &self.daily_token_limit)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("time_zone_id", &self.time_zone_id)
            .field("quota_database_file_name", &self.quota_database_file_name)
            .finish()
    }
}

impl Default for TemplateAssistantConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_key: String::new(),
            model: "gpt-5.6-terra".to_owned(),
            daily_token_limit: 100_000,
            max_output_tokens: 8192,
            timeout_seconds: 90,
            time_zone_id: "Europe/Kyiv".to_owned(),
            quota_database_file_name: "template-assistant-quota.db".to_owned(),
        }
    }
}

impl From<&TemplateAssistantOptions> for TemplateAssistantConfig {
    fn from(o: &TemplateAssistantOptions) -> Self {
        Self {
            enabled: o.enabled,
            api_key: o.api_key.clone(),
            model: o.model.clone(),
            daily_token_limit: o.daily_token_limit,
            max_output_tokens: o.max_output_tokens,
            timeout_seconds: o.timeout_seconds,
            time_zone_id: o.time_zone_id.clone(),
            quota_database_file_name: o.quota_database_file_name.clone(),
        }
    }
}

/// Input payload for `POST /{prefix}/template-editor/assistant`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateAssistantInput {
    pub prompt: Option<String>,
    pub html: Option<String>,
    pub scope: Option<String>,
}

/// Status response for `GET /{prefix}/template-editor/assistant/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateAssistantStatus {
    pub enabled: bool,
    pub authenticated: bool,
    pub daily_limit: i32,
    pub used_tokens: i64,
    pub remaining_tokens: i64,
    pub resets_at: DateTime<Utc>,
}

/// Successful response from `TemplateAssistantService::generate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateAssistantReply {
    pub message: String,
    pub html: String,
    pub usage: TemplateAssistantUsageSnapshot,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
}

/// Injectable UTC clock for deterministic tests across DST and Kyiv midnight boundaries.
pub trait AssistantClock: Send + Sync {
    fn utc_now(&self) -> DateTime<Utc>;
}

/// System UTC clock.
#[derive(Debug, Default)]
pub struct SystemAssistantClock;

impl AssistantClock for SystemAssistantClock {
    fn utc_now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Helper to construct the default `Arc<dyn AssistantClock>`.
pub fn system_clock() -> Arc<dyn AssistantClock> {
    Arc::new(SystemAssistantClock)
}
