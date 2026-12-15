//! GPT & PowerMCP assistant mode, address/group/choice proposals, funnel tracking,
//! local & mid-setup help, typing indicator loop, free-text intent routing, and address wizard.
//!
//! Ported from `AssistantMode.cs`, `AssistantRequests.cs`, `AssistantTyping.cs`,
//! `AssistantTypingIndicator.cs`, `AssistantAddresses.cs`, `AssistantGroups.cs`,
//! `AssistantChoices.cs`, `AssistantFunnel.cs`, `AssistantLocalHelp.cs`,
//! `AssistantSubscriptionHelp.cs`, and `HostedService.cs` (lines 3499–3890, 9224–9852).

pub mod help;
pub mod intent;
pub mod mode;
pub mod proposals;
mod selection;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

use dtek_core::models::TelegramApiResult;

use crate::error::BotResult;
use crate::ports::{BotPorts, BotRuntimeConfig, SendLane, SendTextRequest};
use crate::state::BotRuntimeState;

pub use help::{
    classify_local_assistant_help, try_handle_assistant_subscription_help,
    try_handle_local_assistant_help, try_handle_setup_help, LocalAssistantHelpKind,
};
pub use intent::{
    build_address_wizard_system_prompt, build_address_wizard_user_prompt,
    build_intent_routing_system_prompt, build_intent_routing_user_prompt,
    contains_address_street_marker, is_likely_address_like_input,
    looks_like_standalone_address_candidate, normalize_address_wizard_city,
    normalize_address_wizard_house, normalize_address_wizard_street,
    resolve_address_wizard_region_input, should_try_address_wizard_for_setup_input,
    try_handle_address_wizard, try_handle_assistant_free_text, try_handle_intent_routing,
    try_parse_address_wizard_result, try_parse_intent_routing_result, AddressWizardParseResult,
    AddressWizardSteps, FreeTextRoutingOutcome, IntentRoutingResult,
};
pub use mode::{
    build_assistant_intro_text, build_user_subscriptions_summary, enter_assistant_mode,
    handle_ask_or_gpt_command, handle_assistant_command, leave_assistant_mode_for_navigation,
    normalize_ai_notification_text, normalize_assistant_question, reset_assistant_conversation,
    resolve_assistant_availability_issue, resolve_openai_availability_issue,
    start_assistant_typing, try_handle_assistant_control, AssistantCommandInput,
    AssistantControlOutcome, AssistantTypingGuard, ASSISTANT_TYPING_INTERVAL,
};
pub use proposals::{
    deliver_assistant_reply, reset_assistant_address_binding, resolve_assistant_address_region,
    resolve_assistant_group_region, shorten_assistant_choice_label,
    try_handle_assistant_address_callback, try_handle_assistant_callback,
    try_handle_assistant_choice_callback, try_handle_assistant_group_callback,
    try_record_assistant_first_delivery, validate_assistant_address_target,
    AssistantAddressProposal, AssistantCallbackOutcome, AssistantChoiceProposal,
    AssistantGroupProposal, ASSISTANT_ADDR_CALLBACK_PREFIX, ASSISTANT_CHOICE_BUTTON_MAX_LEN,
    ASSISTANT_CHOICE_CALLBACK_PREFIX, ASSISTANT_GRP_CALLBACK_PREFIX,
    LEGACY_ASSISTANT_ADDR_CALLBACK_PREFIX, LEGACY_ASSISTANT_CHOICE_CALLBACK_PREFIX,
    LEGACY_ASSISTANT_GRP_CALLBACK_PREFIX, PROPOSAL_LIFETIME_SECS,
};

/// Shared borrowed runtime references passed into assistant handlers and callbacks.
#[derive(Clone, Copy)]
pub struct AssistantContext<'a> {
    pub state: &'a Rc<RefCell<BotRuntimeState>>,
    pub assistant: &'a Rc<RefCell<AssistantRuntime>>,
    pub ports: &'a BotPorts,
    pub config: &'a BotRuntimeConfig,
}

