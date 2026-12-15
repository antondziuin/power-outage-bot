//! OpenAI clients, PowerMCP assistant client, evidence guardrails, Ukrainian date/data
//! presentation, assistant conversation journal, request queue, typing indicator,
//! and WebApp Template Assistant service.

pub mod error;
pub mod evidence;
mod http_util;
pub mod journal;
pub mod models;
pub mod openai_client;
pub mod operator_contacts;
pub mod power_mcp;
pub mod presentation;
pub mod queue;
mod regex_util;
pub mod requested_day;
mod spoken;
pub mod template_assistant;
pub mod typing;

pub use error::{
    AssistantError, TemplateAssistantError, TemplateAssistantReservationHandle,
    TemplateAssistantUsageSnapshot,
};
pub use evidence::AssistantReplyEvidence;
pub use journal::{
    AssistantActionKind, AssistantConversationJournal, AssistantConversationJournalConfig,
    AssistantFunnelEvent, AssistantFunnelStage, JournalRollingInterval,
};
pub use models::{
    system_clock, text_only_reply, AssistantAddressCandidate, AssistantAddressChoice,
    AssistantAddressChoices, AssistantAddressReply, AssistantClock, AssistantGroupCandidate,
    AssistantStoredContext, OpenAiAssistantOptions, SystemAssistantClock,
    TelegramChannelOutageBotOptions, TemplateAssistantConfig, TemplateAssistantInput,
    TemplateAssistantOptions, TemplateAssistantReply, TemplateAssistantStatus,
};
pub use openai_client::{build_completion_token_budget, ChatCompletionRequest, OpenAiApiClient};
pub use operator_contacts::AssistantOperatorContacts;
pub use power_mcp::{
    compute_scope_hash, create_principal_headers, select_tool_reasoning_effort,
    AssistantContextStore, AssistantReplyRequest, NoopAssistantContextStore,
    PowerMcpAssistantClient, StreetWarmer,
};
pub use presentation::AssistantDataPresentation;
pub use queue::{AssistantRequestQueue, AssistantWorkFuture, DeliveryCallback};
pub use requested_day::AssistantRequestedDay;
pub use template_assistant::{
    QuotaReserveResult, RenderTemplateHtmlValidator, TemplateAssistantService,
    TemplateHtmlValidator, TemplateQuotaBackend, MAXIMUM_HTML_BYTES, MAXIMUM_PROMPT_CHARACTERS,
    TEMPLATE_ASSISTANT_INSTRUCTIONS,
};
pub use typing::AssistantTypingIndicator;
