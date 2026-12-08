//! Concrete AI assistant adapter implementing [`AssistantPort`] over `dtek-ai`
//! (`OpenAiApiClient`, `PowerMcpAssistantClient`, `AssistantConversationJournal`, `AssistantRequestQueue`).

use std::sync::Arc;

use async_trait::async_trait;
use dtek_ai::{
    AssistantActionKind, AssistantConversationJournal, AssistantConversationJournalConfig,
    AssistantError, AssistantFunnelEvent, AssistantFunnelStage, AssistantReplyRequest,
    AssistantRequestQueue, ChatCompletionRequest, OpenAiApiClient, OpenAiAssistantOptions,
    PowerMcpAssistantClient, StreetWarmer,
};
use dtek_core::config::TelegramChannelOutageBotOptions;
use dtek_core::models::AssistantAddressReply;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::adapters::CancelOnDrop;
use crate::error::{BotLogicError, BotResult};
use crate::ports::{AssistantPort, AssistantQueryRequest, DataApiPort, FunnelStage};

fn map_ai_err(err: AssistantError) -> BotLogicError {
    match err {
        AssistantError::Cancelled => BotLogicError::Cancelled,
        other => BotLogicError::Assistant(other.to_string()),
    }
}

/// Optional [`StreetWarmer`] backed by [`DataApiPort::create_street_watch`].
#[derive(Clone)]
pub struct DataApiStreetWarmer {
    data_api: Arc<dyn DataApiPort>,
}

impl std::fmt::Debug for DataApiStreetWarmer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataApiStreetWarmer")
            .finish_non_exhaustive()
    }
}

impl DataApiStreetWarmer {
    #[must_use]
    pub fn new(data_api: Arc<dyn DataApiPort>) -> Self {
        Self { data_api }
    }
}

impl StreetWarmer for DataApiStreetWarmer {
    fn warm_street<'a>(
        &'a self,
        source_id: &'a str,
        settlement: &'a str,
        street: &'a str,
        cancel: CancellationToken,
    ) -> dtek_ai::power_mcp::BoxFuture<'a, Result<bool, AssistantError>> {
        let api = Arc::clone(&self.data_api);
        let source_id = source_id.to_owned();
        let settlement = settlement.to_owned();
        let street = street.to_owned();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(AssistantError::Cancelled);
            }
            match api
                .create_street_watch(&source_id, &settlement, &street)
                .await
            {
                Ok(_) => Ok(true),
                Err(BotLogicError::Cancelled) => Err(AssistantError::Cancelled),
                Err(_) => Ok(false),
            }
        })
    }
}

/// Concrete [`AssistantPort`] connecting `dtek-bot-logic` to `dtek-ai`.
#[derive(Clone)]
pub struct PowerMcpAssistantAdapter {
    openai: OpenAiApiClient,
    queue: AssistantRequestQueue,
    journal: Arc<AssistantConversationJournal>,
    street_warmer: Option<Arc<dyn StreetWarmer>>,
}

impl std::fmt::Debug for PowerMcpAssistantAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PowerMcpAssistantAdapter")
            .field("journal_enabled", &self.journal.is_enabled())
            .field("has_street_warmer", &self.street_warmer.is_some())
            .finish()
    }
}

impl PowerMcpAssistantAdapter {
    pub fn new(
        journal_config: AssistantConversationJournalConfig,
        street_warmer: Option<Arc<dyn StreetWarmer>>,
    ) -> BotResult<Self> {
        let mcp = PowerMcpAssistantClient::new().map_err(map_ai_err)?;
        let openai = OpenAiApiClient::new(mcp).map_err(map_ai_err)?;
        Ok(Self {
            openai,
            queue: AssistantRequestQueue::with_defaults(),
            journal: Arc::new(AssistantConversationJournal::new(journal_config)),
            street_warmer,
        })
    }

    #[must_use]
    pub fn request_queue(&self) -> &AssistantRequestQueue {
        &self.queue
    }

    #[must_use]
    pub fn journal(&self) -> &AssistantConversationJournal {
        &self.journal
    }

    pub async fn shutdown(&self) {
        self.queue.shutdown().await;
    }
}

fn map_funnel_stage(stage: FunnelStage) -> AssistantFunnelStage {
    match stage {
        FunnelStage::ReplyDelivered => AssistantFunnelStage::ReplyDelivered,
        FunnelStage::ActionsShown => AssistantFunnelStage::ActionsShown,
        FunnelStage::ActionClicked => AssistantFunnelStage::ActionClicked,
        FunnelStage::SetupSaved => AssistantFunnelStage::SetupSaved,
        FunnelStage::FirstDelivery => AssistantFunnelStage::FirstDelivery,
    }
}

fn map_action_kind(raw: Option<&str>) -> Option<AssistantActionKind> {
    let trimmed = raw?.trim();
    if trimmed.eq_ignore_ascii_case("address") {
        Some(AssistantActionKind::Address)
    } else if trimmed.eq_ignore_ascii_case("group") {
        Some(AssistantActionKind::Group)
    } else if trimmed.eq_ignore_ascii_case("addresschoice")
        || trimmed.eq_ignore_ascii_case("address_choice")
        || trimmed.eq_ignore_ascii_case("choice")
    {
        Some(AssistantActionKind::AddressChoice)
    } else if trimmed.eq_ignore_ascii_case("help") {
        Some(AssistantActionKind::Help)
    } else {
        None
    }
}

