//! Concrete AI assistant adapter implementing [`AssistantPort`] over `dtek-ai`
//! (`OpenAiApiClient`, `PowerMcpAssistantClient`, `AssistantConversationJournal`, `AssistantRequestQueue`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dtek_ai::{
    AssistantActionKind, AssistantConversationJournal, AssistantConversationJournalConfig,
    AssistantError, AssistantFunnelEvent, AssistantFunnelStage, AssistantReplyRequest,
    AssistantRequestQueue, ChatCompletionRequest, OpenAiApiClient, OpenAiAssistantOptions,
    PowerMcpAssistantClient, StreetWarmer,
};
use dtek_core::config::TelegramChannelOutageBotOptions;
use dtek_core::models::{
    AssistantAddressCandidate, AssistantAddressReply, DtekDataApiSubscription,
};
use serde_json::{json, Value};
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

/// Catalogue lookups and read-only house previews via the Data API.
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
    fn house_numbers<'a>(
        &'a self,
        address: &'a AssistantAddressCandidate,
        prefix: &'a str,
        cancel: CancellationToken,
    ) -> dtek_ai::power_mcp::BoxFuture<'a, Result<Option<Vec<String>>, AssistantError>> {
        Box::pin(async move {
            let read = async {
                let mut numbers = Vec::new();
                let mut offset = 0;
                loop {
                    let page = self
                        .data_api
                        .get_buildings(
                            &address.source_id,
                            &address.settlement,
                            &address.street,
                            Some(prefix),
                            offset,
                            100,
                        )
                        .await?;
                    if page.pending
                        || page.source_id != address.source_id
                        || page.settlement != address.settlement
                        || page.street != address.street
                    {
                        return Ok(None);
                    }
                    numbers.extend(page.buildings.into_iter().filter(|n| {
                        n.starts_with(prefix) && !page.unconfirmed_buildings.contains(n)
                    }));
                    match page.next_offset {
                        Some(next) if next > offset && next < page.total => offset = next,
                        Some(_) => return Ok(None),
                        None => return Ok(Some(numbers)),
                    }
                }
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(AssistantError::Cancelled),
                response = tokio::time::timeout(Duration::from_secs(6), read) => match response {
                    Ok(Ok(numbers)) => Ok(numbers),
                    Ok(Err(BotLogicError::Cancelled)) => Err(AssistantError::Cancelled),
                    _ => Ok(None),
                }
            }
        })
    }

    fn lookup_house<'a>(
        &'a self,
        address: &'a AssistantAddressCandidate,
        cancel: CancellationToken,
    ) -> dtek_ai::power_mcp::BoxFuture<'a, Result<Option<Value>, AssistantError>> {
        Box::pin(async move {
            let lookup = self.data_api.get_setup_address_state(
                &address.source_id,
                &address.settlement,
                &address.street,
                &address.building,
            );
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(AssistantError::Cancelled),
                response = tokio::time::timeout(Duration::from_secs(6), lookup) => match response {
                    Ok(Ok(Some(row))) => Ok(house_preview(address, row)),
                    Ok(Err(BotLogicError::Cancelled)) => Err(AssistantError::Cancelled),
                    _ => Ok(None),
                }
            }
        })
    }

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