/// Incoming `asst:*` (or legacy `assistant_*`) inline callback payload and metadata.
#[derive(Debug, Clone, Copy)]
pub struct AssistantCallbackRequest<'a> {
    pub chat_id: i64,
    pub chat_type: Option<&'a str>,
    pub user_id: i64,
    pub callback_message_id: i32,
    pub callback_id: &'a str,
    pub callback_data: Option<&'a str>,
}

/// Single-owner runtime state for pending assistant proposals and per-user cancellation tokens.
#[derive(Default)]
pub struct AssistantRuntime {
    pub address_proposals: HashMap<i64, AssistantAddressProposal>,
    pub group_proposals: HashMap<i64, AssistantGroupProposal>,
    pub choice_proposals: HashMap<i64, AssistantChoiceProposal>,
    pub in_flight_tokens: HashMap<i64, (u64, CancellationToken)>,
    pending_tracking: HashMap<i64, (mode::TrackingKind, DateTime<Utc>)>,
    pending_detail: HashMap<i64, selection::AddressPrompt>,
    next_request_id: u64,
}

impl AssistantRuntime {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Removes all pending address, group, and choice proposals for `user_id`.
    pub fn clear_proposals(&mut self, user_id: i64) {
        self.pending_tracking.remove(&user_id);
        self.pending_detail.remove(&user_id);
        self.address_proposals.remove(&user_id);
        self.group_proposals.remove(&user_id);
        self.choice_proposals.remove(&user_id);
    }

    /// Cancels any active in-flight assistant request for `user_id`.
    pub fn cancel_user_in_flight(&mut self, user_id: i64) {
        if let Some((_, token)) = self.in_flight_tokens.remove(&user_id) {
            token.cancel();
        }
    }

    /// Cancels any previous in-flight request for `user_id` and registers a fresh token with a
    /// monotonic request ID.
    pub fn begin_user_request(&mut self, user_id: i64) -> (u64, CancellationToken) {
        if let Some((_, prev)) = self.in_flight_tokens.remove(&user_id) {
            prev.cancel();
        }
        self.next_request_id = self.next_request_id.wrapping_add(1);
        let req_id = self.next_request_id;
        let token = CancellationToken::new();
        self.in_flight_tokens
            .insert(user_id, (req_id, token.clone()));
        (req_id, token)
    }

    /// Releases the tracked token for `user_id` only if `request_id` matches the active request.
    pub fn finish_user_request(&mut self, user_id: i64, request_id: u64) {
        if self
            .in_flight_tokens
            .get(&user_id)
            .is_some_and(|(id, _)| *id == request_id)
        {
            self.in_flight_tokens.remove(&user_id);
        }
    }

    /// Prunes expired address, group, and choice proposals.
    pub fn prune_expired_proposals(&mut self, now_utc: DateTime<Utc>) {
        self.pending_detail.retain(|_, p| p.expires > now_utc);
        self.address_proposals
            .retain(|_, proposal| proposal.expires_at_utc > now_utc);
        self.group_proposals
            .retain(|_, proposal| proposal.expires_at_utc > now_utc);
        self.choice_proposals
            .retain(|_, proposal| proposal.expires_at_utc > now_utc);
    }

    /// Cancels all in-flight assistant requests on graceful shutdown.
    pub fn stop_all(&mut self) {
        for (_, (_, token)) in self.in_flight_tokens.drain() {
            token.cancel();
        }
    }
}

impl Drop for AssistantRuntime {
    fn drop(&mut self) {
        self.stop_all();
    }
}

pub(crate) async fn send_private_text_safe(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    chat_id: i64,
    text: &str,
) -> BotResult<TelegramApiResult> {
    ports
        .telegram
        .send_text(
            &config.bot.bot_token,
            SendTextRequest {
                chat_id: chat_id.to_string(),
                text: text.to_string(),
                lane: SendLane::Interactive,
                ..SendTextRequest::default()
            },
        )
        .await
}

pub(crate) async fn answer_callback_safe(
    ports: &BotPorts,
    config: &BotRuntimeConfig,
    callback_id: &str,
    text: Option<&str>,
) {
    if callback_id.trim().is_empty() {
        return;
    }
    let _ = ports
        .telegram
        .answer_callback_query(&config.bot.bot_token, callback_id, text)
        .await;
}