#[async_trait]
impl AssistantPort for PowerMcpAssistantAdapter {
    async fn ask_assistant(
        &self,
        request: AssistantQueryRequest,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<AssistantAddressReply> {
        let opts = OpenAiAssistantOptions::from(options);
        let exchange_id = Uuid::new_v4();
        let user_id = request.user_id;
        let chat_id = request.chat_id;
        let is_admin = request.is_admin;
        let chosen_address = request.chosen_address;
        let question = request.question;
        let effective_question = if request.include_all_users_context
            && !question.starts_with("Загальний огляд сервісу:")
        {
            format!("Загальний огляд сервісу: {question}")
        } else {
            question
        };

        self.journal.log_message(
            exchange_id,
            user_id,
            chat_id,
            is_admin,
            "user",
            &effective_question,
        );

        let openai = self.openai.clone();
        let street_warmer = self.street_warmer.clone();
        let (tx, rx) =
            tokio::sync::oneshot::channel::<Result<AssistantAddressReply, AssistantError>>();
        let cancel_guard = CancelOnDrop::new();

        let enqueued = self
            .queue
            .try_enqueue(
                user_id,
                move |linked_cancel| {
                    Box::pin(async move {
                        let mcp_request = AssistantReplyRequest::new(
                            user_id,
                            is_admin,
                            effective_question,
                            linked_cancel,
                        )
                        .with_chosen_address(chosen_address)
                        .with_street_warmer(street_warmer);
                        let res = openai
                            .create_assistant_address_reply(&opts, mcp_request)
                            .await;
                        let _ = tx.send(res);
                        Ok(None)
                    })
                },
                cancel_guard.token(),
            )
            .map_err(map_ai_err)?;

        if !enqueued {
            return Err(BotLogicError::Assistant(
                "Асистент зараз перевантажений. Спробуйте повторити запит через хвилину."
                    .to_owned(),
            ));
        }

        let reply = match rx.await {
            Ok(Ok(reply)) => reply,
            Ok(Err(err)) => return Err(map_ai_err(err)),
            Err(_) => return Err(BotLogicError::Cancelled),
        };

        self.journal.log_message(
            exchange_id,
            user_id,
            chat_id,
            is_admin,
            "assistant",
            &reply.text,
        );
        Ok(reply)
    }

    async fn route_intent(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<Option<String>> {
        let opts = OpenAiAssistantOptions::from(options);
        let cancel = CancelOnDrop::new();
        self.openai
            .try_create_chat_completion_text(
                &opts,
                ChatCompletionRequest {
                    system_prompt,
                    user_prompt,
                    temperature_override: Some(0.1),
                    max_tokens_override: Some(options.open_ai_max_tokens),
                    purpose: Some("intent-routing"),
                },
                cancel.token(),
            )
            .await
            .map_err(map_ai_err)
    }

    async fn parse_address_wizard(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<Option<String>> {
        let opts = OpenAiAssistantOptions::from(options);
        let cancel = CancelOnDrop::new();
        self.openai
            .try_create_chat_completion_text(
                &opts,
                ChatCompletionRequest {
                    system_prompt,
                    user_prompt,
                    temperature_override: Some(0.1),
                    max_tokens_override: Some(options.open_ai_max_tokens),
                    purpose: Some("address-wizard"),
                },
                cancel.token(),
            )
            .await
            .map_err(map_ai_err)
    }

    async fn reset_conversation(
        &self,
        user_id: i64,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<()> {
        let opts = OpenAiAssistantOptions::from(options);
        let cancel = CancelOnDrop::new();
        self.openai
            .reset_assistant(user_id, cancel.token(), Some(&opts))
            .await
            .map_err(map_ai_err)
    }

    fn cancel_user_requests(&self, user_id: i64) {
        self.queue.cancel_user(user_id);
    }

    fn log_funnel_event(
        &self,
        stage: FunnelStage,
        user_id: i64,
        chat_id: i64,
        funnel_id: &str,
        action_kind: Option<&str>,
        subscription_id: Option<&str>,
        success: bool,
    ) {
        let parsed_funnel = Uuid::parse_str(funnel_id.trim()).ok();
        let event = AssistantFunnelEvent::new(map_funnel_stage(stage), user_id, chat_id)
            .with_funnel_id(parsed_funnel)
            .with_action_kind(map_action_kind(action_kind))
            .with_subscription_id(subscription_id)
            .with_success(Some(success));
        self.journal.log_event(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ask_assistant_routes_through_request_queue_and_respects_shutdown() -> BotResult<()> {
        let adapter = PowerMcpAssistantAdapter::new(
            AssistantConversationJournalConfig {
                enabled: false,
                ..AssistantConversationJournalConfig::default()
            },
            None,
        )?;
        adapter.shutdown().await;

        let err = adapter
            .ask_assistant(
                AssistantQueryRequest {
                    user_id: 42,
                    chat_id: 42,
                    is_admin: false,
                    question: "test".to_owned(),
                    include_all_users_context: false,
                    subscriptions_summary: String::new(),
                    chosen_address: None,
                },
                &TelegramChannelOutageBotOptions::default(),
            )
            .await;
        assert!(
            matches!(err, Err(BotLogicError::Assistant(_))),
            "expected stopped queue rejection, got {err:?}"
        );
        Ok(())
    }
}