/// The setup endpoint can return a cached record with an opaque ID. Never send
/// the subscription envelope, labels or cache identifiers to the assistant.
fn house_preview(
    address: &AssistantAddressCandidate,
    row: DtekDataApiSubscription,
) -> Option<Value> {
    if row.id != 0
        || row.user_subscription_id != 0
        || row.source_id != address.source_id
        || row.settlement != address.settlement
        || row.street != address.street
        || row.building != address.building
        || row.is_stale
        || row
            .availability
            .as_deref()
            .is_some_and(|v| v != "available")
        || row.data_status.is_some_and(|v| v.status != "current")
        || row.catalog_presence.is_some_and(|v| v.status == "missing")
    {
        return None;
    }
    let mut state = row.state?;
    let identity: AssistantAddressCandidate =
        serde_json::from_value(state.get("address")?.clone()).ok()?;
    let lines = state.get("lines")?.as_array()?;
    // A confirmed line is still usable for setup before the day's publication.
    let unpublished = state
        .pointer("/schedule_status/reason")
        .is_some_and(|v| v == "schedule_not_published");
    if &identity != address
        || state.get("is_stale").is_some_and(|v| v != false)
        || state.get("address_available").is_some_and(|v| v != true)
        || state.get("context_only").is_some_and(|v| v != false)
        || state.get("schedule_applicable").is_some_and(|v| v != true)
        || state
            .pointer("/schedule_status/availability")
            .is_some_and(|v| v != "available" && !(v == "unavailable" && unpublished))
        || lines.is_empty()
        || lines.iter().any(|line| {
            line.pointer("/schedule/context_only")
                .is_some_and(|v| v != false)
                || !line
                    .get("group")
                    .and_then(Value::as_str)
                    .is_some_and(crate::parsing::is_strict_gpv_key)
        })
    {
        return None;
    }
    let mut preview = json!(address);
    state["address"] = preview.clone();
    preview["state"] = state;
    Some(preview)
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
    fn voice_enabled(&self) -> bool {
        dtek_ai::power_mcp::voice_enabled()
    }
    async fn transcribe_voice(&self, audio: &[u8]) -> Option<String> {
        dtek_ai::power_mcp::transcribe_voice(audio).await
    }
    async fn ask_assistant(
        &self,
        request: AssistantQueryRequest,
        options: &TelegramChannelOutageBotOptions,
    ) -> BotResult<AssistantAddressReply> {
        let opts = OpenAiAssistantOptions::from(options);
        let exchange_id = Uuid::new_v4();
        let started = std::time::Instant::now();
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

        let kind = dtek_ai::AssistantReplyEvidence::request_kind(&effective_question);
        let record = |outcome| {
            self.journal
                .log_result(exchange_id, kind, outcome, started.elapsed())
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
                        .with_address_hints(request.address_hints)
                        .with_group_hints(request.group_hints)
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
            .inspect_err(|_| record("queue_error"))
            .map_err(map_ai_err)?;

        if !enqueued {
            record("busy");
            return Err(BotLogicError::Assistant(
                "Асистент зараз перевантажений. Спробуйте повторити запит через хвилину."
                    .to_owned(),
            ));
        }

        let reply = match rx.await {
            Ok(Ok(reply)) => reply,
            Ok(Err(err)) => {
                record("error");
                return Err(map_ai_err(err));
            }
            Err(_) => {
                record("cancelled");
                return Err(BotLogicError::Cancelled);
            }
        };

        record(if dtek_ai::power_mcp::needs_manual_controls(&reply.text) {
            "fallback"
        } else if reply.choices.is_some() {
            "choices"
        } else if reply.address.is_some() {
            "address"
        } else if reply.group.is_some() {
            "group"
        } else if reply.clear_previous_actions {
            "text_reset"
        } else {
            "text"
        });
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
        self.journal.clear_exchange(user_id);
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
    use crate::test_doubles::MockDataApiPort;

    fn setup_house() -> (AssistantAddressCandidate, DtekDataApiSubscription) {
        let address = AssistantAddressCandidate {
            source_id: "kyiv".into(),
            settlement: String::new(),
            street: "вул. Тестова".into(),
            building: "12".into(),
        };
        let row = DtekDataApiSubscription {
            source_id: address.source_id.clone(),
            settlement: address.settlement.clone(),
            street: address.street.clone(),
            building: address.building.clone(),
            address_id: Some("cache-only".into()),
            label: "private".into(),
            state: Some(json!({
                "address": address,
                "lines": [{"group": "GPV1.1"}, {"group": "GPV3.2"}],
                "schedule_status": {"availability": "unavailable", "reason": "schedule_not_published"}
            })),
            ..Default::default()
        };
        (address, row)
    }

    #[tokio::test]
    async fn house_verification_catalogue_is_scoped_and_cancellable() -> Result<(), AssistantError>
    {
        let (address, _) = setup_house();
        let api = Arc::new(MockDataApiPort::default());
        api.buildings.lock().insert(
            (
                address.source_id.clone(),
                address.settlement.clone(),
                address.street.clone(),
            ),
            vec!["12А".into(), "12/Б".into(), "21".into()],
        );
        let warmer = DataApiStreetWarmer::new(api);
        let token = CancellationToken::new();
        assert_eq!(
            warmer.house_numbers(&address, "12", token.clone()).await?,
            Some(vec!["12А".to_owned(), "12/Б".to_owned()])
        );
        token.cancel();
        assert!(matches!(
            warmer.house_numbers(&address, "12", token).await,
            Err(AssistantError::Cancelled)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn house_verification_read_only_preview_omits_subscription_data(
    ) -> Result<(), AssistantError> {
        let (address, row) = setup_house();
        let mut expected = json!(address);
        expected["state"] = json!(row.state);
        let api = Arc::new(MockDataApiPort::default());
        *api.setup_building.lock() = Some(row);
        let warmer = DataApiStreetWarmer::new(api.clone());
        let cancel = CancellationToken::new();
        assert_eq!(
            warmer.lookup_house(&address, cancel.clone()).await?,
            Some(expected)
        );
        assert!(api.subscriptions.lock().is_empty());
        cancel.cancel();
        assert!(matches!(
            warmer.lookup_house(&address, cancel).await,
            Err(AssistantError::Cancelled)
        ));
        Ok(())
    }

    #[test]
    fn house_verification_rejects_unverified_data() {
        let (address, valid) = setup_house();
        for (path, value) in [
            ("/address/building", json!("13")),
            ("/address/source_id", json!("other")),
            ("/lines/1/group", json!("GPV0.1")),
            ("/lines", json!([])),
            (
                "/lines",
                json!([{"group":"GPV1.1","schedule":{"context_only":true}}]),
            ),
            ("/schedule_status/reason", json!("stale")),
        ] {
            let mut row = valid.clone();
            let target = row.state.as_mut().and_then(|state| state.pointer_mut(path));
            assert!(target.is_some());
            if let Some(target) = target {
                *target = value;
            }
            assert!(house_preview(&address, row).is_none(), "{path}");
        }
        for row in [
            DtekDataApiSubscription {
                is_stale: true,
                ..valid.clone()
            },
            DtekDataApiSubscription {
                user_subscription_id: 1,
                ..valid.clone()
            },
            DtekDataApiSubscription {
                building: "12/1".into(),
                ..valid
            },
        ] {
            assert!(house_preview(&address, row).is_none());
        }
    }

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
                    address_hints: Vec::new(),
                    group_hints: Vec::new(),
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
